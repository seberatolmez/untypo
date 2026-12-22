//! End-to-end Unix PTY integration tests for Phase 2 live completion and typo fixing.

#![cfg(unix)]
#![allow(clippy::missing_errors_doc)]

use std::fs;
use std::io;
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::pty::openpty;
use nix::unistd::{dup2, setsid, write};

static SPAWN_LOCK: Mutex<()> = Mutex::new(());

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

#[cfg(target_os = "linux")]
nix::ioctl_write_int_bad!(p2_tiocsctty, nix::libc::TIOCSCTTY);
#[cfg(not(target_os = "linux"))]
nix::ioctl_none_bad!(p2_tiocsctty, nix::libc::TIOCSCTTY);

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("untypo_p2_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("home"))?;
        fs::write(root.join("home/.bashrc"), "PS1='P2> '\n")?;
        Ok(Self { root })
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn work(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct PtySession {
    master: Option<OwnedFd>,
    child: Child,
    ws: TempWorkspace,
    transcript: String,
}

impl PtySession {
    #[allow(unsafe_code)]
    fn spawn(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let ws = TempWorkspace::new(tag)?;
        let spawn_guard = SPAWN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pty = openpty(None, None)?;
        let slave_raw = pty.slave.as_raw_fd();
        let master_raw = pty.master.as_raw_fd();
        set_cloexec(master_raw)?;
        set_cloexec(slave_raw)?;
        set_nonblocking(master_raw)?;

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_untypo"));
        cmd.current_dir(ws.work())
            .env("HOME", ws.home())
            .env("TERM", "xterm-256color")
            .env_remove("UNTYPO_PTY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        // SAFETY: `setsid`, `ioctl(TIOCSCTTY)`, `dup2`, and `close` are async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                let _ = setsid();
                #[cfg(target_os = "linux")]
                let _ = p2_tiocsctty(slave_raw, 0);
                #[cfg(not(target_os = "linux"))]
                let _ = p2_tiocsctty(slave_raw);
                let _ = dup2(slave_raw, nix::libc::STDIN_FILENO);
                let _ = dup2(slave_raw, nix::libc::STDOUT_FILENO);
                let _ = dup2(slave_raw, nix::libc::STDERR_FILENO);
                if slave_raw > 2 {
                    let _ = nix::libc::close(slave_raw);
                }
                if master_raw > 2 {
                    let _ = nix::libc::close(master_raw);
                }
                Ok(())
            });
        }

        let child = cmd.spawn()?;
        drop(pty.slave);
        drop(spawn_guard);

        Ok(Self {
            master: Some(pty.master),
            child,
            ws,
            transcript: String::new(),
        })
    }

    fn send(&self, bytes: &[u8]) -> io::Result<()> {
        let Some(master) = self.master.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "master fd closed",
            ));
        };
        let mut rest = bytes;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !rest.is_empty() {
            match write(master.as_fd(), rest) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short write to test PTY",
                    ));
                }
                Ok(n) => {
                    rest = rest.get(n..).unwrap_or_default();
                }
                Err(nix::errno::Errno::EAGAIN) => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out writing to test PTY",
                        ));
                    }
                    let mut pfd = [PollFd::new(master.as_fd(), PollFlags::POLLOUT)];
                    let _ = poll(&mut pfd, PollTimeout::from(50_u16));
                }
                Err(nix::errno::Errno::EINTR) => {}
                Err(err) => return Err(io::Error::from(err)),
            }
        }
        Ok(())
    }

    fn read_until(
        &mut self,
        needle: &str,
        timeout: Duration,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let start_len = self.transcript.len();
        let deadline = Instant::now() + timeout;
        let mut buf = [0_u8; 4096];

        loop {
            if let Some(recent) = self.transcript.get(start_len..) {
                if recent.contains(needle) {
                    return Ok(recent.to_string());
                }
            }

            let now = Instant::now();
            if now >= deadline {
                let recent = self.transcript.get(start_len..).unwrap_or_default();
                return Err(format!("timeout waiting for '{needle}'; recent:\n{recent:?}").into());
            }

            let Some(master) = self.master.as_ref() else {
                return Err("master fd closed".into());
            };
            let rem_ms = u16::try_from(deadline.saturating_duration_since(now).as_millis().min(50))
                .unwrap_or(50);
            let mut fds = [PollFd::new(master.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, PollTimeout::from(rem_ms)) {
                Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                Err(err) => return Err(Box::new(io::Error::from(err))),
            }

            let revents = fds
                .first()
                .and_then(|p| p.revents())
                .unwrap_or_else(PollFlags::empty);

            let mut saw_data = false;
            loop {
                match nix::unistd::read(master.as_raw_fd(), &mut buf) {
                    Ok(0) | Err(nix::errno::Errno::EIO) => {
                        let recent = self.transcript.get(start_len..).unwrap_or_default();
                        return Err(format!("EOF before '{needle}'; recent:\n{recent:?}").into());
                    }
                    Ok(n) => {
                        if let Some(chunk) = buf.get(..n) {
                            self.transcript.push_str(&String::from_utf8_lossy(chunk));
                            saw_data = true;
                        }
                    }
                    Err(nix::errno::Errno::EAGAIN) => break,
                    Err(nix::errno::Errno::EINTR) => {}
                    Err(err) => return Err(Box::new(io::Error::from(err))),
                }
            }

            if !saw_data
                && revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
            {
                break;
            }
        }

        let recent = self.transcript.get(start_len..).unwrap_or_default();
        Err(format!("EOF before '{needle}'; recent:\n{recent:?}").into())
    }

    fn drain_master(&mut self) {
        let mut buf = [0_u8; 4096];
        let mut reached_eof = false;
        if let Some(master) = self.master.as_ref() {
            loop {
                match nix::unistd::read(master.as_raw_fd(), &mut buf) {
                    Ok(0) | Err(nix::errno::Errno::EIO) => {
                        reached_eof = true;
                        break;
                    }
                    Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                    Err(_) => break,
                }
            }
        }
        if reached_eof {
            drop(self.master.take());
        }
    }

    fn exit_cleanly(mut self) -> TestResult {
        self.send(b"exit 0\r")?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            self.drain_master();
            if let Some(status) = self.child.try_wait()? {
                drop(self.master.take());
                assert!(status.success(), "untypo exited with {status}");
                return Ok(());
            }
            if Instant::now() >= deadline {
                drop(self.master.take());
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err("timed out waiting for untypo to exit".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        drop(self.master.take());
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn tab_fixes_mid_path_typo_in_live_bash_session() -> TestResult {
    let mut s = PtySession::spawn("midpath")?;
    fs::create_dir_all(s.ws.work().join("dspace9/repos"))?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"cd dsoace9/reps\t\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"pwd\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(
        out.contains("dspace9/repos"),
        "expected cd into corrected mid-path, got: {out:?}"
    );

    s.exit_cleanly()
}

#[test]
fn enter_never_auto_applies_unaccepted_typo_fix() -> TestResult {
    let mut s = PtySession::spawn("no_auto_enter")?;
    fs::create_dir_all(s.ws.work().join("dspace9"))?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"cd dsoace9\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(
        out.contains("No such file or directory"),
        "expected bash error for unaccepted typo, got: {out:?}"
    );

    s.exit_cleanly()
}

#[test]
fn right_arrow_accepts_history_and_respects_ignorespace() -> TestResult {
    let mut s = PtySession::spawn("hist_ignorespace")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"printf 'TOK_%s\\n' magic99\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    // Accept full history line with Right arrow.
    s.send(b"printf 'TOK_\x1b[C\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(out.contains("TOK_magic99"), "got: {out:?}");

    // Leading-space command must NOT be suggested from history.
    s.send(b" echo secret_never_suggest\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b" echo sec\x1b[C\r")?;
    let secret_out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(
        !secret_out.contains("secret_never_suggest"),
        "leading-space command leaked into suggestion: {secret_out:?}"
    );

    s.exit_cleanly()
}

#[test]
fn double_tab_cycles_multiple_directory_candidates() -> TestResult {
    let mut s = PtySession::spawn("double_tab")?;
    fs::create_dir_all(s.ws.work().join("alpha_one"))?;
    fs::create_dir_all(s.ws.work().join("alpha_two"))?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    // 1st Tab -> alpha_one/, 2nd Tab -> alpha_two/
    s.send(b"cd alpha_\t\t\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"pwd\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(
        out.contains("alpha_two"),
        "expected 2nd Tab to cycle to alpha_two, got: {out:?}"
    );

    s.exit_cleanly()
}

#[test]
fn osc_cwd_tracks_cd_into_directory_with_spaces() -> TestResult {
    let mut s = PtySession::spawn("osc_cwd_spaces")?;
    fs::create_dir_all(s.ws.work().join("sub dir/target_folder"))?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"cd 'sub dir'\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"cd targt_folder\t\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"pwd\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(
        out.contains("sub dir/target_folder"),
        "expected OSC cwd tracking into directory with spaces, got: {out:?}"
    );

    s.exit_cleanly()
}

#[test]
fn aliases_and_path_changes_become_known_commands() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let mut s = PtySession::spawn("shellnames")?;
    let tools = s.ws.work().join("tools dir");
    fs::create_dir_all(&tools)?;
    let tool = tools.join("untypotool");
    fs::write(&tool, "#!/bin/sh\necho TOOL_\"RAN\"\n")?;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755))?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    // Unknown until the alias exists, known right after, unknown again after unalias.
    s.send(b"grepp")?;
    s.read_until("↳ grep", Duration::from_secs(5))?;
    s.send(b"\x03")?;
    s.read_until("P2> ", Duration::from_secs(5))?;
    s.send(b"alias grepp='echo ALIAS_\"RAN\"'\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;
    s.send(b"grepp\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(out.contains("ALIAS_RAN"), "alias did not run: {out:?}");
    assert!(!out.contains('↳'), "alias was flagged as a typo: {out:?}");
    s.send(b"unalias grepp\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;
    s.send(b"grepp")?;
    s.read_until("↳ grep", Duration::from_secs(5))?;
    s.send(b"\x03")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    // Executables on a directory added to PATH inside the session are indexed.
    s.send(b"PATH=\"$PWD/tools dir:$PATH\"\r")?;
    s.read_until("P2> ", Duration::from_secs(5))?;
    s.send(b"untypotol\t\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(out.contains("TOOL_RAN"), "new tool did not run: {out:?}");

    s.exit_cleanly()
}

#[test]
fn tab_fixes_a_word_left_behind_the_cursor() -> TestResult {
    let mut s = PtySession::spawn("earlier")?;
    fs::create_dir_all(s.ws.work().join("srv/payments/configs"))?;
    fs::write(s.ws.work().join("srv/payments/configs/found.txt"), "")?;
    s.read_until("P2> ", Duration::from_secs(5))?;

    s.send(b"ls srv/paymnts/confgs -a")?;
    s.read_until(
        "↳ srv/paymnts/confgs → srv/payments/configs/",
        Duration::from_secs(5),
    )?;
    // Enter alone must still submit exactly what was typed.
    s.send(b"\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(!out.contains("found.txt"), "fix applied on Enter: {out:?}");

    s.send(b"ls srv/paymnts/confgs -a\t\r")?;
    let out = s.read_until("P2> ", Duration::from_secs(5))?;
    assert!(out.contains("found.txt"), "fix not applied by Tab: {out:?}");

    s.exit_cleanly()
}
