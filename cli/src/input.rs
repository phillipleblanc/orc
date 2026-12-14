//! Keyboard input while attached: local shortcuts, and UTF-8 that may be split across reads.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachExit {
    Detached,
    Picker,
    Ended,
}

/// A UTF-8 decoder which retains a code point split across reads.
#[derive(Default)]
pub struct InputDecoder {
    pending: Vec<u8>,
}

impl InputDecoder {
    pub fn append(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        for suffix in 0..=self.pending.len().min(3) {
            let end = self.pending.len() - suffix;
            if let Ok(text) = std::str::from_utf8(&self.pending[..end]) {
                let text = text.to_string();
                self.pending.drain(..end);
                return text;
            }
        }
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

/// Recognizes local shortcuts without forwarding them to an agent. CSI keys and bracketed paste delimiters can span
/// reads; pasted bytes are always literal.
pub struct AttachInput {
    session_switching: bool,
    pending: Vec<u8>,
    pasting: bool,
}

const PASTE_END: &[u8] = b"\x1b[201~";

impl AttachInput {
    pub fn new(session_switching: bool) -> Self {
        AttachInput { session_switching, pending: Vec::new(), pasting: false }
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn append(&mut self, data: &[u8]) -> (Vec<u8>, Option<AttachExit>) {
        self.pending.extend_from_slice(data);
        let mut output = Vec::new();
        let mut index = 0;
        let pending = self.pending.clone();
        while index < pending.len() {
            let byte = pending[index];
            if self.pasting {
                if pending[index..].starts_with(PASTE_END) {
                    output.extend_from_slice(PASTE_END);
                    index += PASTE_END.len();
                    self.pasting = false;
                } else if PASTE_END.starts_with(&pending[index..]) {
                    break;
                } else {
                    output.push(byte);
                    index += 1;
                }
                continue;
            }
            if byte == 0x1d {
                self.pending.clear();
                return (output, Some(AttachExit::Detached));
            }
            if byte != 0x1b {
                output.push(byte);
                index += 1;
                continue;
            }
            if index + 1 >= pending.len() {
                break;
            }
            if pending[index + 1] != 0x5b {
                output.push(byte);
                index += 1;
                continue;
            }
            let mut end = index + 2;
            while end < pending.len() && end - index < 128 && (0x20..=0x3f).contains(&pending[end]) {
                end += 1;
            }
            if end == pending.len() && end - index < 128 {
                break;
            }
            if end >= pending.len() || !(0x40..=0x7e).contains(&pending[end]) {
                output.push(byte);
                index += 1;
                continue;
            }
            let body = String::from_utf8_lossy(&pending[index + 2..end]).into_owned();
            let last = pending[end];
            if let Some((exit, pressed)) = self.shortcut(&body, last) {
                if pressed {
                    self.pending.clear();
                    return (output, Some(exit));
                }
                // Key-up events belong to the intercepted shortcut, not the agent.
            } else {
                if body == "200" && last == 0x7e {
                    self.pasting = true;
                }
                output.extend_from_slice(&pending[index..=end]);
            }
            index = end + 1;
        }
        self.pending.drain(..index);
        (output, None)
    }

    pub fn flush_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    fn shortcut(&self, body: &str, last: u8) -> Option<(AttachExit, bool)> {
        let fields: Vec<&str> = body.split(';').collect();
        let (code, mods, event): (Option<i64>, Option<i64>, Option<i64>);
        if last == 0x75 && (2..=3).contains(&fields.len()) {
            // CSI u (Kitty keyboard protocol)
            code = fields[0].split(':').next().and_then(|s| s.parse().ok());
            let modifiers: Vec<&str> = fields[1].split(':').collect();
            mods = modifiers.first().and_then(|s| s.parse().ok());
            event = if modifiers.len() == 1 { Some(1) } else { modifiers[1].parse().ok() };
        } else if last == 0x7e && fields.len() == 3 && fields[0] == "27" {
            // xterm modifyOtherKeys
            code = fields[2].parse().ok();
            mods = fields[1].parse().ok();
            event = Some(1);
        } else {
            return None;
        }
        // Caps Lock and Num Lock do not change a Control shortcut.
        let mods = mods?;
        let event = event?;
        if mods <= 0 || ((mods - 1) & !192) != 4 || !(1..=3).contains(&event) {
            return None;
        }
        match code? {
            39 if self.session_switching => Some((AttachExit::Picker, event != 3)),
            93 => Some((AttachExit::Detached, event != 3)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_bracket_detaches_and_keeps_earlier_input() {
        let mut input = AttachInput::new(true);
        assert_eq!(input.append(b"ab\x1dcd"), (b"ab".to_vec(), Some(AttachExit::Detached)));
    }

    #[test]
    fn kitty_shortcuts_are_recognized_across_reads() {
        let mut input = AttachInput::new(true);
        assert_eq!(input.append(b"x\x1b[39;"), (b"x".to_vec(), None));
        assert!(input.has_pending());
        assert_eq!(input.append(b"5u"), (Vec::new(), Some(AttachExit::Picker)));
        // Caps Lock still counts as Control alone; a key release is swallowed.
        let mut input = AttachInput::new(true);
        assert_eq!(input.append(b"\x1b[93;69u"), (Vec::new(), Some(AttachExit::Detached)));
        assert_eq!(AttachInput::new(true).append(b"\x1b[93;5:3u"), (Vec::new(), None));
        assert_eq!(AttachInput::new(false).append(b"\x1b[39;5u"), (b"\x1b[39;5u".to_vec(), None));
        assert_eq!(AttachInput::new(true).append(b"\x1b[27;5;93~"), (Vec::new(), Some(AttachExit::Detached)));
    }

    #[test]
    fn pasted_shortcuts_are_literal() {
        let mut input = AttachInput::new(true);
        let (bytes, exit) = input.append(b"\x1b[200~a\x1db\x1b[201~");
        assert_eq!((bytes, exit), (b"\x1b[200~a\x1db\x1b[201~".to_vec(), None));
    }

    #[test]
    fn a_lone_escape_waits_then_flushes() {
        let mut input = AttachInput::new(true);
        assert_eq!(input.append(b"\x1b"), (Vec::new(), None));
        assert_eq!(input.flush_pending(), b"\x1b".to_vec());
    }

    #[test]
    fn decoder_keeps_split_code_points() {
        let mut decoder = InputDecoder::default();
        let bytes = "é".as_bytes();
        assert_eq!(decoder.append(&bytes[..1]), "");
        assert_eq!(decoder.append(&bytes[1..]), "é");
    }
}
