#!/bin/sh
# Re-records the README GIFs. Needs Docker and a Linux x86_64 build of untypo.
# Usage: sh demos/record.sh [path-to-untypo-binary]
set -eu
cd "$(dirname "$0")/.."
bin="${1:-target/x86_64-unknown-linux-musl/release/untypo}"
[ -f "$bin" ] || { printf 'error: no untypo binary at %s\n' "$bin" >&2; exit 1; }
cp "$bin" demos/.untypo
trap 'rm -f demos/.untypo' EXIT
docker build -q -t untypo-demos demos >/dev/null
root=$(pwd -W 2>/dev/null || pwd)
pids=""
for tape in demo earlier-word safety; do
    MSYS_NO_PATHCONV=1 docker run --rm -v "$root:/vhs" --entrypoint sh untypo-demos \
        -c 'install -m 755 demos/.untypo /usr/local/bin/untypo && exec vhs "demos/$1.tape"' sh "$tape" &
    pids="$pids $!"
done
for pid in $pids; do wait "$pid"; done
