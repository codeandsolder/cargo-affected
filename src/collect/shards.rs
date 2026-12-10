//! Publish independent shard bundles, then verify the exact test union
//! before updating the authoritative coverage baseline.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    NextestBuild,
    archive::{ExtractedArchive, sha256},
    args_for_listing, find_llvm_tool, nextest_list,
};
use crate::{
    coverage::HitRange,
    db::{Db, FINGERPRINT_KEEP, StateDir, TestId},
    fingerprint,
    profile::{InstrumentFlags, ProfileMode},
    project::{find_project_root, git_head_sha, git_working_tree_dirty},
};

type Mappings = Vec<(TestId, BTreeSet<HitRange>)>;

#[derive(Serialize, Deserialize)]
struct Manifest {
    archive_identity: String,
    revision: String,
    fingerprint: String,
    profile_sha256: Option<String>,
    inventory: BTreeSet<TestId>,
    mappings: Mappings,
}

/// Only inspect Nextest options; arguments after its own separator belong
/// to the test harness and are not partition selectors.
pub(super) fn has_partition(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--partition" || arg.starts_with("--partition="))
}

pub(super) fn inventory(listing: &super::Listing) -> BTreeSet<TestId> {
    listing
        .tests
        .iter()
        .filter(|id| !listing.excluded.contains(*id))
        .cloned()
        .collect()
}

pub(super) struct ShardOutput {
    destination: PathBuf,
    staging: tempfile::TempDir,
    profile: PathBuf,
}

impl ShardOutput {
    pub(super) fn new(destination: &Path) -> Result<Self> {
        let destination = std::env::current_dir()?.join(destination);
        ensure!(!destination.exists(), "shard output already exists");
        let parent = destination.parent().context("missing shard parent")?;
        fs::create_dir_all(parent)?;
        let staging = tempfile::Builder::new()
            .prefix("shard-")
            .tempdir_in(parent)?;
        let profile = staging.path().join("coverage.profdata");
        Ok(Self {
            destination,
            staging,
            profile,
        })
    }

    pub(super) fn profile(&self) -> &Path {
        &self.profile
    }

    pub(super) fn publish(
        self,
        archive: &ExtractedArchive,
        revision: String,
        fingerprint: String,
        inventory: BTreeSet<TestId>,
        selection: Option<&BTreeSet<TestId>>,
        mappings: Mappings,
    ) -> Result<()> {
        let mut seen = BTreeSet::new();
        for (test, ranges) in &mappings {
            ensure!(
                inventory.contains(test),
                "shard ran an excluded test: {test:?}"
            );
            ensure!(!ranges.is_empty(), "empty test coverage: {test:?}");
            ensure!(seen.insert(test), "duplicate test in shard: {test:?}");
        }
        if let Some(expected) = selection {
            ensure!(
                seen.len() == expected.len() && expected.iter().all(|id| seen.contains(id)),
                "weighted shard did not execute exactly its assigned tests"
            );
        }
        let profile_sha256 = if seen.is_empty() {
            ensure!(!self.profile.exists(), "empty shard contains a profile");
            None
        } else {
            Some(sha256(&self.profile)?)
        };
        let manifest = Manifest {
            archive_identity: archive.identity().to_owned(),
            revision,
            fingerprint,
            profile_sha256,
            inventory,
            mappings,
        };
        let mut writer = BufWriter::new(File::create(self.staging.path().join("shard.json"))?);
        serde_json::to_writer(&mut writer, &manifest)?;
        writer.flush()?;
        drop(writer);
        ensure!(!self.destination.exists(), "shard output already exists");
        fs::rename(self.staging.path(), &self.destination)?;
        eprintln!("published shard: {}", self.destination.display());
        Ok(())
    }
}

pub(crate) struct MergeOptions<'a> {
    pub(crate) archive: &'a Path,
    pub(crate) shards: &'a [PathBuf],
    pub(crate) aggregate_profile: &'a Path,
    pub(crate) build_info_json: Option<&'a Path>,
    pub(crate) report_json: Option<&'a Path>,
    pub(crate) report_detail: crate::selection::DiagnosticDetail,
    pub(crate) state_dir: Option<&'a Path>,
    pub(crate) mode: ProfileMode,
}

pub(crate) fn merge(options: MergeOptions<'_>, nextest_args: &[String]) -> Result<i32> {
    ensure!(
        !has_partition(nextest_args),
        "merge requires the unpartitioned test selection"
    );
    let project = find_project_root()?;
    let root = &project.workspace_root;
    let state = StateDir::new(root, options.state_dir);
    let revision = git_head_sha(root)?;
    let archive = ExtractedArchive::open(
        options.archive,
        &project,
        options.mode,
        &state.path().join("build"),
    )?;
    let target_args = archive.target_args();
    let fingerprint = fingerprint::compute(&project, options.mode, &target_args)?;
    let flags = InstrumentFlags::new(options.mode, root, &target_args)?;
    let build = NextestBuild::Archive {
        flags: &flags,
        archive: &archive,
    };
    let build_args = args_for_listing(nextest_args);
    let listing = nextest_list(root, &build, &build_args, None)?;
    let expected = inventory(&listing);
    ensure!(!expected.is_empty(), "no admitted tests in archive");
    let mut remaining = expected.clone();
    let mut mappings = Vec::new();
    let mut profiles = Vec::new();
    for dir in options.shards {
        let manifest: Manifest =
            serde_json::from_reader(BufReader::new(File::open(dir.join("shard.json"))?))
                .with_context(|| format!("reading shard {}", dir.display()))?;
        ensure!(
            manifest.archive_identity == archive.identity(),
            "shard archive identity differs: {}",
            dir.display()
        );
        ensure!(
            manifest.revision == revision && manifest.fingerprint == fingerprint.hex,
            "shard revision or fingerprint differs: {}",
            dir.display()
        );
        ensure!(
            manifest.inventory == expected,
            "shard test inventory differs: {}",
            dir.display()
        );
        let profile = dir.join("coverage.profdata");
        match manifest.profile_sha256 {
            Some(digest) => {
                ensure!(
                    !manifest.mappings.is_empty(),
                    "empty shard contains a profile: {}",
                    dir.display()
                );
                ensure!(
                    sha256(&profile)? == digest,
                    "shard profile digest mismatch: {}",
                    dir.display()
                );
                profiles.push(profile);
            }
            None => ensure!(
                manifest.mappings.is_empty() && !profile.exists(),
                "nonempty shard lacks a profile: {}",
                dir.display()
            ),
        }
        for (test, ranges) in manifest.mappings {
            ensure!(
                remaining.remove(&test),
                "duplicate or unexpected shard test: {test:?}"
            );
            ensure!(!ranges.is_empty(), "empty coverage for {test:?}");
            mappings.push((test, ranges));
        }
    }
    ensure!(
        remaining.is_empty(),
        "incomplete shard union: {} tests missing; first: {:?}",
        remaining.len(),
        remaining.first()
    );
    ensure!(
        git_head_sha(root)? == revision && !git_working_tree_dirty(root)?,
        "checkout changed during shard merge"
    );
    // All validation precedes publication. Stage the indexed profile before
    // touching the baseline so an LLVM error cannot replace valid coverage.
    let output = options.aggregate_profile;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let staged = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
    crate::aggregate::merge(&find_llvm_tool("llvm-profdata")?, &profiles, &staged)?;
    let mut db = Db::open(&state)?;
    if let Some(path) = options.report_json {
        let request = super::ShadowReport {
            project: &project,
            db: &db,
            fingerprint: &fingerprint,
            listing: &listing,
            build_args: &build_args,
            build: &build,
            detail: options.report_detail,
        };
        if let Err(error) = request.write(path) {
            eprintln!("warning: pre-merge selection unavailable: {error:#}");
        }
    }
    if let Some(path) = options.build_info_json {
        // List invocations execute discovery, not selected tests. Do not
        // let the report tool merge these counters over the shard profile.
        for entry in fs::read_dir(archive.target())? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "profraw") {
                fs::remove_file(path)?;
            }
        }
        super::write_build_info(path, &project, &listing, Some(&archive), None)?;
    }
    // The profile is published first, but removed if the DB update fails.
    // The DB update itself is a single SQLite transaction.
    staged
        .persist(output)
        .context("publishing merged profile")?;
    if let Err(error) = db.store_coverage(
        &fingerprint.hex,
        &fingerprint.components,
        &revision,
        &mappings,
    ) {
        let _ = fs::remove_file(output);
        return Err(error);
    }
    db.gc(&fingerprint.hex, FINGERPRINT_KEEP)?;
    if options.build_info_json.is_some() {
        archive.retain();
    }
    eprintln!(
        "merged {} shards: {} distinct tests, {} coverage ranges",
        options.shards.len(),
        mappings.len(),
        mappings
            .iter()
            .map(|(_, ranges)| ranges.len())
            .sum::<usize>()
    );
    Ok(0)
}
