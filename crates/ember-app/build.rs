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
/// a live window). GNU targets use mingw `windres`; MSVC targets use `rc.exe`.
/// Best-effort like the git stamp: a missing resource compiler warns, never
/// fails the build.
fn embed_windows_icon() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/icon.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let gnu = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu");
    let (obj, ok) = if gnu {
        let obj = out.join("icon.o");
        let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        let ok = [format!("{arch}-w64-mingw32-windres"), "windres".to_string()]
            .iter()
            .any(|w| {
                Command::new(w)
                    .args([
                        "--input",
                        "assets/icon.rc",
                        "--output-format=coff",
                        "--output",
                    ])
                    .arg(&obj)
                    .status()
                    .is_ok_and(|s| s.success())
            });
        (obj, ok)
    } else {
        let obj = out.join("icon.res");
        let ok = Command::new("rc.exe")
            .args(["/nologo", "/fo"])
            .arg(&obj)
            .arg("assets/icon.rc")
            .status()
            .is_ok_and(|s| s.success());
        (obj, ok)
    };
    if ok {
        println!("cargo:rustc-link-arg-bins={}", obj.display());
    } else {
        println!("cargo:warning=no Windows resource compiler found; exe will have no icon");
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
