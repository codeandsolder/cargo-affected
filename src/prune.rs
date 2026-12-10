//! Optional file-level pruning before Nextest discovery. The ordinary
//! line-range selector still decides which individual tests to execute.
//! A full, successful collection records direct compiler inputs alongside
//! the coverage rows so a new test in a previously unused helper is found.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::collect::{BinaryEntry, Listing};
use crate::db::{Db, TestId};
use crate::project::{ProjectRoot, canonicalize_no_verbatim};
use crate::selection::Reachability;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Baseline {
    revision: String,
    scope: Vec<String>,
    covered: BTreeSet<TestId>,
    graph: BTreeMap<String, Vec<Value>>,
    // Missing dep-info means the target must always be discovered.
    sources: BTreeMap<String, Option<BTreeSet<String>>>,
}

fn graph(project: &ProjectRoot) -> Option<BTreeMap<String, Vec<Value>>> {
    let mut result = BTreeMap::new();
    for package in project.metadata.get("packages")?.as_array()? {
        let name = package.get("name")?.as_str()?;
        let mut targets = package.get("targets")?.as_array()?.clone();
        for target in &mut targets {
            let path = Path::new(target.get("src_path")?.as_str()?);
            let relative = path.strip_prefix(&project.workspace_root).ok()?.to_str()?;
            target["src_path"] = Value::String(relative.replace('\\', "/"));
        }
        // Metadata target order is not a semantic part of the graph.
        targets.sort_by_cached_key(Value::to_string);
        if result.insert(name.to_string(), targets).is_some() {
            return None;
        }
    }
    Some(result)
}

fn package_for<'a>(project: &'a ProjectRoot, binary_id: &str) -> Option<&'a Value> {
    let package_name = binary_id.split("::").next()?;
    project
        .metadata
        .get("packages")?
        .as_array()?
        .iter()
        .find(|p| p.get("name").and_then(Value::as_str) == Some(package_name))
}

/// Cargo's exact selectors use target names, not package or executable
/// filenames. A library is selected by --lib; duplicate integration target
/// names may admit another package's binary, which we validate after list.
fn selector(binary_id: &str) -> Option<(String, Option<String>)> {
    let Some((_, target)) = binary_id.split_once("::") else {
        return Some(("--lib".into(), None));
    };
    let (kind, name) = target.split_once('/').unwrap_or(("test", target));
    let flag = match kind {
        "test" => "--test",
        "bin" => "--bin",
        "example" => "--example",
        "bench" => "--bench",
        _ => return None,
    };
    if name.is_empty() || name.contains('/') || name.starts_with('-') {
        return None;
    }
    Some((flag.into(), Some(name.into())))
}

fn source_root(package: &Value, id: &str) -> Option<PathBuf> {
    let (flag, name) = selector(id)?;
    let target = package.get("targets")?.as_array()?.iter().find(|target| {
        let Some(kinds) = target.get("kind").and_then(Value::as_array) else {
            return false;
        };
        if let Some(name) = name.as_deref() {
            target.get("name").and_then(Value::as_str) == Some(name)
                && kinds.iter().any(|k| k.as_str() == Some(&flag[2..]))
        } else {
            kinds.iter().any(|kind| {
                matches!(
                    kind.as_str(),
                    Some("lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro")
                )
            })
        }
    })?;
    Some(PathBuf::from(target.get("src_path")?.as_str()?))
}

/// rustc emits one phony Make target per input, after the output rules.
/// Decode Make's escaped whitespace and special characters without
/// confusing Windows path separators with an escape.
fn make_path(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let mut path = String::new();
    while let Some(c) = chars.next() {
        if c == '\\'
            && chars
                .peek()
                .is_some_and(|c| matches!(c, ' ' | '\t' | '#' | '\\' | ':'))
        {
            if let Some(escaped) = chars.next() {
                path.push(escaped);
            }
        } else if c == '$' && chars.peek() == Some(&'$') {
            chars.next();
            path.push('$');
        } else {
            path.push(c);
        }
    }
    path
}

fn git_relative(project: &ProjectRoot, path: &Path) -> Option<String> {
    let physical = canonicalize_no_verbatim(path).ok()?;
    let git_root = canonicalize_no_verbatim(project.git_root.as_deref()?).ok()?;
    let workspace = canonicalize_no_verbatim(&project.workspace_root).ok()?;
    crate::coverage::to_git_relative(&physical, &workspace, &git_root, &project.git_prefix)
        .map(|p| p.into_string())
}

fn direct_sources(
    project: &ProjectRoot,
    binary: &BinaryEntry,
    coverage_root: Option<&Path>,
) -> Option<BTreeSet<String>> {
    let package = package_for(project, &binary.binary_id)?;
    let manifest = Path::new(package.get("manifest_path")?.as_str()?);
    let package_dir = manifest.parent()?;
    let root = git_relative(project, &source_root(package, &binary.binary_id)?)?;
    let dep_info = std::fs::read_to_string(binary.binary_path.with_extension("d")).ok()?;
    let mut sources = BTreeSet::new();
    for line in dep_info.lines() {
        let Some(input) = line.strip_suffix(':') else {
            continue;
        };
        if input.starts_with('#') {
            continue;
        }
        let decoded = make_path(input);
        let path = Path::new(&decoded);
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let physical = if path.is_absolute() {
            coverage_root
                .and_then(|prefix| path.strip_prefix(prefix).ok())
                .map_or_else(|| path.to_path_buf(), |p| project.workspace_root.join(p))
        } else {
            package_dir.join(path)
        };
        if let Some(relative) = git_relative(project, &physical) {
            sources.insert(relative);
        } else if !physical.is_file() {
            // An unresolvable source spelling is not evidence that the
            // binary is independent of changes in the workspace.
            return None;
        }
    }
    sources.contains(&root).then_some(sources)
}

impl Baseline {
    /// Record the precise discovery scope only when every admitted test
    /// produced coverage. Collection failures and partial/diff collections
    /// cannot authorize pruning of another target.
    pub(crate) fn capture(
        project: &ProjectRoot,
        listing: &Listing,
        scope: &[String],
        revision: &str,
        covered: BTreeSet<TestId>,
        coverage_root: Option<&Path>,
    ) -> Option<Self> {
        let admitted = listing
            .tests
            .iter()
            .filter(|id| !listing.excluded.contains(*id))
            .cloned()
            .collect::<BTreeSet<_>>();
        if covered != admitted || admitted.is_empty() || !supported_scope(scope) {
            return None;
        }
        let graph = graph(project)?;
        let mut sources = BTreeMap::new();
        for binary in &listing.binaries {
            selector(&binary.binary_id)?;
            if sources
                .insert(
                    binary.binary_id.clone(),
                    direct_sources(project, binary, coverage_root),
                )
                .is_some()
            {
                // A binary ID must designate exactly one Cargo target.
                return None;
            }
        }
        if !listing
            .tests
            .iter()
            .all(|test| sources.contains_key(&test.binary_id))
        {
            return None;
        }
        Some(Self {
            revision: revision.into(),
            scope: scope.to_vec(),
            covered,
            graph,
            sources,
        })
    }
}

/// A selected subset of the recorded binary inventory. The caller verifies
/// Nextest's actual listing before using it as authoritative.
pub(crate) struct TargetSelection {
    pub(crate) selected: BTreeSet<String>,
    pub(crate) inventory: BTreeSet<String>,
    pub(crate) selectors: Vec<String>,
}

impl TargetSelection {
    pub(crate) fn accepts(&self, listing: &Listing) -> bool {
        let listed = listing
            .binaries
            .iter()
            .map(|binary| binary.binary_id.clone())
            .collect::<BTreeSet<_>>();
        self.selected.is_subset(&listed) && listed.is_subset(&self.inventory)
    }
}

/// These arguments select an alternative project/build graph or external
/// configuration. Other invocations retain ordinary Nextest discovery.
fn supported_scope(args: &[String]) -> bool {
    !args.iter().take_while(|a| a.as_str() != "--").any(|arg| {
        matches!(
            arg.split('=').next(),
            Some(
                "--manifest-path"
                    | "--config"
                    | "--config-file"
                    | "--archive-file"
                    | "--cargo-metadata"
                    | "--binaries-metadata"
                    | "--workspace-remap"
                    | "--target-dir-remap"
                    | "--build-dir"
                    | "--target-dir"
            )
        )
    })
}

/// Select a superset at file granularity: every binary with a coverage row
/// for a changed file, plus every binary compiling that file directly.
/// Direct inputs catch newly added tests and changes to ignored/testless
/// code that have no executed coverage. All individual test selection stays
/// in the ordinary planner.
pub(crate) fn select(
    project: &ProjectRoot,
    db: &Db,
    fingerprint: &str,
    reach: &Reachability,
    working: &[String],
    scope: &[String],
) -> Result<Option<TargetSelection>> {
    let Some(baseline) = db.target_baseline(fingerprint)? else {
        eprintln!("target pruning unavailable: collect a complete baseline first");
        return Ok(None);
    };
    if !supported_scope(scope)
        || baseline.scope != scope
        || !reach.missing.is_empty()
        || reach.reachable.len() != 1
        || !reach.reachable.contains(&baseline.revision)
        || graph(project).as_ref() != Some(&baseline.graph)
        || db.all_tests_for_fingerprint(fingerprint)? != baseline.covered
    {
        eprintln!("target pruning unavailable: collection scope or Cargo target graph changed");
        return Ok(None);
    }
    let mut changed: BTreeSet<_> =
        crate::project::git_changed_files_since(&project.workspace_root, &baseline.revision)?
            .into_iter()
            .collect();
    changed.extend(working.iter().cloned());
    if crate::config::has_matching_rule(project, &changed)? {
        eprintln!("target pruning unavailable: an input rule requires ordinary discovery");
        return Ok(None);
    }
    let inventory: BTreeSet<_> = baseline.sources.keys().cloned().collect();
    let mut selected = BTreeSet::new();
    for file in &changed {
        // Non-Rust inputs, generated source, build scripts and unknown
        // dependencies can change admission independently of coverage.
        let path = Path::new(file);
        if path.extension().and_then(|e| e.to_str()) != Some("rs")
            || path.file_name().and_then(|n| n.to_str()) == Some("build.rs")
            || compile_time_sensitive(project, path, &baseline.revision)?
        {
            eprintln!("target pruning unavailable: compile-time or non-Rust input {file}");
            return Ok(None);
        }
        let mut owners = db.binaries_covering_file(fingerprint, &baseline.revision, file)?;
        for (id, inputs) in &baseline.sources {
            if inputs.as_ref().is_some_and(|paths| paths.contains(file)) {
                owners.insert(id.clone());
            }
        }
        if owners.is_empty() || !owners.is_subset(&inventory) {
            eprintln!("target pruning unavailable: no complete mapping for {file}");
            return Ok(None);
        }
        selected.extend(owners);
    }
    if !changed.is_empty() {
        selected.extend(
            baseline
                .sources
                .iter()
                .filter(|(_, paths)| paths.is_none())
                .map(|(id, _)| id.clone()),
        );
    }
    if selected == inventory {
        eprintln!(
            "target pruning: all {} binaries are candidates",
            inventory.len()
        );
        return Ok(None);
    }
    let mut selectors = BTreeSet::new();
    for id in &selected {
        let Some((flag, name)) = selector(id) else {
            return Ok(None);
        };
        selectors.insert(name.map_or(flag.clone(), |name| format!("{flag}={name}")));
    }
    Ok(Some(TargetSelection {
        selected,
        inventory,
        selectors: selectors.into_iter().collect(),
    }))
}

/// Exported macro definitions and procedural macro implementations can add
/// tests to another crate without changing the importing target's sources.
/// Do not narrow discovery for those changes. This is still a coverage
/// heuristic, not a complete Rust compile-time dependency graph.
fn compile_time_sensitive(project: &ProjectRoot, path: &Path, revision: &str) -> Result<bool> {
    let root = project.git_root.as_deref().context("missing Git root")?;
    let current = root.join(path);
    for package in project.metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let targets = package["targets"].as_array().into_iter().flatten();
        if targets.clone().any(|t| {
            t["kind"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|k| k.as_str() == Some("proc-macro"))
        }) {
            if let Some(parent) = package["manifest_path"]
                .as_str()
                .and_then(|p| Path::new(p).parent())
            {
                if current.starts_with(parent) {
                    return Ok(true);
                }
            }
        }
    }
    fn contains_macro(text: &str) -> bool {
        text.contains("macro_rules")
            || text.contains("macro_export")
            || text.contains("macro ")
            || text.contains("proc_macro")
    }
    if std::fs::read_to_string(&current).is_ok_and(|text| contains_macro(&text)) {
        return Ok(true);
    }
    let Some(path) = path.to_str() else {
        return Ok(true);
    };
    let old = std::process::Command::new("git")
        .arg("show")
        .arg(format!("{revision}:{path}"))
        .current_dir(root)
        .output()
        .context("reading prior source for target pruning")?;
    Ok(!old.status.success() || contains_macro(&String::from_utf8_lossy(&old.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_target_selectors_cover_nextest_binary_kinds() {
        for (id, expected) in [
            ("pkg", ("--lib", None)),
            ("pkg::shared", ("--test", Some("shared"))),
            ("pkg::bin/cli", ("--bin", Some("cli"))),
            ("pkg::example/demo", ("--example", Some("demo"))),
            ("pkg::bench/fast", ("--bench", Some("fast"))),
        ] {
            let (flag, name) = selector(id).unwrap();
            assert_eq!((flag.as_str(), name.as_deref()), expected);
        }
        assert!(selector("pkg::unknown/x").is_none());
    }

    #[test]
    fn make_phony_paths_preserve_escaped_and_windows_names() {
        assert_eq!(make_path(r"tests/with\ space.rs"), "tests/with space.rs");
        assert_eq!(make_path(r"C:\work\tests\foo.rs"), r"C:\work\tests\foo.rs");
        assert_eq!(make_path(r"tests/foo\#bar$$.rs"), "tests/foo#bar$.rs");
    }
}
