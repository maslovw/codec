use std::path::Path;
use std::process::Command;

/// Stamps build identity into environment variables that `main.rs` reads with `env!`,
/// producing a version string of the form `<git commit hash>_<build date>_<build time>`.
fn main() {
    println!("cargo:rustc-env=CODEC_GIT_HASH={}", git_hash());

    // UTC, so two builds on different machines are directly comparable.
    let now = chrono::Utc::now();
    println!("cargo:rustc-env=CODEC_BUILD_DATE={}", now.format("%Y-%m-%d"));
    println!("cargo:rustc-env=CODEC_BUILD_TIME={}", now.format("%H:%M:%S"));

    // Emitting any rerun-if-changed replaces cargo's default (rerun on any package file
    // change), so `src` has to be listed explicitly or the stamp would go stale on every
    // source edit. The git files are watched so that committing alone — with no source
    // change — still refreshes the recorded hash.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");
    if Path::new(".git/HEAD").exists() {
        println!("cargo:rerun-if-changed=.git/HEAD");
        println!("cargo:rerun-if-changed=.git/refs");
    }
}

/// The abbreviated commit hash, suffixed with `-dirty` when the working tree has
/// uncommitted changes — a binary built from a dirty tree is not the commit it names, and
/// that is exactly the case where a version string most needs to say so.
///
/// Returns `nogit` when there is no repository or git is unavailable. That is a normal
/// state (building from a tarball, or before `git init`), not an error, so it must not
/// fail the build.
fn git_hash() -> String {
    let hash = match Command::new("git").args(["rev-parse", "--short=12", "HEAD"]).output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => return "nogit".to_string(),
    };

    if hash.is_empty() {
        return "nogit".to_string();
    }

    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .map(|out| out.status.success() && !out.stdout.is_empty())
        .unwrap_or(false);

    if dirty {
        format!("{}-dirty", hash)
    } else {
        hash
    }
}
