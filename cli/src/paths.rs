use std::env;
use std::path::PathBuf;

/// Orc's configuration directory: `ORC_CONFIG_DIR`, or `~/.config/orc`.
pub fn config_dir() -> PathBuf {
    match env::var_os("ORC_CONFIG_DIR") {
        Some(path) => PathBuf::from(path),
        None => home().join(".config/orc"),
    }
}

/// The runtime profile: `ORC_RUNTIME_DIR`, or `runtime` in Orc's configuration directory.
pub fn runtime_dir() -> PathBuf {
    match env::var("ORC_RUNTIME_DIR") {
        Ok(path) if !path.is_empty() => PathBuf::from(path),
        _ => config_dir().join("runtime"),
    }
}

pub fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// `path` with symlinks resolved when it exists, as given otherwise. As in Foundation, which Orc.app resolves paths
/// with, a resolved path under `/private` drops that prefix on macOS when the shorter path exists.
pub fn resolved(path: &std::path::Path) -> PathBuf {
    let Ok(real) = std::fs::canonicalize(path) else { return path.to_path_buf() };
    if cfg!(target_os = "macos") {
        if let Ok(rest) = real.strip_prefix("/private") {
            let short = std::path::Path::new("/").join(rest);
            if short.exists() {
                return short;
            }
        }
    }
    real
}
