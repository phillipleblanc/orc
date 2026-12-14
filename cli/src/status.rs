//! The session's OSC 7501 program status on its way to the terminal `orc attach` runs in: the session's own
//! sequences are removed, and the attach reports the runtime's records instead.

use base64::Engine;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Intermediate,
    Csi,
    Osc,
    OscEscape,
    Str,
    StrEscape,
}

/// Follows the escape sequences in a session's output, removes its OSC 7501 sequences, and says when the output so
/// far ends between sequences and characters, where a report can be written.
pub struct OutputFilter {
    state: State,
    utf8_remaining: u8,
    /// An escape, or the start of an OSC, held until the next bytes show whether it is a program-status sequence.
    held: Vec<u8>,
    dropping: bool,
}

const REPORT: &[u8] = b"7501;";

impl Default for OutputFilter {
    fn default() -> Self {
        OutputFilter { state: State::Ground, utf8_remaining: 0, held: Vec::new(), dropping: false }
    }
}

impl OutputFilter {
    pub fn at_boundary(&self) -> bool {
        self.state == State::Ground && self.utf8_remaining == 0
    }

    pub fn filter(&mut self, data: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(data.len());
        for &byte in data {
            self.consume(byte, &mut output);
        }
        output
    }

    fn consume(&mut self, byte: u8, output: &mut Vec<u8>) {
        match self.state {
            State::Ground => {
                if byte == 0x1b {
                    return self.begin_escape(output);
                }
                if self.utf8_remaining > 0 && byte & 0xc0 == 0x80 {
                    self.utf8_remaining -= 1;
                } else {
                    self.utf8_remaining = match byte {
                        0xf0..=0xf7 => 3,
                        0xe0..=0xef => 2,
                        0xc0..=0xdf => 1,
                        _ => 0,
                    };
                }
                output.push(byte);
            }
            State::Escape => {
                if byte == 0x5d {
                    self.held.push(byte);
                    self.state = State::Osc;
                    self.dropping = false;
                    return;
                }
                if byte == 0x1b {
                    return self.begin_escape(output);
                }
                output.append(&mut self.held);
                output.push(byte);
                self.state = match byte {
                    0x5b => State::Csi,
                    0x50 | 0x58 | 0x5e | 0x5f => State::Str,
                    0x20..=0x2f => State::Intermediate,
                    _ => State::Ground,
                };
            }
            State::Intermediate | State::Csi => {
                if byte == 0x1b {
                    return self.begin_escape(output);
                }
                output.push(byte);
                let done = if self.state == State::Intermediate { (0x30..=0x7e).contains(&byte) } else { (0x40..=0x7e).contains(&byte) };
                if byte == 0x18 || byte == 0x1a || done {
                    self.state = State::Ground;
                }
            }
            State::Osc => match byte {
                0x07 | 0x18 | 0x1a => self.end_osc(&[byte], output),
                0x1b => self.state = State::OscEscape,
                _ => {
                    if self.dropping {
                        return;
                    }
                    if self.held.is_empty() {
                        output.push(byte);
                        return;
                    }
                    self.held.push(byte);
                    let body = &self.held[2..];
                    if !REPORT.starts_with(body) {
                        output.append(&mut self.held);
                    } else if body.len() == REPORT.len() {
                        self.dropping = true;
                        self.held.clear();
                    }
                }
            },
            State::OscEscape => {
                if byte == 0x5c {
                    return self.end_osc(&[0x1b, byte], output);
                }
                // An escape that is not a string terminator ends the OSC and begins a sequence of its own.
                self.end_osc(&[], output);
                self.begin_escape(output);
                self.consume(byte, output);
            }
            State::Str => {
                if byte == 0x1b {
                    self.state = State::StrEscape;
                    return;
                }
                output.push(byte);
                if byte == 0x18 || byte == 0x1a {
                    self.state = State::Ground;
                }
            }
            State::StrEscape => {
                if byte == 0x5c {
                    output.extend_from_slice(&[0x1b, byte]);
                    self.state = State::Ground;
                    return;
                }
                self.state = State::Ground;
                self.begin_escape(output);
                self.consume(byte, output);
            }
        }
    }

    fn begin_escape(&mut self, output: &mut Vec<u8>) {
        output.append(&mut self.held);
        self.held = vec![0x1b];
        self.utf8_remaining = 0;
        self.state = State::Escape;
    }

    fn end_osc(&mut self, terminator: &[u8], output: &mut Vec<u8>) {
        if !self.dropping {
            output.append(&mut self.held);
            output.extend_from_slice(terminator);
        }
        self.held.clear();
        self.dropping = false;
        self.state = State::Ground;
    }
}

/// Reports a session's program-status records, as the runtime sends them, as OSC 7501, writing only what changed
/// since its last report.
#[derive(Default)]
pub struct StatusReporter {
    reported: HashMap<String, String>,
}

const CLEAR_ALL: &str = "\x1b]7501;state=clear\x1b\\";
const STATES: [&str; 5] = ["idle", "working", "done", "blocked", "error"];

impl StatusReporter {
    /// The sequences that make the terminal's records `records`.
    pub fn update(&mut self, records: &[Value]) -> String {
        let next: Vec<(String, String)> = records
            .iter()
            .filter_map(|record| Some((record.get("id")?.as_str()?.to_string(), sequence(record)?)))
            .collect();
        let mut text = String::new();
        // A clear removes a record with its children, and only clearing everything removes the root record alone.
        if self.reported.keys().any(|id| !next.iter().any(|(next_id, _)| next_id == id)) {
            text.push_str(CLEAR_ALL);
            self.reported.clear();
        }
        for (id, sequence) in next {
            if self.reported.get(&id) != Some(&sequence) {
                text.push_str(&sequence);
                self.reported.insert(id, sequence);
            }
        }
        text
    }

    /// Removes every record reported, as when the attach ends.
    pub fn clear(&mut self) -> String {
        if self.reported.is_empty() {
            return String::new();
        }
        self.reported.clear();
        CLEAR_ALL.into()
    }
}

fn is_name(value: &str) -> bool {
    (1..=128).contains(&value.len()) && value.chars().all(|c| c.is_ascii_alphanumeric() || "_.+/-".contains(c))
}

fn sequence(record: &Value) -> Option<String> {
    let state = record.get("state")?.as_str()?;
    if !STATES.contains(&state) {
        return None;
    }
    let mut pairs = vec![format!("state={state}")];
    if let Some(id) = record.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
        if !is_name(id) {
            return None;
        }
        pairs.push(format!("id={id}"));
    }
    if state == "blocked" {
        if let Some(kind) = record.get("kind").and_then(Value::as_str).filter(|k| is_name(k)) {
            pairs.push(format!("kind={kind}"));
        }
    }
    if state == "working" || state == "blocked" {
        if let Some(progress) = record.get("progress").and_then(Value::as_i64).filter(|p| (0..=100).contains(p)) {
            pairs.push(format!("progress={progress}"));
        }
    }
    if let Some(app) = record.get("app").and_then(Value::as_str).filter(|a| is_name(a)) {
        pairs.push(format!("app={app}"));
    }
    for key in ["title", "msg"] {
        if let Some(text) = record.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()) {
            pairs.push(format!("{key}={}", base64::engine::general_purpose::STANDARD.encode(text)));
        }
    }
    Some(format!("\x1b]7501;{}\x1b\\", pairs.join(":")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn removes_program_status_and_keeps_other_sequences() {
        let mut filter = OutputFilter::default();
        let output = filter.filter(b"a\x1b]7501;state=working\x1b\\b\x1b]0;title\x07c\x1b[31md");
        assert_eq!(output, b"ab\x1b]0;title\x07c\x1b[31md".to_vec());
    }

    #[test]
    fn says_when_output_ends_between_sequences() {
        let mut filter = OutputFilter::default();
        filter.filter(b"\x1b[3");
        assert!(!filter.at_boundary());
        filter.filter(b"1m\xc3");
        assert!(!filter.at_boundary());
        filter.filter(b"\xa9");
        assert!(filter.at_boundary());
        assert_eq!(filter.filter(b"\x1b]75"), b"");
        assert_eq!(filter.filter(b"02;x\x07"), b"\x1b]7502;x\x07");
    }

    #[test]
    fn reports_only_changes() {
        let mut reporter = StatusReporter::default();
        let working = json!({ "id": "", "state": "working", "msg": "hi" });
        assert_eq!(reporter.update(&[working.clone()]), "\x1b]7501;state=working:msg=aGk=\x1b\\");
        assert_eq!(reporter.update(&[working]), "");
        assert_eq!(reporter.update(&[]), CLEAR_ALL);
        assert_eq!(reporter.clear(), "");
    }
}
