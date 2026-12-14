//! The terminal `orc` runs in: raw mode, and a watcher that delivers its input and signals as events until it stops,
//! so that nothing reads the terminal once the watcher's owner is done with it.

use crate::error::{OrcError, Result};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::JoinHandle;

pub struct RawMode {
    saved: libc::termios,
    active: bool,
}

impl RawMode {
    pub fn enter() -> Result<RawMode> {
        unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut saved) != 0 {
                return Err(OrcError::new("Cannot read terminal settings."));
            }
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return Err(OrcError::new("Cannot enter raw terminal mode."));
            }
            Ok(RawMode { saved, active: true })
        }
    }

    /// Restores the saved settings and discards input nothing read. Returning to canonical mode marks the terminal as
    /// having input to reprocess (PENDIN) until that input is flushed. TCSAFLUSH would wait for the terminal to read
    /// all output first, which never happens once the terminal stops reading.
    pub fn restore(&mut self) {
        if self.active {
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.saved);
                libc::tcflush(0, libc::TCIFLUSH);
            }
            self.active = false;
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        self.restore();
    }
}

pub enum TermEvent {
    Input(Vec<u8>),
    InputEnd,
    Signal(i32),
}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn forward_signal(number: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = number as u8;
        unsafe { libc::write(fd, &byte as *const u8 as *const _, 1) };
    }
}

/// Delivers standard input and `signals` to a sink on a thread of its own, until dropped.
pub struct Watcher {
    stop: i32,
    thread: Option<JoinHandle<()>>,
    previous: Vec<(i32, libc::sigaction)>,
    signal_read: i32,
}

fn pipe() -> (i32, i32) {
    let mut fds = [0i32; 2];
    unsafe {
        libc::pipe(fds.as_mut_ptr());
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
        }
    }
    (fds[0], fds[1])
}

impl Watcher {
    pub fn start(signals: &[i32], input: bool, sink: impl Fn(TermEvent) + Send + 'static) -> Watcher {
        let (stop_read, stop_write) = pipe();
        let (signal_read, signal_write) = pipe();
        SIGNAL_PIPE.store(signal_write, Ordering::SeqCst);
        let mut previous = Vec::new();
        for &number in signals {
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = forward_signal as *const () as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(number, &action, &mut old);
                previous.push((number, old));
            }
        }
        let thread = std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                let mut fds = [
                    libc::pollfd { fd: stop_read, events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: signal_read, events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: if input { 0 } else { -1 }, events: libc::POLLIN, revents: 0 },
                ];
                if unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) } < 0 {
                    continue;
                }
                if fds[0].revents != 0 {
                    break;
                }
                if fds[1].revents != 0 {
                    let mut numbers = [0u8; 16];
                    let count = unsafe { libc::read(signal_read, numbers.as_mut_ptr() as *mut _, numbers.len()) };
                    for &number in numbers.iter().take(count.max(0) as usize) {
                        sink(TermEvent::Signal(number as i32));
                    }
                }
                if fds[2].revents != 0 {
                    let count = unsafe { libc::read(0, buffer.as_mut_ptr() as *mut _, buffer.len()) };
                    if count < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if count <= 0 {
                        sink(TermEvent::InputEnd);
                        // Wait for the owner to stop the watcher.
                        let mut fd = [libc::pollfd { fd: stop_read, events: libc::POLLIN, revents: 0 }];
                        unsafe { libc::poll(fd.as_mut_ptr(), 1, -1) };
                        break;
                    }
                    sink(TermEvent::Input(buffer[..count as usize].to_vec()));
                }
            }
            unsafe { libc::close(stop_read) };
        });
        Watcher { stop: stop_write, thread: Some(thread), previous, signal_read }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        for (number, old) in self.previous.drain(..) {
            unsafe { libc::sigaction(number, &old, std::ptr::null_mut()) };
        }
        let write = SIGNAL_PIPE.swap(-1, Ordering::SeqCst);
        unsafe { libc::write(self.stop, [1u8].as_ptr() as *const _, 1) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        unsafe {
            libc::close(self.stop);
            libc::close(self.signal_read);
            if write >= 0 {
                libc::close(write);
            }
        }
    }
}

/// Writes text to standard output.
pub fn output(text: &str) {
    let _ = crate::util::write_all(1, text.as_bytes());
}

/// The terminal's size as the runtime takes it, from standard output.
pub fn viewport() -> serde_json::Value {
    let (cols, rows) = crate::util::terminal_size(1).unwrap_or((80, 24));
    serde_json::json!({ "cols": (cols as u32).clamp(1, 1000), "rows": (rows as u32).clamp(1, 500) })
}
