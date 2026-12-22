//! Quote-, escape-, pipe-, wrapper-, and redirection-aware shell tokenizer.
//!
//! Also tracks virtual `cwd` across chained `cd a && cat b` segments and
//! flags non-local targets (remote `ssh`/`scp`/`docker exec`, expansions, URLs)
//! so path correction is never applied out of context.

use std::path::{Component, Path, PathBuf};

use crate::parser::roles::{
    classify_command_with_args, is_destructive_command, is_wrapper_command,
    wrapper_flag_takes_value, ArgRole,
};

/// Quote state of a parsed shell word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteMode {
    /// Unquoted text.
    None,
    /// Inside `'...'`.
    Single,
    /// Inside `"..."`.
    Double,
}

/// Grammatical role of the active token under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenPosition {
    /// First command word of a simple command (after wrappers/assignments).
    Command,
    /// Argument to a resolved command.
    Argument {
        /// Effective command name (after unwrapping `sudo`, `env`, etc.).
        command: String,
        /// Zero-based non-flag positional argument index.
        positional_index: usize,
        /// Expected role for this argument.
        role: ArgRole,
        /// Whether the command is marked destructive (`⚠`).
        destructive: bool,
    },
    /// Target of a shell redirection (`>`, `>>`, `<`, etc.).
    Redirection {
        /// `NewTarget` for output redirections, `ExistingPath` for input `<`.
        role: ArgRole,
    },
    /// Shell option/flag or non-completable position (e.g. heredoc delimiter).
    Opaque,
}

/// Result of analyzing the active token at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenContext {
    /// Unquoted value of the token currently being typed up to the cursor.
    pub token: String,
    /// Raw source text of the active token (including quotes/escapes).
    pub raw_token: String,
    /// Unicode scalar (`char`) range `(start, end)` in the full line to replace on completion.
    pub char_range: (usize, usize),
    /// Effective working directory after evaluating prior `cd ... &&` / `;` clauses.
    pub virtual_cwd: PathBuf,
    /// Position and role of the active token.
    pub position: TokenPosition,
    /// Whether this token is eligible for local filesystem completion/typo correction.
    pub eligible_for_path_fix: bool,
    /// Whether the active token uses `~/` home expansion.
    pub is_tilde_prefixed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SepKind {
    ChainSameShell, // && or ;
    SubshellOrCond, // | or || or $( or &
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirKind {
    OutputNew,
    InputExisting,
    Heredoc,
}

#[derive(Debug, Clone)]
struct Word {
    raw: String,
    unquoted: String,
    char_start: usize,
    char_end: usize,
    has_expansion: bool,
    was_quoted: bool,
}

#[derive(Debug, Clone)]
enum LexItem {
    Word(Word),
    Sep(SepKind),
    Redir(RedirKind),
}

/// Analyzes `line` up to `cursor_chars` against `base_cwd` and `home_dir`.
#[must_use]
pub fn analyze_line(
    line: &str,
    cursor_chars: usize,
    base_cwd: &Path,
    home_dir: Option<&Path>,
) -> TokenContext {
    let prefix = slice_prefix_chars(line, cursor_chars);
    let prefix_char_len = prefix.chars().count();
    let (items, trailing_word_open) = lex_prefix(prefix);

    let mut clauses: Vec<(Vec<LexItem>, Option<SepKind>)> = Vec::new();
    let mut current: Vec<LexItem> = Vec::new();
    for item in items {
        if let LexItem::Sep(kind) = item {
            clauses.push((current, Some(kind)));
            current = Vec::new();
        } else {
            current.push(item);
        }
    }
    clauses.push((current, None));

    let mut virtual_cwd = base_cwd.to_path_buf();
    let last_idx = clauses.len().saturating_sub(1);
    for (idx, (clause_items, sep)) in clauses.iter().enumerate() {
        if idx < last_idx && *sep == Some(SepKind::ChainSameShell) {
            if let Some(new_cwd) = eval_cd_clause(clause_items, &virtual_cwd, home_dir) {
                virtual_cwd = new_cwd;
            }
        }
    }

    let active_items = clauses
        .last()
        .map_or(&[][..], |(items_vec, _)| items_vec.as_slice());

    analyze_active_clause(
        active_items,
        trailing_word_open,
        prefix_char_len,
        virtual_cwd,
    )
}

/// A finished shell word located before the active token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedWord {
    /// Raw source text, including quotes and escapes.
    pub raw: String,
    /// Unicode scalar (`char`) range `(start, end)` in the full line.
    pub char_range: (usize, usize),
    /// Whether the word contains a shell expansion such as `$VAR`.
    pub has_expansion: bool,
}

/// Lists the words of `line` that end before char index `before`.
#[must_use]
pub fn completed_words(line: &str, before: usize) -> Vec<CompletedWord> {
    let (items, _) = lex_prefix(slice_prefix_chars(line, before));
    items
        .into_iter()
        .filter_map(|item| match item {
            LexItem::Word(w) => Some(CompletedWord {
                raw: w.raw,
                char_range: (w.char_start, w.char_end),
                has_expansion: w.has_expansion,
            }),
            LexItem::Sep(_) | LexItem::Redir(_) => None,
        })
        .collect()
}

/// Removes shell quoting from a single word (`~/'my docs'/` becomes `~/my docs/`).
#[must_use]
pub fn unquote_word(word: &str) -> String {
    let (items, _) = lex_prefix(word);
    match items.into_iter().next() {
        Some(LexItem::Word(w)) => w.unquoted,
        _ => word.to_string(),
    }
}

fn analyze_active_clause(
    items: &[LexItem],
    trailing_word_open: bool,
    cursor_chars: usize,
    virtual_cwd: PathBuf,
) -> TokenContext {
    let (prior_items, active_word) = split_active_word(items, trailing_word_open);
    let mut ctx = build_base_context(active_word, cursor_chars, virtual_cwd);

    if let Some(LexItem::Redir(redir)) = prior_items.last() {
        apply_redirection_context(
            &mut ctx,
            *redir,
            active_word.is_some_and(|w| w.has_expansion),
        );
        return ctx;
    }

    let prior_words = collect_command_words(prior_items);
    let has_expansion = active_word.is_some_and(|w| w.has_expansion);
    match resolve_command_head(&prior_words) {
        HeadState::ExpectCommand => {
            ctx.position = TokenPosition::Command;
            ctx.eligible_for_path_fix = ctx.token.contains('/') && !has_expansion;
        }
        HeadState::ExpectWrapperValue => {
            ctx.position = TokenPosition::Opaque;
        }
        HeadState::InArgs {
            command,
            preceding_args,
        } => {
            apply_argument_context(&mut ctx, &command, &preceding_args, has_expansion);
        }
    }
    ctx
}

fn split_active_word(items: &[LexItem], trailing_word_open: bool) -> (&[LexItem], Option<&Word>) {
    if !trailing_word_open {
        return (items, None);
    }
    match items.last() {
        Some(LexItem::Word(w)) => {
            let before = items.get(..items.len().saturating_sub(1)).unwrap_or(&[]);
            (before, Some(w))
        }
        _ => (items, None),
    }
}

fn build_base_context(
    active_word: Option<&Word>,
    cursor_chars: usize,
    virtual_cwd: PathBuf,
) -> TokenContext {
    let (token, raw_token, char_range, was_quoted) = if let Some(w) = active_word {
        (
            w.unquoted.clone(),
            w.raw.clone(),
            (w.char_start, w.char_end),
            w.was_quoted,
        )
    } else {
        (
            String::new(),
            String::new(),
            (cursor_chars, cursor_chars),
            false,
        )
    };
    let is_tilde_prefixed = !was_quoted && (token == "~" || token.starts_with("~/"));
    TokenContext {
        token,
        raw_token,
        char_range,
        virtual_cwd,
        position: TokenPosition::Opaque,
        eligible_for_path_fix: false,
        is_tilde_prefixed,
    }
}

fn apply_redirection_context(ctx: &mut TokenContext, redir: RedirKind, has_expansion: bool) {
    match redir {
        RedirKind::OutputNew => {
            ctx.position = TokenPosition::Redirection {
                role: ArgRole::NewTarget,
            };
            ctx.eligible_for_path_fix =
                is_local_path_eligible(&ctx.token, has_expansion, ArgRole::NewTarget, true);
        }
        RedirKind::InputExisting => {
            ctx.position = TokenPosition::Redirection {
                role: ArgRole::ExistingPath,
            };
            ctx.eligible_for_path_fix =
                is_local_path_eligible(&ctx.token, has_expansion, ArgRole::ExistingPath, true);
        }
        RedirKind::Heredoc => {
            ctx.position = TokenPosition::Opaque;
            ctx.eligible_for_path_fix = false;
        }
    }
}

fn apply_argument_context(
    ctx: &mut TokenContext,
    command: &str,
    preceding_args: &[&str],
    has_expansion: bool,
) {
    if ctx.token.starts_with('-') && ctx.token != "-" && !ctx.token.starts_with("./") {
        ctx.position = TokenPosition::Opaque;
        ctx.eligible_for_path_fix = false;
        return;
    }

    let spec = classify_command_with_args(command, preceding_args);
    let positional_index = preceding_args
        .iter()
        .filter(|arg| **arg == "-" || !arg.starts_with('-'))
        .count();

    if matches!(command, "cd" | "pushd") && positional_index >= 1 {
        ctx.position = TokenPosition::Opaque;
        ctx.eligible_for_path_fix = false;
        return;
    }

    let effective_role = if spec.role == ArgRole::CopyMove && positional_index == 0 {
        ArgRole::ExistingPath
    } else {
        spec.role
    };

    let force_path = effective_role != ArgRole::Unknown;
    ctx.eligible_for_path_fix =
        is_local_path_eligible(&ctx.token, has_expansion, effective_role, force_path);
    ctx.position = TokenPosition::Argument {
        command: command.to_string(),
        positional_index,
        role: effective_role,
        destructive: is_destructive_command(command) || spec.destructive,
    };
}

enum HeadState<'a> {
    ExpectCommand,
    ExpectWrapperValue,
    InArgs {
        command: String,
        preceding_args: Vec<&'a str>,
    },
}

fn collect_command_words(items: &[LexItem]) -> Vec<&str> {
    let mut words = Vec::new();
    let mut skip_next = false;
    for item in items {
        match item {
            LexItem::Redir(_) => skip_next = true,
            LexItem::Word(w) => {
                if skip_next {
                    skip_next = false;
                } else {
                    words.push(w.unquoted.as_str());
                }
            }
            LexItem::Sep(_) => {}
        }
    }
    words
}

fn resolve_command_head<'a>(words: &[&'a str]) -> HeadState<'a> {
    let mut idx = 0;
    while let Some(&word) = words.get(idx) {
        if is_env_assignment(word) {
            idx += 1;
            continue;
        }
        if is_wrapper_command(word) {
            let wrapper = word;
            idx += 1;
            while let Some(&arg) = words.get(idx) {
                if wrapper == "env" && is_env_assignment(arg) {
                    idx += 1;
                    continue;
                }
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if arg.starts_with('-') {
                    let takes_val = wrapper_flag_takes_value(wrapper, arg);
                    idx += 1;
                    if takes_val {
                        if words.get(idx).is_none() {
                            return HeadState::ExpectWrapperValue;
                        }
                        idx += 1;
                    }
                    continue;
                }
                break;
            }
            continue;
        }

        let preceding_args = words.get(idx + 1..).unwrap_or(&[]).to_vec();
        return HeadState::InArgs {
            command: word.to_string(),
            preceding_args,
        };
    }

    HeadState::ExpectCommand
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        && !name.chars().next().is_some_and(|ch| ch.is_ascii_digit())
}

fn is_local_path_eligible(
    token: &str,
    has_expansion: bool,
    role: ArgRole,
    command_expects_path: bool,
) -> bool {
    if role == ArgRole::RemoteOrOpaque || has_expansion {
        return false;
    }
    if looks_like_url_or_remote(token) || has_glob_or_brace(token) {
        return false;
    }
    if command_expects_path {
        return true;
    }
    // For unlisted commands (`git`, `systemctl`), only assist when token explicitly looks like a path.
    token.contains('/') || token == "." || token == ".." || token.starts_with('~')
}

fn looks_like_url_or_remote(token: &str) -> bool {
    const SCHEMES: [&str; 7] = [
        "http://", "https://", "ftp://", "ssh://", "s3://", "gs://", "file://",
    ];
    if SCHEMES.iter().any(|s| token.starts_with(s)) || token.starts_with("git@") {
        return true;
    }
    // `host:/path` or `user@host:path`
    if let Some((before_colon, _)) = token.split_once(':') {
        if !before_colon.is_empty() && !before_colon.contains('/') {
            return true;
        }
    }
    false
}

fn has_glob_or_brace(token: &str) -> bool {
    token
        .chars()
        .any(|ch| matches!(ch, '*' | '?' | '[' | '{' | '}'))
        || token.contains("<(")
        || token.contains(">(")
}

fn eval_cd_clause(items: &[LexItem], cwd: &Path, home_dir: Option<&Path>) -> Option<PathBuf> {
    let words = collect_command_words(items);
    let first = *words.first()?;
    if first != "cd" && first != "pushd" {
        return None;
    }
    let target = words.iter().skip(1).find(|arg| !arg.starts_with('-'));
    match target {
        None => home_dir.map(Path::to_path_buf),
        Some(&"-") => None,
        Some(&raw) => Some(resolve_lexical_path(cwd, raw, home_dir)),
    }
}

/// Resolves `raw` lexically against `cwd` (and `home_dir` for `~`), normalizing `.` and `..`.
#[must_use]
pub fn resolve_lexical_path(cwd: &Path, raw: &str, home_dir: Option<&Path>) -> PathBuf {
    let base = if raw == "~" {
        return home_dir.map_or_else(|| cwd.to_path_buf(), Path::to_path_buf);
    } else if let Some(rest) = raw.strip_prefix("~/") {
        let mut p = home_dir.map_or_else(|| cwd.to_path_buf(), Path::to_path_buf);
        p.push(rest);
        p
    } else if raw.starts_with('/') {
        PathBuf::from(raw)
    } else {
        cwd.join(raw)
    };

    let mut normalized = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push("..");
                }
            }
            Component::Normal(seg) => normalized.push(seg),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}

fn slice_prefix_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    for (count, (byte_idx, _)) in s.char_indices().enumerate() {
        if count == max_chars {
            return s.get(..byte_idx).unwrap_or(s);
        }
    }
    s
}

struct LexCursor {
    items: Vec<LexItem>,
    cur: Option<Word>,
    quote: QuoteMode,
    escaped: bool,
    char_pos: usize,
}

impl LexCursor {
    fn push_word_char(&mut self, start_idx: usize, ch: char, unquoted: Option<char>, exp: bool) {
        let word = self.cur.get_or_insert_with(|| new_word(start_idx));
        word.raw.push(ch);
        if let Some(u) = unquoted {
            word.unquoted.push(u);
        }
        word.char_end = self.char_pos;
        if exp {
            word.has_expansion = true;
        }
    }

    fn flush_word(&mut self) {
        if let Some(w) = self.cur.take() {
            self.items.push(LexItem::Word(w));
        }
    }
}

fn lex_prefix(input: &str) -> (Vec<LexItem>, bool) {
    let mut state = LexCursor {
        items: Vec::new(),
        cur: None,
        quote: QuoteMode::None,
        escaped: false,
        char_pos: 0,
    };
    let mut chars = input.char_indices().peekable();

    while let Some((_, ch)) = chars.next() {
        let cur_idx = state.char_pos;
        state.char_pos += 1;

        if handle_quoted_or_escaped(&mut state, cur_idx, ch) {
            continue;
        }

        if ch.is_whitespace() {
            state.flush_word();
            continue;
        }

        handle_unquoted_char(&mut state, &mut chars, cur_idx, ch);
    }

    let trailing_word_open = state.cur.is_some();
    state.flush_word();
    (state.items, trailing_word_open)
}

fn handle_quoted_or_escaped(state: &mut LexCursor, cur_idx: usize, ch: char) -> bool {
    if state.quote == QuoteMode::Single {
        let end = state.char_pos;
        let word = state.cur.get_or_insert_with(|| new_word(cur_idx));
        word.raw.push(ch);
        word.char_end = end;
        word.was_quoted = true;
        if ch == '\'' {
            state.quote = QuoteMode::None;
        } else {
            word.unquoted.push(ch);
            if ch == '$' {
                word.has_expansion = true;
            }
        }
        return true;
    }

    if state.escaped {
        state.push_word_char(cur_idx, ch, Some(ch), false);
        state.escaped = false;
        return true;
    }

    if state.quote == QuoteMode::Double {
        let end = state.char_pos;
        let word = state.cur.get_or_insert_with(|| new_word(cur_idx));
        word.raw.push(ch);
        word.char_end = end;
        word.was_quoted = true;
        match ch {
            '\\' => state.escaped = true,
            '"' => state.quote = QuoteMode::None,
            '$' | '`' => {
                word.has_expansion = true;
                word.unquoted.push(ch);
            }
            _ => word.unquoted.push(ch),
        }
        return true;
    }

    false
}

fn handle_unquoted_char(
    state: &mut LexCursor,
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    cur_idx: usize,
    ch: char,
) {
    match ch {
        '\\' => {
            state.push_word_char(cur_idx, ch, None, false);
            state.escaped = true;
        }
        '\'' | '"' => {
            let end = state.char_pos;
            let word = state.cur.get_or_insert_with(|| new_word(cur_idx));
            word.raw.push(ch);
            word.char_end = end;
            word.was_quoted = true;
            state.quote = if ch == '\'' {
                QuoteMode::Single
            } else {
                QuoteMode::Double
            };
        }
        ';' | '`' => {
            state.flush_word();
            let kind = if ch == ';' {
                SepKind::ChainSameShell
            } else {
                SepKind::SubshellOrCond
            };
            state.items.push(LexItem::Sep(kind));
        }
        '|' => {
            state.flush_word();
            consume_if(chars, state, '|');
            state.items.push(LexItem::Sep(SepKind::SubshellOrCond));
        }
        '&' => {
            if consume_if(chars, state, '&') {
                state.flush_word();
                state.items.push(LexItem::Sep(SepKind::ChainSameShell));
            } else if state.cur.is_none() && consume_if(chars, state, '>') {
                let _ = consume_if(chars, state, '>');
                state.items.push(LexItem::Redir(RedirKind::OutputNew));
            } else {
                state.flush_word();
                state.items.push(LexItem::Sep(SepKind::SubshellOrCond));
            }
        }
        '>' => {
            if let Some(w) = state.cur.take() {
                if !(w.unquoted == "1" || w.unquoted == "2") {
                    state.items.push(LexItem::Word(w));
                }
            }
            let _ = consume_if(chars, state, '>');
            state.items.push(LexItem::Redir(RedirKind::OutputNew));
        }
        '<' => {
            if consume_if(chars, state, '<') {
                state.flush_word();
                state.items.push(LexItem::Redir(RedirKind::Heredoc));
            } else if matches!(chars.peek(), Some((_, '('))) {
                state.push_word_char(cur_idx, ch, Some(ch), true);
            } else {
                state.flush_word();
                state.items.push(LexItem::Redir(RedirKind::InputExisting));
            }
        }
        '$' => {
            if consume_if(chars, state, '(') {
                state.flush_word();
                state.items.push(LexItem::Sep(SepKind::SubshellOrCond));
            } else {
                state.push_word_char(cur_idx, ch, Some(ch), true);
            }
        }
        _ => state.push_word_char(cur_idx, ch, Some(ch), false),
    }
}

fn consume_if(
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    state: &mut LexCursor,
    expected: char,
) -> bool {
    if matches!(chars.peek(), Some((_, c)) if *c == expected) {
        let _ = chars.next();
        state.char_pos += 1;
        true
    } else {
        false
    }
}

const fn new_word(char_start: usize) -> Word {
    Word {
        raw: String::new(),
        unquoted: String::new(),
        char_start,
        char_end: char_start,
        has_expansion: false,
        was_quoted: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_sudo_and_env_to_command_and_argument_positions() {
        let base = Path::new("/opt");

        let ctx_cmd = analyze_line("sudo -u dspace gerp", 19, base, None);
        assert_eq!(ctx_cmd.position, TokenPosition::Command);
        assert_eq!(ctx_cmd.token, "gerp");

        let ctx_arg = analyze_line("sudo -u dspace env FOO=1 cat confg", 34, base, None);
        assert_eq!(
            ctx_arg.position,
            TokenPosition::Argument {
                command: "cat".to_string(),
                positional_index: 0,
                role: ArgRole::ExistingPath,
                destructive: false,
            }
        );
        assert_eq!(ctx_arg.token, "confg");
        assert!(ctx_arg.eligible_for_path_fix);
    }

    #[test]
    fn tracks_chained_cd_virtual_cwd() {
        let base = Path::new("/opt");
        let home = Path::new("/home/user");

        let ctx = analyze_line("cd dspace9 && cat confg", 23, base, Some(home));
        assert_eq!(ctx.virtual_cwd, PathBuf::from("/opt/dspace9"));
        assert_eq!(ctx.token, "confg");

        // Pipe runs in a subshell and must not change parent virtual_cwd.
        let piped = analyze_line("cd dspace9 | cat confg", 22, base, Some(home));
        assert_eq!(piped.virtual_cwd, PathBuf::from("/opt"));
    }

    #[test]
    fn skips_remote_targets_expansions_globs_and_urls() {
        let base = Path::new("/opt");

        for line in [
            "ssh prod-vm cat /etc/ngnix",
            "docker exec -it api ls /app/confg",
            "rsync -avz ./app prod:/var/www",
            "cat $HOME/confg",
            "cat *.log",
            "cat {a,b}.txt",
            "curl https://example.com/ap",
            "git clone git@github.com:org/repo",
        ] {
            let ctx = analyze_line(line, line.chars().count(), base, None);
            assert!(
                !ctx.eligible_for_path_fix,
                "expected non-eligible for {line:?}, got {ctx:?}"
            );
        }
    }

    #[test]
    fn handles_redirections_and_unknown_commands_cleanly() {
        let base = Path::new("/opt");

        let out_redir = analyze_line("echo hi 2> /var/log/my_err", 26, base, None);
        assert_eq!(
            out_redir.position,
            TokenPosition::Redirection {
                role: ArgRole::NewTarget
            }
        );
        assert!(out_redir.eligible_for_path_fix);

        let git_branch = analyze_line("git checkout feat", 17, base, None);
        assert!(!git_branch.eligible_for_path_fix);

        let git_path = analyze_line("git add ./srcc/main", 19, base, None);
        assert!(git_path.eligible_for_path_fix);
    }

    #[test]
    fn handles_turkish_quotes_and_midline_cursor_safely() {
        let base = Path::new("/opt");
        let line = "cat 'şişli dosyası' extra";
        let ctx = analyze_line(line, 19, base, None);
        assert_eq!(ctx.token, "şişli dosyası");
        assert_eq!(ctx.char_range, (4, 19));
    }

    #[test]
    fn limits_cd_and_pushd_to_first_positional_argument() {
        let base = Path::new("/opt");

        let first = analyze_line("cd ", 3, base, None);
        assert!(first.eligible_for_path_fix);

        let with_flag = analyze_line("cd -L ", 6, base, None);
        assert!(with_flag.eligible_for_path_fix);

        let second = analyze_line("cd d ", 5, base, None);
        assert_eq!(second.position, TokenPosition::Opaque);
        assert!(!second.eligible_for_path_fix);

        let pushd_second = analyze_line("pushd d extra", 13, base, None);
        assert_eq!(pushd_second.position, TokenPosition::Opaque);
        assert!(!pushd_second.eligible_for_path_fix);
    }
}
