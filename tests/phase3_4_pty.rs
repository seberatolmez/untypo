//! Phase 3 & 4 Unix PTY hardening tests:
//! `mkdir` `NewTarget` guard, alt-screen & silent password passthrough,
//! type-ahead safety, `tmux` pane isolation (`UNTYPO_PTY`), and `SIGHUP` exit.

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
nix::ioctl_write_int_bad!(p34_tiocsctty, nix::libc::TIOCSCTTY);
#[cfg(not(target_os = "linux"))]
nix::ioctl_none_bad!(p34_tiocsctty, nix::libc::TIOCSCTTY);

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("untypo_p34_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("home"))?;
        fs::write(root.join("home/.bashrc"), "PS1='P34> '\n")?;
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
    read_cursor: usize,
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
                let _ = p34_tiocsctty(slave_raw, 0);
                #[cfg(not(target_os = "linux"))]
                let _ = p34_tiocsctty(slave_raw);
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
            read_cursor: 0,
        })
    }

    fn send(&self, bytes: &[u8]) -> io::Result<()> {
        let Some(master) = self.master.as_ref() else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "master closed"));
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
        let start_len = self.read_cursor;
        let deadline = Instant::now() + timeout;
        let mut buf = [0_u8; 4096];

        loop {
            if let Some(recent) = self.transcript.get(start_len..) {
                if let Some(rel_idx) = recent.find(needle) {
                    let match_end = start_len + rel_idx + needle.len();
                    let matched = self.transcript.get(start_len..match_end).unwrap_or(recent);
                    self.read_cursor = match_end;
                    return Ok(matched.to_string());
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
fn mkdir_fixes_parent_typo_without_rewriting_new_target() -> TestResult {
    let mut s = PtySession::spawn("mkdir_guard")?;
    fs::create_dir_all(s.ws.work().join("dspace9/repos"))?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    // `reops` is the new directory being created; only `dsoace9` should be corrected.
    s.send(b"mkdir dsoace9/reops\t\r")?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    assert!(
        s.ws.work().join("dspace9/reops").is_dir(),
        "expected dspace9/reops to be created"
    );

    s.exit_cleanly()
}

#[test]
fn alt_screen_and_silent_password_prompt_pass_through_cleanly() -> TestResult {
    let mut s = PtySession::spawn("alt_pw")?;
    fs::create_dir_all(s.ws.work().join("dspace9"))?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    s.send(b"printf '\\033[?1049hALT_BODY\\033[?1049l\\n'\r")?;
    let alt_out = s.read_until("P34> ", Duration::from_secs(5))?;
    assert!(alt_out.contains("ALT_BODY"), "got: {alt_out:?}");

    s.send(b"read -s -p 'PW:' pw; printf ' GOT=%s\\n' \"$pw\"\r")?;
    s.read_until("\r\nPW:", Duration::from_secs(5))?;
    s.send(b"s3cr3t!\r")?;
    let secret_out = s.read_until("P34> ", Duration::from_secs(5))?;
    assert!(secret_out.contains("GOT=s3cr3t!"), "got: {secret_out:?}");
    let before_got = secret_out.split("GOT=").next().unwrap_or("");
    assert!(
        !before_got.contains("s3cr3t!"),
        "password was echoed before GOT=: {secret_out:?}"
    );

    // Verify Prompt mode resumes cleanly after alt-screen & silent read.
    s.send(b"cd dsoace9\t\r")?;
    let cd_out = s.read_until("P34> ", Duration::from_secs(5))?;
    s.send(b"pwd\r")?;
    let pwd_out = s.read_until("P34> ", Duration::from_secs(5))?;
    assert!(
        pwd_out.contains("dspace9"),
        "cd_out={cd_out:?}\npwd_out={pwd_out:?}"
    );

    s.exit_cleanly()
}

#[test]
fn type_ahead_during_running_command_never_corrupts_next_prompt() -> TestResult {
    let mut s = PtySession::spawn("type_ahead")?;
    fs::create_dir_all(s.ws.work().join("dspace9"))?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    s.send(b"sleep 0.15; echo SLEEP_DONE\r")?;
    std::thread::sleep(Duration::from_millis(30));
    s.send(b"printf 'TYPE_%s\\n' AHEAD\r")?;

    let out = s.read_until("SLEEP_DONE", Duration::from_secs(5))?;
    assert!(out.contains("SLEEP_DONE"), "got: {out:?}");
    let type_out = s.read_until("TYPE_AHEAD", Duration::from_secs(5))?;
    assert!(type_out.contains("TYPE_AHEAD"), "got: {type_out:?}");
    s.read_until("P34> ", Duration::from_secs(5))?;

    // Next prompt after type-ahead command finishes returns cleanly to Prompt mode.
    s.send(b"cd dsoace9\t\r")?;
    s.read_until("P34> ", Duration::from_secs(5))?;
    s.send(b"pwd\r")?;
    let pwd_out = s.read_until("P34> ", Duration::from_secs(5))?;
    assert!(pwd_out.contains("dspace9"), "got: {pwd_out:?}");

    s.exit_cleanly()
}

fn has_pty_device(text: &str, prefix: &str) -> bool {
    text.contains(&format!("{prefix}/dev/pts/")) || text.contains(&format!("{prefix}/dev/ttys"))
}

#[test]
fn tmux_new_pane_launches_untypo_with_distinct_pty() -> TestResult {
    let mut s = PtySession::spawn("tmux_pane")?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    let untypo_bin = env!("CARGO_BIN_EXE_untypo");
    let mux_out = s.ws.work().join("mux.out");
    let cmd = format!(
        "echo OUTER_PTY=$UNTYPO_PTY; tmux -f /dev/null new-session -d -s untypo_mux_{} \"{}\"\r",
        std::process::id(),
        untypo_bin
    );
    s.send(cmd.as_bytes())?;
    let outer_out = s.read_until("P34> ", Duration::from_secs(5))?;
    assert!(
        has_pty_device(&outer_out, "OUTER_PTY="),
        "got: {outer_out:?}"
    );

    // Give tmux a moment to initialize inner untypo, then run a command inside the tmux pane.
    std::thread::sleep(Duration::from_millis(300));
    let send_cmd = format!(
        "tmux send-keys -t untypo_mux_{} 'printf \"INNER_PTY=%s\\n\" \"$UNTYPO_PTY\" > \"{}\"; exit 0' C-m\r",
        std::process::id(),
        mux_out.display()
    );
    s.send(send_cmd.as_bytes())?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut inner_content = String::new();
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(&mux_out) {
            if has_pty_device(&content, "INNER_PTY=") {
                inner_content = content;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    let cleanup = format!(
        "tmux kill-session -t untypo_mux_{} 2>/dev/null || true\r",
        std::process::id()
    );
    s.send(cleanup.as_bytes())?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    assert!(
        has_pty_device(&inner_content, "INNER_PTY="),
        "expected inner tmux untypo pane to export UNTYPO_PTY, got: {inner_content:?}"
    );

    s.exit_cleanly()
}

#[test]
fn closing_master_pty_propagates_sighup_and_exits_cleanly() -> TestResult {
    let mut s = PtySession::spawn("sighup")?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    // Drop master fd to simulate SSH disconnect (hangup).
    drop(s.master.take());

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    while Instant::now() < deadline {
        if s.child.try_wait()?.is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(exited, "expected untypo to exit cleanly after PTY hangup");
    Ok(())
}

#[test]
fn single_line_paste_stays_in_prompt_and_ctrl_c_prints_once_without_yield_flash() -> TestResult {
    let mut s = PtySession::spawn("ux_fixes")?;
    fs::create_dir_all(s.ws.work().join("dspace9"))?;
    s.read_until("P34> ", Duration::from_secs(5))?;

    // 1. Single-line bracketed paste must stay in Prompt mode so Tab fixes `dsoace9`.
    s.send(b"\x1b[200~mkdir dsoace9/untypo_sil\x1b[201~\t\r")?;
    s.read_until("P34> ", Duration::from_secs(5))?;
    assert!(
        s.ws.work().join("dspace9/untypo_sil").is_dir(),
        "expected pasted mkdir dsoace9/untypo_sil + Tab to create dspace9/untypo_sil"
    );

    // 2. Ctrl+C must emit `^C` only once and return cleanly to Prompt mode.
    s.send(b"echo cancel_me\x03")?;
    let ctrl_c_out = s.read_until("P34> ", Duration::from_secs(5))?;
    assert_eq!(
        ctrl_c_out.matches("^C").count(),
        1,
        "expected single ^C, got: {ctrl_c_out:?}"
    );

    // 3. YieldToBash on a plain printable line must NOT flash Readline inverse video (`\x1b[7m`).
    s.send(b"printf 'plain_yield_ok'\t")?;
    std::thread::sleep(Duration::from_millis(120));
    s.send(b"\x03")?;
    let yield_out = s.read_until("P34> ", Duration::from_secs(5))?;
    assert!(
        !yield_out.contains("\x1b[7m"),
        "unexpected inverse-video flash during YieldToBash: {yield_out:?}"
    );

    s.exit_cleanly()
}
