//! Single-instance gate.
//!
//! A second `sayline` launch must not become a second process: two instances
//! would register two tray icons, and only one of them would own the global
//! hotkey. The gate combines an advisory `flock` on a runtime lock file with a
//! Unix socket. The first instance owns the lock and listens on the socket; a
//! later launch connects, sends `show`, and exits so the running instance pops
//! its window instead.

use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

const WAKE_MESSAGE: &[u8] = b"show";

fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(format!("/tmp/sayline-{}", unsafe { libc::getuid() })),
    }
}

fn socket_path() -> PathBuf {
    runtime_dir().join("sayline.sock")
}

/// Shown to the user when a stale lock cannot be cleared automatically.
pub fn socket_path_hint() -> String {
    socket_path().display().to_string()
}

fn lock_path() -> PathBuf {
    runtime_dir().join("sayline.lock")
}

/// Held for the whole process lifetime by the primary instance. Dropping it
/// releases the advisory lock, which is why the field is read only on drop.
pub struct PrimaryLock {
    _file: std::fs::File,
}

pub enum Instance {
    /// This process owns the lock; it should serve wake requests.
    Primary(PrimaryLock),
    /// Another instance answered and was asked to show its window.
    AlreadyRunning,
    /// The lock is held but nobody answered. Starting a second process here
    /// would duplicate the tray icon and split the hotkey, so the caller exits.
    Unreachable,
}

pub fn acquire() -> Instance {
    let dir = runtime_dir();
    if let Err(error) = std::fs::create_dir_all(&dir) {
        tracing::warn!("single-instance runtime dir unavailable: {error}");
        return Instance::Unreachable;
    }

    let file = match open_lock(&lock_path()) {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!("single-instance lock unavailable: {error}");
            return Instance::Unreachable;
        }
    };

    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // A socket left behind by a crashed instance must not shadow ours.
        let _ = std::fs::remove_file(socket_path());
        return Instance::Primary(PrimaryLock { _file: file });
    }

    if wake_existing() {
        Instance::AlreadyRunning
    } else {
        Instance::Unreachable
    }
}

fn open_lock(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

fn wake_existing() -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path()) else {
        return false;
    };
    if stream.write_all(WAKE_MESSAGE).is_err() {
        return false;
    }
    let mut answer = [0u8; 2];
    matches!(stream.read(&mut answer), Ok(n) if n > 0)
}

/// Listens for wake requests and runs `on_wake` on the listener thread. The
/// callback is expected to marshal window work onto the main thread itself.
pub fn serve<F>(on_wake: F)
where
    F: Fn() + Send + 'static,
{
    let path = socket_path();
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            tracing::warn!("single-instance socket bind failed: {error}");
            return;
        }
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(mut stream) => {
                    let mut buffer = [0u8; 8];
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if &buffer[..read] == WAKE_MESSAGE {
                        let _ = stream.write_all(b"ok");
                        on_wake();
                    }
                }
                Err(error) => {
                    tracing::warn!("single-instance accept failed: {error}");
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_and_lock_live_in_the_same_dir() {
        assert_eq!(socket_path().parent(), lock_path().parent());
        assert_ne!(socket_path(), lock_path());
    }
}
