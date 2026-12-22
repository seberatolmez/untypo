#!/bin/sh
set -eu

# Offline smoke tests for install.sh and `untypo uninstall`.
# Usage: sh scripts/test_install_sh.sh <path-to-untypo-binary>

if [ "$#" -lt 1 ]; then
    printf 'Usage: %s <path-to-untypo-binary>\n' "$0" >&2
    exit 1
fi

UNTYPO_BIN="$1"
[ -x "$UNTYPO_BIN" ] || {
    printf 'error: binary is not executable: %s\n' "$UNTYPO_BIN" >&2
    exit 1
}

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "${SCRIPT_DIR}/.." && pwd)
INSTALLER="${REPO_ROOT}/install.sh"

# Ensure Unix LF line endings and POSIX syntax.
if [ "$(wc -c < "$INSTALLER")" -ne "$(tr -d '\r' < "$INSTALLER" | wc -c)" ]; then
    printf 'FAIL: install.sh contains CRLF characters\n' >&2
    exit 1
fi
sh -n "$INSTALLER"
printf '[PASS] install.sh syntax and LF check\n'

uname_s=$(uname -s)
uname_m=$(uname -m)
case "${uname_s}:${uname_m}" in
    Linux:x86_64|Linux:amd64) ASSET="untypo-linux-x86_64" ;;
    Linux:aarch64|Linux:arm64) ASSET="untypo-linux-aarch64" ;;
    Darwin:arm64|Darwin:aarch64) ASSET="untypo-darwin-arm64" ;;
    Darwin:x86_64|Darwin:amd64) ASSET="untypo-darwin-x86_64" ;;
    *)
        printf 'error: unsupported test host: %s/%s\n' "$uname_s" "$uname_m" >&2
        exit 1
        ;;
esac

compute_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        openssl dgst -sha256 "$1" | awk '{print $NF}'
    fi
}

TMP_WORK=$(mktemp -d "${TMPDIR:-/tmp}/untypo_inst_test.XXXXXX")
cleanup() {
    rm -rf "$TMP_WORK"
}
trap cleanup EXIT HUP INT TERM

MIRROR="${TMP_WORK}/mirror"
FAKE_HOME="${TMP_WORK}/home"
INSTALL_DIR="${FAKE_HOME}/.local/bin"
mkdir -p "$MIRROR" "$FAKE_HOME"

cp "$UNTYPO_BIN" "${MIRROR}/${ASSET}"
DIGEST=$(compute_sha256 "${MIRROR}/${ASSET}")
printf '%s  %s\n' "$DIGEST" "$ASSET" > "${MIRROR}/SHA256SUMS.txt"

if [ "$uname_s" = "Darwin" ]; then
    TARGET_RC="${FAKE_HOME}/.bash_profile"
else
    TARGET_RC="${FAKE_HOME}/.bashrc"
fi
printf 'export EXISTING_USER_VAR=keep_me\n' > "$TARGET_RC"

# 1. Install with --init and verify version + hook creation.
HOME="$FAKE_HOME" UNTYPO_DOWNLOAD_BASE_URL="file://${MIRROR}" \
    sh "$INSTALLER" --install-dir "$INSTALL_DIR" --init
[ -x "${INSTALL_DIR}/untypo" ]
"${INSTALL_DIR}/untypo" --version | grep -q '^untypo '
grep -Fq '# >>> untypo initialize >>>' "$TARGET_RC"
grep -Fq 'export EXISTING_USER_VAR=keep_me' "$TARGET_RC"
printf '[PASS] install.sh --init installed binary and appended hook\n'

# 2. Re-running --init is idempotent (exactly 1 marker).
HOME="$FAKE_HOME" UNTYPO_DOWNLOAD_BASE_URL="file://${MIRROR}" \
    sh "$INSTALLER" --install-dir "$INSTALL_DIR" --init
MARKER_COUNT=$(grep -c '# >>> untypo initialize >>>' "$TARGET_RC")
[ "$MARKER_COUNT" -eq 1 ]
printf '[PASS] install.sh --init is idempotent\n'

# 3. Tampered checksum aborts and preserves existing binary.
cp "${MIRROR}/SHA256SUMS.txt" "${MIRROR}/SHA256SUMS.txt.bak"
printf '%s  %s\n' "0000000000000000000000000000000000000000000000000000000000000000" "$ASSET" > "${MIRROR}/SHA256SUMS.txt"
if HOME="$FAKE_HOME" UNTYPO_DOWNLOAD_BASE_URL="file://${MIRROR}" \
    sh "$INSTALLER" --install-dir "$INSTALL_DIR" >/dev/null 2>&1; then
    printf 'FAIL: tampered checksum unexpectedly succeeded\n' >&2
    exit 1
fi
[ -x "${INSTALL_DIR}/untypo" ]
mv -f "${MIRROR}/SHA256SUMS.txt.bak" "${MIRROR}/SHA256SUMS.txt"
printf '[PASS] install.sh rejects mismatched SHA-256 checksum\n'

# 4. `untypo uninstall --dry-run` leaves binary & hook intact.
HOME="$FAKE_HOME" "${INSTALL_DIR}/untypo" uninstall --dry-run
[ -x "${INSTALL_DIR}/untypo" ]
grep -Fq '# >>> untypo initialize >>>' "$TARGET_RC"
printf '[PASS] untypo uninstall --dry-run leaves files untouched\n'

# 5. `untypo uninstall` removes binary & hook while keeping unrelated RC content.
HOME="$FAKE_HOME" "${INSTALL_DIR}/untypo" uninstall
[ ! -e "${INSTALL_DIR}/untypo" ]
if grep -Fq '# >>> untypo initialize >>>' "$TARGET_RC"; then
    printf 'FAIL: untypo hook still present after untypo uninstall\n' >&2
    exit 1
fi
grep -Fq 'export EXISTING_USER_VAR=keep_me' "$TARGET_RC"
printf '[PASS] untypo uninstall cleanly removed binary and hook\n'

# 6. Re-install then `install.sh --uninstall` also cleans up everything.
HOME="$FAKE_HOME" UNTYPO_DOWNLOAD_BASE_URL="file://${MIRROR}" \
    sh "$INSTALLER" --install-dir "$INSTALL_DIR" --init
[ -x "${INSTALL_DIR}/untypo" ]
grep -Fq '# >>> untypo initialize >>>' "$TARGET_RC"

HOME="$FAKE_HOME" sh "$INSTALLER" --install-dir "$INSTALL_DIR" --uninstall
[ ! -e "${INSTALL_DIR}/untypo" ]
if grep -Fq '# >>> untypo initialize >>>' "$TARGET_RC"; then
    printf 'FAIL: untypo hook still present after install.sh --uninstall\n' >&2
    exit 1
fi
grep -Fq 'export EXISTING_USER_VAR=keep_me' "$TARGET_RC"
printf '[PASS] install.sh --uninstall cleanly removed binary and hook\n'

# 7. --init replaces a hook left behind by releases named `bosh`.
{
    printf '# >>> bosh initialize >>>\n'
    printf 'exec bosh\n'
    printf '# <<< bosh initialize <<<\n'
} >> "$TARGET_RC"
HOME="$FAKE_HOME" UNTYPO_DOWNLOAD_BASE_URL="file://${MIRROR}" \
    sh "$INSTALLER" --install-dir "$INSTALL_DIR" --init
if grep -Fq 'bosh' "$TARGET_RC"; then
    printf 'FAIL: hook from the former name still present after --init\n' >&2
    exit 1
fi
[ "$(grep -c '# >>> untypo initialize >>>' "$TARGET_RC")" -eq 1 ]
grep -Fq 'export EXISTING_USER_VAR=keep_me' "$TARGET_RC"
printf '[PASS] install.sh --init replaces the hook from the former name\n'
