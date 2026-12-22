//! Minimal ANSI line renderer, ghost suggestion formatting, and sanitization.

use std::fmt::Write as _;

use unicode_width::UnicodeWidthChar as _;

use crate::editor::buffer::LineBuffer;
use crate::engine::ranker::SuggestionKind;

/// Rendered ANSI output and resulting cursor column relative to the end of `PS1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderOutput {
    /// Escape sequences and text to write directly to `stdout`.
    pub ansi: String,
    /// Updated display column of the cursor relative to prompt end.
    pub new_cursor_col: usize,
}

/// Measures the display column width of the final line of a raw `PS1` string,
/// ignoring CSI (`\e[...`), OSC (`\e]...\a` / `\e\\`), 2-byte/charset escapes,
/// and control characters.
#[must_use]
pub fn measure_prompt_tail_width(raw: &str) -> usize {
    let mut col = 0_usize;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for seq_ch in chars.by_ref() {
                        if ('@'..='~').contains(&seq_ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    let mut prev_esc = false;
                    for seq_ch in chars.by_ref() {
                        if seq_ch == '\x07' || (prev_esc && seq_ch == '\\') {
                            break;
                        }
                        prev_esc = seq_ch == '\x1b';
                    }
                }
                Some('(' | ')' | '*' | '+') => {
                    let _ = chars.next();
                    let _ = chars.next();
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\n' || ch == '\r' {
            col = 0;
            continue;
        }
        if !ch.is_control() {
            col += ch.width().unwrap_or(0);
        }
    }
    col
}

/// Strips ANSI escape sequences (CSI and BEL/ST-terminated OSC) and control
/// characters from untrusted text (such as filenames or history entries)
/// before rendering to the terminal.
#[must_use]
pub fn sanitize_display(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for seq_ch in chars.by_ref() {
                        if ('@'..='~').contains(&seq_ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    let mut prev_esc = false;
                    for seq_ch in chars.by_ref() {
                        if seq_ch == '\x07' || (prev_esc && seq_ch == '\\') {
                            break;
                        }
                        prev_esc = seq_ch == '\x1b';
                    }
                }
                _ => {}
            }
            continue;
        }
        if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

/// Formats a sanitized plain-text preview label for inline ghost display.
#[must_use]
pub fn format_ghost_preview(kind: &SuggestionKind) -> String {
    match kind {
        SuggestionKind::HistorySuffix(suffix) => sanitize_display(suffix),
        SuggestionKind::TokenCompletion(completion) => {
            format!("  → {}", sanitize_display(completion))
        }
        SuggestionKind::TypoFix {
            replacement,
            destructive,
        } => fix_label(None, replacement, *destructive),
        SuggestionKind::EarlierFix {
            original,
            replacement,
            destructive,
        } => fix_label(Some(original), replacement, *destructive),
    }
}

/// Labels a typo fix; `original` names the word when it is not the one under the cursor.
fn fix_label(original: Option<&str>, replacement: &str, destructive: bool) -> String {
    let mark = if destructive { '⚠' } else { '↳' };
    let safe = sanitize_display(replacement);
    match original {
        Some(word) => format!("  {mark} {} → {safe}", sanitize_display(word)),
        None => format!("  {mark} {safe}"),
    }
}

/// Renders the current line buffer, optional inline ghost suggestion, and
/// optional compact candidate list (up to 5 items) safely within the
/// remaining width after `prompt_col` inside `term_cols`.
#[must_use]
pub fn render_prompt_line(
    buffer: &LineBuffer,
    prev_cursor_col: usize,
    active_token: &str,
    suggestion: Option<&SuggestionKind>,
    candidate_bar: Option<(&[String], usize)>,
    prompt_col: usize,
    term_cols: usize,
) -> RenderOutput {
    let mut ansi = String::new();
    if prev_cursor_col > 0 {
        let _ = write!(ansi, "\x1b[{prev_cursor_col}D");
    }
    // Erase to end of screen so both stale ghost text and any stale candidate bar clear.
    ansi.push_str("\x1b[J");

    let line_text = buffer.as_string();
    ansi.push_str(&line_text);

    let total_cols = buffer.display_width();
    let cursor_cols = buffer.cursor_display_width();
    let at_end = buffer.cursor() == buffer.len_chars();

    let effective_prompt_col = if term_cols > 0 {
        prompt_col % term_cols
    } else {
        0
    };
    let max_line_cols = term_cols
        .saturating_sub(effective_prompt_col)
        .saturating_sub(1);
    let max_bar_cols = term_cols.saturating_sub(1);
    let avail_ghost_cols = max_line_cols.saturating_sub(total_cols);

    let mut ghost_cols = 0_usize;
    if let Some(kind) = suggestion {
        if avail_ghost_cols > 1 {
            let (styled, cols) = render_ghost_segment(kind, active_token, at_end, avail_ghost_cols);
            if cols > 0 {
                ansi.push_str(&styled);
                ghost_cols = cols;
            }
        }
    }

    let back_cols = (total_cols + ghost_cols).saturating_sub(cursor_cols);
    if back_cols > 0 {
        let _ = write!(ansi, "\x1b[{back_cols}D");
    }

    if let Some((candidates, selected)) = candidate_bar {
        if candidates.len() > 1 {
            let bar = format_candidate_bar(candidates, selected, max_bar_cols);
            if !bar.is_empty() {
                // Step down/up once first so bottom-row scroll happens before saving cursor.
                ansi.push_str("\n\x1b[1A\x1b7\r\n\x1b[K");
                ansi.push_str(&bar);
                ansi.push_str("\x1b8");
            }
        }
    }

    RenderOutput {
        ansi,
        new_cursor_col: cursor_cols,
    }
}

/// Clears only the ghost text after the user's line and any candidate bar below
/// (keeping the user's typed command visible before `\r\n`).
#[must_use]
pub fn clear_ghost_only(cursor_cols: usize, total_cols: usize) -> String {
    let mut ansi = String::new();
    let forward = total_cols.saturating_sub(cursor_cols);
    if forward > 0 {
        let _ = write!(ansi, "\x1b[{forward}C");
    }
    ansi.push_str("\x1b[J");
    ansi
}

/// Clears the entire locally rendered command line, ghost text, and candidate bar.
#[must_use]
pub fn clear_all_local(prev_cursor_col: usize) -> String {
    let mut ansi = String::new();
    if prev_cursor_col > 0 {
        let _ = write!(ansi, "\x1b[{prev_cursor_col}D");
    }
    ansi.push_str("\x1b[J");
    ansi
}

fn render_ghost_segment(
    kind: &SuggestionKind,
    active_token: &str,
    at_end: bool,
    max_cols: usize,
) -> (String, usize) {
    match kind {
        SuggestionKind::HistorySuffix(suffix) => {
            if !at_end {
                return (String::new(), 0);
            }
            let safe = sanitize_display(suffix);
            let (clipped, cols) = truncate_to_width(&safe, max_cols);
            if cols == 0 {
                return (String::new(), 0);
            }
            (format!("\x1b[90m{clipped}\x1b[0m"), cols)
        }
        SuggestionKind::TokenCompletion(completion) => {
            let safe_comp = sanitize_display(completion);
            let raw_hint = if at_end && !active_token.is_empty() {
                safe_comp
                    .strip_prefix(active_token)
                    .map_or_else(|| format!("  → {safe_comp}"), ToString::to_string)
            } else {
                format!("  → {safe_comp}")
            };
            let (clipped, cols) = truncate_to_width(&raw_hint, max_cols);
            if cols == 0 {
                return (String::new(), 0);
            }
            (format!("\x1b[90m{clipped}\x1b[0m"), cols)
        }
        SuggestionKind::TypoFix { destructive, .. }
        | SuggestionKind::EarlierFix { destructive, .. } => {
            let label = format_ghost_preview(kind);
            let (clipped, cols) = truncate_to_width(&label, max_cols);
            if cols == 0 {
                return (String::new(), 0);
            }
            let style = if *destructive {
                "\x1b[31m"
            } else {
                "\x1b[2;33m"
            };
            (format!("{style}{clipped}\x1b[0m"), cols)
        }
    }
}

fn format_candidate_bar(candidates: &[String], selected: usize, max_cols: usize) -> String {
    let mut out = String::new();
    let mut used_cols = 0_usize;

    for (idx, cand) in candidates.iter().take(5).enumerate() {
        let safe = sanitize_display(cand);
        let item_cols = display_str_width(&safe);
        let sep = if idx == 0 { "" } else { "  " };
        let sep_cols = sep.len();

        if used_cols + sep_cols + item_cols > max_cols {
            break;
        }
        out.push_str(sep);
        if idx == selected {
            let _ = write!(out, "\x1b[7m{safe}\x1b[0m");
        } else {
            let _ = write!(out, "\x1b[90m{safe}\x1b[0m");
        }
        used_cols += sep_cols + item_cols;
    }

    out
}

fn truncate_to_width(text: &str, max_cols: usize) -> (String, usize) {
    let total = display_str_width(text);
    if total <= max_cols {
        return (text.to_string(), total);
    }
    if max_cols == 0 {
        return (String::new(), 0);
    }

    let budget = max_cols.saturating_sub(1);
    let mut out = String::new();
    let mut cols = 0_usize;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if cols + w > budget {
            break;
        }
        out.push(ch);
        cols += w;
    }
    out.push('…');
    (out, cols + 1)
}

fn display_str_width(text: &str) -> usize {
    text.chars().map(|ch| ch.width().unwrap_or(0)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_and_control_chars() {
        let dirty = "safe\x1b[2J_name\x1b]0;evil\x07_\x1b]7337;x\x1b\\ok\n\x08!";
        assert_eq!(sanitize_display(dirty), "safe_name_ok!");
    }

    #[test]
    fn formats_ghost_previews_safely() {
        assert_eq!(
            format_ghost_preview(&SuggestionKind::TypoFix {
                replacement: "./log\x1b[31m_old".to_string(),
                destructive: true,
            }),
            "  ⚠ ./log_old"
        );
        assert_eq!(
            format_ghost_preview(&SuggestionKind::TypoFix {
                replacement: "/opt/dspace9/repos/".to_string(),
                destructive: false,
            }),
            "  ↳ /opt/dspace9/repos/"
        );
    }

    #[test]
    fn renders_ghost_suffix_and_truncates_within_term_cols() {
        let mut buf = LineBuffer::new();
        buf.set_text("cd /opt/dspace9/rep");
        let out = render_prompt_line(
            &buf,
            0,
            "/opt/dspace9/rep",
            Some(&SuggestionKind::TokenCompletion(
                "/opt/dspace9/repos/".to_string(),
            )),
            None,
            0,
            80,
        );
        assert!(out.ansi.contains("cd /opt/dspace9/rep\x1b[90mos/\x1b[0m"));
        assert!(out.ansi.ends_with("\x1b[3D"));
        assert_eq!(out.new_cursor_col, 19);
    }

    #[test]
    fn measures_ps1_tail_width_and_truncates_ghost_with_prompt_offset() {
        let ps1 = "\x1b]0;ops@vm: ~\x07\x1b[01;32mops@vm\x1b[00m:\x1b[01;34m~/şişli\x1b[00m$ ";
        assert_eq!(
            measure_prompt_tail_width(ps1),
            "ops@vm:~/şişli$ ".chars().count()
        );

        let multiline_ps1 = "\x1b[36m/opt/dspace9\x1b[0m\r\n\x1b[32muser@host\x1b[0m> ";
        assert_eq!(
            measure_prompt_tail_width(multiline_ps1),
            "user@host> ".len()
        );

        let mut buf = LineBuffer::new();
        buf.set_text("pm2");
        let long_suffix = " logs ".to_string() + &"x".repeat(120);
        let out = render_prompt_line(
            &buf,
            0,
            "pm2",
            Some(&SuggestionKind::HistorySuffix(long_suffix)),
            None,
            29,
            120,
        );
        // Available on line: 120 - 29 - 1 = 90 columns total; `pm2` uses 3, ghost capped at 87 cols.
        let stripped = sanitize_display(&out.ansi);
        assert!(
            display_str_width(&stripped) <= 90,
            "got width {} for {stripped:?}",
            display_str_width(&stripped)
        );
        assert!(stripped.ends_with('…'));
    }
}
