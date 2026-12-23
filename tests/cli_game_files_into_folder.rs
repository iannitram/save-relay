//! `save-relay game-files publish --into-folder` (#508) end to end through `cli::run_with_net`:
//! a prepared folder laid out in a locally synced folder, swapped into place, then installed by
//! the download engine from that folder. No request is made. Synthetic bytes only.
#![cfg(feature = "http")]

mod support_gamefiles;

use save_relay::cli::{run_with_net, Net};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::MemoryStore;
use save_relay::gamefiles::manifest::{self, Manifest};
use save_relay::gamefiles::publish::publish_into_folder;
use save_relay::gamefiles::{engine, GameSource, Layout, RangeAnswer, State};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::{Config, GameFilesSetup, LocalStore};
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::MemoryRemote;
use save_relay::{Error, Result};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use support_gamefiles::{body, host_os, sha, OS};

const APP: &str = "synced-game";

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn clock() -> u64 {
    1_793_476_260
}

fn no_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser".into()))
}

struct NoNetwork;

impl Transport for NoNetwork {
    fn send(&self, request: &Request) -> Result<Response> {
        panic!("a request was made: {}", request.url);
    }
}

struct Env {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    /// The prepared folder.
    prepared: PathBuf,
    /// The folder the sync client uploads.
    synced: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = save_relay::gamefiles::readonly::remove_tree_writable(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Env {
    fn new() -> Env {
        let root = std::env::temp_dir().join(format!(
            "sr-into-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let (prepared, synced) = (root.join("prepared"), root.join("synced"));
        fs::create_dir_all(&prepared).unwrap();
        fs::create_dir_all(&synced).unwrap();
        let vars = PathVars {
            home: root.join("home"),
            data: root.join("data"),
            config: root.join("config"),
            documents: None,
        };
        let store = LocalStore::new(AppDirs {
            config: root.join("config").join("save-relay"),
            data: root.join("data").join("save-relay"),
        });
        Env {
            root,
            store,
            vars,
            prepared,
            synced,
        }
    }

    fn target(&self) -> PathBuf {
        self.synced.join("game-files").join(APP).join(OS)
    }

    fn beside(&self, suffix: &str) -> PathBuf {
        self.target().with_file_name(format!("{OS}{suffix}"))
    }

    fn run(&self, args: &[&str]) -> (i32, String) {
        let net = Net {
            transport: Arc::new(NoNetwork),
            open_browser: &no_browser,
            clients: ClientSet {
                google_desktop: Client {
                    id: "g",
                    secret: Some("s"),
                },
                google_device: Client {
                    id: "g",
                    secret: Some("s"),
                },
                dropbox: Client {
                    id: "d",
                    secret: None,
                },
            },
            game_mode: false,
            clock,
        };
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let mut out = Vec::new();
        let code = run_with_net(
            &args,
            &mut std::io::empty(),
            &mut out,
            &MemoryRemote::new(),
            &MemoryStore::new(),
            &self.store,
            &self.vars,
            clock(),
            &net,
        );
        (code, String::from_utf8(out).unwrap())
    }

    /// `publish --into-folder <into> --folder <folder> --json`, with `extra` flags.
    fn publish_to(&self, folder: &Path, into: &Path, extra: &[&str]) -> (i32, Value) {
        let mut args = vec![
            "game-files",
            "publish",
            APP,
            OS,
            "--folder",
            folder.to_str().unwrap(),
            "--into-folder",
            into.to_str().unwrap(),
            "--json",
        ];
        args.extend_from_slice(extra);
        let (code, out) = self.run(&args);
        (code, serde_json::from_str(out.trim_end()).expect(&out))
    }

    fn publish(&self, extra: &[&str]) -> (i32, Value) {
        self.publish_to(&self.prepared, &self.synced, extra)
    }

    fn sign_in(&self, server: &str) {
        self.store
            .save_config(&Config {
                format: save_relay::local::FORMAT,
                server: server.into(),
                user: "fake@example.com".into(),
                root: "save-relay".into(),
                device: "desk".into(),
            })
            .unwrap();
    }
}

fn write(base: &Path, relative: &str, bytes: &[u8]) {
    let full = base.join(relative);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, bytes).unwrap();
}

/// Every file under `base`, as sorted `/`-separated relative paths.
fn files(base: &Path) -> Vec<String> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = format!("{prefix}{}", entry.file_name().to_str().unwrap());
            if entry.path().is_dir() {
                walk(&entry.path(), &format!("{name}/"), out);
            } else {
                out.push(name);
            }
        }
    }
    let mut out = Vec::new();
    if base.exists() {
        walk(base, "", &mut out);
    }
    out.sort();
    out
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The manifest under `root` lists exactly the files under `payload`, with their sizes and
/// SHA-256.
fn check_copy(root: &Path, payload: &Path) {
    let bytes = fs::read(root.join("manifest.json")).unwrap();
    let parsed = manifest::parse(&bytes, APP).unwrap();
    let listed: Vec<String> = parsed.files.iter().map(|e| e.path.clone()).collect();
    assert_eq!(listed, files(payload));
    for entry in parsed.files {
        let bytes = fs::read(payload.join(&entry.path)).unwrap();
        assert_eq!(bytes.len() as u64, entry.size, "{}", entry.path);
        assert_eq!(sha(&bytes), entry.sha256, "{}", entry.path);
    }
}

/// The synced folder, read the way the downloader reads the service.
struct FolderSource(PathBuf);

impl GameSource for FolderSource {
    fn service(&self) -> &'static str {
        "folder"
    }
    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        let bytes = fs::read(self.0.join(path)).map_err(|_| Error::NotFound(path.to_string()))?;
        assert!(bytes.len() <= max);
        Ok(bytes)
    }
    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<RangeAnswer> {
        let bytes = self.read_bounded(path, usize::MAX)?;
        let end = (start + len).min(bytes.len() as u64);
        Ok(RangeAnswer {
            status: 206,
            content_range: Some(format!("bytes {start}-{}/{}", end - 1, bytes.len())),
            content_encoding: None,
            content_type: Some("application/octet-stream".into()),
            identity: None,
            body: bytes[start as usize..end as usize].to_vec(),
        })
    }
}

fn install(env: &Env, layout: Layout) -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let (dest, state) = (
        env.root.join(format!("installed-{n}")),
        env.root.join(format!("state-{n}")),
    );
    let options = engine::Options {
        layout,
        ..engine::Options::default()
    };
    let done = engine::run(
        &FolderSource(env.synced.clone()),
        APP,
        &dest,
        &state,
        &options,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(done.state, State::Complete);
    dest
}

#[test]
fn publishing_lays_out_the_game_and_publishing_again_replaces_it() {
    let env = Env::new();
    env.sign_in("dropbox");
    let big = body(1, 300_000);
    write(&env.prepared, "data/big.bin", &big);
    write(&env.prepared, "old-only.bin", b"old");
    write(&env.prepared, ".DS_Store", b"clutter");
    write(&env.prepared, "data/.DS_Store", b"clutter");

    let (code, envelope) = env.publish(&["--build-id", "b1", "--abi", "nx-1"]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["command"], "game-files-publish");
    let data = &envelope["data"];
    assert_eq!(data["files_total"], 2);
    assert_eq!(data["bytes_total"], 300_003);
    assert_eq!(data["remote_root"], format!("game-files/{APP}/{OS}"));
    assert_eq!(data["warnings"], serde_json::json!([]));
    assert_eq!(names(&env.synced.join("game-files").join(APP)), [OS]);
    assert_eq!(names(&env.target()), ["files", "manifest.json"]);
    check_copy(&env.target(), &env.target().join("files"));
    let text = fs::read_to_string(env.target().join("manifest.json")).unwrap();
    assert!(
        text.contains("\"b1\"") && text.contains("\"nx-1\""),
        "{text}"
    );
    assert!(
        !env.prepared.join("manifest.json").exists(),
        "the prepared folder is only read"
    );

    // What a killed run leaves behind.
    write(&env.beside(".new"), "files/stale.bin", b"stale");
    write(&env.beside(".old"), "files/stale.bin", b"stale");
    fs::remove_file(env.prepared.join("old-only.bin")).unwrap();
    write(&env.prepared, "new-only.bin", b"new");
    let (code, envelope) = env.publish(&[]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(names(&env.synced.join("game-files").join(APP)), [OS]);
    check_copy(&env.target(), &env.target().join("files"));

    let dest = install(&env, Layout::Standard);
    assert_eq!(fs::read(dest.join("data/big.bin")).unwrap(), big);
    assert_eq!(fs::read(dest.join("new-only.bin")).unwrap(), b"new");
    assert!(!dest.join("old-only.bin").exists());
}

#[test]
fn thumbs_db_is_left_out_on_windows_only() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"a");
    write(&env.prepared, "art/Thumbs.db", b"t");
    let (code, envelope) = env.publish(&[]);
    assert_eq!(code, 0, "{envelope}");
    let expected = if cfg!(windows) { 1 } else { 2 };
    assert_eq!(envelope["data"]["files_total"], expected);
    check_copy(&env.target(), &env.target().join("files"));
}

#[test]
fn a_read_only_prepared_file_can_be_published_twice() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"a");
    let file = env.prepared.join("a.bin");
    let mut permissions = fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&file, permissions).unwrap();
    for _ in 0..2 {
        let (code, envelope) = env.publish(&[]);
        assert_eq!(code, 0, "{envelope}");
    }
    let copy = fs::metadata(env.target().join("files/a.bin")).unwrap();
    assert!(!copy.permissions().readonly());
}

#[test]
fn the_legacy_layout_is_written_and_installs() {
    let env = Env::new();
    write(&env.prepared, "data/a.bin", b"legacy");
    let root = format!("acnh-universal-game/{OS}");
    write(&env.synced, "acnh-universal-game/other.txt", b"kept");
    let (code, envelope) = env.publish(&["--legacy-root", &root]);
    assert_eq!(code, 0, "{envelope}");
    let target = env.synced.join(&root);
    assert_eq!(files(&target), ["data/a.bin", "manifest.json"]);
    // `names` sorts, and "windows" sorts after "other.txt".
    let mut expected = [OS.to_string(), "other.txt".to_string()];
    expected.sort();
    assert_eq!(names(&env.synced.join("acnh-universal-game")), expected);
    let dest = install(&env, Layout::Legacy { root });
    assert_eq!(fs::read(dest.join("data/a.bin")).unwrap(), b"legacy");
}

#[test]
fn a_legacy_root_that_is_not_the_universal_folder_is_refused() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"a");
    write(&env.synced, "Photos/keep.jpg", b"keep");
    for root in [
        "Photos".to_string(),
        "acnh-universal-game".to_string(),
        format!("acnh/{OS}"),
        format!("x/acnh-universal-game/{OS}"),
        "acnh-universal-game/3ds".to_string(),
    ] {
        let (code, envelope) = env.publish(&["--legacy-root", &root]);
        assert_eq!(code, 2, "{root}: {envelope}");
        assert_eq!(envelope["error"]["code"], "usage", "{root}");
    }
    assert_eq!(files(&env.synced), ["Photos/keep.jpg"]);
}

#[test]
fn a_refused_payload_writes_nothing() {
    for refused in ["user/save.dat", "root/config.ini"] {
        let env = Env::new();
        write(&env.prepared, "a.bin", b"a");
        write(&env.prepared, refused, b"mine");
        let (code, envelope) = env.publish(&[]);
        assert_ne!(code, 0, "{envelope}");
        assert_eq!(envelope["error"]["code"], "manifest_invalid", "{refused}");
        assert!(names(&env.synced).is_empty(), "{refused}");
    }
}

#[test]
fn google_drive_is_refused_from_the_config_and_from_the_game_files_record() {
    for record_only in [false, true] {
        let env = Env::new();
        write(&env.prepared, "a.bin", b"a");
        if record_only {
            env.store
                .save_game_files_setup(&GameFilesSetup {
                    server: "gdrive".into(),
                    user: "fake@example.com".into(),
                    client_kind: None,
                })
                .unwrap();
        } else {
            env.sign_in("gdrive");
        }
        let (code, envelope) = env.publish(&[]);
        assert_eq!(code, 2, "{envelope}");
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("Drive does not give the app files uploaded by its desktop client"),
            "{message}"
        );
        assert!(names(&env.synced).is_empty());
    }
}

#[test]
fn mirror_with_into_folder_is_a_usage_error() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"a");
    let (code, envelope) = env.publish(&["--mirror"]);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["error"]["code"], "usage");
    assert!(names(&env.synced).is_empty());
}

#[test]
fn an_into_folder_over_the_prepared_or_a_protected_folder_is_refused() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"a");
    write(&env.prepared, "sub/b.bin", b"b");
    let config = env.root.join("config").join("save-relay");
    fs::create_dir_all(&config).unwrap();
    let inside_prepared = env.prepared.join("sub");
    for into in [
        &env.prepared,
        &inside_prepared,
        &env.root, // holds the prepared folder and this program's folders
        &config,
    ] {
        let (code, envelope) = env.publish_to(&env.prepared, into, &[]);
        assert_ne!(code, 0, "{}: {envelope}", into.display());
        assert_eq!(
            envelope["error"]["code"],
            "destination_conflict",
            "{}",
            into.display()
        );
    }
    assert_eq!(files(&env.prepared), ["a.bin", "sub/b.bin"]);
    assert!(files(&config).is_empty());

    let missing = env.root.join("not-there");
    let (code, envelope) = env.publish_to(&env.prepared, &missing, &[]);
    assert_eq!(code, 2, "{envelope}");
    assert!(!missing.exists());
}

#[cfg(unix)]
#[test]
fn a_link_at_or_below_the_target_is_refused() {
    use std::os::unix::fs::symlink;
    for suffix in ["", ".new", ".old"] {
        let env = Env::new();
        write(&env.prepared, "a.bin", b"a");
        let elsewhere = env.root.join("elsewhere");
        write(&elsewhere, "keep.bin", b"keep");
        fs::create_dir_all(env.target().parent().unwrap()).unwrap();
        symlink(&elsewhere, env.beside(suffix)).unwrap();
        let (code, envelope) = env.publish(&[]);
        assert_ne!(code, 0, "{suffix}: {envelope}");
        assert_eq!(envelope["error"]["code"], "destination_conflict");
        assert_eq!(files(&elsewhere), ["keep.bin"], "{suffix}");
    }
    // A linked folder above the target that leads into the prepared folder.
    let env = Env::new();
    write(&env.prepared, "a.bin", b"a");
    symlink(&env.prepared, env.synced.join("game-files")).unwrap();
    let (code, envelope) = env.publish(&[]);
    assert_ne!(code, 0, "{envelope}");
    assert_eq!(envelope["error"]["code"], "destination_conflict");
    assert_eq!(files(&env.prepared), ["a.bin"]);
}

fn into_folder(env: &Env, scanned: &Manifest) -> Result<()> {
    publish_into_folder(
        &env.prepared,
        scanned,
        &Layout::Standard,
        host_os(),
        &env.synced,
        50,
        Duration::from_millis(5),
    )
    .map(|_| ())
}

#[test]
fn a_file_that_changes_after_the_scan_leaves_the_live_folder_as_it_was() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"first");
    let (code, envelope) = env.publish(&[]);
    assert_eq!(code, 0, "{envelope}");
    let live = fs::read(env.target().join("manifest.json")).unwrap();

    write(&env.prepared, "a.bin", b"newer");
    let scanned = Manifest::scan(&env.prepared, APP, None, None).unwrap();
    write(&env.prepared, "a.bin", b"other");
    let error = into_folder(&env, &scanned).unwrap_err();
    assert!(
        error.to_string().contains("changed during publish"),
        "{error}"
    );
    assert_eq!(
        fs::read(env.target().join("files/a.bin")).unwrap(),
        b"first"
    );
    assert_eq!(fs::read(env.target().join("manifest.json")).unwrap(), live);
    assert!(!env.beside(".new").join("manifest.json").exists());
}

#[test]
fn a_kill_between_the_two_renames_is_recovered_before_anything_is_copied() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"first");
    let (code, envelope) = env.publish(&[]);
    assert_eq!(code, 0, "{envelope}");
    // Killed there: the live copy is parked and the built one still waits.
    fs::rename(env.target(), env.beside(".old")).unwrap();
    write(&env.beside(".new"), "files/a.bin", b"built");

    // The next run fails while copying: the old copy is back where it belongs all the same.
    write(&env.prepared, "a.bin", b"newer");
    let scanned = Manifest::scan(&env.prepared, APP, None, None).unwrap();
    write(&env.prepared, "a.bin", b"other");
    into_folder(&env, &scanned).unwrap_err();
    assert_eq!(
        fs::read(env.target().join("files/a.bin")).unwrap(),
        b"first"
    );
    assert!(!env.beside(".old").exists());

    let (code, envelope) = env.publish(&[]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(names(&env.synced.join("game-files").join(APP)), [OS]);
    check_copy(&env.target(), &env.target().join("files"));
}

#[test]
fn a_stub_made_over_a_killed_swap_does_not_cost_the_live_copy() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"first");
    let (code, envelope) = env.publish(&[]);
    assert_eq!(code, 0, "{envelope}");
    fs::rename(env.target(), env.beside(".old")).unwrap();
    write(&env.target(), ".DS_Store", b"clutter");

    // A refused run changes nothing: the live copy waits where it was parked.
    write(&env.prepared, "user/s.sav", b"mine");
    let (code, envelope) = env.publish(&[]);
    assert_eq!(code, 2, "{envelope}");
    check_copy(&env.beside(".old"), &env.beside(".old").join("files"));
    fs::remove_dir_all(env.prepared.join("user")).unwrap();

    // One that fails while copying has put it back.
    let scanned = Manifest::scan(&env.prepared, APP, None, None).unwrap();
    write(&env.prepared, "a.bin", b"other");
    into_folder(&env, &scanned).unwrap_err();
    check_copy(&env.target(), &env.target().join("files"));
    assert_eq!(
        fs::read(env.target().join("files/a.bin")).unwrap(),
        b"first"
    );
    assert!(!env.beside(".old").exists());
}

#[test]
fn a_writer_in_the_leftover_folders_during_clean_up_leaves_nothing_behind() {
    let env = Env::new();
    write(&env.prepared, "a.bin", b"a");
    let (code, envelope) = env.publish(&[]);
    assert_eq!(code, 0, "{envelope}");
    let stale = [env.beside(".new"), env.beside(".old")];
    for dir in &stale {
        for i in 0..50 {
            write(dir, &format!("stale/d{i}/f.bin"), b"x");
        }
    }
    let scanned = Manifest::scan(&env.prepared, APP, None, None).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (stale, stop) = (stale.clone(), stop.clone());
        std::thread::spawn(move || {
            // `stale/` exists only in the leftovers, so nothing lands once they are gone.
            let mut n = 0;
            while !stop.load(Ordering::SeqCst) && n < 200 {
                for dir in &stale {
                    let _ = fs::write(dir.join(format!("stale/late{n}.bin")), b"late");
                }
                n += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };
    let result = into_folder(&env, &scanned);
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    result.unwrap();
    assert_eq!(names(&env.synced.join("game-files").join(APP)), [OS]);
    assert_eq!(files(&env.target()), ["files/a.bin", "manifest.json"]);
}
