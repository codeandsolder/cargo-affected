use std::collections::BTreeSet;
use std::fs;
use std::process::Command;

use crate::{
    cargo_affected_with_env, combined_output, init_git_with_initial_commit,
    write_two_module_project,
};

#[test]
fn archived_partitions_use_original_coverage_maps_after_relocation() {
    let tmp = tempfile::tempdir().unwrap();
    let producer = tmp.path().join("producer");
    let consumer = tmp.path().join("consumer");
    fs::create_dir(&producer).unwrap();
    write_two_module_project(&producer, "sample_archive_partitions");
    fs::create_dir_all(producer.join("tests")).unwrap();
    fs::write(
        producer.join("src/main.rs"),
        "fn main() { println!(\"{}\", sample_archive_partitions::math::add(40, 2)); }\n",
    )
    .unwrap();
    fs::write(
        producer.join("tests/launch.rs"),
        r#"
#[test]
fn launches_binary() {
    let path = std::env::var("NEXTEST_BIN_EXE_sample_archive_partitions").unwrap();
    let output = std::process::Command::new(path).output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"42\n");
}
#[test]
fn checks_library() {
    assert_eq!(sample_archive_partitions::math::multiply(6, 7), 42);
}
"#,
    )
    .unwrap();
    init_git_with_initial_commit(&producer);
    let lock = Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&producer)
        .output()
        .unwrap();
    assert!(lock.status.success(), "{}", combined_output(&lock));
    let archive = tmp.path().join("tests.tar.zst");
    let recorded_root = if cfg!(windows) {
        "C:/coverage-source"
    } else {
        "/coverage-source"
    };
    let canonical = producer.canonicalize().unwrap();
    let canonical = canonical.to_string_lossy();
    let canonical = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
    let flags = format!(
        "--remap-path-prefix={}={recorded_root} --remap-path-prefix={canonical}={recorded_root}",
        producer.display()
    );
    let env = [("RUSTFLAGS", flags.as_str())];
    let built = cargo_affected_with_env(
        &producer,
        &[
            "affected",
            "archive",
            "--output",
            archive.to_str().unwrap(),
            "--coverage-workspace-root",
            recorded_root,
            "--",
            "--locked",
            "--workspace",
            "--lib",
            "--bins",
            "--tests",
        ],
        &env,
    );
    assert!(built.status.success(), "{}", combined_output(&built));

    let cloned = Command::new("git")
        .args(["clone", "-q"])
        .arg(&producer)
        .arg(&consumer)
        .output()
        .unwrap();
    assert!(cloned.status.success(), "{}", combined_output(&cloned));
    fs::copy(producer.join("Cargo.lock"), consumer.join("Cargo.lock")).unwrap();
    // Neither the producer checkout nor any compiler output directories are
    // accessible now. Coverage must use the recorded producer path basis.
    fs::remove_dir_all(&producer).unwrap();

    let mut seen = BTreeSet::new();
    let mut subprocess_covered = false;
    for partition in ["count:1/2", "count:2/2"] {
        let state = tmp.path().join(partition.replace([':', '/'], "-"));
        fs::create_dir(&state).unwrap();
        let profile = state.join("coverage.profdata");
        let result = cargo_affected_with_env(
            &consumer,
            &[
                "affected",
                "--state-dir",
                state.to_str().unwrap(),
                "collect",
                "--archive",
                archive.to_str().unwrap(),
                "--aggregate-profile",
                profile.to_str().unwrap(),
                "--",
                "--partition",
                partition,
            ],
            &env,
        );
        let output = combined_output(&result);
        assert!(result.status.success(), "{partition}: {output}");
        assert!(profile.is_file());
        assert!(
            !output.contains("Compiling "),
            "archive execution must not compile: {output}"
        );
        let db = rusqlite::Connection::open(state.join("coverage.db")).unwrap();
        let mut stmt = db
            .prepare("SELECT DISTINCT test_name FROM test_regions")
            .unwrap();
        let names = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<BTreeSet<_>>>()
            .unwrap();
        assert!(!names.is_empty());
        assert!(seen.is_disjoint(&names));
        seen.extend(names);
        let covered: i64 = db.query_row(
            "SELECT count(*) FROM test_regions WHERE test_name = 'launches_binary' AND source_file = 'src/main.rs'",
            [], |r| r.get(0),
        ).unwrap();
        subprocess_covered |= covered > 0;
    }
    assert_eq!(
        seen,
        [
            "math::tests::test_add",
            "math::tests::test_multiply",
            "strings::tests::test_greet",
            "checks_library",
            "launches_binary"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    );
    assert!(
        subprocess_covered,
        "subprocess coverage must survive relocation"
    );

    let mut bytes = fs::read(&archive).unwrap();
    bytes[0] ^= 1;
    fs::write(&archive, bytes).unwrap();
    let failed = cargo_affected_with_env(
        &consumer,
        &[
            "affected",
            "collect",
            "--archive",
            archive.to_str().unwrap(),
        ],
        &env,
    );
    assert!(!failed.status.success());
    assert!(combined_output(&failed).contains("archive digest mismatch"));
}
