use std::time::{SystemTime, UNIX_EPOCH};

/// `text` without control characters, which a terminal would act on.
pub fn safe(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// `text` in single quotes for a POSIX shell.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

pub fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

/// "5 minutes ago", "in 2 hours", "now", for a time in Unix milliseconds.
pub fn relative(milliseconds: f64) -> String {
    let seconds = (milliseconds - now_ms()) / 1000.0;
    let ago = seconds < 0.0;
    let span = seconds.abs();
    let (count, unit) = if span < 60.0 {
        return "now".into();
    } else if span < 3600.0 {
        ((span / 60.0) as u64, "minute")
    } else if span < 86_400.0 {
        ((span / 3600.0) as u64, "hour")
    } else if span < 7.0 * 86_400.0 {
        ((span / 86_400.0) as u64, "day")
    } else if span < 30.0 * 86_400.0 {
        ((span / (7.0 * 86_400.0)) as u64, "week")
    } else if span < 365.0 * 86_400.0 {
        ((span / (30.0 * 86_400.0)) as u64, "month")
    } else {
        ((span / (365.0 * 86_400.0)) as u64, "year")
    };
    let plural = if count == 1 { "" } else { "s" };
    if ago { format!("{count} {unit}{plural} ago") } else { format!("in {count} {unit}{plural}") }
}

pub fn isatty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

/// The terminal's size on `fd` as (columns, rows), when it is one.
pub fn terminal_size(fd: i32) -> Option<(u16, u16)> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0 && size.ws_row > 0 {
        Some((size.ws_col, size.ws_row))
    } else {
        None
    }
}

/// 128 random bits as a lowercase UUID.
pub fn uuid() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::getrandom(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

/// Writes all of `data` to `fd`, retrying interrupted writes.
pub fn write_all(fd: i32, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let written = unsafe { libc::write(fd, data.as_ptr() as *const _, data.len()) };
        if written < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted { continue }
            if error.kind() == std::io::ErrorKind::WouldBlock {
                let mut poll = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                unsafe { libc::poll(&mut poll, 1, 1000) };
                continue;
            }
            return Err(error);
        }
        data = &data[written as usize..];
    }
    Ok(())
}

/// "just now", "5m ago", "3h ago", "2d ago", for a time in Unix milliseconds.
pub fn short_age(milliseconds: f64) -> String {
    let seconds = ((now_ms() - milliseconds) / 1000.0).max(0.0) as u64;
    match seconds {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=86_399 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

/// The name of the user running this command.
pub fn user_name() -> String {
    if let Ok(name) = std::env::var("USER") {
        if !name.is_empty() {
            return name;
        }
    }
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if !entry.is_null() && !(*entry).pw_name.is_null() {
            return std::ffi::CStr::from_ptr((*entry).pw_name).to_string_lossy().into_owned();
        }
    }
    "orc".into()
}

/// This computer's host name.
pub fn host_name() -> Option<String> {
    let mut buffer = [0u8; 256];
    if unsafe { libc::gethostname(buffer.as_mut_ptr() as *mut libc::c_char, buffer.len()) } != 0 {
        return None;
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    let name = String::from_utf8_lossy(&buffer[..end]).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// A time in Unix milliseconds as local time, in `strftime` format.
pub fn local_time(milliseconds: f64, format: &str) -> String {
    let seconds = (milliseconds / 1000.0) as _;
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&seconds, &mut parts) }.is_null() {
        return String::new();
    }
    let format = std::ffi::CString::new(format).unwrap_or_default();
    let mut buffer = [0u8; 128];
    let length = unsafe { libc::strftime(buffer.as_mut_ptr() as *mut libc::c_char, buffer.len(), format.as_ptr(), &parts) };
    String::from_utf8_lossy(&buffer[..length]).into_owned()
}
