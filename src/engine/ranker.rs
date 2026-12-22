//! Suggestion ranking and combination across history, command, and path engines.

use std::path::Path;

use crate::engine::command::{CommandIndex, MAX_COMMAND_CANDIDATES};
use crate::engine::history::HistoryStore;
use crate::engine::path::{resolve_path_candidates, DEFAULT_BEAM_WIDTH};
use crate::fs_cache::DirReader;
use crate::parser::roles::{is_destructive_command, ArgRole};
use crate::parser::tokenizer::{
    analyze_line, completed_words, unquote_word, CompletedWord, TokenContext, TokenPosition,
};

/// Upper bound on earlier words checked per keystroke.
const MAX_EARLIER_WORDS: usize = 16;

/// Kind of suggestion produced for the active prompt line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuggestionKind {
    /// Full-line prefix continuation from command history (`→`).
    HistorySuffix(String),
    /// In-place token completion without typo correction (`Tab` / `→`).
    TokenCompletion(String),
    /// In-place typo correction for a command or path (`Tab`).
    TypoFix {
        /// Replacement string for the active token.
        replacement: String,
        /// Whether the command is marked destructive (`⚠`).
        destructive: bool,
    },
    /// Typo correction for a word before the one under the cursor (`Tab`).
    EarlierFix {
        /// Word as typed, shown next to its replacement.
        original: String,
        /// Replacement string for that word.
        replacement: String,
        /// Whether the command is marked destructive (`⚠`).
        destructive: bool,
    },
}

/// Complete suggestion result returned to the prompt editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Primary suggestion displayed inline as ghost text.
    pub kind: SuggestionKind,
    /// Unicode scalar (`char`) range `(start, end)` in the line to replace for token suggestions.
    pub token_char_range: (usize, usize),
    /// Ranked candidates (up to 5) available for cycling on double `Tab`.
    pub candidates: Vec<String>,
}

/// Computes the best suggestion for `line` at `cursor_chars`.
#[must_use]
pub fn suggest(
    line: &str,
    cursor_chars: usize,
    base_cwd: &Path,
    home_dir: Option<&Path>,
    history: &HistoryStore,
    commands: &CommandIndex,
    reader: &dyn DirReader,
) -> Option<Suggestion> {
    if line.trim().is_empty() {
        return None;
    }

    let ctx = analyze_line(line, cursor_chars, base_cwd, home_dir);
    let active = suggest_active(
        line,
        cursor_chars,
        &ctx,
        home_dir,
        history,
        commands,
        reader,
    );

    // Help with the word being typed wins; otherwise a typo left behind earlier in
    // the line is worth more than a history guess or the first entry of a listing.
    let active_wins = active.as_ref().is_some_and(|s| match s.kind {
        SuggestionKind::TypoFix { .. } | SuggestionKind::EarlierFix { .. } => true,
        SuggestionKind::TokenCompletion(_) => !ctx.token.is_empty(),
        SuggestionKind::HistorySuffix(_) => !ctx.token.is_empty() && !s.candidates.is_empty(),
    });
    if active_wins {
        return active;
    }
    completed_words(line, ctx.char_range.0)
        .iter()
        .take(MAX_EARLIER_WORDS)
        .scan(false, |after_flag, word| {
            let prev_was_flag = std::mem::replace(after_flag, word.raw.starts_with('-'));
            Some((word, prev_was_flag))
        })
        .find_map(|(word, prev_was_flag)| {
            fix_earlier_word(
                line,
                word,
                prev_was_flag,
                base_cwd,
                home_dir,
                commands,
                reader,
            )
        })
        .or(active)
}

/// Returns the correction for a finished word, if it is a clear typo.
fn fix_earlier_word(
    line: &str,
    word: &CompletedWord,
    prev_was_flag: bool,
    base_cwd: &Path,
    home_dir: Option<&Path>,
    commands: &CommandIndex,
    reader: &dyn DirReader,
) -> Option<Suggestion> {
    if word.has_expansion {
        return None;
    }
    let ctx = analyze_line(line, word.char_range.1, base_cwd, home_dir);

    let (replacement, destructive) =
        if ctx.position == TokenPosition::Command && !ctx.token.contains('/') {
            if !is_plain_command_name(&word.raw) {
                return None;
            }
            let name = commands.correct(&ctx.token)?;
            let destructive = is_destructive_command(&name);
            (name, destructive)
        } else {
            if !ctx.eligible_for_path_fix || may_not_be_a_path(&ctx, prev_was_flag) {
                return None;
            }
            let (role, destructive) = path_role(&ctx)?;
            let res = resolve_path_candidates(
                &ctx.token,
                &ctx.virtual_cwd,
                home_dir,
                role,
                reader,
                DEFAULT_BEAM_WIDTH,
            );
            if !res.is_typo_fix {
                return None;
            }
            (res.candidates.into_iter().next()?, destructive)
        };

    Some(Suggestion {
        kind: SuggestionKind::EarlierFix {
            original: word.raw.clone(),
            replacement: replacement.clone(),
            destructive,
        },
        token_char_range: word.char_range,
        candidates: vec![replacement],
    })
}

/// Rejects quoted words, assignments, options, and syntax such as `foo()`.
fn is_plain_command_name(raw: &str) -> bool {
    raw.chars().next().is_some_and(char::is_alphanumeric)
        && raw
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
}

/// Returns `true` for arguments that look like paths by role but commonly are not:
/// search patterns, file modes, owners, and values of options.
fn may_not_be_a_path(ctx: &TokenContext, prev_was_flag: bool) -> bool {
    let TokenPosition::Argument {
        command,
        positional_index,
        ..
    } = &ctx.position
    else {
        return false;
    };
    let pattern_first = matches!(
        command.as_str(),
        "grep" | "rg" | "awk" | "sed" | "chmod" | "chown"
    );
    if pattern_first && *positional_index == 0 {
        return true;
    }
    let options_take_values = pattern_first
        || matches!(
            command.as_str(),
            "find" | "sort" | "head" | "tail" | "du" | "tree" | "tar" | "diff"
        );
    prev_was_flag && options_take_values && !ctx.token.contains('/')
}

/// Resolves the path role and destructive flag of a token, if it can be a path at all.
fn path_role(ctx: &TokenContext) -> Option<(ArgRole, bool)> {
    match &ctx.position {
        TokenPosition::Argument {
            role, destructive, ..
        } => Some((*role, *destructive)),
        TokenPosition::Redirection { role } => Some((*role, false)),
        TokenPosition::Command if ctx.eligible_for_path_fix => Some((ArgRole::Executable, false)),
        TokenPosition::Command | TokenPosition::Opaque => None,
    }
}

/// Computes the best suggestion for the token under the cursor.
fn suggest_active(
    line: &str,
    cursor_chars: usize,
    ctx: &TokenContext,
    home_dir: Option<&Path>,
    history: &HistoryStore,
    commands: &CommandIndex,
    reader: &dyn DirReader,
) -> Option<Suggestion> {
    let at_end = cursor_chars >= line.chars().count();

    let history_suffix = if at_end {
        history.suggest_prefix(line).map(ToString::to_string)
    } else {
        None
    };

    // 1. Command position (when not a slash path).
    if ctx.position == TokenPosition::Command && !ctx.token.contains('/') {
        let matches = commands.suggest(&ctx.token, MAX_COMMAND_CANDIDATES);
        if let Some(best) = matches.first() {
            let best_name = best.name.clone();
            let best_is_typo = best.is_typo;
            let candidates: Vec<String> = matches.into_iter().map(|m| m.name).collect();

            if best_is_typo {
                let destructive = is_destructive_command(&best_name);
                return Some(Suggestion {
                    kind: SuggestionKind::TypoFix {
                        replacement: best_name,
                        destructive,
                    },
                    token_char_range: ctx.char_range,
                    candidates,
                });
            }
            if best_name == ctx.token {
                return history_suffix.map(|suffix| Suggestion {
                    kind: SuggestionKind::HistorySuffix(suffix),
                    token_char_range: ctx.char_range,
                    candidates: Vec::new(),
                });
            }
            if let Some(suffix) = history_suffix {
                return Some(Suggestion {
                    kind: SuggestionKind::HistorySuffix(suffix),
                    token_char_range: ctx.char_range,
                    candidates,
                });
            }
            return Some(Suggestion {
                kind: SuggestionKind::TokenCompletion(best_name),
                token_char_range: ctx.char_range,
                candidates,
            });
        }
    }

    // 2. Local path completion / mid-path typo fix.
    if ctx.eligible_for_path_fix {
        if let Some((role, destructive)) = path_role(ctx) {
            let res = resolve_path_candidates(
                &ctx.token,
                &ctx.virtual_cwd,
                home_dir,
                role,
                reader,
                DEFAULT_BEAM_WIDTH,
            );
            if let Some(first) = res.candidates.first() {
                if res.is_typo_fix {
                    return Some(Suggestion {
                        kind: SuggestionKind::TypoFix {
                            replacement: first.clone(),
                            destructive,
                        },
                        token_char_range: ctx.char_range,
                        candidates: res.candidates,
                    });
                }
                if let Some(suffix) = history_suffix {
                    return Some(Suggestion {
                        kind: SuggestionKind::HistorySuffix(suffix),
                        token_char_range: ctx.char_range,
                        candidates: res.candidates,
                    });
                }
                // Compare what the shell would see, so that quoting differences alone
                // (`~/'my docs'/` against `~/my docs/`) never count as a completion.
                let first_value = unquote_word(first);
                let already_typed = first_value == ctx.token
                    || (res.exact_match_exists && first_value.trim_end_matches('/') == ctx.token);
                if !already_typed {
                    return Some(Suggestion {
                        kind: SuggestionKind::TokenCompletion(first.clone()),
                        token_char_range: ctx.char_range,
                        candidates: res.candidates,
                    });
                }
                return None;
            }
        }
    }

    // 3. Fallback to pure history prefix ghost when at EOL (e.g. `systemctl status ng`).
    history_suffix.map(|suffix| Suggestion {
        kind: SuggestionKind::HistorySuffix(suffix),
        token_char_range: ctx.char_range,
        candidates: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::*;
    use crate::fs_cache::{DirEntryMeta, DirSnapshot, IncompleteReason, SnapshotCompleteness};

    struct MemFs {
        dirs: HashMap<PathBuf, DirSnapshot>,
    }

    impl MemFs {
        fn new() -> Self {
            Self {
                dirs: HashMap::new(),
            }
        }

        fn add(&mut self, dir: &str, entries: &[(&str, bool)]) {
            let p = PathBuf::from(dir);
            self.dirs.insert(
                p.clone(),
                DirSnapshot {
                    path: p,
                    entries: entries
                        .iter()
                        .map(|(n, is_dir)| DirEntryMeta {
                            name: (*n).to_string(),
                            is_dir: *is_dir,
                        })
                        .collect(),
                    completeness: SnapshotCompleteness::Complete,
                },
            );
        }
    }

    impl DirReader for MemFs {
        fn read_dir(&self, dir: &Path) -> DirSnapshot {
            self.dirs.get(dir).cloned().unwrap_or_else(|| DirSnapshot {
                path: dir.to_path_buf(),
                entries: Vec::new(),
                completeness: SnapshotCompleteness::Incomplete(IncompleteReason::IoError),
            })
        }
    }

    #[test]
    fn ranks_typo_fixes_destructive_flags_chained_cd_and_history() {
        let mut fs = MemFs::new();
        fs.add("/", &[("opt", true)]);
        fs.add("/opt", &[("dspace9", true), ("nginx", true)]);
        fs.add("/opt/dspace9", &[("repos", true), ("log_old", false)]);
        fs.add("/opt/dspace9/repos", &[("config", true)]);

        let mut hist = HistoryStore::new();
        hist.push("systemctl status nginx");
        hist.push("grep -i error /var/log/syslog");

        let cmds = CommandIndex::from_parts(
            ["cat", "cd", "grep", "rm", "systemctl"]
                .into_iter()
                .map(ToString::to_string),
            hist.command_frequencies(),
        );

        let base = Path::new("/opt");

        // 1. Mid-path typo fix
        let mid = suggest(
            "cd /opt/dsoace9/reps/confg",
            26,
            base,
            None,
            &hist,
            &cmds,
            &fs,
        );
        assert_eq!(
            mid.as_ref().map(|s| &s.kind),
            Some(&SuggestionKind::TypoFix {
                replacement: "/opt/dspace9/repos/config/".to_string(),
                destructive: false,
            })
        );

        // 2. Destructive rm typo fix carries destructive = true
        let rm_fix = suggest("rm /opt/dspace9/log_od", 22, base, None, &hist, &cmds, &fs);
        assert_eq!(
            rm_fix.as_ref().map(|s| &s.kind),
            Some(&SuggestionKind::TypoFix {
                replacement: "/opt/dspace9/log_old".to_string(),
                destructive: true,
            })
        );

        // 3. Chained `cd` resolves second command's relative path
        let chained = suggest("cd dspace9 && ls reps", 21, base, None, &hist, &cmds, &fs);
        assert_eq!(
            chained.as_ref().map(|s| &s.kind),
            Some(&SuggestionKind::TypoFix {
                replacement: "repos/".to_string(),
                destructive: false,
            })
        );

        // 4. Command typo fix (`gerp` -> `grep`)
        let cmd_fix = suggest("gerp", 4, base, None, &hist, &cmds, &fs);
        assert_eq!(
            cmd_fix.as_ref().map(|s| &s.kind),
            Some(&SuggestionKind::TypoFix {
                replacement: "grep".to_string(),
                destructive: false,
            })
        );

        // 5. History suffix ghost on clean prefix
        let hist_ghost = suggest("systemctl st", 12, base, None, &hist, &cmds, &fs);
        assert_eq!(
            hist_ghost.as_ref().map(|s| &s.kind),
            Some(&SuggestionKind::HistorySuffix("atus nginx".to_string()))
        );

        // 6. Unknown command non-path arg yields nothing (Yield to Bash)
        let yield_git = suggest("git checkout mai", 16, base, None, &hist, &cmds, &fs);
        assert_eq!(yield_git, None);
    }

    fn server_fs() -> MemFs {
        let mut fs = MemFs::new();
        fs.add("/", &[("etc", true), ("home", true), ("srv", true)]);
        fs.add("/etc", &[("hosts", false)]);
        fs.add("/home", &[("my docs", true), ("config", true)]);
        fs.add("/home/my docs", &[]);
        fs.add("/srv", &[("payments", true)]);
        fs.add("/srv/payments", &[("configs", true)]);
        fs.add("/srv/payments/configs", &[]);
        fs
    }

    fn suggest_at_end(line: &str, cmds: &CommandIndex, hist: &HistoryStore) -> Option<Suggestion> {
        suggest(
            line,
            line.chars().count(),
            Path::new("/home"),
            Some(Path::new("/home")),
            hist,
            cmds,
            &server_fs(),
        )
    }

    fn earlier_fix(line: &str) -> Option<(String, String, (usize, usize))> {
        let cmds = CommandIndex::from_parts(
            [
                "cat", "cd", "find", "git", "grep", "ls", "make", "rm", "sudo",
            ]
            .map(ToString::to_string),
            HashMap::new(),
        );
        let sugg = suggest_at_end(line, &cmds, &HistoryStore::new())?;
        match sugg.kind {
            SuggestionKind::EarlierFix {
                original,
                replacement,
                ..
            } => Some((original, replacement, sugg.token_char_range)),
            _ => None,
        }
    }

    #[test]
    fn keeps_offering_fixes_for_earlier_words() {
        let git = Some(("gti".to_string(), "git".to_string(), (0, 3)));
        assert_eq!(earlier_fix("gti "), git);
        assert_eq!(earlier_fix("gti status"), git);
        assert_eq!(earlier_fix("gti status && make"), git);
        assert_eq!(
            earlier_fix("sudo gti pull"),
            Some(("gti".to_string(), "git".to_string(), (5, 8)))
        );
        assert_eq!(
            earlier_fix("ls /srv/paymnts/confgs /etc"),
            Some((
                "/srv/paymnts/confgs".to_string(),
                "/srv/payments/configs/".to_string(),
                (3, 22)
            ))
        );
        // The word being typed still comes first.
        let typing = suggest_at_end(
            "ls /srv/paymnts /et",
            &CommandIndex::from_parts(["ls".to_string()], HashMap::new()),
            &HistoryStore::new(),
        );
        assert_eq!(
            typing.map(|s| s.kind),
            Some(SuggestionKind::TokenCompletion("/etc/".to_string()))
        );
    }

    #[test]
    fn earlier_fix_beats_history_and_marks_destructive_commands() {
        let cmds = CommandIndex::from_parts(["git", "rm"].map(ToString::to_string), HashMap::new());
        let mut hist = HistoryStore::new();
        hist.push("gti status --short");
        assert!(matches!(
            suggest_at_end("gti status", &cmds, &hist).map(|s| s.kind),
            Some(SuggestionKind::EarlierFix { .. })
        ));
        assert_eq!(
            suggest_at_end("rm /srv/paymnts/configs -rf", &cmds, &hist).map(|s| s.kind),
            Some(SuggestionKind::EarlierFix {
                original: "/srv/paymnts/configs".to_string(),
                replacement: "/srv/payments/configs/".to_string(),
                destructive: true,
            })
        );
    }

    #[test]
    fn earlier_words_that_are_not_typos_stay_untouched() {
        for line in [
            "git status",
            "LANG=C git status",
            "$EDITOR notes",
            "'gti' status",
            "gti() { :; }",
            "grep confg /etc/hosts",
            "find /etc -name confg -print",
            "git checkout confg --",
        ] {
            assert_eq!(earlier_fix(line), None, "for {line:?}");
        }
    }

    #[test]
    fn already_complete_quoted_path_yields_no_suggestion() {
        let cmds = CommandIndex::from_parts(["cat".to_string()], HashMap::new());
        let hist = HistoryStore::new();
        for line in [
            "cat ~/'my docs'/",
            "cat ~/'my docs'",
            "cat ~/my\\ docs/",
            "cat \"my docs\"/",
        ] {
            assert_eq!(suggest_at_end(line, &cmds, &hist), None, "for {line:?}");
        }
        assert_eq!(
            suggest_at_end("cat ~/my", &cmds, &hist).map(|s| s.kind),
            Some(SuggestionKind::TokenCompletion("~/'my docs'/".to_string()))
        );
    }

    #[test]
    fn exact_command_match_does_not_attach_prefix_siblings_to_candidates() {
        let fs = MemFs::new();
        let mut hist = HistoryStore::new();
        hist.push("docker logs -f api");
        let cmds = CommandIndex::from_parts(
            ["docker", "docker-proxy", "dockerd"]
                .into_iter()
                .map(ToString::to_string),
            hist.command_frequencies(),
        );

        let sugg = suggest("docker", 6, Path::new("/"), None, &hist, &cmds, &fs);
        assert_eq!(
            sugg,
            Some(Suggestion {
                kind: SuggestionKind::HistorySuffix(" logs -f api".to_string()),
                token_char_range: (0, 6),
                candidates: Vec::new(),
            })
        );
    }
}
