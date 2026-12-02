//! Opt-in target pruning is a compilation optimization, not another
//! test selector. Assert actual build artifacts as well as test outcomes.
use std::fs;
use std::path::Path;

use crate::{cargo_affected_with_env, combined_output, git, init_git_with_initial_commit};

fn write_project(root: &Path, name: &str) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests/shared")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2021"
"#
        ),
    )
    .unwrap();
    fs::write(
        root.join(".gitignore"),
        "/target\n/Cargo.lock\n/ordinary\n/default-build\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod alpha;\npub mod beta;\n").unwrap();
    fs::write(root.join("src/alpha.rs"), "pub fn value() -> u32 { 42 }\n").unwrap();
    fs::write(root.join("src/beta.rs"), "pub fn value() -> u32 { 7 }\n").unwrap();
    fs::write(
        root.join("tests/shared/mod.rs"),
        "pub const TAG: u32 = 1;\n",
    )
    .unwrap();
    fs::write(root.join("tests/alpha_case.rs"), format!("mod shared;\n#[test]\nfn alpha_works() {{ assert_eq!({name}::alpha::value(), 42); assert_eq!(shared::TAG, 1); }}\n")).unwrap();
    fs::write(root.join("tests/beta_case.rs"), format!("mod shared;\n#[test]\nfn beta_works() {{ assert_eq!({name}::beta::value(), 7); assert_eq!(shared::TAG, 1); }}\n")).unwrap();
    fs::write(
        root.join("tests/other_case.rs"),
        "#[test]\nfn other_works() { assert_eq!(1 + 1, 2); }\n",
    )
    .unwrap();
    init_git_with_initial_commit(root);
}

fn run_ok(root: &Path, args: &[&str], target: &str) -> String {
    let dir = root.join(target);
    fs::create_dir_all(&dir).unwrap();
    let dir = dir.to_str().unwrap();
    let result = cargo_affected_with_env(
        root,
        args,
        &[("CARGO_TARGET_DIR", dir), ("CARGO_BUILD_BUILD_DIR", dir)],
    );
    let log = combined_output(&result);
    assert!(result.status.success(), "{args:?} failed:\n{log}");
    log
}

fn has_dep_info(directory: &Path, target: &str) -> bool {
    fs::read_dir(directory).unwrap().any(|entry| {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            has_dep_info(&entry.path(), target)
        } else {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(&format!("{target}-")) && name.ends_with(".d")
        }
    })
}

#[test]
fn prune_targets_avoids_unrelated_builds_and_discovers_shared_new_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_project(root, "prune_targets_fixture");
    // The local managed compiler can canonicalize workspace source paths.
    // Normal CI needs no override; the managed-runtime fixture explicitly
    // supplies the same coverage root as production collection.
    let coverage_root = std::env::var("CARGO_AFFECTED_TEST_COVERAGE_ROOT").ok();
    let mut collect_args = vec!["affected", "collect"];
    if let Some(coverage_root) = coverage_root.as_deref() {
        collect_args.extend(["--coverage-workspace-root", coverage_root]);
    }
    collect_args.extend(["--", "--workspace"]);
    let collected = run_ok(root, &collect_args, "ordinary");
    assert!(
        collected.contains("alpha_works") && collected.contains("beta_works"),
        "{collected}"
    );
    // Store target inventory in the same DB as coverage. It survives removal
    // of all ordinary Cargo outputs (e.g. a different CI runner).
    let db = rusqlite::Connection::open(root.join("target/affected/coverage.db")).unwrap();
    let receipt: String = db
        .query_row("SELECT receipt FROM target_baselines", [], |row| row.get(0))
        .unwrap();
    let inventory: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    assert!(
        inventory["sources"]["prune_targets_fixture::alpha_case"].is_array(),
        "{inventory}"
    );
    assert!(
        inventory["sources"]["prune_targets_fixture::beta_case"].is_array(),
        "{inventory}"
    );
    drop(db);
    fs::remove_dir_all(root.join("ordinary")).unwrap();
    fs::write(
        root.join("src/alpha.rs"),
        "pub fn value() -> u32 { 40 + 2 }\n",
    )
    .unwrap();
    git(root, &["commit", "-qam", "change alpha"]);
    let args = [
        "affected",
        "run",
        "--prune-targets",
        "-v",
        "--",
        "--workspace",
    ];
    let result = run_ok(root, &args, "ordinary");
    assert!(
        result.contains("target pruning: discovering 2 of 4 binaries"),
        "{result}"
    );
    assert!(
        result.contains("alpha_works") && !result.contains("beta_works"),
        "{result}"
    );
    assert!(
        has_dep_info(&root.join("ordinary"), "alpha_case"),
        "{result}"
    );
    assert!(
        !has_dep_info(&root.join("ordinary"), "beta_case"),
        "{result}"
    );
    assert!(
        !has_dep_info(&root.join("ordinary"), "other_case"),
        "{result}"
    );
    let status = run_ok(
        root,
        &[
            "affected",
            "status",
            "--prune-targets",
            "-v",
            "--",
            "--workspace",
        ],
        "ordinary",
    );
    assert!(
        status.contains("target pruning: discovering 2 of 4 binaries"),
        "{status}"
    );
    assert!(
        status.contains("alpha_works") && !status.contains("beta_works"),
        "{status}"
    );
    // The existing mode still discovers/builds all targets.
    let default = run_ok(
        root,
        &["affected", "run", "-v", "--", "--workspace"],
        "default-build",
    );
    assert!(!default.contains("target pruning:"), "{default}");
    assert!(
        has_dep_info(&root.join("default-build"), "beta_case"),
        "{default}"
    );
    assert!(
        has_dep_info(&root.join("default-build"), "other_case"),
        "{default}"
    );
    // A newly added test in a shared module has no coverage rows of its own.
    // The direct dep-info edges identify every target that compiles it.
    fs::write(
        root.join("tests/shared/mod.rs"),
        "pub const TAG: u32 = 1;\n#[test]\nfn shared_new_test() { assert_eq!(TAG, 1); }\n",
    )
    .unwrap();
    let result = run_ok(root, &args, "ordinary");
    assert!(
        result.contains("target pruning: discovering 3 of 4 binaries"),
        "{result}"
    );
    assert!(
        result.contains("prune_targets_fixture::alpha_case")
            && result.contains("prune_targets_fixture::beta_case"),
        "{result}"
    );
    assert!(
        result.matches("shared_new_test (new)").count() >= 2,
        "{result}"
    );
    assert!(
        !has_dep_info(&root.join("ordinary"), "other_case"),
        "{result}"
    );
    // A previously unseen top-level Cargo target changes the target graph:
    // keep the existing full discovery, including the newly added test.
    fs::write(
        root.join("tests/fresh_target.rs"),
        "#[test]\nfn brand_new_target() {}\n",
    )
    .unwrap();
    let result = run_ok(root, &args, "ordinary");
    assert!(
        result
            .contains("target pruning unavailable: collection scope or Cargo target graph changed"),
        "{result}"
    );
    assert!(result.contains("brand_new_target"), "{result}");
    assert!(
        has_dep_info(&root.join("ordinary"), "fresh_target"),
        "{result}"
    );
}

#[test]
fn pruning_without_a_complete_baseline_retains_normal_discovery() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_project(root, "prune_targets_cold_fixture");
    let result = run_ok(
        root,
        &["affected", "run", "--prune-targets", "--", "--workspace"],
        "ordinary",
    );
    assert!(result.contains("running all tests"), "{result}");
}
