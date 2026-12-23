//! Host tests for Nextcloud on the console (#398): the sign-in, the account file, and title push
//! and pull through [`App`] against a small stateful WebDAV server in memory. Every title, user
//! name and password here is invented.

mod support;

use log::{LevelFilter, Log, Metadata, Record};
use save_relay::creds::Secret;
use save_relay::http::{Request, Response, Transport};
use save_relay::local::LocalStore;
use save_relay::platform::AppDirs;
use save_relay::remote::{Precondition, Remote};
use save_relay_3ds::app::{
    App, AppConfig, AppPaths, ConsoleBackend, ConsoleTitleEntry, NextcloudField, PadButton,
    Screens, StepControl, Tab, TitleStatus, BOTTOM_COLS, SCREEN_LINES, TOP_COLS,
};
use save_relay_3ds::install::InstallTarget;
use save_relay_3ds::nextcloud_signin::{sign_in, NextcloudAccount, NextcloudStore};
use save_relay_3ds::sync::{
    ArchiveKind, CloudsSettings, Console, ConsoleCloud, FileInfo, SaveArchive,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use support::MemArchive;

const TITLE: u64 = 0x0004_0000_e045_6700;
const SERVER: &str = "https://cloud.example.test";
const USER: &str = "player";
const PASSWORD: &str = "Synth-etic App9-pass";
/// `Basic base64("player:Synth-etic App9-pass")`.
const AUTH: &str = "Basic cGxheWVyOlN5bnRoLWV0aWMgQXBwOS1wYXNz";
const T0: u64 = 1_793_476_260;

thread_local! {
    static NOW: Cell<u64> = const { Cell::new(T0) };
}

fn clock() -> u64 {
    NOW.get()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sr-3ds-nextcloud-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static LOG_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl Log for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &Record<'_>) {
        LOG_LINES.lock().unwrap().push(record.args().to_string());
    }
    fn flush(&self) {}
}

fn capture_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        log::set_logger(&Capture).unwrap();
        log::set_max_level(LevelFilter::Trace);
    });
}

/// The files and folders of one account, by path under the files root (`""` is the root).
struct Dav {
    /// The server's address, without a trailing `/`.
    server: &'static str,
    /// The URL path the server is mounted under, `""` or `/folder`.
    mount: &'static str,
    files: BTreeMap<String, (Vec<u8>, String)>,
    dirs: BTreeSet<String>,
    writes: u64,
    requests: Vec<String>,
    /// Answer this many more requests, then fail as if Wi-Fi dropped.
    budget: Option<usize>,
}

struct FakeDav(Mutex<Dav>);

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn decode(text: &str) -> String {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

impl FakeDav {
    fn new() -> Arc<Self> {
        Self::mounted("")
    }

    fn mounted(mount: &'static str) -> Arc<Self> {
        Self::serving(SERVER, mount)
    }

    /// Another server, at its own address.
    fn at(server: &'static str) -> Arc<Self> {
        Self::serving(server, "")
    }

    fn serving(server: &'static str, mount: &'static str) -> Arc<Self> {
        Arc::new(FakeDav(Mutex::new(Dav {
            server,
            mount,
            files: BTreeMap::new(),
            dirs: BTreeSet::from([String::new()]),
            writes: 0,
            requests: Vec::new(),
            budget: None,
        })))
    }

    fn requests(&self) -> Vec<String> {
        self.0.lock().unwrap().requests.clone()
    }

    fn set_budget(&self, budget: Option<usize>) {
        self.0.lock().unwrap().budget = budget;
    }

    fn file_contents(&self) -> Vec<(String, Vec<u8>)> {
        let dav = self.0.lock().unwrap();
        dav.files
            .iter()
            .map(|(path, (bytes, _))| (path.clone(), bytes.clone()))
            .collect()
    }
}

impl Dav {
    fn root(&self) -> String {
        format!("{}/remote.php/dav/files/{USER}/", self.mount)
    }

    fn path_of(&self, url: &str) -> String {
        let prefix = format!("{}{}", self.server, self.root());
        let rest = url
            .strip_prefix(&prefix)
            .expect("a URL under the files root");
        decode(rest.trim_end_matches('/'))
    }

    fn item(&self, path: &str) -> String {
        let is_dir = self.dirs.contains(path);
        let slash = if is_dir && !path.is_empty() { "/" } else { "" };
        let kind = if is_dir { "<d:collection/>" } else { "" };
        let props = self
            .files
            .get(path)
            .map_or_else(String::new, |(bytes, etag)| {
                format!(
                    "<d:getcontentlength>{}</d:getcontentlength><d:getetag>{etag}</d:getetag>",
                    bytes.len()
                )
            });
        format!(
            "<d:response><d:href>{}{path}{slash}</d:href><d:propstat><d:prop>\
             <d:resourcetype>{kind}</d:resourcetype>{props}</d:prop></d:propstat></d:response>",
            self.root()
        )
    }

    fn exists(&self, path: &str) -> bool {
        self.dirs.contains(path) || self.files.contains_key(path)
    }

    fn write(&mut self, path: String, bytes: Vec<u8>) -> String {
        self.writes += 1;
        let etag = format!("\"v{}\"", self.writes);
        self.files.insert(path, (bytes, etag.clone()));
        etag
    }

    /// `from` and everything under it, renamed to start with `to`.
    fn under(&self, from: &str, to: &str) -> Vec<(String, String)> {
        self.dirs
            .iter()
            .chain(self.files.keys())
            .filter_map(|p| {
                let rest = p.strip_prefix(from)?;
                (rest.is_empty() || rest.starts_with('/'))
                    .then(|| (p.clone(), format!("{to}{rest}")))
            })
            .collect()
    }

    fn handle(&mut self, request: &Request) -> Response {
        if request.header_value("Authorization") != Some(AUTH) {
            return Response::new(401, "");
        }
        let path = self.path_of(&request.url);
        match request.method.as_str() {
            "PROPFIND" => {
                if !self.exists(&path) {
                    return Response::new(404, "");
                }
                let mut body = self.item(&path);
                if request.header_value("Depth") == Some("1") {
                    for child in self.dirs.iter().chain(self.files.keys()) {
                        if !child.is_empty() && parent(child) == path {
                            body.push_str(&self.item(child));
                        }
                    }
                }
                Response::new(
                    207,
                    format!("<d:multistatus xmlns:d=\"DAV:\">{body}</d:multistatus>"),
                )
            }
            "GET" => match self.files.get(&path) {
                Some((bytes, etag)) => Response::new(200, bytes.clone()).header("ETag", etag),
                None => Response::new(404, ""),
            },
            "PUT" => {
                let current = self.files.get(&path).map(|(_, etag)| etag.clone());
                let stale = request
                    .header_value("If-Match")
                    .is_some_and(|want| current.as_deref() != Some(want));
                if stale || (request.header_value("If-None-Match").is_some() && current.is_some()) {
                    return Response::new(412, "");
                }
                if !self.dirs.contains(parent(&path)) {
                    return Response::new(404, "");
                }
                let etag = self.write(path, request.body.clone());
                Response::new(201, "").header("ETag", &etag)
            }
            "MKCOL" => {
                if self.exists(&path) {
                    Response::new(405, "")
                } else if !self.dirs.contains(parent(&path)) {
                    Response::new(409, "")
                } else {
                    self.dirs.insert(path);
                    Response::new(201, "")
                }
            }
            "COPY" | "MOVE" => {
                let to = self.path_of(request.header_value("Destination").unwrap());
                if !self.exists(&path) {
                    return Response::new(404, "");
                }
                if self.exists(&to) {
                    return Response::new(412, "");
                }
                if !self.dirs.contains(parent(&to)) {
                    return Response::new(409, "");
                }
                for (old, new) in self.under(&path, &to) {
                    if self.dirs.contains(&old) {
                        self.dirs.insert(new);
                    } else {
                        let bytes = self.files[&old].0.clone();
                        self.write(new, bytes);
                    }
                    if request.method == "MOVE" {
                        self.dirs.remove(&old);
                        self.files.remove(&old);
                    }
                }
                Response::new(201, "")
            }
            "DELETE" => {
                if !self.exists(&path) {
                    return Response::new(404, "");
                }
                for (old, _) in self.under(&path, "") {
                    self.dirs.remove(&old);
                    self.files.remove(&old);
                }
                Response::new(204, "")
            }
            _ => Response::new(405, ""),
        }
    }
}

impl Transport for FakeDav {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        let mut dav = self.0.lock().unwrap();
        dav.requests
            .push(format!("{} {}", request.method, request.url));
        if let Some(left) = &mut dav.budget {
            if *left == 0 {
                return Err(save_relay::Error::Unreachable("Wi-Fi dropped".into()));
            }
            *left -= 1;
        }
        Ok(dav.handle(request))
    }
}

#[derive(Default)]
struct MemConsole(RefCell<BTreeMap<String, Rc<MemArchive>>>);

struct Handle(Rc<MemArchive>);

impl SaveArchive for Handle {
    fn list_files(&self) -> io::Result<Vec<FileInfo>> {
        self.0.list_files()
    }
    fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
        self.0.read_file(rel)
    }
    fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()> {
        self.0.write_file(rel, data)
    }
    fn delete_file(&self, rel: &str) -> io::Result<()> {
        self.0.delete_file(rel)
    }
    fn commit(&self) -> io::Result<()> {
        self.0.commit()
    }
}

impl MemConsole {
    fn archive(&self, kind: ArchiveKind) -> Rc<MemArchive> {
        self.0
            .borrow_mut()
            .entry(format!("{kind:?}"))
            .or_insert_with(|| Rc::new(MemArchive::new(BTreeMap::new())))
            .clone()
    }
}

impl Console for MemConsole {
    fn open(&self, kind: ArchiveKind) -> io::Result<Box<dyn SaveArchive>> {
        Ok(Box::new(Handle(self.archive(kind))))
    }
}

/// A cloud with no server in these tests: every request fails as if Wi-Fi were off.
struct OutOfReach;

impl Transport for OutOfReach {
    fn send(&self, _: &Request) -> save_relay::Result<Response> {
        Err(save_relay::Error::Unreachable("no such server".into()))
    }
}

struct Backend {
    dav: Arc<FakeDav>,
    console: MemConsole,
}

impl ConsoleBackend for Backend {
    fn clock(&self) -> save_relay::stamp::Clock {
        clock
    }
    fn sleep(&self, _secs: u64) {}
    fn transport_for(&self, cloud: ConsoleCloud) -> save_relay::Result<Arc<dyn Transport>> {
        // Only Nextcloud has a server here: the other clouds are out of reach.
        if cloud != ConsoleCloud::Nextcloud {
            return Ok(Arc::new(OutOfReach));
        }
        Ok(self.dav.clone())
    }
    fn list_titles(&self) -> Vec<ConsoleTitleEntry> {
        vec![ConsoleTitleEntry {
            title_id: TITLE,
            name: "demo-quest".into(),
            extdata_ids: vec![],
        }]
    }
    fn console(&self) -> &dyn Console {
        &self.console
    }
    fn install_target(&mut self) -> save_relay::Result<&mut dyn InstallTarget> {
        Err(save_relay::Error::Io("no install service".into()))
    }
}

/// One console with its own SD card, signed out.
struct Handheld {
    dir: Scratch,
    backend: Backend,
    app: App,
    /// Every screen drawn.
    seen: Vec<String>,
}

fn config(device: &str) -> AppConfig {
    AppConfig {
        device: device.into(),
        ..AppConfig::default()
    }
}

fn bounds(screens: &Screens) {
    for (screen, cols) in [(&screens.top, TOP_COLS), (&screens.bottom, BOTTOM_COLS)] {
        assert!(screen.lines.len() <= SCREEN_LINES);
        for line in &screen.lines {
            assert!(line.chars().count() <= cols, "{line:?}");
        }
    }
}

impl Handheld {
    fn new(dav: &Arc<FakeDav>, device: &str, save: &[(&str, &[u8])]) -> Self {
        let dir = Scratch::new(device);
        let mut backend = Backend {
            dav: dav.clone(),
            console: MemConsole::default(),
        };
        let archive = backend
            .console
            .archive(ArchiveKind::SaveData { title_id: TITLE });
        for (path, data) in save {
            archive.write_file(path, data).unwrap();
        }
        let app = App::new(AppPaths::under(&dir.0), config(device), &mut backend);
        Handheld {
            dir,
            backend,
            app,
            seen: Vec::new(),
        }
    }

    fn look(&mut self) -> Screens {
        let screens = self.app.render();
        bounds(&screens);
        self.seen.push(screens.top.text());
        self.seen.push(screens.bottom.text());
        screens
    }

    fn press(&mut self, button: PadButton) -> Screens {
        self.app.handle_button(button, &mut self.backend);
        self.look()
    }

    /// From any tab to Settings, with the cursor on the Nextcloud row.
    fn open_nextcloud_row(&mut self) {
        while self.app.tab() != Tab::Settings {
            self.press(PadButton::R);
        }
        self.press(PadButton::Down);
        self.press(PadButton::Down);
    }

    fn sign_in(&mut self, password: &str) {
        self.sign_in_at(SERVER, password);
    }

    fn sign_in_at(&mut self, server: &str, password: &str) {
        self.open_nextcloud_row();
        self.press(PadButton::A);
        assert!(self.app.is_nextcloud_signin_open());
        for text in [server, USER, password] {
            self.app.set_nextcloud_field(text);
            self.look();
        }
        self.press(PadButton::A);
    }

    fn titles(&mut self) {
        // An open sign-in screen keeps the tab, so the loop would never end.
        assert!(
            !self.app.is_nextcloud_signin_open(),
            "{:?}",
            self.app.notice()
        );
        while self.app.tab() != Tab::Titles {
            self.press(PadButton::R);
        }
    }

    fn save(&self) -> BTreeMap<String, Vec<u8>> {
        self.backend
            .console
            .archive(ArchiveKind::SaveData { title_id: TITLE })
            .files()
    }

    fn play(&self, data: &[u8]) {
        self.backend
            .console
            .archive(ArchiveKind::SaveData { title_id: TITLE })
            .write_file("main", data)
            .unwrap();
    }

    fn status(&self) -> TitleStatus {
        self.app.selected_title().unwrap().status.clone()
    }

    fn paths(&self) -> AppPaths {
        AppPaths::under(&self.dir.0)
    }
}

#[test]
fn one_console_pushes_over_nextcloud_and_a_second_pulls() {
    NOW.set(T0);
    let dav = FakeDav::new();
    let mut first = Handheld::new(&dav, "first-3ds", &[("main", b"slot-1"), ("sub/b", b"two")]);
    first.sign_in(PASSWORD);
    assert!(
        first.app.is_nextcloud_signed_in(),
        "{:?}",
        first.app.notice()
    );
    assert_eq!(
        first.app.clouds_settings(),
        &CloudsSettings::single(ConsoleCloud::Nextcloud)
    );
    first.titles();
    assert_eq!(first.status(), TitleStatus::NewerOnConsole);
    first.press(PadButton::A);
    assert_eq!(
        first.status(),
        TitleStatus::InSync,
        "{:?}",
        first.app.notice()
    );

    let mut second = Handheld::new(&dav, "second-3ds", &[]);
    second.sign_in(PASSWORD);
    second.titles();
    assert_eq!(second.status(), TitleStatus::NewerOnService);
    second.press(PadButton::Y);
    assert_eq!(
        second.status(),
        TitleStatus::InSync,
        "{:?}",
        second.app.notice()
    );
    assert_eq!(second.save(), first.save());
    assert!(second.look().top.text().contains("Nextcloud"));
}

#[test]
fn on_a_conflict_the_newer_save_wins_and_the_loser_stays_in_history() {
    NOW.set(T0);
    let dav = FakeDav::new();
    let mut first = Handheld::new(&dav, "first-3ds", &[("main", b"base")]);
    first.sign_in(PASSWORD);
    first.titles();
    first.press(PadButton::A);
    let mut second = Handheld::new(&dav, "second-3ds", &[]);
    second.sign_in(PASSWORD);
    second.titles();
    second.press(PadButton::Y);

    NOW.set(T0 + 100);
    second.play(b"older play");
    second.press(PadButton::Select);
    NOW.set(T0 + 200);
    first.play(b"newer play");
    first.press(PadButton::A);

    NOW.set(T0 + 300);
    second.press(PadButton::Y);
    assert_eq!(
        second.save()["main"],
        b"newer play",
        "{:?}",
        second.app.notice()
    );
    assert!(second.app.notice().unwrap().contains("restore it from"));
    assert!(dav
        .file_contents()
        .iter()
        .any(|(path, bytes)| path.contains("/history/") && bytes == b"older play"));
}

#[test]
fn a_subfolder_install_syncs_too() {
    NOW.set(T0);
    let dav = FakeDav::mounted("/nextcloud");
    let dir = Scratch::new("subfolder");
    let store = NextcloudStore::new(dir.0.join("nextcloud.token"));
    let account =
        NextcloudAccount::new(&format!("{SERVER}/nextcloud/"), USER, Secret::new(PASSWORD))
            .unwrap();
    sign_in(&account, dav.clone(), &store).unwrap();

    let mut first = Handheld::new(&dav, "first-3ds", &[("main", b"one")]);
    fs::copy(dir.0.join("nextcloud.token"), first.paths().nextcloud_token).unwrap();
    first.titles();
    first.press(PadButton::Select);
    for round in [b"two".as_slice(), b"three"] {
        NOW.set(NOW.get() + 100);
        first.press(PadButton::A);
        assert_eq!(
            first.status(),
            TitleStatus::InSync,
            "{:?}",
            first.app.notice()
        );
        first.play(round);
        first.press(PadButton::Select);
    }
}

#[test]
fn an_interrupted_pull_leaves_no_partial_save() {
    NOW.set(T0);
    let dav = FakeDav::new();
    let mut first = Handheld::new(
        &dav,
        "first-3ds",
        &[("main", b"new-a"), ("other", b"new-b")],
    );
    first.sign_in(PASSWORD);
    first.titles();
    first.press(PadButton::A);

    let whole = first.save();
    for answered in 0.. {
        let mut second = Handheld::new(&dav, "second-3ds", &[]);
        second.sign_in(PASSWORD);
        second.titles();
        dav.set_budget(Some(answered));
        second.press(PadButton::Y);
        dav.set_budget(None);
        let got = second.save();
        assert!(
            got.is_empty() || got == whole,
            "after {answered} answers: {got:?}"
        );
        assert!(!second
            .paths()
            .sync_staging
            .join("00040000e0456700")
            .exists());
        if got == whole {
            assert!(answered > 2);
            break;
        }
        assert!(answered < 200, "the pull never finished");
    }

    // `B` part way through leaves the save alone as well.
    let mut third = Handheld::new(&dav, "third-3ds", &[]);
    third.sign_in(PASSWORD);
    third.titles();
    let mut frames = 0;
    third
        .app
        .handle_button_with(PadButton::Y, &mut third.backend, &mut |screens| {
            bounds(screens);
            frames += 1;
            if frames > 3 {
                StepControl::Cancel
            } else {
                StepControl::Continue
            }
        });
    assert!(third.save().is_empty());
    assert!(third.app.notice().unwrap().contains("cancelled"));
}

#[test]
fn a_refused_password_stores_nothing_and_keeps_the_address() {
    let dav = FakeDav::new();
    let mut console = Handheld::new(&dav, "first-3ds", &[("main", b"one")]);
    console.sign_in("wrong-pass-word");
    assert!(!console.app.is_nextcloud_signed_in());
    assert!(console.app.is_nextcloud_signin_open());
    assert!(!console.paths().nextcloud_token.exists());
    assert!(!console.paths().clouds_json.exists());
    assert!(console
        .app
        .notice()
        .unwrap()
        .contains("refused the user name or app password"));
    let screen = console.look().top.text();
    assert!(
        screen.contains(SERVER) && screen.contains("(empty)"),
        "{screen}"
    );
    assert_eq!(
        console.app.nextcloud_field(),
        Some(NextcloudField::Password)
    );
    assert_eq!(dav.requests().len(), 1);

    console.app.set_nextcloud_field(PASSWORD);
    console.press(PadButton::A);
    assert!(console.app.is_nextcloud_signed_in());
}

#[test]
fn addresses_that_are_not_plain_https_are_refused_before_any_request() {
    let dav = FakeDav::new();
    let mut console = Handheld::new(&dav, "first-3ds", &[]);
    console.open_nextcloud_row();
    console.press(PadButton::A);
    for server in [
        "http://cloud.example.test",
        "http://192.168.1.10",
        "http://127.0.0.1:8080",
        "cloud.example.test",
        "https://",
        "https://:443",
        "https://player:secret-in-url@cloud.example.test",
        "https://cloud.example.test/?a=1",
        "https://cloud.example.test/#top",
        "https://cloud.example.test/a\r\nX: y",
        "https://cloud.exa\0mple.test",
        "https://cloud example.test",
    ] {
        console.press(PadButton::Up);
        console.press(PadButton::Up);
        for text in [server, USER, PASSWORD] {
            console.app.set_nextcloud_field(text);
        }
        console.press(PadButton::A);
        assert!(!console.app.is_nextcloud_signed_in(), "{server:?}");
        let notice = console.app.notice().unwrap().to_string();
        assert!(!notice.contains("secret-in-url"), "{notice}");
        assert!(!notice.contains(PASSWORD), "{notice}");
    }
    assert!(dav.requests().is_empty(), "{:?}", dav.requests());
    assert!(!console.paths().nextcloud_token.exists());

    for user in ["", "a/b", "a:b", "..", "a\nb"] {
        assert!(NextcloudAccount::new(SERVER, user, Secret::new(PASSWORD)).is_err());
    }
    for password in ["", "a\nb"] {
        assert!(NextcloudAccount::new(SERVER, USER, Secret::new(password)).is_err());
    }
}

#[test]
fn the_account_file_is_private_and_a_cut_off_one_is_not_read() {
    let dir = Scratch::new("file");
    let path = dir.0.join("nextcloud.token");
    let store = NextcloudStore::new(&path);
    assert!(store.load().unwrap().is_none());
    // A password that reads like the file's last line.
    let account =
        NextcloudAccount::new("HTTPS://cloud.example.test/", USER, Secret::new("end")).unwrap();
    store.save(&account).unwrap();
    let loaded = store.load().unwrap().unwrap();
    assert_eq!((loaded.server(), loaded.user()), (SERVER, USER));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let whole = fs::read_to_string(&path).unwrap();
    for cut in 0..whole.len() {
        fs::write(&path, &whole[..cut]).unwrap();
        assert!(store.load().is_err(), "{:?}", &whole[..cut]);
    }
    fs::write(&path, whole.replace("https://", "http://")).unwrap();
    assert!(store.load().is_err(), "a plain address edited in by hand");

    store.remove().unwrap();
    assert!(!path.exists());
}

/// The names in the folder of the account file at `path` that start with its name, copies
/// beside it included.
fn account_files(path: &Path) -> Vec<String> {
    let name = path.file_name().unwrap().to_str().unwrap();
    let mut found: Vec<String> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|found| found.trim_start_matches('.').starts_with(name))
        .collect();
    found.sort();
    found
}

/// The copies a power loss can leave beside the account file on the card: `tmp` holds the new
/// account, `old` the one that was set aside.
fn beside(path: &Path, ending: &str) -> PathBuf {
    let name = path.file_name().unwrap().to_str().unwrap();
    path.with_file_name(format!(".{name}.{ending}"))
}

/// #398, #880: under the rules of the console's card an account is stored, replaced by another
/// one, used for two pushes, and signed out with no copy of the app password left.
#[test]
fn the_account_file_is_stored_replaced_and_deleted_under_the_cards_rules() {
    NOW.set(T0);
    let _card = CardRules::new();
    let dav = FakeDav::new();
    let mut console = Handheld::new(&dav, "first-3ds", &[("main", b"one")]);
    let path = console.paths().nextcloud_token;
    let store = NextcloudStore::new(&path);
    for password in ["earlier-one", "earlier-two"] {
        store
            .save(&NextcloudAccount::new(SERVER, USER, Secret::new(password)).unwrap())
            .unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains(password));
        assert_eq!(account_files(&path), ["nextcloud.token"]);
    }
    console.open_nextcloud_row();
    console.press(PadButton::X);
    assert_eq!(account_files(&path), Vec::<String>::new());

    console.sign_in(PASSWORD);
    assert!(console.app.is_nextcloud_signed_in());
    console.titles();
    for round in [b"two".as_slice(), b"three"] {
        console.press(PadButton::A);
        assert_eq!(console.app.notice(), Some("Pushed demo-quest."));
        assert_eq!(console.status(), TitleStatus::InSync);
        NOW.set(NOW.get() + 100);
        console.play(round);
    }

    // Copies an interrupted replace left behind go with the file.
    for ending in ["tmp", "old"] {
        fs::copy(&path, beside(&path, ending)).unwrap();
    }
    console.open_nextcloud_row();
    let screen = console.press(PadButton::X);
    assert!(!console.app.is_nextcloud_signed_in());
    assert!(screen.top.text().contains("Revoke the app password"));
    assert_eq!(account_files(&path), Vec::<String>::new());
}

/// #398, #880: a power loss while the account file is replaced leaves no file under its name.
/// The newest whole copy is put back, and a cut-off one is never taken for an account.
#[test]
fn an_account_file_cut_short_on_the_card_is_put_back() {
    let _card = CardRules::new();
    let dir = Scratch::new("cut-short");
    let path = dir.0.join("nextcloud.token");
    let store = NextcloudStore::new(&path);
    // The new password reads like the file's last line, so a cut-off copy can end like a whole
    // one, with a line too few.
    let whole = |user: &str, password: &str| {
        store
            .save(&NextcloudAccount::new(SERVER, user, Secret::new(password)).unwrap())
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        text
    };
    let old = whole("old-user", "old-password");
    let new = whole("new-user", "end");
    let cut = new.strip_suffix("end\n").unwrap();
    assert!(cut.ends_with("\nend\n"));

    for (tmp, aside, user) in [
        (None, Some(old.as_str()), Some("old-user")),
        (Some(new.as_str()), Some(old.as_str()), Some("new-user")),
        (Some(new.as_str()), None, Some("new-user")),
        (Some(cut), Some(old.as_str()), Some("old-user")),
        (Some(cut), None, None),
    ] {
        for (ending, text) in [("tmp", tmp), ("old", aside)] {
            if let Some(text) = text {
                fs::write(beside(&path, ending), text).unwrap();
            }
        }
        assert!(store.has_any_copy());
        let loaded = store.load().unwrap();
        assert_eq!(loaded.as_ref().map(NextcloudAccount::user), user);
        let left: &[&str] = if user.is_some() {
            &["nextcloud.token"]
        } else {
            &[]
        };
        assert_eq!(account_files(&path), left);
        store.remove().unwrap();
        assert!(!store.has_any_copy());
    }

    // While the file is there it alone is read, whatever lies beside it.
    fs::write(&path, &old).unwrap();
    fs::write(beside(&path, "tmp"), &new).unwrap();
    assert_eq!(store.load().unwrap().unwrap().user(), "old-user");
}

/// #398, #880: after a restart the app shows the account that was put back, and `X` deletes it,
/// a file that cannot be read included, with every copy beside it.
#[test]
fn a_nextcloud_sign_in_cut_short_on_the_card_can_be_signed_out() {
    let _card = CardRules::new();
    let dav = FakeDav::new();
    for (left_beside, signed_in) in [
        (&["old"][..], true),
        (&["old", "tmp"][..], true),
        (&[][..], false),
    ] {
        let mut console = Handheld::new(&dav, "first-3ds", &[("main", b"one")]);
        console.sign_in(PASSWORD);
        let path = console.paths().nextcloud_token;
        let whole = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        for ending in left_beside {
            fs::write(beside(&path, ending), &whole).unwrap();
        }
        if left_beside.is_empty() {
            fs::write(&path, &whole[..whole.len() - 2]).unwrap();
            fs::write(beside(&path, "old"), &whole).unwrap();
        }

        console.app = App::new(console.paths(), config("first-3ds"), &mut console.backend);
        assert_eq!(console.app.is_nextcloud_signed_in(), signed_in);
        console.open_nextcloud_row();
        console.press(PadButton::X);
        assert!(!console.app.is_nextcloud_signed_in());
        assert_eq!(account_files(&path), Vec::<String>::new());
    }
}

/// Fails every request as the console's transport does: the host first, then the reason.
struct NamesTheHost;

impl Transport for NamesTheHost {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        let host = request.url["https://".len()..].split('/').next().unwrap();
        Err(save_relay::Error::Unreachable(format!(
            "{host}: libcurl error 60: no match"
        )))
    }
}

/// #398: the server's name is the owner's own, so no error text and no debug text holds it. The
/// reason stays, because the sign-in screen tells a refused certificate from being offline.
#[test]
fn an_error_never_names_the_nextcloud_host() {
    let dir = Scratch::new("host");
    let store = NextcloudStore::new(dir.0.join("nextcloud.token"));
    for server in [SERVER, "https://cloud.example.test:8443/folder"] {
        let account = NextcloudAccount::new(server, USER, Secret::new(PASSWORD)).unwrap();
        let remote = account.open(Arc::new(NamesTheHost)).unwrap();
        let mut sink = Vec::new();
        let errors = [
            sign_in(&account, Arc::new(NamesTheHost), &store).unwrap_err(),
            remote.list("saves").unwrap_err(),
            remote.get("saves/a").unwrap_err(),
            remote.get_to("saves/a", &mut sink, 10).unwrap_err(),
            remote
                .put("saves/a", b"x", &Precondition::Absent)
                .unwrap_err(),
        ];
        for err in errors {
            assert!(save_relay_3ds::http::is_tls_refusal(&err), "{err:?}");
            for text in [err.to_string(), format!("{err:?}")] {
                assert!(!text.contains("example.test"), "{text}");
                assert!(!text.contains(PASSWORD), "{text}");
            }
        }
        let shown = format!("{account:?}");
        assert!(
            !shown.contains("example.test") && !shown.contains(USER),
            "{shown}"
        );
    }
    assert!(!store.has_any_copy());
}

#[test]
fn nextcloud_is_never_signed_in_beside_another_cloud() {
    let dav = FakeDav::new();
    let mut console = Handheld::new(&dav, "first-3ds", &[("main", b"one")]);
    console.sign_in(PASSWORD);
    console.open_nextcloud_row();
    console.press(PadButton::Up);
    console.press(PadButton::A);
    assert!(!console.app.is_drive_signin_open());
    assert!(console.app.notice().unwrap().contains("syncs alone"));
    console.press(PadButton::Up);
    console.press(PadButton::A);
    assert!(!console.app.is_dropbox_signin_open());

    // A Dropbox token copied onto the card beside it: nothing syncs, and either can sign out.
    let paths = console.paths();
    save_relay_3ds::signin::TokenStore::new(&paths.dropbox_token)
        .save(&Secret::new("synthetic-refresh-token"))
        .unwrap();
    let before = dav.requests().len();
    console.titles();
    console.press(PadButton::A);
    assert_eq!(dav.requests().len(), before);
    assert!(console.app.notice().unwrap().contains("syncs alone"));

    console.open_nextcloud_row();
    let screen = console.press(PadButton::X);
    assert!(!console.app.is_nextcloud_signed_in());
    assert!(!paths.nextcloud_token.exists());
    assert!(screen.top.text().contains("Revoke the app password"));
    assert_eq!(
        console.app.clouds_settings(),
        &CloudsSettings::single(ConsoleCloud::Dropbox)
    );

    // And the other way round: no Nextcloud sign-in while Dropbox is signed in.
    console.press(PadButton::A);
    assert!(!console.app.is_nextcloud_signin_open());
}

#[test]
fn an_unreadable_file_beside_another_cloud_is_deleted_with_x() {
    let dav = FakeDav::new();
    let mut console = Handheld::new(&dav, "first-3ds", &[("main", b"one")]);
    let paths = console.paths();
    // The address was edited to http:// on the card: the file still holds the app password.
    NextcloudStore::new(&paths.nextcloud_token)
        .save(&NextcloudAccount::new(SERVER, USER, Secret::new(PASSWORD)).unwrap())
        .unwrap();
    let text = fs::read_to_string(&paths.nextcloud_token).unwrap();
    assert!(text.contains(PASSWORD));
    fs::write(&paths.nextcloud_token, text.replace("https://", "http://")).unwrap();
    save_relay_3ds::signin::TokenStore::new(&paths.dropbox_token)
        .save(&Secret::new("synthetic-refresh-token"))
        .unwrap();

    // Started with that card.
    console.app = App::new(paths.clone(), config("first-3ds"), &mut console.backend);
    assert!(!console.app.is_nextcloud_signed_in());
    let said = console.app.notice().unwrap().to_string();
    assert!(said.contains("unreadable"), "{said}");
    assert!(said.contains("Press X on Nextcloud in Settings"), "{said}");
    console.open_nextcloud_row();
    let screen = console.look();
    assert!(
        screen.top.text().contains("Nextcloud: File unreadable"),
        "{}",
        screen.top.text()
    );
    assert!(screen
        .bottom
        .text()
        .contains("X     : Delete Nextcloud file"));

    // Signing in over it is refused beside Dropbox, and that notice is not replaced by the
    // unreadable-file one the next time the files are looked at.
    console.press(PadButton::A);
    assert!(!console.app.is_nextcloud_signin_open());
    assert!(paths.nextcloud_token.exists());
    console.press(PadButton::Up);
    console.press(PadButton::Down);
    console.app.refresh_titles(&mut console.backend);
    assert!(
        !console.app.notice().unwrap().contains("unreadable"),
        "{:?}",
        console.app.notice()
    );

    let screen = console.press(PadButton::X);
    assert!(!paths.nextcloud_token.exists());
    assert!(paths.dropbox_token.exists());
    assert!(screen.top.text().contains("Revoke the app password"));
    assert!(screen.top.text().contains("Nextcloud: Signed out"));
    assert!(!screen.bottom.text().contains("Delete"));
    assert_eq!(
        console.app.clouds_settings(),
        &CloudsSettings::single(ConsoleCloud::Dropbox)
    );
    for text in &console.seen {
        assert!(!text.contains(PASSWORD));
    }
    assert!(dav.requests().is_empty());
}

/// A console that synced with one service and then signs in to another starts fresh there. An
/// older save on the new service that happens to carry a higher revision number is not taken
/// for a newer one: the title is a conflict, settled as a first sync is (the service's copy is
/// taken), and the console's save goes to the new service's history and is named on screen.
fn switch_to_a_server_with_older_saves(card_from_before: bool) -> Handheld {
    const OTHER: &str = "https://other.example.test";
    NOW.set(T0);
    let old = FakeDav::new();
    let new = FakeDav::at(OTHER);

    // Another console left three old revisions on the new server.
    let mut other = Handheld::new(&new, "other-3ds", &[("main", b"OLD-1")]);
    other.sign_in_at(OTHER, PASSWORD);
    other.titles();
    other.press(PadButton::A);
    for round in [b"OLD-2", b"OLD-3"] {
        other.play(round);
        other.press(PadButton::A);
    }
    assert_eq!(other.status(), TitleStatus::InSync);

    // This console's one revision on the old server is newer.
    NOW.set(T0 + 1_000_000);
    let mut console = Handheld::new(&old, "first-3ds", &[("main", b"base")]);
    console.sign_in(PASSWORD);
    console.titles();
    NOW.set(T0 + 1_000_100);
    console.play(b"NEWEST");
    console.press(PadButton::A);
    assert_eq!(console.status(), TitleStatus::InSync);
    let last = console
        .paths()
        .store_data
        .join("last")
        .join("3ds-00040000e0456700.json");
    assert!(last.exists());

    console.open_nextcloud_row();
    console.press(PadButton::X);
    assert!(
        last.exists(),
        "signing out alone keeps the records for signing in again"
    );
    if card_from_before {
        // A card whose records were written before the console noted their service.
        fs::remove_file(console.paths().store_data.join("3ds-records-services.json")).unwrap();
    }
    console.backend.dav = new.clone();
    NOW.set(T0 + 1_000_200);
    console.sign_in_at(OTHER, PASSWORD);
    assert!(console.app.is_nextcloud_signed_in());
    assert!(!last.exists(), "the old service's record is dropped");
    console.titles();
    assert_eq!(console.status(), TitleStatus::BothChanged);

    console.press(PadButton::Y);
    let said = console.app.notice().unwrap().to_string();
    assert!(
        said.starts_with("Both sides changed: kept the other copy, restore it from "),
        "{said}"
    );
    assert!(said.ends_with("-first-3ds"), "{said}");
    assert_eq!(console.save()["main"], b"OLD-3");
    assert_eq!(console.status(), TitleStatus::InSync);
    assert!(new
        .file_contents()
        .iter()
        .any(|(path, bytes)| path.contains("/history/") && bytes == b"NEWEST"));
    console
}

#[test]
fn another_nextcloud_server_starts_fresh_and_the_consoles_save_is_kept() {
    switch_to_a_server_with_older_saves(false);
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

/// The console's card may refuse a rename over an existing file: the services file from the
/// first server is still replaced, and the move syncs. So does the next sync of the same
/// title, which replaces the last-synced record the move wrote (a file of the core's).
#[test]
fn another_nextcloud_server_starts_fresh_on_a_card_that_refuses_a_rename_over_a_file() {
    let _card = CardRules::new();
    let mut console = switch_to_a_server_with_older_saves(false);
    let last = console
        .paths()
        .store_data
        .join("last")
        .join("3ds-00040000e0456700.json");
    let after_the_move = fs::read_to_string(&last).unwrap();

    NOW.set(T0 + 1_000_300);
    console.play(b"PLAYED-ON");
    console.press(PadButton::A);
    assert_eq!(console.app.notice(), Some("Pushed demo-quest."));
    assert_eq!(console.status(), TitleStatus::InSync);
    assert_ne!(fs::read_to_string(&last).unwrap(), after_the_move);
    let names: Vec<_> = fs::read_dir(last.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        names,
        [last.file_name().unwrap()],
        "no temporary file is left"
    );
}

#[test]
fn records_from_before_the_services_were_noted_are_not_used_for_nextcloud() {
    switch_to_a_server_with_older_saves(true);
}

#[test]
fn signing_in_again_to_the_same_account_keeps_the_records() {
    NOW.set(T0);
    let dav = FakeDav::new();
    let mut first = Handheld::new(&dav, "first-3ds", &[("main", b"base")]);
    first.sign_in(PASSWORD);
    first.titles();
    first.press(PadButton::A);
    let mut second = Handheld::new(&dav, "second-3ds", &[]);
    second.sign_in(PASSWORD);
    second.titles();
    second.press(PadButton::Y);

    second.open_nextcloud_row();
    second.press(PadButton::X);
    assert!(!second.app.is_nextcloud_signed_in());
    NOW.set(T0 + 100);
    first.play(b"played on");
    first.press(PadButton::A);

    // Restarted, as after the console was switched off.
    second.app = App::new(second.paths(), config("second-3ds"), &mut second.backend);
    second.sign_in(PASSWORD);
    second.titles();
    assert_eq!(second.status(), TitleStatus::NewerOnService);
    second.press(PadButton::Y);
    assert_eq!(second.app.notice(), Some("Pulled demo-quest."));
    assert_eq!(second.save()["main"], b"played on");
}

/// A console in step with [`FakeDav::new`], then played on: its newer save is not pushed.
fn console_with_unpushed_play() -> (Arc<FakeDav>, Handheld) {
    NOW.set(T0);
    let dav = FakeDav::new();
    let mut console = Handheld::new(&dav, "first-3ds", &[("main", b"base")]);
    console.sign_in(PASSWORD);
    console.titles();
    console.press(PadButton::A);
    assert_eq!(console.status(), TitleStatus::InSync);
    NOW.set(T0 + 100);
    console.play(b"played on");
    (dav, console)
}

/// Push and pull are both refused with a notice holding `why`, before any request, and neither
/// side changes.
fn nothing_syncs(console: &mut Handheld, dav: &FakeDav, why: &str) {
    let (save, service) = (console.save(), dav.file_contents());
    let asked = dav.requests().len();
    for button in [PadButton::A, PadButton::Y] {
        console.press(button);
        let notice = console.app.notice().unwrap_or_default();
        assert!(notice.contains(why), "{button:?}: {notice}");
        assert_eq!(console.save(), save, "{button:?}");
        assert_eq!(dav.file_contents(), service, "{button:?}");
    }
    assert_eq!(dav.requests().len(), asked);
}

const RECORDS_SERVICES: &str = "3ds-records-services.json";

/// A services file the card will not read says nothing about whose the records are: they stay,
/// nothing syncs, and once it can be read the unpushed save is still the newer one.
#[test]
fn a_services_file_that_cannot_be_read_drops_nothing_and_stops_syncing() {
    let (dav, mut console) = console_with_unpushed_play();
    let store = console.paths().store_data;
    let services = store.join(RECORDS_SERVICES);
    let last = store.join("last").join("3ds-00040000e0456700.json");
    let (noted, record) = (fs::read(&services).unwrap(), fs::read(&last).unwrap());
    // Reading a folder as a file fails everywhere, and not with "not found".
    fs::remove_file(&services).unwrap();
    fs::create_dir(&services).unwrap();

    console.app = App::new(console.paths(), config("first-3ds"), &mut console.backend);
    nothing_syncs(
        &mut console,
        &dav,
        "Cannot read data/3ds-records-services.json",
    );
    assert_eq!(fs::read(&last).unwrap(), record);

    fs::remove_dir(&services).unwrap();
    fs::write(&services, noted).unwrap();
    console.app.refresh_titles(&mut console.backend);
    assert_eq!(console.status(), TitleStatus::NewerOnConsole);
    console.press(PadButton::A);
    assert_eq!(console.app.notice(), Some("Pushed demo-quest."));
    assert_eq!(console.save()["main"], b"played on");
}

/// A damaged services file (cut off, or empty) names no service. It is replaced and the console
/// starts fresh: the unpushed save is a first-sync conflict, and is kept in the history.
#[test]
fn a_damaged_services_file_is_replaced_and_the_consoles_save_is_kept() {
    for damaged in [&b""[..], b"[\"nextcloud:0123"] {
        let (dav, mut console) = console_with_unpushed_play();
        let services = console.paths().store_data.join(RECORDS_SERVICES);
        let noted = fs::read(&services).unwrap();
        fs::write(&services, damaged).unwrap();

        console.app = App::new(console.paths(), config("first-3ds"), &mut console.backend);
        assert_eq!(fs::read(&services).unwrap(), noted);
        assert_eq!(console.status(), TitleStatus::BothChanged);
        console.press(PadButton::A);
        assert_eq!(console.status(), TitleStatus::InSync);
        assert!(
            dav.file_contents()
                .iter()
                .any(|(path, bytes)| path.contains("/history/") && bytes == b"played on"),
            "{:?}",
            console.app.notice()
        );
    }
}

/// While the old service's records cannot all be dropped, nothing syncs with the new one; once
/// they can, the move goes on.
#[test]
fn nothing_syncs_until_the_old_services_records_are_dropped() {
    const OTHER: &str = "https://other.example.test";
    let (_, mut console) = console_with_unpushed_play();
    console.open_nextcloud_row();
    console.press(PadButton::X);
    // A folder where the mirror's list belongs can be neither read nor replaced.
    let blocked = console.paths().store_data.join("mirror-pending.json");
    fs::create_dir(&blocked).unwrap();

    let new = FakeDav::at(OTHER);
    console.backend.dav = new.clone();
    console.sign_in_at(OTHER, PASSWORD);
    assert!(console.app.is_nextcloud_signed_in());
    console.titles();
    nothing_syncs(&mut console, &new, "SD card or save archive error");
    // Nor after a restart.
    console.app = App::new(console.paths(), config("first-3ds"), &mut console.backend);
    nothing_syncs(&mut console, &new, "SD card or save archive error");

    fs::remove_dir(&blocked).unwrap();
    console.app.refresh_titles(&mut console.backend);
    console.press(PadButton::A);
    assert_eq!(console.app.notice(), Some("Pushed demo-quest."));
    assert_eq!(console.status(), TitleStatus::InSync);
}

/// Everything kept about the old service's entries goes with the switch, not only `last`.
#[test]
fn a_switch_drops_every_kind_of_record_of_the_old_service() {
    const OTHER: &str = "https://other.example.test";
    // Not a title of this console, so that only the switch can touch its records.
    const GAME: &str = "another-game";
    let (_, mut console) = console_with_unpushed_play();
    let data = console.paths().store_data;
    let store = LocalStore::new(AppDirs {
        config: console.paths().store_config,
        data: data.clone(),
    });
    let folders = ["last", "session", "push-waiting", "mark-waiting", "pending"];
    for folder in folders {
        fs::create_dir_all(data.join(folder)).unwrap();
        fs::write(data.join(folder).join(format!("{GAME}.json")), "{}").unwrap();
    }
    store.mark_mirror_pending(GAME).unwrap();
    let left = || -> Vec<&str> {
        folders
            .into_iter()
            .filter(|folder| data.join(folder).join(format!("{GAME}.json")).exists())
            .collect()
    };

    console.open_nextcloud_row();
    console.press(PadButton::X);
    assert_eq!(left(), folders, "signing out alone keeps them");
    assert_eq!(store.mirror_pending().unwrap(), [GAME]);

    console.backend.dav = FakeDav::at(OTHER);
    console.sign_in_at(OTHER, PASSWORD);
    assert!(console.app.is_nextcloud_signed_in());
    assert!(left().is_empty(), "{:?}", left());
    assert!(store.mirror_pending().unwrap().is_empty());
}

#[test]
fn an_old_clouds_file_is_read_and_the_library_needs_another_cloud() {
    let dav = FakeDav::new();
    let mut console = Handheld::new(&dav, "first-3ds", &[]);
    // The card of an older build, signed out: its clouds.json knows no Nextcloud.
    let paths = console.paths();
    let old = r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false}"#;
    fs::write(&paths.clouds_json, old).unwrap();
    console.app = App::new(paths.clone(), config("first-3ds"), &mut console.backend);
    assert!(!console.app.clouds_settings().nextcloud);
    assert!(!console.app.is_dropbox_signed_in());
    assert_eq!(fs::read_to_string(&paths.clouds_json).unwrap(), old);

    console.sign_in(PASSWORD);
    assert!(console.app.is_nextcloud_signed_in());
    assert_eq!(
        console.app.clouds_settings(),
        &CloudsSettings::single(ConsoleCloud::Nextcloud)
    );
    assert_eq!(
        CloudsSettings::load(&paths.clouds_json).unwrap(),
        CloudsSettings::single(ConsoleCloud::Nextcloud)
    );

    let before = dav.requests().len();
    console.press(PadButton::L);
    assert_eq!(console.app.tab(), Tab::Library);
    let screen = console.look().top.text();
    assert!(
        screen.contains("Game installs need Dropbox or Google Drive."),
        "{screen}"
    );
    assert_eq!(dav.requests().len(), before);
}

#[test]
fn the_password_reaches_no_log_screen_debug_text_or_settings_file() {
    capture_logs();
    NOW.set(T0);
    let dav = FakeDav::new();
    let mut console = Handheld::new(&dav, "first-3ds", &[("main", b"one")]);
    console.sign_in(PASSWORD);
    console.titles();
    console.press(PadButton::A);
    let account = NextcloudAccount::new(SERVER, USER, Secret::new(PASSWORD)).unwrap();
    let encoded = &AUTH["Basic ".len()..];
    let settings = fs::read_to_string(console.paths().clouds_json).unwrap();
    for text in console
        .seen
        .iter()
        .cloned()
        .chain(LOG_LINES.lock().unwrap().iter().cloned())
        .chain([format!("{account:?}"), settings])
    {
        assert!(!text.contains(PASSWORD), "{text}");
        assert!(!text.contains(encoded), "{text}");
    }
    for line in LOG_LINES.lock().unwrap().iter() {
        assert!(!line.contains("example.test"), "{line}");
    }
    assert!(dav.requests().iter().all(|line| !line.contains(PASSWORD)));
}
