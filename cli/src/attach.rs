//! `orc attach`: a session's terminal in this one, over the runtime's encrypted WebSocket.

use crate::error::{OrcError, Result};
use crate::frames::{opcode, Frame};
use crate::input::{AttachExit, AttachInput, InputDecoder};
use crate::pairing::Pairing;
use crate::paths;
use crate::runtime;
use crate::sessions::{self, Session};
use crate::status::{OutputFilter, StatusReporter};
use crate::term::{self, RawMode, TermEvent, Watcher};
use crate::util;
use crate::ws::{Connection, Event};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Options {
    pub read_only: bool,
    pub reconnect: bool,
    pub session_switching: bool,
    /// The app running this attach names its viewer and reports what is on screen (`terminal.view`).
    pub client_id: Option<String>,
    pub viewport_ownership: bool,
}

enum Ev {
    Term(TermEvent),
    Connected(u64, std::result::Result<(Arc<Connection>, Vec<String>), (OrcError, bool)>),
    Ws(u64, Event),
    InputNote(u64, String),
    InputFailed(u64, String),
}

const MAX_INPUT: usize = 256 * 1024;
const RESET: &str = "\x1b[?2026l\x1b[<u\x1b[=0u\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[0m\x1b[?25h\x1b[?1049l\x1b[=0u\x1b[r\x1b[?6l\x1b[999;1H\r\n";

struct Attach<'a> {
    terminal: &'a Session,
    /// The other host of this runtime's group that runs the terminal, which this runtime relays it from.
    relay: Option<String>,
    pairing: Pairing,
    read_only: bool,
    reconnect: bool,
    session_switching: bool,
    client_id: String,
    viewport_ownership: bool,
    reports_view: bool,
    reporting_view: bool,
    reported_attach: bool,
    events: Sender<Ev>,
    generation: u64,
    connection: Option<Arc<Connection>>,
    input: Option<(Sender<String>, Arc<AtomicBool>)>,
    queued: Arc<AtomicUsize>,
    stream_id: Option<u32>,
    snapshot: Vec<u8>,
    collecting_snapshot: bool,
    snapshot_unavailable: bool,
    snapshot_keyboard_flags: Option<i64>,
    requested_scrollback: bool,
    scrollback_snapshot_pending: bool,
    replaying_scrollback_snapshot: bool,
    active_keyboard_flags: Option<i64>,
    stopping: bool,
    ended: bool,
    disconnected: bool,
    failure: Option<OrcError>,
    exit_reason: AttachExit,
    connected_once: bool,
    /// Reconnects since the screen last arrived.
    attempts: u64,
    ready: bool,
    decoder: InputDecoder,
    shortcuts: AttachInput,
    escape_deadline: Option<Instant>,
    snapshot_deadline: Option<Instant>,
    output_filter: OutputFilter,
    status_reporter: StatusReporter,
    /// The latest program-status records, until the output reaches a point where they can be reported.
    pending_status: Option<Vec<Value>>,
}

/// Attaches to `terminal`, on this host or on `relay`, another host of the group, through this host's runtime, until it
/// is detached, ends, or the person asks for the session picker.
pub fn run(terminal: &Session, relay: Option<&str>, options: Options) -> Result<AttachExit> {
    if !util::isatty(0) || !util::isatty(1) {
        return Err(OrcError::new("Attach needs an interactive terminal. Run it in Ghostty, or use `orc list --json`."));
    }
    let relay = relay.map(str::to_string);
    let pairing = Pairing::load(&paths::runtime_dir())?;
    let (events, receiver) = mpsc::channel();
    let mut attach = Attach {
        terminal,
        relay,
        pairing,
        read_only: options.read_only,
        reconnect: options.reconnect,
        session_switching: options.session_switching,
        viewport_ownership: !options.read_only && (options.client_id.is_none() || options.viewport_ownership),
        reports_view: !options.read_only && options.client_id.is_none(),
        client_id: options.client_id.unwrap_or_else(|| format!("orc-{}", util::uuid().to_uppercase())),
        reporting_view: false,
        reported_attach: false,
        events,
        generation: 0,
        connection: None,
        input: None,
        queued: Arc::new(AtomicUsize::new(0)),
        stream_id: None,
        snapshot: Vec::new(),
        collecting_snapshot: false,
        snapshot_unavailable: false,
        snapshot_keyboard_flags: None,
        requested_scrollback: false,
        scrollback_snapshot_pending: false,
        replaying_scrollback_snapshot: false,
        active_keyboard_flags: None,
        stopping: false,
        ended: false,
        disconnected: false,
        failure: None,
        exit_reason: AttachExit::Detached,
        connected_once: false,
        attempts: 0,
        ready: false,
        decoder: InputDecoder::default(),
        shortcuts: AttachInput::new(options.session_switching),
        escape_deadline: None,
        snapshot_deadline: None,
        output_filter: OutputFilter::default(),
        status_reporter: StatusReporter::default(),
        pending_status: None,
    };
    let mut raw = RawMode::enter()?;
    let sink = attach.events.clone();
    let watcher = Watcher::start(&[libc::SIGWINCH, libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT], true, move |event| {
        let _ = sink.send(Ev::Term(event));
    });
    let result = attach.attach(&receiver);
    attach.stopping = true;
    drop(watcher);
    attach.close_connection();
    term::output(&attach.status_reporter.clear());
    // Keyboard modes are per screen; neither the picker nor the shell should inherit the attached application's
    // extended key encoding.
    term::output(RESET);
    raw.restore();
    result
}

impl Attach<'_> {
    /// The terminal as the runtime this connects to addresses it.
    fn target(&self) -> String {
        match &self.relay {
            Some(host) => format!("{}@{host}", self.terminal.handle),
            None => self.terminal.handle.clone(),
        }
    }

    fn attach(&mut self, receiver: &Receiver<Ev>) -> Result<AttachExit> {
        // The remote application owns screen selection. An outer alternate screen disables scrollback and makes
        // Ghostty send arrow keys on scroll.
        term::output("\x1b[?1049l\x1b[2J\x1b[H");
        let switching = if self.session_switching { "Ctrl-' switches sessions; " } else { "" };
        self.note(&format!("Attaching to {}. {switching}Ctrl-] detaches. Sessions stay running.", self.terminal.name));
        let mut waiting_for_host = false;
        while !self.stopping && !self.ended {
            self.reset();
            self.start_connecting();
            while !self.disconnected {
                let event = self.next(receiver, self.deadline());
                self.handle(event);
            }
            self.close_connection();
            // What the closed connection still sends, such as the end of its stream, is not about the session.
            self.generation += 1;
            if self.stopping || self.ended {
                break;
            }
            // Another host of the group is offline while this computer sleeps or the host restarts, so it is waited
            // for, however long that takes.
            let offline = self.relay.clone().filter(|_| self.failure.as_ref().and_then(|f| f.code.as_deref()) == Some("offline"));
            let delay = match offline {
                Some(host) if self.reconnect => {
                    if !waiting_for_host {
                        self.note(&format!("{host} is offline. Reconnecting when it is back; input is paused."));
                        waiting_for_host = true;
                    }
                    3
                }
                _ => {
                    if !(self.reconnect && self.connected_once && self.attempts < 5) {
                        return Err(self.failure.take().unwrap_or_else(|| OrcError::new("The runtime disconnected.")));
                    }
                    waiting_for_host = false;
                    self.attempts += 1;
                    self.note(&format!("Connection lost. Reconnecting ({}/5); input is paused.", self.attempts));
                    (self.attempts * 2).min(8)
                }
            };
            let resume = Instant::now() + Duration::from_secs(delay);
            while !self.stopping && Instant::now() < resume {
                let event = self.next(receiver, Some(resume));
                self.handle(event);
            }
        }
        if self.ended && !self.stopping {
            self.note("Session ended.");
            return Ok(AttachExit::Ended);
        }
        Ok(self.exit_reason)
    }

    fn reset(&mut self) {
        self.failure = None;
        self.stream_id = None;
        self.ready = false;
        self.disconnected = false;
        self.snapshot.clear();
        self.collecting_snapshot = false;
        self.requested_scrollback = false;
        self.scrollback_snapshot_pending = false;
        self.replaying_scrollback_snapshot = false;
        self.active_keyboard_flags = None;
        self.snapshot_unavailable = false;
        self.snapshot_keyboard_flags = None;
    }

    fn deadline(&self) -> Option<Instant> {
        [self.escape_deadline, self.snapshot_deadline].into_iter().flatten().min()
    }

    /// The next event, or None when `deadline` passes first.
    fn next(&mut self, receiver: &Receiver<Ev>, deadline: Option<Instant>) -> Option<Ev> {
        match deadline {
            None => receiver.recv().ok(),
            Some(deadline) => match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => None,
            },
        }
    }

    fn handle(&mut self, event: Option<Ev>) {
        let now = Instant::now();
        if self.escape_deadline.is_some_and(|due| due <= now) {
            self.escape_deadline = None;
            if !self.stopping {
                let pending = self.shortcuts.flush_pending();
                self.forward_input(&pending);
            }
        }
        if self.snapshot_deadline.is_some_and(|due| due <= now) {
            self.snapshot_deadline = None;
            if !self.ready {
                self.fail(OrcError::new("The runtime did not send a terminal snapshot."));
            }
        }
        let Some(event) = event else { return };
        match event {
            Ev::Term(TermEvent::Input(bytes)) => {
                if self.stopping {
                    return;
                }
                self.escape_deadline = None;
                let (bytes, exit) = self.shortcuts.append(&bytes);
                if let Some(exit) = exit {
                    return self.stop(exit);
                }
                self.forward_input(&bytes);
                if self.shortcuts.has_pending() {
                    // A lone Escape must still reach applications that use it to cancel.
                    self.escape_deadline = Some(Instant::now() + Duration::from_millis(150));
                }
            }
            Ev::Term(TermEvent::InputEnd) => self.stop(AttachExit::Detached),
            Ev::Term(TermEvent::Signal(number)) => {
                if number == libc::SIGWINCH {
                    self.resize();
                    self.report_view();
                } else {
                    self.stop(AttachExit::Detached);
                }
            }
            Ev::Connected(generation, result) if generation == self.generation => match result {
                Ok((connection, capabilities)) => {
                    if self.stopping || self.disconnected {
                        connection.close();
                        return;
                    }
                    self.reporting_view = self.reports_view && capabilities.iter().any(|c| c == "orc.viewport-ownership.v1");
                    if let Err(error) = connection.subscribe("terminal.multiplex", json!({}), "orc-stream") {
                        connection.close();
                        return self.disconnect(Some(error));
                    }
                    self.start_input(&connection);
                    self.connection = Some(connection);
                    self.snapshot_deadline = Some(Instant::now() + Duration::from_secs(15));
                    self.connected_once = true;
                }
                Err((error, ended)) => {
                    if ended {
                        self.ended = true;
                    }
                    self.disconnect(Some(error));
                }
            },
            Ev::Ws(generation, event) if generation == self.generation && !self.stopping => match event {
                Event::Stream(id, response) => self.stream_event(&id, response),
                Event::Binary(data) => {
                    if let Err(error) = self.receive(&data) {
                        self.fail(error);
                    }
                }
                Event::Closed(reason) => {
                    if !self.disconnected {
                        self.disconnect(reason.map(OrcError::new));
                    }
                }
            },
            Ev::InputNote(generation, text) if generation == self.generation => self.note(&text),
            Ev::InputFailed(generation, message) if generation == self.generation && !self.stopping => {
                self.note(&format!("Input delivery uncertain; it was not retried. {message}"));
                self.disconnect(Some(OrcError::new(message)));
            }
            _ => {}
        }
    }

    /// Connects on a thread of its own, so that input and signals are handled meanwhile.
    fn start_connecting(&mut self) {
        self.generation += 1;
        let generation = self.generation;
        let events = self.events.clone();
        let pairing = self.pairing.clone();
        let relay = self.relay.clone();
        let handle = self.terminal.handle.clone();
        let incarnation = self.terminal.incarnation_id.clone();
        std::thread::spawn(move || {
            let sink = events.clone();
            let result = (|| {
                let endpoint = local_endpoint(&runtime::ensure_running().map_err(|e| (e, false))?).map_err(|e| (e, false))?;
                let connection = Connection::open(&endpoint, &pairing, move |event| {
                    let _ = sink.send(Ev::Ws(generation, event));
                })
                .map_err(|error| match error.code.as_deref() {
                    Some("unauthorized") => {
                        (OrcError::new("The runtime rejected this connection. Remove connection.json from Orc's configuration directory so Orc requests new access."), false)
                    }
                    _ => (error, false),
                })?;
                let checked = (|| {
                    let status = connection.request("status.get", json!({}), 15).map_err(|e| (e, false))?;
                    let capabilities: Vec<String> = status
                        .get("capabilities")
                        .or_else(|| status.pointer("/runtime/capabilities"))
                        .and_then(Value::as_array)
                        .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default();
                    if !capabilities.iter().any(|c| c == "terminal.binary-stream.v1") || !capabilities.iter().any(|c| c == "terminal.multiplex.v1") {
                        return Err((OrcError::new("The runtime does not advertise terminal streaming with scrollback support."), false));
                    }
                    Ok(capabilities)
                })()
                .map_err(|e: (OrcError, bool)| e);
                let capabilities = match checked {
                    Ok(capabilities) => capabilities,
                    Err(error) => {
                        connection.close();
                        return Err(error);
                    }
                };
                // Reconnecting to a replaced process must require another explicit attach.
                let current = match &relay {
                    // `host.call` is the owner's, on the local socket only.
                    Some(relay) => runtime::call("host.call", json!({ "host": relay, "method": "terminal.list", "params": { "limit": 10000 } }), 90),
                    None => connection.request("terminal.list", json!({ "limit": 10000 }), 15),
                }
                .map_err(|e| (e, false));
                let current = match current {
                    Ok(current) => sessions::listing(&current),
                    Err(error) => {
                        connection.close();
                        return Err(error);
                    }
                };
                let live = current.terminals.iter().find(|s| s.handle == handle);
                let same = live.is_some_and(|live| live.connected && (incarnation.is_none() || incarnation == live.incarnation_id));
                if !same {
                    connection.close();
                    return Err((OrcError::new("The original terminal exited or was replaced. Run `orc list` to choose a session."), true));
                }
                Ok((connection, capabilities))
            })();
            let _ = events.send(Ev::Connected(generation, result));
        });
    }

    /// Sends typed input in order on a thread of its own for the connection.
    fn start_input(&mut self, connection: &Arc<Connection>) {
        let (sender, receiver) = mpsc::channel::<String>();
        let active = Arc::new(AtomicBool::new(true));
        self.input = Some((sender, active.clone()));
        let connection = connection.clone();
        let events = self.events.clone();
        let generation = self.generation;
        let queued = self.queued.clone();
        let handle = self.target();
        let client = json!({ "id": self.client_id, "type": "desktop" });
        std::thread::spawn(move || {
            for text in receiver {
                queued.fetch_sub(text.len(), Ordering::SeqCst);
                if !active.load(Ordering::SeqCst) {
                    continue;
                }
                let params = json!({ "terminal": handle, "text": text, "enter": false, "client": client, "viewport": term::viewport(), "claimViewport": true });
                match connection.request("terminal.send", params, 15) {
                    Ok(result) => {
                        let send = result.get("send").unwrap_or(&result);
                        if send.get("accepted").and_then(Value::as_bool) == Some(false) {
                            let _ = events.send(Ev::InputNote(
                                generation,
                                "Input not accepted: another client may control this session. Close the phone’s live terminal, then retry.".into(),
                            ));
                        }
                    }
                    Err(error) => {
                        if active.swap(false, Ordering::SeqCst) {
                            let _ = events.send(Ev::InputFailed(generation, error.message));
                        }
                    }
                }
            }
        });
    }

    fn forward_input(&mut self, data: &[u8]) {
        if self.read_only || !self.ready || self.stopping {
            return;
        }
        let text = self.decoder.append(data);
        if text.is_empty() {
            return;
        }
        if self.queued.load(Ordering::SeqCst) + text.len() > MAX_INPUT {
            self.note("Input buffer full; detached to avoid losing input silently.");
            return self.stop(AttachExit::Detached);
        }
        if let Some((sender, _)) = &self.input {
            self.queued.fetch_add(text.len(), Ordering::SeqCst);
            let _ = sender.send(text);
        }
    }

    /// Resize alone records the viewer's dimensions; claiming the viewport applies them to the PTY, or with viewport
    /// ownership reports the viewer's size, which the PTY takes while this viewer owns the session.
    fn resize(&mut self) {
        if self.read_only {
            return;
        }
        let (Some(connection), Some(stream)) = (self.connection.clone(), self.stream_id) else { return };
        let frame = Frame::new(opcode::CLAIM_VIEWPORT, stream, term::viewport().to_string().into_bytes());
        if let Err(error) = connection.send_frame(&frame.encode()) {
            self.disconnect(Some(error));
        }
    }

    /// In a terminal of its own, attaching and resizing are the person looking at this viewer.
    fn report_view(&self) {
        if !self.reporting_view || !self.ready {
            return;
        }
        if let Some(connection) = &self.connection {
            let _ = connection.notify(
                "terminal.view",
                json!({ "terminal": self.target(), "client": { "id": self.client_id }, "shown": true, "attention": "strong" }),
            );
        }
    }

    fn stream_event(&mut self, id: &str, response: Value) {
        if id != "orc-stream" {
            return;
        }
        let result = match runtime::result(response) {
            Ok(result) => result,
            Err(error) => return self.fail(error),
        };
        let event = result.get("event").cloned().unwrap_or(result);
        match event.get("type").and_then(Value::as_str) {
            Some("ready") => {
                let Some(connection) = self.connection.clone() else { return };
                if self.stream_id.is_some() {
                    return;
                }
                self.stream_id = Some(1);
                let mut capabilities = json!({ "desktopViewportClaims": 1, "writeUnavailable": 1, "programStatus": 1 });
                if self.viewport_ownership {
                    capabilities["viewportOwnership"] = json!(1);
                }
                let payload = json!({
                    "streamId": 1, "terminal": self.target(), "client": { "id": self.client_id, "type": "desktop" },
                    "viewport": term::viewport(), "capabilities": capabilities,
                });
                if let Err(error) = connection.send_frame(&Frame::new(opcode::SUBSCRIBE, 0, payload.to_string().into_bytes()).encode()) {
                    self.fail(error);
                }
            }
            Some("subscribed") => {
                if let Some(id) = event.get("streamId").and_then(Value::as_u64) {
                    self.stream_id = Some(id as u32);
                }
            }
            Some("end") => {
                self.ended = true;
                self.disconnect(None);
            }
            _ => {}
        }
    }

    fn receive(&mut self, data: &[u8]) -> Result<()> {
        let frame = Frame::decode(data)?;
        if self.stream_id.is_some_and(|id| id != frame.stream) {
            return Err(OrcError::new("Mismatched terminal stream."));
        }
        self.stream_id = Some(frame.stream);
        match frame.opcode {
            opcode::OUTPUT => self.write_output(&frame.payload)?,
            opcode::OUTPUT_SPAN => {
                let span: Value = serde_json::from_slice(&frame.payload)?;
                let text = span.get("data").and_then(Value::as_str).ok_or_else(|| OrcError::new("Invalid terminal output span."))?;
                self.write_output(text.as_bytes())?;
            }
            opcode::SNAPSHOT_START => {
                self.collecting_snapshot = true;
                self.snapshot.clear();
                self.replaying_scrollback_snapshot = self.scrollback_snapshot_pending;
                self.scrollback_snapshot_pending = false;
                let metadata: Value = serde_json::from_slice(&frame.payload)?;
                self.snapshot_unavailable = metadata.get("unavailable").is_some();
                self.snapshot_keyboard_flags = metadata.get("kittyKeyboardFlags").and_then(Value::as_i64).filter(|f| (0..=31).contains(f));
            }
            opcode::SNAPSHOT_CHUNK => {
                if !self.collecting_snapshot || self.snapshot.len() + frame.payload.len() > 8 << 20 {
                    return Err(OrcError::new("Invalid or oversized terminal snapshot."));
                }
                self.snapshot.extend_from_slice(&frame.payload);
            }
            opcode::SNAPSHOT_END => {
                if !self.collecting_snapshot {
                    return Err(OrcError::new("Unexpected snapshot end."));
                }
                if self.snapshot_unavailable {
                    self.snapshot.clear();
                    self.collecting_snapshot = false;
                    self.note("The runtime could not provide retained scrollback; keeping the live screen.");
                    return Ok(());
                }
                // A fresh snapshot may follow an alternate-screen application that exited during a disconnect. Its
                // replay selects the screen.
                term::output("\x1b[?2026h\x1b[?1049l\x1b[0m\x1b[2J\x1b[H");
                let snapshot = std::mem::take(&mut self.snapshot);
                self.write_output(&snapshot)?;
                // Scrollback replay is historical: its keyboard metadata can be zero even while the live agent is
                // still in Kitty mode. Keep the current mode rather than letting history turn Shift+Enter into Enter.
                if !self.replaying_scrollback_snapshot || self.active_keyboard_flags.is_none() {
                    self.active_keyboard_flags = self.snapshot_keyboard_flags;
                }
                if let Some(flags) = self.active_keyboard_flags {
                    term::output(&format!("\x1b[={flags}u"));
                }
                term::output("\x1b[?2026l");
                self.collecting_snapshot = false;
                self.ready = true;
                self.attempts = 0;
                self.snapshot_deadline = None;
                let attaching = !self.reported_attach;
                self.reported_attach = true;
                self.resize();
                if attaching {
                    self.report_view();
                }
                if !self.requested_scrollback {
                    if let (Some(connection), Some(stream)) = (self.connection.clone(), self.stream_id) {
                        self.requested_scrollback = true;
                        self.scrollback_snapshot_pending = true;
                        // Desktop subscriptions initially contain only the viewport. An untagged request replaces it
                        // with history and lets the runtime discard buffered live output the snapshot covers.
                        connection.send_frame(&Frame::new(opcode::SNAPSHOT_REQUEST, stream, br#"{"scrollbackRows":5000}"#.to_vec()).encode())?;
                    }
                }
            }
            opcode::RESIZED | opcode::METADATA => {}
            opcode::ERROR => {
                let error = serde_json::from_slice::<Value>(&frame.payload).unwrap_or(Value::Null);
                let text = |key: &str| error.get(key).and_then(Value::as_str).map(str::to_string);
                return Err(OrcError {
                    message: match text("message") {
                        Some(reason) => format!("The runtime reported a terminal stream error: {reason}."),
                        None => "The runtime reported a terminal stream error.".into(),
                    },
                    code: text("code"),
                });
            }
            opcode::INPUT_REFUSED => self.note("The runtime refused terminal input."),
            opcode::PROGRAM_STATUS => {
                let status: Value = serde_json::from_slice(&frame.payload)?;
                let records = status.get("records").and_then(Value::as_array).ok_or_else(|| OrcError::new("Invalid program status."))?;
                self.pending_status = Some(records.clone());
                self.report_status()?;
            }
            other => return Err(OrcError::new(format!("Unsupported terminal opcode {other}; detach and update Orc."))),
        }
        Ok(())
    }

    /// Writes the session's output, without its own program-status sequences, then any status waiting for a point
    /// between sequences.
    fn write_output(&mut self, data: &[u8]) -> Result<()> {
        let filtered = self.output_filter.filter(data);
        util::write_all(1, &filtered)?;
        self.report_status()
    }

    /// Reports the session's program status (OSC 7501) to this terminal, which shows it as the attach's own.
    fn report_status(&mut self) -> Result<()> {
        if !self.output_filter.at_boundary() {
            return Ok(());
        }
        let Some(records) = self.pending_status.take() else { return Ok(()) };
        util::write_all(1, self.status_reporter.update(&records).as_bytes())?;
        Ok(())
    }

    fn fail(&mut self, error: OrcError) {
        self.disconnect(Some(error));
        self.close_connection();
    }

    fn disconnect(&mut self, error: Option<OrcError>) {
        self.failure = error;
        self.ready = false;
        self.disconnected = true;
    }

    fn close_connection(&mut self) {
        if let Some((_, active)) = self.input.take() {
            active.store(false, Ordering::SeqCst);
        }
        if let Some(connection) = self.connection.take() {
            connection.close();
        }
        self.snapshot_deadline = None;
    }

    fn stop(&mut self, reason: AttachExit) {
        if self.stopping {
            return;
        }
        self.exit_reason = reason;
        self.stopping = true;
        self.escape_deadline = None;
        self.close_connection();
        self.disconnect(None);
    }

    fn note(&self, text: &str) {
        let _ = util::write_all(2, format!("\r\n[orc] {text}\r\n").as_bytes());
    }
}

/// The runtime's WebSocket on this computer: the key pins the host, and the metadata follows its listening port.
pub fn local_endpoint(metadata: &runtime::Metadata) -> Result<String> {
    let endpoint = metadata.endpoint("websocket")?;
    let url = crate::url::Url::parse(&endpoint).ok_or_else(|| OrcError::new("Invalid local runtime WebSocket endpoint."))?;
    if ["0.0.0.0", "::"].contains(&url.host.as_str()) {
        return Ok(format!("{}://127.0.0.1:{}{}", url.scheme, url.port.unwrap_or(80), url.path));
    }
    Ok(endpoint)
}
