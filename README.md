# cargo-affected

[![maintained with tend](https://img.shields.io/badge/maintained_with-tend-bba580?logo=data:image/svg%2bxml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAxNiAxNiI+PGcgdHJhbnNmb3JtPSJ0cmFuc2xhdGUoMCwxNikgc2NhbGUoMC4wMTI1LC0wLjAxMjUpIiBmaWxsPSIjZmZmIiBzdHJva2U9Im5vbmUiPjxwYXRoIGQ9Ik02ODAgMTEyOCBjNjIgLTk2IDY5IC0xNzggMjAgLTI0MSAtMTcgLTIyIC0yMCAtNDAgLTIwIC0xMzQgbDEgLTEwOCAyMSAyOCBjMTEgMTYgMzAgNDcgNDIgNzAgMTIgMjIgMzIgNDkgNDYgNTkgMzcgMjcgMTE0IDM4IDE4NCAyNyA5MyAtMTUgOTQgLTE4IDQ0IC03OSAtNzIgLTg4IC0xMDkgLTExMyAtMTc2IC0xMTcgLTMxIC0yIC02NCAxIC03MiA2IC0yMyAxNSAyMSA1NiAxMDcgOTggNDAgMjAgNzEgMzggNjkgNDAgLTYgNyAtODggLTE3IC0xMjYgLTM3IC00OSAtMjUgLTEwMCAtNzggLTEyMSAtMTI1IC0xNSAtMzMgLTE5IC02NiAtMTkgLTE4OCAwIC0xNTcgOCAtMTk1IDUwIC0yMzIgMTcgLTE2IDM2IC0yMCA4NSAtMTkgNjIgMSA2MyAxIDczIC0zMiA5IC0zMiA5IC0zMyAtMjIgLTQwIC01MCAtMTIgLTEzMiAtNyAtMTY0IDEwIC00MCAyMSAtNzkgNjkgLTkyIDExNCAtNSAyMCAtMTAgMTAyIC0xMCAxODIgMCA4MCAtNSAxNjIgLTExIDE4NCAtMjIgNzkgLTEzNSAxNjYgLTIzNCAxODEgLTM3IDYgLTM1IDMgMzAgLTI4IDc4IC0zOSAxNDQgLTkxIDEzMiAtMTA0IC01IC00IC0zNyAtOCAtNzEgLTggLTc3IDAgLTExNyAyNCAtMTgyIDEwOSAtNTIgNjggLTUxIDcwIDQyIDg1IDcxIDExIDE0MyAwIDE4MyAtMjkgMTYgLTExIDQwIC00MyA1NCAtNzMgMTMgLTI5IDMyIC01OSA0MSAtNjYgMTQgLTEyIDE2IC03IDE2IDU4IDAgNTkgNCA3NyAyMyAxMDIgMTkgMjYgMjMgNDYgMjUgMTMwIDMgNjcgMCA5OSAtNyA5OSAtNyAwIC0xMSAtMjMgLTEyIC01NyAwIC0zMiAtNiAtNzYgLTEyIC05NyBsLTEyIC00MCAtMjcgMzIgYy0zNCA0MSAtNDMgOTYgLTI0IDE1MSAxNCA0MSA3NSAxNDEgODYgMTQxIDMgMCAyMSAtMjQgNDAgLTUyeiIvPjwvZz48L3N2Zz4K)](https://github.com/max-sixty/tend)

Like pytest-testmon for Rust. Maps each test to the source-line ranges it
touches via LLVM coverage, then reruns only the tests whose ranges overlap
`git diff` hunks.

> **Status: extremely early.** Linux, macOS, and Windows MSVC
> (`x86_64-pc-windows-msvc`) are supported. `x86_64-pc-windows-gnu` and
> `aarch64-pc-windows-msvc` are intentionally excluded — coverage
> instrumentation is broken upstream on those targets (see
> [rust-lang/rust#111098][gnu-bug] and [#150123][arm-bug]). The author is
> starting to use this in their own repos; others probably shouldn't yet.
> The schema can change without migration, behavior may break, and there is
> no support promise. CI should still run the full test suite.

[gnu-bug]: https://github.com/rust-lang/rust/issues/111098
[arm-bug]: https://github.com/rust-lang/rust/issues/150123

## Installation

```sh
cargo install cargo-affected
cargo install cargo-nextest --locked
rustup component add llvm-tools
```

## Quick start

```sh
# Build with coverage instrumentation and record what each test touches.
cargo affected collect

# After editing:
cargo affected run        # run only tests overlapping the diff
cargo affected status     # dry-run: show what would run
cargo affected clean      # wipe the coverage cache
```

`status` predicts `run`, so give it the same post-`--` args you'd give
`run` — `cargo affected status -- --features extra`. Those flags decide
which tests get built, and a dry run of a feature-less build can't tell
you about tests that only exist with the feature on.

For CI integration or debugging selection, both `run` and `status`
accept `--report-json <PATH>` to emit a structured artifact alongside
their normal output. See [`docs/report-json.md`](docs/report-json.md)
for the schema and a stable summary line CI can grep.

`run` diffs the working tree against the git sha that was HEAD when
`collect` last ran. Recollect periodically — every committed change since
the last collect adds to the diff and broadens selection.

When the coverage cache can't anchor a precise selection — no coverage yet,
environment fingerprint changed, every recorded `collect_sha` missing from
the repo (rebased and pruned, garbage-collected, beyond a shallow boundary) —
`run` emits a stderr notice naming which fingerprint components differ and
runs every test. Common fingerprint changes: a workspace `Cargo.toml` /
`Cargo.lock` edit, a new rustc version, or a DB collected on a different
host OS — `rustc -vV` records the host triple, so a Linux-collected DB
cache-misses on macOS or Windows (and vice versa). A `collect_sha` that is
*present* in the repo but not on `HEAD`'s lineage (siblings, post-`reset`
orphans, the CI PR-vs-main-tip shape) is still usable: `git diff <sha>
HEAD` resolves either way and stored ranges live in the sha's coordinate
system. `cargo affected run` is therefore a strict superset of `cargo
nextest run`: always at least as safe.

## Collect, compare, and report from the same full test execution

For shadow-mode adoption, `collect` can predict affected tests from the
previous database **before** replacing it with a fresh full-suite baseline:

```sh
cargo affected collect --report-json target/selection.json --report-detail full -- --no-fail-fast
```

The selection is advisory: every admitted Nextest test still runs. The report
uses the instrumented test listing already prepared for collection, and
configuration rules use the same build directory and flags.

Add `--aggregate-profile target/coverage.profdata` to export an indexed LLVM
profile of the same full run. This uses each test's existing LLVM counters,
compacts them into bounded batches, and publishes the profile only when the
full run succeeds and the aggregate is complete. An existing output file is
removed before collection starts so a failed run cannot leave a stale report.
If the requested aggregate cannot be published, collection exits non-zero
without discarding the per-test baseline. A failing test run retains its
Nextest exit code. Use a dedicated output path for each concurrent collect.
The profile can be used with
`llvm-cov export` or `llvm-cov show`
against the instrumented executables in `target/affected/build`; no second
test execution is necessary. `--build-info-json PATH` additionally exports
Nextest’s actual target and build directories for external reporting tools.
Neither full-suite output option is accepted with `--diff`, since an incremental run is not a fresh full-suite report.

For multiple independently configured suites in a CI job, use a distinct
global `--state-dir` for each build/filter scope. It selects the database,
instrumented build, and temporary staging directory together, without
modifying Cargo's usual target directory. Relative paths are resolved from
the workspace root. Choose a directory ignored by Git or outside the
checkout; otherwise generated files will make the next collect see a dirty
working tree. Separate instrumented build directories also permit independent
concurrent scopes without replacing each other's binaries. Use the same
directory for `collect`, `run`, `status`, and `clean`. The default remains `target/affected`.

```sh
cargo affected collect --state-dir target/affected-unit -- --lib
cargo affected collect --state-dir target/affected-integration -- --test integration
cargo affected status --state-dir target/affected-unit -- --lib
```

## Compile once, execute elsewhere

With Nextest 0.9.152 or newer, create an instrumented archive once on a
build runner and transfer both the archive and its adjacent
`.receipt.json` to execution runners:

```sh
cargo affected archive --output /artifacts/tests.tar.zst -- --locked --workspace --lib --bins --tests
cargo affected collect --archive /artifacts/tests.tar.zst --state-dir target/affected-shard-1 --shard-output /artifacts/shard-1 -- --partition count:1/2
cargo affected collect --archive /artifacts/tests.tar.zst --state-dir target/affected-shard-2 --shard-output /artifacts/shard-2 -- --partition count:2/2
cargo affected merge-shards --archive /artifacts/tests.tar.zst --shard /artifacts/shard-1 --shard /artifacts/shard-2 --aggregate-profile /artifacts/coverage.profdata
```

All runners must check out the same clean Git revision and use the same
Rust toolchain, instrumentation mode, build flags environment and Nextest
version. Build flags belong to `archive`; pass test filters and execution
flags to `collect`. Collection verifies the archive digest, extracts once
and reuses its exact binary metadata for listing, rules and execution,
without compiling. Integration tests that launch Cargo-built executables
must use Nextest's runtime `NEXTEST_BIN_EXE_<name>` paths, rather than a
compile-time path into the build runner.

The producer reserves a stable instrumented build directory under its
collector state, so repeated builds do not change absolute build paths.
Concurrent producers need distinct state directories. The build directory
is removed when the producer exits; use `cargo affected clean` to reclaim
abandoned staging after an interrupted run.

To balance uneven test durations, replace Nextest's count partition with
`--weighted-partition M/N` before the argument separator. Pass
`--test-timings timings.json` containing records with `binary_id`,
`test_name` and `seconds` from the last successful run. Every worker must
receive the same timing file. The allocation uses the current admitted
inventory, not the history as a test list: removed tests are ignored, new
tests get a median cost estimate, and a missing history means equal weights.
The longest estimated tests are assigned first to the least-loaded worker.
The worker verifies its exact assigned identities and the merger still
independently requires the complete disjoint test union. Large selections
are executed in bounded filterset batches without rebuilding or changing
the configured Nextest profile.

Each partition must have an independent state directory and shard output.
A shard bundle contains only the tests that completed successfully, their
per-test function ranges and an indexed LLVM profile; it does not replace
the local coverage baseline. Empty partitions publish an empty receipt,
so a shared shard matrix also works for scopes with fewer tests than shards.
The merge independently enumerates the
unpartitioned selection from the same archive, validates archive identities,
source revisions, fingerprints, profile digests, and exact disjoint test
union. Only then does it merge the profiles and publish the full database.
Use identical Nextest selection arguments on the workers and merge; only
the workers receive the partition argument. Shards exclude duplicated
discovery/setup profiles and include the selected test process trees.
Use `--build-info-json` on merge to retain the extracted objects for
external reports; otherwise they are removed after collection.

If a compiler records a canonical workspace root (for example
`/build` under a managed remote compiler), specify
`--coverage-workspace-root /build` on archive creation or ordinary
collection. This maps that recorded prefix to the Git-relative workspace
prefix while preserving physical source paths. The archive receipt
carries the mapping to consumers; there is no need to specify it again.
The prefix must identify the workspace unambiguously, including member
paths. It must not be a dependency root or a lossy common prefix shared
by unrelated crates. External reporting tools can use the source roots
from `--build-info-json` for LLVM path equivalence when the checkout moved.

## How it works

`collect`:

1. `cargo nextest list` enumerates every test.
2. `llvm-cov export` reads each test binary and Cargo-built executable's coverage map once — where every
   instrumented function lives in the source. That doesn't vary per test, and
   it's the expensive part.
3. `cargo nextest run` runs the tests with `-C instrument-coverage` appended to Cargo’s effective rustflags (including environment and target-specific Cargo config) and a
   per-test `LLVM_PROFILE_FILE`.
4. Each test shim merges its raw profiles with `llvm-profdata`, verifies
   the binary stamp, writes the executed names, and removes the raw profiles.
   The collector streams those results and looks up names in the in-memory
   harness maps and one executable index.
5. Per `(test, file, function)`, the min/max line span is stored in
   `target/affected/coverage.db` (SQLite), keyed by a fingerprint of
   `Cargo.lock`, all workspace `Cargo.toml`s, `rustc -vV`, `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, and
   `CARGO_BUILD_TARGET`, effective Cargo rustflags and build targets, and the coverage-mapping/persistence-mode version.
   The git HEAD sha is recorded alongside.

`run`:

1. `git diff -U0 <collect_sha>` produces OLD-side line ranges for changed
   files — same coordinate system as storage.
2. For each changed file, the DB returns stored function ranges overlapping
   any hunk; the union of matching tests is run via `cargo nextest run`.
3. If a hunk overlaps no stored range (struct fields, `#[derive]`, `const`,
   `use`, `mod`), a per-file backstop selects every test that touched the
   file. Crate roots (`lib.rs` / `main.rs` / `tests/*.rs`) are stored with a
   sentinel range covering the whole file, scoped per nextest target. An
   edit to a crate root reselects every test in that target, every test in
   the same package that links the lib (bins, integration tests), and every
   test in workspace packages that transitively depend on it.

## Executable subprocess coverage

Coverage collection uses Nextest's build metadata to include separately built
Cargo executables (including `test = false` binaries). Tests and their
instrumented descendants write LLVM profiles into the same test-specific
directory. Function hits from those executables are attributed to the test
that launched them, including grandchildren; crate-root dependencies are
included when an executable launch is evidenced or the profile is ambiguous.
Raw profiles retain their process/module boundaries: symbols unique to one
executable constrain shared library symbols to that executable, rather than
attributing its siblings' crate roots to the test. Ambiguous or inconsistent
profiles retain all matching owners. A direct library call in the harness
therefore does not acquire an executable's sentinel, while a child that
flushes only shared functions retains all plausible sentinels.
The executable index is built once per collection, not parsed in each
runner shim. Existing baselines require a fresh collect when the mapping
version changes.

The executable must be built with coverage instrumentation and be identified
in Nextest's build metadata. Descendants must inherit the per-test
`LLVM_PROFILE_FILE` and flush their counters before the test ends. An
executable built separately during the test, a process that discards the
profile environment, or a daemon killed before it flushes cannot provide
complete per-test coverage through this mechanism. Use explicit input rules
for those cases until they can be instrumented and made to flush.

### Retain coverage after forced process termination

On native Linux, use `cargo affected collect --continuous -- ...` to build
with LLVM counter relocation and map counters into per-test raw profiles.
A dependency-free capability probe verifies that the current toolchain
actually persists counters after forced termination before starting collection.
Use `--continuous` for `status`, `run`, and incremental collection against
that database. Exit-mode and continuous-mode fingerprints are distinct.

If a test sanitizes a subprocess environment with `Command::env_clear()`,
explicitly preserve only the profiling destination when it is present:

```rust
let mut command = std::process::Command::new(executable);
command.env_clear();
if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
    command.env("LLVM_PROFILE_FILE", profile);
}
// Add the test's ordinary allowlisted environment here.
```

The LLVM runtime itself may set `__LLVM_PROFILE_RT_INIT_ONCE` during startup.
Do not reintroduce the entire parent environment. The profiling destination
must be accessible to the child, including inside any sandbox, and all
descendants must stop before their test's coverage is consumed. Continuous
mode captures counters before SIGKILL, abort, or other abrupt termination;
it does not infer the test identity of a process that deliberately removes
all inherited profiling context. Keep explicit input rules or separate full
test gates for opaque subprocesses (including privilege-boundary cases).

## Accuracy model

`cargo affected run` is an approximation — it trades correctness for speed.
CI should still run the full suite.

### False positives (tests selected that didn't need to run)

- **Function-level granularity.** A hit function's full line span is treated
  as one range, so an edit anywhere inside it reruns every test that touched
  the function — even if the edited line is unreachable from those tests.
- **Structural-edit backstop.** Hunks outside any LLVM region (struct
  fields, derives, consts, `use`, `mod`) reselect every test that touched
  the file.
- **Crate roots.** Any edit to `lib.rs` / `main.rs` / `tests/*.rs` reruns
  every test in that target, every test in the same package that links the
  lib, and every test in workspace packages that transitively depend on it.
- **Comment- and whitespace-only edits.** Selection diffs lines, not
  semantics.

### False negatives (tests skipped that should have run)

- **Non-Rust sources.** `include_str!` / `include_bytes!` targets, SQL
  files, migrations, assets, snapshots, and templates aren't seen by
  llvm-cov — a change confined to one selects no test. [Input
  rules](#input-rules) close this for inputs you can name.
- **Build-time inputs not in the fingerprint.** The fingerprint covers
  `Cargo.lock`, workspace `Cargo.toml`s, `rustc -vV`, `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, and
  `CARGO_BUILD_TARGET`. Changes to `build.rs`, `rust-toolchain.toml`, or
  `.cargo/config.toml` settings other than the effective rustflags and build targets don't currently invalidate the cache.
- **Proc-macro crate source.** A proc-macro's own source files compile into
  a host dylib, not the test binary, so editing a proc-macro crate won't
  reselect its downstream tests.
- **External state.** Tests that read env vars, filesystem state, or the
  network can change outcome without any source file changing.

When in doubt, `cargo affected collect` to refresh coverage, or skip
cargo-affected and run the full suite.

## Input rules

Coverage can't link a test to a non-Rust input it reads at runtime — an insta
`.snap`, a doc a sync-test compares against, an `include_str!` target — so a
change confined to that input selects no test (see [false
negatives](#false-negatives-tests-skipped-that-should-have-run)). Optional
`[[workspace.metadata.affected.rule]]` tables in `Cargo.toml` close the gap by
mapping input globs to the tests that depend on them (use
`[[package.metadata.affected.rule]]` in a single-crate project):

```toml
# Any `.snap` edit re-runs the integration suite that owns the snapshots.
[[workspace.metadata.affected.rule]]
globs = ["**/*.snap"]
filterset = "binary_id(=mycrate::integration)"

# Doc-sync tests read these inputs at runtime; run that module when any change.
[[workspace.metadata.affected.rule]]
globs = ["README.md", "docs/**/*.md"]
filterset = "test(/readme_sync/)"
```

Each rule pairs `globs` (matched against changed paths) with a nextest
`filterset` (the full [filter-expression
language](https://nexte.st/docs/filtersets/)). When a changed path matches, the
filterset is resolved with `cargo nextest list -E` and its tests are
force-selected — reported under a `config` category distinct from coverage-driven
selection. A Rust-only diff matches no globs and takes the exact prior path, so
the speedup is preserved; the extra `nextest list` runs only on diffs that touch
a configured input. A rule that matches a path but resolves to no tests warns
rather than failing silently. No rules → no change in behavior.

The rules live in `[*.metadata]`, which cargo ignores for the build — so
cargo-affected excludes it from the coverage fingerprint. Editing a rule is
cache-neutral: it doesn't force a re-collect, so you can iterate on rules freely.

Rules are a remedy of last resort, not a substitute for coverage: prefer letting
`collect` map Rust changes. Reach for a rule only for inputs llvm-cov
structurally cannot see, and keep periodic full runs for everything else.

### Optional early test-target selection

For projects with many integration-test binaries, use:

```sh
cargo affected collect -- --workspace --locked
cargo affected run --prune-targets -- --workspace --locked
cargo affected status --prune-targets -- --workspace --locked
```

Ordinary `run` and `status` still use complete Nextest discovery. The
opt-in mode records a target inventory and direct compiler source inputs
during successful full collection, combines file-level coverage with those
inputs, and passes explicit Cargo target selectors **before** Nextest builds
its test binaries. The existing function-range selection and Nextest filters
still choose individual tests inside the candidate targets. Unrelated test
binaries need not be compiled or linked.

Use the same Cargo scope (packages, features, target and filters) for
collection and selection. Existing databases do not need to be cleared:
until a complete new collection records the inventory, the normal discovery
path is used. Changed Cargo target graphs, missing or incomplete baselines,
matched input rules and unknown/non-Rust or recognized compile-time inputs
retain ordinary discovery. Binaries without usable direct dep-info are
always considered. Duplicate target names in a workspace may build more
than one binary, but individual test identities remain package-qualified.

This is still coverage-based test impact analysis, not a complete compiler
dependency graph. Tests generated indirectly by arbitrary compile-time code
or changing external state can escape coverage, as with ordinary affected
selection. Keep periodic full runs; use `run --all` for full qualification.

## Comparison with similar tools

The biggest design choice is *how* a tool decides what changed. The headline
difference vs. [pytest-testmon] (the closest analogue) is that
cargo-affected anchors selection on a git SHA: `collect` records the HEAD
sha alongside the coverage data, and `run` asks git for the diff against
it. testmon is VCS-agnostic — it stores a per-block checksum and compares
the current source's checksums against the stored ones on every test run.

|                         | cargo-affected                                                              | [pytest-testmon]                                                  | [`jest --changedSince`]                              | [Bazel] / [Buck]                       |
| ----------------------- | --------------------------------------------------------------------------- | ----------------------------------------------------------------- | ---------------------------------------------------- | -------------------------------------- |
| Test-to-code mapping    | LLVM source-based coverage                                                  | `coverage.py`                                                     | Static module-import graph                           | Declared `BUILD` deps                  |
| Granularity             | Function-level source line ranges                                           | AST blocks (function / method / class)                            | File                                                 | Target                                 |
| Change detection        | `git diff -U0 <collect_sha>` (text)                                         | AST-block checksum mismatch                                       | `git`/`hg` diff of changed files                     | Build-graph reachability               |
| Uses VCS commit data    | Yes — records HEAD sha at `collect`, diffs against it on every `run`        | No — works independently of VCS                                   | Yes — at runtime only, no stored sha                 | No                                     |
| Persistent state        | SQLite at `target/affected/coverage.db` (per-test line ranges + env fingerprint + collect_sha) | SQLite at `.testmondata` (per-test block checksums)               | None                                                 | Build graph + remote cache             |
| When state updates      | Explicit `cargo affected collect`                                           | Silently after every test run                                     | n/a                                                  | On every build                         |
| Whitespace/comment edits | Count as changes (text diff)                                                | Ignored (checksums stable across formatting)                      | Count (file mtime / diff)                            | Ignored (no source diff)               |
| Env invalidation        | Fingerprint: `Cargo.lock`, workspace `Cargo.toml`s, `rustc -vV`, `RUSTFLAGS`, `CARGO_BUILD_TARGET` | Python version, env vars, installed package versions             | n/a                                                  | Toolchain + declared inputs            |
| Falls back to full run when | Fingerprint mismatch, every recorded `collect_sha` missing from the repo, no coverage yet | DB schema mismatch                                                | No git repo / no merge base                          | n/a                                    |

The trade-off:

- **Anchoring on a SHA** (cargo-affected) means `collect` is a separate,
  explicit step and `run` does cheap text diffs — but it depends on the
  recorded `collect_sha` still being in the repo (any commit reachable by
  the local `.git/` works, including siblings of `HEAD`), and any commit
  since `collect` widens the diff. Whitespace and comment edits look like
  real changes because we diff text, not AST.
- **Recomputing checksums every run** (testmon) is VCS-agnostic and
  ignores cosmetic edits, at the cost of reparsing all source on every
  invocation and updating the DB on every run.
- **Static-graph approaches** ([jest], [Bazel], [Buck]) skip dynamic
  coverage entirely — fast and deterministic, but conservative on
  reflection, plugin loading, and runtime dispatch, where coverage-based
  tools see the actual edges.

### Why git instead of content hashes

The obvious alternative — testmon's design — is to hash each item and
rerun any test whose dependencies' hashes changed. We track line ranges
instead because of coordinates: stored data is keyed to OLD-side line
numbers, and after any edit those don't point at the same code in the
working tree.

Bridging the two coordinate systems takes either:

- A diff in OLD-side coordinates (`git diff -U0 <collect_sha>`,
  language-agnostic), or
- An AST parse to re-find each item in current source by stable
  identity and rehash (`syn` for Rust).

Tests themselves don't need stable identity — nextest gives canonical
names, and "rerun any test in a file that changed" is a fine
concession. The coordinate problem is on the *source* side, where
dropping git means choosing between a parser and a precision drop:

|                                    | Precision | Needs parser | Needs git |
| ---------------------------------- | --------- | ------------ | --------- |
| Line ranges + `git diff` (today)   | Function  | No           | Yes       |
| Per-file content hash              | File      | No           | No        |
| Per-item content hash via `syn`    | Function  | Yes          | No        |

Git is the cheapest bridge that keeps function-level precision without
a parser. If the git dependency becomes a real constraint, per-item
hashes via `syn` are the natural next step — strictly more work, but
VCS-agnostic and robust to whitespace and comment edits.

[pytest-testmon]: https://testmon.org/
[`jest --changedSince`]: https://jestjs.io/docs/cli#--changedsince
[Bazel]: https://bazel.build/
[Buck]: https://buck2.build/
[jest]: https://jestjs.io/

## License

Dual-licensed under MIT or Apache-2.0 at your option.
