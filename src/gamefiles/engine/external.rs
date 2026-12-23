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
//! `publish_file` (#370) is the same for a caller that has whole files of its own, one at a
//! time, as an iOS background download does.
//!
//! Dropping the value without `publish` (a cancel or a crash) keeps the parts and the session
//! for the next `begin` or `run`, and releases the lock. Nothing here fetches from a service:
//! the bytes are the caller's.

use super::update::{Look, Record, Sig};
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
        let report = self.with_run(|run| {
            let outcome = parts_checked.and_then(|()| run.go(self.manifest.clone()));
            match &outcome {
                Ok(progress) if progress.state == State::Complete => prepared::write(
                    &run.dirs.state,
                    &run.dirs.dest,
                    &run.dirs.dest_id,
                    &self.manifest,
                    started,
                ),
                Ok(_) => {}
                // An entry that is wrong would otherwise fail every later pull the same way.
                Err(_) => prepared::remove(&run.dirs.state),
            }
            let progress = outcome?;
            Ok(Report {
                progress,
                downloaded_files: run.downloaded_files,
                skipped_files: run.skipped_files,
                bytes_fetched: run.bytes_fetched,
            })
        });
        drop(self);
        report
    }

    /// Put one verified part of a first install into the game folder, through the same
    /// no-overwrite step as a `run`: noted in `placed.jsonl` first, never replacing a file.
    fn publish_entry(&self, entry: &Entry) -> Result<()> {
        self.with_run(|run| {
            let (state, dest) = (&run.dirs.state, &run.dirs.dest_id);
            if update::read_record(state, run.app_id, dest).is_none() {
                run.placed = Some(update::open_placed(state, run.app_id, dest)?);
            }
            run.install(entry).map(|_| ())
        })
    }

    /// Run `work` on the engine's own `Run` over these folders, with nothing to fetch from. The
    /// state lock stays with `self`.
    fn with_run<T>(&self, work: impl FnOnce(&mut Run) -> Result<T>) -> Result<T> {
        let clone = |dir: &Dir| {
            dir.try_clone()
                .map_err(|e| Error::Io(format!("cannot open the game folder: {e}")))
        };
        let dirs = Dirs {
            dest: clone(&self.dirs.dest)?,
            state: clone(&self.dirs.state)?,
            parts: clone(&self.dirs.parts)?,
            state_path: self.dirs.state_path.clone(),
            dest_id: self.dirs.dest_id.clone(),
        };
        let source = NoFetch;
        let stop = AtomicBool::new(false);
        let mut sink = |_: &Progress| {};
        work(&mut Run {
            source: &source,
            app_id: &self.app_id,
            dirs,
            options: &self.options,
            place: self.place.clone(),
            stop: &stop,
            observe: &mut sink,
            progress: Progress::new(&self.app_id),
            done_bytes: 0,
            downloaded_files: 0,
            skipped_files: 0,
            bytes_fetched: 0,
            watch: HostWatch::default(),
            placed: None,
        })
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

/// Where `publish_file` left the one file it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FileState {
    /// It is in the game folder.
    Published,
    /// It is verified and kept in the state folder; the call that brings the last file puts it
    /// into the game folder.
    Staged,
}

/// The answer of `publish_file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileOutcome {
    pub path: String,
    pub state: FileState,
    /// Manifest files in the game folder or staged.
    pub files_done: u64,
    pub files_total: u64,
    /// The whole manifest is installed and recorded.
    pub ready: bool,
    /// While not ready: the first manifest file the caller still has to hand over. A changed
    /// file in its place has to go first, or that call is a `destination_conflict`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<String>,
}

/// Verify one file the caller fetched itself (`downloaded`, the entry `path` of `manifest`) and
/// take it into the install (docs/assets.md "One file the app downloaded", #370).
///
/// A first install puts each file into the game folder as it arrives. Over an earlier install
/// a file is only staged, because an update commits as one journal. The call that completes the
/// set runs the engine's normal publication (the run `External::publish` ends with) once, which
/// writes `installed.json` and `ready`. When that run finds another staged file damaged, the
/// damaged part is dropped, this file stays, and the answer names the other one in `missing`.
///
/// `downloaded` is moved (copied across volumes) and is gone when the call answers. When the
/// library already holds the entry, nothing in the install is touched and a `downloaded` that
/// passes the same checks is removed; nothing there at all is fine. On an error the file stays
/// at `downloaded`, unless it already reached the game folder or an update that has begun its
/// commit. A file that fails a check is never moved.
pub fn publish_file(
    manifest: &Manifest,
    path: &str,
    downloaded: &Path,
    dest: &Path,
    state_dir: &Path,
    options: &Options,
) -> Result<FileOutcome> {
    let entry = manifest
        .files
        .iter()
        .find(|e| e.path == path)
        .ok_or_else(|| Error::Usage(format!("the manifest has no file {path}")))?;
    judge_roots(dest, state_dir, &options.layout, &options.protected)?;
    check_manifest_clear_of_saves(dest, &options.protected, manifest)?;
    let mut candidate = Candidate::open(downloaded, entry, dest, state_dir, &options.protected)?;

    // What the library already holds is answered before `begin`, which takes `ready` back.
    if let Some(outcome) = held_already(manifest, entry, dest, state_dir)? {
        consume(candidate)?;
        return Ok(outcome);
    }

    let ext = External::begin(manifest, dest, state_dir, options)?;
    let view = View::read(manifest, dest, state_dir)?;
    view.refuse_other(entry)?;
    let in_dest = view.in_dest(entry);
    let mut moved = false;
    if !in_dest && !view.staged_whole(entry) {
        match &mut candidate {
            Some(candidate) => moved = ext.take(entry, candidate)?,
            // A call that was killed after the move, before the checkpoint.
            // Only a whole part: `verify` would remove a download's resumable one.
            None if ext.whole(entry) => ext.settle(entry)?,
            None => {
                return Err(Error::Io(format!(
                    "there is no file at {}",
                    downloaded.display()
                )))
            }
        }
    }
    let outcome = (|| {
        if !in_dest && view.first_install() {
            ext.publish_entry(entry)?;
        }
        let view = View::read(manifest, dest, state_dir)?;
        if view.progress()?.1.is_some() {
            return view.outcome(entry, false);
        }
        let ran = ext.with_run(|run| run.go(manifest.clone()));
        let view = View::read(manifest, dest, state_dir)?;
        match ran {
            Ok(_) => view.outcome(entry, true),
            // The run dropped another file's damaged part before any commit: this file is
            // good and kept, and the caller hands the other one over again.
            Err(Error::IntegrityFailed(_))
                if matches!(ext.dirs.state.stat(update::JOURNAL), Ok(None))
                    && (view.in_dest(entry) || view.staged(entry))
                    && view.progress()?.1.is_some() =>
            {
                view.outcome(entry, false)
            }
            Err(error) => Err(error),
        }
    })();
    match outcome {
        Ok(outcome) => {
            if !moved {
                consume(candidate)?;
            }
            Ok(outcome)
        }
        Err(error) => {
            if let (true, Some(candidate)) = (moved, &candidate) {
                ext.give_back(entry, candidate);
            }
            Err(error)
        }
    }
}

/// The answer for an entry that is in the game folder or staged and needs no further work.
/// `None` when the call has something to do, or `begin` has to judge the folders. Writes
/// nothing but the lock file of a state folder that exists.
fn held_already(
    manifest: &Manifest,
    entry: &Entry,
    dest: &Path,
    state_dir: &Path,
) -> Result<Option<FileOutcome>> {
    let mut _lock = None;
    if let Some(state) = open_existing(state_dir) {
        if !owned(&state)? {
            return Ok(None);
        }
        _lock = Some(acquire(&state)?);
        // An interrupted update is `begin`'s to finish or undo first.
        let journal = state
            .stat(update::JOURNAL)
            .map_err(|e| io_in("cannot read", update::JOURNAL, e))?;
        if journal.is_some() || read_session(&state).is_some_and(|s| s.app_id != manifest.app_id) {
            return Ok(None);
        }
    }
    let view = View::read(manifest, dest, state_dir)?;
    view.refuse_other(entry)?;
    let in_dest = view.in_dest(entry);
    if !in_dest && !view.staged_whole(entry) {
        return Ok(None);
    }
    if in_dest && view.ready()? {
        return view.outcome(entry, true).map(Some);
    }
    if view.progress()?.1.is_none() {
        return Ok(None);
    }
    view.outcome(entry, false).map(Some)
}

/// What the game folder and the state folder hold of one manifest, read without changing them.
struct View<'a> {
    manifest: &'a Manifest,
    dest: Option<Dir>,
    dest_id: String,
    state: Option<Dir>,
    parts: Option<Dir>,
    /// The complete record of this game and folder.
    record: Option<Record>,
    /// The install a publication would update over.
    earlier: Option<Record>,
    case_insensitive: bool,
}

impl<'a> View<'a> {
    fn read(manifest: &'a Manifest, dest: &Path, state_dir: &Path) -> Result<View<'a>> {
        let dest_id = std::fs::canonicalize(dest)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dest = open_existing(dest);
        let state = open_existing(state_dir);
        let case_insensitive = state.as_ref().is_some_and(update::is_case_insensitive);
        let (mut record, mut earlier) = (None, None);
        if let Some(state) = &state {
            record = update::read_record(state, &manifest.app_id, &dest_id);
            earlier = update::earlier_install(
                state,
                dest.as_ref(),
                &dest_id,
                manifest,
                case_insensitive,
                true,
            )?;
        }
        Ok(View {
            manifest,
            dest,
            dest_id,
            parts: open_parts_readonly(state_dir),
            state,
            record,
            earlier,
            case_insensitive,
        })
    }

    fn first_install(&self) -> bool {
        self.record.is_none() && self.earlier.is_none()
    }

    /// Recorded as this manifest, marked ready, and every file is still there at its size, as
    /// `installed` checks it.
    fn ready(&self) -> Result<bool> {
        let digest = &self.manifest.digest;
        let marked =
            self.record
                .as_ref()
                .is_some_and(|r| r.manifest_sha256 == *digest)
                && self.state.as_ref().and_then(read_session).is_some_and(|s| {
                    s.ready && s.manifest_sha256 == *digest && s.dest == self.dest_id
                });
        if !marked {
            return Ok(false);
        }
        for entry in &self.manifest.files {
            if !self.sized_in_dest(entry)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The game folder has a file of `entry`'s size at its path.
    fn sized_in_dest(&self, entry: &Entry) -> Result<bool> {
        let Some(dest) = &self.dest else {
            return Ok(false);
        };
        Ok(matches!(
            probe(dest, &entry.path)?,
            Found::Entry(meta) if meta.kind == Kind::File && meta.len == entry.size
        ))
    }

    /// The game folder holds exactly `entry`'s bytes.
    fn in_dest(&self, entry: &Entry) -> bool {
        self.dest.as_ref().is_some_and(|dest| {
            update::look(dest, &entry.path).is_ok_and(|found| found == Look::File(Sig::of(entry)))
        })
    }

    /// A part checkpointed as whole, which only a verification writes.
    fn staged(&self, entry: &Entry) -> bool {
        let Some(parts) = &self.parts else {
            return false;
        };
        read_partial(parts, &entry.path)
            .is_some_and(|p| p.matches(entry) && p.durable == entry.size)
            && parts
                .stat(&part_name(&entry.path))
                .ok()
                .flatten()
                .is_some_and(|m| m.kind == Kind::File && m.nlink == 1 && m.len == entry.size)
    }

    /// `staged`, and the part still hashes right: damage after the checkpoint does not count.
    fn staged_whole(&self, entry: &Entry) -> bool {
        self.staged(entry)
            && self.parts.as_ref().is_some_and(|parts| {
                sha256_named(parts, &part_name(&entry.path))
                    .is_ok_and(|(_, hash)| hash == entry.sha256)
            })
    }

    /// How many manifest files a publication can do without a byte from the caller, and the
    /// first one it cannot (`None` when the set is complete). A file in the
    /// game folder counts by its size; it is hashed only when the record says it was another
    /// version, and the publication hashes them all. An empty file needs no bytes.
    fn progress(&self) -> Result<(u64, Option<String>)> {
        let recorded = self
            .earlier
            .as_ref()
            .map(|r| r.lookup(self.case_insensitive));
        let (mut done, mut missing) = (0, None);
        for entry in &self.manifest.files {
            let mut there = entry.size == 0 || self.staged(entry);
            if !there {
                there = self.sized_in_dest(entry)?;
                if let (true, Some(lookup)) = (there, &recorded) {
                    let changed = lookup
                        .get(self.dest.as_ref(), &entry.path)?
                        .is_some_and(|old| old.sig != Sig::of(entry));
                    there = !changed || self.in_dest(entry);
                }
            }
            if there {
                done += 1;
            } else if missing.is_none() {
                missing = Some(entry.path.clone());
            }
        }
        Ok((done, missing))
    }

    /// Refuse, before the caller's file is touched, a file in the way that neither this
    /// manifest nor an earlier install put there.
    fn refuse_other(&self, entry: &Entry) -> Result<()> {
        let Some(dest) = &self.dest else {
            return Ok(());
        };
        let Look::File(here) = update::look(dest, &entry.path)? else {
            return Ok(());
        };
        if here == Sig::of(entry) {
            return Ok(());
        }
        let base = self.earlier.as_ref().or(self.record.as_ref());
        if let Some(base) = base {
            let lookup = base.lookup(self.case_insensitive);
            if lookup
                .get(Some(dest), &entry.path)?
                .is_some_and(|old| old.sig == here)
            {
                return Ok(());
            }
        }
        Err(conflict(&entry.path, "a different file is there"))
    }

    fn outcome(&self, entry: &Entry, ready: bool) -> Result<FileOutcome> {
        let total = self.manifest.files.len() as u64;
        let (files_done, missing) = if ready {
            (total, None)
        } else {
            self.progress()?
        };
        Ok(FileOutcome {
            path: entry.path.clone(),
            state: if self.in_dest(entry) {
                FileState::Published
            } else {
                FileState::Staged
            },
            files_done,
            files_total: total,
            ready,
            missing,
        })
    }
}

/// The caller's file, opened without following a link and checked against its entry.
struct Candidate {
    folder: Dir,
    leaf: String,
    file: Option<File>,
}

impl Candidate {
    /// `None` when nothing is there. Refuses a relative path, a place inside the game folder,
    /// the state folder or a protected folder, anything that is not a plain file of its own,
    /// and then a wrong size or SHA-256.
    fn open(
        path: &Path,
        entry: &Entry,
        dest: &Path,
        state_dir: &Path,
        protected: &[PathBuf],
    ) -> Result<Option<Candidate>> {
        let (Some(parent), Some(leaf), true) = (
            path.parent(),
            path.file_name().and_then(|n| n.to_str()),
            path.is_absolute(),
        ) else {
            return Err(Error::Usage(format!(
                "downloaded_file is not the absolute path of a file: {}",
                path.display()
            )));
        };
        let parent = match std::fs::canonicalize(parent) {
            Ok(parent) => parent,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io("cannot resolve", path, e)),
        };
        let resolved = parent.join(leaf);
        for root in [dest, state_dir]
            .into_iter()
            .chain(protected.iter().map(PathBuf::as_path))
        {
            let root = fsx::resolve_lenient(root).unwrap_or_else(|_| root.to_path_buf());
            if within(&resolved, &root) {
                return Err(Error::DestinationConflict(format!(
                    "the downloaded file may not be in the game folder, the state folder or a save folder ({}); it is left as it is",
                    root.display()
                )));
            }
        }
        let folder = Dir::open(&parent).map_err(|e| io("cannot open", &parent, e))?;
        let plain = || conflict(leaf, "the downloaded file is not a plain file of its own");
        let read = |e| io("cannot read", &resolved, e);
        match folder.stat(leaf).map_err(read)? {
            None => return Ok(None),
            Some(meta) if meta.kind == Kind::File && meta.nlink == 1 => {}
            Some(_) => return Err(plain()),
        }
        let mut file = folder.open_read(leaf).map_err(read)?;
        // Windows counts the names of an open file only.
        if fsx::nlink(&file).map_err(read)? > 1 {
            return Err(plain());
        }
        let len = file.metadata().map_err(read)?.len();
        if len != entry.size {
            return Err(Error::IntegrityFailed(format!(
                "the downloaded file for {} is {len} bytes, the manifest says {}; it is left as it is",
                entry.path, entry.size
            )));
        }
        let never = AtomicBool::new(false);
        let (_, hash) = file
            .try_clone()
            .and_then(|f| sha256_stream(f, &never))
            .map_err(read)?
            .expect("never stopped");
        if hash != entry.sha256 {
            return Err(Error::IntegrityFailed(format!(
                "the downloaded file for {} does not match the manifest's SHA-256; it is left as it is",
                entry.path
            )));
        }
        file.seek(SeekFrom::Start(0)).map_err(read)?;
        Ok(Some(Candidate {
            folder,
            leaf: leaf.to_string(),
            file: Some(file),
        }))
    }
}

/// Remove the caller's file, when it was not moved.
fn consume(candidate: Option<Candidate>) -> Result<()> {
    let Some(mut candidate) = candidate else {
        return Ok(());
    };
    candidate.file = None;
    // Windows may refuse to remove a file with the read-only attribute.
    let _ = candidate.folder.set_read_only(&candidate.leaf, false);
    candidate
        .folder
        .remove(&candidate.leaf)
        .map_err(|e| io_in("cannot remove", &candidate.leaf, e))
}

/// Copy the caller's checked file into a new part; the original stays.
fn copy_into_part(mut from: &File, parts: &Dir, name: &str) -> Result<()> {
    let write = |e| io_in("cannot write", name, e);
    let mut to = parts.create_new(name).map_err(write)?;
    std::io::copy(&mut from, &mut to)
        .and_then(|_| to.sync_all())
        .and_then(|_| parts.sync())
        .map_err(|e| {
            let _ = parts.remove(name);
            write(e)
        })
}

impl External {
    /// Make the checked `candidate` `entry`'s part and verify that part again, since the path
    /// may have changed after the hash. `true` when the file was moved, `false` when it was
    /// copied from another volume and is still at its path. Over a failure the file is back.
    fn take(&self, entry: &Entry, candidate: &mut Candidate) -> Result<bool> {
        let parts = &self.dirs.parts;
        let name = part_name(&entry.path);
        for old in [json_name(&entry.path), name.clone()] {
            parts
                .remove(&old)
                .map_err(|e| io_in("cannot remove", &old, e))?;
        }
        let file = candidate.file.take().expect("taken once");
        let moved = match candidate.folder.publish(&candidate.leaf, parts, &name) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                copy_into_part(&file, parts, &name)?;
                false
            }
            Err(e) => return Err(io_in("cannot take", &candidate.leaf, e)),
        };
        drop(file);
        match self.settle(entry) {
            Ok(()) => Ok(moved),
            Err(error) => {
                if moved {
                    self.give_back(entry, candidate);
                } else {
                    let _ = parts.remove(&name);
                }
                Err(error)
            }
        }
    }

    /// Make the caller's file at `entry`'s part name a part like the engine's own: writable by
    /// its owner, since a publication opens it read-write, with its bytes on disk before the
    /// checkpoint says so, and verified. A failure leaves the part there.
    fn settle(&self, entry: &Entry) -> Result<()> {
        let (parts, name) = (&self.dirs.parts, part_name(&entry.path));
        parts
            .set_read_only(&name, false)
            .and_then(|_| parts.open_rw(&name, false))
            .and_then(|file| file.sync_all())
            .map_err(|e| io_in("cannot write", &name, e))?;
        // `verify` removes a wrong part, so a file that changed is told apart before it.
        if !self.whole(entry) {
            return Err(Error::IntegrityFailed(format!(
                "the downloaded file for {} changed while it was checked; it is left as it is",
                entry.path
            )));
        }
        self.verify(entry)
    }

    /// Whether `entry`'s part is a plain file holding exactly its bytes.
    fn whole(&self, entry: &Entry) -> bool {
        let (parts, name) = (&self.dirs.parts, part_name(&entry.path));
        parts
            .stat(&name)
            .ok()
            .flatten()
            .is_some_and(|m| m.kind == Kind::File && m.nlink == 1 && m.len == entry.size)
            && sha256_named(parts, &name).is_ok_and(|(_, hash)| hash == entry.sha256)
    }

    /// After a failure, move the part back to where the caller's file was. Best effort, never
    /// replacing anything, and not while a journal may need the part.
    fn give_back(&self, entry: &Entry, candidate: &Candidate) {
        if !matches!(self.dirs.state.stat(update::JOURNAL), Ok(None)) {
            return;
        }
        let parts = &self.dirs.parts;
        if parts
            .publish(&part_name(&entry.path), &candidate.folder, &candidate.leaf)
            .is_ok()
        {
            let _ = parts.remove(&json_name(&entry.path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removes the test's folder, also when the test fails.
    struct TempRoot(std::path::PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The route a file on another volume takes; a test cannot count on a second volume.
    #[test]
    fn a_copy_into_a_part_keeps_the_original() {
        let root = std::env::temp_dir().join(format!("save-relay-copy-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        // Dropped after `folder`: Windows does not remove a folder that is still open.
        let _cleanup = TempRoot(root.clone());
        std::fs::write(root.join("from"), b"synthetic").unwrap();
        let folder = Dir::open(&root).unwrap();
        copy_into_part(&folder.open_read("from").unwrap(), &folder, "to").unwrap();
        assert_eq!(std::fs::read(root.join("to")).unwrap(), b"synthetic");
        assert_eq!(std::fs::read(root.join("from")).unwrap(), b"synthetic");
    }
}
