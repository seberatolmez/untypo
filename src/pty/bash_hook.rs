//! In-memory (`memfd`) or self-deleting temporary Bash initialization hook generator.
//!
//! Explicitly sources `/etc/bash.bashrc` (or `/etc/bashrc`) and `~/.bashrc` (plus login
//! profile files when invoked as a login shell), chains `PROMPT_COMMAND`/`PS0`/`PS2`
//! with a session-unique OSC 7337 nonce, reports `$PWD`, `$PATH`, and the names of
//! aliases and functions, enables bracketed paste,
//! and detects unsupported Bash versions (`< 4.4`).

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

/// Minimum Bash major/minor version required for full `PS0` + Readline 7 support.
pub const MIN_BASH_VERSION: (u32, u32) = (4, 4);

/// Generates a 64-bit (16 hex char) session-unique random nonce from `/dev/urandom`.
///
/// # Errors
/// Returns an `io::Error` if `/dev/urandom` cannot be opened or read.
pub fn generate_nonce() -> io::Result<String> {
    let mut file = File::open("/dev/urandom")?;
    let mut buf = [0_u8; 8];
    file.read_exact(&mut buf)?;
    let mut out = String::with_capacity(16);
    for byte in buf {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn shell_single_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Builds the Bash initialization script passed via `--rcfile`.
///
/// When `self_delete_path` is provided (temporary rcfile fallback on macOS or
/// older Linux kernels without `memfd_create`), line 1 immediately unlinks that
/// file after Bash has loaded the script into memory.
#[must_use]
pub fn generate_rcfile(nonce: &str, is_login: bool, self_delete_path: Option<&Path>) -> String {
    let self_delete = self_delete_path.map_or_else(String::new, |path| {
        let quoted = shell_single_quote(&path.to_string_lossy());
        format!("rm -f -- {quoted} 2>/dev/null || true\n")
    });

    let preamble = if is_login {
        r#"# untypo login shell initialization
if [ -r /etc/profile ]; then
    . /etc/profile
fi
if [ -r "$HOME/.bash_profile" ]; then
    . "$HOME/.bash_profile"
elif [ -r "$HOME/.bash_login" ]; then
    . "$HOME/.bash_login"
elif [ -r "$HOME/.profile" ]; then
    . "$HOME/.profile"
fi
"#
    } else {
        r#"# untypo interactive shell initialization
if [ -r /etc/bash.bashrc ]; then
    . /etc/bash.bashrc
elif [ -r /etc/bashrc ]; then
    . /etc/bashrc
fi
if [ -r "$HOME/.bashrc" ]; then
    . "$HOME/.bashrc"
fi
"#
    };

    format!(
        r#"{self_delete}{preamble}
if [ "${{BASH_VERSINFO[0]:-0}}" -lt {min_maj} ] || {{ [ "${{BASH_VERSINFO[0]:-0}}" -eq {min_maj} ] && [ "${{BASH_VERSINFO[1]:-0}}" -lt {min_min} ]; }}; then
    printf '\033]7337;untypo;{nonce};unsupported_bash;%s\007' "${{BASH_VERSION:-unknown}}"
    return 0 2>/dev/null || true
fi

bind 'set enable-bracketed-paste on' 2>/dev/null || true

__untypo_nonce='{nonce}'
__untypo_ps1_start_tag='\[\e]7337;untypo;{nonce};ps1_start\a\]'
__untypo_ready_tag='\[\e]7337;untypo;{nonce};prompt_ready\a\]'
__untypo_ps2_tag='\[\e]7337;untypo;{nonce};ps2\a\]'

# Sets __untypo_encoded to $1 with marker-breaking bytes percent-encoded.
__untypo_encode() {{
    __untypo_encoded="${{1//%/%25}}"
    __untypo_encoded="${{__untypo_encoded//$'\007'/%07}}"
    __untypo_encoded="${{__untypo_encoded//$'\033'/%1B}}"
    __untypo_encoded="${{__untypo_encoded//$'\n'/%0A}}"
    __untypo_encoded="${{__untypo_encoded//$'\r'/%0D}}"
}}

# Reports $2 under the name $1, in chunks that fit the marker size limit.
__untypo_report() {{
    local __untypo_rest="$2" __untypo_encoded
    while [ -n "$__untypo_rest" ]; do
        __untypo_encode "${{__untypo_rest:0:1000}}"
        __untypo_rest="${{__untypo_rest:1000}}"
        printf '\033]7337;untypo;%s;part;%s\007' "$__untypo_nonce" "$__untypo_encoded"
    done
    printf '\033]7337;untypo;%s;%s\007' "$__untypo_nonce" "$1"
}}

__untypo_last_names=''
__untypo_last_path=''

__untypo_prompt_cmd() {{
    local __untypo_rc=$?
    local __untypo_encoded __untypo_names
    __untypo_encode "${{PWD:-}}"
    printf '\033]7337;untypo;%s;prompt_start\007\033]7337;untypo;%s;cwd;%s\007' "$__untypo_nonce" "$__untypo_nonce" "$__untypo_encoded"
    if [ "${{PATH:-}}" != "$__untypo_last_path" ]; then
        __untypo_last_path="${{PATH:-}}"
        __untypo_report path "$__untypo_last_path"
    fi
    # Names starting with `_` are completion helpers; there can be hundreds of them.
    __untypo_names="$(compgen -A alias -A builtin -A keyword -A function -X '_*' 2>/dev/null)"
    if [ "$__untypo_names" != "$__untypo_last_names" ]; then
        __untypo_last_names="$__untypo_names"
        __untypo_report names "${{__untypo_names//[^[:graph:]]/ }}"
    fi
    case "${{PS1:-}}" in
        *";$__untypo_nonce;prompt_ready"*) ;;
        *) PS1="$__untypo_ps1_start_tag${{PS1:-}}$__untypo_ready_tag" ;;
    esac
    case "${{PS2:-}}" in
        *";$__untypo_nonce;ps2"*) ;;
        *) PS2="$__untypo_ps2_tag${{PS2:-> }}" ;;
    esac
    return "$__untypo_rc"
}}

PS0=$'\e]7337;untypo;{nonce};cmd_start\a'"${{PS0:-}}"

if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then
    PROMPT_COMMAND=(__untypo_prompt_cmd "${{PROMPT_COMMAND[@]}}")
elif [ -n "${{PROMPT_COMMAND:-}}" ]; then
    PROMPT_COMMAND=$'__untypo_prompt_cmd\n'"$PROMPT_COMMAND"
else
    PROMPT_COMMAND='__untypo_prompt_cmd'
fi
"#,
        min_maj = MIN_BASH_VERSION.0,
        min_min = MIN_BASH_VERSION.1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_16_char_hex_nonce() {
        let Ok(nonce) = generate_nonce() else {
            return;
        };
        assert_eq!(nonce.len(), 16);
        assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn rcfile_contains_expected_hooks_and_mode_sources() {
        let non_login = generate_rcfile("abc123", false, None);
        assert!(non_login.contains(". \"$HOME/.bashrc\""));
        assert!(non_login.contains(". /etc/bashrc"));
        assert!(!non_login.contains("/etc/profile"));
        assert!(non_login.contains("7337;untypo;abc123;cmd_start"));
        assert!(non_login.contains("prompt_ready"));
        assert!(non_login.contains("cwd;%s"));
        assert!(non_login.contains("part;%s"));
        assert!(non_login.contains("compgen -A alias"));
        assert!(non_login.contains("local __untypo_rc=$?"));
        assert!(non_login.contains("return \"$__untypo_rc\""));
        assert!(non_login.contains("enable-bracketed-paste on"));

        let login = generate_rcfile("abc123", true, None);
        assert!(login.contains("/etc/profile"));
        assert!(login.contains(".bash_profile"));
    }

    #[test]
    fn rcfile_prepends_quoted_self_delete_when_temp_path_given() {
        let rc = generate_rcfile("abc123", false, Some(Path::new("/tmp/a b'c/rc.sh")));
        assert!(rc.starts_with("rm -f -- '/tmp/a b'\\''c/rc.sh' 2>/dev/null || true\n"));
    }
}
