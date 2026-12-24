//! Workspace automation runner for linting, testing, and benchmarking `ExplorerRS`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let task = args.next();
    if let Some(extra) = args.next() {
        bail!("unexpected extra argument `{}`", extra.to_string_lossy());
    }

    let root = workspace_root()?;
    match task.as_deref().and_then(OsStr::to_str) {
        Some("lint") => run_lint(&root),
        Some("test") => run_test(&root),
        Some("bench") => run_bench(&root),
        Some(other) => {
            bail!("unknown xtask subcommand `{other}`; expected one of: lint, test, bench")
        }
        None => bail!("missing xtask subcommand; expected one of: lint, test, bench"),
    }
}

fn workspace_root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .context("xtask manifest directory has no parent workspace root")
}

fn run_lint(root: &Path) -> Result<()> {
    run_cargo(root, &["fmt", "--all", "--", "--check"])?;
    run_cargo(
        root,
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--locked",
            "--",
            "-D",
            "warnings",
        ],
    )
}

fn run_test(root: &Path) -> Result<()> {
    run_cargo(root, &["test", "--workspace", "--all-features", "--locked"])?;
    run_cargo(root, &["test", "--workspace", "--doc", "--locked"])
}

fn run_bench(root: &Path) -> Result<()> {
    run_cargo(root, &["bench", "--workspace", "--locked"])
}

fn run_cargo(root: &Path, args: &[&str]) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let status = Command::new(&cargo)
        .current_dir(root)
        .args(args)
        .status()
        .with_context(|| format!("failed to spawn `cargo {}`", args.join(" ")))?;

    if !status.success() {
        bail!("`cargo {}` failed with status {status}", args.join(" "));
    }

    Ok(())
}
