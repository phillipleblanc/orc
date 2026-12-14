use std::fmt;

/// A failure to report to the person running `orc`, as one line.
#[derive(Debug)]
pub struct OrcError {
    pub message: String,
    /// The runtime's error code, when the runtime refused a request.
    pub code: Option<String>,
}

impl OrcError {
    pub fn new(message: impl Into<String>) -> Self {
        OrcError { message: message.into(), code: None }
    }
    pub fn coded(code: impl Into<String>, message: impl Into<String>) -> Self {
        OrcError { message: message.into(), code: Some(code.into()) }
    }
}

impl fmt::Display for OrcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<std::io::Error> for OrcError {
    fn from(error: std::io::Error) -> Self {
        OrcError::new(error.to_string())
    }
}

impl From<serde_json::Error> for OrcError {
    fn from(error: serde_json::Error) -> Self {
        OrcError::new(format!("Invalid JSON: {error}"))
    }
}

pub type Result<T> = std::result::Result<T, OrcError>;

/// Returns early with an `OrcError` built like `format!`.
#[macro_export]
macro_rules! fail {
    ($($arg:tt)*) => { return Err($crate::error::OrcError::new(format!($($arg)*))) };
}
