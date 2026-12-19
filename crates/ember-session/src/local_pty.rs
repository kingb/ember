//! `LocalPty` — the v1 [`SessionBackend`] (design §4; ).
//!
//! Spawns a shell in a real PTY (`portable-pty`) and runs a dedicated emulation
//! thread that owns the [`AlacrittyProjection`]. PTY output is parsed into the
//! engine and drained into owned [`GridDelta`]s on the pixel lane; engine query
//! responses (`PtyWrite`) are routed back to the PTY; title/bell/exit surface on
//! the semantic lane. The trait never exposes the fd — zero PTY-ness holds.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use alacritty_terminal::event::{Event as AlacEvent, EventListener};
use ember_core::{
    BackendControl, BackendEvent, BackendHandle, ClipboardOp, ExitStatus, FrameTx, GridDelta,
    GridDims, ScrollAmount, SessionBackend, SessionId, VtProjection, frame_channel,
};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

use crate::projection::AlacrittyProjection;

/// How to launch a local session.
#[derive(Clone, Debug)]
pub struct LocalPtyConfig {
    pub id: SessionId,
    pub dims: GridDims,
    /// Program to run; `None` → `$SHELL`, falling back to `/bin/sh`.
    pub program: Option<String>,
    pub args: Vec<String>,
    /// Working directory; `None` → `$HOME`.
    pub cwd: Option<PathBuf>,
    /// Auto-inject OSC 133 shell integration (zsh/bash) so the exit-status gutter
    /// and jump-to-prompt work without the user editing their rc. Chains the user's
    /// config, never replaces it.
    pub shell_integration: bool,
    /// Answer OSC 52 clipboard READ requests with real clipboard contents.
    /// Off = reply with an empty payload (the safe default; see the config
    /// knob's doc in ember-core).
    pub osc52_read: bool,
    /// Extra environment for the pane. Forwarded into WSL too when the
    /// program is `wsl.exe`.
    pub env: Vec<(String, String)>,
}

impl LocalPtyConfig {
    pub fn new(id: SessionId, dims: GridDims) -> Self {
        Self {
            id,
            dims,
            program: None,
            args: Vec::new(),
            cwd: None,
            shell_integration: true,
            osc52_read: false,
            env: Vec::new(),
        }
    }
}

/// The v1 local-PTY backend.
#[derive(Debug)]
pub struct LocalPty;

impl SessionBackend for LocalPty {
    type Config = LocalPtyConfig;

    fn spawn(config: Self::Config) -> std::io::Result<BackendHandle> {
        let LocalPtyConfig {
            id,
            dims,
            program,
            args,
            cwd,
            shell_integration,
            osc52_read,
            env,
        } = config;

        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize {
                rows: dims.screen_lines,
                cols: dims.columns,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(std::io::Error::other)?;

        let is_default_shell = program.is_none();
        let program = program
            .or_else(|| std::env::var("SHELL").ok().filter(|s| usable_shell_var(s)))
            .unwrap_or_else(default_shell);
        let mut cmd = CommandBuilder::new(program.clone());
        let mut pane_env: Vec<(String, String)> = vec![
            ("TERM".into(), "xterm-256color".into()),
            // Advertise truecolor + identify ourselves (standard TERM_PROGRAM
            // protocol); without COLORTERM, capable apps downgrade to 256 colors.
            ("COLORTERM".into(), "truecolor".into()),
            ("TERM_PROGRAM".into(), "ember".into()),
            (
                "TERM_PROGRAM_VERSION".into(),
                env!("CARGO_PKG_VERSION").into(),
            ),
        ];
        pane_env.extend(env);
        if crate::wsl::is_wsl(&program) {
            crate::wsl::configure(&mut cmd, &args, cwd.as_deref(), shell_integration, pane_env);
        } else {
            if zsh_login(&program, is_default_shell, &args) {
                cmd.arg("-l");
            }
            // Auto-inject OSC 133 shell integration (env + rcfile args), chaining the
            // user's own config. Best-effort: unsupported shells / IO errors → no-op.
            if shell_integration {
                let inj = crate::shell_integration::prepare(
                    &program,
                    &crate::shell_integration::integration_dir(),
                );
                for a in inj.args {
                    cmd.arg(a);
                }
                for (k, v) in inj.env {
                    cmd.env(k, v);
                }
            }
            for a in args {
                cmd.arg(a);
            }
            for (k, v) in pane_env {
                cmd.env(k, v);
            }
            match cwd {
                Some(dir) => cmd.cwd(dir),
                None => {
                    if let Some(home) =
                        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
                    {
                        cmd.cwd(home);
                    }
                }
            }
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(std::io::Error::other)?;
        drop(pair.slave); // let the reader hit EOF when the child exits (macOS-correct)

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(std::io::Error::other)?;
        let writer = pair.master.take_writer().map_err(std::io::Error::other)?;
        let master = pair.master;

        let (ctrl_tx, ctrl_rx) = mpsc::channel::<BackendControl>();
        let (event_tx, event_rx) = mpsc::channel::<BackendEvent>();
        let (frame_tx, frame_rx) = frame_channel();
        // Bounded: when emulation falls behind a firehose (`cat` of a huge
        // file), the reader blocks and the kernel PTY buffer backpressures the
        // child, instead of this queue growing without bound.
        let (itx, irx) = mpsc::sync_channel::<Ev>(EV_QUEUE_CHUNKS);

        // Reader thread: PTY bytes → internal channel.
        {
            let itx = itx.clone();
            thread::spawn(move || reader_loop(reader, itx));
        }
        // Forwarder thread: external control → internal channel (so the
        // emulation thread blocks on a single receiver).
        {
            let itx = itx.clone();
            thread::spawn(move || {
                for msg in ctrl_rx {
                    if itx.send(Ev::Control(msg)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(itx);

        // Writer thread: owns the PTY write side. A foreground process that
        // stops draining input (`^S`, SIGSTOP) blocks THIS thread, not the
        // emulation thread — so rendering and Shutdown keep working.
        let (wtx, wrx) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            let mut writer = writer;
            for buf in wrx {
                if writer.write_all(&buf).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        });

        // Foreground-process-group state (idle shell vs running command), kept
        // current by the emulation thread from the PTY's `tcgetpgrp`.
        let busy = Arc::new(AtomicBool::new(false));

        // Emulation thread: owns the engine.
        {
            let event_tx = event_tx.clone();
            let busy = Arc::clone(&busy);
            thread::spawn(move || {
                emulation_loop(
                    dims, event_tx, frame_tx, irx, wtx, master, child, busy, osc52_read,
                )
            });
        }

        Ok(BackendHandle {
            id,
            control: ctrl_tx,
            frames: frame_rx,
            events: event_rx,
            busy,
        })
    }
}

/// Reader→emulation queue depth, in 8 KB read chunks (~2 MB in flight).
const EV_QUEUE_CHUNKS: usize = 256;

/// Internal event funnel for the emulation thread.
enum Ev {
    Pty(Vec<u8>),
    Control(BackendControl),
    PtyClosed,
}

/// Forwards alacritty engine events onto the semantic lane and routes engine
/// query responses (`PtyWrite`, color-query answers) into a shared outbox the
/// emulation thread drains.
struct EmberListener {
    events: Sender<BackendEvent>,
    outbox: Arc<Mutex<Vec<u8>>>,
    /// See [`LocalPtyConfig::osc52_read`].
    osc52_read: bool,
    /// For answering OSC 10/11 color queries (nvim's background detection
    /// blocks on this at startup). Static defaults — good enough for queries.
    palette: crate::palette::Palette,
}

impl EventListener for EmberListener {
    fn send_event(&self, event: AlacEvent) {
        match event {
            AlacEvent::Title(title) => {
                let _ = self.events.send(BackendEvent::Title(title));
            }
            AlacEvent::Bell => {
                let _ = self.events.send(BackendEvent::Bell);
            }
            AlacEvent::PtyWrite(text) => {
                self.outbox
                    .lock()
                    .unwrap()
                    .extend_from_slice(text.as_bytes());
            }
            // OSC 52 copy (tmux/nvim-over-ssh). The engine already base64-decoded.
            AlacEvent::ClipboardStore(_, text) => {
                let _ = self
                    .events
                    .send(BackendEvent::Clipboard(ClipboardOp::Set(text)));
            }
            // OSC 52 READ: a program asking for the clipboard's contents - a
            // data-exfiltration surface, so gated (default off = empty reply,
            // which unblocks well-behaved clients instead of hanging them).
            AlacEvent::ClipboardLoad(_, format) => {
                let text = if self.osc52_read {
                    arboard::Clipboard::new()
                        .ok()
                        .and_then(|mut c| c.get_text().ok())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                self.outbox
                    .lock()
                    .unwrap()
                    .extend_from_slice(format(&text).as_bytes());
            }
            // OSC 4/10/11 query: answer from the palette, straight to the PTY.
            AlacEvent::ColorRequest(index, format) => {
                self.outbox
                    .lock()
                    .unwrap()
                    .extend_from_slice(format(self.palette.query(index)).as_bytes());
            }
            _ => {}
        }
    }
}

fn reader_loop(mut reader: Box<dyn Read + Send>, itx: SyncSender<Ev>) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => {
                let _ = itx.send(Ev::PtyClosed);
                break;
            }
            Ok(n) => {
                if itx.send(Ev::Pty(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emulation_loop(
    dims: GridDims,
    event_tx: Sender<BackendEvent>,
    frame_tx: FrameTx,
    irx: mpsc::Receiver<Ev>,
    wtx: Sender<Vec<u8>>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    busy: Arc<AtomicBool>,
    osc52_read: bool,
) {
    // The shell is its own process-group leader; when a foreground command runs,
    // the PTY's foreground pgrp differs from the shell pid. Recompute after each
    // event so `is_busy()` is current for the close confirmation.
    let shell_pid = child.process_id().map(|p| p as i32);
    #[cfg(unix)]
    let refresh_busy = |master: &(dyn portable_pty::MasterPty + Send)| {
        let fg = master.process_group_leader();
        let running = matches!((fg, shell_pid), (Some(f), Some(s)) if f != s);
        busy.store(running, Ordering::Relaxed);
    };
    // Windows ConPTY has no foreground process group to compare against, so
    // the "a command is still running" close confirmation is unavailable.
    #[cfg(not(unix))]
    let refresh_busy = |_master: &(dyn portable_pty::MasterPty + Send)| {
        let _ = shell_pid;
        busy.store(false, Ordering::Relaxed);
    };
    let outbox = Arc::new(Mutex::new(Vec::<u8>::new()));
    let listener = EmberListener {
        events: event_tx.clone(),
        outbox: Arc::clone(&outbox),
        osc52_read,
        palette: crate::palette::Palette::dark(),
    };
    let mut proj = AlacrittyProjection::new(dims, listener);
    let mut shipper = FrameShipper::default();
    shipper.push(&mut proj, &frame_tx);

    // Poll the foreground pgrp on a timeout too: a command that produces no
    // output (`sleep`, a blocking read) sends no events, so an event-only
    // refresh would miss it.
    const BUSY_POLL: Duration = Duration::from_millis(250);
    loop {
        let ev = match irx.recv_timeout(BUSY_POLL) {
            Ok(ev) => ev,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                refresh_busy(master.as_ref());
                // Windows: the pseudoconsole keeps its output pipe open after
                // the shell exits, until ClosePseudoConsole, so the reader
                // never sees EOF and `PtyClosed` never comes. Watch the child
                // instead; returning drops `master`, which closes the
                // pseudoconsole and ends the reader thread.
                #[cfg(windows)]
                if let Ok(Some(status)) = child.try_wait() {
                    let code = Some(status.exit_code() as i32);
                    let _ = event_tx.send(BackendEvent::Exited(ExitStatus { code }));
                    break;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match ev {
            Ev::Pty(bytes) => {
                for osc in proj.advance(&bytes) {
                    let _ = event_tx.send(BackendEvent::Osc(osc));
                }
                flush_outbox(&outbox, &wtx);
                shipper.push(&mut proj, &frame_tx);
                refresh_busy(master.as_ref());
            }
            Ev::Control(BackendControl::Input(bytes)) => {
                // Typing snaps the view back to the live bottom (standard terminal
                // behavior). No-op + no redraw if already there.
                proj.scroll(ScrollAmount::Bottom);
                shipper.push(&mut proj, &frame_tx);
                let _ = wtx.send(bytes.into_vec());
                refresh_busy(master.as_ref());
            }
            Ev::Control(BackendControl::Scroll(amount)) => {
                proj.scroll(amount);
                shipper.push(&mut proj, &frame_tx);
            }
            Ev::Control(BackendControl::JumpMark(dir)) => {
                proj.scroll_to_prompt(dir);
                shipper.push(&mut proj, &frame_tx);
            }
            Ev::Control(BackendControl::Search { pattern, forward }) => {
                let hit = proj.search(&pattern, forward);
                // Ship the scrolled frame BEFORE the event so a consumer
                // reacting to the hit sees a grid that already shows it.
                shipper.push(&mut proj, &frame_tx);
                let _ = event_tx.send(BackendEvent::SearchResult(hit));
            }
            Ev::Control(BackendControl::Resize(new_dims)) => {
                let _ = master.resize(PtySize {
                    rows: new_dims.screen_lines,
                    cols: new_dims.columns,
                    pixel_width: 0,
                    pixel_height: 0,
                });
                proj.resize(new_dims);
                shipper.push(&mut proj, &frame_tx);
            }
            Ev::Control(BackendControl::RequestFull) => {
                proj.request_full();
                shipper.push(&mut proj, &frame_tx);
            }
            Ev::Control(BackendControl::Focus(focused)) => {
                // DEC 1004 focus reporting (vim FocusGained/autoread, fish hooks).
                if proj.reports_focus() {
                    let seq: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
                    let _ = wtx.send(seq.to_vec());
                }
            }
            Ev::Control(BackendControl::Shutdown) => {
                let _ = child.kill();
                // Reap off-thread: kill() is only SIGHUP, which children can
                // ignore, and an unreaped child is a zombie until app exit.
                thread::spawn(move || reap_child(child));
                break;
            }
            Ev::Control(_) => {}
            Ev::PtyClosed => {
                let code = child.wait().ok().map(|s| s.exit_code() as i32);
                let _ = event_tx.send(BackendEvent::Exited(ExitStatus { code }));
                break;
            }
        }
    }
}

/// Wait for a killed child, escalating SIGHUP → SIGKILL after a grace period so
/// a HUP-ignoring process (hung ssh, nohup-style daemon) still dies and is
/// reaped rather than left as a zombie.
fn reap_child(mut child: Box<dyn portable_pty::Child + Send + Sync>) {
    for _ in 0..40 {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(_) => return,
        }
    }
    #[cfg(unix)]
    if let Some(pid) = child.process_id() {
        sigkill(pid);
    }
    // Windows: no SIGHUP stage; TerminateProcess the straggler.
    #[cfg(windows)]
    let _ = child.kill();
    let _ = child.wait();
}

/// Whether to start `program` as a login shell (`-l`). zsh runs as one
/// (macOS terminal convention): launched from Finder there is no inherited
/// login env, so without `.zprofile` the Homebrew PATH etc. would be missing.
/// That holds whether zsh came from `$SHELL` or the `shell` setting; explicit
/// `args` on a chosen program are the user's call and left alone. (bash is
/// left non-login: login bash ignores the --rcfile our shell integration
/// depends on.)
fn zsh_login(program: &str, is_default_shell: bool, args: &[String]) -> bool {
    let is_zsh = program.rsplit(['/', '\\']).next() == Some("zsh");
    is_zsh && (is_default_shell || args.is_empty())
}

/// Whether a `$SHELL` value can be launched. On Windows, Git Bash and MSYS
/// export a POSIX path (`/usr/bin/bash`) that Windows cannot execute, so a
/// `/`-rooted value is skipped in favour of the platform default.
fn usable_shell_var(shell: &str) -> bool {
    let posix_path_on_windows = cfg!(windows) && shell.starts_with('/');
    !shell.is_empty() && !posix_path_on_windows
}

/// The shell to launch when neither the caller nor `$SHELL` names one.
#[cfg(unix)]
fn default_shell() -> String {
    "/bin/sh".to_string()
}

/// Windows: PowerShell 7 (`pwsh`) if installed, else Windows PowerShell,
/// else `%COMSPEC%` (cmd.exe).
#[cfg(windows)]
fn default_shell() -> String {
    let on_path = |exe: &str| {
        std::env::var_os("PATH")
            .is_some_and(|paths| std::env::split_paths(&paths).any(|d| d.join(exe).is_file()))
    };
    for exe in ["pwsh.exe", "powershell.exe"] {
        if on_path(exe) {
            return exe.to_string();
        }
    }
    std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
}

#[cfg(unix)]
#[allow(unsafe_code)] // no safe std API sends SIGKILL to a non-std child handle
fn sigkill(pid: u32) {
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Ships drained deltas on the frame lane. A delta with no cell damage still
/// ships when terminal *state* changed — `ESC[?2004h` (bracketed paste), mouse
/// reporting, or the alt screen toggle damage no cells, but the app routes
/// pastes and wheel events off these snapshots and must not run on stale ones.
#[derive(Default)]
struct FrameShipper {
    last_state: Option<TermState>,
}

/// The non-damage terminal state carried by every delta (latest-wins fields).
#[derive(Clone, PartialEq, Eq)]
struct TermState {
    cursor: ember_core::CursorState,
    bracketed_paste: bool,
    alt_screen: bool,
    mouse_reporting: bool,
    app_cursor: bool,
    mouse: ember_core::MouseProto,
    display_offset: u16,
    history_len: u16,
    marks: Vec<(u16, ember_core::MarkStatus)>,
}

impl FrameShipper {
    fn push(&mut self, proj: &mut AlacrittyProjection<EmberListener>, frame_tx: &FrameTx) {
        let mut delta = GridDelta::default();
        proj.drain_damage_into(&mut delta);
        let state = TermState {
            cursor: delta.cursor,
            bracketed_paste: delta.bracketed_paste,
            alt_screen: delta.alt_screen,
            mouse_reporting: delta.mouse_reporting,
            app_cursor: delta.app_cursor,
            mouse: delta.mouse,
            display_offset: delta.display_offset,
            history_len: delta.history_len,
            marks: delta.marks.clone(),
        };
        let state_changed = self.last_state.as_ref() != Some(&state);
        if delta.reset || !delta.cells.is_empty() || state_changed {
            self.last_state = Some(state);
            frame_tx.push(delta);
        }
    }
}

fn flush_outbox(outbox: &Arc<Mutex<Vec<u8>>>, wtx: &Sender<Vec<u8>>) {
    let mut buf = outbox.lock().unwrap();
    if !buf.is_empty() {
        let _ = wtx.send(std::mem::take(&mut *buf));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_core::CellContent;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    #[test]
    fn shell_var_posix_paths_are_skipped_only_on_windows() {
        assert!(!usable_shell_var(""));
        assert!(usable_shell_var(r"C:\Program Files\PowerShell\7\pwsh.exe"));
        assert_eq!(usable_shell_var("/usr/bin/bash"), !cfg!(windows));
    }

    #[test]
    fn zsh_is_a_login_shell_from_shell_or_the_shell_setting() {
        // Default shell ($SHELL) zsh: login, as before.
        assert!(zsh_login("/bin/zsh", true, &[]));
        // `shell = "/bin/zsh"` with no args: also login, so a Finder launch
        // still gets .zprofile's PATH.
        assert!(zsh_login("/bin/zsh", false, &[]));
        assert!(zsh_login("zsh", false, &[]));
        // Explicit args on a chosen zsh are the user's call.
        assert!(!zsh_login("/bin/zsh", false, &["-f".to_string()]));
        // bash stays non-login (login bash ignores --rcfile).
        assert!(!zsh_login("/bin/bash", true, &[]));
        assert!(!zsh_login("/usr/local/bin/zsh-wrapper", false, &[]));
    }

    #[test]
    fn osc52_read_gated_off_replies_empty() {
        use alacritty_terminal::event::EventListener;
        use alacritty_terminal::term::ClipboardType;
        let (tx, _rx) = mpsc::channel();
        let outbox = Arc::new(Mutex::new(Vec::new()));
        let l = EmberListener {
            events: tx,
            outbox: Arc::clone(&outbox),
            osc52_read: false,
            palette: crate::palette::Palette::dark(),
        };
        l.send_event(AlacEvent::ClipboardLoad(
            ClipboardType::Clipboard,
            std::sync::Arc::new(|s: &str| format!("\x1b]52;c;{s}\x07")),
        ));
        let got = String::from_utf8(outbox.lock().unwrap().clone()).unwrap();
        assert_eq!(
            got, "\x1b]52;c;\x07",
            "gated-off read must reply with an EMPTY payload (never real contents, never silence)"
        );
    }

    /// Reconstruct row 0's text from the frame lane until `needle` appears or we
    /// time out. Proves the full path: shell → PTY → engine → projection → lane.
    #[test]
    fn live_shell_output_reaches_the_grid() {
        let mut cfg = LocalPtyConfig::new(SessionId::new("test"), GridDims::new(80, 24));
        cfg.program = Some("/bin/sh".to_string());
        cfg.args = vec!["-c".to_string(), "printf 'hello-ember'".to_string()];

        let handle = LocalPty::spawn(cfg).expect("spawn LocalPty");

        let mut grid: HashMap<(u16, u16), char> = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut row0 = String::new();
        let mut found = false;
        while Instant::now() < deadline {
            while let Some(delta) = handle.frames.take() {
                for patch in delta.cells {
                    let ch = match patch.cell.content {
                        CellContent::Char(c) => c,
                        _ => ' ',
                    };
                    grid.insert((patch.row, patch.col), ch);
                }
            }
            row0 = (0..80)
                .map(|c| *grid.get(&(0, c)).unwrap_or(&' '))
                .collect();
            if row0.contains("hello-ember") {
                found = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(found, "expected 'hello-ember' in row 0, got {row0:?}");
    }

    #[test]
    fn input_is_echoed_back_to_the_grid() {
        let cfg = LocalPtyConfig::new(SessionId::new("echo"), GridDims::new(80, 24));
        let handle = LocalPty::spawn(cfg).expect("spawn LocalPty");

        // Drive an interactive shell: type a command that prints a sentinel.
        handle
            .control
            .send(BackendControl::Input(
                b"printf 'XYZZY-mark'\n".to_vec().into_boxed_slice(),
            ))
            .expect("send input");

        let mut grid: HashMap<(u16, u16), char> = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut found = false;
        while Instant::now() < deadline && !found {
            while let Some(delta) = handle.frames.take() {
                for patch in delta.cells {
                    if let CellContent::Char(c) = patch.cell.content {
                        grid.insert((patch.row, patch.col), c);
                    }
                }
            }
            // Scan the whole grid for the sentinel on any row.
            for row in 0..24u16 {
                let line: String = (0..80)
                    .map(|c| *grid.get(&(row, c)).unwrap_or(&' '))
                    .collect();
                if line.contains("XYZZY-mark") {
                    found = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = handle.control.send(BackendControl::Shutdown);
        assert!(found, "sentinel never reached the grid");
    }
}
