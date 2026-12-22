# untypo

[![CI](https://github.com/seberatolmez/untypo/actions/workflows/ci.yml/badge.svg)](https://github.com/seberatolmez/untypo/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/seberatolmez/untypo)](https://github.com/seberatolmez/untypo/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
![Platform: Linux & macOS x86_64 / arm64](https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20x86__64%20%7C%20arm64-lightgrey)
![Static musl](https://img.shields.io/badge/~680KB-static%20musl-green)

**A zero-dependency, typo-tolerant shell wrapper for GNU Bash with live inline ghost suggestions and mid-path beam search — built for remote Linux VMs and macOS.**

![untypo demo](assets/demo.gif)

## Why `untypo`?

Standard Bash `<Tab>` stops working the moment one character in an earlier directory segment is mistyped (`cd srv/paymnts/confgs` gives nothing). Switching remote VMs to Zsh/Fish means maintaining dotfiles everywhere, and post-error tools like `thefuck` only help *after* a command fails.

`untypo` ships as a **single ~680 KB static Rust binary** that wraps your existing `/bin/bash` over a lightweight PTY. No dotfiles, no root access, no SSH client lock-in — and whenever `untypo` has nothing to add, it gets out of your way cleanly.

## How `untypo` Compares to Alternatives

| Tool | Wraps existing Bash | Zero remote deps | Live mid-path typo fix | Inline ghost preview | Single static binary |
| :--- | :---: | :---: | :---: | :---: | :---: |
| Plain Bash / Readline | — | Yes | No | No | Built-in |
| Zsh (`zsh-autosuggestions`) / Fish | Replaces shell | Needs shell + plugins | Fish prefix only | Yes | No |
| `ble.sh` | Yes (pure Bash) | Single script load | No | Yes | No |
| `thefuck` / `pay-respects` | Post-error alias | Needs runtime / install | After command fails | No | Only `pay-respects` |
| `zoxide` / `fzf` | Complementary | Single binary | Directory jump / fuzzy UI | Preview pane | Yes |
| **`untypo`** | **Yes (`/bin/bash` PTY)** | **Yes** | **Yes (`K = 3` beam search)** | **Yes** | **Yes (~680 KB)** |

> `zoxide` and `fzf` pair great with `untypo`: keep `Ctrl+R` (`fzf`/`hstr`) and `z` for fuzzy jumps, and let `untypo` catch live typos across `cd`, `cat`, `rm`, `mkdir`, `nano`, and `sudo` arguments as you type.

## Features & Focused Demos

- **Mid-path beam search (`K = 3`):** Resolves typos across nested path segments (`cd srv/paymnts/confgs` → `↳ srv/payments/configs/`) and cycles ambiguity with a compact `Tab` bar.
- **Weighted command & QWERTY scoring:** Corrects frequent admin typos (`gerp` → `grep`, `gti` → `git`, `systmectl` → `systemctl`) ranked by adjacent transposition and history frequency.
- **Context-aware parser:** Unwraps `sudo`/`env`/`nohup`, tracks virtual `cwd` across `cd a && cat b`, filters non-executable dotfiles for `./` commands, protects `mkdir`/`touch` targets, and safely single-quotes spaces while keeping `~/` expandable.
- **Non-blocking async directory cache:** Runs bounded `readdir` (`5,000` entry cap, 2s TTL) on background workers (`30 ms` live / `150 ms` Tab budget) so hung NFS/sshfs mounts never freeze keystrokes.

<details>
<summary>Demo 1 — Context-Aware Parsing: Chained <code>cd &amp;&amp;</code>, <code>sudo</code>, <code>mkdir</code>, and Space Quoting</summary>

<br>

![untypo context-aware completion demo](assets/demo-context.gif)

</details>

<details>
<summary>Demo 2 — Safety Guards &amp; Seamless Bash Handoff: <code>⚠</code> Warning, Digit Guard, No Auto-Fix on Enter, and <code>Tab</code> Yield</summary>

<br>

![untypo safety and handoff demo](assets/demo-safety.gif)

</details>

## Keybindings

| Key | Behavior |
| :--- | :--- |
| `Tab` | Accepts inline typo fix (`↳` / `⚠`) or path/command completion, including a fix for an earlier word (`gti status  ↳ gti → git`); yields to Bash if no suggestion exists |
| `Tab` × 2 | Opens the compact candidate bar (up to 5 matches) and cycles selections |
| `→` (at EOL) | Accepts a full-line history ghost suggestion or token prefix completion |
| `Enter` | Always strips ghost preview and submits **only what you typed** (never auto-applies unaccepted typos) |
| `↑` / `↓` | Navigates command history while preserving your current typed draft |
| `Ctrl+C` | Clears ghost preview cleanly and passes interrupt to Bash |
| `Ctrl+R`, `Esc`, unknown keys | Hands the current line + cursor position back to Bash and stays in transparent passthrough until the next prompt |

## Safety Guarantees

| Guard | Behavior |
| :--- | :--- |
| **No auto-fix on `Enter`** | Unaccepted typo fixes are **never** rewritten when submitting a command. |
| **Strict digit protection** | Never fixes across numbers (`v3` will never suggest `v1` or `v2`; `log.1` stays `log.1`). |
| **Destructive `⚠` warning** | Highlights typo suggestions for `rm`, `rmdir`, `mv`, `dd`, `kill`, `chmod`, `chown`, etc. in red (`⚠`). |
| **New-target protection** | Commands like `mkdir` and `touch` only correct parent directories, leaving the new target name untouched. |
| **Remote & expansion guard** | Skips remote targets (`ssh`, `scp`, `rsync`, `docker exec`), `$VAR`, globs (`*.log`), braces, and URLs. |
| **Incomplete directory guard** | Suppresses typo suggestions on `EACCES`, directories over `5,000` entries, or timed-out network mounts. |
| **Secret, spoofing & panic safety** | Honors `HISTCONTROL=ignorespace`, authenticates `OSC 7337` hooks with a per-session 64-bit nonce, isolates `tmux` panes via `UNTYPO_PTY`, and falls back permanently to raw `PASSTHROUGH` on panic or Bash `< 4.4`. |

## Quick Install (Linux & macOS — x86_64 & arm64)

### One-Command Installer

Install the latest release binary into `~/.local/bin/untypo` with automatic OS/architecture detection and `SHA256SUMS.txt` verification (no root or Rust toolchain required):

```bash
curl -fsSL https://raw.githubusercontent.com/seberatolmez/untypo/main/install.sh | sh
```

To also append the guarded auto-launch hook to your Bash RC file (`~/.bashrc` on Linux; `~/.bash_profile` or sourced `~/.bashrc` on macOS):

```bash
curl -fsSL https://raw.githubusercontent.com/seberatolmez/untypo/main/install.sh | sh -s -- --init
```

> **macOS note:** macOS ships `/bin/bash` 3.2, whereas `untypo` requires **GNU Bash 4.4+**. Install modern Bash via Homebrew (`brew install bash`) — `untypo` automatically prefers `/opt/homebrew/bin/bash` / `/usr/local/bin/bash` (or `UNTYPO_BASH=/path/to/bash` if customized).

<details>
<summary>Manual download &amp; checksum verification (without install.sh)</summary>

```bash
OS=$(uname -s)
ARCH=$(uname -m)
case "${OS}:${ARCH}" in
  Linux:x86_64)                ASSET="untypo-linux-x86_64" ;;
  Linux:aarch64|Linux:arm64)   ASSET="untypo-linux-aarch64" ;;
  Darwin:arm64|Darwin:aarch64) ASSET="untypo-darwin-arm64" ;;
  Darwin:x86_64)               ASSET="untypo-darwin-x86_64" ;;
  *) echo "Unsupported platform: $OS/$ARCH"; exit 1 ;;
esac

mkdir -p ~/.local/bin
curl -fsSL "https://github.com/seberatolmez/untypo/releases/latest/download/${ASSET}" -o ~/.local/bin/untypo
chmod +x ~/.local/bin/untypo
curl -fsSL "https://github.com/seberatolmez/untypo/releases/latest/download/SHA256SUMS.txt" | grep "$ASSET"
sha256sum ~/.local/bin/untypo 2>/dev/null || shasum -a 256 ~/.local/bin/untypo
```

</details>

Run `untypo` opt-in inside any interactive session (ensure `~/.local/bin` is on your `PATH`). If you prefer configuring auto-launch manually without `--init`, append this guarded block to `~/.bashrc` (or `~/.bash_profile` on macOS):

```bash
# >>> untypo initialize >>>
if [ -t 0 ] && [ -t 1 ] && [ "${UNTYPO_PTY:-}" != "$(tty 2>/dev/null)" ]; then
    if command -v untypo >/dev/null 2>&1; then
        exec untypo
    elif [ -x "$HOME/.local/bin/untypo" ]; then
        exec "$HOME/.local/bin/untypo"
    fi
fi
# <<< untypo initialize <<<
```

### Uninstall

Remove the binary and any auto-launch hook blocks cleanly with a single command:

```bash
untypo uninstall
```

Or via the installer script (also supports `--dry-run` and `--keep-rc` on `untypo uninstall`):

```bash
curl -fsSL https://raw.githubusercontent.com/seberatolmez/untypo/main/install.sh | sh -s -- --uninstall
```

## How It Works & Current Scope

On Linux, `untypo` loads an ephemeral `memfd` rcfile via `--rcfile /proc/self/fd/<fd>`; on macOS (or Linux kernels without `memfd_create`), it uses a `0600` temporary rcfile that unlinks itself on line 1 as soon as Bash parses it. It chains your `PROMPT_COMMAND`, `PS0`, `PS1`, and `PS2` with nonce-authenticated `OSC 7337` boundary markers and live `$PWD` updates (`cwd`). When Bash is idle at a primary prompt, a minimal line editor computes suggestions and prints inline ANSI ghost previews; as soon as a command executes, an alternate screen (`vim`, `less`, `hstr`) opens, silent password input starts (`read -s`), or Bash-native completion (`git checkout <Tab>`) is needed, `untypo` switches transparently to byte-for-byte passthrough.

**Current scope & non-goals:**
- **Linux & macOS** (`x86_64` and `arm64`): resolves GNU Bash `4.4+` via `UNTYPO_BASH`, `PATH`, `/opt/homebrew/bin/bash`, `/usr/local/bin/bash`, or `/bin/bash`; non-TTY invocations, `-c` commands, and Bash `< 4.4` transparently fall back to raw Bash.
- Knows every command your shell can run: `$PATH` binaries, builtins, aliases, and functions, including ones you add mid-session. Names starting with `_` are left alone.
- Not a replacement for Bash — your existing `.bashrc`/`.bash_profile`, keybindings, and job control remain authoritative.

## Build & Test from Source

With Rust installed locally on Linux:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release --target x86_64-unknown-linux-musl
```

Using [Dockerfile.dev](Dockerfile.dev) on Windows/macOS to run the full Linux PTY & `tmux` integration suite:

```bash
docker build -f Dockerfile.dev -t untypo-dev .
docker run --rm -v "${PWD}:/work" -w /work untypo-dev bash -c "cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test"
```

Automated end-to-end PTY UX smoke suite (also executed on CI):

```bash
python3 scripts/smoke_pty.py --bin target/x86_64-unknown-linux-musl/release/untypo
```

For architectural invariants and layout, see [AGENTS.md](AGENTS.md).

## Contributing

Issues and pull requests are welcome! Before opening a PR, please verify formatting, strict Clippy lints (`unwrap_used`/`panic`/`indexing_slicing`/`string_slice` denied), and the Linux PTY integration tests via `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.

## License

[MIT](LICENSE)
