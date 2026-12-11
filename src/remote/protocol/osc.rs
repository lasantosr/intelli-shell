//! ANSI OSC 133 / OSC 1337 protocol decoding and terminal stream event handling.

use std::collections::HashMap;

use crate::config::is_valid_token_identifier;

/// ANSI Cursor Position Report synthetic response (\x1b[1;1R: Row 1, Column 1)
pub const CPR_RESPONSE: &[u8] = b"\x1b[1;1R";

/// ANSI DSR (Device Status Report) cursor position query sequence
pub const DSR_QUERY: &[u8] = b"\x1b[6n";

/// ANSI OSC introducer sequence (ESC ])
pub const OSC_INTRODUCER: &[u8] = &[0x1b, 0x5d];

/// Maximum buffered bytes for unclosed OSC sequence before safety valve drains introducer (64 KB)
pub const MAX_OSC_BUFFER_SIZE: usize = 64 * 1024;

/// Pure protocol events emitted during terminal stream decoding
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    /// Clean output bytes for display or capture, stripped of internal protocol control sequences
    Output(Vec<u8>),
    /// ANSI CSI DSR cursor position query (\x1b[6n) requiring synthetic CPR acknowledgment
    QueryCursorPosition,
    /// Semantic prompt boundary marker
    PromptBoundary(PromptPhase),
}

/// Semantic prompt phases from ANSI OSC 133
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptPhase {
    /// OSC 133;A (Prompt start / rendering)
    PromptStart,
    /// OSC 133;B (Command start / user input)
    CommandStart,
    /// OSC 133;C (Command executed / echo finished)
    CommandExecuted,
    /// OSC 133;D (Command execution finished) with exit status code, tracked working directory, and telemetry
    ExecutionFinished {
        exit_code: i32,
        new_cwd: Option<String>,
        telemetry: HashMap<String, String>,
    },
}

enum NextSequence {
    Osc(usize),
    Dsr(usize),
}

fn push_output(events: &mut Vec<TerminalEvent>, chunk: Vec<u8>) {
    if chunk.is_empty() {
        return;
    }
    if let Some(TerminalEvent::Output(last)) = events.last_mut() {
        last.extend_from_slice(&chunk);
    } else {
        events.push(TerminalEvent::Output(chunk));
    }
}

/// Pure state-machine decoder for ANSI OSC 133 / OSC 1337 delimited remote command execution streams.
///
/// Decodes raw output received from a remote shell into an event-driven stream of [`TerminalEvent`]s,
/// stripping internal delimiters while preserving standard VT/ANSI formatting and terminal queries.
#[derive(Default)]
pub struct Osc133Decoder {
    buffer: Vec<u8>,
    done: bool,
    done_this_feed: bool,
    finished_emitted: bool,
    exit_code: Option<i32>,
    new_cwd: Option<String>,
    telemetry: HashMap<String, String>,
    nonce: Option<String>,
}

fn sanitize_osc_string(value: &str, max_chars: Option<usize>, keep_tabs: bool) -> String {
    // The ANSI stripper also drops tabs, so it is skipped when tabs must be preserved. This is safe for
    // paths: an ESC byte can never reach this point inside an OSC payload, and it is filtered below anyway.
    let cleaned = if keep_tabs {
        std::borrow::Cow::Borrowed(value)
    } else {
        let stripped = strip_ansi_escapes::strip(value);
        std::borrow::Cow::Owned(String::from_utf8_lossy(&stripped).into_owned())
    };
    let filtered = cleaned.chars().filter(|c| !c.is_control() || (keep_tabs && *c == '\t'));
    match max_chars {
        Some(limit) => filtered.take(limit).collect(),
        None => filtered.collect(),
    }
}

/// Strips ANSI escape sequences, filters out control characters, and truncates to 128 characters.
pub fn sanitize_telemetry_value(value: &str) -> String {
    sanitize_osc_string(value, Some(128), false)
}

/// Sanitizes a working directory path, preserving tabs since they are valid in directory names.
pub(crate) fn sanitize_cwd_value(value: &str) -> String {
    sanitize_osc_string(value, None, true)
}

fn is_valid_telemetry_key(key: &str) -> bool {
    is_valid_token_identifier(key)
}

const INTERNAL_OSC_PREFIXES: &[&[u8]] = &[
    b"1337;IntelliShellDone=",
    b"1337;CurrentDir=",
    b"1337;Ext;",
    b"133;A",
    b"133;B",
    b"133;C",
    b"133;D",
    b"133;P;",
];

fn is_internal_osc_prefix(payload: &[u8]) -> bool {
    INTERNAL_OSC_PREFIXES.iter().any(|prefix| payload.starts_with(prefix))
}

fn is_potential_internal_osc_prefix(payload: &[u8]) -> bool {
    is_internal_osc_prefix(payload) || INTERNAL_OSC_PREFIXES.iter().any(|prefix| prefix.starts_with(payload))
}

fn trailing_escape_prefix_len(buf: &[u8]) -> usize {
    if buf.ends_with(b"\x1b[6") {
        3
    } else if buf.ends_with(b"\x1b[") || buf.ends_with(b"\x1b]") {
        2
    } else if buf.ends_with(b"\x1b") {
        1
    } else {
        0
    }
}

impl Osc133Decoder {
    /// Creates a new OSC 133 decoder
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an OSC 133 decoder with an expected session nonce
    pub fn with_nonce(nonce: impl Into<String>) -> Self {
        Self {
            nonce: Some(nonce.into()),
            ..Default::default()
        }
    }

    /// Feeds a chunk of raw bytes into the decoder and returns any decoded events
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<TerminalEvent> {
        self.done_this_feed = false;
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();

        loop {
            let osc_idx = find_subsequence(&self.buffer, OSC_INTRODUCER);
            let dsr_idx = find_subsequence(&self.buffer, DSR_QUERY);

            let next_seq = match (osc_idx, dsr_idx) {
                (Some(o), Some(d)) => {
                    if o <= d {
                        Some(NextSequence::Osc(o))
                    } else {
                        Some(NextSequence::Dsr(d))
                    }
                }
                (Some(o), None) => Some(NextSequence::Osc(o)),
                (None, Some(d)) => Some(NextSequence::Dsr(d)),
                (None, None) => None,
            };

            match next_seq {
                Some(NextSequence::Osc(idx)) => {
                    if idx > 0 {
                        if !self.done_this_feed {
                            push_output(&mut events, self.buffer[..idx].to_vec());
                        }
                        self.buffer.drain(..idx);
                    }

                    match scan_osc_sequence(&self.buffer[2..]) {
                        Some(OscScanResult::Terminated { term_idx, term_len }) => {
                            let payload_start = 2;
                            let payload_end = 2 + term_idx;
                            let seq_end = payload_end + term_len;

                            let raw_seq = self.buffer[..seq_end].to_vec();
                            let payload = self.buffer[payload_start..payload_end].to_vec();
                            self.buffer.drain(..seq_end);
                            self.parse_osc_payload(&raw_seq, &payload, &mut events);
                        }
                        Some(OscScanResult::Aborted { next_intro_idx }) => {
                            // Unclosed OSC sequence interrupted by a subsequent escape sequence.
                            // Discard malformed internal protocol prefixes to avoid leaking session nonces;
                            // emit non-protocol sequences (e.g. unclosed window title banners) as output.
                            let drain_end = 2 + next_intro_idx;
                            if !self.done_this_feed && !is_internal_osc_prefix(&self.buffer[2..drain_end]) {
                                push_output(&mut events, self.buffer[..drain_end].to_vec());
                            }
                            self.buffer.drain(..drain_end);
                        }
                        None => {
                            if self.buffer.len() > MAX_OSC_BUFFER_SIZE {
                                // Safety valve for malformed or unclosed escape sequence.
                                // Discard internal protocol prefixes to avoid leaking session nonces;
                                // drain non-protocol sequences as output.
                                if is_internal_osc_prefix(&self.buffer[2..]) {
                                    self.buffer.clear();
                                } else {
                                    if !self.done_this_feed {
                                        push_output(&mut events, self.buffer[..2].to_vec());
                                    }
                                    self.buffer.drain(..2);
                                }
                            } else {
                                // Incomplete OSC sequence: wait for more bytes
                                break;
                            }
                        }
                    }
                }
                Some(NextSequence::Dsr(idx)) => {
                    if idx > 0 {
                        if !self.done_this_feed {
                            push_output(&mut events, self.buffer[..idx].to_vec());
                        }
                        self.buffer.drain(..idx);
                    }

                    self.buffer.drain(..DSR_QUERY.len());
                    events.push(TerminalEvent::QueryCursorPosition);
                }
                None => {
                    let trailing_prefix_len = trailing_escape_prefix_len(&self.buffer);
                    if trailing_prefix_len > 0 {
                        let safe_len = self.buffer.len() - trailing_prefix_len;
                        if safe_len > 0 {
                            if !self.done_this_feed {
                                push_output(&mut events, self.buffer[..safe_len].to_vec());
                            }
                            self.buffer.drain(..safe_len);
                        }
                    } else if !self.buffer.is_empty() {
                        if !self.done_this_feed {
                            push_output(&mut events, self.buffer.clone());
                        }
                        self.buffer.clear();
                    }
                    break;
                }
            }
        }

        self.emit_finished_if_done(&mut events);
        events
    }

    fn emit_finished_if_done(&mut self, events: &mut Vec<TerminalEvent>) {
        if self.done && !self.finished_emitted {
            events.push(TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: self.exit_code.unwrap_or(0),
                new_cwd: self.new_cwd.clone(),
                telemetry: self.telemetry.clone(),
            }));
            self.finished_emitted = true;
        }
    }

    /// Flushes any pending buffered bytes at EOF or disconnection as clean output
    pub fn flush(&mut self) -> Vec<TerminalEvent> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let remaining = std::mem::take(&mut self.buffer);
            if !self.done
                && !(remaining.starts_with(OSC_INTRODUCER) && is_potential_internal_osc_prefix(&remaining[2..]))
            {
                push_output(&mut events, remaining);
            }
        }
        self.emit_finished_if_done(&mut events);
        events
    }

    fn match_nonce<'a>(&self, rest: &'a str) -> Option<&'a str> {
        let s = rest.strip_prefix(';').unwrap_or(rest);
        match self.nonce.as_deref() {
            Some(expected) => {
                if let Some((token, remainder)) = s.split_once(';') {
                    if token.trim() == expected {
                        Some(remainder)
                    } else {
                        None
                    }
                } else if s.trim() == expected {
                    Some("")
                } else {
                    None
                }
            }
            None => Some(s),
        }
    }

    fn mark_done(&mut self, code: i32) {
        self.exit_code = Some(code);
        self.done = true;
        self.done_this_feed = true;
        self.finished_emitted = false;
    }

    fn update_cwd(&mut self, raw_cwd: &str) {
        let trimmed = raw_cwd.trim_matches(['\r', '\n']);
        let sanitized = sanitize_cwd_value(trimmed);
        if !sanitized.is_empty() {
            self.new_cwd = Some(sanitized);
        }
    }

    fn parse_done_payload(&self, payload: &str) -> Option<i32> {
        let s = payload.strip_prefix(';').unwrap_or(payload);
        if self.nonce.is_some() && !s.contains(';') {
            return None;
        }
        let status_str = self.match_nonce(payload)?;
        let status_str = if self.nonce.is_none() {
            status_str.split_once(';').map_or(status_str, |(_, status)| status)
        } else {
            status_str
        };
        Some(status_str.trim().parse::<i32>().unwrap_or(1))
    }

    fn parse_osc_payload(&mut self, raw_seq: &[u8], payload: &[u8], events: &mut Vec<TerminalEvent>) {
        let payload_str = String::from_utf8_lossy(payload);

        if let Some(done_payload) = payload_str.strip_prefix("1337;IntelliShellDone=") {
            if let Some(code) = self.parse_done_payload(done_payload) {
                self.mark_done(code);
            } else if !self.done_this_feed {
                push_output(events, raw_seq.to_vec());
            }
        } else if let Some(rest) = payload_str
            .strip_prefix("133;A")
            .filter(|r| r.is_empty() || r.starts_with(';'))
        {
            if self.match_nonce(rest).is_some() {
                if self.done && (!self.finished_emitted || self.done_this_feed) {
                    if !self.finished_emitted {
                        self.emit_finished_if_done(events);
                    }
                    self.telemetry.clear();
                    events.push(TerminalEvent::PromptBoundary(PromptPhase::PromptStart));
                } else {
                    events.push(TerminalEvent::PromptBoundary(PromptPhase::PromptStart));
                    self.done = false;
                    self.finished_emitted = false;
                    self.telemetry.clear();
                }
            }
            // Suppress un-nonced or mismatched OSC 133;A (e.g. Fish 3.4+ native shell integration)
            // so it neither alters state nor pollutes captured/terminal output.
        } else if let Some(rest) = payload_str
            .strip_prefix("133;B")
            .filter(|r| r.is_empty() || r.starts_with(';'))
        {
            if self.match_nonce(rest).is_some() {
                events.push(TerminalEvent::PromptBoundary(PromptPhase::CommandStart));
            }
        } else if let Some(rest) = payload_str
            .strip_prefix("133;C")
            .filter(|r| r.is_empty() || r.starts_with(';'))
        {
            if self.match_nonce(rest).is_some() {
                events.push(TerminalEvent::PromptBoundary(PromptPhase::CommandExecuted));
            }
            // Un-nonced or mismatched OSC 133;C (e.g. Fish 3.4+ native shell integration): consume without forwarding
        } else if let Some(rest) = payload_str
            .strip_prefix("133;D")
            .filter(|r| r.is_empty() || r.starts_with(';'))
        {
            if let Some(status_str) = self.match_nonce(rest) {
                let code = if status_str.is_empty() {
                    0
                } else {
                    status_str.trim().parse::<i32>().unwrap_or(1)
                };
                self.mark_done(code);
            }
        } else if let Some(dir_payload) = payload_str.strip_prefix("1337;CurrentDir=") {
            if let Some(dir_str) = self.match_nonce(dir_payload) {
                self.update_cwd(dir_str);
            } else if !self.done_this_feed {
                push_output(events, raw_seq.to_vec());
            }
        } else if let Some(dir) = payload_str.strip_prefix("133;P;Cwd=") {
            if self.nonce.is_none() {
                self.update_cwd(dir);
            } else if !self.done_this_feed {
                push_output(events, raw_seq.to_vec());
            }
        } else if let Some(ext) = payload_str.strip_prefix("1337;Ext;") {
            if let Some(key_val) = self.match_nonce(ext) {
                if let Some((key, value)) = key_val.split_once('=') {
                    let key = key.trim();
                    let sanitized_val = sanitize_telemetry_value(value.trim());
                    if is_valid_telemetry_key(key) {
                        self.telemetry.insert(key.to_string(), sanitized_val);
                    }
                }
            } else if !self.done_this_feed {
                push_output(events, raw_seq.to_vec());
            }
        } else if !self.done_this_feed {
            // Forward non-protocol OSC sequences (e.g. OSC 0/2 window titles, OSC 8 hyperlinks, OSC 52 clipboards)
            push_output(events, raw_seq.to_vec());
        }
    }

    /// Returns `true` if the decoder has reached the finished state
    pub fn is_done(&self) -> bool {
        self.done
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OscScanResult {
    /// Found string terminator: (terminator start index in slice, terminator length)
    Terminated { term_idx: usize, term_len: usize },
    /// Found an embedded escape introducer before a terminator: (introducer index in slice)
    Aborted { next_intro_idx: usize },
}

/// Scans for an OSC terminator (BEL 0x07 or ST ESC \) or detects an embedded escape introducer
pub(super) fn scan_osc_sequence(slice: &[u8]) -> Option<OscScanResult> {
    for (i, &b) in slice.iter().enumerate() {
        if b == 0x07 {
            return Some(OscScanResult::Terminated {
                term_idx: i,
                term_len: 1,
            });
        }
        if b == 0x1b {
            if i + 1 < slice.len() {
                if slice[i + 1] == b'\\' {
                    return Some(OscScanResult::Terminated {
                        term_idx: i,
                        term_len: 2,
                    });
                }
                // An embedded escape sequence introducer (e.g. \x1b] or \x1b[) or invalid escape
                // inside an OSC sequence terminates / aborts the unclosed OSC sequence.
                return Some(OscScanResult::Aborted { next_intro_idx: i });
            } else {
                // Trailing 0x1b at the end of slice could be the start of \x1b\\ (ST terminator).
                // Wait for more bytes before deciding.
                return None;
            }
        }
    }
    None
}

pub(crate) fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_osc133_single_chunk_with_bel() {
        let mut decoder = Osc133Decoder::new();

        let input = b"output of command\n\x1b]1337;CurrentDir=/var/log\x07\x1b]133;D;0\x07";
        let events = decoder.feed(input);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0], TerminalEvent::Output(b"output of command\n".to_vec()));
        assert_eq!(
            events[1],
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 0,
                new_cwd: Some("/var/log".to_string()),
                telemetry: HashMap::new(),
            })
        );
        assert!(decoder.is_done());
    }

    #[test]
    fn test_osc133_single_chunk_with_st() {
        let mut decoder = Osc133Decoder::new();

        let input = b"result lines\n\x1b]133;P;Cwd=/etc\x1b\\\x1b]133;D;127\x1b\\";
        let events = decoder.feed(input);

        assert_eq!(events.len(), 2);
        assert_eq!(events[0], TerminalEvent::Output(b"result lines\n".to_vec()));
        assert_eq!(
            events[1],
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 127,
                new_cwd: Some("/etc".to_string()),
                telemetry: HashMap::new(),
            })
        );
        assert!(decoder.is_done());
    }

    #[test]
    fn test_osc133_split_across_chunks() {
        let mut decoder = Osc133Decoder::new();

        // Chunk 1: partial output
        let events1 = decoder.feed(b"first line\nsecond ");
        assert_eq!(events1, vec![TerminalEvent::Output(b"first line\nsecond ".to_vec())]);
        assert!(!decoder.is_done());

        // Chunk 2: rest of output, CurrentDir, and split OSC 133; sequence
        let events2 = decoder.feed(b"line\n\x1b]1337;CurrentDir=/home/user/app\x07\x1b]133;");
        assert_eq!(events2, vec![TerminalEvent::Output(b"line\n".to_vec())]);
        assert!(!decoder.is_done());

        // Chunk 3: finish OSC 133;D
        let events3 = decoder.feed(b"D;42\x07");
        assert_eq!(
            events3,
            vec![TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 42,
                new_cwd: Some("/home/user/app".to_string()),
                telemetry: HashMap::new(),
            })]
        );
        assert!(decoder.is_done());
    }

    #[test]
    fn test_osc133_split_currentdir_then_133d() {
        let mut decoder = Osc133Decoder::new();

        // Chunk 1: Output and CurrentDir
        let events1 = decoder.feed(b"command output\n\x1b]1337;CurrentDir=/var/run\x07");
        assert_eq!(events1, vec![TerminalEvent::Output(b"command output\n".to_vec())]);
        assert!(!decoder.is_done());

        // Chunk 2: 133;D arrives in subsequent chunk
        let events2 = decoder.feed(b"\x1b]133;D;0\x07");
        assert_eq!(
            events2,
            vec![TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 0,
                new_cwd: Some("/var/run".to_string()),
                telemetry: HashMap::new(),
            })]
        );
        assert!(decoder.is_done());
    }

    #[test]
    fn test_ansi_csi_colors_preserved() {
        let mut decoder = Osc133Decoder::new();

        // ANSI color sequences (\x1b[32m) must be preserved in Output
        let input = b"\x1b[32mSUCCESS:\x1b[0m all passed\n\x1b]133;D;0\x07";
        let events = decoder.feed(input);

        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            TerminalEvent::Output(b"\x1b[32mSUCCESS:\x1b[0m all passed\n".to_vec())
        );
        assert_eq!(
            events[1],
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 0,
                new_cwd: None,
                telemetry: HashMap::new(),
            })
        );
    }

    #[test]
    fn test_terminal_event_cursor_position_query() {
        let mut decoder = Osc133Decoder::new();

        let input = b"prefix output\x1b[6nsuffix output";
        let events = decoder.feed(input);

        assert_eq!(
            events,
            vec![
                TerminalEvent::Output(b"prefix output".to_vec()),
                TerminalEvent::QueryCursorPosition,
                TerminalEvent::Output(b"suffix output".to_vec()),
            ]
        );
    }

    #[test]
    fn test_terminal_event_chunked_cursor_position_query() {
        let mut decoder = Osc133Decoder::new();

        // Chunk 1: Output followed by partial DSR query "\x1b["
        let events1 = decoder.feed(b"hello \x1b[");
        assert_eq!(events1, vec![TerminalEvent::Output(b"hello ".to_vec())]);

        // Chunk 2: Remainder of DSR query "6n" followed by more output
        let events2 = decoder.feed(b"6n world");
        assert_eq!(
            events2,
            vec![
                TerminalEvent::QueryCursorPosition,
                TerminalEvent::Output(b" world".to_vec()),
            ]
        );
    }

    #[test]
    fn test_terminal_event_chunked_partial_prefix_at_single_esc() {
        let mut decoder = Osc133Decoder::new();

        // Chunk 1: lone ESC
        let events1 = decoder.feed(b"data\x1b");
        assert_eq!(events1, vec![TerminalEvent::Output(b"data".to_vec())]);

        // Chunk 2: "[6"
        let events2 = decoder.feed(b"[6");
        assert_eq!(events2, Vec::new());

        // Chunk 3: "n done"
        let events3 = decoder.feed(b"n done");
        assert_eq!(
            events3,
            vec![
                TerminalEvent::QueryCursorPosition,
                TerminalEvent::Output(b" done".to_vec()),
            ]
        );
    }

    #[test]
    fn test_terminal_event_non_query_csi_disambiguation() {
        let mut decoder = Osc133Decoder::new();

        // Sequences that start with \x1b[6 but are not 6n (e.g. \x1b[6A: cursor up 6, \x1b[6;1H: cursor move)
        let input = b"\x1b[6Aup6\x1b[6;1Hpos\x1b[2Jclear";
        let events = decoder.feed(input);

        assert_eq!(
            events,
            vec![TerminalEvent::Output(b"\x1b[6Aup6\x1b[6;1Hpos\x1b[2Jclear".to_vec())]
        );
    }

    #[test]
    fn test_terminal_event_interleaved_sequences() {
        let mut decoder = Osc133Decoder::new();

        let input = b"\x1b[32mOK\x1b[0m\x1b[6n\x1b]133;A\x07prompt>\x1b]133;B\x07ls\n\x1b]1337;CurrentDir=/home/test\x07\x1b]133;D;0\x07";
        let events = decoder.feed(input);

        assert_eq!(
            events,
            vec![
                TerminalEvent::Output(b"\x1b[32mOK\x1b[0m".to_vec()),
                TerminalEvent::QueryCursorPosition,
                TerminalEvent::PromptBoundary(PromptPhase::PromptStart),
                TerminalEvent::Output(b"prompt>".to_vec()),
                TerminalEvent::PromptBoundary(PromptPhase::CommandStart),
                TerminalEvent::Output(b"ls\n".to_vec()),
                TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                    exit_code: 0,
                    new_cwd: Some("/home/test".to_string()),
                    telemetry: HashMap::new(),
                }),
            ]
        );
        assert!(decoder.is_done());
    }

    #[test]
    fn test_osc1337_custom_telemetry_extension() {
        let mut decoder = Osc133Decoder::new();

        let input =
            b"\x1b]1337;Ext;git_branch=feature/telemetry\x07\x1b]1337;Ext;k8s_ctx=prod-eu-1\x07\x1b]133;D;0\x07";
        let events = decoder.feed(input);

        let mut expected_telemetry = HashMap::new();
        expected_telemetry.insert("git_branch".to_string(), "feature/telemetry".to_string());
        expected_telemetry.insert("k8s_ctx".to_string(), "prod-eu-1".to_string());

        assert_eq!(
            events,
            vec![TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 0,
                new_cwd: None,
                telemetry: expected_telemetry,
            })]
        );
        assert!(decoder.is_done());

        // Feeding 133;A resets telemetry for the next command cycle
        let reset_events = decoder.feed(b"\x1b]133;A\x07");
        assert_eq!(
            reset_events,
            vec![TerminalEvent::PromptBoundary(PromptPhase::PromptStart)]
        );
        assert!(!decoder.is_done());

        let next_events = decoder.feed(b"\x1b]133;D;1\x07");
        assert_eq!(
            next_events,
            vec![TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 1,
                new_cwd: None,
                telemetry: HashMap::new(),
            })]
        );
    }

    #[test]
    fn test_terminal_event_forwards_non_protocol_osc() {
        let mut decoder = Osc133Decoder::new();

        // OSC 0 (window title): \x1b]0;my-server: /var\x07
        let title_osc = b"\x1b]0;my-server: /var\x07";
        let events = decoder.feed(title_osc);
        assert_eq!(events, vec![TerminalEvent::Output(title_osc.to_vec())]);

        // OSC 8 (hyperlink): \x1b]8;;https://example.com\x07click\x1b]8;;\x07
        let link_osc = b"\x1b]8;;https://example.com\x07click\x1b]8;;\x07";
        let events = decoder.feed(link_osc);
        assert_eq!(events, vec![TerminalEvent::Output(link_osc.to_vec())]);

        // OSC 52 (clipboard): \x1b]52;c;dGVzdA==\x1b\\ (using ST terminator)
        let clip_osc = b"\x1b]52;c;dGVzdA==\x1b\\";
        let events = decoder.feed(clip_osc);
        assert_eq!(events, vec![TerminalEvent::Output(clip_osc.to_vec())]);

        // Protocol OSC (133;A) must still be consumed into PromptBoundary
        let prompt_osc = b"\x1b]133;A\x07";
        let events = decoder.feed(prompt_osc);
        assert_eq!(events, vec![TerminalEvent::PromptBoundary(PromptPhase::PromptStart)]);
    }

    #[test]
    fn test_terminal_event_malformed_unclosed_osc() {
        let mut decoder = Osc133Decoder::new();

        // Feed >MAX_OSC_BUFFER_SIZE bytes with unclosed OSC introducer
        let mut unclosed = vec![0x1b, 0x5d];
        unclosed.resize(MAX_OSC_BUFFER_SIZE + 10, b'X');
        let events = decoder.feed(&unclosed);

        // Safety valve should trigger and emit bytes rather than hanging
        assert!(!events.is_empty());
    }

    #[test]
    fn test_osc133_decoder_unclosed_osc_preceding_intellishelldone() {
        let mut decoder = Osc133Decoder::with_nonce("sec_nonce_123");

        // Remote program/banner emits unclosed OSC sequence followed immediately by IntelliShellDone
        let input =
            b"some prior output\n\x1b]unclosed banner without terminator\x1b]1337;IntelliShellDone=sec_nonce_123;0\x07";
        let events = decoder.feed(input);

        // Verify unclosed OSC content is recovered and emitted as output
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TerminalEvent::Output(chunk) if chunk.starts_with(b"some prior output")))
        );
        assert!(events.iter().any(
            |e| matches!(e, TerminalEvent::Output(chunk) if find_subsequence(chunk, b"unclosed banner").is_some())
        ));

        // Decoder must not hang and must mark done
        assert!(decoder.is_done());
        assert_eq!(decoder.exit_code, Some(0));

        // Verify execution finished event was emitted
        assert!(events.iter().any(|e| matches!(
            e,
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished { exit_code: 0, .. })
        )));

        // Test with unclosed OSC interrupted by ANSI CSI sequence before IntelliShellDone
        let mut decoder2 = Osc133Decoder::with_nonce("sec_nonce_456");
        let input2 = b"\x1b]malformed title\x1b[31mError\x1b[0m\x1b]1337;IntelliShellDone=sec_nonce_456;1\x07";
        let events2 = decoder2.feed(input2);

        assert!(decoder2.is_done());
        assert_eq!(decoder2.exit_code, Some(1));
        assert!(
            events2
                .iter()
                .any(|e| matches!(e, TerminalEvent::Output(chunk) if find_subsequence(chunk, b"Error").is_some()))
        );
    }

    #[test]
    fn test_osc133_large_osc_payload_preservation() {
        let mut decoder = Osc133Decoder::new();

        // 16 KB OSC 52 sequence with ST terminator
        let mut large_osc = Vec::new();
        large_osc.extend_from_slice(b"\x1b]52;c;");
        large_osc.resize(16 * 1024, b'A');
        large_osc.extend_from_slice(b"\x1b\\");

        let events = decoder.feed(&large_osc);
        assert_eq!(events, vec![TerminalEvent::Output(large_osc)]);
        assert!(!decoder.is_done());
    }

    #[test]
    fn test_terminal_event_flush_drains_incomplete_bytes() {
        let mut decoder = Osc133Decoder::new();

        // Feed partial prefix at the end of stream
        let events = decoder.feed(b"unterminated text\x1b[6");
        assert_eq!(events, vec![TerminalEvent::Output(b"unterminated text".to_vec())]);

        // Flush at EOF should drain the trailing bytes
        let flushed = decoder.flush();
        assert_eq!(flushed, vec![TerminalEvent::Output(b"\x1b[6".to_vec())]);
    }

    #[test]
    fn test_osc133_decoder_with_nonce_protection() {
        let mut decoder = Osc133Decoder::with_nonce("abc123");

        // Bare 133;D in output stream should NOT mark decoder as done
        let events = decoder.feed(b"some output \x1b]133;D;0\x07 more output");
        assert!(!decoder.is_done());
        assert_eq!(events.len(), 1);

        // Mismatched nonce should NOT mark decoder as done
        let _ = decoder.feed(b"\x1b]1337;IntelliShellDone=wrongtoken;0\x07");
        assert!(!decoder.is_done());

        // Correct nonce marks decoder as done
        let _ = decoder.feed(b"\x1b]1337;IntelliShellDone=abc123;42\x07");
        assert!(decoder.is_done());
        assert_eq!(decoder.exit_code, Some(42));
    }

    #[test]
    fn test_trailing_escape_prefix_len() {
        assert_eq!(trailing_escape_prefix_len(b"normal text"), 0);
        assert_eq!(trailing_escape_prefix_len(b"text\x1b"), 1);
        assert_eq!(trailing_escape_prefix_len(b"text\x1b["), 2);
        assert_eq!(trailing_escape_prefix_len(b"text\x1b]"), 2);
        assert_eq!(trailing_escape_prefix_len(b"text\x1b[6"), 3);
        assert_eq!(trailing_escape_prefix_len(b"\x1b[6"), 3);
        assert_eq!(trailing_escape_prefix_len(b"\x1b"), 1);
        assert_eq!(trailing_escape_prefix_len(b""), 0);
    }

    #[test]
    fn test_osc133_decoder_parse_done_payload() {
        let dec_no_nonce = Osc133Decoder::new();
        assert_eq!(dec_no_nonce.parse_done_payload("0"), Some(0));
        assert_eq!(dec_no_nonce.parse_done_payload(";0"), Some(0));
        assert_eq!(dec_no_nonce.parse_done_payload("42"), Some(42));
        assert_eq!(dec_no_nonce.parse_done_payload("somenonce;7"), Some(7));
        assert_eq!(dec_no_nonce.parse_done_payload("invalid"), Some(1));

        let dec_with_nonce = Osc133Decoder::with_nonce("sec123");
        assert_eq!(dec_with_nonce.parse_done_payload("sec123;0"), Some(0));
        assert_eq!(dec_with_nonce.parse_done_payload(";sec123;42"), Some(42));
        assert_eq!(dec_with_nonce.parse_done_payload("sec123;invalid"), Some(1));
        assert_eq!(dec_with_nonce.parse_done_payload("sec123"), None);
        assert_eq!(dec_with_nonce.parse_done_payload(";sec123"), None);
        assert_eq!(dec_with_nonce.parse_done_payload("wrong;0"), None);
    }

    #[test]
    fn test_osc133_decoder_done_followed_by_prompt_start_in_same_chunk() {
        let mut decoder = Osc133Decoder::with_nonce("n1");
        let chunk = b"output\r\n\x1b]1337;CurrentDir=n1;/var\x07\x1b]1337;Ext;n1;git=main\x07\x1b]1337;IntelliShellDone=n1;0\x07\x1b]133;A;n1\x07";
        let events = decoder.feed(chunk);

        assert!(
            decoder.is_done(),
            "Decoder must remain done even when followed by prompt start in same chunk"
        );

        let finished = events.iter().find_map(|e| match e {
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code,
                new_cwd,
                telemetry,
            }) => Some((*exit_code, new_cwd.clone(), telemetry.clone())),
            _ => None,
        });

        let (code, cwd, telemetry) = finished.expect("ExecutionFinished must be emitted");
        assert_eq!(code, 0);
        assert_eq!(cwd, Some("/var".to_string()));
        assert_eq!(telemetry.get("git"), Some(&"main".to_string()));

        let prompt_start = events
            .iter()
            .any(|e| matches!(e, TerminalEvent::PromptBoundary(PromptPhase::PromptStart)));
        assert!(prompt_start, "PromptStart must be emitted after ExecutionFinished");
    }

    #[test]
    fn test_osc133_decoder_preserves_cwd_whitespace() {
        let mut decoder = Osc133Decoder::new();
        let chunk = b"\x1b]1337;CurrentDir=/tmp/dir with trailing space \r\n\x07\x1b]133;D;0\x07";
        let events = decoder.feed(chunk);

        let cwd = events.into_iter().find_map(|e| match e {
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished { new_cwd, .. }) => new_cwd,
            _ => None,
        });

        assert_eq!(cwd, Some("/tmp/dir with trailing space ".to_string()));
    }

    #[test]
    fn test_osc133_decoder_preserves_tab_in_cwd() {
        let mut decoder = Osc133Decoder::new();
        let events = decoder.feed(b"\x1b]1337;CurrentDir=/tmp/tab\tdir\x07\x1b]133;D;0\x07");

        let cwd = events.into_iter().find_map(|e| match e {
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished { new_cwd, .. }) => new_cwd,
            _ => None,
        });

        assert_eq!(cwd, Some("/tmp/tab\tdir".to_string()));
    }

    #[test]
    fn test_osc133_decoder_aborted_internal_osc_does_not_leak_nonce() {
        let mut decoder = Osc133Decoder::with_nonce("sec_nonce_123");
        let chunk = b"\x1b]1337;Ext;sec_nonce_123;git_branch=\x1b[32mmain\x1b[0m\x07\x1b]1337;IntelliShellDone=sec_nonce_123;0\x07";
        let events = decoder.feed(chunk);

        for event in &events {
            if let TerminalEvent::Output(bytes) = event {
                assert!(
                    find_subsequence(bytes, b"sec_nonce_123").is_none(),
                    "Session nonce leaked in Output: {:?}",
                    String::from_utf8_lossy(bytes)
                );
            }
        }

        assert!(decoder.is_done());
        assert_eq!(decoder.exit_code, Some(0));
    }

    #[test]
    fn test_osc133_decoder_post_done_multiple_prompt_starts_keep_done() {
        let mut decoder = Osc133Decoder::new();
        let events = decoder.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07\x1b]133;A\x07");

        assert!(decoder.is_done());
        assert!(events.iter().any(|e| matches!(
            e,
            TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished { exit_code: 0, .. })
        )));
    }

    #[test]
    fn test_osc133_decoder_aborted_133_d_nonce_is_suppressed() {
        let mut decoder = Osc133Decoder::with_nonce("sec_nonce_123");
        // An unclosed 133;D;<nonce> interrupted by another ESC
        let events = decoder.feed(b"\x1b]133;D;sec_nonce_123\x1b[0mhello");

        for event in &events {
            if let TerminalEvent::Output(bytes) = event {
                assert!(
                    find_subsequence(bytes, b"sec_nonce_123").is_none(),
                    "Session nonce leaked in Output: {:?}",
                    String::from_utf8_lossy(bytes)
                );
                assert!(
                    find_subsequence(bytes, b"133;D;").is_none(),
                    "Internal 133;D; leaked in Output: {:?}",
                    String::from_utf8_lossy(bytes)
                );
            }
        }
    }

    #[test]
    fn test_osc133_decoder_unclosed_oversized_internal_osc_does_not_leak_nonce() {
        let mut decoder = Osc133Decoder::with_nonce("sec_nonce_999");
        let mut chunk = b"\x1b]1337;IntelliShellDone=sec_nonce_999;0".to_vec();
        chunk.resize(MAX_OSC_BUFFER_SIZE + 128, b'A');

        let events = decoder.feed(&chunk);
        for event in &events {
            if let TerminalEvent::Output(bytes) = event {
                assert!(
                    find_subsequence(bytes, b"sec_nonce_999").is_none(),
                    "Session nonce leaked in Output"
                );
                assert!(
                    find_subsequence(bytes, b"IntelliShellDone").is_none(),
                    "Internal prefix leaked in Output"
                );
            }
        }
        assert!(events.is_empty());
    }

    #[test]
    fn test_osc133_decoder_unclosed_oversized_non_internal_osc_emits_output() {
        let mut decoder = Osc133Decoder::new();
        let mut chunk = b"\x1b]0;WindowTitle:".to_vec();
        chunk.resize(MAX_OSC_BUFFER_SIZE + 128, b'X');

        let events = decoder.feed(&chunk);
        let output: Vec<u8> = events
            .into_iter()
            .filter_map(|e| match e {
                TerminalEvent::Output(bytes) => Some(bytes),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(output, chunk);
    }

    #[test]
    fn test_osc133_decoder_suppresses_native_unnonced_osc133_markers() {
        let mut decoder = Osc133Decoder::with_nonce("sec_nonce");
        let input = b"\x1b]133;C\x07hello\n\x1b]133;D;0\x07\x1b]133;A\x07\x1b]133;B\x07";
        let events = decoder.feed(input);

        assert!(!decoder.is_done());
        assert_eq!(events, vec![TerminalEvent::Output(b"hello\n".to_vec())]);

        let done_events = decoder.feed(b"\x1b]1337;IntelliShellDone=sec_nonce;0\x07");
        assert!(decoder.is_done());
        assert_eq!(
            done_events,
            vec![TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                exit_code: 0,
                new_cwd: None,
                telemetry: HashMap::new(),
            })]
        );
    }

    #[test]
    fn test_osc133_flush_suppresses_incomplete_internal_osc_and_ext_without_equals_does_not_leak_nonce() {
        // 1. Trailing split Fish 133;A after IntelliShellDone
        let mut decoder1 = Osc133Decoder::with_nonce("sec123");
        let events1 = decoder1.feed(b"hi\n\x1b]1337;IntelliShellDone=sec123;0\x07\x1b]133;A");
        assert!(decoder1.is_done());
        assert!(
            events1
                .iter()
                .any(|e| matches!(e, TerminalEvent::Output(b) if b == b"hi\n"))
        );
        let flushed1 = decoder1.flush();
        assert!(
            flushed1.is_empty(),
            "Incomplete internal OSC 133;A should be suppressed on flush, got: {flushed1:?}"
        );

        // 2. Incomplete CurrentDir with nonce on disconnect
        let mut decoder2 = Osc133Decoder::with_nonce("sec123");
        let _ = decoder2.feed(b"\x1b]1337;CurrentDir=sec123;/home");
        let flushed2 = decoder2.flush();
        assert!(
            flushed2.is_empty(),
            "Incomplete internal CurrentDir should not leak nonce on flush, got: {flushed2:?}"
        );

        // 3. 1337;Ext with valid nonce but missing '=' must not leak nonce to Output
        let mut decoder3 = Osc133Decoder::with_nonce("sec123");
        let events3 = decoder3.feed(b"\x1b]1337;Ext;sec123;no_equals\x07");
        assert!(
            events3.is_empty(),
            "1337;Ext with valid nonce and missing '=' must not emit nonce to Output, got: {events3:?}"
        );
    }

    #[test]
    fn test_osc133_decoder_suppresses_post_done_output_and_flush() {
        let mut decoder = Osc133Decoder::with_nonce("n1");
        let chunk = b"hello\r\n\x1b]1337;IntelliShellDone=n1;0\x07\xe2\x8f\x8e   \r\xe2\x8f\x8e \r\x1b[?2004h";
        let events = decoder.feed(chunk);

        assert!(decoder.is_done());
        assert_eq!(
            events,
            vec![
                TerminalEvent::Output(b"hello\r\n".to_vec()),
                TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                    exit_code: 0,
                    new_cwd: None,
                    telemetry: HashMap::new(),
                }),
            ]
        );
        assert!(decoder.flush().is_empty());

        // Trailing partial escape after IntelliShellDone must also be discarded by flush()
        let mut decoder2 = Osc133Decoder::with_nonce("n2");
        let events2 = decoder2.feed(b"ok\n\x1b]1337;IntelliShellDone=n2;0\x07\xe2\x8f\x8e \r\x1b");
        assert!(decoder2.is_done());
        assert_eq!(
            events2,
            vec![
                TerminalEvent::Output(b"ok\n".to_vec()),
                TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                    exit_code: 0,
                    new_cwd: None,
                    telemetry: HashMap::new(),
                }),
            ]
        );
        assert!(decoder2.flush().is_empty());
    }

    #[test]
    fn test_osc133_decoder_nonced_osc133_c_emits_command_executed() {
        let mut decoder = Osc133Decoder::with_nonce("n1");
        let chunk = b"echo hi\r\n\x1b]133;C\x07\x1b]133;C;n1\x07hi\r\n\x1b]1337;IntelliShellDone=n1;0\x07";
        let events = decoder.feed(chunk);

        assert_eq!(
            events,
            vec![
                TerminalEvent::Output(b"echo hi\r\n".to_vec()),
                TerminalEvent::PromptBoundary(PromptPhase::CommandExecuted),
                TerminalEvent::Output(b"hi\r\n".to_vec()),
                TerminalEvent::PromptBoundary(PromptPhase::ExecutionFinished {
                    exit_code: 0,
                    new_cwd: None,
                    telemetry: HashMap::new(),
                }),
            ]
        );
    }
}
