//! Files another transport fetched (#483): the home-network hub pull (#433) and, after 1.0, an
//! iOS background download (#370) hand the engine a manifest and a place to write the bytes,
//! and this entry verifies and publishes them through the same engine as a normal `run`
//! (docs/assets.md "Destination, checkpoint and publication" and "Updates over an earlier
//! install").
//!
//! The caller:
//!
//! 1. `begin`s with the manifest, the game folder and the state folder; the state lock is taken
//!    and `session.json` written, and an interrupted update from an earlier attempt is recovered
//!    first, exactly as a `run` does.
//! 2. Asks `part` for each entry's path under `state_dir/parts` and how many bytes are already
//!    there, then writes the missing bytes itself (an empty file is created so a zero-length
//!    entry needs nothing).
//! 3. Calls `verify` per entry: size then SHA-256; a wrong part is removed and reported, never
//!    published.
//! 4. Calls `publish`, which verifies any needed entry not yet verified and then publishes
//!    through the same no-overwrite step, session record, `installed.json` and update journal as
//!    a normal `run`.
//!
//! Dropping the value without `publish` (a cancel or a crash) keeps the parts and the session
//! for the next `begin` or `run`, and releases the lock. Nothing here fetches from a service:
//! the bytes are the caller's.

use super::*;
use std::sync::Mutex;
use std::time::SystemTime;

/// The service name this entry records in `session.json`; it never resumes another service's
/// staging, because a normal `run` resets a session from another service.
const SERVICE: &str = "external";

/// `session.json`'s layout key for this entry, distinct from a service run's.
fn place() -> Place {
    Place::Inline(String::new())
}

/// Where one entry's part is and how many bytes the caller has already written there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartInfo {
    /// The part file under `state_dir/parts` (never inside the game folder).
    pub path: PathBuf,
    /// Its current length: the offset the caller resumes from.
    pub len: u64,
}

/// Files another transport fetched, verified and published by this engine. See the module docs.
pub struct External {
    manifest: Manifest,
    app_id: String,
    dirs: Dirs,
    options: Options,
    place: Place,
    /// The canonical `state_dir/parts` folder, for `PartInfo::path`.
    parts_path: PathBuf,
    /// Entries this value has verified, so `publish` does not hash them again.
    verified: Mutex<HashSet<String>>,
    /// The state lock, released when this value drops (a cancel or a crash).
    _lock: Lock,
}

impl External {
    /// Take the state lock, recover an interrupted update, and write `session.json` for
    /// `manifest`. Refuses a manifest the validator refuses and a state folder that belongs to
    /// another game, with the same errors a `run` gives.
    pub fn begin(
        manifest: &Manifest,
        dest: &Path,
        state_dir: &Path,
        options: &Options,
    ) -> Result<External> {
        let app_id = manifest.app_id.clone();
        // The manifest is parsed, but its fields are public: re-run the validator over its own
        // bytes so a hand-built manifest with a refused path is caught here, as `run` catches it.
        manifest::check_app_id(&app_id)?;
        options.layout.validate()?;
        let mode = match &options.layout {
            Layout::Legacy { root } => manifest::Mode::Legacy { root },
            _ => manifest::Mode::Standard,
        };
        manifest::parse_with(manifest.to_json()?.as_bytes(), &app_id, mode)?;
        check_expectations(manifest, options)?;
        let mut options = options.clone();
        options.chunk = options.chunk.clamp(1, MAX_CHUNK);
        judge_roots(dest, state_dir, &options.layout, &options.protected)?;
        // Recover an interrupted update under its lock before anything else, like `run_report`.
        let mut lock = None;
        let mut unfinished = None;
        match std::fs::canonicalize(state_dir) {
            Ok(canonical) => {
                let state = Dir::open(&canonical).map_err(|e| io("cannot open", &canonical, e))?;
                if !owned(&state)? {
                    return Err(not_owned());
                }
                lock = Some(acquire(&state)?);
                if update::recover(&state, Some(&app_id), &options.crash_at)?
                    == update::Recovery::DestMissing
                {
                    unfinished = Some(state);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io("cannot resolve", state_dir, e)),
        }
        check_manifest_clear_of_saves(dest, &options.protected, manifest)?;
        // Before the game folder is made again, as in `run_report`.
        if let Some(state) = unfinished {
            update::keep_aside(&state, &options.crash_at)?;
        }
        let dirs = prepare(dest, state_dir, &options.layout, &options.protected)?;
        let lock = match lock {
            Some(lock) => lock,
            None => acquire(&dirs.state)?,
        };
        let place = place();
        let layout = place.key();
        if let Some(old) = read_session(&dirs.state) {
            if old.app_id != app_id {
                return Err(Error::DestinationConflict(format!(
                    "this state folder belongs to another game ({})",
                    old.app_id
                )));
            }
        }
        let session = Session {
            version: 1,
            app_id: app_id.clone(),
            service: SERVICE.to_string(),
            layout,
            dest: dirs.dest_id.clone(),
            manifest_sha256: manifest.digest.clone(),
            ready: false,
        };
        write_json(&dirs.state, "session.json", &session)?;
        let state_c =
            std::fs::canonicalize(state_dir).map_err(|e| io("cannot resolve", state_dir, e))?;
        Ok(External {
            manifest: manifest.clone(),
            app_id,
            dirs,
            options,
            place,
            parts_path: state_c.join("parts"),
            verified: Mutex::new(HashSet::new()),
            _lock: lock,
        })
    }

    /// The path of `entry`'s part under `state_dir/parts` and how many bytes are already there.
    /// An empty file is created when the part does not exist, so a zero-length entry needs no
    /// work; the caller writes the missing bytes at `len`.
    pub fn part(&self, entry: &Entry) -> Result<PartInfo> {
        let name = part_name(&entry.path);
        let file = self
            .dirs
            .parts
            .open_rw(&name, true)
            .map_err(|e| io_in("cannot open", &name, e))?;
        let len = file
            .metadata()
            .map_err(|e| io_in("cannot read", &name, e))?
            .len();
        drop(file);
        Ok(PartInfo {
            path: self.parts_path.join(&name),
            len,
        })
    }

    /// Check `entry`'s part by size and then SHA-256. A wrong part is removed and reported as
    /// the engine's integrity failure, so it is never published. A good part is recorded as
    /// complete, so `publish` (and an early `run`) need not fetch it.
    pub fn verify(&self, entry: &Entry) -> Result<()> {
        self.verify_entry(entry)?;
        self.verified.lock().unwrap().insert(entry.path.clone());
        Ok(())
    }

    /// Verify any needed entry not yet verified, then publish exactly as a `run`:
    /// a no-overwrite move per file (an unchanged file is adopted in place), `installed.json`,
    /// `session.json` `ready`, and, over an earlier install, the update journal and commit step.
    ///
    /// Under the same lock, a complete publication writes the prepared-file index (#531) for the
    /// next pull's have-list, and a failed one removes it.
    pub fn publish(self) -> Result<Report> {
        // Taken before the first hash: a file changed after this instant is not indexed.
        let started = SystemTime::now();
        let parts_checked = self.verify_present_parts();
        let External {
            manifest,
            app_id,
            dirs,
            options,
            place,
            _lock,
            ..
        } = self;
        let source = NoFetch;
        let stop = AtomicBool::new(false);
        let mut sink = |_: &Progress| {};
        let mut run = Run {
            source: &source,
            app_id: &app_id,
            dirs,
            options: &options,
            place,
            stop: &stop,
            observe: &mut sink,
            progress: Progress::new(&app_id),
            done_bytes: 0,
            downloaded_files: 0,
            skipped_files: 0,
            bytes_fetched: 0,
            watch: HostWatch::default(),
            placed: None,
        };
        let outcome = parts_checked.and_then(|()| run.go(manifest.clone()));
        match &outcome {
            Ok(progress) if progress.state == State::Complete => prepared::write(
                &run.dirs.state,
                &run.dirs.dest,
                &run.dirs.dest_id,
                &manifest,
                started,
            ),
            Ok(_) => {}
            // An entry that is wrong would otherwise fail every later pull the same way.
            Err(_) => prepared::remove(&run.dirs.state),
        }
        let progress = outcome?;
        let report = Report {
            progress,
            downloaded_files: run.downloaded_files,
            skipped_files: run.skipped_files,
            bytes_fetched: run.bytes_fetched,
        };
        drop(_lock);
        Ok(report)
    }

    /// Verify the part of every entry the destination does not hold and that has one.
    fn verify_present_parts(&self) -> Result<()> {
        for entry in &self.manifest.files {
            if self.satisfied(entry)? {
                continue;
            }
            if self.part_present(&entry.path)? {
                let already = self.verified.lock().unwrap().contains(&entry.path);
                if !already {
                    self.verify_entry(entry)?;
                }
            }
        }
        Ok(())
    }

    /// Whether the destination already holds `entry`'s bytes, so a `run` would adopt it.
    fn satisfied(&self, entry: &Entry) -> Result<bool> {
        match probe(&self.dirs.dest, &entry.path)? {
            Found::Entry(meta) if meta.kind == Kind::File && meta.len == entry.size => Ok(
                existing_parent(&self.dirs.dest, &entry.path).is_some_and(|(parent, leaf)| {
                    sha256_named(&parent, leaf).is_ok_and(|(_, hash)| hash == entry.sha256)
                }),
            ),
            _ => Ok(false),
        }
    }

    /// Whether anything (a part file, a link or a folder) stands at `entry`'s part name.
    fn part_present(&self, path: &str) -> Result<bool> {
        let name = part_name(path);
        self.dirs
            .parts
            .stat(&name)
            .map(|found| found.is_some())
            .map_err(|e| io_in("cannot read", &name, e))
    }

    /// Size then SHA-256 of the part, removing a wrong one and recording a good one as complete.
    fn verify_entry(&self, entry: &Entry) -> Result<()> {
        let part = part_name(&entry.path);
        let read = |e| io_in("cannot read", &part, e);
        let wrong = |why: String| {
            let _ = self.dirs.parts.remove(&part);
            let _ = self.dirs.parts.remove(&json_name(&entry.path));
            Error::IntegrityFailed(why)
        };
        let usable = matches!(
            self.dirs.parts.stat(&part).map_err(read)?,
            Some(Meta {
                kind: Kind::File,
                nlink: 1,
                ..
            })
        );
        if !usable {
            return Err(wrong(format!(
                "{}: the part is missing or is not a plain file",
                entry.path
            )));
        }
        let (len, hash) = sha256_named(&self.dirs.parts, &part).map_err(read)?;
        if len != entry.size {
            return Err(wrong(format!(
                "{} is {len} bytes, the manifest says {}",
                entry.path, entry.size
            )));
        }
        if hash != entry.sha256 {
            return Err(wrong(format!(
                "{} does not match the manifest's size and SHA-256",
                entry.path
            )));
        }
        // A durable checkpoint saying the part is whole, so the publication hashes and moves it
        // without fetching a byte.
        write_json(
            &self.dirs.parts,
            &json_name(&entry.path),
            &Partial {
                durable: entry.size,
                ..Partial::fresh(entry)
            },
        )?;
        Ok(())
    }
}

/// The publication never fetches: the bytes are already in the parts folder.
struct NoFetch;

impl GameSource for NoFetch {
    fn service(&self) -> &'static str {
        SERVICE
    }
    fn read_bounded(&self, path: &str, _max: usize) -> Result<Vec<u8>> {
        Err(Error::NotFound(path.into()))
    }
    fn fetch(&self, path: &str, _start: u64, _len: u64) -> Result<RangeAnswer> {
        Err(Error::IntegrityFailed(format!(
            "{path}: no verified part was written for it"
        )))
    }
}
