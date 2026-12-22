#!/usr/bin/env python3
"""Automated Unix PTY smoke test suite (Linux & macOS) for untypo staging and CI verification.

Uses only the Python standard library and runs inside an isolated temporary
sandbox and temporary HISTFILE so host user history and working directories
are never modified or exposed.
"""

from __future__ import annotations

import argparse
import fcntl
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

CSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")
OSC_RE = re.compile(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
CTRL_RE = re.compile(r"[\x00-\x08\x0b-\x1f\x7f]")


def strip_ansi(text: str) -> str:
    cleaned = OSC_RE.sub("", text)
    cleaned = CSI_RE.sub("", cleaned)
    return CTRL_RE.sub("", cleaned)


def last_frame(raw: str) -> str:
    segment = raw.split("\x1b[J")[-1] if "\x1b[J" in raw else raw
    first_line = segment.split("\n", 1)[0].split("\r", 1)[0]
    return strip_ansi(first_line)


class PtyRunner:
    def __init__(self, bin_path: str, cols: int, rows: int) -> None:
        self.cols = cols
        self.rows = rows
        self.tmp_root = tempfile.mkdtemp(prefix="untypo_smoke_")
        self.sandbox = os.path.join(self.tmp_root, "sandbox")
        self.histfile = os.path.join(self.tmp_root, "history")

        os.makedirs(os.path.join(self.sandbox, "dspace9", "repos"), exist_ok=True)
        os.makedirs(os.path.join(self.sandbox, "alpha_one"), exist_ok=True)
        os.makedirs(os.path.join(self.sandbox, "alpha_two"), exist_ok=True)

        bashrc_path = os.path.join(self.sandbox, ".bashrc")
        with open(bashrc_path, "w", encoding="utf-8") as fh:
            fh.write("# sample non-executable dotfile\n")
        os.chmod(bashrc_path, 0o644)

        run_sh_path = os.path.join(self.sandbox, "run.sh")
        with open(run_sh_path, "w", encoding="utf-8") as fh:
            fh.write("#!/usr/bin/env bash\necho ok\n")
        os.chmod(run_sh_path, 0o755)

        with open(self.histfile, "w", encoding="utf-8") as fh:
            fh.write(
                "echo long-smoke-entry --lines 200 --timestamp --raw --nostream --err --out "
                "--filter-very-long-history-entry-that-exceeds-120-terminal-columns-easily\n"
                "docker logs -f api\n"
                " echo hidden_ignorespace_secret_999\n"
            )

        master_fd, slave_fd = pty.openpty()
        winsize = struct.pack("HHHH", rows, cols, 0, 0)
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, winsize)

        env = os.environ.copy()
        env.pop("UNTYPO_PTY", None)
        env["TERM"] = "xterm-256color"
        env["HISTFILE"] = self.histfile
        env["COLUMNS"] = str(cols)
        env["LINES"] = str(rows)

        def pre_exec() -> None:
            os.setsid()
            fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)

        self.master_fd: int | None = master_fd
        self.proc = subprocess.Popen(
            [bin_path],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            env=env,
            cwd=self.sandbox,
            preexec_fn=pre_exec,
            close_fds=True,
        )
        os.close(slave_fd)

    def send(self, data: bytes) -> None:
        if self.master_fd is None:
            raise OSError("PTY master fd is closed")
        view = memoryview(data)
        sent = 0
        while sent < len(view):
            written = os.write(self.master_fd, view[sent:])
            sent += written

    def drain(self, idle_s: float = 0.14, max_s: float = 1.5) -> str:
        deadline = time.monotonic() + max_s
        last_rx = time.monotonic()
        chunks: list[bytes] = []
        while self.master_fd is not None:
            now = time.monotonic()
            if now >= deadline:
                break
            timeout = min(idle_s if chunks else max_s, deadline - now)
            ready, _, _ = select.select([self.master_fd], [], [], timeout)
            if not ready:
                if chunks and (time.monotonic() - last_rx) >= idle_s:
                    break
                if not chunks:
                    break
                continue
            try:
                data = os.read(self.master_fd, 4096)
            except OSError:
                break
            if not data:
                break
            chunks.append(data)
            last_rx = time.monotonic()
        return b"".join(chunks).decode("utf-8", errors="replace")

    def wait_prompt(self, timeout_s: float = 5.0) -> str:
        deadline = time.monotonic() + timeout_s
        buf = ""
        last_rx = time.monotonic()
        while time.monotonic() < deadline and self.master_fd is not None:
            rem = max(0.02, min(0.12, deadline - time.monotonic()))
            ready, _, _ = select.select([self.master_fd], [], [], rem)
            if ready:
                try:
                    data = os.read(self.master_fd, 4096)
                except OSError:
                    break
                if not data:
                    break
                buf += data.decode("utf-8", errors="replace")
                last_rx = time.monotonic()
                continue
            stripped = strip_ansi(buf)
            if (stripped.endswith("$ ") or stripped.endswith("# ")) and (
                time.monotonic() - last_rx >= 0.08
            ):
                return buf
        raise TimeoutError(f"timed out waiting for shell prompt; got:\n{buf!r}")

    def cancel_line(self) -> str:
        self.send(b"\x03")
        return self.wait_prompt(timeout_s=4.0)

    def close_master(self) -> None:
        if self.master_fd is not None:
            try:
                os.close(self.master_fd)
            except OSError:
                pass
            self.master_fd = None

    def wait_exit(self, timeout_s: float = 4.0) -> int:
        deadline = time.monotonic() + timeout_s
        while True:
            rc = self.proc.poll()
            if rc is not None:
                self.close_master()
                return rc
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise subprocess.TimeoutExpired(self.proc.args, timeout_s)
            if self.master_fd is not None:
                ready, _, _ = select.select([self.master_fd], [], [], min(0.05, rem))
                if ready:
                    try:
                        data = os.read(self.master_fd, 4096)
                    except OSError:
                        self.close_master()
                    else:
                        if not data:
                            self.close_master()
            else:
                time.sleep(min(0.02, rem))

    def close(self) -> None:
        self.close_master()
        try:
            if self.proc.poll() is None:
                os.killpg(self.proc.pid, signal.SIGTERM)
                self.proc.wait(timeout=2)
        except Exception:
            try:
                self.proc.kill()
                self.proc.wait(timeout=2)
            except Exception:
                pass
        shutil.rmtree(self.tmp_root, ignore_errors=True)


def run_suite(bin_path: str, cols: int, rows: int) -> int:
    resolved_bin = (
        os.path.abspath(bin_path)
        if os.sep in bin_path or "/" in bin_path
        else (shutil.which(bin_path) or os.path.abspath(bin_path))
    )
    runner = PtyRunner(resolved_bin, cols, rows)
    results: list[tuple[str, bool, str]] = []

    def record(name: str, ok: bool, detail: str) -> None:
        results.append((name, ok, detail))
        tag = "PASS" if ok else "FAIL"
        print(f"[{tag}] {name}: {detail}")

    try:
        # 1. Startup & PS1 measurement
        init_raw = runner.wait_prompt(timeout_s=6.0)
        init_stripped = strip_ansi(init_raw)
        tail_line = init_stripped.splitlines()[-1] if init_stripped else ""
        ps1_cols = len(tail_line)
        leaked_proto = "7337;untypo" in init_raw
        record(
            "startup_ps1",
            ps1_cols > 0 and not leaked_proto,
            f"ps1_cols={ps1_cols}, leaked_proto={leaked_proto}, tail={tail_line!r}",
        )

        # 2. Fix 1: PS1-aware history ghost truncation (never wraps >= cols)
        runner.send(b"echo long-")
        long_raw = runner.drain(idle_s=0.18, max_s=1.5)
        long_frame = last_frame(long_raw)
        budget = cols - (ps1_cols % cols) - 1
        long_ok = long_frame.startswith("echo long-") and len(long_frame) <= budget and "…" in long_frame
        record(
            "ps1_width_ghost_wrap",
            long_ok,
            f"len={len(long_frame)} <= budget={budget}, frame={long_frame!r}",
        )

        # 3. Fix 3: Ctrl+C prints single ^C (not double)
        ctrl_out = runner.cancel_line()
        ctrl_count = strip_ansi(ctrl_out).count("^C")
        record("single_ctrl_c", ctrl_count == 1, f"caret_c_count={ctrl_count}")

        # Ensure sandbox cwd
        runner.send(f"cd '{runner.sandbox}'\r".encode())
        runner.wait_prompt()

        # 4. Mid-path double typo (`cd dsaoce9/reps` + Tab + Enter)
        runner.send(b"cd dsaoce9/reps\t\r")
        runner.wait_prompt()
        runner.send(b"pwd\r")
        pwd_out = strip_ansi(runner.wait_prompt())
        midpath_ok = "dspace9/repos" in pwd_out
        record("midpath_double_typo", midpath_ok, f"pwd_has_repos={midpath_ok}")

        runner.send(f"cd '{runner.sandbox}'\r".encode())
        runner.wait_prompt()

        # 5. Fix 2A: Single-line bracketed paste stays in Prompt mode so Tab fixes parent
        runner.send(b"\x1b[200~mkdir dsoace9/untypo_sil\x1b[201~\t\r")
        runner.wait_prompt()
        created_dir = os.path.isdir(os.path.join(runner.sandbox, "dspace9", "untypo_sil"))
        record(
            "bracketed_paste_tab",
            created_dir,
            f"created={os.path.join(runner.sandbox, 'dspace9', 'untypo_sil')}",
        )

        # 6. Fix 2B: YieldToBash on plain printable line avoids `\x1b[7m` inverse flash
        runner.send(b"git checkout \t")
        yield_raw = runner.drain(idle_s=0.18, max_s=1.2)
        cancel_yield = runner.cancel_line()
        combined_yield = yield_raw + cancel_yield
        has_inverse = "\x1b[7m" in combined_yield
        record("yield_no_inverse_flash", not has_inverse, f"inverse_flash={has_inverse}")

        # 7. Fix 4: Exact command match + Tab yields to Bash (does NOT rewrite command buffer to sibling)
        exact_cmd = "docker" if shutil.which("docker") else "ssh"
        runner.send(exact_cmd.encode() + b"\t")
        tab1_raw = runner.drain(idle_s=0.16, max_s=1.0)
        runner.send(b"\t")
        tab2_raw = runner.drain(idle_s=0.16, max_s=1.0)
        runner.cancel_line()
        tab_tail = strip_ansi(tab1_raw + tab2_raw).splitlines()[-1] if strip_ansi(tab1_raw + tab2_raw) else ""
        rewrote_to_sibling = (
            tab_tail.endswith("docker-proxy")
            or tab_tail.endswith("dockerd")
            or tab_tail.endswith("ssh-keygen")
            or tab_tail.endswith("ssh-add")
            or "\x1b[7mdocker-proxy\x1b[0m" in (tab1_raw + tab2_raw)
        )
        record(
            "exact_cmd_tab_no_cycle",
            not rewrote_to_sibling and tab_tail.endswith(exact_cmd),
            f"cmd={exact_cmd}, tab_tail={tab_tail!r}",
        )

        # 8. Fix 5: `.` -> no `w` typo, `./bas` hides `.bashrc`, `./ru` suggests executable `run.sh`
        runner.send(b".")
        dot_frame = last_frame(runner.drain(idle_s=0.16, max_s=1.0))
        runner.cancel_line()

        runner.send(b"./bas")
        dotbas_frame = last_frame(runner.drain(idle_s=0.16, max_s=1.0))
        runner.cancel_line()

        runner.send(b"./ru")
        exec_frame = last_frame(runner.drain(idle_s=0.16, max_s=1.0))
        runner.cancel_line()

        fix5_ok = (
            "↳ w" not in dot_frame
            and ".bashrc" not in dotbas_frame
            and "run.sh" in exec_frame
        )
        record(
            "dot_and_dotfile_exec_guard",
            fix5_ok,
            f"dot={dot_frame!r}, ./bas={dotbas_frame!r}, ./ru={exec_frame!r}",
        )

        # 9. Fix 6: `cd dspace9 ` (2nd positional arg) suggests nothing
        runner.send(b"cd dspace9 ")
        cd2_frame = last_frame(runner.drain(idle_s=0.16, max_s=1.0))
        runner.cancel_line()
        cd2_ok = cd2_frame == "cd dspace9 "
        record("cd_second_arg_guard", cd2_ok, f"frame={cd2_frame!r}")

        # 10. Digit guard, no auto-fix on Enter, HISTCONTROL=ignorespace, clean exit
        runner.send(b"cd dspace7")
        digit_frame = last_frame(runner.drain(idle_s=0.16, max_s=1.0))
        runner.cancel_line()

        runner.send(b"cd dsoace9\r")
        enter_out = strip_ansi(runner.wait_prompt())

        runner.send(b" echo hidden_ignorespace\x1b[C\r")
        secret_out = strip_ansi(runner.wait_prompt())

        runner.send(b"exit 0\r")
        exit_code = runner.wait_exit(timeout_s=4.0)

        safety_ok = (
            "dspace9" not in digit_frame
            and "No such file or directory" in enter_out
            and "hidden_ignorespace_secret_999" not in secret_out
            and exit_code == 0
        )
        record(
            "safety_guards_and_exit",
            safety_ok,
            f"digit_ok={'dspace9' not in digit_frame}, enter_err={'No such file or directory' in enter_out}, "
            f"ignorespace_ok={'hidden_ignorespace_secret_999' not in secret_out}, exit_code={exit_code}",
        )
    finally:
        runner.close()

    passed = sum(1 for _, ok, _ in results if ok)
    total = len(results)
    print(f"\nSUMMARY: {passed}/{total} checks passed")
    return 0 if passed == total else 1


def main() -> int:
    parser = argparse.ArgumentParser(description="Automated Unix PTY smoke suite for untypo")
    parser.add_argument("--bin", default="untypo", help="Path to untypo binary (default: untypo)")
    parser.add_argument("--cols", type=int, default=120, help="PTY width in columns (default: 120)")
    parser.add_argument("--rows", type=int, default=30, help="PTY height in rows (default: 30)")
    args = parser.parse_args()
    return run_suite(args.bin, args.cols, args.rows)


if __name__ == "__main__":
    sys.exit(main())
