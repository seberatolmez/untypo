//! Unix PTY lifecycle (Linux & macOS), `termios` management, signal forwarding,
//! and `PROMPT` / `SUBMITTING` / `PASSTHROUGH` / `DEGRADED_PASSTHROUGH` state machine.

pub mod bash_hook;

use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::pty::openpty;
#[cfg(target_os = "linux")]
use nix::sys::memfd::{memfd_create, MemFdCreateFlag};
use nix::sys::signal::{kill, killpg, sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
use nix::sys::termios::{cfmakeraw, tcgetattr, tcsetattr, SetArg, Termios};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{dup2, execve, fork, setsid, ttyname, write, ForkResult, Pid};
#[cfg(target_os = "linux")]
use nix::unistd::{lseek, Whence};

use crate::editor::{EditorOutcome, EditorSession, KeyInput};
use crate::engine::command::CommandIndex;
use crate::engine::history::HistoryStore;
use crate::fs_cache::{AsyncDirCache, LIVE_READ_TIMEOUT, TAB_READ_TIMEOUT};
use crate::protocol::{ParsedChunk, ProtocolEvent, StreamParser};

const FALLBACK_BASH_PATHS: &[&str] = &[
    "/opt/homebrew/bin/bash",
    "/usr/local/bin/bash",
    "/opt/local/bin/bash",
    "/bin/bash",
    "/usr/bin/bash",
];
const SUBMIT_TIMEOUT: Duration = Duration::from_millis(400);
const PS1_BUFFER_TIMEOUT: Duration = Duration::from_millis(30);
const MAX_PS1_BUF: usize = 4096;
const POLL_IDLE_MS: u16 = 100;
const POLL_SUBMIT_MS: u16 = 25;
const DEFAULT_TERM_COLS: usize = 80;
const MAX_PASTE_BYTES: usize = 4096;
const MAX_REPORT_BYTES: usize = 256 * 1024;

static SAVED_TERMIOS: Mutex<Option<Termios>> = Mutex::new(None);
static SIGWINCH_FLAG: AtomicBool = AtomicBool::new(false);
static SIGHUP_FLAG: AtomicBool = AtomicBool::new(false);
static SIGTERM_FLAG: AtomicBool = AtomicBool::new(false);
static SIGCHLD_FLAG: AtomicBool = AtomicBool::new(false);

nix::ioctl_read_bad!(tiocgwinsz, nix::libc::TIOCGWINSZ, nix::libc::winsize);
nix::ioctl_write_ptr_bad!(tiocswinsz, nix::libc::TIOCSWINSZ, nix::libc::winsize);
#[cfg(target_os = "linux")]
nix::ioctl_write_int_bad!(tiocsctty, nix::libc::TIOCSCTTY);
#[cfg(not(target_os = "linux"))]
nix::ioctl_none_bad!(tiocsctty, nix::libc::TIOCSCTTY);

/// Wrapper operational state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapperState {
    /// Local line editor is active at a verified primary prompt.
    Prompt,
    /// Line was submitted to Bash; swallowing re-echo until `PS0`/`PS2`/prompt/timeout.
    Submitting {
        /// Safety deadline to avoid hanging if an expected marker never arrives.
        deadline: Instant,
    },
    /// Transparent byte passthrough (command running, alt-screen, `PS2`, type-ahead, or yielded).
    Passthrough,
    /// Permanent fallback after internal error, panic recovery, or Bash `< 4.4`.
    DegradedPassthrough,
}

#[derive(Debug, Clone)]
struct DecodedKey {
    input: KeyInput,
    raw: Vec<u8>,
}

#[derive(Debug, Default)]
struct KeyDecoder {
    pending: Vec<u8>,
}

impl KeyDecoder {
    fn decode(&mut self, incoming: &[u8]) -> Vec<DecodedKey> {
        self.pending.extend_from_slice(incoming);
        let mut out = Vec::new();
        let mut idx = 0;

        while let Some(&b) = self.pending.get(idx) {
            if b == 0x1b {
                match self.try_decode_escape(idx) {
                    EscapeDecode::NeedMore => break,
                    EscapeDecode::Matched { event, consumed } => {
                        let raw = self
                            .pending
                            .get(idx..idx + consumed)
                            .unwrap_or(&[])
                            .to_vec();
                        out.push(DecodedKey { input: event, raw });
                        idx += consumed;
                    }
                    EscapeDecode::YieldAll => {
                        let rest = self.pending.get(idx..).unwrap_or(&[]).to_vec();
                        out.push(DecodedKey {
                            input: KeyInput::RawYield(rest.clone()),
                            raw: rest,
                        });
                        idx = self.pending.len();
                        break;
                    }
                }
                continue;
            }

            if b < 0x80 {
                idx += 1;
                let raw = vec![b];
                let input = match b {
                    b'\r' | b'\n' => KeyInput::Enter,
                    0x7f | 0x08 => KeyInput::Backspace,
                    0x03 => KeyInput::CtrlC,
                    0x04 => KeyInput::CtrlD,
                    b'\t' => KeyInput::Tab,
                    0x20..=0x7e => KeyInput::Char(char::from(b)),
                    _ => KeyInput::RawYield(raw.clone()),
                };
                out.push(DecodedKey { input, raw });
                continue;
            }

            let utf8_len = utf8_char_len(b);
            if let Some(slice) = self.pending.get(idx..idx + utf8_len) {
                let raw = slice.to_vec();
                let input = match std::str::from_utf8(slice) {
                    Ok(s) => s.chars().next().map_or_else(
                        || KeyInput::RawYield(raw.clone()),
                        |ch| {
                            if ch.is_control() {
                                KeyInput::RawYield(raw.clone())
                            } else {
                                KeyInput::Char(ch)
                            }
                        },
                    ),
                    Err(_) => KeyInput::RawYield(raw.clone()),
                };
                out.push(DecodedKey { input, raw });
                idx += utf8_len;
            } else {
                // Incomplete multi-byte UTF-8 sequence; wait for remaining bytes.
                break;
            }
        }

        if idx > 0 {
            self.pending.drain(0..idx);
        }
        out
    }

    fn try_decode_escape(&self, start: usize) -> EscapeDecode {
        let Some(slice) = self.pending.get(start..) else {
            return EscapeDecode::NeedMore;
        };
        if slice.len() == 1 {
            return EscapeDecode::YieldAll;
        }
        match slice.get(1) {
            Some(b'[') => match slice.get(2) {
                None => EscapeDecode::NeedMore,
                Some(b'A') => EscapeDecode::Matched {
                    event: KeyInput::Up,
                    consumed: 3,
                },
                Some(b'B') => EscapeDecode::Matched {
                    event: KeyInput::Down,
                    consumed: 3,
                },
                Some(b'C') => EscapeDecode::Matched {
                    event: KeyInput::Right,
                    consumed: 3,
                },
                Some(b'D') => EscapeDecode::Matched {
                    event: KeyInput::Left,
                    consumed: 3,
                },
                Some(b'H') => EscapeDecode::Matched {
                    event: KeyInput::Home,
                    consumed: 3,
                },
                Some(b'F') => EscapeDecode::Matched {
                    event: KeyInput::End,
                    consumed: 3,
                },
                Some(b'1' | b'3' | b'4') => match slice.get(3) {
                    None => EscapeDecode::NeedMore,
                    Some(b'~') => {
                        let event = match slice.get(2) {
                            Some(b'3') => KeyInput::Delete,
                            Some(b'1') => KeyInput::Home,
                            Some(b'4') => KeyInput::End,
                            _ => KeyInput::RawYield(slice.to_vec()),
                        };
                        EscapeDecode::Matched { event, consumed: 4 }
                    }
                    _ => EscapeDecode::YieldAll,
                },
                Some(b'2') => {
                    if slice.len() < 6 {
                        if b"\x1b[200~".starts_with(slice) {
                            EscapeDecode::NeedMore
                        } else {
                            EscapeDecode::YieldAll
                        }
                    } else if slice.starts_with(b"\x1b[200~") {
                        let body_and_rest = slice.get(6..).unwrap_or(&[]);
                        if let Some(rel_end) = find_subslice(body_and_rest, b"\x1b[201~") {
                            let consumed = 6 + rel_end + 6;
                            let body = body_and_rest.get(..rel_end).unwrap_or(&[]);
                            let event = match std::str::from_utf8(body) {
                                Ok(text) if text.chars().all(|c| !c.is_control()) => {
                                    KeyInput::Paste(text.to_string())
                                }
                                _ => KeyInput::RawYield(
                                    slice.get(..consumed).unwrap_or(&[]).to_vec(),
                                ),
                            };
                            EscapeDecode::Matched { event, consumed }
                        } else if slice.len() > MAX_PASTE_BYTES {
                            EscapeDecode::YieldAll
                        } else {
                            EscapeDecode::NeedMore
                        }
                    } else {
                        EscapeDecode::YieldAll
                    }
                }
                _ => EscapeDecode::YieldAll,
            },
            Some(b'O') => match slice.get(2) {
                None => EscapeDecode::NeedMore,
                Some(b'H') => EscapeDecode::Matched {
                    event: KeyInput::Home,
                    consumed: 3,
                },
                Some(b'F') => EscapeDecode::Matched {
                    event: KeyInput::End,
                    consumed: 3,
                },
                _ => EscapeDecode::YieldAll,
            },
            _ => EscapeDecode::YieldAll,
        }
    }
}

enum EscapeDecode {
    NeedMore,
    Matched { event: KeyInput, consumed: usize },
    YieldAll,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

const fn utf8_char_len(first_byte: u8) -> usize {
    if first_byte & 0b1110_0000 == 0b1100_0000 {
        2
    } else if first_byte & 0b1111_0000 == 0b1110_0000 {
        3
    } else if first_byte & 0b1111_1000 == 0b1111_0000 {
        4
    } else {
        1
    }
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        let stdin = io::stdin();
        let orig = tcgetattr(stdin.as_fd()).map_err(io::Error::from)?;
        if let Ok(mut guard) = SAVED_TERMIOS.lock() {
            *guard = Some(orig.clone());
        }
        let mut raw = orig;
        cfmakeraw(&mut raw);
        tcsetattr(stdin.as_fd(), SetArg::TCSANOW, &raw).map_err(io::Error::from)?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        restore_saved_termios();
    }
}

fn restore_saved_termios() {
    if let Ok(guard) = SAVED_TERMIOS.lock() {
        if let Some(orig) = guard.as_ref() {
            let _ = tcsetattr(io::stdin().as_fd(), SetArg::TCSANOW, orig);
        }
    }
}

extern "C" fn handle_sigwinch(_: nix::libc::c_int) {
    SIGWINCH_FLAG.store(true, Ordering::SeqCst);
}

extern "C" fn handle_sighup(_: nix::libc::c_int) {
    SIGHUP_FLAG.store(true, Ordering::SeqCst);
}

extern "C" fn handle_sigterm(_: nix::libc::c_int) {
    SIGTERM_FLAG.store(true, Ordering::SeqCst);
}

extern "C" fn handle_sigchld(_: nix::libc::c_int) {
    SIGCHLD_FLAG.store(true, Ordering::SeqCst);
}

#[allow(unsafe_code)]
fn install_signal_handlers() -> io::Result<()> {
    let winch_action = SigAction::new(
        SigHandler::Handler(handle_sigwinch),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    let hup_action = SigAction::new(
        SigHandler::Handler(handle_sighup),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    let term_action = SigAction::new(
        SigHandler::Handler(handle_sigterm),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    let chld_action = SigAction::new(
        SigHandler::Handler(handle_sigchld),
        SaFlags::empty(),
        SigSet::empty(),
    );

    // SAFETY: Signal handlers only perform async-signal-safe atomic stores.
    unsafe {
        sigaction(Signal::SIGWINCH, &winch_action).map_err(io::Error::from)?;
        sigaction(Signal::SIGHUP, &hup_action).map_err(io::Error::from)?;
        sigaction(Signal::SIGTERM, &term_action).map_err(io::Error::from)?;
        sigaction(Signal::SIGCHLD, &chld_action).map_err(io::Error::from)?;
    }
    Ok(())
}

/// Resolves the best available GNU Bash binary (preferring version `4.4+`).
///
/// Honors `UNTYPO_BASH` if set to an executable path, otherwise searches `PATH`
/// followed by standard Homebrew/MacPorts/system Bash locations.
#[must_use]
pub fn resolve_bash_binary() -> PathBuf {
    resolve_bash_from(
        std::env::var_os("UNTYPO_BASH").as_deref(),
        std::env::var_os("PATH").as_deref(),
        std::env::current_exe().ok().as_deref(),
    )
}

fn resolve_bash_from(
    env_override: Option<&OsStr>,
    path_env: Option<&OsStr>,
    current_exe: Option<&Path>,
) -> PathBuf {
    let self_canonical = current_exe.and_then(|p| std::fs::canonicalize(p).ok());

    if let Some(val) = env_override.filter(|v| !v.is_empty()) {
        let override_path = PathBuf::from(val);
        if is_usable_bash_candidate(&override_path, self_canonical.as_deref()) {
            return override_path;
        }
        eprintln!(
            "untypo: ignoring UNTYPO_BASH={}: not a usable bash executable",
            override_path.display()
        );
    }

    let mut candidates = Vec::new();
    let mut seen_raw = HashSet::new();
    let mut seen_canonical = HashSet::new();

    let path_iter = path_env
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("bash"));
    let fallback_iter = FALLBACK_BASH_PATHS.iter().map(PathBuf::from);

    for cand in path_iter.chain(fallback_iter) {
        if !seen_raw.insert(cand.clone()) {
            continue;
        }
        if !is_usable_bash_candidate(&cand, self_canonical.as_deref()) {
            continue;
        }
        if let Ok(canon) = std::fs::canonicalize(&cand) {
            if !seen_canonical.insert(canon) {
                continue;
            }
        }
        candidates.push(cand);
    }

    let mut first_fallback: Option<PathBuf> = None;
    for cand in candidates {
        if first_fallback.is_none() {
            first_fallback = Some(cand.clone());
        }
        if probe_bash_version(&cand).is_some_and(|ver| ver >= bash_hook::MIN_BASH_VERSION) {
            return cand;
        }
    }

    first_fallback.unwrap_or_else(|| PathBuf::from("/bin/bash"))
}

fn is_usable_bash_candidate(path: &Path, self_canonical: Option<&Path>) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
        return false;
    }
    if let Some(self_exe) = self_canonical {
        if std::fs::canonicalize(path).is_ok_and(|canon| canon == self_exe) {
            return false;
        }
    }
    true
}

fn probe_bash_version(path: &Path) -> Option<(u32, u32)> {
    let output = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_bash_version_output(&text)
}

fn parse_bash_version_output(output: &str) -> Option<(u32, u32)> {
    let first_line = output.lines().next()?;
    let after_version = first_line.split("version ").nth(1)?;
    let mut nums = after_version.split(|c: char| !c.is_ascii_digit());
    let major = nums.next()?.parse::<u32>().ok()?;
    let minor = nums.next()?.parse::<u32>().ok()?;
    Some((major, minor))
}

/// Launches the wrapped Bash session on Unix (Linux & macOS).
///
/// Falls back directly to `exec` of the resolved Bash binary when stdin/stdout
/// is not a TTY, when `-c` is passed, or when `UNTYPO_PTY` matches the current
/// TTY (blocking same-PTY recursion while allowing nested `tmux` panes).
pub fn launch_session(args: &[String], is_login: bool) -> ExitCode {
    let bash_bin = resolve_bash_binary();

    if should_exec_raw_bash(args) {
        return exec_raw_bash(&bash_bin, args);
    }

    install_panic_hook();

    match run_pty_session(&bash_bin, args, is_login) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("untypo: falling back to {} ({err})", bash_bin.display());
            exec_raw_bash(&bash_bin, args)
        }
    }
}

fn should_exec_raw_bash(args: &[String]) -> bool {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return true;
    }
    if args.iter().any(|arg| arg == "-c") {
        return true;
    }
    if let Ok(active_pty) = std::env::var("UNTYPO_PTY") {
        if let Ok(current_tty) = ttyname(io::stdin().as_fd()) {
            if current_tty.as_os_str().as_bytes() == active_pty.as_bytes() {
                return true;
            }
        }
    }
    false
}

fn exec_raw_bash(bash_bin: &Path, args: &[String]) -> ExitCode {
    let mut cmd = Command::new(bash_bin);
    cmd.args(args);
    let err = cmd.exec();
    eprintln!("untypo: failed to exec {}: {err}", bash_bin.display());
    ExitCode::FAILURE
}

fn install_panic_hook() {
    let prev = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        restore_saved_termios();
        prev(info);
    }));
}

enum RcfileHandle {
    #[cfg(target_os = "linux")]
    Memfd {
        fd: Option<OwnedFd>,
        path: String,
    },
    TempFile {
        path: PathBuf,
    },
}

impl RcfileHandle {
    fn rc_arg_cstr(&self) -> io::Result<CString> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Memfd { path, .. } => CString::new(path.as_str()).map_err(invalid_nul),
            Self::TempFile { path } => {
                CString::new(path.as_os_str().as_bytes()).map_err(invalid_nul)
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn close_parent_fd(&mut self) {
        if let Self::Memfd { fd, .. } = self {
            *fd = None;
        }
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unnecessary_wraps))]
    fn temp_path(&self) -> Option<&Path> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Memfd { .. } => None,
            Self::TempFile { path } => Some(path.as_path()),
        }
    }
}

impl Drop for RcfileHandle {
    fn drop(&mut self) {
        match self {
            #[cfg(target_os = "linux")]
            Self::Memfd { .. } => {}
            Self::TempFile { path } => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn prepare_rcfile(nonce: &str, is_login: bool) -> io::Result<RcfileHandle> {
    #[cfg(target_os = "linux")]
    {
        let content = bash_hook::generate_rcfile(nonce, is_login, None);
        match create_rcfile_memfd(&content) {
            Ok(fd) => {
                let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
                return Ok(RcfileHandle::Memfd { fd: Some(fd), path });
            }
            Err(err) if err.raw_os_error() == Some(nix::libc::ENOSYS) => {}
            Err(err) => return Err(err),
        }
    }

    create_temp_rcfile(nonce, is_login)
}

fn create_temp_rcfile(nonce: &str, is_login: bool) -> io::Result<RcfileHandle> {
    let dir = std::env::temp_dir();
    let pid = std::process::id();

    for _ in 0..8 {
        let rand_hex = bash_hook::generate_nonce()?;
        let path = dir.join(format!("untypo-rc-{pid}-{rand_hex}.sh"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut file) => {
                let content = bash_hook::generate_rcfile(nonce, is_login, Some(&path));
                if let Err(err) = file
                    .write_all(content.as_bytes())
                    .and_then(|()| file.flush())
                {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(err);
                }
                return Ok(RcfileHandle::TempFile { path });
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temporary rcfile",
    ))
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = fcntl(fd, FcntlArg::F_GETFD).map_err(io::Error::from)?;
    let updated = FdFlag::from_bits_truncate(flags) | FdFlag::FD_CLOEXEC;
    fcntl(fd, FcntlArg::F_SETFD(updated)).map_err(io::Error::from)?;
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(io::Error::from)?;
    let updated = OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK;
    fcntl(fd, FcntlArg::F_SETFL(updated)).map_err(io::Error::from)?;
    Ok(())
}

fn run_pty_session(bash_bin: &Path, _args: &[String], is_login: bool) -> io::Result<u8> {
    let nonce = bash_hook::generate_nonce()?;
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut rcfile = prepare_rcfile(&nonce, is_login)?;

    let pty = openpty(None, None).map_err(io::Error::from)?;
    set_cloexec(pty.master.as_raw_fd())?;
    set_cloexec(pty.slave.as_raw_fd())?;
    set_nonblocking(pty.master.as_raw_fd())?;
    let initial_cols = sync_winsize(io::stdin().as_fd(), pty.master.as_fd());
    let slave_tty_name = ttyname(pty.slave.as_fd()).map_err(io::Error::from)?;

    let bash_cstr = CString::new(bash_bin.as_os_str().as_bytes()).map_err(invalid_nul)?;
    let argv_cstrs = vec![
        CString::new(if is_login { "-bash" } else { "bash" }).map_err(invalid_nul)?,
        CString::new("--rcfile").map_err(invalid_nul)?,
        rcfile.rc_arg_cstr()?,
        CString::new("-i").map_err(invalid_nul)?,
    ];
    let env_cstrs = build_child_env(&slave_tty_name)?;

    install_signal_handlers()?;

    let child_pid = spawn_child_bash(
        pty.master.as_raw_fd(),
        pty.slave.as_raw_fd(),
        &bash_cstr,
        &argv_cstrs,
        &env_cstrs,
    )?;

    drop(pty.slave);
    #[cfg(target_os = "linux")]
    rcfile.close_parent_fd();

    let _raw_guard = RawModeGuard::enter()?;
    let exit_code = event_loop(pty.master, child_pid, nonce, initial_cols)?;
    Ok(exit_code)
}

#[cfg(target_os = "linux")]
fn create_rcfile_memfd(content: &str) -> io::Result<OwnedFd> {
    let name = CString::new("untypo_rcfile").map_err(invalid_nul)?;
    // Omit MFD_CLOEXEC so the child bash process can open /proc/self/fd/<fd> after execve.
    let fd = memfd_create(name.as_c_str(), MemFdCreateFlag::empty()).map_err(io::Error::from)?;
    write_all_fd(fd.as_fd(), content.as_bytes())?;
    lseek(fd.as_raw_fd(), 0, Whence::SeekSet).map_err(io::Error::from)?;
    Ok(fd)
}

fn build_child_env(slave_tty: &Path) -> io::Result<Vec<CString>> {
    let mut env_cstrs = Vec::new();
    for (k, v) in std::env::vars_os() {
        if k == "UNTYPO_PTY" {
            continue;
        }
        let mut entry = Vec::with_capacity(k.len() + 1 + v.len());
        entry.extend_from_slice(k.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(v.as_bytes());
        if let Ok(cstr) = CString::new(entry) {
            env_cstrs.push(cstr);
        }
    }
    let mut untypo_pty = b"UNTYPO_PTY=".to_vec();
    untypo_pty.extend_from_slice(slave_tty.as_os_str().as_bytes());
    env_cstrs.push(CString::new(untypo_pty).map_err(invalid_nul)?);
    Ok(env_cstrs)
}

#[allow(unsafe_code)]
fn spawn_child_bash(
    master_fd: RawFd,
    slave_fd: RawFd,
    bash_cstr: &CStr,
    argv_cstrs: &[CString],
    env_cstrs: &[CString],
) -> io::Result<Pid> {
    // SAFETY: Only async-signal-safe calls (`setsid`, `ioctl`, `dup2`, `close`,
    // `execve`) execute in the child branch between `fork` and `execve`.
    match unsafe { fork() }.map_err(io::Error::from)? {
        ForkResult::Parent { child } => Ok(child),
        ForkResult::Child => {
            let _ = setsid();
            // SAFETY: `slave_fd` is a valid open PTY slave descriptor in the child.
            #[cfg(target_os = "linux")]
            let _ = unsafe { tiocsctty(slave_fd, 0) };
            // SAFETY: `slave_fd` is a valid open PTY slave descriptor in the child.
            #[cfg(not(target_os = "linux"))]
            let _ = unsafe { tiocsctty(slave_fd) };
            let _ = dup2(slave_fd, nix::libc::STDIN_FILENO);
            let _ = dup2(slave_fd, nix::libc::STDOUT_FILENO);
            let _ = dup2(slave_fd, nix::libc::STDERR_FILENO);
            if slave_fd > 2 {
                // SAFETY: `slave_fd` is duplicated onto stdio and no longer needed.
                let _ = unsafe { nix::libc::close(slave_fd) };
            }
            if master_fd > 2 {
                // SAFETY: Child must not hold the PTY master descriptor open.
                let _ = unsafe { nix::libc::close(master_fd) };
            }
            let _ = execve(bash_cstr, argv_cstrs, env_cstrs);
            // SAFETY: `_exit` terminates the failed child without flushing parent stdio.
            unsafe { nix::libc::_exit(127) };
        }
    }
}

struct SessionCtx {
    state: WrapperState,
    alt_screen: bool,
    ps1_buffer_deadline: Option<Instant>,
    ps1_buf: Vec<u8>,
    ps1_width: usize,
    cwd: PathBuf,
    home_dir: Option<PathBuf>,
    term_cols: usize,
    editor: EditorSession,
    history: HistoryStore,
    commands: CommandIndex,
    path_var: OsString,
    report_buf: String,
    fs_cache: AsyncDirCache,
    decoder: KeyDecoder,
    parser: StreamParser,
}

impl SessionCtx {
    fn new(nonce: String, term_cols: usize) -> Self {
        let home_dir = std::env::var_os("HOME").map(PathBuf::from);
        let history = load_initial_history(home_dir.as_deref());
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let commands = CommandIndex::from_env_path(Some(&path_var), history.command_frequencies());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));

        Self {
            state: WrapperState::Passthrough,
            alt_screen: false,
            ps1_buffer_deadline: None,
            ps1_buf: Vec::new(),
            ps1_width: 0,
            cwd,
            home_dir,
            term_cols,
            editor: EditorSession::new(),
            history,
            commands,
            path_var,
            report_buf: String::new(),
            fs_cache: AsyncDirCache::new(),
            decoder: KeyDecoder::default(),
            parser: StreamParser::new(nonce),
        }
    }
}

fn load_initial_history(home_dir: Option<&Path>) -> HistoryStore {
    let hist_path = std::env::var_os("HISTFILE")
        .map(PathBuf::from)
        .or_else(|| home_dir.map(|h| h.join(".bash_history")));
    let Some(path) = hist_path else {
        return HistoryStore::new();
    };
    match std::fs::read(&path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            HistoryStore::from_bash_history_str(&text)
        }
        Err(_) => HistoryStore::new(),
    }
}

fn drain_master(
    ctx: &mut SessionCtx,
    master_fd: RawFd,
    buf: &mut [u8],
    stdout: &mut io::Stdout,
) -> io::Result<bool> {
    loop {
        match nix::unistd::read(master_fd, buf) {
            Ok(0) | Err(nix::errno::Errno::EIO) => return Ok(true),
            Ok(n) => {
                if let Some(chunk) = buf.get(..n) {
                    process_master_bytes(ctx, chunk, stdout)?;
                }
            }
            Err(nix::errno::Errno::EAGAIN) => return Ok(false),
            Err(nix::errno::Errno::EINTR) => {}
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

fn try_reap_child(child_pid: Pid) -> io::Result<Option<u8>> {
    loop {
        match waitpid(child_pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, code)) => {
                return Ok(Some(u8::try_from(code).unwrap_or(1)));
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                let code = 128_i32 + (sig as i32);
                return Ok(Some(u8::try_from(code).unwrap_or(1)));
            }
            Ok(_) => return Ok(None),
            Err(nix::errno::Errno::EINTR) => {}
            Err(nix::errno::Errno::ECHILD) => return Ok(Some(0)),
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

fn event_loop(
    master: OwnedFd,
    child_pid: Pid,
    nonce: String,
    initial_cols: usize,
) -> io::Result<u8> {
    let mut ctx = SessionCtx::new(nonce, initial_cols);
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut buf = [0_u8; 4096];
    SIGCHLD_FLAG.store(false, Ordering::SeqCst);

    loop {
        if handle_pending_signals(&mut ctx, stdin.as_fd(), master.as_fd(), child_pid) {
            break;
        }

        if let WrapperState::Submitting { deadline } = ctx.state {
            if Instant::now() >= deadline {
                ctx.state = WrapperState::Passthrough;
            }
        }
        if let Some(deadline) = ctx.ps1_buffer_deadline {
            if Instant::now() >= deadline {
                flush_ps1_buffer(&mut ctx, &mut stdout)?;
            }
        }

        let timeout_ms = if matches!(ctx.state, WrapperState::Submitting { .. })
            || ctx.ps1_buffer_deadline.is_some()
        {
            POLL_SUBMIT_MS
        } else {
            POLL_IDLE_MS
        };
        let mut fds = [
            PollFd::new(stdin.as_fd(), PollFlags::POLLIN),
            PollFd::new(master.as_fd(), PollFlags::POLLIN),
        ];

        let poll_interrupted = match poll(&mut fds, PollTimeout::from(timeout_ms)) {
            Ok(_) => false,
            Err(nix::errno::Errno::EINTR) => true,
            Err(err) => return Err(io::Error::from(err)),
        };

        if !poll_interrupted {
            let stdin_revents = fds
                .first()
                .and_then(|p| p.revents())
                .unwrap_or_else(PollFlags::empty);
            let master_revents = fds
                .get(1)
                .and_then(|p| p.revents())
                .unwrap_or_else(PollFlags::empty);

            if stdin_revents.contains(PollFlags::POLLIN) {
                let mut stdin_handle = stdin.lock();
                match stdin_handle.read(&mut buf) {
                    Ok(0) => {
                        forward_hangup(child_pid);
                        break;
                    }
                    Ok(n) => {
                        if let Some(chunk) = buf.get(..n) {
                            process_stdin_bytes(&mut ctx, chunk, master.as_fd(), &mut stdout)?;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) if err.raw_os_error() == Some(nix::libc::EIO) => {
                        forward_hangup(child_pid);
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }

            if stdin_revents
                .intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
            {
                forward_hangup(child_pid);
                break;
            }

            if drain_master(&mut ctx, master.as_raw_fd(), &mut buf, &mut stdout)? {
                break;
            }

            if master_revents
                .intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
            {
                break;
            }
        } else if drain_master(&mut ctx, master.as_raw_fd(), &mut buf, &mut stdout)? {
            break;
        }

        if SIGCHLD_FLAG.swap(false, Ordering::SeqCst) {
            if let Some(code) = try_reap_child(child_pid)? {
                let _ = drain_master(&mut ctx, master.as_raw_fd(), &mut buf, &mut stdout);
                drop(master);
                return Ok(code);
            }
        }
    }

    drop(master);
    wait_child_exit(child_pid)
}

fn forward_hangup(child_pid: Pid) {
    let _ = killpg(child_pid, Signal::SIGHUP);
    let _ = kill(child_pid, Signal::SIGHUP);
}

fn handle_pending_signals(
    ctx: &mut SessionCtx,
    stdin: BorrowedFd<'_>,
    master: BorrowedFd<'_>,
    child_pid: Pid,
) -> bool {
    if SIGWINCH_FLAG.swap(false, Ordering::SeqCst) {
        ctx.term_cols = sync_winsize(stdin, master);
    }
    if SIGHUP_FLAG.swap(false, Ordering::SeqCst) {
        forward_hangup(child_pid);
        return true;
    }
    if SIGTERM_FLAG.swap(false, Ordering::SeqCst) {
        let _ = killpg(child_pid, Signal::SIGTERM);
        let _ = kill(child_pid, Signal::SIGTERM);
    }
    false
}

fn process_stdin_bytes(
    ctx: &mut SessionCtx,
    bytes: &[u8],
    master: BorrowedFd<'_>,
    stdout: &mut io::Stdout,
) -> io::Result<()> {
    if ctx.state != WrapperState::Prompt {
        return write_all_fd(master, bytes);
    }

    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        handle_prompt_stdin(ctx, bytes, master, stdout)
    }));

    if let Ok(res) = result {
        res
    } else {
        ctx.editor.reset();
        ctx.state = WrapperState::DegradedPassthrough;
        write_all_fd(master, bytes)
    }
}

fn handle_prompt_stdin(
    ctx: &mut SessionCtx,
    bytes: &[u8],
    master: BorrowedFd<'_>,
    stdout: &mut io::Stdout,
) -> io::Result<()> {
    let keys = ctx.decoder.decode(bytes);

    for key in keys {
        if ctx.state != WrapperState::Prompt {
            write_all_fd(master, &key.raw)?;
            continue;
        }

        let outcome = {
            let live_reader = ctx.fs_cache.reader_with_timeout(LIVE_READ_TIMEOUT);
            let tab_reader = ctx.fs_cache.reader_with_timeout(TAB_READ_TIMEOUT);
            ctx.editor.handle_key(
                &key.input,
                &key.raw,
                &ctx.cwd,
                ctx.home_dir.as_deref(),
                &ctx.history,
                &ctx.commands,
                &live_reader,
                &tab_reader,
                ctx.ps1_width,
                ctx.term_cols,
            )
        };

        match outcome {
            EditorOutcome::Redraw(render) => {
                if !render.ansi.is_empty() {
                    stdout.write_all(render.ansi.as_bytes())?;
                    stdout.flush()?;
                }
            }
            EditorOutcome::Submit {
                line,
                clear_ghost_ansi,
            } => {
                submit_line_to_bash(ctx, &line, &clear_ghost_ansi, master, stdout)?;
            }
            EditorOutcome::YieldToBash {
                clear_all_ansi,
                line,
                chars_after_cursor,
                trigger,
            } => {
                yield_to_bash(
                    ctx,
                    &clear_all_ansi,
                    &line,
                    chars_after_cursor,
                    &trigger,
                    master,
                    stdout,
                )?;
            }
            EditorOutcome::CtrlC { clear_ghost_ansi } => {
                if !clear_ghost_ansi.is_empty() {
                    stdout.write_all(clear_ghost_ansi.as_bytes())?;
                    stdout.flush()?;
                }
                ctx.state = WrapperState::Passthrough;
                write_all_fd(master, b"\x03")?;
            }
            EditorOutcome::Eof => {
                stdout.write_all(b"\x1b[J")?;
                stdout.flush()?;
                ctx.state = WrapperState::Passthrough;
                write_all_fd(master, b"\x04")?;
            }
        }
    }
    Ok(())
}

fn submit_line_to_bash(
    ctx: &mut SessionCtx,
    line: &str,
    clear_ghost_ansi: &str,
    master: BorrowedFd<'_>,
    stdout: &mut io::Stdout,
) -> io::Result<()> {
    if !clear_ghost_ansi.is_empty() {
        stdout.write_all(clear_ghost_ansi.as_bytes())?;
    }
    stdout.write_all(b"\r\n")?;
    stdout.flush()?;

    if line.is_empty() {
        write_all_fd(master, b"\r")?;
    } else {
        ctx.history.push(line);
        if let Some(cmd) = line.split_whitespace().next() {
            if !line.starts_with(char::is_whitespace) {
                ctx.commands.record_usage(cmd);
            }
        }
        ctx.fs_cache.invalidate_all();

        let mut payload = Vec::with_capacity(line.len() + 13);
        payload.extend_from_slice(b"\x1b[200~");
        payload.extend_from_slice(line.as_bytes());
        payload.extend_from_slice(b"\x1b[201~\r");
        write_all_fd(master, &payload)?;
    }

    ctx.state = WrapperState::Submitting {
        deadline: Instant::now() + SUBMIT_TIMEOUT,
    };
    Ok(())
}

fn yield_to_bash(
    ctx: &mut SessionCtx,
    clear_all_ansi: &str,
    line: &str,
    chars_after_cursor: usize,
    trigger_bytes: &[u8],
    master: BorrowedFd<'_>,
    stdout: &mut io::Stdout,
) -> io::Result<()> {
    if !clear_all_ansi.is_empty() {
        stdout.write_all(clear_all_ansi.as_bytes())?;
        stdout.flush()?;
    }

    let mut payload =
        Vec::with_capacity(line.len() + chars_after_cursor * 3 + trigger_bytes.len() + 12);
    if !line.is_empty() {
        if line.bytes().all(|b| b >= 0x20 && b != 0x7f) {
            payload.extend_from_slice(line.as_bytes());
        } else {
            payload.extend_from_slice(b"\x1b[200~");
            payload.extend_from_slice(line.as_bytes());
            payload.extend_from_slice(b"\x1b[201~");
        }
        for _ in 0..chars_after_cursor {
            payload.extend_from_slice(b"\x1b[D");
        }
    }
    payload.extend_from_slice(trigger_bytes);
    write_all_fd(master, &payload)?;

    ctx.state = WrapperState::Passthrough;
    Ok(())
}

fn process_master_bytes<W: io::Write>(
    ctx: &mut SessionCtx,
    bytes: &[u8],
    stdout: &mut W,
) -> io::Result<()> {
    if ctx.state == WrapperState::DegradedPassthrough {
        stdout.write_all(bytes)?;
        return stdout.flush();
    }

    let parsed = ctx.parser.feed(bytes);
    apply_parsed_chunk(ctx, &parsed, stdout)
}

/// Updates the command index from what the wrapped shell says it can run.
fn apply_shell_report(ctx: &mut SessionCtx, event: &ProtocolEvent) {
    match event {
        ProtocolEvent::ReportPart(part) => {
            if ctx.report_buf.len() + part.len() <= MAX_REPORT_BYTES {
                ctx.report_buf.push_str(part);
            }
        }
        ProtocolEvent::ReportNames => {
            let names = std::mem::take(&mut ctx.report_buf);
            // Empty means `compgen` is unavailable; keep the default builtins.
            if !names.is_empty() {
                ctx.commands
                    .set_shell_names(names.split_whitespace().map(ToString::to_string));
            }
        }
        ProtocolEvent::ReportPath => {
            let path = OsString::from(std::mem::take(&mut ctx.report_buf));
            if path != ctx.path_var {
                ctx.commands.set_path(Some(&path));
                ctx.path_var = path;
            }
        }
        _ => {}
    }
}

fn apply_parsed_chunk<W: io::Write>(
    ctx: &mut SessionCtx,
    parsed: &ParsedChunk,
    stdout: &mut W,
) -> io::Result<()> {
    let mut visible_start = 0_usize;

    for (event, offset) in parsed.events_with_offsets() {
        match event {
            ProtocolEvent::AltScreenEntered => ctx.alt_screen = true,
            ProtocolEvent::AltScreenExited => ctx.alt_screen = false,
            ProtocolEvent::UnsupportedBash(ver) => {
                flush_ps1_buffer(ctx, stdout)?;
                flush_range(&parsed.visible, visible_start..parsed.visible.len(), stdout)?;
                let hint = if cfg!(target_os = "macos") {
                    "requires 4.4+; install via `brew install bash`"
                } else {
                    "requires 4.4+"
                };
                let notice = format!(
                    "\r\nuntypo: Bash {ver} detected ({hint}); running in passthrough mode.\r\n"
                );
                stdout.write_all(notice.as_bytes())?;
                stdout.flush()?;
                ctx.state = WrapperState::DegradedPassthrough;
                return Ok(());
            }
            ProtocolEvent::Cwd(dir) => {
                if !dir.is_empty() {
                    ctx.cwd = PathBuf::from(dir);
                }
            }
            ProtocolEvent::ReportPart(_)
            | ProtocolEvent::ReportNames
            | ProtocolEvent::ReportPath => apply_shell_report(ctx, event),
            ProtocolEvent::CmdStart | ProtocolEvent::Ps2Prompt | ProtocolEvent::PromptStart => {
                if matches!(ctx.state, WrapperState::Submitting { .. }) {
                    // Swallow Bash's re-echo of the submitted command before this marker.
                    visible_start = offset;
                    ctx.state = WrapperState::Passthrough;
                } else if ctx.state == WrapperState::Prompt {
                    // Buffered type-ahead executed immediately by Bash.
                    ctx.editor.reset();
                    ctx.state = WrapperState::Passthrough;
                }
            }
            ProtocolEvent::Ps1Start => {
                if !matches!(ctx.state, WrapperState::Submitting { .. })
                    && !ctx.alt_screen
                    && ctx.ps1_buffer_deadline.is_none()
                {
                    // Flush any pre-PS1 output before starting atomic PS1 buffering.
                    flush_range(&parsed.visible, visible_start..offset, stdout)?;
                    visible_start = offset;
                    ctx.ps1_buffer_deadline = Some(Instant::now() + PS1_BUFFER_TIMEOUT);
                }
            }
            ProtocolEvent::PromptReady => {
                if matches!(ctx.state, WrapperState::Submitting { .. }) {
                    // Empty line / comment where PS0 and prompt_start did not advance past echo.
                    visible_start = offset;
                }
            }
        }
    }

    if matches!(ctx.state, WrapperState::Submitting { .. }) {
        // Still waiting for PS0 / PS2 / prompt_start / prompt_ready: swallow echo chunk.
        return Ok(());
    }

    if ctx.state == WrapperState::Prompt && has_non_readline_setup_bytes(&parsed.visible) {
        // Unexpected child output while idle at prompt (e.g. background job or delayed type-ahead).
        ctx.editor.reset();
        ctx.state = WrapperState::Passthrough;
    }

    let has_prompt_ready = parsed
        .events_with_offsets()
        .last()
        .is_some_and(|(ev, _)| *ev == ProtocolEvent::PromptReady);

    if ctx.ps1_buffer_deadline.is_some() && !has_prompt_ready {
        if let Some(slice) = parsed.visible.get(visible_start..) {
            if ctx.ps1_buf.len() + slice.len() <= MAX_PS1_BUF {
                ctx.ps1_buf.extend_from_slice(slice);
                return Ok(());
            }
        }
        flush_ps1_buffer(ctx, stdout)?;
    }

    // Transition to Prompt BEFORE flushing visible PS1 bytes so the prompt never
    // appears on stdout while the wrapper is still in Passthrough.
    if let Some((last_event, last_offset)) = parsed.events_with_offsets().last() {
        if *last_event == ProtocolEvent::PromptReady && !ctx.alt_screen {
            let trailing = parsed.visible.get(last_offset..).unwrap_or(&[]);
            if has_non_readline_setup_bytes(trailing) {
                // Bash already echoed type-ahead bytes right after PS1.
                ctx.state = WrapperState::Passthrough;
            } else {
                let mut ps1_raw = ctx.ps1_buf.clone();
                if let Some(chunk_ps1) = parsed.visible.get(visible_start..last_offset) {
                    ps1_raw.extend_from_slice(chunk_ps1);
                }
                if !ps1_raw.is_empty() {
                    ctx.ps1_width = crate::editor::render::measure_prompt_tail_width(
                        &String::from_utf8_lossy(&ps1_raw),
                    );
                }
                ctx.editor.reset();
                ctx.state = WrapperState::Prompt;
            }
        }
    }

    flush_ps1_buffer(ctx, stdout)?;
    flush_range(&parsed.visible, visible_start..parsed.visible.len(), stdout)?;

    Ok(())
}

fn flush_ps1_buffer<W: io::Write>(ctx: &mut SessionCtx, stdout: &mut W) -> io::Result<()> {
    ctx.ps1_buffer_deadline = None;
    if !ctx.ps1_buf.is_empty() {
        stdout.write_all(&ctx.ps1_buf)?;
        stdout.flush()?;
        ctx.ps1_buf.clear();
    }
    Ok(())
}

fn flush_range<W: io::Write>(
    bytes: &[u8],
    range: std::ops::Range<usize>,
    stdout: &mut W,
) -> io::Result<()> {
    if let Some(slice) = bytes.get(range) {
        if !slice.is_empty() {
            stdout.write_all(slice)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

#[allow(unsafe_code)]
fn sync_winsize(from: BorrowedFd<'_>, to: BorrowedFd<'_>) -> usize {
    let mut ws = nix::libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `tiocgwinsz` and `tiocswinsz` operate on valid `winsize` struct pointers.
    if unsafe { tiocgwinsz(from.as_raw_fd(), &mut ws) }.is_ok() {
        let _ = unsafe { tiocswinsz(to.as_raw_fd(), &ws) };
        if ws.ws_col >= 20 {
            return usize::from(ws.ws_col);
        }
    }
    DEFAULT_TERM_COLS
}

fn write_all_fd(fd: BorrowedFd<'_>, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match write(fd, data) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short write to fd",
                ));
            }
            Ok(written) => {
                data = data.get(written..).unwrap_or_default();
            }
            Err(nix::errno::Errno::EAGAIN) => {
                let mut pfd = [PollFd::new(fd, PollFlags::POLLOUT)];
                let _ = poll(&mut pfd, PollTimeout::from(50_u16));
            }
            Err(nix::errno::Errno::EINTR) => {}
            Err(err) => return Err(io::Error::from(err)),
        }
    }
    Ok(())
}

fn wait_child_exit(child_pid: Pid) -> io::Result<u8> {
    loop {
        match waitpid(child_pid, Some(WaitPidFlag::empty())) {
            Ok(WaitStatus::Exited(_, code)) => {
                return Ok(u8::try_from(code).unwrap_or(1));
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                let code = 128_i32 + (sig as i32);
                return Ok(u8::try_from(code).unwrap_or(1));
            }
            Ok(_) | Err(nix::errno::Errno::EINTR) => {}
            Err(nix::errno::Errno::ECHILD) => return Ok(0),
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

/// Returns `true` if `bytes` contains anything other than benign Readline
/// prompt-setup sequences (`\e[K`, `\e[?2004h`, `\e[?2004l`, `\r`).
fn has_non_readline_setup_bytes(mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        if let Some(rest) = bytes.strip_prefix(b"\x1b[K") {
            bytes = rest;
        } else if let Some(rest) = bytes.strip_prefix(b"\x1b[?2004h") {
            bytes = rest;
        } else if let Some(rest) = bytes.strip_prefix(b"\x1b[?2004l") {
            bytes = rest;
        } else if let Some(rest) = bytes.strip_prefix(b"\r") {
            bytes = rest;
        } else {
            return true;
        }
    }
    false
}

fn invalid_nul(err: std::ffi::NulError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx(nonce: &str) -> SessionCtx {
        SessionCtx::new(nonce.to_string(), 80)
    }

    #[test]
    fn unsupported_bash_transitions_to_permanent_degraded_passthrough() {
        let mut ctx = test_ctx("n1");
        let mut out = Vec::new();
        let data = b"\x1b]7337;untypo;n1;unsupported_bash;4.2.46\x07$ ";
        assert!(process_master_bytes(&mut ctx, data, &mut out).is_ok());
        assert_eq!(ctx.state, WrapperState::DegradedPassthrough);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("4.2.46"));

        // Subsequent prompt_ready markers never leave DegradedPassthrough.
        out.clear();
        let next = b"\x1b]7337;untypo;n1;prompt_ready\x07";
        assert!(process_master_bytes(&mut ctx, next, &mut out).is_ok());
        assert_eq!(ctx.state, WrapperState::DegradedPassthrough);
        assert_eq!(out, next);
    }

    #[test]
    fn trailing_type_ahead_after_prompt_ready_stays_passthrough() {
        let mut ctx = test_ctx("n2");
        let mut out = Vec::new();

        // Alt screen blocks Prompt entry until AltScreenExited.
        let enter_alt = b"\x1b[?1049h\x1b]7337;untypo;n2;prompt_ready\x07";
        assert!(process_master_bytes(&mut ctx, enter_alt, &mut out).is_ok());
        assert!(ctx.alt_screen);
        assert_eq!(ctx.state, WrapperState::Passthrough);

        let exit_alt = b"\x1b[?1049l\x1b]7337;untypo;n2;prompt_ready\x07";
        assert!(process_master_bytes(&mut ctx, exit_alt, &mut out).is_ok());
        assert!(!ctx.alt_screen);
        assert_eq!(ctx.state, WrapperState::Prompt);

        // Trailing bytes right after PromptReady mean Bash echoed type-ahead: stay Passthrough.
        let with_trailing = b"\x1b]7337;untypo;n2;prompt_ready\x07ls";
        assert!(process_master_bytes(&mut ctx, with_trailing, &mut out).is_ok());
        assert_eq!(ctx.state, WrapperState::Passthrough);

        // Clean PromptReady with no trailing bytes enters Prompt; delayed output drops back.
        let clean = b"\x1b]7337;untypo;n2;prompt_ready\x07";
        assert!(process_master_bytes(&mut ctx, clean, &mut out).is_ok());
        assert_eq!(ctx.state, WrapperState::Prompt);

        assert!(process_master_bytes(&mut ctx, b"bg_output\n", &mut out).is_ok());
        assert_eq!(ctx.state, WrapperState::Passthrough);
    }

    #[test]
    fn decodes_single_line_bracketed_paste_and_yields_multiline_paste() {
        let mut decoder = KeyDecoder::default();

        // Split across chunks: `\x1b[200~mkdir dsoace` then `9/untypo_sil\x1b[201~\t`.
        let part1 = decoder.decode(b"\x1b[200~mkdir dsoace");
        assert!(part1.is_empty());

        let part2 = decoder.decode(b"9/untypo_sil\x1b[201~\t");
        assert_eq!(part2.len(), 2);
        assert_eq!(
            part2.first().map(|k| &k.input),
            Some(&KeyInput::Paste("mkdir dsoace9/untypo_sil".to_string()))
        );
        assert_eq!(part2.get(1).map(|k| &k.input), Some(&KeyInput::Tab));

        // Multi-line paste yields raw bytes directly to Bash.
        let multiline = decoder.decode(b"\x1b[200~echo 1\necho 2\x1b[201~");
        assert_eq!(multiline.len(), 1);
        assert!(matches!(
            multiline.first().map(|k| &k.input),
            Some(KeyInput::RawYield(_))
        ));
    }

    #[test]
    fn parse_bash_version_output_handles_common_formats() {
        assert_eq!(
            parse_bash_version_output("GNU bash, version 3.2.57(1)-release (arm64-apple-darwin23)"),
            Some((3, 2))
        );
        assert_eq!(
            parse_bash_version_output("GNU bash, version 4.2.46(2)-release (x86_64-redhat)"),
            Some((4, 2))
        );
        assert_eq!(
            parse_bash_version_output("GNU bash, version 4.4.20(1)-release"),
            Some((4, 4))
        );
        assert_eq!(
            parse_bash_version_output("GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)"),
            Some((5, 2))
        );
        assert_eq!(
            parse_bash_version_output("GNU bash, version 5.3.0(1)-release (aarch64-apple-darwin)"),
            Some((5, 3))
        );
        assert_eq!(parse_bash_version_output("not bash at all"), None);
    }

    #[test]
    fn resolve_bash_from_prefers_4_4_plus_and_respects_override() {
        let nonce = bash_hook::generate_nonce().unwrap_or_else(|_| "0000".to_string());
        let root = std::env::temp_dir().join(format!(
            "untypo_resolve_bash_{}_{}",
            std::process::id(),
            nonce
        ));
        let _ = std::fs::remove_dir_all(&root);
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        let override_bin = root.join("custom_bash");
        assert!(std::fs::create_dir_all(&old_dir).is_ok());
        assert!(std::fs::create_dir_all(&new_dir).is_ok());

        let old_bash = old_dir.join("bash");
        let new_bash = new_dir.join("bash");
        let write_fake_bash = |path: &Path, ver_line: &str| {
            let script = format!("#!/bin/sh\necho '{ver_line}'\n");
            assert!(std::fs::write(path, script).is_ok());
            assert!(std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).is_ok());
        };

        write_fake_bash(
            &old_bash,
            "GNU bash, version 3.2.57(1)-release (arm64-apple-darwin23)",
        );
        write_fake_bash(
            &new_bash,
            "GNU bash, version 5.2.37(1)-release (aarch64-apple-darwin23)",
        );
        write_fake_bash(&override_bin, "GNU bash, version 5.3.0(1)-release (custom)");

        let joined_both = std::env::join_paths([&old_dir, &new_dir]).ok();
        let resolved = resolve_bash_from(None, joined_both.as_deref(), None);
        assert_eq!(resolved, new_bash);

        let overridden =
            resolve_bash_from(Some(override_bin.as_os_str()), joined_both.as_deref(), None);
        assert_eq!(overridden, override_bin);

        let joined_old_only = std::env::join_paths([&old_dir]).ok();
        let fallback_only_dir = resolve_bash_from(None, joined_old_only.as_deref(), None);
        assert!(fallback_only_dir.is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn create_temp_rcfile_has_private_mode_self_delete_and_cleans_on_drop() {
        let handle = create_temp_rcfile("n_tmp", false);
        assert!(handle.is_ok());
        let Ok(handle) = handle else {
            return;
        };

        assert!(handle.temp_path().is_some());
        let Some(path) = handle.temp_path().map(Path::to_path_buf) else {
            return;
        };

        assert!(path.is_file());
        let mode = std::fs::metadata(&path).map_or(0, |m| m.permissions().mode() & 0o777);
        assert_eq!(mode, 0o600);

        let content = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(content.starts_with("rm -f -- '"));
        assert!(content.contains(path.to_string_lossy().as_ref()));

        drop(handle);
        assert!(!path.exists());
    }

    #[test]
    fn osc_cwd_event_updates_session_cwd_and_ignores_forged_nonce() {
        let mut ctx = test_ctx("n_cwd");
        let mut out = Vec::new();

        let valid = b"\x1b]7337;untypo;n_cwd;cwd;/var/tmp/my%25folder\x07\x1b]7337;untypo;n_cwd;prompt_ready\x07";
        assert!(process_master_bytes(&mut ctx, valid, &mut out).is_ok());
        assert_eq!(ctx.cwd, PathBuf::from("/var/tmp/my%folder"));
        assert_eq!(ctx.state, WrapperState::Prompt);

        let forged = b"\x1b]7337;untypo;bad_nonce;cwd;/etc\x07";
        assert!(process_master_bytes(&mut ctx, forged, &mut out).is_ok());
        assert_eq!(ctx.cwd, PathBuf::from("/var/tmp/my%folder"));
    }
}
