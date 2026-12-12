//! Per-game OS file lock (`<data>/locks/<game>.lock`), held across one `pull`, `push`,
//! `checkpoint` or `restore` so concurrent entry points (CLI, panel, `wrap`, C interface) never
//! sync the same game at once while different games never wait on each other.
//!
//! Uses `std::fs::File::try_lock` (stable since Rust 1.89): the OS drops the lock when the
//! process exits or is killed, so a crash never leaves a game locked.

use crate::error::{Error, Result};
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
// Targets without 64-bit atomics (armv6k-nintendo-3ds) have no `std::sync::atomic::AtomicU64`.
#[cfg(not(target_has_atomic = "64"))]
use portable_atomic::AtomicU64;
#[cfg(target_has_atomic = "64")]
use std::sync::atomic::AtomicU64;
use std::thread;
use std::time::{Duration, Instant};

/// How long a second sync of the same game waits before answering `Error::Busy`.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(10);

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const DEFAULT_WAIT_SENTINEL: u64 = u64::MAX;

static TEST_WAIT_MS: AtomicU64 = AtomicU64::new(DEFAULT_WAIT_SENTINEL);

/// Tests: override the wait used by `acquire` (`None` restores `DEFAULT_WAIT`).
#[doc(hidden)]
pub fn set_wait_for_tests(wait: Option<Duration>) {
    let value = match wait {
        Some(duration) => u64::try_from(duration.as_millis()).unwrap_or(DEFAULT_WAIT_SENTINEL - 1),
        None => DEFAULT_WAIT_SENTINEL,
    };
    TEST_WAIT_MS.store(value, Ordering::SeqCst);
}

fn configured_wait() -> Duration {
    match TEST_WAIT_MS.load(Ordering::SeqCst) {
        DEFAULT_WAIT_SENTINEL => DEFAULT_WAIT,
        millis => Duration::from_millis(millis),
    }
}

/// An OS-held lock on `<data>/locks/<game>.lock`. Dropping it releases the lock; the OS also
/// drops it if the process dies.
pub struct GameLock {
    _file: File,
}

/// Path of the per-game lock file: `<data>/locks/<game>.lock`.
pub fn path(data_dir: &Path, game: &str) -> PathBuf {
    data_dir.join("locks").join(format!("{game}.lock"))
}

/// Acquire the per-game lock, waiting up to the default timeout (10 seconds, or the test
/// override) before returning `Error::Busy`.
pub fn acquire(data_dir: &Path, game: &str) -> Result<GameLock> {
    acquire_with_wait(data_dir, game, configured_wait())
}

/// Acquire the per-game lock, waiting up to `wait` before returning `Error::Busy`.
pub fn acquire_with_wait(data_dir: &Path, game: &str, wait: Duration) -> Result<GameLock> {
    if game.is_empty() || game.contains(['/', '\\', '\0']) || game == "." || game == ".." {
        return Err(Error::Usage(format!("invalid game id '{game}' for lock")));
    }
    let lock_path = path(data_dir, game);
    let parent = lock_path
        .parent()
        .ok_or_else(|| Error::Io("lock path has no parent folder".into()))?;
    fs::create_dir_all(parent)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(GameLock { _file: file }),
            Err(TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                if elapsed >= wait {
                    return Err(Error::Busy(format!(
                        "another sync is already running for game '{game}'"
                    )));
                }
                thread::sleep(POLL_INTERVAL.min(wait - elapsed));
            }
            Err(TryLockError::Error(error)) => {
                return Err(Error::Io(format!(
                    "cannot lock {}: {error}",
                    lock_path.display()
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Class;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_data_dir(label: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "save-relay-lock-unit-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    #[test]
    fn default_wait_is_ten_seconds_and_busy_is_retryable() {
        assert_eq!(DEFAULT_WAIT, Duration::from_secs(10));
        let dir = temp_data_dir("busy");
        let guard = acquire_with_wait(&dir, "demo", Duration::from_millis(10)).unwrap();
        assert!(path(&dir, "demo").is_file());
        let error = match acquire_with_wait(&dir, "demo", Duration::from_millis(40)) {
            Ok(_) => panic!("expected busy error while lock is held"),
            Err(error) => error,
        };
        assert_eq!(error.code(), "busy");
        assert_eq!(error.class(), Class::Retryable);
        drop(guard);
        let _reacquired = acquire_with_wait(&dir, "demo", Duration::from_millis(10)).unwrap();
    }

    #[test]
    fn different_games_do_not_block_each_other() {
        let dir = temp_data_dir("two-games");
        let _one = acquire_with_wait(&dir, "game-one", Duration::from_millis(10)).unwrap();
        let _two = acquire_with_wait(&dir, "game-two", Duration::from_millis(10)).unwrap();
    }
}
