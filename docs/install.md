# Installing untypo

The [README](../README.md#install) has the one-command installer. This page covers everything else.

## Manual download

```bash
OS=$(uname -s)
ARCH=$(uname -m)
case "${OS}:${ARCH}" in
  Linux:x86_64)                ASSET="untypo-linux-x86_64" ;;
  Linux:aarch64|Linux:arm64)   ASSET="untypo-linux-aarch64" ;;
  Darwin:arm64|Darwin:aarch64) ASSET="untypo-darwin-arm64" ;;
  Darwin:x86_64)               ASSET="untypo-darwin-x86_64" ;;
  *) echo "Unsupported platform: $OS/$ARCH" ;;
esac

mkdir -p ~/.local/bin
curl -fsSL "https://github.com/seberatolmez/untypo/releases/latest/download/${ASSET}" -o ~/.local/bin/untypo
chmod +x ~/.local/bin/untypo
```

Compare the two checksums:

```bash
curl -fsSL "https://github.com/seberatolmez/untypo/releases/latest/download/SHA256SUMS.txt" | grep "$ASSET"
sha256sum ~/.local/bin/untypo 2>/dev/null || shasum -a 256 ~/.local/bin/untypo
```

If your shell cannot find `untypo`, add `~/.local/bin` to your `PATH`.

## Homebrew on Intel Macs

`brew install seberatolmez/tap/untypo` can take 10 minutes or more on an Intel Mac, because Homebrew has no prebuilt Bash for it and compiles one.

## Start with every shell

`install.sh --init` adds this block for you. To add it by hand, put it at the end of `~/.bashrc`, or `~/.bash_profile` on macOS:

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

## Choose which Bash to run

untypo uses the first Bash 4.4 or newer it finds on your `PATH`, then looks in the usual Homebrew and system locations. To pick one yourself:

```bash
UNTYPO_BASH=/path/to/bash untypo
```

## Uninstall

This removes the program and the auto-start block:

```bash
untypo uninstall
```

If you installed with Homebrew, run `untypo uninstall` first to remove the auto-start block, then `brew uninstall untypo`.

If you installed with cargo, use `cargo uninstall untypo` instead, and delete the auto-start block from your startup file if you added one.

Add `--dry-run` to see what would be removed, or `--keep-rc` to leave your startup files alone. The installer can do the same:

```bash
curl -fsSL https://raw.githubusercontent.com/seberatolmez/untypo/main/install.sh | sh -s -- --uninstall
```

## Upgrading from bosh

untypo was called `bosh` up to v0.2.0.

1. Run the installer again. Use `--init` if you had auto-start on, and it replaces the old block.
2. Delete the old program with `rm ~/.local/bin/bosh`. The installer does not do this, because the file could be the Cloud Foundry `bosh` CLI.
3. Rename any `BOSH_*` environment variables you set to `UNTYPO_*`.
