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
    fs::create_dir(producer.join(".config")).unwrap();
    fs::write(
        producer.join(".config/nextest.toml"),
        "[profile.weighted]\ndefault-filter = \"not test(=launches_binary)\"\ntest-threads = 2\n",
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
    assert!(
        !producer.join("target/affected/archive-build").exists(),
        "archive producer must release its stable instrumented build directory"
    );

    let cloned = Command::new("git")
        .args(["clone", "-q", "-c", "core.autocrlf=false"])
        .arg(&producer)
        .arg(&consumer)
        .output()
        .unwrap();
    assert!(cloned.status.success(), "{}", combined_output(&cloned));
    fs::copy(producer.join("Cargo.lock"), consumer.join("Cargo.lock")).unwrap();
    // Neither the producer checkout nor any compiler output directories are
    // accessible now. Coverage must use the recorded producer path basis.
    fs::remove_dir_all(&producer).unwrap();

    let mut bundles = Vec::new();
    for partition in ["count:1/2", "count:2/2", "count:6/6"] {
        let state = tmp.path().join(partition.replace([':', '/'], "-"));
        let bundle = state.join("bundle");
        fs::create_dir(&state).unwrap();
        let result = cargo_affected_with_env(
            &consumer,
            &[
                "affected",
                "--state-dir",
                state.to_str().unwrap(),
                "collect",
                "--archive",
                archive.to_str().unwrap(),
                "--shard-output",
                bundle.to_str().unwrap(),
                "--",
                "--partition",
                partition,
            ],
            &env,
        );
        let output = combined_output(&result);
        assert!(result.status.success(), "{partition}: {output}");
        assert_eq!(
            bundle.join("coverage.profdata").is_file(),
            partition != "count:6/6"
        );
        assert!(
            !output.contains("Compiling "),
            "archive execution must not compile: {output}"
        );
        let db = rusqlite::Connection::open(state.join("coverage.db")).unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM test_regions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "shard must never replace a baseline");
        bundles.push(bundle);
    }

    let state = tmp.path().join("merged");
    fs::create_dir(&state).unwrap();
    let profile = state.join("coverage.profdata");
    let build_info = state.join("build.json");
    let selection = state.join("selection.json");
    let merge = |shards: &[&std::path::Path]| {
        let mut args = vec![
            "affected",
            "--state-dir",
            state.to_str().unwrap(),
            "merge-shards",
            "--archive",
            archive.to_str().unwrap(),
            "--aggregate-profile",
            profile.to_str().unwrap(),
            "--build-info-json",
            build_info.to_str().unwrap(),
            "--report-json",
            selection.to_str().unwrap(),
        ];
        for shard in shards {
            args.extend(["--shard", shard.to_str().unwrap()]);
        }
        cargo_affected_with_env(&consumer, &args, &env)
    };
    let partial = merge(&[&bundles[0]]);
    assert!(!partial.status.success());
    assert!(combined_output(&partial).contains("incomplete shard union"));
    assert!(!profile.exists());
    assert!(!state.join("coverage.db").exists());

    let overlap = merge(&[&bundles[0], &bundles[0], &bundles[1]]);
    assert!(!overlap.status.success());
    assert!(combined_output(&overlap).contains("duplicate or unexpected shard test"));
    assert!(!profile.exists());

    let result = merge(&[&bundles[0], &bundles[1], &bundles[2]]);
    let output = combined_output(&result);
    assert!(result.status.success(), "{output}");
    assert!(output.contains("5 distinct tests"));
    assert!(!output.contains("Compiling "));
    let db = rusqlite::Connection::open(state.join("coverage.db")).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM (SELECT DISTINCT binary_id, test_name FROM test_regions)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 5);
    let covered: i64 = db.query_row(
        "SELECT count(*) FROM test_regions WHERE test_name = 'launches_binary' AND source_file = 'src/main.rs' AND line_end < 9223372036854775807",
        [], |r| r.get(0),
    ).unwrap();
    assert!(
        covered > 0,
        "subprocess function coverage must survive relocation"
    );
    assert!(
        selection.is_file(),
        "selection report must be produced against the prior baseline"
    );
    let info: serde_json::Value = serde_json::from_slice(&fs::read(&build_info).unwrap()).unwrap();
    let objects = info["coverage-objects"].as_array().unwrap();
    assert_eq!(objects.len(), 4);
    let mut llvm = Command::new(crate::aggregate_profile::llvm_tool("llvm-cov"));
    llvm.arg("export")
        .arg(format!("--instr-profile={}", profile.display()));
    let equivalence = format!("{recorded_root},{}", consumer.display());
    llvm.arg(format!("--path-equivalence={equivalence}"));
    llvm.arg(objects[0].as_str().unwrap());
    for object in &objects[1..] {
        let path = object.as_str().unwrap();
        assert!(std::path::Path::new(path).is_file());
        llvm.arg(format!("--object={path}"));
    }
    let report = llvm.output().unwrap();
    assert!(
        report.status.success(),
        "{}",
        String::from_utf8_lossy(&report.stderr)
    );
    let coverage: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert!(
        coverage["data"][0]["functions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| {
                f["count"].as_u64().unwrap_or_default() > 0
                    && f["filenames"].as_array().is_some_and(|files| {
                        files.iter().any(|file| {
                            file.as_str().is_some_and(|path| {
                                path.replace('\\', "/").ends_with("/src/main.rs")
                            })
                        })
                    })
            }),
        "merged LLVM profile must contain executed subprocess source"
    );
    verify_weighted_partitions(tmp.path(), &consumer, &archive, &env);

    let merged_profile = fs::read(&profile).unwrap();
    let shard_profile = bundles[0].join("coverage.profdata");
    let mut bytes = fs::read(&shard_profile).unwrap();
    bytes[0] ^= 1;
    fs::write(&shard_profile, bytes).unwrap();
    let corrupted = merge(&[&bundles[0], &bundles[1]]);
    assert!(!corrupted.status.success());
    assert!(combined_output(&corrupted).contains("shard profile digest mismatch"));
    assert_eq!(
        fs::read(&profile).unwrap(),
        merged_profile,
        "failed merge must retain prior profile"
    );
    let count_after: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM (SELECT DISTINCT binary_id, test_name FROM test_regions)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count_after, 5, "failed merge must retain prior baseline");
    drop(db);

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

/// Reuse the same instrumented archive for a differently filtered inventory.
/// The named profile's default() predicate and --ignore-default-filter must
/// retain their original meaning when the weighted selector is applied.
fn verify_weighted_partitions(
    root: &std::path::Path,
    consumer: &std::path::Path,
    archive: &std::path::Path,
    env: &[(&str, &str)],
) {
    let timing = root.join("timings.json");
    fs::write(&timing, r#"[
      {"binary_id":"sample_archive_partitions::launch","test_name":"launches_binary","seconds":100},
      {"binary_id":"sample_archive_partitions","test_name":"math::tests::test_add","seconds":30},
      {"binary_id":"sample_archive_partitions","test_name":"math::tests::test_multiply","seconds":20},
      {"binary_id":"removed","test_name":"gone","seconds":1000}
    ]"#).unwrap();
    let selector = [
        "--profile",
        "weighted",
        "--ignore-default-filter",
        "-E",
        "default() & not test(=strings::tests::test_greet)",
        "-E",
        "test(=launches_binary)",
    ];
    let mut bundles = Vec::new();
    for partition in ["1/2", "2/2", "6/6"] {
        let state = root.join(format!("weighted-{}", partition.replace('/', "-")));
        let bundle = state.join("bundle");
        fs::create_dir(&state).unwrap();
        let mut args = vec![
            "affected",
            "--state-dir",
            state.to_str().unwrap(),
            "collect",
            "--archive",
            archive.to_str().unwrap(),
            "--shard-output",
            bundle.to_str().unwrap(),
            "--weighted-partition",
            partition,
            "--test-timings",
            timing.to_str().unwrap(),
            "--",
        ];
        args.extend(selector);
        let result = cargo_affected_with_env(consumer, &args, env);
        let output = combined_output(&result);
        assert!(result.status.success(), "{partition}: {output}");
        assert!(!output.contains("Compiling "));
        assert_eq!(
            bundle.join("coverage.profdata").is_file(),
            partition != "6/6"
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(bundle.join("shard.json")).unwrap()).unwrap();
        assert_eq!(manifest["inventory"].as_array().unwrap().len(), 4);
        bundles.push(bundle);
    }
    let state = root.join("weighted-merged");
    fs::create_dir(&state).unwrap();
    let profile = state.join("coverage.profdata");
    let mut args = vec![
        "affected",
        "--state-dir",
        state.to_str().unwrap(),
        "merge-shards",
        "--archive",
        archive.to_str().unwrap(),
        "--aggregate-profile",
        profile.to_str().unwrap(),
    ];
    for bundle in &bundles {
        args.extend(["--shard", bundle.to_str().unwrap()]);
    }
    args.push("--");
    args.extend(selector);
    let result = cargo_affected_with_env(consumer, &args, env);
    let output = combined_output(&result);
    assert!(result.status.success(), "{output}");
    assert!(output.contains("4 distinct tests"), "{output}");
    let db = rusqlite::Connection::open(state.join("coverage.db")).unwrap();
    let names = db
        .prepare("SELECT DISTINCT test_name FROM test_regions ORDER BY test_name")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        names,
        [
            "checks_library",
            "launches_binary",
            "math::tests::test_add",
            "math::tests::test_multiply"
        ]
    );
}
