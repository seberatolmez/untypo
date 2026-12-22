//! Nonce-authenticated OSC stream parser and alternate-screen detector.
//!
//! Ignores forged OSC markers emitted by untrusted program output (such as
//! `cat` on malicious files) by verifying the per-session 64-bit random hex nonce.

const MAX_OSC_BUF: usize = 8192;
const MAX_CSI_BUF: usize = 512;
const OSC_UNTYPO_PREFIX: &[u8] = b"7337;untypo;";

/// Events extracted from the child Bash PTY output stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolEvent {
    /// `PROMPT_COMMAND` started preparing a new primary prompt.
    PromptStart,
    /// `PS1` rendering started (`ps1_start`).
    Ps1Start,
    /// Bash is ready at a primary prompt (`PS1` completed).
    PromptReady,
    /// Bash started executing a submitted command (`PS0`).
    CmdStart,
    /// Bash entered a secondary continuation prompt (`PS2`).
    Ps2Prompt,
    /// Child Bash reported its current working directory (`$PWD`).
    Cwd(String),
    /// Next chunk of a value too long for a single marker.
    ReportPart(String),
    /// Collected chunks are the names of aliases, functions, builtins, and keywords.
    ReportNames,
    /// Collected chunks are the shell's current `$PATH`.
    ReportPath,
    /// Bash version is below 4.4 and cannot support full `untypo` hooks.
    UnsupportedBash(String),
    /// Child entered alternate screen buffer (`\e[?1049h` / `\e[?47h` / `\e[?1047h`).
    AltScreenEntered,
    /// Child exited alternate screen buffer (`\e[?1049l` / `\e[?47l` / `\e[?1047l`).
    AltScreenExited,
}

/// Output of feeding a raw PTY chunk into [`StreamParser`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedChunk {
    /// Bytes safe to forward to the outer terminal (authenticated `untypo` OSC markers stripped).
    pub visible: Vec<u8>,
    /// Protocol events detected in order during this chunk.
    pub events: Vec<ProtocolEvent>,
    /// Byte index in `visible` at which each corresponding event occurred.
    event_offsets: Vec<usize>,
}

impl ParsedChunk {
    /// Iterates over `(event, visible_byte_offset)` pairs in this chunk.
    pub fn events_with_offsets(&self) -> impl Iterator<Item = (&ProtocolEvent, usize)> {
        self.events.iter().zip(self.event_offsets.iter().copied())
    }

    fn push_event(&mut self, event: ProtocolEvent) {
        self.events.push(event);
        self.event_offsets.push(self.visible.len());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParserState {
    Normal,
    Esc,
    Osc { buf: Vec<u8>, esc_seen: bool },
    Csi { buf: Vec<u8> },
}

/// Streaming parser that filters `untypo` private OSC 7337 markers and tracks terminal mode.
#[derive(Debug, Clone)]
pub struct StreamParser {
    session_nonce: String,
    state: ParserState,
}

impl StreamParser {
    /// Creates a new stream parser authenticated with `session_nonce`.
    #[must_use]
    pub fn new(session_nonce: String) -> Self {
        Self {
            session_nonce,
            state: ParserState::Normal,
        }
    }

    /// Returns the expected per-session authentication nonce.
    #[must_use]
    pub fn session_nonce(&self) -> &str {
        &self.session_nonce
    }

    /// Feeds raw bytes from the child PTY and returns stripped visible output + events.
    pub fn feed(&mut self, bytes: &[u8]) -> ParsedChunk {
        let mut out = ParsedChunk {
            visible: Vec::with_capacity(bytes.len()),
            events: Vec::new(),
            event_offsets: Vec::new(),
        };

        for &byte in bytes {
            self.step(byte, &mut out);
        }

        out
    }

    fn step(&mut self, byte: u8, out: &mut ParsedChunk) {
        let state = std::mem::replace(&mut self.state, ParserState::Normal);
        match state {
            ParserState::Normal => {
                if byte == 0x1b {
                    self.state = ParserState::Esc;
                } else {
                    out.visible.push(byte);
                }
            }
            ParserState::Esc => match byte {
                b']' => {
                    self.state = ParserState::Osc {
                        buf: Vec::with_capacity(64),
                        esc_seen: false,
                    };
                }
                b'[' => {
                    self.state = ParserState::Csi {
                        buf: Vec::with_capacity(16),
                    };
                }
                0x1b => {
                    out.visible.push(0x1b);
                    self.state = ParserState::Esc;
                }
                _ => {
                    out.visible.push(0x1b);
                    out.visible.push(byte);
                }
            },
            ParserState::Osc { mut buf, esc_seen } => {
                if esc_seen {
                    if byte == b'\\' {
                        self.finish_osc(&buf, true, out);
                    } else {
                        flush_raw_osc(&buf, true, out);
                        if byte == 0x1b {
                            self.state = ParserState::Esc;
                        } else {
                            out.visible.push(byte);
                        }
                    }
                } else if byte == 0x07 {
                    self.finish_osc(&buf, false, out);
                } else if byte == 0x1b {
                    self.state = ParserState::Osc {
                        buf,
                        esc_seen: true,
                    };
                } else if buf.len() >= MAX_OSC_BUF {
                    flush_raw_osc(&buf, false, out);
                    out.visible.push(byte);
                } else {
                    buf.push(byte);
                    self.state = ParserState::Osc {
                        buf,
                        esc_seen: false,
                    };
                }
            }
            ParserState::Csi { mut buf } => {
                if (0x40..=0x7e).contains(&byte) {
                    out.visible.push(0x1b);
                    out.visible.push(b'[');
                    out.visible.extend_from_slice(&buf);
                    out.visible.push(byte);
                    if let Some(ev) = detect_alt_screen(&buf, byte) {
                        out.push_event(ev);
                    }
                } else if (0x20..=0x3f).contains(&byte) && buf.len() < MAX_CSI_BUF {
                    buf.push(byte);
                    self.state = ParserState::Csi { buf };
                } else {
                    out.visible.push(0x1b);
                    out.visible.push(b'[');
                    out.visible.extend_from_slice(&buf);
                    if byte == 0x1b {
                        self.state = ParserState::Esc;
                    } else {
                        out.visible.push(byte);
                    }
                }
            }
        }
    }

    fn finish_osc(&self, buf: &[u8], st_terminated: bool, out: &mut ParsedChunk) {
        if let Some(event) = self.parse_untypo_osc(buf) {
            out.push_event(event);
            return;
        }
        flush_raw_osc(buf, st_terminated, out);
        if st_terminated {
            out.visible.push(b'\\');
        } else {
            out.visible.push(0x07);
        }
    }

    fn parse_untypo_osc(&self, buf: &[u8]) -> Option<ProtocolEvent> {
        let rest = buf.strip_prefix(OSC_UNTYPO_PREFIX)?;
        // Lossy: paths and names may hold bytes that are not valid UTF-8.
        let text = String::from_utf8_lossy(rest);
        let (nonce, payload) = text.split_once(';')?;
        if nonce != self.session_nonce {
            return None;
        }
        match payload {
            "prompt_start" => Some(ProtocolEvent::PromptStart),
            "ps1_start" => Some(ProtocolEvent::Ps1Start),
            "prompt_ready" => Some(ProtocolEvent::PromptReady),
            "cmd_start" => Some(ProtocolEvent::CmdStart),
            "ps2" => Some(ProtocolEvent::Ps2Prompt),
            "names" => Some(ProtocolEvent::ReportNames),
            "path" => Some(ProtocolEvent::ReportPath),
            _ => {
                if let Some(encoded) = payload.strip_prefix("cwd;") {
                    Some(ProtocolEvent::Cwd(percent_decode(encoded)))
                } else if let Some(encoded) = payload.strip_prefix("part;") {
                    Some(ProtocolEvent::ReportPart(percent_decode(encoded)))
                } else {
                    payload
                        .strip_prefix("unsupported_bash;")
                        .map(|ver| ProtocolEvent::UnsupportedBash(ver.to_string()))
                }
            }
        }
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;

    while let Some(&b) = bytes.get(idx) {
        if b == b'%' {
            if let (Some(&hi), Some(&lo)) = (bytes.get(idx + 1), bytes.get(idx + 2)) {
                if let (Some(h), Some(l)) = (hex_val(hi), hex_val(lo)) {
                    out.push((h << 4) | l);
                    idx += 3;
                    continue;
                }
            }
        }
        out.push(b);
        idx += 1;
    }

    String::from_utf8(out)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn flush_raw_osc(buf: &[u8], trailing_esc: bool, out: &mut ParsedChunk) {
    out.visible.push(0x1b);
    out.visible.push(b']');
    out.visible.extend_from_slice(buf);
    if trailing_esc {
        out.visible.push(0x1b);
    }
}

fn detect_alt_screen(params: &[u8], final_byte: u8) -> Option<ProtocolEvent> {
    match (params, final_byte) {
        (b"?1049" | b"?47" | b"?1047", b'h') => Some(ProtocolEvent::AltScreenEntered),
        (b"?1049" | b"?47" | b"?1047", b'l') => Some(ProtocolEvent::AltScreenExited),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_authenticated_markers_and_strips_them() {
        let mut parser = StreamParser::new("deadbeef12345678".to_string());
        let input = b"hi\x1b]7337;untypo;deadbeef12345678;prompt_start\x07$ \x1b]7337;untypo;deadbeef12345678;prompt_ready\x07";
        let chunk = parser.feed(input);

        assert_eq!(chunk.visible, b"hi$ ");
        assert_eq!(
            chunk.events,
            vec![ProtocolEvent::PromptStart, ProtocolEvent::PromptReady]
        );
        let offsets: Vec<usize> = chunk.events_with_offsets().map(|(_, off)| off).collect();
        assert_eq!(offsets, vec![2, 4]);
    }

    #[test]
    fn rejects_forged_nonce_markers() {
        let mut parser = StreamParser::new("deadbeef12345678".to_string());
        let forged = b"\x1b]7337;untypo;0000000000000000;prompt_ready\x07echo_after\n";
        let chunk = parser.feed(forged);

        assert_eq!(chunk.events, []);
        assert_eq!(chunk.visible, forged);
    }

    #[test]
    fn handles_split_chunks_and_st_terminator() {
        let mut parser = StreamParser::new("abc123".to_string());
        let part1 = b"out\x1b]7337;untypo;abc";
        let part2 = b"123;cmd_start\x1b\\next";

        let c1 = parser.feed(part1);
        assert_eq!(c1.visible, b"out");
        assert_eq!(c1.events, []);

        let c2 = parser.feed(part2);
        assert_eq!(c2.visible, b"next");
        assert_eq!(c2.events, vec![ProtocolEvent::CmdStart]);
    }

    #[test]
    fn parses_ps2_and_unsupported_bash() {
        let mut parser = StreamParser::new("n1".to_string());
        let input = b"\x1b]7337;untypo;n1;ps2\x07> \x1b]7337;untypo;n1;unsupported_bash;4.2.46\x07";
        let chunk = parser.feed(input);

        assert_eq!(chunk.visible, b"> ");
        assert_eq!(
            chunk.events,
            vec![
                ProtocolEvent::Ps2Prompt,
                ProtocolEvent::UnsupportedBash("4.2.46".to_string()),
            ]
        );
    }

    #[test]
    fn detects_alt_screen_without_stripping_csi() {
        let mut parser = StreamParser::new("n1".to_string());
        let seq = b"\x1b[?1049hhello\x1b[?1049l";
        let chunk = parser.feed(seq);

        assert_eq!(chunk.visible, seq);
        assert_eq!(
            chunk.events,
            vec![
                ProtocolEvent::AltScreenEntered,
                ProtocolEvent::AltScreenExited,
            ]
        );
    }

    #[test]
    fn parses_authenticated_cwd_with_escapes_spaces_semicolons_and_utf8() {
        let mut parser = StreamParser::new("n1".to_string());
        let input = b"\x1b]7337;untypo;n1;cwd;/tmp/my dir;50%25;\xC3\xA7%07%1B%0A%0D\x07";
        let chunk = parser.feed(input);

        assert_eq!(chunk.visible, b"");
        assert_eq!(
            chunk.events,
            vec![ProtocolEvent::Cwd(
                "/tmp/my dir;50%;ç\x07\x1b\n\r".to_string()
            )]
        );
    }

    #[test]
    fn rejects_forged_cwd_marker() {
        let mut parser = StreamParser::new("n1".to_string());
        let forged = b"\x1b]7337;untypo;wrong;cwd;/etc/shadow\x07";
        let chunk = parser.feed(forged);

        assert_eq!(chunk.events, []);
        assert_eq!(chunk.visible, forged);
    }

    #[test]
    fn parses_long_cwd_over_1024_bytes_without_truncation() {
        let mut parser = StreamParser::new("n1".to_string());
        let long_path = format!("/tmp/{}", "a".repeat(1500));
        let input = format!("\x1b]7337;untypo;n1;cwd;{long_path}\x07");
        let chunk = parser.feed(input.as_bytes());

        assert_eq!(chunk.visible, b"");
        assert_eq!(chunk.events, vec![ProtocolEvent::Cwd(long_path)]);
    }
}
