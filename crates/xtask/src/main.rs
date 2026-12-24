//! `cargo xtask <task>`: the one definition of the checks that people, agents,
//! the Claude Code stop hook and CI all run. It has no dependencies so it builds
//! in about a second and never adds to the lock file.

mod comments;

use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

const USAGE: &str = "\
cargo xtask <task> [args]

Tasks:
  check             fmt --check, lint and test: run this before you finish a change
  ci                check, then doc and deny: everything CI runs
  fmt [--check]     format the workspace, or only report unformatted files
  lint [args]       clippy on every target with warnings denied
  test [args]       nextest when installed, otherwise cargo test; args pass through
  doc               build rustdoc with warnings denied
  deny              cargo-deny: advisories, bans, licenses and sources
  new-crates <ref>  list crates in Cargo.lock that are absent from <ref>'s Cargo.lock
";

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let task = args.next().and_then(|task| task.into_string().ok()).unwrap_or_default();
    let rest: Vec<OsString> = args.collect();
    let outcome = match task.as_str() {
        "check" => check_toolchain().and_then(|()| fmt(true)).and_then(|()| lint(&[])).and_then(|()| test(&[])),
        "ci" => check_toolchain()
            .and_then(|()| fmt(true))
            .and_then(|()| lint(&[]))
            .and_then(|()| test(&[]))
            .and_then(|()| doc())
            .and_then(|()| deny()),
        "fmt" => fmt(rest.iter().any(|arg| arg == "--check")),
        "lint" => check_toolchain().and_then(|()| lint(&rest)),
        "test" => check_toolchain().and_then(|()| test(&rest)),
        "doc" => doc(),
        "deny" => deny(),
        "new-crates" => match rest.first().and_then(|base| base.to_str()) {
            Some(base) => new_crates(base),
            None => Err("new-crates needs a git ref, for example `cargo xtask new-crates origin/main`".to_string()),
        },
        "" | "help" | "--help" | "-h" => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        other => Err(format!("unknown task `{other}`\n\n{USAGE}")),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::FAILURE
        }
    }
}

/// The workspace root: two levels above this crate's manifest.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// The cargo that invoked us, so every step uses the same toolchain.
fn cargo() -> Command {
    let mut command = Command::new(env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo")));
    command.current_dir(root());
    // INVARIANT: ring's build script watches these; leaking `cargo run`'s values rebuilds it and its dependents.
    for (name, _) in env::vars_os().filter(|(name, _)| is_package_variable(name)) {
        command.env_remove(name);
    }
    command
}

fn is_package_variable(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| name.starts_with("CARGO_PKG_") || name.starts_with("CARGO_MANIFEST_"))
}

fn run(step: &str, command: &mut Command) -> Result<(), String> {
    eprintln!("xtask: {step}");
    let status = command.status().map_err(|err| format!("{step}: could not start: {err}"))?;
    if status.success() { Ok(()) } else { Err(format!("{step} failed")) }
}

/// Fails when the active compiler is not the one `rust-toolchain.toml` pins.
/// A cargo installed outside rustup (Homebrew, a distro package) ignores that
/// file, so without this check a drifted toolchain goes unnoticed until CI.
fn check_toolchain() -> Result<(), String> {
    let pin_file = root().join("rust-toolchain.toml");
    let text = std::fs::read_to_string(&pin_file).map_err(|err| format!("{}: {err}", pin_file.display()))?;
    let pinned = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("channel"))
        .filter_map(|rest| rest.trim_start().strip_prefix('='))
        .map(|value| value.trim().trim_matches('"').to_string())
        .next()
        .ok_or_else(|| format!("{}: no `channel` entry", pin_file.display()))?;
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let output = Command::new(rustc).arg("--version").output().map_err(|err| format!("rustc --version: {err}"))?;
    let version = String::from_utf8_lossy(&output.stdout);
    let active = version.split_whitespace().nth(1).unwrap_or_default();
    if active == pinned {
        Ok(())
    } else {
        Err(format!(
            "rustc {active} is active but rust-toolchain.toml pins {pinned}. \
             Use the rustup-managed cargo (put ~/.cargo/bin ahead of any other cargo on PATH) \
             and run `rustup toolchain install {pinned}`."
        ))
    }
}

fn fmt(check: bool) -> Result<(), String> {
    let mut command = cargo();
    command.args(["fmt", "--all"]);
    if check {
        command.arg("--check");
    }
    run(if check { "cargo fmt --check" } else { "cargo fmt" }, &mut command)
}

fn lint(extra: &[OsString]) -> Result<(), String> {
    comments::check()?;
    let mut command = cargo();
    command.args(["clippy", "--workspace", "--locked", "--all-targets", "--message-format=short"]).args(extra);
    // `build.warnings` fails the build on any warning without changing RUSTFLAGS,
    // so it does not invalidate the artifacts a plain `cargo check` produced.
    command.env("CARGO_BUILD_WARNINGS", "deny");
    run("cargo clippy (warnings denied)", &mut command)
}

fn has_nextest() -> bool {
    cargo().args(["nextest", "--version"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|status| status.success())
}

fn test(extra: &[OsString]) -> Result<(), String> {
    let mut command = cargo();
    // INVARIANT: tests set this themselves; an exported value would stop those that use a loopback provider.
    command.env_remove("RSIM_OFFLINE");
    if has_nextest() {
        command.args(["nextest", "run", "--workspace", "--locked"]);
        if env::var_os("CI").is_some() {
            command.args(["--profile", "ci"]);
        }
        command.args(extra);
        run("cargo nextest run", &mut command)
    } else {
        eprintln!("xtask: cargo-nextest is not installed; falling back to the slower `cargo test`");
        command.args(["test", "--workspace", "--locked"]).args(extra);
        run("cargo test", &mut command)
    }
}

fn doc() -> Result<(), String> {
    let mut command = cargo();
    command.args(["doc", "--workspace", "--locked", "--no-deps"]).env("RUSTDOCFLAGS", "-D warnings");
    run("cargo doc (warnings denied)", &mut command)
}

fn deny() -> Result<(), String> {
    let mut command = cargo();
    command.args(["deny", "--locked", "check"]);
    run("cargo deny check", &mut command).map_err(|err| format!("{err} (install with `cargo install --locked cargo-deny`)"))
}

/// Names of the third-party crates recorded in a `Cargo.lock`. Workspace members
/// have no `source` line and are left out.
fn lock_names(lock: &str) -> BTreeSet<String> {
    lock.split("[[package]]")
        .filter(|package| package.lines().any(|line| line.starts_with("source = ")))
        .filter_map(|package| package.lines().find_map(|line| line.strip_prefix("name = ")))
        .map(|name| name.trim().trim_matches('"').to_string())
        .collect()
}

/// Prints the crates this checkout adds to the lock file relative to `base`.
/// Reviewers read this list: a new name is new code that runs at build time.
fn new_crates(base: &str) -> Result<(), String> {
    let output = Command::new("git")
        .current_dir(root())
        .args(["show", &format!("{base}:Cargo.lock")])
        .output()
        .map_err(|err| format!("git show: {err}"))?;
    if !output.status.success() {
        return Err(format!("git show {base}:Cargo.lock failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    let before = lock_names(&String::from_utf8_lossy(&output.stdout));
    let lock_file = root().join("Cargo.lock");
    let after = lock_names(&std::fs::read_to_string(&lock_file).map_err(|err| format!("{}: {err}", lock_file.display()))?);
    let added: Vec<&String> = after.difference(&before).collect();
    if added.is_empty() {
        println!("No new crates relative to {base}.");
    } else {
        println!("New crates relative to {base} ({}):", added.len());
        for name in added {
            println!("- {name} (https://crates.io/crates/{name})");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{cargo, lock_names};

    #[test]
    fn nested_cargo_does_not_inherit_this_package_environment() {
        let command = cargo();
        for name in ["CARGO_PKG_NAME", "CARGO_PKG_VERSION_MAJOR", "CARGO_MANIFEST_DIR"] {
            assert!(std::env::var_os(name).is_some(), "cargo sets {name} for tests");
            assert!(command.get_envs().any(|(key, value)| key == name && value.is_none()), "{name} leaks");
        }
    }

    #[test]
    fn lock_names_lists_registry_crates_once_and_skips_workspace_members() {
        let lock = concat!(
            "[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://example.test/index\"\n\n",
            "[[package]]\nname = \"serde\"\nversion = \"2.0.0\"\nsource = \"registry+https://example.test/index\"\n\n",
            "[[package]]\nname = \"xtask\"\nversion = \"0.0.0\"\n\n",
            "[[package]]\nname = \"tokio\"\nversion = \"1.0.0\"\nsource = \"registry+https://example.test/index\"\n",
        );
        let names: Vec<String> = lock_names(lock).into_iter().collect();
        assert_eq!(names, ["serde", "tokio"]);
    }
}
