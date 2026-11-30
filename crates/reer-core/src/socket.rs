use std::env;
use std::path::PathBuf;

/// Resolves the default Unix socket path shared by the daemon and the client.
pub fn default_socket_path() -> PathBuf {
    if let Ok(path) = env::var("REER_SOCKET")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }

    if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        return PathBuf::from(runtime_dir).join("reer.sock");
    }

    PathBuf::from("/tmp/reer.sock")
}
