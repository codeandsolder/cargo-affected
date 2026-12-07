//! Verified, instrumented Nextest builds for execution on independent runners.
//!
//! The archive is produced once with the exact collection instrumentation.
//! Consumers verify the Git revision, environment fingerprint, Nextest version,
//! and archive digest, then extract once and reuse the extracted metadata for
//! listing, configuration-rule resolution and execution.

use std::{
    fs::{self, File},
    io::{BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{current_target, find_llvm_tool, require_nextest, retained_build_args};
use crate::{
    db::StateDir,
    fingerprint,
    profile::{InstrumentFlags, ProfileMode},
    project::{
        canonicalize_no_verbatim, find_project_root, git_head_sha, git_working_tree_dirty,
        ProjectRoot,
    },
};

#[derive(Serialize, Deserialize)]
struct Receipt {
    version: u32,
    revision: String,
    fingerprint: String,
    build_targets: Vec<String>,
    nextest: String,
    archive_sha256: String,
    git_root: PathBuf,
    workspace_root: PathBuf,
    coverage_workspace_root: Option<PathBuf>,
}

fn receipt_path(archive: &Path) -> PathBuf {
    let mut name = archive.as_os_str().to_owned();
    name.push(".receipt.json");
    name.into()
}

pub(super) fn sha256(path: &Path) -> Result<String> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn nextest_version(project: &ProjectRoot) -> Result<String> {
    require_nextest(&project.workspace_root)?;
    let output = Command::new("cargo")
        .args(["nextest", "--version"])
        .current_dir(&project.workspace_root)
        .output()?;
    ensure!(output.status.success(), "could not query Nextest version");
    let version = String::from_utf8(output.stdout)?.trim().to_owned();
    let number = version
        .split_whitespace()
        .nth(1)
        .context("invalid Nextest version")?;
    ensure!(
        super::nextest_version_at_least(number, "0.9.152"),
        "archive reuse requires cargo-nextest >= 0.9.152 (build-directory remapping)"
    );
    Ok(version)
}

fn clean_revision(project: &ProjectRoot) -> Result<String> {
    ensure!(
        !git_working_tree_dirty(&project.workspace_root)?,
        "an instrumented archive requires a clean Git checkout"
    );
    git_head_sha(&project.workspace_root)
}

// A randomized target/build path changes absolute generated-header paths
// and can invalidate compiler-cache keys for an otherwise identical build.
// Reserve one stable, private directory per explicit collector state instead.
pub(super) const BUILD_DIRECTORY: &str = "archive-build";

struct ArchiveBuild(PathBuf);

impl ArchiveBuild {
    fn create(state: &StateDir) -> Result<Self> {
        fs::create_dir_all(state.path())?;
        let path = state.path().join(BUILD_DIRECTORY);
        fs::create_dir(&path).with_context(|| {
            format!(
                "reserving {} (use a distinct state directory for concurrent producers, or clean abandoned staging)",
                path.display()
            )
        })?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ArchiveBuild {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("warning: removing {}: {error}", self.0.display());
            }
        }
    }
}

pub(crate) fn prepare(
    output: &Path,
    state_dir: Option<&Path>,
    mode: ProfileMode,
    coverage_workspace_root: Option<&Path>,
    args: &[String],
) -> Result<i32> {
    super::validate_coverage_workspace_root(coverage_workspace_root)?;
    let project = find_project_root()?;
    let revision = clean_revision(&project)?;
    let nextest = nextest_version(&project)?;
    let output = std::env::current_dir()?.join(output);
    let receipt = receipt_path(&output);
    ensure!(
        !output.exists() && !receipt.exists(),
        "archive output and receipt must not already exist"
    );
    let parent = output
        .parent()
        .context("missing archive output directory")?;
    let state = StateDir::new(&project.workspace_root, state_dir);
    let build = ArchiveBuild::create(&state)?;
    ensure!(
        !parent
            .canonicalize()?
            .starts_with(build.path().canonicalize()?),
        "archive output cannot be inside its disposable build directory"
    );
    let staged = tempfile::Builder::new()
        .prefix("archive-output-")
        .tempdir_in(parent)?;
    let artifact = staged.path().join("tests.tar.zst");
    let flags = InstrumentFlags::new(mode, &project.workspace_root, args)?;
    mode.verify(
        &project.workspace_root,
        state.path(),
        &current_target(),
        &flags,
        &find_llvm_tool("llvm-profdata")?,
    )?;
    let mut command = Command::new("cargo");
    command
        .args(["nextest", "archive", "--archive-file"])
        .arg(&artifact)
        .current_dir(&project.workspace_root)
        .env(
            "LLVM_PROFILE_FILE",
            build.path().join("build-%p-%m.profraw"),
        );
    retained_build_args(&mut command, build.path())?;
    flags.apply(&mut command);
    let status = command.args(args).status()?;
    if !status.success() {
        return Ok(status.code().unwrap_or(1));
    }
    ensure!(
        clean_revision(&project)? == revision,
        "source revision changed while preparing the archive"
    );
    let record = Receipt {
        version: 2,
        revision,
        fingerprint: fingerprint::compute(&project, mode, args)?.hex,
        build_targets: crate::profile::cli_targets(args),
        nextest,
        archive_sha256: sha256(&artifact)?,
        git_root: canonicalize_no_verbatim(
            project.git_root.as_deref().context("missing Git root")?,
        )?,
        workspace_root: canonicalize_no_verbatim(&project.workspace_root)?,
        coverage_workspace_root: coverage_workspace_root.map(Path::to_path_buf),
    };
    fs::write(
        staged.path().join("receipt.json"),
        serde_json::to_vec_pretty(&record)?,
    )?;
    fs::hard_link(&artifact, &output)?;
    if let Err(error) = fs::hard_link(staged.path().join("receipt.json"), &receipt) {
        let _ = fs::remove_file(&output);
        return Err(error.into());
    }
    eprintln!("instrumented archive: {}", output.display());
    Ok(0)
}

pub(crate) struct ExtractedArchive {
    receipt: Receipt,
    identity: String,
    directory: tempfile::TempDir,
    metadata: serde_json::Value,
}

impl ExtractedArchive {
    pub(super) fn open(
        path: &Path,
        project: &ProjectRoot,
        mode: ProfileMode,
        destination: &Path,
    ) -> Result<Self> {
        let path = path.canonicalize()?;
        let receipt_bytes = fs::read(receipt_path(&path))?;
        let identity = format!("{:x}", Sha256::digest(&receipt_bytes));
        let receipt: Receipt = serde_json::from_slice(&receipt_bytes)?;
        ensure!(receipt.version == 2, "unsupported archive receipt version");
        super::validate_coverage_workspace_root(receipt.coverage_workspace_root.as_deref())?;
        ensure!(
            clean_revision(project)? == receipt.revision,
            "archive was built from a different Git revision"
        );
        ensure!(
            fingerprint::compute(
                project,
                mode,
                &receipt
                    .build_targets
                    .iter()
                    .map(|target| format!("--target={target}"))
                    .collect::<Vec<_>>()
            )?
            .hex == receipt.fingerprint,
            "archive instrumentation environment differs from the current checkout"
        );
        ensure!(
            nextest_version(project)? == receipt.nextest,
            "archive was built with a different Nextest version"
        );
        ensure!(
            sha256(&path)? == receipt.archive_sha256,
            "instrumented archive digest mismatch"
        );
        fs::create_dir_all(destination)?;
        let directory = tempfile::Builder::new()
            .prefix("prebuilt-")
            .tempdir_in(destination)?;
        let status = Command::new("cargo")
            .args([
                "nextest",
                "list",
                "--list-type",
                "binaries-only",
                "--archive-file",
            ])
            .arg(path)
            .arg("--extract-to")
            .arg(directory.path())
            .arg("--workspace-remap")
            .arg(&project.workspace_root)
            .current_dir(&project.workspace_root)
            .stdout(Stdio::null())
            .status()?;
        if !status.success() {
            bail!("Nextest archive extraction failed: {status}");
        }
        let metadata = serde_json::from_reader(File::open(
            directory.path().join("target/nextest/cargo-metadata.json"),
        )?)?;
        Ok(Self {
            receipt,
            identity,
            directory,
            metadata,
        })
    }

    pub(super) fn target_args(&self) -> Vec<String> {
        self.receipt
            .build_targets
            .iter()
            .map(|target| format!("--target={target}"))
            .collect()
    }

    pub(super) fn identity(&self) -> &str {
        &self.identity
    }

    pub(super) fn target(&self) -> PathBuf {
        self.directory.path().join("target")
    }

    pub(super) fn configure(&self, command: &mut Command, workspace: &Path) {
        let target = self.target();
        command
            .arg("--binaries-metadata")
            .arg(target.join("nextest/binaries-metadata.json"))
            .arg("--cargo-metadata")
            .arg(target.join("nextest/cargo-metadata.json"))
            .arg("--target-dir-remap")
            .arg(&target)
            .arg("--build-dir-remap")
            .arg(&target)
            .arg("--workspace-remap")
            .arg(workspace)
            .env("LLVM_PROFILE_FILE", target.join("build-%p-%m.profraw"));
    }

    pub(super) fn git_root(&self) -> &Path {
        &self.receipt.git_root
    }

    pub(super) fn workspace_root(&self) -> &Path {
        &self.receipt.workspace_root
    }

    pub(super) fn coverage_workspace_root(&self) -> Option<&Path> {
        self.receipt.coverage_workspace_root.as_deref()
    }

    pub(super) fn metadata(&self) -> &serde_json::Value {
        &self.metadata
    }

    // Coverage reporting consumes these exact instrumented objects after
    // collect returns. Its caller owns the state/build cleanup.
    pub(super) fn retain(self) {
        let _ = self.directory.keep();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_build_directory_is_exclusive_and_removed_after_use() {
        let temp = tempfile::tempdir().unwrap();
        let state = StateDir::new(temp.path(), None);
        let path = state.path().join(BUILD_DIRECTORY);
        let first = ArchiveBuild::create(&state).unwrap();
        assert_eq!(first.path(), path);
        fs::write(first.path().join("compiler-output"), b"owned").unwrap();
        assert!(ArchiveBuild::create(&state).is_err());
        assert_eq!(fs::read(path.join("compiler-output")).unwrap(), b"owned");
        drop(first);
        assert!(!path.exists());
        let next = ArchiveBuild::create(&state).unwrap();
        assert_eq!(next.path(), path);
        drop(next);
        assert!(!path.exists());
    }
}
