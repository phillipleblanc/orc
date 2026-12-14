//! A terminal chooser that returns a running session, a recently closed agent session to reopen, or a request to
//! create one. No input reaches a session while choosing.

use crate::error::{OrcError, Result};
use crate::input::InputDecoder;
use crate::sessions::Session;
use crate::term::{RawMode, TermEvent, Watcher};
use crate::util;
use serde_json::Value;
use std::cmp::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

pub enum Selection {
    Session(Session),
    Reopen(Value),
    Create,
}

enum Item {
    Running(Session),
    Closed(Value),
}

impl Item {
    fn name(&self) -> String {
        match self {
            Item::Running(session) => session.name.clone(),
            Item::Closed(closed) => text(closed, "name"),
        }
    }
    fn path(&self) -> String {
        match self {
            Item::Running(session) => session.worktree_path.clone(),
            Item::Closed(closed) => text(closed, "cwd"),
        }
    }
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// Names in Finder's order: letters without regard to case, and runs of digits by their value.
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut left = String::new();
                while let Some(c) = a.peek().copied().filter(char::is_ascii_digit) { left.push(c); a.next(); }
                let mut right = String::new();
                while let Some(c) = b.peek().copied().filter(char::is_ascii_digit) { right.push(c); b.next(); }
                let (l, r) = (left.trim_start_matches('0'), right.trim_start_matches('0'));
                let order = l.len().cmp(&r.len()).then_with(|| l.cmp(r));
                if order != Ordering::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                let order = x.to_lowercase().cmp(y.to_lowercase());
                if order != Ordering::Equal {
                    return order;
                }
                a.next();
                b.next();
            }
        }
    }
}

pub struct Picker {
    items: Vec<Item>,
    query: String,
    filtering: bool,
    selected: usize,
    offset: usize,
    input: Vec<u8>,
    decoder: InputDecoder,
    pasting: bool,
    result: Option<Option<Selection>>,
}

const PASTE_END: &[u8] = b"\x1b[201~";

impl Picker {
    /// Running sessions by name, then recently closed agent sessions, newest first.
    pub fn new(sessions: Vec<Session>, closed: Vec<Value>, selected_handle: Option<&str>) -> Picker {
        let mut running: Vec<Session> = sessions.into_iter().filter(|s| s.connected).collect();
        running.sort_by(|a, b| natural(&a.name, &b.name).then_with(|| a.handle.cmp(&b.handle)));
        let selected = running.iter().position(|s| Some(s.handle.as_str()) == selected_handle).unwrap_or(0);
        let items = running.into_iter().map(Item::Running).chain(closed.into_iter().map(Item::Closed)).collect();
        Picker { items, query: String::new(), filtering: false, selected, offset: 0, input: Vec::new(), decoder: InputDecoder::default(), pasting: false, result: None }
    }

    fn matches(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        (0..self.items.len())
            .filter(|&i| query.is_empty() || self.items[i].name().to_lowercase().contains(&query) || self.items[i].path().to_lowercase().contains(&query))
            .collect()
    }

    pub fn run(mut self) -> Result<Option<Selection>> {
        if !util::isatty(0) || !util::isatty(1) {
            return Err(OrcError::new("The session picker needs an interactive terminal. Run `orc list --json` to list sessions."));
        }
        let mut raw = RawMode::enter()?;
        let (sender, receiver) = mpsc::channel();
        let watcher = Watcher::start(&[libc::SIGWINCH, libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT], true, move |event| {
            let _ = sender.send(event);
        });
        let _ = util::write_all(1, b"\x1b[?1049h\x1b[?25l\x1b[?2004h");
        let mut escape: Option<Instant> = None;
        self.render()?;
        while self.result.is_none() {
            let event = match escape {
                Some(due) => match receiver.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(event) => Some(event),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match receiver.recv() {
                    Ok(event) => Some(event),
                    Err(_) => break,
                },
            };
            match event {
                None => {
                    self.finish(None);
                }
                Some(TermEvent::Input(bytes)) => {
                    escape = None;
                    self.input.extend_from_slice(&bytes);
                    self.consume();
                    if self.result.is_none() {
                        self.render()?;
                    }
                    if self.input.first() == Some(&0x1b) && !self.pasting {
                        escape = Some(Instant::now() + Duration::from_millis(150));
                    }
                }
                Some(TermEvent::InputEnd) => self.finish(None),
                Some(TermEvent::Signal(number)) => {
                    if number == libc::SIGWINCH {
                        self.render()?;
                    } else {
                        self.finish(None);
                    }
                }
            }
        }
        drop(watcher);
        let _ = util::write_all(1, b"\x1b[?2026l\x1b[?2004l\x1b[0m\x1b[?25h\x1b[?1049l");
        raw.restore();
        Ok(self.result.unwrap_or(None))
    }

    fn finish(&mut self, selection: Option<Selection>) {
        if self.result.is_none() {
            self.result = Some(selection);
        }
    }

    fn consume(&mut self) {
        while !self.input.is_empty() && self.result.is_none() {
            if self.pasting {
                if self.input.starts_with(PASTE_END) {
                    self.input.drain(..PASTE_END.len());
                    self.pasting = false;
                    continue;
                }
                if PASTE_END.starts_with(&self.input) {
                    break;
                }
                let byte = self.input.remove(0);
                if byte >= 0x20 && byte != 0x7f {
                    self.append_text(byte);
                } else if byte == 10 || byte == 13 {
                    self.append_text(32);
                }
                continue;
            }
            let byte = self.input[0];
            if byte == 0x1b {
                if self.input.len() < 2 {
                    break;
                }
                if self.input[1] != 0x5b && self.input[1] != 0x4f {
                    return self.finish(None);
                }
                let Some(end) = (2..self.input.len()).find(|&i| (0x40..=0x7e).contains(&self.input[i])) else { break };
                let sequence = String::from_utf8_lossy(&self.input[2..=end]).into_owned();
                self.input.drain(..=end);
                let page = self.page_size() as isize;
                match sequence.as_str() {
                    "A" => self.shift(-1),
                    "B" => self.shift(1),
                    "5~" => self.shift(-page),
                    "6~" => self.shift(page),
                    "H" | "1~" => self.selected = 0,
                    "F" | "4~" => self.selected = self.matches().len().saturating_sub(1),
                    "200~" => self.pasting = true,
                    _ => {}
                }
                continue;
            }
            self.input.remove(0);
            match byte {
                3 | 4 | 0x1d => self.finish(None),
                0x6e if !self.filtering => self.finish(Some(Selection::Create)),
                0x2f if !self.filtering => self.filtering = true,
                10 | 13 => {
                    let list = self.matches();
                    if let Some(&index) = list.get(self.selected) {
                        let item = std::mem::replace(&mut self.items[index], Item::Closed(Value::Null));
                        self.finish(Some(match item {
                            Item::Running(session) => Selection::Session(session),
                            Item::Closed(closed) => Selection::Reopen(closed),
                        }));
                    }
                }
                8 | 0x7f => {
                    self.decoder = InputDecoder::default();
                    if self.query.pop().is_some() {
                        self.selected = 0;
                        self.offset = 0;
                    }
                }
                0x15 => {
                    self.query.clear();
                    self.filtering = false;
                    self.decoder = InputDecoder::default();
                    self.selected = 0;
                    self.offset = 0;
                }
                0x10 => self.shift(-1),
                0x0e | 9 => self.shift(1),
                0x20..=0xff => self.append_text(byte),
                _ => {}
            }
        }
    }

    fn append_text(&mut self, byte: u8) {
        self.filtering = true;
        let text = self.decoder.append(&[byte]);
        if self.query.len() + text.len() > 512 {
            return;
        }
        self.query.extend(text.chars().filter(|c| !c.is_control()));
        self.selected = 0;
        self.offset = 0;
    }

    fn shift(&mut self, amount: isize) {
        let last = self.matches().len().saturating_sub(1) as isize;
        self.selected = (self.selected as isize + amount).clamp(0, last.max(0)) as usize;
    }

    fn size(&self) -> (usize, usize) {
        let (cols, rows) = util::terminal_size(1).unwrap_or((80, 24));
        (cols.max(1) as usize, rows.max(1) as usize)
    }

    fn page_size(&self) -> usize {
        ((self.size().1 as isize - 7) / 2).max(1) as usize
    }

    fn render(&mut self) -> Result<()> {
        let (cols, rows) = self.size();
        let list = self.matches();
        let page = self.page_size();
        self.selected = self.selected.min(list.len().saturating_sub(1));
        if self.selected < self.offset {
            self.offset = self.selected;
        }
        if self.selected >= self.offset + page {
            self.offset = self.selected + 1 - page;
        }
        let hint = if self.filtering {
            "↑/↓ Move · Enter Attach or Reopen · Esc Cancel · Ctrl-U Clear"
        } else {
            "n New · / Search · ↑/↓ Move · Enter Attach or Reopen · Esc Cancel"
        };
        let filter = format!("Filter: {}", if self.query.is_empty() { "type to search…" } else { &self.query });
        let mut lines = vec![
            format!("\x1b[1;36m{}\x1b[0m", fit("Orc — Attach to a session", cols)),
            String::new(),
            fit(&filter, cols),
            format!("\x1b[2m{}\x1b[0m", fit(hint, cols)),
            String::new(),
        ];
        if list.is_empty() {
            lines.push(fit(if self.items.is_empty() { "No running or recently closed sessions." } else { "No matching sessions." }, cols));
        } else {
            for position in self.offset..list.len().min(self.offset + page) {
                let item = &self.items[list[position]];
                let marker = if position == self.selected { "> " } else { "  " };
                let title = fit(&format!("{marker}{}", item.name()), cols);
                if position == self.selected {
                    lines.push(format!("\x1b[1;7m{title}\x1b[0m"));
                } else if matches!(item, Item::Closed(_)) {
                    lines.push(format!("\x1b[2m{title}\x1b[0m"));
                } else {
                    lines.push(title);
                }
                let detail = match item {
                    Item::Running(session) => session.worktree_path.clone(),
                    Item::Closed(closed) => {
                        let age = closed.get("closedAt").and_then(Value::as_str).and_then(crate::sessions::parse_timestamp).map(util::short_age).unwrap_or_default();
                        format!("closed {age} · {} · Enter reopens · {}", text(closed, "agent"), text(closed, "cwd"))
                    }
                };
                lines.push(format!("\x1b[2m{}\x1b[0m", fit(&format!("  {detail}"), cols)));
            }
        }
        lines.push(String::new());
        let status = if self.selected < list.len() { format!("{}/{}", self.selected + 1, list.len()) } else { format!("0/{} sessions", self.items.len()) };
        lines.push(format!("\x1b[2m{}\x1b[0m", fit(&status, cols)));
        if rows < 8 {
            lines = vec![fit("Resize terminal to at least 8 rows. Esc cancels.", cols)];
        }
        let frame = format!("\x1b[?2026h\x1b[H\x1b[2J{}\x1b[?2026l", lines.join("\r\n"));
        util::write_all(1, frame.as_bytes()).map_err(|error| {
            self.result = Some(None);
            OrcError::from(error)
        })
    }
}

/// `text` without control characters, cut to fit `width` cells; UTF-8 length bounds the cell width, including wide
/// characters, and a spare cell keeps autowrap from scrolling the chooser.
fn fit(text: &str, width: usize) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    let limit = width.saturating_sub(1);
    if clean.len() <= limit {
        return clean;
    }
    let mut result = String::new();
    for character in clean.chars() {
        if result.len() + character.len_utf8() > limit.saturating_sub(3) {
            break;
        }
        result.push(character);
    }
    if limit >= 3 { result + "..." } else { String::new() }
}

#[cfg(test)]
mod tests {
    use super::natural;
    use std::cmp::Ordering;

    #[test]
    fn orders_names_like_finder() {
        assert_eq!(natural("shell-2", "shell-10"), Ordering::Less);
        assert_eq!(natural("Alpha", "beta"), Ordering::Less);
        assert_eq!(natural("a", "A"), Ordering::Equal);
    }
}
