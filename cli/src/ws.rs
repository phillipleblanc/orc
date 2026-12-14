//! An encrypted WebSocket connection to a runtime (Orca E2EE v1): JSON requests and their responses, the events of
//! streaming requests, and binary terminal frames.

use crate::crypto::Channel;
use crate::error::{OrcError, Result};
use crate::fail;
use crate::pairing::Pairing;
use crate::url::Url;
use crate::util;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const MAX_MESSAGE: usize = 64 << 20;

/// What a connection receives that is not the response to one of its requests.
pub enum Event {
    /// A message of a streaming request, or a response nobody waits for, by its request id.
    Stream(String, Value),
    /// A decrypted binary frame.
    Binary(Vec<u8>),
    /// The connection ended, with why when it failed.
    Closed(Option<String>),
}

pub struct Connection {
    crypto: Channel,
    device_token: String,
    outgoing: Mutex<VecDeque<Message>>,
    pending: Mutex<HashMap<String, mpsc::Sender<Result<Value>>>>,
    closed: AtomicBool,
    wake: (i32, i32),
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.wake.0);
            libc::close(self.wake.1);
        }
    }
}

impl Connection {
    /// Connects to `endpoint`, pinning the pairing's key, and authenticates with its device token. Everything the
    /// connection receives other than responses goes to `sink`.
    pub fn open(endpoint: &str, pairing: &Pairing, sink: impl Fn(Event) + Send + 'static) -> Result<Arc<Connection>> {
        let url = Url::parse(endpoint).ok_or_else(|| OrcError::new("Invalid runtime WebSocket endpoint."))?;
        if url.scheme != "ws" {
            fail!("Orc connects to runtimes over ws:// only.");
        }
        let crypto = Channel::new(&pairing.public_key())?;
        let address = url
            .socket_address()
            .to_socket_addrs()
            .map_err(|error| OrcError::new(format!("Cannot resolve {}: {error}", url.host)))?
            .next()
            .ok_or_else(|| OrcError::new(format!("Cannot resolve {}.", url.host)))?;
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(12))
            .map_err(|error| OrcError::new(format!("Cannot reach the runtime at {}: {error}", url.socket_address())))?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(Duration::from_secs(12)))?;
        stream.set_write_timeout(Some(Duration::from_secs(12)))?;
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(MAX_MESSAGE);
        config.max_frame_size = Some(MAX_MESSAGE);
        let (mut socket, _) = tungstenite::client::client_with_config(endpoint, stream, Some(config))
            .map_err(|error| OrcError::new(format!("The runtime refused the WebSocket connection: {error}")))?;

        let hello = json!({ "type": "e2ee_hello", "publicKeyB64": B64.encode(crypto.public_key) });
        socket.send(Message::text(hello.to_string())).map_err(closed)?;
        let ready = match socket.read().map_err(closed)? {
            Message::Text(text) => serde_json::from_str::<Value>(&text).ok(),
            _ => None,
        };
        if ready.as_ref().and_then(|v| v.get("type")).and_then(Value::as_str) != Some("e2ee_ready") {
            fail!("The runtime rejected the encryption handshake.");
        }
        let auth = json!({ "type": "e2ee_auth", "deviceToken": pairing.device_token });
        socket.send(Message::text(B64.encode(crypto.seal(auth.to_string().as_bytes())?))).map_err(closed)?;
        let authenticated = match socket.read().map_err(closed)? {
            Message::Text(text) => B64.decode(text.as_bytes()).ok().and_then(|data| crypto.open(&data).ok()).and_then(|data| serde_json::from_slice::<Value>(&data).ok()),
            _ => None,
        };
        if authenticated.as_ref().and_then(|v| v.get("type")).and_then(Value::as_str) != Some("e2ee_authenticated") {
            return Err(OrcError::coded("unauthorized", "The runtime rejected this connection."));
        }

        let mut pipe = [0i32; 2];
        if unsafe { libc::pipe(pipe.as_mut_ptr()) } != 0 {
            fail!("Cannot create a pipe.");
        }
        for fd in pipe {
            unsafe {
                libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        socket.get_ref().set_nonblocking(true)?;
        let connection = Arc::new(Connection {
            crypto,
            device_token: pairing.device_token.clone(),
            outgoing: Mutex::new(VecDeque::new()),
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            wake: (pipe[0], pipe[1]),
        });
        let running = connection.clone();
        std::thread::spawn(move || {
            let reason = running.serve(&mut socket, &sink);
            running.finish(reason.clone());
            let _ = socket.close(None);
            let _ = socket.flush();
            sink(Event::Closed(reason));
        });
        Ok(connection)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Ends the connection; its waiting requests fail and its sink gets `Closed`.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.wake();
        }
    }

    fn wake(&self) {
        unsafe { libc::write(self.wake.1, [1u8].as_ptr() as *const _, 1) };
    }

    fn queue(&self, message: Message) -> Result<()> {
        if self.is_closed() {
            fail!("Runtime connection is closed.");
        }
        self.outgoing.lock().unwrap().push_back(message);
        self.wake();
        Ok(())
    }

    fn send_json(&self, value: &Value) -> Result<()> {
        self.queue(Message::text(B64.encode(self.crypto.seal(value.to_string().as_bytes())?)))
    }

    /// Sends a binary frame.
    pub fn send_frame(&self, frame: &[u8]) -> Result<()> {
        self.queue(Message::binary(self.crypto.seal(frame)?))
    }

    /// Starts a streaming request; its messages arrive as `Event::Stream` with `id`.
    pub fn subscribe(&self, method: &str, params: Value, id: &str) -> Result<()> {
        self.send_json(&json!({ "id": id, "method": method, "params": params, "deviceToken": self.device_token }))
    }

    /// Sends a request whose response nobody waits for.
    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.subscribe(method, params, &format!("ignored-{}", util::uuid()))
    }

    pub fn request(&self, method: &str, params: Value, timeout: u64) -> Result<Value> {
        let id = util::uuid();
        let (sender, receiver) = mpsc::channel();
        self.pending.lock().unwrap().insert(id.clone(), sender);
        if let Err(error) = self.send_json(&json!({ "id": id, "method": method, "params": params, "deviceToken": self.device_token })) {
            self.pending.lock().unwrap().remove(&id);
            return Err(error);
        }
        match receiver.recv_timeout(Duration::from_secs(timeout)) {
            Ok(result) => result,
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                fail!("Runtime request timed out. Input was not retried.")
            }
        }
    }

    fn finish(&self, reason: Option<String>) {
        self.closed.store(true, Ordering::SeqCst);
        let message = reason.unwrap_or_else(|| "Detached from the runtime.".into());
        for (_, waiting) in self.pending.lock().unwrap().drain() {
            let _ = waiting.send(Err(OrcError::new(message.clone())));
        }
    }

    /// Carries messages both ways until the connection ends; returns why it failed, or None when it was closed.
    fn serve(&self, socket: &mut WebSocket<TcpStream>, sink: &impl Fn(Event)) -> Option<String> {
        let fd = socket.get_ref().as_raw_fd();
        let mut flushing = false;
        loop {
            if self.is_closed() {
                return None;
            }
            let mut fds = [
                libc::pollfd { fd, events: libc::POLLIN | if flushing { libc::POLLOUT } else { 0 }, revents: 0 },
                libc::pollfd { fd: self.wake.0, events: libc::POLLIN, revents: 0 },
            ];
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, 30_000) } < 0 && std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                return Some("The runtime connection failed.".into());
            }
            if fds[1].revents != 0 {
                let mut drain = [0u8; 64];
                while unsafe { libc::read(self.wake.0, drain.as_mut_ptr() as *mut _, drain.len()) } > 0 {}
            }
            if self.is_closed() {
                return None;
            }
            loop {
                let Some(message) = self.outgoing.lock().unwrap().pop_front() else { break };
                match socket.write(message) {
                    Ok(()) => {}
                    Err(tungstenite::Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => return Some(error.to_string()),
                }
            }
            match socket.flush() {
                Ok(()) => flushing = false,
                Err(tungstenite::Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => flushing = true,
                Err(error) => return Some(error.to_string()),
            }
            loop {
                match socket.read() {
                    Ok(Message::Text(text)) => {
                        if let Err(error) = self.receive_text(text.as_str(), sink) {
                            return Some(error.message);
                        }
                    }
                    Ok(Message::Binary(data)) => match self.crypto.open(&data) {
                        Ok(frame) => sink(Event::Binary(frame)),
                        Err(error) => return Some(error.message),
                    },
                    Ok(Message::Close(_)) => return Some("The runtime closed the connection.".into()),
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                        return Some("The runtime closed the connection.".into())
                    }
                    Err(error) => return Some(error.to_string()),
                }
            }
        }
    }

    fn receive_text(&self, text: &str, sink: &impl Fn(Event)) -> Result<()> {
        let data = B64.decode(text.as_bytes()).map_err(|_| OrcError::new("Invalid encrypted response."))?;
        let response: Value = serde_json::from_slice(&self.crypto.open(&data)?)?;
        if response.get("_keepalive").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        let id = response.get("id").and_then(Value::as_str).ok_or_else(|| OrcError::new("Missing runtime response ID."))?.to_string();
        let waiting = self.pending.lock().unwrap().remove(&id);
        match waiting {
            Some(sender) => {
                let _ = sender.send(crate::runtime::result(response));
            }
            None => sink(Event::Stream(id, response)),
        }
        Ok(())
    }
}

fn closed(error: tungstenite::Error) -> OrcError {
    OrcError::new(format!("The runtime connection failed: {error}"))
}
