//! Updates over an earlier install (docs/assets.md "Updates over an earlier install", #353).
//!
//! The idea comes from ACNH-Universal's `bundle::install` and `recover_install` (MIT, same
//! owner): the player's data is in exactly one place at every moment, the state on disk tells
//! which step a kill interrupted, and the next call finishes or undoes it. The game folder here
//! is the caller's and also holds the player's own paths, so the swap is per file under a
//! durable journal instead of a rename of the whole folder.
//!
//! State folder names added by this module:
//!
//! ```text
//! installed.json   the ownership record: the manifest a complete run installed, every file's
//!                  path, size and SHA-256
//! update.json      the journal of an update being committed (absent otherwise)
//! old/<id>         a replaced or retired file between its move out and the end of the commit
//! ```

use super::*;

pub(super) const RECORD: &str = "installed.json";
pub(super) const JOURNAL: &str = "update.json";
pub(super) const OLD: &str = "old";
/// The record and the journal list every file of a manifest: bounded like one, with room for
/// the JSON around each path.
const LIST_MAX: usize = 4 * MANIFEST_MAX_BYTES;

/// A file's size and SHA-256.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct Sig {
    pub size: u64,
    pub sha256: String,
}

impl Sig {
    pub(super) fn of(entry: &Entry) -> Sig {
        Sig {
            size: entry.size,
            sha256: entry.sha256.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Owned {
    pub path: String,
    #[serde(flatten)]
    pub sig: Sig,
}

/// `installed.json`: what a complete run put in the game folder.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Record {
    version: u32,
    app_id: String,
    /// The canonical game folder, as in `session.json`.
    dest: String,
    pub manifest_sha256: String,
    pub files: Vec<Owned>,
}

impl Record {
    pub(super) fn of(app_id: &str, dest: &str, manifest: &Manifest) -> Record {
        Record {
            version: 1,
            app_id: app_id.to_string(),
            dest: dest.to_string(),
            manifest_sha256: manifest.digest.clone(),
            files: manifest
                .files
                .iter()
                .map(|e| Owned {
                    path: e.path.clone(),
                    sig: Sig::of(e),
                })
                .collect(),
        }
    }

    pub(super) fn by_path(&self) -> HashMap<&str, &Sig> {
        self.files
            .iter()
            .map(|f| (f.path.as_str(), &f.sig))
            .collect()
    }
}

/// The record for this game and this game folder, if a complete run wrote one.
pub(super) fn read_record(state: &Dir, app_id: &str, dest: &str) -> Option<Record> {
    let bytes = state.read_small(RECORD, LIST_MAX).ok()??;
    serde_json::from_slice::<Record>(&bytes)
        .ok()
        .filter(|r| r.version == 1 && r.app_id == app_id && r.dest == dest)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Action {
    Add,
    Replace,
    Retire,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Step {
    pub path: String,
    pub action: Action,
    /// The installed file a replace or retire moves out.
    pub old: Option<Sig>,
    /// The staged file an add or replace moves in.
    pub new: Option<Sig>,
}

/// `update.json`: written, synced, before the first file moves.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Journal {
    pub version: u32,
    pub app_id: String,
    /// The manifest digest of the install being replaced.
    pub from: String,
    /// The record once the commit is done.
    pub to: Record,
    pub steps: Vec<Step>,
}

/// What is at a name, read without following anything.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Look {
    Missing,
    File(Sig),
    /// A folder, a link or a file with a second name: not something an update moves.
    Other,
}

impl Look {
    fn is(&self, sig: &Sig) -> bool {
        matches!(self, Look::File(s) if s == sig)
    }
}

/// What the game folder holds at `rel`, hashed.
pub(super) fn look(dest: &Dir, rel: &str) -> Result<Look> {
    match probe(dest, rel)? {
        Found::Missing => Ok(Look::Missing),
        Found::Blocked => Ok(Look::Other),
        Found::Entry(meta) if meta.kind != Kind::File => Ok(Look::Other),
        Found::Entry(_) => match existing_parent(dest, rel) {
            Some((parent, leaf)) => look_in(&parent, leaf),
            None => Ok(Look::Other),
        },
    }
}

/// What a state folder holds at `name`, hashed. A second name on the inode (the hard-link
/// fallback of a no-replace move) still reads as the file: its bytes are what count here.
fn look_in(dir: &Dir, name: &str) -> Result<Look> {
    match dir.stat(name).map_err(|e| io_in("cannot read", name, e))? {
        None => Ok(Look::Missing),
        Some(meta) if meta.kind != Kind::File => Ok(Look::Other),
        Some(_) => {
            let (size, sha256) =
                sha256_named(dir, name).map_err(|e| io_in("cannot read", name, e))?;
            Ok(Look::File(Sig { size, sha256 }))
        }
    }
}

type Hook = Option<Arc<dyn Fn(Boundary) -> bool + Send + Sync>>;

/// The commit and its recovery, over one game folder and its state folder.
pub(super) struct Swap<'a> {
    pub dest: &'a Dir,
    pub state: &'a Dir,
    pub parts: &'a Dir,
    pub crash_at: &'a Hook,
}

impl Swap<'_> {
    fn boundary(&self, at: Boundary) -> Result<()> {
        match self.crash_at {
            Some(hook) if hook(at) => Err(Error::Io(format!("crash injected at {at:?}"))),
            _ => Ok(()),
        }
    }

    fn old(&self, create: bool) -> Result<Option<Dir>> {
        match self.state.sub(OLD, create) {
            Ok(dir) => {
                if create {
                    self.state
                        .sync()
                        .map_err(|e| io_in("cannot sync", "the state folder", e))?;
                }
                Ok(Some(dir))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_in("cannot open", OLD, e)),
        }
    }

    /// Write the journal, then commit it.
    pub(super) fn commit(&self, journal: &Journal) -> Result<()> {
        write_json(self.state, JOURNAL, journal)?;
        self.boundary(Boundary::JournalWritten)?;
        self.forward(journal)
    }

    /// Whether every file the journal moves in is still at hand: in its part or already at
    /// its path.
    fn can_finish(&self, journal: &Journal) -> Result<bool> {
        for step in journal.steps.iter().filter(|s| s.action != Action::Retire) {
            let new = step.new.as_ref().ok_or_else(|| bad_journal(&step.path))?;
            if !look(self.dest, &step.path)?.is(new)
                && !look_in(self.parts, &part_name(&step.path))?.is(new)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Steps 2 to 5 for whatever is not done yet. Each step reads what is on disk first, so
    /// this is also how a killed commit is finished.
    fn forward(&self, journal: &Journal) -> Result<()> {
        let old = self
            .old(true)?
            .ok_or_else(|| Error::Io("cannot create old".into()))?;
        for step in journal.steps.iter().filter(|s| s.action != Action::Add) {
            self.move_out(&old, step)?;
        }
        for step in journal.steps.iter().filter(|s| s.action != Action::Retire) {
            self.move_in(step)?;
        }
        write_json(self.state, RECORD, &journal.to)?;
        if let Some(session) = read_session(self.state) {
            write_json(
                self.state,
                "session.json",
                &Session {
                    manifest_sha256: journal.to.manifest_sha256.clone(),
                    ready: true,
                    ..session
                },
            )?;
        }
        self.boundary(Boundary::Recorded)?;
        for step in journal.steps.iter().filter(|s| s.action != Action::Add) {
            let id = part_id(&step.path);
            old.remove(&id)
                .map_err(|e| io_in("cannot remove", &id, e))?;
        }
        old.sync().map_err(|e| io_in("cannot sync", OLD, e))?;
        self.boundary(Boundary::OldRemoved)?;
        self.finish_journal()
    }

    /// Move an installed file out to `old/<id>`.
    fn move_out(&self, old: &Dir, step: &Step) -> Result<()> {
        let want = step.old.as_ref().ok_or_else(|| bad_journal(&step.path))?;
        let id = part_id(&step.path);
        let here = look(self.dest, &step.path)?;
        let kept = look_in(old, &id)?;
        let moved_in = step.new.as_ref().is_some_and(|new| here.is(new));
        match (&here, &kept) {
            (Look::File(_), Look::Missing) if here.is(want) => {
                let (parent, leaf) = parent_of(self.dest, &step.path)?;
                parent
                    .publish(leaf, old, &id)
                    .map_err(|e| io_in("cannot move aside", &step.path, e))?;
                self.boundary(Boundary::MovedOut)
            }
            // The hard-link fallback was killed between link and unlink: drop the extra name.
            (Look::File(_), Look::File(_)) if here.is(want) && kept.is(want) => {
                let (parent, leaf) = parent_of(self.dest, &step.path)?;
                parent
                    .remove(leaf)
                    .and_then(|_| parent.sync())
                    .map_err(|e| io_in("cannot remove", &step.path, e))
            }
            // Already out, already replaced, or gone on its own.
            (Look::Missing, _) => Ok(()),
            _ if moved_in => Ok(()),
            _ => Err(conflict(
                &step.path,
                "the update found a different file there than the one it is replacing",
            )),
        }
    }

    /// Move a staged part in to its path.
    fn move_in(&self, step: &Step) -> Result<()> {
        let new = step.new.as_ref().ok_or_else(|| bad_journal(&step.path))?;
        let part = part_name(&step.path);
        let here = look(self.dest, &step.path)?;
        let staged = look_in(self.parts, &part)?;
        let sync = |e| io_in("cannot sync", "the staging folder", e);
        if here.is(new) {
            // Done; a name left by the hard-link fallback goes.
            if staged.is(new) {
                self.parts.remove(&part).map_err(sync)?;
            }
            self.parts.remove(&json_name(&step.path)).map_err(sync)?;
            return self.parts.sync().map_err(sync);
        }
        match (&here, staged.is(new)) {
            (Look::Missing, true) => {
                // The checkpoint goes first, as in `publish`: a part never keeps one once it
                // shares an inode with the installed file.
                self.parts.remove(&json_name(&step.path)).map_err(sync)?;
                self.parts.sync().map_err(sync)?;
                let (parent, leaf) = parent_of(self.dest, &step.path)?;
                match self.parts.publish(&part, &parent, leaf) {
                    Ok(()) => self.boundary(Boundary::MovedIn),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        Err(conflict(&step.path, "a different file appeared meanwhile"))
                    }
                    Err(e) if fsx::is_full(&e) => Err(disk_full("cannot move", &step.path)),
                    Err(e) => Err(io_in("cannot move into place", &step.path, e)),
                }
            }
            (Look::Missing, false) => Err(Error::Io(format!(
                "{}: the staged file is gone; the next run undoes this update and starts it again",
                step.path
            ))),
            _ => Err(conflict(
                &step.path,
                "the update found something else where the new file goes",
            )),
        }
    }

    /// Undo a commit that cannot finish: new files out, old files back.
    fn back(&self, journal: &Journal) -> Result<()> {
        for step in journal.steps.iter().filter(|s| s.action != Action::Retire) {
            let new = step.new.as_ref().ok_or_else(|| bad_journal(&step.path))?;
            if look(self.dest, &step.path)?.is(new) {
                // The manifest's own bytes: the next run fetches them again.
                let (parent, leaf) = parent_of(self.dest, &step.path)?;
                parent
                    .remove(leaf)
                    .and_then(|_| parent.sync())
                    .map_err(|e| io_in("cannot remove", &step.path, e))?;
            }
        }
        if let Some(old) = self.old(false)? {
            for step in journal.steps.iter().filter(|s| s.action != Action::Add) {
                let want = step.old.as_ref().ok_or_else(|| bad_journal(&step.path))?;
                let id = part_id(&step.path);
                let here = look(self.dest, &step.path)?;
                let kept = look_in(&old, &id)?;
                match (&here, &kept) {
                    (Look::Missing, Look::File(_)) if kept.is(want) => {
                        let (parent, leaf) = parent_of(self.dest, &step.path)?;
                        old.publish(&id, &parent, leaf)
                            .map_err(|e| io_in("cannot move back", &step.path, e))?;
                    }
                    (Look::File(_), Look::File(_)) if here.is(want) && kept.is(want) => {
                        old.remove(&id)
                            .and_then(|_| old.sync())
                            .map_err(|e| io_in("cannot remove", &id, e))?;
                    }
                    (_, Look::Missing) => {}
                    _ => {
                        return Err(conflict(
                            &step.path,
                            "undoing the update found something else there; the earlier file is kept in the state folder",
                        ))
                    }
                }
            }
        }
        self.finish_journal()
    }

    /// The journal goes, then the empty `old/` folder.
    fn finish_journal(&self) -> Result<()> {
        let sync = |e| io_in("cannot remove", JOURNAL, e);
        self.state.remove(JOURNAL).map_err(sync)?;
        // Only an empty folder goes; anything else in it is kept.
        let _ = self.state.remove_dir(OLD);
        self.state.sync().map_err(sync)
    }
}

fn bad_journal(path: &str) -> Error {
    Error::DestinationConflict(format!(
        "the update journal has an unreadable step for {path}; nothing is touched"
    ))
}

/// Finish or undo an update a kill interrupted. Runs before anything else in a run and in a
/// cleanup; `app_id` is the run's (a cleanup has none). Nothing to do without a journal.
pub(super) fn recover(state: &Dir, app_id: Option<&str>, crash_at: &Hook) -> Result<()> {
    let bytes = match state.read_small(JOURNAL, LIST_MAX) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(()),
        Err(e) => return Err(io_in("cannot read", JOURNAL, e)),
    };
    let journal: Journal = serde_json::from_slice(&bytes)
        .ok()
        .filter(|j: &Journal| j.version == 1)
        .ok_or_else(|| {
            Error::DestinationConflict(
                "the state folder has an update journal this version cannot read; nothing is touched"
                    .into(),
            )
        })?;
    if app_id.is_some_and(|id| id != journal.app_id) {
        return Err(Error::DestinationConflict(format!(
            "this state folder holds an unfinished update of another game ({})",
            journal.app_id
        )));
    }
    let dest = Dir::open(Path::new(&journal.to.dest))
        .map_err(|e| io("cannot open", Path::new(&journal.to.dest), e))?;
    let parts = state
        .sub("parts", true)
        .map_err(|e| io_in("cannot open", "parts", e))?;
    let swap = Swap {
        dest: &dest,
        state,
        parts: &parts,
        crash_at,
    };
    if swap.can_finish(&journal)? {
        swap.forward(&journal)
    } else {
        swap.back(&journal)
    }
}
