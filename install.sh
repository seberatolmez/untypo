#!/bin/sh
set -eu

# One-command installer and uninstaller for untypo (Linux & macOS).

REPO="${UNTYPO_REPO:-seberatolmez/untypo}"
VERSION="${UNTYPO_VERSION:-latest}"
INSTALL_DIR="${UNTYPO_INSTALL_DIR:-${HOME}/.local/bin}"
BASE_URL_OVERRIDE="${UNTYPO_DOWNLOAD_BASE_URL:-}"
INIT_SHELL=0
UNINSTALL_MODE=0
RCFILE_OVERRIDE=""

HOOK_START="# >>> untypo initialize >>>"
HOOK_END="# <<< untypo initialize <<<"
# Markers written by releases up to v0.2.0, when the project was named bosh.
OLD_HOOK_START="# >>> bosh initialize >>>"
OLD_HOOK_END="# <<< bosh initialize <<<"

log() {
    printf '%s\n' "$*"
}

warn() {
    printf 'untypo installer warning: %s\n' "$*" >&2
}

die() {
    printf 'untypo installer error: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: install.sh [OPTIONS]

Options:
  --version <TAG>       Install a specific release tag (e.g. v0.3.0) or "latest"
  --install-dir <DIR>   Install binary into DIR (default: ~/.local/bin)
  --init                Append opt-in auto-launch hook to your Bash RC file
  --rcfile <PATH>       Target RC file for --init (implies --init)
  --uninstall           Remove installed binary and untypo shell hooks
  -h, --help            Show this help message

Environment variables:
  UNTYPO_REPO             GitHub repo slug (default: seberatolmez/untypo)
  UNTYPO_VERSION          Release tag or "latest" (default: latest)
  UNTYPO_INSTALL_DIR      Install directory (default: ~/.local/bin)
  UNTYPO_DOWNLOAD_BASE_URL Override release download base URL (for offline mirrors)
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --version)
            [ "$#" -ge 2 ] || die "--version requires an argument"
            VERSION="$2"
            shift 2
            ;;
        --install-dir)
            [ "$#" -ge 2 ] || die "--install-dir requires an argument"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --init)
            INIT_SHELL=1
            shift
            ;;
        --rcfile)
            [ "$#" -ge 2 ] || die "--rcfile requires an argument"
            RCFILE_OVERRIDE="$2"
            INIT_SHELL=1
            shift 2
            ;;
        --uninstall)
            UNINSTALL_MODE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1"
            ;;
    esac
done

detect_os() {
    uname_s=$(uname -s)
    case "$uname_s" in
        Linux) printf 'linux' ;;
        Darwin) printf 'darwin' ;;
        *) die "unsupported OS: $uname_s (untypo supports Linux and macOS)" ;;
    esac
}

detect_asset() {
    os_name=$(detect_os)
    arch=$(uname -m)
    case "${os_name}:${arch}" in
        linux:x86_64|linux:amd64) printf 'untypo-linux-x86_64' ;;
        linux:aarch64|linux:arm64) printf 'untypo-linux-aarch64' ;;
        darwin:arm64|darwin:aarch64) printf 'untypo-darwin-arm64' ;;
        darwin:x86_64|darwin:amd64) printf 'untypo-darwin-x86_64' ;;
        *) die "unsupported platform: ${os_name} (${arch})" ;;
    esac
}

download_file() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$url" -o "$dest"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        die "neither curl nor wget is installed"
    fi
}

compute_sha256() {
    file_path="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file_path" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file_path" | awk '{print tolower($1)}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$file_path" | awk '{print tolower($NF)}'
    else
        die "cannot verify SHA-256 checksum (sha256sum, shasum, and openssl are missing)"
    fi
}

expected_sha256() {
    sums_file="$1"
    asset_name="$2"
    awk -v target="$asset_name" '
        {
            name = $2
            sub(/^\*/, "", name)
            sub(/^.*\//, "", name)
            if (name == target) {
                print tolower($1)
                exit 0
            }
        }
    ' "$sums_file"
}

strip_hooks_from_file() {
    rc_path="$1"
    [ -f "$rc_path" ] || return 0

    tmp_rc="${rc_path}.untypo_tmp.$$"
    changed_flag="${rc_path}.untypo_changed.$$"
    rm -f "$tmp_rc" "$changed_flag"

    if awk -v start_mark="$HOOK_START" -v end_mark="$HOOK_END" \
        -v old_start_mark="$OLD_HOOK_START" -v old_end_mark="$OLD_HOOK_END" -v changed_file="$changed_flag" '
        function trim(s) {
            gsub(/^[ \t\r]+|[ \t\r]+$/, "", s)
            return s
        }
        {
            lines[NR] = $0
        }
        END {
            l1 = "if [ -t 0 ] && [ -t 1 ] && [ \"${BOSH_PTY:-}\" != \"$(tty 2>/dev/null)\" ] && command -v bosh >/dev/null 2>&1; then"
            changed = 0
            i = 1
            while (i <= NR) {
                t = trim(lines[i])
                if (t == start_mark || t == old_start_mark) {
                    want_end = (t == start_mark) ? end_mark : old_end_mark
                    close_idx = 0
                    for (j = i + 1; j <= NR; j++) {
                        if (trim(lines[j]) == want_end) {
                            close_idx = j
                            break
                        }
                    }
                    if (close_idx > 0) {
                        changed = 1
                        i = close_idx + 1
                        continue
                    }
                }
                if (i + 2 <= NR && t == l1 && trim(lines[i + 1]) == "exec bosh" && trim(lines[i + 2]) == "fi") {
                    changed = 1
                    i += 3
                    continue
                }
                print lines[i]
                i++
            }
            if (changed) {
                printf "1\n" > changed_file
            }
        }
    ' "$rc_path" > "$tmp_rc"; then
        if [ -f "$changed_flag" ]; then
            if [ -L "$rc_path" ]; then
                cat "$tmp_rc" > "$rc_path"
                rm -f "$tmp_rc"
            else
                mv -f "$tmp_rc" "$rc_path"
            fi
            rm -f "$changed_flag"
            REMOVED_ANY=1
            log "Removed untypo shell hook from ${rc_path}"
        else
            rm -f "$tmp_rc" "$changed_flag"
        fi
    else
        rm -f "$tmp_rc" "$changed_flag"
        die "failed to strip hook from ${rc_path}"
    fi
}

do_uninstall() {
    REMOVED_ANY=0
    target_bin="${INSTALL_DIR}/untypo"
    if [ -e "$target_bin" ] || [ -L "$target_bin" ]; then
        rm -f "$target_bin"
        log "Removed ${target_bin}"
        REMOVED_ANY=1
    fi

    for rc_name in ".bashrc" ".bash_profile" ".profile"; do
        rc_path="${HOME}/${rc_name}"
        if [ -f "$rc_path" ]; then
            strip_hooks_from_file "$rc_path"
        fi
    done

    if [ "$REMOVED_ANY" -eq 0 ]; then
        log "Nothing to uninstall."
    fi
}

choose_rcfile() {
    if [ -n "$RCFILE_OVERRIDE" ]; then
        printf '%s' "$RCFILE_OVERRIDE"
        return 0
    fi
    os_name=$(detect_os)
    if [ "$os_name" = "darwin" ]; then
        if [ -f "${HOME}/.bash_profile" ] && grep -q '\.bashrc' "${HOME}/.bash_profile" 2>/dev/null; then
            printf '%s/.bashrc' "$HOME"
        else
            printf '%s/.bash_profile' "$HOME"
        fi
    else
        printf '%s/.bashrc' "$HOME"
    fi
}

append_init_hook() {
    rc_path=$(choose_rcfile)
    rc_dir=$(dirname "$rc_path")
    mkdir -p "$rc_dir"
    if [ ! -e "$rc_path" ]; then
        : > "$rc_path"
    fi

    # A hook from the former name would launch the old binary first; replace it.
    if grep -Fq "$OLD_HOOK_START" "$rc_path"; then
        strip_hooks_from_file "$rc_path"
    fi

    if grep -Fq "$HOOK_START" "$rc_path"; then
        log "Shell hook already present in ${rc_path} (no changes made)."
        return 0
    fi

    if [ -s "$rc_path" ]; then
        printf '\n' >> "$rc_path"
    fi
    {
        printf '%s\n' "$HOOK_START"
        cat <<'EOF'
if [ -t 0 ] && [ -t 1 ] && [ "${UNTYPO_PTY:-}" != "$(tty 2>/dev/null)" ]; then
    if command -v untypo >/dev/null 2>&1; then
        exec untypo
EOF
        printf '    elif [ -x "%s/untypo" ]; then\n' "$INSTALL_DIR"
        printf '        exec "%s/untypo"\n' "$INSTALL_DIR"
        cat <<'EOF'
    fi
fi
EOF
        printf '%s\n' "$HOOK_END"
    } >> "$rc_path"

    log "Added opt-in untypo auto-launch hook to ${rc_path}."
}

parse_bash_major_minor() {
    bash_cmd="$1"
    ver_out=$("$bash_cmd" --version 2>/dev/null | head -n 1 || true)
    ver_num=$(printf '%s\n' "$ver_out" | sed -n 's/.*version \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p')
    [ -n "$ver_num" ] || return 1
    maj=${ver_num%%.*}
    min=${ver_num#*.}
    [ "$maj" -gt 4 ] || { [ "$maj" -eq 4 ] && [ "$min" -ge 4 ]; }
}

check_macos_bash() {
    [ "$(detect_os)" = "darwin" ] || return 0
    for candidate in /opt/homebrew/bin/bash /usr/local/bin/bash /opt/local/bin/bash; do
        if [ -x "$candidate" ] && parse_bash_major_minor "$candidate"; then
            return 0
        fi
    done
    if command -v bash >/dev/null 2>&1; then
        resolved_bash=$(command -v bash)
        if parse_bash_major_minor "$resolved_bash"; then
            return 0
        fi
    fi
    warn "macOS ships with Bash 3.2; untypo requires GNU Bash 4.4+ for live suggestions."
    warn "Install modern Bash via Homebrew: brew install bash"
}

if [ "$UNINSTALL_MODE" -eq 1 ]; then
    do_uninstall
    exit 0
fi

ASSET=$(detect_asset)

if [ -n "$BASE_URL_OVERRIDE" ]; then
    BASE_URL="${BASE_URL_OVERRIDE%/}"
elif [ "$VERSION" = "latest" ]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
    BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/untypo-install.XXXXXX")
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT HUP INT TERM

BIN_TMP="${TMP_DIR}/${ASSET}"
SUMS_TMP="${TMP_DIR}/SHA256SUMS.txt"

log "Downloading ${ASSET} from ${BASE_URL}..."
download_file "${BASE_URL}/${ASSET}" "$BIN_TMP"
download_file "${BASE_URL}/SHA256SUMS.txt" "$SUMS_TMP"

EXPECTED=$(expected_sha256 "$SUMS_TMP" "$ASSET")
[ -n "$EXPECTED" ] || die "checksum entry for ${ASSET} not found in SHA256SUMS.txt"

ACTUAL=$(compute_sha256 "$BIN_TMP")
if [ "$ACTUAL" != "$EXPECTED" ]; then
    die "SHA-256 verification failed for ${ASSET} (expected ${EXPECTED}, got ${ACTUAL})"
fi
log "Verified SHA-256 checksum for ${ASSET}."

mkdir -p "$INSTALL_DIR"
STAGED="${INSTALL_DIR}/.untypo.tmp.$$"
cp "$BIN_TMP" "$STAGED"
chmod 0755 "$STAGED"
mv -f "$STAGED" "${INSTALL_DIR}/untypo"

INSTALLED_VER=$("${INSTALL_DIR}/untypo" --version 2>/dev/null || printf 'untypo')
log "Installed ${INSTALLED_VER} to ${INSTALL_DIR}/untypo"

if [ "$INIT_SHELL" -eq 1 ]; then
    append_init_hook
else
    log "Run 'untypo' manually to test, or re-run with '--init' to enable auto-launch in your Bash RC file."
fi

case ":${PATH:-}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
        warn "${INSTALL_DIR} is not currently in your PATH."
        log "Add it with: export PATH=\"${INSTALL_DIR}:\$PATH\""
        ;;
esac

check_macos_bash
