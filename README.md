# untypo

**See the typo fix before you press Enter. For Bash, on any server.**

[![CI](https://github.com/seberatolmez/untypo/actions/workflows/ci.yml/badge.svg)](https://github.com/seberatolmez/untypo/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/seberatolmez/untypo)](https://github.com/seberatolmez/untypo/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

![Typing "cd srv/paymnts/confgs" shows the corrected path next to the cursor, and Tab applies it](assets/demo.gif)

untypo runs your normal Bash and shows a correction next to the cursor when you mistype a command or a path. Press `Tab` to accept it, or keep typing to ignore it.

It is one file under 1 MB for Linux and macOS. It needs no root access, and your `.bashrc`, prompt, and key bindings keep working.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/seberatolmez/untypo/main/install.sh | sh
```

Or with Homebrew, on macOS or Linux:

```bash
brew install seberatolmez/tap/untypo
```

Or with Rust's package manager:

```bash
cargo install untypo
```

Then start it in any Bash session:

```bash
untypo
```

The install script checks the download against its SHA-256 checksum and puts `untypo` in `~/.local/bin`. To start it with every new shell, run the script with `--init`:

```bash
curl -fsSL https://raw.githubusercontent.com/seberatolmez/untypo/main/install.sh | sh -s -- --init
```

**On macOS**, untypo needs Bash 4.4 or newer, and macOS ships 3.2. Homebrew installs a current one along with untypo. With the script or cargo, run `brew install bash` first.

[Manual download, auto-start by hand, and uninstalling](docs/install.md)

## What it fixes

**Several typos in one path**, in any directory along the way:

```console
$ cd srv/paymnts/confgs  ↳ srv/payments/configs/
```

**Commands**, including your own aliases and functions:

```console
$ gerp  ↳ grep
```

**Words you already typed past.** The fix stays until you accept it or run the line:

![Typing "gti status --short" keeps showing "gti → git", and Tab fixes it in place](assets/demo-earlier-word.gif)

It also follows `cd app && cat ...`, looks past `sudo` and `env`, and quotes names with spaces for you. Commands from your history appear as grey text, which `→` accepts.

## Keys

| Key | What it does |
| :--- | :--- |
| `Tab` | Accepts the fix or completion. With nothing to suggest, Bash completes as usual |
| `Tab` again | Cycles through other matches |
| `→` at the end of the line | Accepts the grey history suggestion |
| `Enter` | Runs exactly what you typed, never the suggestion |
| `Ctrl+R`, `Esc`, and other keys | Go to Bash |

## Safe on servers

![Typing "rm srv/lgos/app.log" shows a red warning, and Enter runs the line unchanged](assets/demo-safety.gif)

- **`Enter` never applies a fix.** What you typed is what runs.
- **Risky commands are marked.** Fixes for `rm`, `mv`, `dd`, `kill`, `chmod`, and similar commands appear in red with `⚠`.
- **Numbers are never changed.** `v3` is never corrected to `v2`, nor `db1` to `db2`.
- **New names are left alone.** `mkdir` and `touch` only get their parent directories corrected.
- **Remote paths, `$VARIABLES`, globs, and URLs are skipped.**
- **Slow disks don't block typing.** If a directory takes too long to read, there is just no suggestion.

If something goes wrong inside untypo, it steps aside and passes everything straight to Bash.

## Other tools

- **Bash itself** can fix a misspelled directory on `Tab` with `shopt -s dirspell direxpand`. If you mostly mistype one directory at a time, that may be all you need. It shows no preview, and did not fix the two-typo path above when we tried it.
- **[thefuck](https://github.com/nvbn/thefuck)** corrects a command after it has failed. untypo shows the fix before you run it.
- **[ble.sh](https://github.com/akinomyoga/ble.sh)** and **[Flyline](https://github.com/HalFrgrd/flyline)** replace Bash's line editor and add much more, such as syntax highlighting. Choose one of them if you want a richer prompt overall.
- **Zsh and Fish** are different shells. untypo is for machines where you stay on Bash.
- **[fzf](https://github.com/junegunn/fzf)** and **[zoxide](https://github.com/ajeetdsouza/zoxide)** solve other problems and can be used alongside untypo.

## More

- [How it works, and its limits](docs/how-it-works.md)
- [Contributing, building, and testing](CONTRIBUTING.md)
- [Report a bug](https://github.com/seberatolmez/untypo/issues)

untypo was called `bosh` up to v0.2.0. [Upgrading from bosh](docs/install.md#upgrading-from-bosh)

## License

[MIT](LICENSE)
