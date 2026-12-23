//! Per-game OS file lock (`<data>/locks/<game>.lock`), held across one `pull`, `push`,
//! `checkpoint` or `restore` so concurrent entry points (CLI, panel, `wrap`, C interface) never
//! sync the same game at once while different games never wait on each other.
//!
//! `wrap` also holds a second file, `<data>/locks/<game>.wrap`, for as long as it runs
//! (`wrap_running`), which a late `answer` takes alone (`no_wrap`), and so does a `pull`, `push` or
//! `restore` while it removes a pending choice it settled (#894).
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
    file: File,
}

impl Drop for GameLock {
    /// Unlock before the file closes. A program another thread is starting holds a copy of the
    /// file handle for a moment (Unix `fork`), and closing ours alone would keep the lock until then.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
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
    check_game(game)?;
    let lock_path = path(data_dir, game);
    let file = open(&lock_path)?;
    let start = Instant::now();
    loop {
        match try_exclusive(&file) {
            Ok(()) => return Ok(GameLock { file }),
            // The 3DS console's standard library has no file locks. It runs one copy of the app,
            // which syncs one game at a time, so there the lock is not needed.
            Err(TryLockError::Error(error))
                if error.kind() == std::io::ErrorKind::Unsupported
                    && crate::local::card_rules_apply() =>
            {
                return Ok(GameLock { file })
            }
            Err(TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                if elapsed >= wait {
                    return Err(Error::Busy(format!(
                        "another sync is already running for game '{game}'"
                    )));
                }
                thread::sleep(POLL_INTERVAL.min(wait - elapsed));
            }
            Err(TryLockError::Error(error)) => return Err(cannot_lock(&lock_path, error)),
        }
    }
}

/// `File::try_lock`, answered on a host under [`crate::local::simulate_card_rules`] as the
/// console's standard library answers it.
fn try_exclusive(file: &File) -> std::result::Result<(), TryLockError> {
    #[cfg(not(target_os = "horizon"))]
    if crate::local::card_rules_apply() {
        return Err(TryLockError::Error(std::io::ErrorKind::Unsupported.into()));
    }
    file.try_lock()
}

/// The lock a `wrap` holds on `<data>/locks/<game>.wrap` from before its pull until after its
/// exit push, so `answer` knows the game may be running. Shared, so two wraps of one game do not
/// wait on each other; it waits for a late answer that is being applied, or a settled choice that
/// is being removed (`no_wrap`). The OS drops it when `wrap` ends, however it ends.
pub fn wrap_running(data_dir: &Path, game: &str) -> Result<GameLock> {
    let lock_path = wrap_path(data_dir, game)?;
    let file = open(&lock_path)?;
    file.lock_shared()
        .map_err(|error| cannot_lock(&lock_path, error))?;
    Ok(GameLock { file })
}

/// The same file held alone, by a late `answer`, by a `pull`, `push` or `restore` that removes the
/// pending choice it settled, or by a `wrap` that lowers a dead waiting flag before it starts: `None`
/// while a `wrap` runs the game (or another of these holds it). While the guard lives no `wrap`
/// of the game gets past `wrap_running`.
pub fn no_wrap(data_dir: &Path, game: &str) -> Result<Option<GameLock>> {
    let lock_path = wrap_path(data_dir, game)?;
    let file = open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(GameLock { file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(cannot_lock(&lock_path, error)),
    }
}

fn wrap_path(data_dir: &Path, game: &str) -> Result<PathBuf> {
    check_game(game)?;
    Ok(data_dir.join("locks").join(format!("{game}.wrap")))
}

fn open(lock_path: &Path) -> Result<File> {
    let parent = lock_path
        .parent()
        .ok_or_else(|| Error::Io("lock path has no parent folder".into()))?;
    fs::create_dir_all(parent)?;
    Ok(File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?)
}

fn cannot_lock(lock_path: &Path, error: std::io::Error) -> Error {
    Error::Io(format!("cannot lock {}: {error}", lock_path.display()))
}

fn check_game(game: &str) -> Result<()> {
    if game.is_empty() || game.contains(['/', '\\', '\0']) || game == "." || game == ".." {
        return Err(Error::Usage(format!("invalid game id '{game}' for lock")));
    }
    Ok(())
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
    fn a_sync_needs_no_file_lock_under_the_cards_rules() {
        let dir = temp_data_dir("card");
        let was = crate::local::simulate_card_rules(true);
        let taken = acquire_with_wait(&dir, "demo", Duration::from_millis(10)).map(drop);
        crate::local::simulate_card_rules(was);
        taken.unwrap();
    }

    #[test]
    fn different_games_do_not_block_each_other() {
        let dir = temp_data_dir("two-games");
        let _one = acquire_with_wait(&dir, "game-one", Duration::from_millis(10)).unwrap();
        let _two = acquire_with_wait(&dir, "game-two", Duration::from_millis(10)).unwrap();
    }

    #[test]
    fn dropping_a_lock_releases_it_while_a_copy_of_its_handle_is_open() {
        let dir = temp_data_dir("handle-copy");
        let guard = no_wrap(&dir, "demo").unwrap().expect("no wrap runs");
        let _copy = guard.file.try_clone().unwrap();
        assert!(no_wrap(&dir, "demo").unwrap().is_none());
        drop(guard);
        assert!(no_wrap(&dir, "demo").unwrap().is_some());
    }
}
