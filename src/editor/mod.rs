//! Local prompt line editor, suggestion state, history navigation, and Bash yield handoff.

pub mod buffer;
pub mod render;

use std::path::Path;

use crate::editor::buffer::LineBuffer;
use crate::editor::render::{clear_all_local, clear_ghost_only, render_prompt_line, RenderOutput};
use crate::engine::command::CommandIndex;
use crate::engine::history::HistoryStore;
use crate::engine::ranker::{suggest, Suggestion, SuggestionKind};
use crate::fs_cache::DirReader;
use crate::parser::tokenizer::analyze_line;

/// Decoded input key handled by [`EditorSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyInput {
    /// Printable Unicode character.
    Char(char),
    /// Single-line bracketed paste payload.
    Paste(String),
    /// Return / Enter.
    Enter,
    /// Backspace.
    Backspace,
    /// Forward delete.
    Delete,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Home key.
    Home,
    /// End key.
    End,
    /// Tab key.
    Tab,
    /// Ctrl+C interrupt.
    CtrlC,
    /// Ctrl+D end-of-file / delete.
    CtrlD,
    /// Unhandled byte sequence to hand over directly to Bash.
    RawYield(Vec<u8>),
}

/// High-level action produced by [`EditorSession`] for the PTY loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorOutcome {
    /// Stay in `PROMPT` mode and write `ansi` to `stdout`.
    Redraw(RenderOutput),
    /// Clear ghost preview via `clear_ghost_ansi` and submit `line` to Bash.
    Submit {
        /// Final line text (unaccepted typo fixes are NEVER auto-applied).
        line: String,
        /// Escape sequence removing ghost text/candidate bar while keeping `line`.
        clear_ghost_ansi: String,
    },
    /// Clear local line and hand buffer + cursor offset + trigger key to Bash.
    YieldToBash {
        /// Escape sequence clearing locally rendered text.
        clear_all_ansi: String,
        /// Current buffer text.
        line: String,
        /// Number of characters to the right of cursor (`\e[D` count).
        chars_after_cursor: usize,
        /// Raw trigger key bytes to forward immediately after buffer paste.
        trigger: Vec<u8>,
    },
    /// Handle Ctrl+C interrupt.
    CtrlC {
        /// Escape sequence removing ghost text/candidate bar before Bash echoes `^C`.
        clear_ghost_ansi: String,
    },
    /// Empty-line Ctrl+D exit.
    Eof,
}

#[derive(Debug, Clone)]
struct MultiTabState {
    token_start: usize,
    token_end: usize,
    candidates: Vec<String>,
    selected: usize,
    show_list: bool,
}

/// Stateful prompt line editor managing buffer, ghost suggestion, multi-Tab cycling,
/// and history navigation.
#[derive(Debug, Clone, Default)]
pub struct EditorSession {
    buffer: LineBuffer,
    rendered_cursor_col: usize,
    current_suggestion: Option<Suggestion>,
    active_token: String,
    multi_tab: Option<MultiTabState>,
    history_offset: Option<usize>,
    saved_draft: String,
}

impl EditorSession {
    /// Creates a fresh prompt editor session.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets all per-prompt state (called when leaving or re-entering `PROMPT`).
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.rendered_cursor_col = 0;
        self.current_suggestion = None;
        self.active_token.clear();
        self.multi_tab = None;
        self.history_offset = None;
        self.saved_draft.clear();
    }

    /// Returns the current rendered cursor display column.
    #[must_use]
    pub const fn rendered_cursor_col(&self) -> usize {
        self.rendered_cursor_col
    }

    /// Processes a key input inside `PROMPT` mode.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_key(
        &mut self,
        key: &KeyInput,
        raw_trigger: &[u8],
        cwd: &Path,
        home: Option<&Path>,
        history: &HistoryStore,
        commands: &CommandIndex,
        live_reader: &dyn DirReader,
        tab_reader: &dyn DirReader,
        prompt_col: usize,
        term_cols: usize,
    ) -> EditorOutcome {
        match key {
            KeyInput::Char(ch) => {
                let mut tmp = [0_u8; 4];
                self.handle_insert_str(
                    ch.encode_utf8(&mut tmp),
                    cwd,
                    home,
                    history,
                    commands,
                    live_reader,
                    prompt_col,
                    term_cols,
                )
            }
            KeyInput::Paste(text) => self.handle_insert_str(
                text,
                cwd,
                home,
                history,
                commands,
                live_reader,
                prompt_col,
                term_cols,
            ),
            KeyInput::Backspace | KeyInput::Delete => self.handle_erase(
                matches!(key, KeyInput::Backspace),
                cwd,
                home,
                history,
                commands,
                live_reader,
                prompt_col,
                term_cols,
            ),
            KeyInput::Left => {
                self.multi_tab = None;
                if self.buffer.move_left() {
                    self.refresh_suggestion(cwd, home, history, commands, live_reader);
                }
                self.redraw(prompt_col, term_cols)
            }
            KeyInput::Right => self.handle_right(
                cwd,
                home,
                history,
                commands,
                live_reader,
                prompt_col,
                term_cols,
            ),
            KeyInput::Home => {
                self.multi_tab = None;
                self.buffer.move_home();
                self.refresh_suggestion(cwd, home, history, commands, live_reader);
                self.redraw(prompt_col, term_cols)
            }
            KeyInput::End => {
                self.multi_tab = None;
                self.buffer.move_end();
                self.refresh_suggestion(cwd, home, history, commands, live_reader);
                self.redraw(prompt_col, term_cols)
            }
            KeyInput::Up => self.handle_history_up(history, prompt_col, term_cols),
            KeyInput::Down => self.handle_history_down(history, prompt_col, term_cols),
            KeyInput::Tab => self.handle_tab(
                cwd, home, history, commands, tab_reader, prompt_col, term_cols,
            ),
            KeyInput::Enter => {
                let clear_ghost_ansi =
                    clear_ghost_only(self.rendered_cursor_col, self.buffer.display_width());
                let line = self.buffer.as_string();
                self.reset();
                EditorOutcome::Submit {
                    line,
                    clear_ghost_ansi,
                }
            }
            KeyInput::CtrlC => {
                let clear_ghost_ansi =
                    clear_ghost_only(self.rendered_cursor_col, self.buffer.display_width());
                self.reset();
                EditorOutcome::CtrlC { clear_ghost_ansi }
            }
            KeyInput::CtrlD => {
                if self.buffer.is_empty() {
                    self.reset();
                    EditorOutcome::Eof
                } else {
                    self.multi_tab = None;
                    if self.buffer.delete_char() {
                        self.refresh_suggestion(cwd, home, history, commands, live_reader);
                    }
                    self.redraw(prompt_col, term_cols)
                }
            }
            KeyInput::RawYield(_) => self.yield_outcome(raw_trigger),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_insert_str(
        &mut self,
        text: &str,
        cwd: &Path,
        home: Option<&Path>,
        history: &HistoryStore,
        commands: &CommandIndex,
        live_reader: &dyn DirReader,
        prompt_col: usize,
        term_cols: usize,
    ) -> EditorOutcome {
        self.multi_tab = None;
        self.history_offset = None;
        for ch in text.chars() {
            self.buffer.insert_char(ch);
        }
        self.refresh_suggestion(cwd, home, history, commands, live_reader);
        self.redraw(prompt_col, term_cols)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_erase(
        &mut self,
        is_backspace: bool,
        cwd: &Path,
        home: Option<&Path>,
        history: &HistoryStore,
        commands: &CommandIndex,
        live_reader: &dyn DirReader,
        prompt_col: usize,
        term_cols: usize,
    ) -> EditorOutcome {
        self.multi_tab = None;
        self.history_offset = None;
        let changed = if is_backspace {
            self.buffer.backspace()
        } else {
            self.buffer.delete_char()
        };
        if changed {
            self.refresh_suggestion(cwd, home, history, commands, live_reader);
            self.redraw(prompt_col, term_cols)
        } else {
            EditorOutcome::Redraw(RenderOutput {
                ansi: String::new(),
                new_cursor_col: self.rendered_cursor_col,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_right(
        &mut self,
        cwd: &Path,
        home: Option<&Path>,
        history: &HistoryStore,
        commands: &CommandIndex,
        live_reader: &dyn DirReader,
        prompt_col: usize,
        term_cols: usize,
    ) -> EditorOutcome {
        self.multi_tab = None;
        let at_end = self.buffer.cursor() >= self.buffer.len_chars();
        if at_end {
            if let Some(sugg) = self.current_suggestion.clone() {
                match sugg.kind {
                    SuggestionKind::HistorySuffix(suffix) => {
                        self.buffer.push_str_end(&suffix);
                        self.refresh_suggestion(cwd, home, history, commands, live_reader);
                        return self.redraw(prompt_col, term_cols);
                    }
                    SuggestionKind::TokenCompletion(completion) => {
                        let (start, end) = sugg.token_char_range;
                        self.buffer.replace_char_range(start, end, &completion);
                        self.refresh_suggestion(cwd, home, history, commands, live_reader);
                        return self.redraw(prompt_col, term_cols);
                    }
                    SuggestionKind::TypoFix { .. } | SuggestionKind::EarlierFix { .. } => {}
                }
            }
        }
        if self.buffer.move_right() {
            self.refresh_suggestion(cwd, home, history, commands, live_reader);
        }
        self.redraw(prompt_col, term_cols)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_tab(
        &mut self,
        cwd: &Path,
        home: Option<&Path>,
        history: &HistoryStore,
        commands: &CommandIndex,
        tab_reader: &dyn DirReader,
        prompt_col: usize,
        term_cols: usize,
    ) -> EditorOutcome {
        // Cycle through active multi-Tab candidates on 2nd+ Tab press.
        if let Some(mut mt) = self.multi_tab.take() {
            if mt.candidates.len() > 1 {
                mt.selected = (mt.selected + 1) % mt.candidates.len();
                mt.show_list = true;
                if let Some(choice) = mt.candidates.get(mt.selected).cloned() {
                    let old_end = mt.token_end;
                    self.buffer
                        .replace_char_range(mt.token_start, old_end, &choice);
                    mt.token_end = mt.token_start + choice.chars().count();
                    self.current_suggestion = None;
                    self.multi_tab = Some(mt);
                    return self.redraw(prompt_col, term_cols);
                }
            }
        }

        // Refresh with the more generous 150ms Tab budget.
        let shown = self.current_suggestion.take();
        self.refresh_suggestion(cwd, home, history, commands, tab_reader);

        let Some(sugg) = self.current_suggestion.clone() else {
            return self.yield_outcome(b"\t");
        };

        let replacement = match &sugg.kind {
            SuggestionKind::TokenCompletion(comp) => Some(comp.clone()),
            SuggestionKind::TypoFix { replacement, .. } => Some(replacement.clone()),
            SuggestionKind::EarlierFix { replacement, .. } => {
                // Never rewrite a word away from the cursor before showing the fix.
                if shown.as_ref() != Some(&sugg) {
                    return self.redraw(prompt_col, term_cols);
                }
                Some(replacement.clone())
            }
            SuggestionKind::HistorySuffix(_) => sugg.candidates.first().cloned(),
        };

        let Some(chosen) = replacement else {
            return self.yield_outcome(b"\t");
        };

        let fixes_active = !matches!(sugg.kind, SuggestionKind::EarlierFix { .. });
        if fixes_active && chosen == self.active_token && sugg.candidates.len() <= 1 {
            return self.yield_outcome(b"\t");
        }

        let (start, end) = sugg.token_char_range;
        self.buffer.replace_char_range(start, end, &chosen);
        let new_end = start + chosen.chars().count();

        if sugg.candidates.len() > 1 {
            self.multi_tab = Some(MultiTabState {
                token_start: start,
                token_end: new_end,
                candidates: sugg.candidates.into_iter().take(5).collect(),
                selected: 0,
                show_list: false,
            });
            self.current_suggestion = None;
        } else {
            self.refresh_suggestion(cwd, home, history, commands, tab_reader);
        }

        self.redraw(prompt_col, term_cols)
    }

    fn handle_history_up(
        &mut self,
        history: &HistoryStore,
        prompt_col: usize,
        term_cols: usize,
    ) -> EditorOutcome {
        self.multi_tab = None;
        let entries = history.entries();
        if entries.is_empty() {
            return self.redraw(prompt_col, term_cols);
        }

        let next_idx = match self.history_offset {
            None => {
                self.saved_draft = self.buffer.as_string();
                entries.len().saturating_sub(1)
            }
            Some(0) => 0,
            Some(cur) => cur.saturating_sub(1),
        };

        if let Some(entry) = entries.get(next_idx) {
            self.history_offset = Some(next_idx);
            self.buffer.set_text(entry);
            self.current_suggestion = None;
        }
        self.redraw(prompt_col, term_cols)
    }

    fn handle_history_down(
        &mut self,
        history: &HistoryStore,
        prompt_col: usize,
        term_cols: usize,
    ) -> EditorOutcome {
        self.multi_tab = None;
        let Some(cur) = self.history_offset else {
            return self.redraw(prompt_col, term_cols);
        };
        let entries = history.entries();
        if cur + 1 < entries.len() {
            let next_idx = cur + 1;
            if let Some(entry) = entries.get(next_idx) {
                self.history_offset = Some(next_idx);
                self.buffer.set_text(entry);
            }
        } else {
            self.history_offset = None;
            let draft = self.saved_draft.clone();
            self.buffer.set_text(&draft);
        }
        self.current_suggestion = None;
        self.redraw(prompt_col, term_cols)
    }

    fn refresh_suggestion(
        &mut self,
        cwd: &Path,
        home: Option<&Path>,
        history: &HistoryStore,
        commands: &CommandIndex,
        reader: &dyn DirReader,
    ) {
        let line = self.buffer.as_string();
        let cursor = self.buffer.cursor();
        let ctx = analyze_line(&line, cursor, cwd, home);
        self.active_token = ctx.token;
        self.current_suggestion = suggest(&line, cursor, cwd, home, history, commands, reader);
    }

    fn redraw(&mut self, prompt_col: usize, term_cols: usize) -> EditorOutcome {
        let candidate_bar = self
            .multi_tab
            .as_ref()
            .filter(|mt| mt.show_list)
            .map(|mt| (mt.candidates.as_slice(), mt.selected));

        let output = render_prompt_line(
            &self.buffer,
            self.rendered_cursor_col,
            &self.active_token,
            self.current_suggestion.as_ref().map(|s| &s.kind),
            candidate_bar,
            prompt_col,
            term_cols,
        );
        self.rendered_cursor_col = output.new_cursor_col;
        EditorOutcome::Redraw(output)
    }

    fn yield_outcome(&mut self, trigger: &[u8]) -> EditorOutcome {
        let clear_all_ansi = clear_all_local(self.rendered_cursor_col);
        let line = self.buffer.as_string();
        let chars_after_cursor = self.buffer.chars_after_cursor();
        self.reset();
        EditorOutcome::YieldToBash {
            clear_all_ansi,
            line,
            chars_after_cursor,
            trigger: trigger.to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::*;
    use crate::fs_cache::{DirEntryMeta, DirSnapshot, IncompleteReason, SnapshotCompleteness};

    struct MockFs {
        dirs: HashMap<PathBuf, DirSnapshot>,
    }

    impl MockFs {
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

    impl DirReader for MockFs {
        fn read_dir(&self, dir: &Path) -> DirSnapshot {
            self.dirs.get(dir).cloned().unwrap_or_else(|| DirSnapshot {
                path: dir.to_path_buf(),
                entries: Vec::new(),
                completeness: SnapshotCompleteness::Incomplete(IncompleteReason::IoError),
            })
        }
    }

    fn type_text(
        ed: &mut EditorSession,
        text: &str,
        cwd: &Path,
        hist: &HistoryStore,
        cmds: &CommandIndex,
        fs: &dyn DirReader,
    ) {
        for ch in text.chars() {
            let _ = ed.handle_key(
                &KeyInput::Char(ch),
                &[],
                cwd,
                None,
                hist,
                cmds,
                fs,
                fs,
                0,
                80,
            );
        }
    }

    #[test]
    fn tab_fixes_typo_and_double_tab_cycles_compact_candidates() {
        let mut fs = MockFs::new();
        fs.add("/", &[("opt", true)]);
        fs.add("/opt", &[("repos", true), ("reports", true)]);

        let hist = HistoryStore::new();
        let cmds = CommandIndex::from_parts(["cd".to_string()], HashMap::new());
        let cwd = Path::new("/opt");
        let mut ed = EditorSession::new();

        type_text(&mut ed, "cd rep", cwd, &hist, &cmds, &fs);

        // 1st Tab applies best candidate (`reports/`, sorted before `repos/`).
        let out1 = ed.handle_key(
            &KeyInput::Tab,
            b"\t",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        );
        assert!(matches!(out1, EditorOutcome::Redraw(_)));
        assert_eq!(ed.buffer.as_string(), "cd reports/");

        // 2nd Tab cycles to `repos/` and opens the candidate bar.
        let out2 = ed.handle_key(
            &KeyInput::Tab,
            b"\t",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        );
        match out2 {
            EditorOutcome::Redraw(r) => {
                assert!(r.ansi.contains("reports/"));
                assert!(r.ansi.contains("repos/"));
            }
            _ => panic_free_fail("expected Redraw on 2nd Tab"),
        }
        assert_eq!(ed.buffer.as_string(), "cd repos/");
    }

    #[test]
    fn enter_never_auto_applies_unaccepted_typo_and_right_accepts_history() {
        let mut fs = MockFs::new();
        fs.add("/", &[("opt", true)]);
        fs.add("/opt", &[("repos", true)]);

        let mut hist = HistoryStore::new();
        hist.push("systemctl status nginx");
        let cmds =
            CommandIndex::from_parts(["cd".to_string(), "systemctl".to_string()], HashMap::new());
        let cwd = Path::new("/opt");
        let mut ed = EditorSession::new();

        // Unaccepted typo stays unaccepted on Enter.
        type_text(&mut ed, "cd reops", cwd, &hist, &cmds, &fs);
        match ed.handle_key(
            &KeyInput::Enter,
            b"\r",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        ) {
            EditorOutcome::Submit { line, .. } => assert_eq!(line, "cd reops"),
            _ => panic_free_fail("expected Submit"),
        }

        // Right arrow at EOL accepts HistorySuffix.
        type_text(&mut ed, "systemctl st", cwd, &hist, &cmds, &fs);
        let _ = ed.handle_key(
            &KeyInput::Right,
            b"\x1b[C",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        );
        assert_eq!(ed.buffer.as_string(), "systemctl status nginx");

        // Tab with no token completion (`git checkout `) yields to Bash.
        let mut ed2 = EditorSession::new();
        type_text(&mut ed2, "git checkout ", cwd, &hist, &cmds, &fs);
        match ed2.handle_key(
            &KeyInput::Tab,
            b"\t",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        ) {
            EditorOutcome::YieldToBash { line, trigger, .. } => {
                assert_eq!(line, "git checkout ");
                assert_eq!(trigger, b"\t");
            }
            _ => panic_free_fail("expected YieldToBash"),
        }
    }

    fn press(
        ed: &mut EditorSession,
        key: &KeyInput,
        raw: &[u8],
        hist: &HistoryStore,
        cmds: &CommandIndex,
    ) -> EditorOutcome {
        let fs = MockFs::new();
        let cwd = Path::new("/");
        ed.handle_key(key, raw, cwd, None, hist, cmds, &fs, &fs, 0, 80)
    }

    #[test]
    fn tab_fixes_earlier_words_one_by_one_and_keeps_the_cursor() {
        let hist = HistoryStore::new();
        let cmds =
            CommandIndex::from_parts(["git", "make"].map(ToString::to_string), HashMap::new());
        let cwd = Path::new("/");
        let fs = MockFs::new();
        let mut ed = EditorSession::new();

        type_text(&mut ed, "gti pull && mkae al", cwd, &hist, &cmds, &fs);
        match press(&mut ed, &KeyInput::Char('l'), b"l", &hist, &cmds) {
            EditorOutcome::Redraw(r) => assert!(r.ansi.contains("↳ gti → git")),
            _ => panic_free_fail("expected Redraw"),
        }

        match press(&mut ed, &KeyInput::Tab, b"\t", &hist, &cmds) {
            EditorOutcome::Redraw(r) => assert!(r.ansi.contains("↳ mkae → make")),
            _ => panic_free_fail("expected Redraw"),
        }
        assert_eq!(ed.buffer.as_string(), "git pull && mkae all");
        assert_eq!(ed.buffer.chars_after_cursor(), 0);

        let _ = press(&mut ed, &KeyInput::Tab, b"\t", &hist, &cmds);
        assert_eq!(ed.buffer.as_string(), "git pull && make all");

        // Nothing left to fix: Tab goes back to Bash completion.
        assert!(matches!(
            press(&mut ed, &KeyInput::Tab, b"\t", &hist, &cmds),
            EditorOutcome::YieldToBash { .. }
        ));
    }

    #[test]
    fn earlier_fix_is_shown_before_tab_applies_it() {
        let mut hist = HistoryStore::new();
        hist.push("gti status");
        let cmds = CommandIndex::from_parts(["git".to_string()], HashMap::new());
        let mut ed = EditorSession::new();

        // Recalled lines carry no ghost, so the first Tab only reveals the fix.
        let _ = press(&mut ed, &KeyInput::Up, b"\x1b[A", &hist, &cmds);
        let _ = press(&mut ed, &KeyInput::Tab, b"\t", &hist, &cmds);
        assert_eq!(ed.buffer.as_string(), "gti status");
        let _ = press(&mut ed, &KeyInput::Tab, b"\t", &hist, &cmds);
        assert_eq!(ed.buffer.as_string(), "git status");
    }

    #[test]
    fn up_down_navigates_history_and_restores_draft() {
        let fs = MockFs::new();
        let mut hist = HistoryStore::new();
        hist.push("ls -la");
        hist.push("pwd");
        let cmds = CommandIndex::new();
        let cwd = Path::new("/");
        let mut ed = EditorSession::new();

        type_text(&mut ed, "echo draft", cwd, &hist, &cmds, &fs);
        let _ = ed.handle_key(
            &KeyInput::Up,
            b"\x1b[A",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        );
        assert_eq!(ed.buffer.as_string(), "pwd");
        let _ = ed.handle_key(
            &KeyInput::Up,
            b"\x1b[A",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        );
        assert_eq!(ed.buffer.as_string(), "ls -la");
        let _ = ed.handle_key(
            &KeyInput::Down,
            b"\x1b[B",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        );
        assert_eq!(ed.buffer.as_string(), "pwd");
        let _ = ed.handle_key(
            &KeyInput::Down,
            b"\x1b[B",
            cwd,
            None,
            &hist,
            &cmds,
            &fs,
            &fs,
            0,
            80,
        );
        assert_eq!(ed.buffer.as_string(), "echo draft");
    }

    fn panic_free_fail(msg: &str) {
        assert_eq!("ok", msg);
    }
}
