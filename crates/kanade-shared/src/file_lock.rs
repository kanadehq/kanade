//! An exclusive, process-wide lock held through an open file.
//!
//! The operating system releases it when the file closes, including when the
//! holding process dies, so a crash never leaves a stale lock behind. Unix
//! uses `flock(LOCK_EX)`; Windows opens the file with no sharing, which makes
//! every other open of it fail until the holder closes it.

use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

/// Take the lock at `path`, creating the file (mode 0600 on Unix) if needed.
/// Waits up to `timeout` for a holder to let go, then fails with
/// [`std::io::ErrorKind::WouldBlock`]. The lock lasts as long as the returned
/// file stays open.
pub fn lock_exclusive(path: &Path, timeout: Duration) -> std::io::Result<File> {
    let deadline = Instant::now() + timeout;
    loop {
        match try_lock(path) {
            Ok(Some(file)) => return Ok(file),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!("{} is held by another process", path.display()),
                ));
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(unix)]
fn try_lock(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    // SAFETY: `file` owns a valid descriptor; closing it releases the lock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(e)
    }
}

#[cfg(windows)]
fn try_lock(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    /// `ERROR_SHARING_VIOLATION`: another handle has the file open.
    const SHARING_VIOLATION: i32 = 32;
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_waits_and_gets_it_once_the_first_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let first = lock_exclusive(&path, Duration::ZERO).unwrap();
        let err = lock_exclusive(&path, Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        drop(first);
        lock_exclusive(&path, Duration::ZERO).unwrap();
    }
}
