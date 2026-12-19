//! Launching a pane into WSL (`shell = "wsl.exe"` on Windows).
//!
//! `wsl.exe` is a Windows program, so two things a native shell gets for free
//! need bridging:
//!
//! - **Working directory.** Pane cwds reported by the Linux shell (OSC 1337
//!   `CurrentDir`) are Linux paths (`/home/me/proj`) that mean nothing to the
//!   Windows process cwd. They go to `wsl.exe --cd` instead; the Windows-side
//!   cwd is just `%USERPROFILE%`.
//! - **Environment.** Windows env vars only cross into WSL when listed in
//!   `WSLENV`. Ember's TERM/COLORTERM/TERM_PROGRAM and any per-pane extras are
//!   appended to it (path-valued ones with the `/p` translate flag).
//!
//! With shell integration on, a small `sh` wrapper looks up the user's login
//! shell. For bash it runs `bash --rcfile <ember rc> -i`, so OSC 133/633/1337
//! marks (cwd, command line, prompt) flow back exactly as for a native bash
//! pane, which is what session restore needs to reopen each pane where it
//! was. Any other shell (zsh, fish, ash on Alpine) starts as a login shell
//! with no integration, as plain `wsl.exe` would start it.

use std::path::Path;

use portable_pty::CommandBuilder;

/// Whether `program` launches WSL (`wsl`, `wsl.exe`, or a path to either).
pub fn is_wsl(program: &str) -> bool {
    let base = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    base == "wsl" || base == "wsl.exe"
}

/// Env var naming the integration rcfile; forwarded with `/p` so WSL sees it
/// as a Linux path (`/mnt/c/...`) whatever the automount root is.
const RC_ENV: &str = "EMBER_BASH_RC";

/// The full `wsl.exe` argument list for one pane.
///
/// `user_args` are the configured `args`; a leading `~` (the `wsl ~`
/// shorthand) is folded into `--cd ~`. An explicit `cwd` (split inheritance,
/// session restore) overrides any configured `--cd`. Integration is skipped
/// when the user's args already name a command (`-e`/`--exec`/`--`), since
/// then there is no interactive bash of ours to hook.
pub fn build_args(user_args: &[String], cwd: Option<&str>, integration: bool) -> Vec<String> {
    let mut user: Vec<String> = user_args.to_vec();
    if user.first().map(String::as_str) == Some("~") {
        user.remove(0);
    }
    let user_cd = user.iter().position(|a| a == "--cd" || a == "--cwd");
    let mut out = Vec::new();
    match (cwd, user_cd) {
        (Some(dir), Some(i)) => {
            user.drain(i..(i + 2).min(user.len()));
            out.extend(["--cd".to_string(), dir.to_string()]);
        }
        (Some(dir), None) => out.extend(["--cd".to_string(), dir.to_string()]),
        (None, Some(_)) => {}
        (None, None) => out.extend(["--cd".to_string(), "~".to_string()]),
    }
    let runs_command = names_command(&user);
    out.extend(user);
    if integration && !runs_command {
        out.extend([
            "-e".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            LAUNCH_SCRIPT.to_string(),
        ]);
    }
    out
}

/// The Linux-side launcher for an integrated pane (`sh -c`). It finds the
/// user's login shell from the passwd database (falling back to `$SHELL`,
/// then `/bin/sh`). bash gets Ember's rcfile when that file is readable;
/// anything else, or an rcfile that did not translate into WSL (a UNC
/// `%TEMP%`, an un-mounted drive), starts as a plain login shell.
const LAUNCH_SCRIPT: &str = concat!(
    r#"p=$(getent passwd "$(id -un)" 2>/dev/null); s=${p##*:}; "#,
    r#"[ -x "$s" ] || s=${SHELL:-/bin/sh}; "#,
    r#"case "$s" in */bash) [ -r "$EMBER_BASH_RC" ] && exec "$s" --rcfile "$EMBER_BASH_RC" -i;; esac; "#,
    r#"exec "$s" -l"#,
);

/// Whether `wsl.exe` args already name a command to run, so there is no
/// interactive shell of ours to start. That is `-e`/`--exec`/`--`, or the
/// first argument that is neither an option nor an option's value: wsl.exe
/// runs everything from there as a command line (`wsl.exe tmux`).
fn names_command(args: &[String]) -> bool {
    // wsl.exe options that take a value as the next argument.
    const WITH_VALUE: &[&str] = &[
        "-d",
        "--distribution",
        "--distribution-id",
        "-u",
        "--user",
        "--cd",
        "--cwd",
        "--shell-type",
    ];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-e" | "--exec" | "--" => return true,
            opt if WITH_VALUE.contains(&opt) => {
                it.next();
            }
            opt if opt.starts_with('-') => {}
            _ => return true,
        }
    }
    false
}

/// The `WSLENV` value forwarding `names` (plus anything already listed).
/// A name whose value is a Windows absolute path gets `/p` (path translate).
pub fn wslenv(existing: Option<&str>, vars: &[(String, String)]) -> String {
    let mut parts: Vec<String> = existing
        .unwrap_or("")
        .split(':')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    for (k, v) in vars {
        let b = v.as_bytes();
        let is_win_path = b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/');
        let entry = if is_win_path {
            format!("{k}/p")
        } else {
            k.clone()
        };
        let taken = parts
            .iter()
            .any(|p| p.split('/').next() == Some(k.as_str()));
        if !taken {
            parts.push(entry);
        }
    }
    parts.join(":")
}

/// Configure `cmd` (already `CommandBuilder::new("wsl.exe")`) for one pane.
/// `env` is every var Ember sets for the pane; all are forwarded via WSLENV.
pub fn configure(
    cmd: &mut CommandBuilder,
    user_args: &[String],
    cwd: Option<&Path>,
    integration: bool,
    mut env: Vec<(String, String)>,
) {
    let cwd = cwd.map(|p| p.to_string_lossy().into_owned());
    let mut integration = integration;
    if integration {
        match crate::shell_integration::prepare_bash_wsl(
            &crate::shell_integration::integration_dir(),
        ) {
            Ok(rc) => env.push((RC_ENV.to_string(), rc.to_string_lossy().into_owned())),
            Err(_) => integration = false,
        }
    }
    for a in build_args(user_args, cwd.as_deref(), integration) {
        cmd.arg(a);
    }
    let existing = std::env::var("WSLENV").ok();
    cmd.env("WSLENV", wslenv(existing.as_deref(), &env));
    for (k, v) in env {
        cmd.env(k, v);
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        cmd.cwd(home);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn detects_wsl() {
        assert!(is_wsl("wsl.exe"));
        assert!(is_wsl("WSL"));
        assert!(is_wsl(r"C:\Windows\System32\wsl.exe"));
        assert!(!is_wsl("pwsh.exe"));
        assert!(!is_wsl("/bin/bash"));
    }

    #[test]
    fn default_args_start_home_with_integration() {
        let a = build_args(&s(&["~"]), None, true);
        assert_eq!(&a[..2], &s(&["--cd", "~"])[..]);
        assert_eq!(&a[2..4], &s(&["-e", "sh"])[..]);
    }

    #[test]
    fn explicit_cwd_overrides_configured_cd_and_keeps_distro() {
        let a = build_args(
            &s(&["-d", "Ubuntu", "--cd", "/tmp"]),
            Some("/home/me/p"),
            false,
        );
        assert_eq!(a, s(&["--cd", "/home/me/p", "-d", "Ubuntu"]));
    }

    #[test]
    fn user_command_disables_integration() {
        let a = build_args(&s(&["-e", "htop"]), None, true);
        assert_eq!(a, s(&["--cd", "~", "-e", "htop"]));
    }

    #[test]
    fn a_plain_command_in_args_disables_integration() {
        // `wsl.exe tmux` runs tmux; appending `-e sh -c ...` would hand
        // tmux a bogus `-e`.
        let a = build_args(&s(&["tmux"]), None, true);
        assert_eq!(a, s(&["--cd", "~", "tmux"]));
        let a = build_args(&s(&["-d", "Ubuntu", "htop", "-d", "2"]), None, true);
        assert_eq!(a, s(&["--cd", "~", "-d", "Ubuntu", "htop", "-d", "2"]));
    }

    #[test]
    fn option_values_are_not_mistaken_for_commands() {
        assert!(!names_command(&s(&["-d", "Ubuntu", "-u", "root"])));
        assert!(!names_command(&s(&[
            "--distribution",
            "Debian",
            "--system"
        ])));
        assert!(!names_command(&s(&["--shell-type", "login"])));
        assert!(names_command(&s(&["--", "ls"])));
        assert!(names_command(&s(&["-u", "me", "vim"])));
        let a = build_args(&s(&["-d", "Ubuntu"]), None, true);
        assert_eq!(&a[a.len() - 4..a.len() - 1], &s(&["-e", "sh", "-c"])[..]);
    }

    #[test]
    fn launch_script_parses_and_picks_the_login_shell() {
        // Syntax-check with sh when available (always on CI Linux/macOS).
        if let Ok(st) = std::process::Command::new("sh")
            .args(["-n", "-c", LAUNCH_SCRIPT])
            .status()
        {
            assert!(st.success(), "launch script has a sh syntax error");
        }
        // bash gets the rcfile only when it is readable; every shell
        // otherwise falls through to a plain login shell.
        assert!(LAUNCH_SCRIPT.contains(r#"*/bash) [ -r "$EMBER_BASH_RC" ] && exec"#));
        assert!(LAUNCH_SCRIPT.ends_with(r#"exec "$s" -l"#));
    }

    #[test]
    fn wslenv_appends_and_flags_paths() {
        let v = wslenv(
            Some("FOO:TERM"),
            &[
                ("TERM".into(), "xterm-256color".into()),
                ("EMBER_BASH_RC".into(), r"C:\Users\me\rc".into()),
                ("FOO_ID".into(), "123-s1".into()),
            ],
        );
        assert_eq!(v, "FOO:TERM:EMBER_BASH_RC/p:FOO_ID");
    }
}
