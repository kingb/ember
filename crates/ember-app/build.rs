//! Embeds the git short hash + commit count at build time, so the About page can
//! show Version / Build / Commit (Ghostty-style). Falls back to "unknown"/"0" when
//! not a git checkout or git is unavailable — the build must never fail on this.

use std::process::Command;

fn main() {
    let hash = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    let count = git(&["rev-list", "--count", "HEAD"]).unwrap_or_else(|| "0".to_string());
    println!("cargo:rustc-env=EMBER_GIT_HASH={hash}");
    println!("cargo:rustc-env=EMBER_GIT_COUNT={count}");
    // Re-run when HEAD moves so the embedded hash stays current.
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs");
    embed_windows_icon();
}

/// Windows: compile `assets/icon.rc` into the exe so Explorer, taskbar pins and
/// the Start menu show Ember's icon (the runtime `set_window_icon` only covers
/// a live window). `embed-resource` finds `rc.exe` through the Windows SDK on
/// MSVC (it is usually not on PATH outside a Visual Studio developer prompt)
/// and uses mingw `windres` on GNU, cross builds included. Best-effort like the
/// git stamp: a missing resource compiler warns, never fails the build.
fn embed_windows_icon() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/icon.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    match embed_resource::compile("assets/icon.rc", embed_resource::NONE) {
        embed_resource::CompilationResult::Ok | embed_resource::CompilationResult::NotWindows => {}
        embed_resource::CompilationResult::NotAttempted(why) => {
            println!("cargo:warning=exe will have no icon: {why}");
        }
        embed_resource::CompilationResult::Failed(why) => {
            panic!("compiling assets/icon.rc failed: {why}");
        }
    }
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}
