//! LLVM profile persistence modes. Continuous mode maps relocated counters
//! into a raw profile, so terminating a process need not run exit handlers.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ProfileMode {
    #[default]
    Exit,
    Continuous,
}

impl ProfileMode {
    pub(crate) fn from_flag(continuous: bool) -> Self {
        if continuous {
            Self::Continuous
        } else {
            Self::Exit
        }
    }

    pub(crate) fn check_platform(self) -> Result<()> {
        if self == Self::Continuous && !cfg!(target_os = "linux") {
            bail!("continuous coverage is currently validated only on native Linux");
        }
        Ok(())
    }

    pub(crate) fn fingerprint(self) -> &'static [u8] {
        match self {
            Self::Exit => b"executable-maps-v3",
            Self::Continuous => b"executable-maps-v3-continuous",
        }
    }

    pub(crate) fn runner(self) -> &'static str {
        match self {
            Self::Exit => "runner-shim",
            Self::Continuous => "runner-shim-continuous",
        }
    }

    pub(crate) fn profile_name(self) -> &'static str {
        match self {
            Self::Exit => "%p-%m.profraw",
            Self::Continuous => "%p-%m%c.profraw",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Exit => &["-C", "instrument-coverage"],
            Self::Continuous => &[
                "-C",
                "instrument-coverage",
                "-C",
                "llvm-args=-runtime-counter-relocation",
            ],
        }
    }
}

/// The rustflags cargo would build the test binaries with, from every source
/// cargo reads them from.
///
/// Cargo's sources are mutually exclusive — `CARGO_ENCODED_RUSTFLAGS`, then
/// `RUSTFLAGS`, then `target.<triple>` / `target.<cfg>.rustflags`, then
/// `build.rustflags` — and only the first one present is used. Collect has to
/// set one of the environment variables to add `-C instrument-coverage`, which
/// would silently shadow any flags from `.cargo/config.toml`; resolving them
/// here and carrying them along keeps the instrumented build compiling the
/// same code `run` and `status` see (#184).
///
/// Config discovery starts at `project_root`, the directory every cargo child
/// runs in. The target is the one cargo would build for: `--target` in the
/// passthrough, else `build.target` / `CARGO_BUILD_TARGET`, else the host —
/// which is also what `target.<cfg>` tables are matched against. Several
/// targets with different flags can't share one environment variable, so that
/// case errors rather than instrumenting some of them with the wrong flags.
///
/// Cargo merges `CARGO_BUILD_RUSTFLAGS` with the config files'
/// `build.rustflags` (file values first, as for every array config value),
/// where cargo-config2 replaces the file value; [`BuildRustflagsMerge`]
/// restores cargo's merge.
///
/// cargo-config2 doesn't follow cargo's config `include`, so a setting that
/// reaches cargo only through an included file is rejected up front by
/// [`reject_included_build_settings`] rather than silently dropped — unless
/// `CARGO_ENCODED_RUSTFLAGS` or `RUSTFLAGS` is set. Cargo then ignores every
/// config-file rustflags source, included or not, and cargo-config2 resolves
/// the environment variable the same way, so there is nothing to drop.
pub(crate) fn resolve_user_rustflags(
    project_root: &Path,
    nextest_args: &[String],
) -> Result<Vec<String>> {
    let env_overrides_config = std::env::var_os("CARGO_ENCODED_RUSTFLAGS").is_some()
        || std::env::var_os("RUSTFLAGS").is_some();
    let cli_targets = cli_targets(nextest_args);
    let config = cargo_config2::Config::load_with_cwd(project_root)
        .context("failed to load cargo configuration")?;
    let targets = config
        .build_target_for_config(cli_targets.iter().map(String::as_str))
        .context("failed to resolve the build target")?;
    if !env_overrides_config {
        let target_fixed =
            !cli_targets.is_empty() || std::env::var_os("CARGO_BUILD_TARGET").is_some();
        let triples: Vec<String> = targets.iter().map(|t| t.triple().to_string()).collect();
        let probe = load_build_tier_probe(project_root)?;
        let mut build_tier_used = false;
        for target in &targets {
            build_tier_used |= uses_build_tier(&probe, target)
                .with_context(|| format!("failed to resolve rustflags for {}", target.triple()))?;
        }
        reject_included_build_settings(
            project_root,
            &IncludeGuard {
                target_fixed,
                triples: &triples,
                build_tier_used,
            },
        )?;
    }
    let build_merge = BuildRustflagsMerge::load(project_root, env_overrides_config)?;
    let mut resolved: Option<Vec<String>> = None;
    for target in targets {
        let flags = match &build_merge {
            Some(merge) => merge.rustflags(&target),
            None => config
                .rustflags(&target)
                .map(|f| f.map(|f| f.flags).unwrap_or_default())
                .map_err(anyhow::Error::from),
        }
        .with_context(|| format!("failed to resolve rustflags for {}", target.triple()))?;
        match &resolved {
            None => resolved = Some(flags),
            Some(prev) if *prev == flags => {}
            Some(prev) => bail!(
                "the build targets resolve to different rustflags ({prev:?} vs {flags:?}); \
                 collect passes one set to every target, so run it once per target"
            ),
        }
    }
    Ok(resolved.unwrap_or_default())
}

/// Restores cargo's merge of `CARGO_BUILD_RUSTFLAGS` into the build tier.
///
/// cargo-config2 0.1.45 lets the variable replace the config files'
/// `build.rustflags`; cargo appends the variable's flags to the file value
/// instead. The merge only matters when the build tier is the one cargo uses —
/// any `target.<triple>` / `target.<cfg>` rustflags win outright and leave
/// both build-level sources unread. So `probe` resolves with the variable
/// replaced by [`BUILD_TIER_PROBE`]: a target whose flags come back as exactly
/// that marker uses the build tier, and gets `file` followed by `env`.
struct BuildRustflagsMerge {
    probe: cargo_config2::Config,
    file: Vec<String>,
    env: Vec<String>,
}

/// A rustflag no config writes, standing in for `CARGO_BUILD_RUSTFLAGS` so
/// [`BuildRustflagsMerge`] can tell which tier cargo-config2 picked.
const BUILD_TIER_PROBE: &str = "--cfg=cargo_affected_build_tier_probe";

impl BuildRustflagsMerge {
    /// `None` unless `CARGO_BUILD_RUSTFLAGS` is set and read: with `RUSTFLAGS`
    /// or `CARGO_ENCODED_RUSTFLAGS` set (`env_overrides_config`), cargo reads
    /// neither build-level source.
    fn load(project_root: &Path, env_overrides_config: bool) -> Result<Option<Self>> {
        let env = match std::env::var_os("CARGO_BUILD_RUSTFLAGS") {
            Some(flags) if !env_overrides_config => flags
                .into_string()
                .map_err(|_| anyhow::anyhow!("CARGO_BUILD_RUSTFLAGS is not valid UTF-8"))?,
            _ => return Ok(None),
        };
        let env_without =
            || std::env::vars_os().filter(|(k, _)| k.as_os_str() != "CARGO_BUILD_RUSTFLAGS");
        let load = |options| {
            cargo_config2::Config::load_with_options(project_root, options)
                .context("failed to load cargo configuration")
        };
        let file = load(cargo_config2::ResolveOptions::default().env(env_without()))?
            .build
            .rustflags
            .map(|f| f.flags)
            .unwrap_or_default();
        Ok(Some(Self {
            probe: load_build_tier_probe(project_root)?,
            file,
            env: env.split_whitespace().map(str::to_string).collect(),
        }))
    }

    fn rustflags(&self, target: &cargo_config2::TargetTripleRef<'_>) -> Result<Vec<String>> {
        let flags = self
            .probe
            .rustflags(target)?
            .map(|f| f.flags)
            .unwrap_or_default();
        Ok(merge_build_tier(flags, &self.file, &self.env))
    }
}

/// The cargo config with [`BUILD_TIER_PROBE`] in place of
/// `CARGO_BUILD_RUSTFLAGS`, so a target whose resolved flags are exactly the
/// probe is one cargo builds with the build tier (see [`uses_build_tier`]).
fn load_build_tier_probe(project_root: &Path) -> Result<cargo_config2::Config> {
    let env = std::env::vars_os()
        .filter(|(k, _)| k.as_os_str() != "CARGO_BUILD_RUSTFLAGS")
        .chain([("CARGO_BUILD_RUSTFLAGS".into(), BUILD_TIER_PROBE.into())]);
    cargo_config2::Config::load_with_options(
        project_root,
        cargo_config2::ResolveOptions::default().env(env),
    )
    .context("failed to load cargo configuration")
}

/// Whether cargo builds `target` with the build tier (`build.rustflags` /
/// `CARGO_BUILD_RUSTFLAGS`) rather than a `target.<triple>` / `target.<cfg>`
/// tier, judged from the config [`load_build_tier_probe`] returns. Only
/// meaningful when neither `RUSTFLAGS` nor `CARGO_ENCODED_RUSTFLAGS` is set.
fn uses_build_tier(
    probe: &cargo_config2::Config,
    target: &cargo_config2::TargetTripleRef<'_>,
) -> Result<bool> {
    let flags = probe
        .rustflags(target)?
        .map(|f| f.flags)
        .unwrap_or_default();
    Ok(flags == [BUILD_TIER_PROBE])
}

/// `resolved` — one target's flags with [`BUILD_TIER_PROBE`] standing in for
/// `CARGO_BUILD_RUSTFLAGS` — as cargo would build with: the build tier's
/// `file` and `env` flags when `resolved` is just the probe, else `resolved`
/// unchanged, since a target tier took precedence.
fn merge_build_tier(resolved: Vec<String>, file: &[String], env: &[String]) -> Vec<String> {
    if resolved == [BUILD_TIER_PROBE] {
        file.iter().chain(env).cloned().collect()
    } else {
        resolved
    }
}

/// What decides whether an included config setting can reach the build; see
/// [`reject_included_build_settings`].
struct IncludeGuard<'a> {
    /// `--target` in the passthrough or `CARGO_BUILD_TARGET` decides the
    /// target, so an included `build.target` can't change it.
    target_fixed: bool,
    /// The resolved build targets.
    triples: &'a [String],
    /// Some build target uses the build tier — no `target.*` rustflags from
    /// the conventional config files match it — so an included
    /// `build.rustflags` would reach rustc.
    build_tier_used: bool,
}

/// Errors if a cargo config file `include`s — directly or transitively — a
/// file that sets anything [`resolve_user_rustflags`] reads: `build.rustflags`
/// when some target uses the build tier, `build.target`, or
/// `target.<cfg>.rustflags` / `target.<triple>.rustflags` for one of the
/// resolved build `triples`.
///
/// Cargo (1.94+) merges `include = ["flags.toml"]` /
/// `include = [{ path = "…", optional = true }]` into the including file, but
/// cargo-config2 only loads the conventional config files. Without this check
/// such flags would be missing from the resolved set, and the environment
/// variable collect sets would then mask them from cargo too — the #184 bug
/// again, one indirection further. Includes that set unrelated keys (aliases,
/// `[env]`, …) are fine, and so is an included `build.target` when
/// `target_fixed` — `--target` in the passthrough or `CARGO_BUILD_TARGET`
/// already decides the target, so the file can't change it. So is a
/// `target.<triple>` table for a triple this build doesn't target: cargo never
/// reads it. Nor is an included `build.rustflags` when a `target.*` tier from
/// the conventional files wins for every build target: cargo reads only the
/// first rustflags source present, so it never reads the build tier. An
/// included `target.*` table that would win instead is rejected on its own.
/// `target.<cfg>` tables are always rejected, since telling whether
/// one matches would mean evaluating the cfg. If the target itself comes from
/// an included `build.target`, that file is rejected on its own, so the
/// `triples` resolved without it never let a mismatch through. A missing
/// include is skipped: cargo reports it itself, or ignores it when it's
/// optional.
fn reject_included_build_settings(project_root: &Path, guard: &IncludeGuard<'_>) -> Result<()> {
    for config_path in cargo_config2::Walk::new(project_root) {
        let mut stack = vec![config_path.clone()];
        let mut seen = BTreeSet::new();
        while let Some(path) = stack.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let doc: toml_edit::DocumentMut = text
                .parse()
                .with_context(|| format!("failed to parse {}", path.display()))?;
            if path != config_path {
                if let Some(key) = build_setting_key(&doc, guard) {
                    bail!(
                        "{} sets `{key}` and reaches cargo through `include` in {}; \
                         collect can't resolve rustflags from included config files, so it \
                         would build with different flags than cargo. Move the setting into {}",
                        path.display(),
                        config_path.display(),
                        config_path.display(),
                    );
                }
            }
            let dir = path.parent().unwrap_or(Path::new("."));
            stack.extend(config_includes(&doc).into_iter().map(|p| dir.join(p)));
        }
    }
    Ok(())
}

/// The first key in `doc` that feeds rustflags resolution, if any.
/// `build.rustflags` counts only when some target uses the build tier;
/// `build.target` only when nothing outranking it has fixed the target;
/// a `target.<triple>` table only when the build targets hold its triple.
fn build_setting_key(
    doc: &toml_edit::DocumentMut,
    guard: &IncludeGuard<'_>,
) -> Option<&'static str> {
    let build = doc.get("build");
    if guard.build_tier_used && build.and_then(|b| b.get("rustflags")).is_some() {
        Some("build.rustflags")
    } else if !guard.target_fixed && build.and_then(|b| b.get("target")).is_some() {
        Some("build.target")
    } else if doc
        .get("target")
        .and_then(|t| t.as_table_like())
        .is_some_and(|t| {
            t.iter().any(|(key, v)| {
                v.get("rustflags").is_some()
                    && (key.starts_with("cfg(") || guard.triples.iter().any(|t| t == key))
            })
        })
    {
        Some("target.<triple>.rustflags")
    } else {
        None
    }
}

/// Paths named by a config file's top-level `include`: strings, or tables
/// with a `path` key. Relative paths resolve against the including file's
/// directory.
fn config_includes(doc: &toml_edit::DocumentMut) -> Vec<String> {
    let Some(include) = doc.get("include") else {
        return Vec::new();
    };
    let entry_path = |v: &toml_edit::Value| match v {
        toml_edit::Value::String(s) => Some(s.value().clone()),
        toml_edit::Value::InlineTable(t) => t.get("path")?.as_str().map(str::to_string),
        _ => None,
    };
    if let Some(array) = include.as_array() {
        array.iter().filter_map(entry_path).collect()
    } else if let Some(tables) = include.as_array_of_tables() {
        tables
            .iter()
            .filter_map(|t| t.get("path")?.as_str().map(str::to_string))
            .collect()
    } else {
        Vec::new()
    }
}

/// Values of `--target` in the passthrough, before any `--` (past it, arguments
/// belong to the test binaries).
pub(crate) fn cli_targets(nextest_args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = nextest_args.iter().take_while(|a| a.as_str() != "--");
    while let Some(arg) = iter.next() {
        if let Some(value) = arg.strip_prefix("--target=") {
            out.push(value.to_string());
        } else if arg == "--target" {
            if let Some(value) = iter.next() {
                out.push(value.clone());
            }
        }
    }
    out
}

/// Cargo gives encoded flags precedence. Append instrumentation to the
/// actual effective flags, preserving argument boundaries and caller flags.
pub(crate) struct InstrumentFlags {
    var: &'static str,
    value: String,
}

impl InstrumentFlags {
    pub(crate) fn new(mode: ProfileMode, project_root: &Path, args: &[String]) -> Result<Self> {
        let mut flags = cargo_config2::Flags::from(resolve_user_rustflags(project_root, args)?);
        for flag in mode.args() {
            flags.push(*flag);
        }
        if std::env::var_os("CARGO_ENCODED_RUSTFLAGS").is_some()
            || flags
                .flags
                .iter()
                .any(|flag| flag.contains(char::is_whitespace) || flag.is_empty())
        {
            Ok(Self {
                var: "CARGO_ENCODED_RUSTFLAGS",
                value: flags
                    .encode()
                    .context("rustflag contains encoded flag separator")?,
            })
        } else {
            Ok(Self {
                var: "RUSTFLAGS",
                value: flags.flags.join(" "),
            })
        }
    }

    pub(crate) fn apply(&self, cmd: &mut Command) {
        cmd.env(self.var, &self.value);
    }
}

impl ProfileMode {
    /// Refuse to silently accept a runtime that ignores continuous mode.
    /// Build a tiny independent, dependency-free Cargo target with the same
    /// toolchain/flags and verify its counters after forced termination.
    /// Temporary build outputs are removed on both success and failure.
    pub(crate) fn verify(
        self,
        workspace: &Path,
        state: &Path,
        target: &str,
        flags: &InstrumentFlags,
        llvm_profdata: &Path,
    ) -> Result<()> {
        if self != Self::Continuous {
            return Ok(());
        }
        use anyhow::Context;
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;

        let probe = tempfile::Builder::new()
            .prefix("continuous-probe-")
            .tempdir_in(state)?;
        let manifest = probe.path().join("Cargo.toml");
        let build_dir = probe.path().join("target");
        std::fs::create_dir(probe.path().join("src"))?;
        std::fs::write(
            &manifest,
            "[package]\nname = \"affected-continuous-probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n",
        )?;
        std::fs::write(
            probe.path().join("src/main.rs"),
            r#"
#[inline(never)]
fn continuous_probe_hit() -> u32 { std::hint::black_box(42) }
fn main() {
    println!("{}", continuous_probe_hit());
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
}
"#,
        )?;
        let mut build = Command::new("cargo");
        build
            .args(["build", "--offline", "--manifest-path"])
            .arg(&manifest)
            .arg("--target-dir")
            .arg(&build_dir)
            .arg("--target")
            .arg(target)
            .current_dir(workspace)
            .env(
                "LLVM_PROFILE_FILE",
                probe.path().join("build-%p-%m.profraw"),
            );
        flags.apply(&mut build);
        let output = build
            .output()
            .context("building continuous-profile capability probe")?;
        if !output.status.success() {
            bail!(
                "continuous profile probe build failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let binary = build_dir.join(target).join("debug").join(format!(
            "affected-continuous-probe{}",
            std::env::consts::EXE_SUFFIX
        ));
        let raw = probe.path().join("raw");
        std::fs::create_dir(&raw)?;
        let mut child = Command::new(binary)
            .current_dir(probe.path())
            .env("LLVM_PROFILE_FILE", raw.join(self.profile_name()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting continuous-profile capability probe")?;
        let stdout = child.stdout.take().context("probe stdout missing")?;
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let reader = std::thread::spawn(move || {
            let mut ready = String::new();
            let result = BufReader::new(stdout).read_line(&mut ready).map(|_| ready);
            let _ = sender.send(result);
        });
        let ready = receiver.recv_timeout(std::time::Duration::from_secs(15));
        // Never let normal process exit flush the counters being tested.
        let killed = child.kill();
        let outcome = child
            .wait_with_output()
            .context("reaping continuous-profile capability probe")?;
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("profile probe reader panicked"))?;
        let ready =
            ready.context("timed out waiting for continuous-profile capability probe")??;
        killed.context("terminating continuous-profile capability probe")?;
        if ready.trim() != "42" || outcome.status.success() {
            bail!("continuous profile probe did not reach its kill checkpoint");
        }
        let files = std::fs::read_dir(&raw)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        if files.is_empty() {
            bail!(
                "LLVM continuous profiling did not persist counters before termination: {}",
                String::from_utf8_lossy(&outcome.stderr)
            );
        }
        let text = probe.path().join("profile.txt");
        let merged = Command::new(llvm_profdata)
            .args(["merge", "--sparse", "--text", "--failure-mode=any"])
            .args(files)
            .arg("-o")
            .arg(&text)
            .output()?;
        if !merged.status.success() {
            bail!(
                "continuous profile probe cannot be merged: {}",
                String::from_utf8_lossy(&merged.stderr)
            );
        }
        let profile = std::fs::read_to_string(text)?;
        if !crate::coverage::executed_functions(&profile)?
            .iter()
            .any(|name| name.contains("continuous_probe_hit"))
        {
            bail!("continuous profile probe lost its executed function counter");
        }
        eprintln!("verified continuous LLVM profile persistence after process termination");
        Ok(())
    }
}
