//! Host integration tests for the 3DS console app's state machine and screen renderer (#624, #731).
//!
//! Exercises:
//! - #624: Dropbox PKCE sign-in and sign-out, title list (with a skip-listed title and reason),
//!   single-title push and pull, per-title detail lines, both-sides-changed conflict notices
//!   naming the kept backup entry, cancelling a pull with zero partial save left behind, and
//!   offline/network errors.
//! - #731 (X23): Second-cloud Google Drive device-code sign-in and sign-out, `clouds.json` updates,
//!   mirror status line (`Dropbox + Google Drive: in sync` and `Google Drive behind (n)` /
//!   `Dropbox behind (n)`), game library list across two fake clouds (including when one cloud is
//!   unreachable), game too big (`needs <n> MB free`), source choice (`either`, `Dropbox`,
//!   `Google Drive`), install progress (`piece <n> of <m>`, bytes, `Downloading` / `Installing`,
//!   `B` to cancel), cancel + `Resume` showing bytes already on card, and every `InstallError`
//!   message.
//! - Hard invariants on every transition and progress frame: 50x30 top and 40x30 bottom bounds,
//!   invented title IDs only (`0xe00000..=0xefffff`), and zero secrets or save/game payload bytes
//!   on screen, in logs, or in notices.

use log::{LevelFilter, Log, Metadata, Record};
use save_relay::clients::{Client, GOOGLE_DEVICE};
use save_relay::creds::Secret;
use save_relay::dropbox::Dropbox;
use save_relay::fake::{FakeDrive, FakeDropbox, DEVICE_CODE, REFRESH_TOKEN, SIGN_IN_CODE};
use save_relay::gdrive::Drive;
use save_relay::http::{Request, Response, Transport};
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::oauth::{TokenSource, DROPBOX, GOOGLE};
use save_relay::platform::AppDirs;
use save_relay::remote::{ensure_dir, Precondition, Remote};
use save_relay::sync::Session;
use save_relay::threeds::layout::{ExtdataId, TitleId};
use save_relay_3ds::app::{
    describe_install_error, need_mb, App, AppConfig, AppPaths, ConsoleBackend, ConsoleTitleEntry,
    InstallSourceChoice, LibraryStatus, PadButton, Screens, StepControl, Tab, TitleStatus,
    BOTTOM_COLS, SCREEN_LINES, TOP_COLS,
};
use save_relay_3ds::install::{InstallError, InstallTarget, FREE_MARGIN};
use save_relay_3ds::sync::{
    pull_title, push_title, ArchiveKind, CloudsSettings, Console as SyncConsole, ConsoleCloud,
    FileInfo, SaveArchive, TitleArchives,
};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const TITLE_A: u64 = 0x0004_0000_e012_3400;
const EXT_A: u64 = 0x00e0_1234;
const TITLE_B: u64 = 0x0004_0000_e012_3500;
const TITLE_C: u64 = 0x0004_0000_e012_3600;
const TITLE_BIG: u64 = 0x0004_0000_e012_3700;
const T0: u64 = 1_793_476_260;

thread_local! {
    /// Per thread: the tests run in parallel and each sets its own time.
    static CLOCK_NOW: Cell<u64> = const { Cell::new(T0) };
}

fn test_clock() -> u64 {
    CLOCK_NOW.get()
}

fn set_clock(t: u64) {
    CLOCK_NOW.set(t);
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sr-3ds-app-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct CaptureLogger {
    lines: Mutex<Vec<String>>,
}

impl Log for CaptureLogger {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        let line = format!(
            "[{}] {}: {}",
            record.level(),
            record.target(),
            record.args()
        );
        self.lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(line);
    }

    fn flush(&self) {}
}

static LOGGER: CaptureLogger = CaptureLogger {
    lines: Mutex::new(Vec::new()),
};
static LOGGER_INIT: OnceLock<()> = OnceLock::new();

fn init_logger() {
    LOGGER_INIT.get_or_init(|| {
        let _ = log::set_logger(&LOGGER);
        log::set_max_level(LevelFilter::Trace);
    });
}

fn take_logs() -> Vec<String> {
    std::mem::take(&mut *LOGGER.lines.lock().unwrap_or_else(|e| e.into_inner()))
}

type ArchiveFiles = BTreeMap<String, Vec<u8>>;
type ArchiveSlot = Arc<Mutex<ArchiveFiles>>;

/// Shared read-write in-memory archive store implementing `sync::Console`.
#[derive(Clone, Default)]
struct SharedConsole {
    archives: Arc<Mutex<Vec<(ArchiveKind, ArchiveSlot)>>>,
}

impl SharedConsole {
    fn set_files(&self, kind: ArchiveKind, files: ArchiveFiles) {
        let mut guard = self.archives.lock().unwrap();
        if let Some((_, slot)) = guard.iter().find(|(k, _)| *k == kind) {
            *slot.lock().unwrap() = files;
        } else {
            guard.push((kind, Arc::new(Mutex::new(files))));
        }
    }

    fn files(&self, kind: ArchiveKind) -> ArchiveFiles {
        let guard = self.archives.lock().unwrap();
        guard
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, s)| s.lock().unwrap().clone())
            .unwrap_or_default()
    }
}

struct SharedHandle {
    files: ArchiveSlot,
}

impl SaveArchive for SharedHandle {
    fn list_files(&self) -> io::Result<Vec<FileInfo>> {
        Ok(self
            .files
            .lock()
            .unwrap()
            .iter()
            .map(|(p, b)| FileInfo {
                path: p.clone(),
                size: b.len() as u64,
            })
            .collect())
    }

    fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
        self.files
            .lock()
            .unwrap()
            .get(rel)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))
    }

    fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()> {
        self.files
            .lock()
            .unwrap()
            .insert(rel.to_string(), data.to_vec());
        Ok(())
    }

    fn delete_file(&self, rel: &str) -> io::Result<()> {
        self.files
            .lock()
            .unwrap()
            .remove(rel)
            .map(|_| ())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))
    }

    fn commit(&self) -> io::Result<()> {
        Ok(())
    }
}

impl SyncConsole for SharedConsole {
    fn open(&self, kind: ArchiveKind) -> io::Result<Box<dyn SaveArchive>> {
        let mut guard = self.archives.lock().unwrap();
        let files = if let Some((_, slot)) = guard.iter().find(|(k, _)| *k == kind) {
            slot.clone()
        } else {
            let slot = Arc::new(Mutex::new(BTreeMap::new()));
            guard.push((kind, slot.clone()));
            slot
        };
        Ok(Box::new(SharedHandle { files }))
    }
}

/// In-memory `InstallTarget` modelling SD card free space and installed title versions.
struct MemInstallTarget {
    free: u64,
    installed: HashMap<u64, u16>,
    active_title: Option<u64>,
    written: Vec<u8>,
    last_installed_bytes: HashMap<u64, Vec<u8>>,
    cancelled_count: u32,
    fail_write_after: Option<usize>,
}

impl Default for MemInstallTarget {
    fn default() -> Self {
        Self {
            free: 64 * 1024 * 1024,
            installed: HashMap::new(),
            active_title: None,
            written: Vec::new(),
            last_installed_bytes: HashMap::new(),
            cancelled_count: 0,
            fail_write_after: None,
        }
    }
}

impl InstallTarget for MemInstallTarget {
    fn free_bytes(&self) -> io::Result<u64> {
        Ok(self.free)
    }

    fn installed_version(&self, title_id: u64) -> io::Result<Option<u16>> {
        Ok(self.installed.get(&title_id).copied())
    }

    fn begin(&mut self, title_id: u64) -> io::Result<()> {
        self.active_title = Some(title_id);
        self.written.clear();
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if let Some(limit) = self.fail_write_after {
            if self.written.len() + bytes.len() > limit {
                return Err(io::Error::other("simulated AM write error"));
            }
        }
        self.written.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        if let Some(tid) = self.active_title.take() {
            let next_ver = self.installed.get(&tid).copied().unwrap_or(0).max(3);
            self.installed.insert(tid, next_ver);
            self.last_installed_bytes
                .insert(tid, std::mem::take(&mut self.written));
        }
        Ok(())
    }

    fn cancel(&mut self) {
        self.active_title = None;
        self.written.clear();
        self.cancelled_count += 1;
    }
}

struct FakeBackend {
    dropbox_transport: Arc<dyn Transport>,
    drive_transport: Arc<dyn Transport>,
    titles: Vec<ConsoleTitleEntry>,
    console: SharedConsole,
    target: MemInstallTarget,
}

impl FakeBackend {
    fn new(dropbox_transport: Arc<dyn Transport>, drive_transport: Arc<dyn Transport>) -> Self {
        Self {
            dropbox_transport,
            drive_transport,
            titles: Vec::new(),
            console: SharedConsole::default(),
            target: MemInstallTarget::default(),
        }
    }
}

impl ConsoleBackend for FakeBackend {
    fn clock(&self) -> save_relay::stamp::Clock {
        test_clock
    }

    fn sleep(&self, _secs: u64) {}

    fn transport_for(&self, cloud: ConsoleCloud) -> save_relay::Result<Arc<dyn Transport>> {
        match cloud {
            ConsoleCloud::Dropbox => Ok(self.dropbox_transport.clone()),
            ConsoleCloud::GoogleDrive => Ok(self.drive_transport.clone()),
            ConsoleCloud::Nextcloud => Err(save_relay::error::Error::NotSetUp),
        }
    }

    fn list_titles(&self) -> Vec<ConsoleTitleEntry> {
        self.titles.clone()
    }

    fn console(&self) -> &dyn SyncConsole {
        &self.console
    }

    fn install_target(&mut self) -> save_relay::Result<&mut dyn InstallTarget> {
        Ok(&mut self.target)
    }
}

/// Exhaustively verifies the 50x30 top and 40x30 bottom console bounds on a rendered frame.
fn assert_screen_bounds(screens: &Screens, context: &str) {
    assert!(
        screens.top.lines.len() <= SCREEN_LINES,
        "{context}: top line count {} > {SCREEN_LINES}",
        screens.top.lines.len()
    );
    for (idx, line) in screens.top.lines.iter().enumerate() {
        let cols = line.chars().count();
        assert!(
            cols <= TOP_COLS,
            "{context}: top line {idx} width {cols} > {TOP_COLS}: {line:?}"
        );
    }
    assert!(
        screens.bottom.lines.len() <= SCREEN_LINES,
        "{context}: bottom line count {} > {SCREEN_LINES}",
        screens.bottom.lines.len()
    );
    for (idx, line) in screens.bottom.lines.iter().enumerate() {
        let cols = line.chars().count();
        assert!(
            cols <= BOTTOM_COLS,
            "{context}: bottom line {idx} width {cols} > {BOTTOM_COLS}: {line:?}"
        );
    }
}

fn check_app_frame(app: &App, context: &str) -> Screens {
    let screens = app.render();
    assert_screen_bounds(&screens, context);
    screens
}

fn press_checked(app: &mut App, btn: PadButton, backend: &mut FakeBackend, label: &str) -> Screens {
    let mut step = 0usize;
    app.handle_button_with(btn, backend, &mut |progress| {
        step += 1;
        assert_screen_bounds(progress, &format!("{label} progress#{step}"));
        StepControl::Continue
    });
    check_app_frame(app, label)
}

fn test_config() -> AppConfig {
    AppConfig {
        device: "new-3ds-xl".into(),
        layout_root: "save-relay".into(),
        dropbox_client: Client {
            id: "test-3ds-dropbox-app",
            secret: None,
        },
        install_chunk: 256,
    }
}

fn btree(items: &[(&str, &[u8])]) -> ArchiveFiles {
    items
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.to_vec()))
        .collect()
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Publishes a synthetic 3DS game (`manifest.json`, `files/install.json`, and split pieces) onto
/// a `Remote` (`Dropbox` or `Drive`).
fn publish_synthetic_3ds_game(
    remote: &dyn Remote,
    app_id: &str,
    title_id: u64,
    version: u16,
    install_bytes: u64,
    payload: &[u8],
    piece_size: usize,
) {
    let root = format!("game-files/{app_id}/3ds");
    let files_dir = format!("{root}/files");
    ensure_dir(remote, &files_dir).unwrap();

    let mut pieces_json = Vec::new();
    for (idx, chunk) in payload.chunks(piece_size).enumerate() {
        let name = format!("title.cia.{idx:03}");
        let hash = sha_hex(chunk);
        pieces_json.push(format!(
            r#"{{"name":"{name}","size":{},"sha256":"{hash}"}}"#,
            chunk.len()
        ));
        remote
            .put(&format!("{files_dir}/{name}"), chunk, &Precondition::Any)
            .unwrap();
    }

    let install_doc = format!(
        r#"{{"format":1,"title_id":"{title_id:016x}","version":{version},"install_bytes":{install_bytes},"pieces":[{}]}}"#,
        pieces_json.join(",")
    );
    remote
        .put(
            &format!("{files_dir}/install.json"),
            install_doc.as_bytes(),
            &Precondition::Any,
        )
        .unwrap();
    remote
        .put(&format!("{root}/manifest.json"), b"{}", &Precondition::Any)
        .unwrap();
}

#[allow(clippy::arc_with_non_send_sync)]
fn open_test_dropbox(fake: &Arc<FakeDropbox>) -> Dropbox {
    let tokens = TokenSource::new(
        &DROPBOX,
        Client {
            id: "test-publisher-dbx",
            secret: None,
        },
        Secret::new(REFRESH_TOKEN),
        fake.clone(),
        || T0,
    );
    Dropbox::with_sleep(tokens, fake.clone(), |_| {})
}

#[allow(clippy::arc_with_non_send_sync)]
fn new_fake_drive() -> Arc<FakeDrive> {
    Arc::new(FakeDrive::new())
}

#[allow(clippy::arc_with_non_send_sync)]
fn open_test_drive(fake: &Arc<FakeDrive>) -> Drive {
    let tokens = TokenSource::new(
        &GOOGLE,
        GOOGLE_DEVICE,
        Secret::new(REFRESH_TOKEN),
        fake.clone(),
        || T0,
    );
    Drive::new(tokens, fake.clone(), || T0).with_wait(Arc::new(|_| {}))
}

/// Pushes a save from a second device ("tablet") directly into `FakeDropbox` so the 3DS can pull
/// or conflict against it.
#[allow(clippy::arc_with_non_send_sync, clippy::too_many_arguments)]
fn push_from_other_device(
    fake: &Arc<FakeDropbox>,
    root: &Path,
    device: &str,
    title_id: u64,
    name: &str,
    save_files: ArchiveFiles,
    ext_files: Option<(u64, ArchiveFiles)>,
    saved_at: u64,
    now: u64,
) {
    let dbx = open_test_dropbox(fake);
    let store = LocalStore::new(AppDirs {
        config: root.join(device).join("config"),
        data: root.join(device).join("data"),
    });
    let save_mem = SharedHandle {
        files: Arc::new(Mutex::new(save_files)),
    };
    let ext_holder = ext_files.map(|(id, f)| {
        (
            ExtdataId::new(id).unwrap(),
            SharedHandle {
                files: Arc::new(Mutex::new(f)),
            },
        )
    });
    let mut ext_refs = Vec::new();
    if let Some((ref id, ref mem)) = ext_holder {
        ext_refs.push((*id, mem as &dyn SaveArchive));
    }
    let tid = TitleId::new(title_id).unwrap();
    let staging = root.join(device).join("staging");
    if store.load_last(&tid.game_id()).unwrap().is_none() {
        let sync_save = SharedHandle {
            files: Arc::new(Mutex::new(BTreeMap::new())),
        };
        let sync_ext = ext_holder.as_ref().map(|(id, _)| {
            (
                *id,
                SharedHandle {
                    files: Arc::new(Mutex::new(BTreeMap::new())),
                },
            )
        });
        let mut sync_ext_refs = Vec::new();
        if let Some((ref id, ref mem)) = sync_ext {
            sync_ext_refs.push((*id, mem as &dyn SaveArchive));
        }
        let sync_archives = TitleArchives {
            title: tid,
            name: name.into(),
            save: &sync_save,
            extdata: sync_ext_refs,
        };
        let pull_sess = Session {
            remote: &dbx,
            layout: Layout::new("save-relay").unwrap(),
            device: device.into(),
            now: saved_at.saturating_sub(1),
        };
        let _ = pull_title(&pull_sess, &store, &sync_archives, &staging, saved_at, true).unwrap();
    }
    let archives = TitleArchives {
        title: tid,
        name: name.into(),
        save: &save_mem,
        extdata: ext_refs,
    };
    let session = Session {
        remote: &dbx,
        layout: Layout::new("save-relay").unwrap(),
        device: device.into(),
        now,
    };
    push_title(&session, &store, &archives, &staging, saved_at).unwrap();
}

#[test]
fn app_dropbox_signin_signout_title_list_skip_push_pull_conflict_cancel_and_offline() {
    init_logger();
    set_clock(T0);

    let dir = Scratch::new("flow-624");
    let fake_dbx = Arc::new(FakeDropbox::new());
    let fake_drv = new_fake_drive();
    let skipped = save_relay_3ds::skip::SKIPPED[0];

    let mut backend = FakeBackend::new(fake_dbx.clone(), fake_drv);
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_A },
        btree(&[("main", b"slot-v1")]),
    );
    backend.console.set_files(
        ArchiveKind::ExtData { extdata_id: EXT_A },
        btree(&[("note.bin", b"ext-v1")]),
    );
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_B },
        btree(&[("main", b"quest-v1")]),
    );
    backend.titles = vec![
        ConsoleTitleEntry {
            title_id: TITLE_A,
            name: "the-game".into(),
            extdata_ids: vec![EXT_A],
        },
        ConsoleTitleEntry {
            title_id: skipped.title_id,
            name: "skipped-app".into(),
            extdata_ids: vec![],
        },
        ConsoleTitleEntry {
            title_id: TITLE_B,
            name: "demo-quest".into(),
            extdata_ids: vec![],
        },
    ];

    let paths = AppPaths::under(dir.path());
    let mut app = App::new(paths.clone(), test_config(), &mut backend);
    let initial = check_app_frame(&app, "initial titles signed out");
    assert!(initial.top.text().contains("the-game"));
    assert!(initial
        .top
        .text()
        .contains("[skip] skipped-app (unavailable)"));
    assert!(!app.is_dropbox_signed_in());

    // Select the skip-listed title: shows its skip reason and refuses push/pull.
    let after_down = press_checked(&mut app, PadButton::Down, &mut backend, "select skipped");
    assert!(after_down.top.lines.join(" ").contains(skipped.reason));
    press_checked(&mut app, PadButton::A, &mut backend, "push skipped refused");
    assert!(app.notice().unwrap().contains(skipped.reason));

    // Switch to Settings (Titles -> L -> Settings) -> start Dropbox sign-in -> type code (masked).
    let settings = press_checked(&mut app, PadButton::L, &mut backend, "open settings");
    assert_eq!(app.tab(), Tab::Settings);
    assert!(settings.top.text().contains("Dropbox: Signed out"));
    assert!(settings.top.text().contains("Wi-Fi only"));

    let signin_screen = press_checked(&mut app, PadButton::A, &mut backend, "start dropbox signin");
    assert!(app.is_dropbox_signin_open());
    assert!(app
        .active_qr_payload()
        .unwrap()
        .starts_with(b"https://www.dropbox.com/"));
    assert!(signin_screen.top.text().contains("QR payload ready"));

    app.set_auth_code(SIGN_IN_CODE);
    let masked_screen = check_app_frame(&app, "masked auth code");
    assert!(
        !masked_screen.top.text().contains(SIGN_IN_CODE),
        "raw code must be masked on screen"
    );
    assert!(masked_screen
        .top
        .text()
        .contains(&"*".repeat(SIGN_IN_CODE.len())));

    let signed_in = press_checked(
        &mut app,
        PadButton::A,
        &mut backend,
        "finish dropbox signin",
    );
    assert!(app.is_dropbox_signed_in());
    assert!(paths.dropbox_token.is_file());
    assert!(signed_in.top.text().contains("Dropbox: Signed in"));

    // Return to Titles (Settings -> R -> Titles), select `the-game` (index 0), and Push.
    press_checked(&mut app, PadButton::R, &mut backend, "back to titles");
    assert_eq!(app.tab(), Tab::Titles);
    press_checked(&mut app, PadButton::Up, &mut backend, "select title A");
    assert_eq!(
        app.selected_title().unwrap().status,
        TitleStatus::NewerOnConsole
    );

    set_clock(T0 + 10);
    let pushed = press_checked(&mut app, PadButton::A, &mut backend, "push title A");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    assert!(app.selected_title().unwrap().last_pushed.is_some());
    assert_eq!(
        app.selected_title().unwrap().device.as_deref(),
        Some("new-3ds-xl")
    );
    assert!(pushed
        .top
        .text()
        .contains("State: in sync | Device: new-3ds-xl"));

    // Another device ("tablet") pushes a newer save; refresh shows `newer on service`.
    push_from_other_device(
        &fake_dbx,
        dir.path(),
        "tablet",
        TITLE_A,
        "the-game",
        btree(&[("main", b"slot-v2-from-tablet"), ("extra.dat", b"bonus")]),
        Some((EXT_A, btree(&[("note.bin", b"ext-v2-tablet")]))),
        T0 + 50,
        T0 + 60,
    );
    set_clock(T0 + 70);
    let refreshed = press_checked(
        &mut app,
        PadButton::Select,
        &mut backend,
        "refresh after tablet",
    );
    assert_eq!(
        app.selected_title().unwrap().status,
        TitleStatus::NewerOnService
    );
    assert!(refreshed.top.text().contains("newer on service"));
    assert!(refreshed.top.text().contains("Device: tablet"));

    // Cancel a Pull mid-transfer (`StepControl::Cancel` on progress frame 2): console save stays v1!
    let mut seen_progress = 0usize;
    app.handle_button_with(PadButton::Y, &mut backend, &mut |progress| {
        seen_progress += 1;
        assert_screen_bounds(progress, "pull cancel progress");
        if seen_progress >= 2 {
            StepControl::Cancel
        } else {
            StepControl::Continue
        }
    });
    check_app_frame(&app, "after cancelled pull");
    assert!(app.notice().unwrap().contains("Pull cancelled"));
    assert_eq!(
        backend
            .console
            .files(ArchiveKind::SaveData { title_id: TITLE_A }),
        btree(&[("main", b"slot-v1")]),
        "cancelled pull must leave zero partial save"
    );
    assert_eq!(
        backend
            .console
            .files(ArchiveKind::ExtData { extdata_id: EXT_A }),
        btree(&[("note.bin", b"ext-v1")])
    );

    // Full Pull succeeds and updates save data and extdata.
    set_clock(T0 + 80);
    let pulled = press_checked(&mut app, PadButton::Y, &mut backend, "pull title A");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    assert!(app.selected_title().unwrap().last_pulled.is_some());
    assert_eq!(
        backend
            .console
            .files(ArchiveKind::SaveData { title_id: TITLE_A }),
        btree(&[("main", b"slot-v2-from-tablet"), ("extra.dat", b"bonus")])
    );
    assert_eq!(
        backend
            .console
            .files(ArchiveKind::ExtData { extdata_id: EXT_A }),
        btree(&[("note.bin", b"ext-v2-tablet")])
    );
    assert!(pulled.top.text().contains("Pulled:"));

    // Both-sides-changed conflict on Push (console newer -> tablet's older copy kept as backup).
    push_from_other_device(
        &fake_dbx,
        dir.path(),
        "tablet",
        TITLE_A,
        "the-game",
        btree(&[("main", b"slot-v3-tablet-older")]),
        Some((EXT_A, btree(&[("note.bin", b"ext-v3-tablet")]))),
        T0 + 150,
        T0 + 155,
    );
    // The app is opened after the tablet's push, then the console is played: its save is
    // certainly the newer one.
    set_clock(T0 + 160);
    press_checked(
        &mut app,
        PadButton::Select,
        &mut backend,
        "refresh before console play",
    );
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_A },
        btree(&[("main", b"slot-v3-console-newer")]),
    );

    set_clock(T0 + 210);
    let both_screen = press_checked(
        &mut app,
        PadButton::Select,
        &mut backend,
        "refresh both changed",
    );
    assert_eq!(
        app.selected_title().unwrap().status,
        TitleStatus::BothChanged
    );
    assert!(both_screen.top.text().contains("both changed"));

    let conflict_settled = press_checked(
        &mut app,
        PadButton::A,
        &mut backend,
        "push settles conflict",
    );
    let notice = app.notice().expect("conflict notice");
    assert!(
        notice.contains("kept the other copy, restore it from ") && notice.contains("-tablet"),
        "unexpected conflict notice: {notice}"
    );
    assert!(conflict_settled
        .top
        .lines
        .join(" ")
        .contains("kept the other copy, restore it from"));

    // Pull also settles a two-sided change (service newer -> console's older copy kept as backup).
    push_from_other_device(
        &fake_dbx,
        dir.path(),
        "tablet",
        TITLE_A,
        "the-game",
        btree(&[("main", b"slot-v4-tablet-newer")]),
        Some((EXT_A, btree(&[("note.bin", b"ext-v4-tablet")]))),
        T0 + 230,
        T0 + 235,
    );
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_A },
        btree(&[("main", b"slot-v4-console-older")]),
    );
    set_clock(T0 + 240);
    let pull_conflict = press_checked(
        &mut app,
        PadButton::Y,
        &mut backend,
        "pull settles conflict",
    );
    let pull_notice = app.notice().expect("pull conflict notice");
    assert!(
        pull_notice.contains("kept the other copy, restore it from ")
            && pull_notice.contains("-new-3ds-xl"),
        "pull conflict notice must name kept console backup: {pull_notice}"
    );
    assert!(pull_conflict
        .top
        .lines
        .join(" ")
        .contains("kept the other copy, restore it from"));
    assert_eq!(
        backend
            .console
            .files(ArchiveKind::SaveData { title_id: TITLE_A }),
        btree(&[("main", b"slot-v4-tablet-newer")])
    );

    // Network/offline error: mark FakeDropbox unreachable and attempt a Pull.
    fake_dbx.set_reachable(false);
    set_clock(T0 + 250);
    let offline_screen = press_checked(&mut app, PadButton::Y, &mut backend, "offline pull");
    assert!(
        app.notice().unwrap().contains("Offline"),
        "expected offline notice, got {:?}",
        app.notice()
    );
    assert!(offline_screen.bottom.lines.join(" ").contains("Offline"));
    fake_dbx.set_reachable(true);

    // Sign out of Dropbox: deletes token file and marks status Signed out.
    press_checked(&mut app, PadButton::L, &mut backend, "settings for signout");
    let signed_out = press_checked(&mut app, PadButton::X, &mut backend, "sign out dropbox");
    assert!(!app.is_dropbox_signed_in());
    assert!(!paths.dropbox_token.exists());
    assert!(signed_out.top.text().contains("Dropbox: Signed out"));
}

#[test]
fn app_two_clouds_drive_signin_mirror_status_library_source_choice_cancel_resume_and_errors() {
    init_logger();
    set_clock(T0);

    let dir = Scratch::new("flow-731");
    let fake_dbx = Arc::new(FakeDropbox::new());
    let fake_drv = new_fake_drive();

    // Publish synthetic games across both fake clouds:
    // - `the-game` (TITLE_A, v3, 2500 B in 3 pieces) on BOTH clouds
    // - `demo-quest` (TITLE_B, v2, 1200 B in 2 pieces) on BOTH clouds, console already has v1 -> `update available`
    // - `done-quest` (TITLE_C, v1, 800 B in 1 piece) on Dropbox, console already has v1 -> `installed`
    // - `huge-quest` (TITLE_BIG, v1, 900 B download, 80 MiB install_bytes) -> `needs <n> MB free`
    let the_game_cia: Vec<u8> = (0..2500u32).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    let demo_cia: Vec<u8> = (0..1200u32).map(|i| ((i * 11 + 5) % 251) as u8).collect();
    let done_cia: Vec<u8> = (0..800u32).map(|i| (i % 199) as u8).collect();
    let huge_cia: Vec<u8> = (0..900u32).map(|i| (i % 173) as u8).collect();
    let huge_install_bytes: u64 = 80 * 1024 * 1024;

    {
        let dbx_pub = open_test_dropbox(&fake_dbx);
        let drv_pub = open_test_drive(&fake_drv);
        for remote in [&dbx_pub as &dyn Remote, &drv_pub as &dyn Remote] {
            publish_synthetic_3ds_game(remote, "the-game", TITLE_A, 3, 2400, &the_game_cia, 1000);
            publish_synthetic_3ds_game(remote, "demo-quest", TITLE_B, 2, 1200, &demo_cia, 700);
            publish_synthetic_3ds_game(
                remote,
                "huge-quest",
                TITLE_BIG,
                1,
                huge_install_bytes,
                &huge_cia,
                900,
            );
        }
        publish_synthetic_3ds_game(&dbx_pub, "done-quest", TITLE_C, 1, 800, &done_cia, 800);
    }

    let mut backend = FakeBackend::new(fake_dbx.clone(), fake_drv.clone());
    // SD card has 32 MiB free (`huge-quest` needs >88 MiB, while the others fit easily).
    backend.target.free = 32 * 1024 * 1024;
    backend.target.installed.insert(TITLE_B, 1); // older than v2 -> `update available`
    backend.target.installed.insert(TITLE_C, 1); // equal to v1 -> `installed`
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_A },
        btree(&[("main", b"save-on-both-v1")]),
    );
    backend.titles = vec![ConsoleTitleEntry {
        title_id: TITLE_A,
        name: "the-game".into(),
        extdata_ids: vec![],
    }];

    let paths = AppPaths::under(dir.path());
    let mut app = App::new(paths.clone(), test_config(), &mut backend);
    check_app_frame(&app, "boot 731");

    // 1. Sign in to Dropbox (Row 0 in Settings) AND Google Drive (Row 1 in Settings).
    press_checked(&mut app, PadButton::L, &mut backend, "open settings");
    press_checked(&mut app, PadButton::A, &mut backend, "start dropbox");
    app.set_auth_code(SIGN_IN_CODE);
    press_checked(&mut app, PadButton::A, &mut backend, "finish dropbox");
    assert!(app.is_dropbox_signed_in());

    press_checked(&mut app, PadButton::Down, &mut backend, "select drive row");
    let drive_prompt = press_checked(&mut app, PadButton::A, &mut backend, "start drive signin");
    assert!(app.is_drive_signin_open());
    assert_eq!(
        app.active_qr_payload().unwrap(),
        b"https://www.google.com/device"
    );
    assert!(drive_prompt.top.text().contains("ABCD-EFGH"));
    assert!(drive_prompt
        .top
        .text()
        .contains("https://www.google.com/device"));
    assert!(
        !drive_prompt.top.text().contains(DEVICE_CODE),
        "internal device_code must never appear on screen"
    );

    let both_signed_in = press_checked(&mut app, PadButton::A, &mut backend, "finish drive signin");
    assert!(app.is_drive_signed_in());
    assert!(paths.drive_token.is_file());
    assert!(paths.clouds_json.is_file());
    let loaded_clouds = CloudsSettings::load(&paths.clouds_json).unwrap();
    assert_eq!(loaded_clouds, CloudsSettings::both(ConsoleCloud::Dropbox));
    let raw_clouds = fs::read_to_string(&paths.clouds_json).unwrap();
    assert!(!raw_clouds.contains(REFRESH_TOKEN));

    assert_eq!(
        app.mirror_status_line().as_deref(),
        Some("Dropbox + Google Drive: in sync")
    );
    assert!(both_signed_in
        .top
        .text()
        .contains("Dropbox + Google Drive: in sync"));

    // 2. Mirror behind status: take Google Drive offline, push `the-game` on Titles -> succeeds via
    //    Dropbox and marks Google Drive behind (1)!
    fake_drv.set_reachable(false);
    press_checked(&mut app, PadButton::R, &mut backend, "to titles");
    set_clock(T0 + 20);
    press_checked(
        &mut app,
        PadButton::A,
        &mut backend,
        "mirrored push drive down",
    );
    assert_eq!(
        app.mirror_status_line().as_deref(),
        Some("Google Drive behind (1)")
    );

    let behind_settings = press_checked(&mut app, PadButton::L, &mut backend, "settings behind");
    assert!(behind_settings
        .top
        .text()
        .contains("Google Drive behind (1)"));

    // Switch primary to Google Drive (`Y`): now Dropbox is secondary, so status reads `Dropbox behind (1)`.
    let flipped = press_checked(&mut app, PadButton::Y, &mut backend, "switch primary");
    assert_eq!(app.clouds_settings().primary, ConsoleCloud::GoogleDrive);
    assert!(flipped.top.text().contains("Dropbox behind (1)"));
    // Switch primary back to Dropbox (`Y`), bring Google Drive back online, and press `SELECT` to catch up!
    press_checked(&mut app, PadButton::Y, &mut backend, "restore primary");
    fake_drv.set_reachable(true);
    set_clock(T0 + 30);
    let caught_up = press_checked(&mut app, PadButton::Select, &mut backend, "catch up mirror");
    assert_eq!(
        app.mirror_status_line().as_deref(),
        Some("Dropbox + Google Drive: in sync")
    );
    assert!(caught_up
        .top
        .text()
        .contains("Dropbox + Google Drive: in sync"));

    // 3. Game Library screen (`Settings` -> `L` -> `Library`):
    //    Verify all 4 statuses (`update available`, `installed`, `needs <n> MB free`, `not installed`)
    //    and SD free space.
    let lib_screen = press_checked(&mut app, PadButton::L, &mut backend, "open library");
    assert_eq!(app.tab(), Tab::Library);
    assert!(lib_screen.top.text().contains("SD free: 32.0 MB"));
    assert_eq!(app.library().len(), 4);

    let by_id = |id: &str| {
        app.library()
            .iter()
            .find(|r| r.app_id == id)
            .cloned()
            .unwrap_or_else(|| panic!("missing {id}"))
    };
    assert_eq!(
        by_id("demo-quest").status,
        LibraryStatus::UpdateAvailable {
            installed: 1,
            available: 2
        }
    );
    assert_eq!(
        by_id("done-quest").status,
        LibraryStatus::Installed { version: 1 }
    );
    let expected_huge_mb = need_mb(900 + huge_install_bytes + FREE_MARGIN);
    assert_eq!(
        by_id("huge-quest").status,
        LibraryStatus::TooBig {
            need_mb: expected_huge_mb
        }
    );
    assert_eq!(by_id("the-game").status, LibraryStatus::NotInstalled);
    assert!(lib_screen
        .top
        .text()
        .contains(&format!("needs {expected_huge_mb} MB free")));

    // 4. Library loads cleanly even when ONE of the two connected clouds is down!
    fake_dbx.set_reachable(false);
    let lib_dbx_down = press_checked(
        &mut app,
        PadButton::Select,
        &mut backend,
        "refresh library dropbox down",
    );
    assert!(
        app.library().iter().any(|r| r.app_id == "the-game"),
        "library must load from Google Drive when Dropbox is down"
    );
    assert!(lib_dbx_down.top.text().contains("the-game"));
    fake_dbx.set_reachable(true);

    fake_drv.set_reachable(false);
    let lib_drv_down = press_checked(
        &mut app,
        PadButton::Select,
        &mut backend,
        "refresh library drive down",
    );
    assert_eq!(app.library().len(), 4);
    assert!(lib_drv_down.top.text().contains("done-quest"));
    fake_drv.set_reachable(true);

    // 5. Source choice (`either`, `Dropbox`, `Google Drive`), progress screen, cancel (`B`), and `Resume`!
    //    Sorted alphabetical order in library: 0=`demo-quest`, 1=`done-quest`, 2=`huge-quest`, 3=`the-game`.
    while app.selected_game().unwrap().app_id != "the-game" {
        press_checked(&mut app, PadButton::Down, &mut backend, "move to the-game");
    }
    assert_eq!(app.install_source(), InstallSourceChoice::Either);
    assert!(check_app_frame(&app, "source either")
        .top
        .text()
        .contains("Source: either"));

    // Cycle source choice: `either` -> `Dropbox` -> `Google Drive` -> `either`.
    let src_dbx = press_checked(&mut app, PadButton::X, &mut backend, "source dropbox");
    assert_eq!(app.install_source(), InstallSourceChoice::Dropbox);
    assert!(src_dbx.top.text().contains("Source: Dropbox"));

    let src_drv = press_checked(&mut app, PadButton::X, &mut backend, "source drive");
    assert_eq!(app.install_source(), InstallSourceChoice::GoogleDrive);
    assert!(src_drv.top.text().contains("Source: Google Drive"));

    let src_either = press_checked(
        &mut app,
        PadButton::X,
        &mut backend,
        "source back to either",
    );
    assert_eq!(app.install_source(), InstallSourceChoice::Either);
    assert!(src_either.top.text().contains("Source: either"));

    // Start installing `the-game` (2500 B in 3 pieces, 256 B chunks) and press `B` (`Cancel`) once
    // piece 1 is downloading: piece 1 finishes (1000 B staged on card) and stops at piece 2!
    let mut progress_frames = Vec::new();
    app.handle_button_with(PadButton::A, &mut backend, &mut |progress| {
        assert_screen_bounds(progress, "install cancel progress");
        progress_frames.push(progress.top.text());
        StepControl::Cancel
    });
    assert!(!progress_frames.is_empty());
    assert!(progress_frames[0].contains("Phase: Downloading"));
    assert!(progress_frames[0].contains("piece 1 of 3"));
    assert!(app.notice().unwrap().contains("cancelled"));

    let resume_screen = check_app_frame(&app, "library shows resume");
    let sel = app.selected_game().unwrap();
    assert_eq!(sel.staged_bytes, 1000, "piece 1 (1000 B) is kept on card");
    assert!(sel.can_resume());
    assert!(
        resume_screen
            .top
            .text()
            .contains("Resume: 1000 B already on card"),
        "top screen must show Resume with bytes on card:\n{}",
        resume_screen.top.text()
    );
    assert!(
        resume_screen
            .bottom
            .text()
            .contains("A : Resume (1000 B on card)"),
        "bottom screen must show Resume button:\n{}",
        resume_screen.bottom.text()
    );

    // Resume WITH Dropbox offline while Source is `either`: `MirrorSource` seamlessly falls back
    // to Google Drive, downloads pieces 2 & 3, streams all 3 pieces into `InstallTarget`, and cleans staging!
    fake_dbx.set_reachable(false);
    let mut resume_phases = Vec::new();
    app.handle_button_with(PadButton::A, &mut backend, &mut |progress| {
        assert_screen_bounds(progress, "resume progress");
        let text = progress.top.text();
        if text.contains("Phase: Downloading") {
            resume_phases.push("Downloading");
        }
        if text.contains("Phase: Installing") {
            resume_phases.push("Installing");
        }
        assert!(progress.bottom.text().contains("B : Cancel"));
        StepControl::Continue
    });
    fake_dbx.set_reachable(true);

    assert!(resume_phases.contains(&"Downloading"));
    assert!(resume_phases.contains(&"Installing"));
    assert_eq!(
        backend.target.last_installed_bytes.get(&TITLE_A),
        Some(&the_game_cia)
    );
    assert_eq!(
        app.selected_game().unwrap().status,
        LibraryStatus::Installed { version: 3 }
    );
    assert_eq!(app.selected_game().unwrap().staged_bytes, 0);

    // 6. Exercise EVERY `InstallError` human-readable message!
    // (a) `AlreadyInstalled`: press `A` again on `the-game` (now installed v3).
    press_checked(&mut app, PadButton::A, &mut backend, "already installed");
    assert!(
        app.notice().unwrap().contains("Already installed"),
        "got {:?}",
        app.notice()
    );

    // (b) `NoSpace`: move up to `huge-quest` and press `A`.
    press_checked(&mut app, PadButton::Up, &mut backend, "select huge-quest");
    assert_eq!(app.selected_game().unwrap().app_id, "huge-quest");
    press_checked(&mut app, PadButton::A, &mut backend, "install no space");
    assert!(
        app.notice().unwrap().contains("No room on SD card"),
        "got {:?}",
        app.notice()
    );

    // (c) `Source` (offline): move to `demo-quest` (index 0), pick `Dropbox`, take Dropbox down, press `A`.
    while app.selected_game().unwrap().app_id != "demo-quest" {
        press_checked(&mut app, PadButton::Up, &mut backend, "select demo-quest");
    }
    app.set_install_source(InstallSourceChoice::Dropbox);
    fake_dbx.set_reachable(false);
    press_checked(
        &mut app,
        PadButton::A,
        &mut backend,
        "install source offline",
    );
    assert!(
        app.notice().unwrap().contains("offline or unreachable"),
        "got {:?}",
        app.notice()
    );
    fake_dbx.set_reachable(true);

    // (d) `Target` (console AM install service error): inject `fail_write_after = Some(300)` on `demo-quest`.
    backend.target.fail_write_after = Some(300);
    press_checked(&mut app, PadButton::A, &mut backend, "install target error");
    assert!(
        app.notice().unwrap().contains("Install service failed"),
        "got {:?}",
        app.notice()
    );
    backend.target.fail_write_after = None;

    // (e) `Corrupt`: tamper with piece 0 of a corrupt game on Dropbox and attempt install.
    {
        let dbx_pub = open_test_dropbox(&fake_dbx);
        publish_synthetic_3ds_game(
            &dbx_pub,
            "corrupt-quest",
            0x0004_0000_e012_3800,
            1,
            500,
            b"clean-piece-bytes",
            500,
        );
        dbx_pub
            .put(
                "game-files/corrupt-quest/3ds/files/title.cia.000",
                b"tampered-bytes!!!",
                &Precondition::Any,
            )
            .unwrap();
    }
    press_checked(
        &mut app,
        PadButton::Select,
        &mut backend,
        "refresh for corrupt-quest",
    );
    while app.selected_game().unwrap().app_id != "corrupt-quest" {
        press_checked(&mut app, PadButton::Up, &mut backend, "find corrupt-quest");
    }
    press_checked(
        &mut app,
        PadButton::A,
        &mut backend,
        "install corrupt piece",
    );
    assert!(
        app.notice().unwrap().contains("Corrupt piece")
            && app.notice().unwrap().contains("SHA-256"),
        "got {:?}",
        app.notice()
    );

    // (f) `NotPublished` and direct check of all 7 variants in `describe_install_error`.
    assert!(describe_install_error(&InstallError::NotPublished).contains("not published"));
    assert!(describe_install_error(&InstallError::NoSpace {
        need: 20 * 1024 * 1024,
        have: 5 * 1024 * 1024
    })
    .contains("needs 20 MB free"));
    assert!(
        describe_install_error(&InstallError::AlreadyInstalled { version: 4 })
            .contains("Already installed")
    );
    assert!(describe_install_error(&InstallError::Corrupt {
        piece: "title.cia.000".into()
    })
    .contains("Corrupt piece"));
    assert!(describe_install_error(&InstallError::Cancelled).contains("cancelled"));
    assert!(
        describe_install_error(&InstallError::Source("raw-secret".into()))
            .contains("offline or unreachable")
    );
    assert!(
        describe_install_error(&InstallError::Target("raw-secret".into()))
            .contains("Install service failed")
    );

    // 7. Sign out of Google Drive in Settings: deletes `gdrive.token`, updates `clouds.json` to Dropbox-only!
    press_checked(&mut app, PadButton::R, &mut backend, "back to settings");
    assert_eq!(app.tab(), Tab::Settings);
    // Three rows (#398): from wherever the cursor was left, to the top and one down.
    press_checked(&mut app, PadButton::Up, &mut backend, "up to the top");
    press_checked(&mut app, PadButton::Up, &mut backend, "up to the top");
    press_checked(
        &mut app,
        PadButton::Down,
        &mut backend,
        "select google drive row",
    );
    let after_drive_signout = press_checked(
        &mut app,
        PadButton::X,
        &mut backend,
        "sign out google drive",
    );
    assert!(!app.is_drive_signed_in());
    assert!(!paths.drive_token.exists());
    assert!(app.is_dropbox_signed_in());
    assert!(paths.dropbox_token.is_file());
    assert_eq!(
        CloudsSettings::load(&paths.clouds_json).unwrap(),
        CloudsSettings::single(ConsoleCloud::Dropbox)
    );
    assert!(after_drive_signout
        .top
        .text()
        .contains("Google Drive: Signed out"));
}

/// Custom transport planting distinctive secret markers in OAuth tokens, device codes, error
/// bodies, save payloads, and game-file payloads to prove none ever leak onto any rendered screen,
/// notice, or log output.
struct SecretMarkerTransport {
    access_marker: String,
    refresh_marker: String,
    drive_device_code_marker: String,
    drive_access_marker: String,
    drive_refresh_marker: String,
    server_body_marker: String,
    fail_api: AtomicUsize,
}

impl Transport for SecretMarkerTransport {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        if request.url.contains("api.dropboxapi.com/oauth2/token") {
            let body = format!(
                r#"{{"access_token":"{}","token_type":"bearer","expires_in":14400,"refresh_token":"{}"}}"#,
                self.access_marker, self.refresh_marker
            );
            return Ok(Response::new(200, body));
        }
        if request.url.contains("oauth2.googleapis.com/device/code") {
            let body = format!(
                r#"{{"device_code":"{}","user_code":"WXYZ-1234","verification_url":"https://www.google.com/device","expires_in":1800,"interval":1}}"#,
                self.drive_device_code_marker
            );
            return Ok(Response::new(200, body));
        }
        if request.url.contains("oauth2.googleapis.com/token") {
            let body = format!(
                r#"{{"access_token":"{}","token_type":"Bearer","expires_in":3600,"refresh_token":"{}"}}"#,
                self.drive_access_marker, self.drive_refresh_marker
            );
            return Ok(Response::new(200, body));
        }
        if self.fail_api.load(Ordering::Relaxed) > 0 {
            return Ok(Response::new(
                500,
                format!("internal failure holding {}", self.server_body_marker),
            ));
        }
        Ok(Response::new(
            409,
            r#"{"error_summary":"path/not_found/..."}"#,
        ))
    }
}

#[test]
fn app_secrets_verifiers_codes_and_payload_bytes_never_appear_on_screen_logs_or_notices() {
    init_logger();
    let _ = take_logs();
    set_clock(T0);

    let dir = Scratch::new("no-leaks");
    let code_marker = "SECRET_AUTH_CODE_MARKER_9911";
    let access_marker = "SECRET_DBX_ACCESS_TOKEN_8822";
    let refresh_marker = "SECRET_DBX_REFRESH_TOKEN_7733";
    let drive_device_code = "SECRET_DRIVE_DEVICE_CODE_6655";
    let drive_access = "SECRET_DRIVE_ACCESS_TOKEN_5544";
    let drive_refresh = "SECRET_DRIVE_REFRESH_TOKEN_4433";
    let body_marker = "SECRET_HTTP_ERROR_BODY_3322";
    let save_marker = "RAW_SAVE_PAYLOAD_BYTES_2211";
    let game_cia_marker = "RAW_CIA_GAME_PAYLOAD_BYTES_1100";

    let transport = Arc::new(SecretMarkerTransport {
        access_marker: access_marker.into(),
        refresh_marker: refresh_marker.into(),
        drive_device_code_marker: drive_device_code.into(),
        drive_access_marker: drive_access.into(),
        drive_refresh_marker: drive_refresh.into(),
        server_body_marker: body_marker.into(),
        fail_api: AtomicUsize::new(0),
    });

    let mut backend = FakeBackend::new(transport.clone(), transport.clone());
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_A },
        btree(&[("main", save_marker.as_bytes())]),
    );
    backend.titles = vec![ConsoleTitleEntry {
        title_id: TITLE_A,
        name: "the-game".into(),
        extdata_ids: vec![],
    }];

    let mut captured = Vec::<String>::new();
    let mut record_screens = |screens: &Screens, notice: Option<&str>, ctx: &str| {
        assert_screen_bounds(screens, ctx);
        captured.push(screens.top.text());
        captured.push(screens.bottom.text());
        if let Some(n) = notice {
            captured.push(n.to_string());
        }
    };

    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    record_screens(&app.render(), app.notice(), "boot");

    // Open Settings and complete Dropbox PKCE sign-in with planted secret code.
    app.handle_button(PadButton::L, &mut backend);
    record_screens(&app.render(), app.notice(), "settings");

    app.handle_button(PadButton::A, &mut backend);
    record_screens(&app.render(), app.notice(), "dbx signin start");

    app.set_auth_code(code_marker);
    record_screens(&app.render(), app.notice(), "dbx code typed");

    app.handle_button(PadButton::A, &mut backend);
    record_screens(&app.render(), app.notice(), "dbx signin finished");
    assert!(app.is_dropbox_signed_in());

    // Complete Google Drive device-code sign-in with planted secret device code & tokens.
    app.handle_button(PadButton::Down, &mut backend);
    app.handle_button(PadButton::A, &mut backend);
    record_screens(&app.render(), app.notice(), "drive signin start");

    app.handle_button(PadButton::A, &mut backend);
    record_screens(&app.render(), app.notice(), "drive signin finished");
    assert!(app.is_drive_signed_in());

    // Trigger 500 server errors carrying `body_marker` and `game_cia_marker` across Titles & Library.
    transport.fail_api.store(1, Ordering::Relaxed);
    app.handle_button(PadButton::L, &mut backend);
    record_screens(&app.render(), app.notice(), "library error");
    app.handle_button(PadButton::L, &mut backend);
    record_screens(&app.render(), app.notice(), "titles with error");
    app.handle_button(PadButton::A, &mut backend);
    record_screens(&app.render(), app.notice(), "push server error");

    captured.push(describe_install_error(&InstallError::Source(
        game_cia_marker.into(),
    )));
    captured.push(describe_install_error(&InstallError::Target(
        game_cia_marker.into(),
    )));

    let logs = take_logs();
    captured.extend(logs);

    let all_output = captured.join("\n");
    for forbidden in [
        code_marker,
        access_marker,
        refresh_marker,
        drive_device_code,
        drive_access,
        drive_refresh,
        body_marker,
        save_marker,
        game_cia_marker,
        "code_verifier",
    ] {
        assert!(
            !all_output.contains(forbidden),
            "forbidden marker {forbidden:?} leaked into output:\n{all_output}"
        );
    }
}

#[test]
fn app_persists_rotated_refresh_tokens_for_dropbox_and_google_drive_even_on_api_error() {
    set_clock(T0);
    let dir = Scratch::new("token-rotation");
    let paths = AppPaths::under(dir.path());

    let dbx_store = save_relay_3ds::signin::TokenStore::new(&paths.dropbox_token);
    let drv_store = save_relay_3ds::signin::TokenStore::new(&paths.drive_token);
    dbx_store
        .save(&save_relay::creds::Secret::new("initial-dropbox-refresh"))
        .unwrap();
    drv_store
        .save(&save_relay::creds::Secret::new("initial-drive-refresh"))
        .unwrap();
    CloudsSettings::both(ConsoleCloud::Dropbox)
        .save(&paths.clouds_json)
        .unwrap();

    let rotated_dbx = "rotated-dropbox-refresh-v2";
    let rotated_drv = "rotated-drive-refresh-v2";
    let transport = Arc::new(SecretMarkerTransport {
        access_marker: "dbx-access-v2".into(),
        refresh_marker: rotated_dbx.into(),
        drive_device_code_marker: "drv-dev-code".into(),
        drive_access_marker: "drv-access-v2".into(),
        drive_refresh_marker: rotated_drv.into(),
        server_body_marker: "api-failed-after-token-refresh".into(),
        fail_api: AtomicUsize::new(1),
    });

    let mut backend = FakeBackend::new(transport.clone(), transport);
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_A },
        btree(&[("main", b"save-bytes")]),
    );
    backend.titles = vec![ConsoleTitleEntry {
        title_id: TITLE_A,
        name: "the-game".into(),
        extdata_ids: vec![],
    }];

    // Booting refreshes titles across both clouds; even though the subsequent API call returns 500,
    // both rotated refresh tokens must already be persisted atomically in their SD token files.
    let app = App::new(paths.clone(), test_config(), &mut backend);
    check_app_frame(&app, "rotation boot");
    assert_eq!(
        dbx_store.load().unwrap().unwrap().expose(),
        rotated_dbx,
        "rotated Dropbox refresh token must be saved to dropbox.token"
    );
    assert_eq!(
        drv_store.load().unwrap().unwrap().expose(),
        rotated_drv,
        "rotated Google Drive refresh token must be saved to gdrive.token"
    );
    let rendered = format!(
        "{}\n{}",
        app.render().top.text(),
        app.render().bottom.text()
    );
    assert!(!rendered.contains(rotated_dbx) && !rendered.contains(rotated_drv));
}

/// An app signed in to Dropbox whose one title (`TITLE_B`) holds `v1` and has pushed it.
fn synced_title_b(dir: &Scratch, transport: Arc<dyn Transport>) -> (App, FakeBackend) {
    set_clock(T0);
    let mut backend = FakeBackend::new(transport, new_fake_drive());
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_B },
        btree(&[("main", b"v1")]),
    );
    backend.titles = vec![ConsoleTitleEntry {
        title_id: TITLE_B,
        name: "demo-quest".into(),
        extdata_ids: vec![],
    }];
    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    press_checked(&mut app, PadButton::L, &mut backend, "settings");
    press_checked(&mut app, PadButton::A, &mut backend, "start signin");
    app.set_auth_code(SIGN_IN_CODE);
    press_checked(&mut app, PadButton::A, &mut backend, "finish signin");
    press_checked(&mut app, PadButton::R, &mut backend, "titles");
    press_checked(&mut app, PadButton::A, &mut backend, "push v1");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    (app, backend)
}

fn title_b_main(backend: &FakeBackend) -> Vec<u8> {
    backend
        .console
        .files(ArchiveKind::SaveData { title_id: TITLE_B })["main"]
        .clone()
}

/// Every `savedata/main` the service's history holds for `TITLE_B`.
fn history_mains(fake: &Arc<FakeDropbox>) -> Vec<Vec<u8>> {
    let dbx = open_test_dropbox(fake);
    let layout = Layout::new("save-relay").unwrap();
    let id = TitleId::new(TITLE_B).unwrap().game_id();
    dbx.list(&layout.history_dir(&id))
        .unwrap()
        .into_iter()
        .filter_map(|e| {
            let dir = layout.entry_dir(&id, &e.name);
            dbx.get(&format!("{dir}/savedata/main"))
                .ok()
                .map(|(bytes, _)| bytes)
        })
        .collect()
}

/// Fails the first `left` requests once armed.
struct Blip {
    inner: Arc<FakeDropbox>,
    left: AtomicUsize,
}

impl Transport for Blip {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        let failing = self
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        if failing.is_ok() {
            return Err(save_relay::error::Error::Unreachable("blip".into()));
        }
        self.inner.send(request)
    }
}

#[test]
fn a_pull_never_replaces_unsynced_play_whichever_of_its_first_requests_fail() {
    for other_device_pushed in [false, true] {
        for failed in 0..=10 {
            let case = format!("other_device_pushed={other_device_pushed} failed={failed}");
            let dir = Scratch::new("blip");
            let fake = Arc::new(FakeDropbox::new());
            let blip = Arc::new(Blip {
                inner: fake.clone(),
                left: AtomicUsize::new(0),
            });
            let (mut app, mut backend) = synced_title_b(&dir, blip.clone());
            if other_device_pushed {
                push_from_other_device(
                    &fake,
                    dir.path(),
                    "tablet",
                    TITLE_B,
                    "demo-quest",
                    btree(&[("main", b"tablet save")]),
                    None,
                    T0 + 500,
                    T0 + 501,
                );
            }
            backend.console.set_files(
                ArchiveKind::SaveData { title_id: TITLE_B },
                btree(&[("main", b"unsynced play")]),
            );
            set_clock(T0 + 900);
            blip.left.store(failed, Ordering::Relaxed);
            press_checked(&mut app, PadButton::Y, &mut backend, "pull");
            blip.left.store(0, Ordering::Relaxed);

            let now = title_b_main(&backend);
            if other_device_pushed {
                assert!(
                    now == b"unsynced play"
                        || history_mains(&fake).contains(&b"unsynced play".to_vec()),
                    "{case}: unsynced play is gone ({:?})",
                    app.notice()
                );
            } else {
                assert_eq!(now, b"unsynced play".to_vec(), "{case}: {:?}", app.notice());
            }
        }
    }
}

#[test]
fn b_pressed_at_any_frame_of_a_lost_conflict_never_makes_the_older_copy_win() {
    let mut frame = 2;
    loop {
        let dir = Scratch::new("late-b");
        let fake = Arc::new(FakeDropbox::new());
        let (mut app, mut backend) = synced_title_b(&dir, fake.clone());
        backend.console.set_files(
            ArchiveKind::SaveData { title_id: TITLE_B },
            btree(&[("main", b"console older")]),
        );
        push_from_other_device(
            &fake,
            dir.path(),
            "tablet",
            TITLE_B,
            "demo-quest",
            btree(&[("main", b"tablet newer")]),
            None,
            T0 + 500,
            T0 + 501,
        );
        set_clock(T0 + 600);
        let mut seen = 0;
        app.handle_button_with(PadButton::Y, &mut backend, &mut |_| {
            seen += 1;
            if seen == frame {
                StepControl::Cancel
            } else {
                StepControl::Continue
            }
        });
        let cancelled = seen >= frame;
        press_checked(&mut app, PadButton::Y, &mut backend, "pull again");
        assert_eq!(
            title_b_main(&backend),
            b"tablet newer".to_vec(),
            "B at frame {frame}: {:?}",
            app.notice()
        );
        if !cancelled {
            break;
        }
        frame += 1;
    }
    assert!(frame > 3, "the sweep cancelled no transfer step");
}

/// Another device pushes `tablet save` for `TITLE_B` at `at`.
fn tablet_pushes(dir: &Scratch, fake: &Arc<FakeDropbox>, at: u64) {
    push_from_other_device(
        fake,
        dir.path(),
        "tablet",
        TITLE_B,
        "demo-quest",
        btree(&[("main", b"tablet save")]),
        None,
        at,
        at + 1,
    );
}

fn console_plays(backend: &FakeBackend) {
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_B },
        btree(&[("main", b"console save")]),
    );
}

const DAY: u64 = 86_400;

#[test]
fn a_console_left_unsynced_for_days_loses_to_the_newer_save_of_another_device() {
    for button in [PadButton::A, PadButton::Y] {
        let dir = Scratch::new("stale-console");
        let fake = Arc::new(FakeDropbox::new());
        let (mut app, mut backend) = synced_title_b(&dir, fake.clone());
        // Played on the console, never synced; later another device plays and pushes.
        console_plays(&backend);
        tablet_pushes(&dir, &fake, T0 + 3 * DAY);
        set_clock(T0 + 4 * DAY);
        press_checked(&mut app, PadButton::Select, &mut backend, "open the app");
        press_checked(&mut app, button, &mut backend, "sync");

        assert_eq!(title_b_main(&backend), b"tablet save".to_vec());
        assert!(history_mains(&fake).contains(&b"console save".to_vec()));
    }
}

#[test]
fn a_save_changed_after_the_app_saw_the_old_one_wins_over_an_earlier_push() {
    let dir = Scratch::new("later-console");
    let fake = Arc::new(FakeDropbox::new());
    let (mut app, mut backend) = synced_title_b(&dir, fake.clone());
    tablet_pushes(&dir, &fake, T0 + DAY);
    set_clock(T0 + 2 * DAY);
    press_checked(&mut app, PadButton::Select, &mut backend, "old save seen");
    // Then played on the console: its save changed after the tablet's push.
    console_plays(&backend);
    set_clock(T0 + 3 * DAY);
    // A restarted app reads the same record from the card.
    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    press_checked(&mut app, PadButton::A, &mut backend, "push");

    assert_eq!(title_b_main(&backend), b"console save".to_vec());
    assert!(history_mains(&fake).contains(&b"tablet save".to_vec()));
}

#[test]
fn a_save_with_no_trustworthy_time_does_not_win() {
    // No record of this title yet (a new record file), and a console clock that was reset.
    for unset_clock in [false, true] {
        let dir = Scratch::new("no-time");
        let fake = Arc::new(FakeDropbox::new());
        let (mut app, mut backend) = synced_title_b(&dir, fake.clone());
        tablet_pushes(&dir, &fake, T0 + DAY);
        console_plays(&backend);
        if unset_clock {
            set_clock(946_684_800);
        } else {
            fs::remove_file(
                AppPaths::under(dir.path())
                    .store_data
                    .join("3ds-save-seen.json"),
            )
            .unwrap();
            set_clock(T0 + 2 * DAY);
        }
        press_checked(&mut app, PadButton::A, &mut backend, "push");

        assert_eq!(
            title_b_main(&backend),
            b"tablet save".to_vec(),
            "unset_clock={unset_clock}: {:?}",
            app.notice()
        );
        assert!(history_mains(&fake).contains(&b"console save".to_vec()));
    }
}

#[test]
fn a_title_refresh_first_puts_back_the_records_of_a_sync_cut_short() {
    let dir = Scratch::new("cut-short");
    let fake = Arc::new(FakeDropbox::new());
    let (mut app, mut backend) = synced_title_b(&dir, fake.clone());
    console_plays(&backend);
    press_checked(&mut app, PadButton::Select, &mut backend, "refresh");
    assert_eq!(
        app.selected_title().unwrap().status,
        TitleStatus::NewerOnConsole
    );

    // What a sync that began with no last-synced record leaves on the card when the power goes.
    let game_id = TitleId::new(TITLE_B).unwrap().game_id();
    let unfinished = AppPaths::under(dir.path())
        .store_data
        .join("3ds-sync-unfinished")
        .join(format!("{game_id}.json"));
    fs::create_dir_all(unfinished.parent().unwrap()).unwrap();
    fs::write(
        &unfinished,
        r#"{"format":1,"last":null,"session":null,"push_waiting":null}"#,
    )
    .unwrap();

    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    press_checked(&mut app, PadButton::Select, &mut backend, "restart");
    assert_eq!(
        app.selected_title().unwrap().status,
        TitleStatus::BothChanged,
        "the record from before the unfinished sync is the one compared"
    );
    assert!(!unfinished.exists());
}

#[test]
fn a_title_refresh_keeps_the_record_when_the_console_holds_the_save_it_describes() {
    let dir = Scratch::new("cut-short-written");
    let fake = Arc::new(FakeDropbox::new());
    let (mut app, mut backend) = synced_title_b(&dir, fake.clone());
    press_checked(&mut app, PadButton::Select, &mut backend, "refresh");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    let last = AppPaths::under(dir.path())
        .store_data
        .join("last")
        .join(format!("{}.json", TitleId::new(TITLE_B).unwrap().game_id()));
    assert!(last.exists());

    // What a first sync leaves on the card when the power goes right after the service's copy
    // was written to the console: no earlier record, and a write-back that had begun.
    let game_id = TitleId::new(TITLE_B).unwrap().game_id();
    let unfinished = AppPaths::under(dir.path())
        .store_data
        .join("3ds-sync-unfinished")
        .join(format!("{game_id}.json"));
    fs::create_dir_all(unfinished.parent().unwrap()).unwrap();
    fs::write(
        &unfinished,
        r#"{"format":1,"last":null,"session":null,"push_waiting":null}"#,
    )
    .unwrap();
    let writing = unfinished.with_extension("writing");
    fs::write(&writing, b"").unwrap();

    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    press_checked(&mut app, PadButton::Select, &mut backend, "restart");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    assert!(
        last.exists(),
        "the record describes the save the console holds, so it is kept"
    );
    assert!(!unfinished.exists() && !writing.exists());
}

/// Signs the console in to both fake clouds (Dropbox primary) and leaves it on the Titles tab
/// with `the-game` pushed to both as revision 1.
fn console_synced_on_both_clouds(
    dir: &Scratch,
    fake_dbx: &Arc<FakeDropbox>,
    fake_drv: &Arc<FakeDrive>,
) -> (App, FakeBackend) {
    let mut backend = FakeBackend::new(fake_dbx.clone(), fake_drv.clone());
    console_save(&mut backend, b"console-r1");
    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    press_checked(&mut app, PadButton::L, &mut backend, "open settings");
    press_checked(&mut app, PadButton::A, &mut backend, "start dropbox");
    app.set_auth_code(SIGN_IN_CODE);
    press_checked(&mut app, PadButton::A, &mut backend, "finish dropbox");
    press_checked(&mut app, PadButton::Down, &mut backend, "select drive row");
    press_checked(&mut app, PadButton::A, &mut backend, "start drive signin");
    press_checked(&mut app, PadButton::A, &mut backend, "finish drive signin");
    assert!(app.is_dropbox_signed_in() && app.is_drive_signed_in());
    press_checked(&mut app, PadButton::R, &mut backend, "to titles");
    assert_eq!(app.tab(), Tab::Titles);
    press_checked(&mut app, PadButton::A, &mut backend, "push r1 to both");
    assert_eq!(app.notice(), Some("Pushed the-game."));
    (app, backend)
}

/// Host tests meet the rules of the console's card until this is dropped.
struct CardRules(bool);

impl CardRules {
    fn new() -> Self {
        Self(save_relay_3ds::sync::simulate_card_rules(true))
    }
}

impl Drop for CardRules {
    fn drop(&mut self) {
        save_relay_3ds::sync::simulate_card_rules(self.0);
    }
}

/// Every file below `dir` that a finished write or a sign-out should not leave.
fn leftovers(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(leftovers(&path));
        } else if path.extension().is_some_and(|e| e == "tmp" || e == "old") {
            found.push(path);
        }
    }
    found
}

/// #880: on the console's rules (no file modes, locks or times, no rename over a file) a
/// sign-in is stored, a title is pushed twice and a newer save pulled twice, each a success,
/// and sign-out leaves no copy of the sign-in.
#[test]
fn sign_in_push_pull_and_sign_out_work_under_the_cards_rules() {
    let dir = Scratch::new("app-card-rules");
    let fake = Arc::new(FakeDropbox::new());
    let _card = CardRules::new();
    let (mut app, mut backend) = synced_title_b(&dir, fake.clone());

    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_B },
        btree(&[("main", b"v2")]),
    );
    set_clock(T0 + 100);
    press_checked(&mut app, PadButton::A, &mut backend, "push v2");
    assert_eq!(app.notice(), Some("Pushed demo-quest."));
    let times = dir.path().join("data").join("3ds-title-times.json");
    let pushed = fs::read_to_string(&times).unwrap();

    for (at, bytes) in [(T0 + 500, b"tablet 1"), (T0 + 900, b"tablet 2")] {
        // The other device is not a console.
        save_relay_3ds::sync::simulate_card_rules(false);
        push_from_other_device(
            &fake,
            dir.path(),
            "tablet",
            TITLE_B,
            "demo-quest",
            btree(&[("main", bytes)]),
            None,
            at,
            at + 1,
        );
        save_relay_3ds::sync::simulate_card_rules(true);
        set_clock(at + 100);
        press_checked(&mut app, PadButton::Y, &mut backend, "pull");
        assert_eq!(title_b_main(&backend), bytes.to_vec(), "{:?}", app.notice());
        assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    }
    assert_ne!(fs::read_to_string(&times).unwrap(), pushed);
    assert_eq!(leftovers(&dir.path().join("data")), Vec::<PathBuf>::new());

    let token = AppPaths::under(dir.path()).dropbox_token;
    fs::write(
        token.with_file_name(format!(
            ".{}.old",
            token.file_name().unwrap().to_string_lossy()
        )),
        "an old sign-in",
    )
    .unwrap();
    press_checked(&mut app, PadButton::L, &mut backend, "settings");
    press_checked(&mut app, PadButton::X, &mut backend, "sign out");
    assert!(!app.is_dropbox_signed_in(), "{:?}", app.notice());
    assert!(!token.exists());
    assert_eq!(leftovers(token.parent().unwrap()), Vec::<PathBuf>::new());
}

/// #880: a power loss while a token is replaced leaves no token file, with the sign-in in the
/// copies beside it. The next start shows it signed in, and sign-out leaves no copy. A token
/// file that cannot be read shows signed out, and `X` deletes it.
#[test]
fn a_sign_in_cut_short_on_the_card_can_be_signed_out() {
    let _card = CardRules::new();
    for (name, left_beside, signed_in) in [
        ("old", &["old"][..], true),
        ("both", &["old", "tmp"][..], true),
        ("unreadable", &[][..], false),
    ] {
        let dir = Scratch::new(&format!("app-cut-short-{name}"));
        let fake = Arc::new(FakeDropbox::new());
        let (_, mut backend) = synced_title_b(&dir, fake);
        let paths = AppPaths::under(dir.path());
        let token = paths.dropbox_token.clone();
        let whole = fs::read(&token).unwrap();
        fs::remove_file(&token).unwrap();
        for ending in left_beside {
            let file_name = token.file_name().unwrap().to_string_lossy();
            let copy = token.with_file_name(format!(".{file_name}.{ending}"));
            fs::write(copy, &whole).unwrap();
        }
        if left_beside.is_empty() {
            fs::write(&token, &whole[..whole.len() - 2]).unwrap();
        }

        let mut app = App::new(paths, test_config(), &mut backend);
        assert_eq!(app.is_dropbox_signed_in(), signed_in, "{name}");
        press_checked(&mut app, PadButton::L, &mut backend, "settings");
        press_checked(&mut app, PadButton::X, &mut backend, "sign out");
        assert!(!app.is_dropbox_signed_in(), "{name}: {:?}", app.notice());
        assert!(!token.exists(), "{name}");
        assert_eq!(
            leftovers(token.parent().unwrap()),
            Vec::<PathBuf>::new(),
            "{name}"
        );
    }
}

/// A plain `fs::rename` passes every host test and has no answer to a card that refuses one, so
/// each file this crate replaces goes through `sync::rename_atomic`. `install.rs` moves a
/// verified piece to a name of its own and is not such a file.
#[test]
fn no_state_file_is_replaced_with_a_plain_rename() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut pending = vec![src.clone()];
    let mut seen = 0;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            seen += 1;
            let text = fs::read_to_string(&path).unwrap();
            let plain = text
                .lines()
                .filter(|l| !l.trim_start().starts_with("//") && l.contains("fs::rename("))
                .count();
            let allowed = usize::from(path == src.join("install.rs"));
            assert_eq!(
                plain,
                allowed,
                "{}: use sync::rename_atomic",
                path.display()
            );
        }
    }
    assert!(seen > 5, "the crate's sources were not found");
}

/// The console's save of `the-game` holds `bytes` now.
fn console_save(backend: &mut FakeBackend, bytes: &[u8]) {
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_A },
        btree(&[("main", bytes)]),
    );
    backend.titles = vec![ConsoleTitleEntry {
        title_id: TITLE_A,
        name: "the-game".into(),
        extdata_ids: vec![],
    }];
}

fn console_main_save(backend: &FakeBackend) -> Vec<u8> {
    backend
        .console
        .files(ArchiveKind::SaveData { title_id: TITLE_A })
        .get("main")
        .cloned()
        .unwrap_or_default()
}

/// The console pushed revisions 2 and 3 to Google Drive while Dropbox was down. Then Drive goes
/// down, Dropbox (still at revision 1) comes back, and a tablet pushes `tablet_bytes` there as
/// its revision 2. The console's save is unchanged since its last sync.
fn dropbox_holds_another_revision_two(
    dir: &Scratch,
    fake_dbx: &Arc<FakeDropbox>,
    fake_drv: &Arc<FakeDrive>,
    tablet_bytes: &[u8],
    tablet_saved_at: u64,
) -> (App, FakeBackend) {
    let (mut app, mut backend) = console_synced_on_both_clouds(dir, fake_dbx, fake_drv);
    fake_dbx.set_reachable(false);
    for (bytes, at) in [
        (&b"console-r2"[..], T0 + 100),
        (&b"console-r3"[..], T0 + 200),
    ] {
        console_save(&mut backend, bytes);
        app.refresh_titles(&mut backend);
        set_clock(at + 5);
        press_checked(&mut app, PadButton::A, &mut backend, "push to drive only");
        assert_eq!(app.notice(), Some("Pushed the-game."));
    }
    fake_drv.set_reachable(false);
    fake_dbx.set_reachable(true);
    push_from_other_device(
        fake_dbx,
        dir.path(),
        "tablet",
        TITLE_A,
        "the-game",
        btree(&[("main", tablet_bytes)]),
        None,
        tablet_saved_at,
        tablet_saved_at + 5,
    );
    set_clock(T0 + 600);
    app.refresh_titles(&mut backend);
    (app, backend)
}

/// #852: the reachable cloud holds another device's newer save under a revision number this
/// console already passed. A pull settles it by the newest-wins rule and takes the newer save.
#[test]
fn a_pull_takes_a_newer_save_from_a_cloud_whose_revision_number_is_behind() {
    init_logger();
    set_clock(T0);
    let dir = Scratch::new("behind-newer");
    let (fake_dbx, fake_drv) = (Arc::new(FakeDropbox::new()), new_fake_drive());
    let (mut app, mut backend) =
        dropbox_holds_another_revision_two(&dir, &fake_dbx, &fake_drv, b"tablet-newer", T0 + 500);

    press_checked(&mut app, PadButton::Y, &mut backend, "pull");

    assert_eq!(console_main_save(&backend), b"tablet-newer");
    let notice = app.notice().unwrap_or_default().to_string();
    assert!(
        notice.starts_with("Both sides changed: kept the other copy, restore it from "),
        "{notice}"
    );
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);

    // Google Drive comes back with the console's older revision 3: the newer save stays.
    fake_drv.set_reachable(true);
    set_clock(T0 + 700);
    press_checked(
        &mut app,
        PadButton::Y,
        &mut backend,
        "pull with both clouds",
    );
    assert_eq!(console_main_save(&backend), b"tablet-newer");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
}

/// #852: the same state, but the other device's save is older than the console's. The pull keeps
/// the console's save and publishes it; the older one stays in the history.
#[test]
fn a_pull_keeps_the_console_save_when_the_cloud_that_is_behind_holds_an_older_one() {
    init_logger();
    set_clock(T0);
    let dir = Scratch::new("behind-older");
    let (fake_dbx, fake_drv) = (Arc::new(FakeDropbox::new()), new_fake_drive());
    let (mut app, mut backend) =
        dropbox_holds_another_revision_two(&dir, &fake_dbx, &fake_drv, b"tablet-older", T0 + 50);

    press_checked(&mut app, PadButton::Y, &mut backend, "pull");

    assert_eq!(console_main_save(&backend), b"console-r3");
    let notice = app.notice().unwrap_or_default().to_string();
    assert!(
        notice.starts_with("Both sides changed: kept the other copy, restore it from "),
        "{notice}"
    );
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);

    // Google Drive comes back with the same save as revision 3: nothing replaces it.
    fake_drv.set_reachable(true);
    set_clock(T0 + 700);
    press_checked(
        &mut app,
        PadButton::Y,
        &mut backend,
        "pull with both clouds",
    );
    assert_eq!(console_main_save(&backend), b"console-r3");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
}

/// How many titles the card holds a last-synced record for.
fn last_synced_records(dir: &Scratch) -> usize {
    fs::read_dir(dir.path().join("data").join("last")).map_or(0, |entries| entries.count())
}

/// #398: switching services starts fresh. The records a console kept of Dropbox's entries say
/// nothing about Google Drive's, so they are dropped when it signs in to Google Drive alone.
#[test]
fn a_console_moved_from_dropbox_to_google_drive_drops_its_last_synced_records() {
    move_from_dropbox_to_google_drive("app-switch-dropbox-to-drive");
}

/// #398: the console's card may refuse a rename over an existing file. The move still starts
/// fresh and syncs, with the services file already there from the first sign-in, and the save
/// times written before are replaced too. The second push of the same title replaces the
/// last-synced record the first one wrote: that file is the core's, not this crate's.
#[test]
fn a_move_to_another_service_works_on_a_card_that_refuses_a_rename_over_a_file() {
    let _card = CardRules::new();
    let dir = move_from_dropbox_to_google_drive("app-switch-refused-rename");
    let services = dir.path().join("data").join("3ds-records-services.json");
    let noted = fs::read_to_string(&services).unwrap();
    assert!(
        noted.contains("gdrive") && !noted.contains("dropbox"),
        "{noted}"
    );
    assert!(!services.with_extension("json.tmp").exists());

    let mut backend = FakeBackend::new(Arc::new(FakeDropbox::new()), new_fake_drive());
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_B },
        btree(&[("main", b"v1")]),
    );
    backend.titles = vec![ConsoleTitleEntry {
        title_id: TITLE_B,
        name: "demo-quest".into(),
        extdata_ids: vec![],
    }];
    let times = dir.path().join("data").join("3ds-title-times.json");
    let before = fs::read_to_string(&times).unwrap();
    set_clock(T0 + 500);
    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    assert!(app.is_drive_signed_in(), "{:?}", app.notice());
    press_checked(&mut app, PadButton::A, &mut backend, "push to drive");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    assert_eq!(app.notice(), Some("Pushed demo-quest."));
    assert_ne!(fs::read_to_string(&times).unwrap(), before);

    assert_eq!(last_synced_records(&dir), 1);
    let last_dir = dir.path().join("data").join("last");
    let last = fs::read_dir(&last_dir).unwrap().next().unwrap().unwrap();
    let first_record = fs::read_to_string(last.path()).unwrap();
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_B },
        btree(&[("main", b"v2")]),
    );
    set_clock(T0 + 600);
    press_checked(&mut app, PadButton::A, &mut backend, "second push to drive");
    assert_eq!(app.notice(), Some("Pushed demo-quest."));
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    assert_ne!(fs::read_to_string(last.path()).unwrap(), first_record);
    let left: Vec<_> = fs::read_dir(&last_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, [last.file_name()], "no temporary file is left");
}

/// #398: a damaged services file does not say that the records are Dropbox's, so they are not
/// trusted as those of a card from before the file are. The console starts fresh, and its
/// unpushed save, now a first-sync conflict, is kept in the history.
#[test]
fn a_damaged_services_file_on_a_dropbox_console_starts_fresh_and_keeps_the_save() {
    let dir = Scratch::new("app-damaged-services");
    let fake = Arc::new(FakeDropbox::new());
    let (_, mut backend) = synced_title_b(&dir, fake.clone());
    let services = dir.path().join("data").join("3ds-records-services.json");
    let noted = fs::read(&services).unwrap();
    fs::write(&services, b"[\"dropb").unwrap();
    backend.console.set_files(
        ArchiveKind::SaveData { title_id: TITLE_B },
        btree(&[("main", b"unpushed")]),
    );
    set_clock(T0 + 500);

    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    assert_eq!(fs::read(&services).unwrap(), noted);
    assert_eq!(last_synced_records(&dir), 0);
    assert_eq!(
        app.selected_title().unwrap().status,
        TitleStatus::BothChanged
    );
    press_checked(&mut app, PadButton::A, &mut backend, "push");
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);
    assert!(
        history_mains(&fake).contains(&b"unpushed".to_vec()),
        "{:?}",
        app.notice()
    );
}

fn move_from_dropbox_to_google_drive(name: &str) -> Scratch {
    let dir = Scratch::new(name);
    let (mut app, mut backend) = synced_title_b(&dir, Arc::new(FakeDropbox::new()));
    assert_eq!(last_synced_records(&dir), 1);

    press_checked(&mut app, PadButton::L, &mut backend, "settings");
    press_checked(&mut app, PadButton::Up, &mut backend, "dropbox row");
    press_checked(&mut app, PadButton::Up, &mut backend, "dropbox row");
    press_checked(&mut app, PadButton::X, &mut backend, "sign out of dropbox");
    assert!(!app.is_dropbox_signed_in());
    app.refresh_titles(&mut backend);
    assert_eq!(
        last_synced_records(&dir),
        1,
        "signed out, the records wait for the same service"
    );

    press_checked(&mut app, PadButton::Down, &mut backend, "drive row");
    press_checked(&mut app, PadButton::A, &mut backend, "start drive signin");
    press_checked(&mut app, PadButton::A, &mut backend, "finish drive signin");
    assert!(app.is_drive_signed_in(), "{:?}", app.notice());
    assert_eq!(last_synced_records(&dir), 0);
    press_checked(&mut app, PadButton::R, &mut backend, "titles");
    assert_eq!(
        app.selected_title().unwrap().status,
        TitleStatus::NewerOnConsole
    );
    dir
}

/// The mirror holds the same entries on both clouds, so signing out of one of two keeps the
/// records, and so does a restart.
#[test]
fn signing_out_of_one_of_two_clouds_keeps_the_last_synced_records() {
    let dir = Scratch::new("app-switch-one-of-two");
    let fake_dbx = Arc::new(FakeDropbox::new());
    let fake_drv = new_fake_drive();
    let (mut app, mut backend) = console_synced_on_both_clouds(&dir, &fake_dbx, &fake_drv);
    assert_eq!(last_synced_records(&dir), 1);

    press_checked(&mut app, PadButton::L, &mut backend, "settings");
    press_checked(&mut app, PadButton::Up, &mut backend, "dropbox row");
    press_checked(&mut app, PadButton::Up, &mut backend, "dropbox row");
    press_checked(&mut app, PadButton::X, &mut backend, "sign out of dropbox");
    assert!(!app.is_dropbox_signed_in() && app.is_drive_signed_in());
    let mut app = App::new(AppPaths::under(dir.path()), test_config(), &mut backend);
    assert_eq!(last_synced_records(&dir), 1);
    assert_eq!(app.selected_title().unwrap().status, TitleStatus::InSync);

    // Dropbox alone afterwards is another service than the one the records are kept for now.
    press_checked(&mut app, PadButton::L, &mut backend, "settings");
    press_checked(&mut app, PadButton::Down, &mut backend, "drive row");
    press_checked(&mut app, PadButton::X, &mut backend, "sign out of drive");
    press_checked(&mut app, PadButton::Up, &mut backend, "dropbox row");
    press_checked(&mut app, PadButton::A, &mut backend, "start dropbox");
    app.set_auth_code(SIGN_IN_CODE);
    press_checked(&mut app, PadButton::A, &mut backend, "finish dropbox");
    assert!(app.is_dropbox_signed_in(), "{:?}", app.notice());
    assert_eq!(last_synced_records(&dir), 0);
}
