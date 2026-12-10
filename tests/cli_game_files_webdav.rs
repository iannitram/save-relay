//! The built `save-relay` binary's `game-files` commands against a real WebDAV server
//! (SR-GF-CI-1): the installer's command line — `game-files manifest`, `publish` and
//! `download`, including a download killed mid-file and resumed, and a stand-in save file
//! beside the tree — over the servers the `integration` job in `.github/workflows/check.yml`
//! runs on all three operating systems: Linux against its Nextcloud container, Windows and
//! macOS against rclone's WebDAV server. Ignored by default, so `cargo test` needs no server:
//!
//! ```text
//! SR_WEBDAV_SERVER=http://127.0.0.1:8080 SR_WEBDAV_USER=admin SR_WEBDAV_PASSWORD=<app password> \
//!   cargo test --locked --test cli_game_files_webdav -- --ignored --test-threads=1
//! ```
//!
//! With any variable unset they print that they were skipped and check nothing: a pass then is
//! not evidence of anything. Each test works in throwaway server folders — the app's files in
//! `game-files/sr-cli-<pid>-<stamp>/`, the machine's save-sync root in `sr-cli-<test>-<stamp>/`
//! — and deletes both at the end. The tests share one app id and run one at a time, so they
//! need `--test-threads=1`. The password reaches the binary through `SAVE_RELAY_TEST_PASSWORD`,
//! which only a debug build reads (`creds::test_password_from_env`), and is never printed.
//! Synthetic bytes only.

#![cfg(feature = "http")]

mod support_gamefiles;

use save_relay::creds::{Secret, TEST_PASSWORD_VAR};
use save_relay::gamefiles::{remote_file_path, remote_manifest_path, HostOs};
use save_relay::http::UreqTransport;
use save_relay::remote::Remote;
use save_relay::webdav::{files_url, WebDav};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support_gamefiles::{body, sha};

const BINARY: &str = env!("CARGO_BIN_EXE_save-relay");
/// The download's chunk: small enough that the first chunk of the big file lands quickly,
/// many times smaller than the file, so a kill after it leaves most of the file to fetch.
const CHUNK: &str = "65536";
/// The big file: over one default chunk (4 MiB, `DEFAULT_CHUNK`) and over one test chunk.
const BIG: usize = 8 * 1024 * 1024;

fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// The one app every test of this process publishes to: `sr-cli-<pid>-<stamp>`, a throwaway
/// folder under `game-files/` on the server. Each test deletes it when it finishes and the
/// next one's publish makes it again, so the last test leaves the server clean.
fn app() -> String {
    static APP: OnceLock<String> = OnceLock::new();
    APP.get_or_init(|| format!("sr-cli-{}-{}", std::process::id(), stamp()))
        .clone()
}

fn host_os() -> HostOs {
    HostOs::current().expect("a host os")
}

/// The synthetic payload: an empty file, a file in a sub-folder and a big one. Sorted by
/// path the engine installs them in this order, so the big one is last: a kill on its part
/// file leaves the two smaller files already verified in the destination.
fn dataset() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("empty.bin", Vec::new()),
        ("sub/inside.bin", body(8, 1_000)),
        ("zz-big.bin", body(9, BIG)),
    ]
}

fn total_bytes(files: &[(&str, Vec<u8>)]) -> u64 {
    files.iter().map(|(_, bytes)| bytes.len() as u64).sum()
}

/// The state folder's part file name of one manifest path: the engine's `part_id`, the first
/// 32 hex of the SHA-256 of the path.
fn part_id(rel: &str) -> String {
    sha(rel.as_bytes())[..32].to_string()
}

/// The server under test, from the environment the `integration` job sets.
struct Server {
    url: String,
    user: String,
    password: String,
}

impl Server {
    fn from_vars() -> Option<Server> {
        let get = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        Some(Server {
            url: get("SR_WEBDAV_SERVER")?,
            user: get("SR_WEBDAV_USER")?,
            password: get("SR_WEBDAV_PASSWORD")?,
        })
    }

    fn dav(&self) -> WebDav {
        WebDav::new(
            &files_url(&self.url, &self.user).unwrap(),
            &self.user,
            Secret::new(&self.password),
            Arc::new(UreqTransport::new()),
        )
    }
}

/// Deletes a folder and everything under it, file by file: a WebDAV `DELETE` on a folder that
/// is not empty is refused by rclone, the Windows and macOS server.
fn delete_tree(dav: &WebDav, dir: &str) -> save_relay::Result<()> {
    for entry in dav.list(dir)? {
        let path = format!("{}/{}", dir.trim_end_matches('/'), entry.name);
        if entry.is_dir {
            delete_tree(dav, &path)?;
        } else {
            dav.delete(&path)?;
        }
    }
    dav.delete(dir)
}

/// Deletes the throwaway server folders on the way out, success or failure.
struct ServerCleanup {
    dav: WebDav,
    folders: Vec<String>,
}

impl Drop for ServerCleanup {
    fn drop(&mut self) {
        for folder in &self.folders {
            if let Err(e) = delete_tree(&self.dav, folder) {
                eprintln!("cleanup of {folder} failed: {e}");
            }
        }
    }
}

/// One machine: its own home, config and data folders, like `tests/cli_webdav.rs`'s.
struct Machine {
    root: PathBuf,
    password: String,
}

impl Machine {
    fn new(test: &str, server: &Server) -> Machine {
        let root = std::env::temp_dir().join(format!(
            "save-relay-gf-{test}-{}-{}",
            std::process::id(),
            stamp()
        ));
        for folder in ["home", "config", "data"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        Machine {
            root,
            password: server.password.clone(),
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// The folder `AppDirs` hangs `save-relay` from on this platform, where the game records
    /// live (`<data>/save-relay/games/`).
    fn data_dir(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.home().join("Library/Application Support")
        } else {
            self.root.join("data")
        }
    }

    /// The binary with `args`, on this machine's folders and the test password.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BINARY);
        command
            .args(args)
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("APPDATA", self.root.join("config"))
            .env("LOCALAPPDATA", self.root.join("data"))
            .env(TEST_PASSWORD_VAR, &self.password)
            .env_remove("SteamGamepadUI")
            .env_remove("XDG_CURRENT_DESKTOP")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn spawn(&self, args: &[&str]) -> Child {
        let mut child = self
            .command(args)
            .spawn()
            .expect("start the save-relay binary");
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(b"");
        }
        child
    }

    /// `args` with `--json` added: the exit code and the one-line envelope.
    fn json(&self, args: &[&str], stdin: &str) -> (i32, Value) {
        let mut with_json = args.to_vec();
        with_json.push("--json");
        let mut child = self
            .command(&with_json)
            .spawn()
            .expect("start the save-relay binary");
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(stdin.as_bytes());
        }
        let out = child.wait_with_output().expect("wait for save-relay");
        let code = out.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let envelope = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
            panic!(
                "not one JSON envelope ({error}): {stdout}, stderr {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (code, envelope)
    }

    /// The first run on this machine: `setup` against `server`, in the server folder `folder`.
    fn setup(&self, server: &Server, device: &str, folder: &str) {
        let (code, envelope) = self.json(
            &[
                "setup",
                "--service",
                "nextcloud",
                "--server",
                server.url.as_str(),
                "--user",
                server.user.as_str(),
                "--device",
                device,
                "--root",
                folder,
            ],
            &format!("{}\n", server.password),
        );
        assert_eq!(code, 0, "setup: {envelope}");
        assert_eq!(envelope["data"]["service"], "nextcloud");
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The machine of one test: set up, with its throwaway server folders registered for cleanup.
fn machine_of(test: &str, server: &Server) -> (Machine, ServerCleanup) {
    let machine = Machine::new(test, server);
    let save_root = format!("sr-cli-{test}-{}", stamp());
    machine.setup(server, "device-cli", &save_root);
    let cleanup = ServerCleanup {
        dav: server.dav(),
        folders: vec![format!("game-files/{}", app()), save_root],
    };
    (machine, cleanup)
}

/// The synthetic payload written to a source folder of its own, as a publisher stages it.
fn source_folder(machine: &Machine, files: &[(&str, Vec<u8>)]) -> PathBuf {
    let src = machine.root.join("src");
    for (rel, bytes) in files {
        let path = src.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
    }
    src
}

fn run_manifest(machine: &Machine, app: &str, src: &Path) -> Value {
    let (code, envelope) = machine.json(
        &[
            "game-files",
            "manifest",
            app,
            "--folder",
            src.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(code, 0, "manifest: {envelope}");
    envelope
}

fn run_publish(machine: &Machine, app: &str, src: &Path) -> Value {
    let (code, envelope) = machine.json(
        &[
            "game-files",
            "publish",
            app,
            host_os().token(),
            "--folder",
            src.to_str().unwrap(),
        ],
        "",
    );
    assert_eq!(code, 0, "publish: {envelope}");
    envelope
}

fn run_download(machine: &Machine, app: &str, dest: &Path, state: &Path) -> (i32, Value) {
    machine.json(
        &[
            "game-files",
            "download",
            app,
            "--dest",
            dest.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
            "--chunk",
            CHUNK,
        ],
        "",
    )
}

/// Every file of `files` in the destination at its size and SHA-256.
fn assert_installed(dest: &Path, files: &[(&str, Vec<u8>)]) {
    for (rel, bytes) in files {
        let written = fs::read(dest.join(rel)).unwrap_or_else(|e| {
            panic!(
                "{} is not in the destination: {e}",
                dest.join(rel).display()
            )
        });
        assert_eq!(written.len(), bytes.len(), "{rel}");
        assert_eq!(sha(&written), sha(bytes), "{rel}");
    }
}

/// The manifest and publish of the synthetic payload, with the envelopes checked; then the
/// server holds the manifest and every file byte for byte.
#[test]
#[ignore = "needs a WebDAV server: see the file comment"]
fn manifest_and_publish_put_the_files_on_the_server() {
    let Some(server) = Server::from_vars() else {
        eprintln!(
            "SKIPPED: SR_WEBDAV_SERVER, SR_WEBDAV_USER or SR_WEBDAV_PASSWORD is unset; nothing was checked"
        );
        return;
    };
    let (machine, _cleanup) = machine_of("manifest", &server);
    let app = app();
    let files = dataset();
    let src = source_folder(&machine, &files);

    let manifest = run_manifest(&machine, &app, &src);
    assert_eq!(manifest["command"], "game-files-manifest");
    assert_eq!(manifest["data"]["app_id"], app.as_str());
    assert_eq!(manifest["data"]["files_total"], 3);
    assert_eq!(
        manifest["data"]["bytes_total"].as_u64(),
        Some(total_bytes(&files))
    );
    assert!(!manifest["data"]["digest"]
        .as_str()
        .unwrap_or_default()
        .is_empty());
    assert!(
        src.join("manifest.json").is_file(),
        "the manifest command wrote manifest.json into the folder"
    );

    let published = run_publish(&machine, &app, &src);
    assert_eq!(published["command"], "game-files-publish");
    assert_eq!(published["data"]["app_id"], app.as_str());
    assert_eq!(published["data"]["os"], host_os().token());
    assert_eq!(published["data"]["files_total"], 3);
    assert_eq!(published["data"]["files_uploaded"], 3);
    assert_eq!(published["data"]["files_skipped"], 0);
    assert_eq!(
        published["data"]["bytes_uploaded"].as_u64(),
        Some(total_bytes(&files))
    );
    assert_eq!(
        published["data"]["remote_root"].as_str(),
        Some(format!("game-files/{}/{}", app, host_os().token()).as_str())
    );
    assert_eq!(
        published["data"]["manifest_path"].as_str(),
        Some(remote_manifest_path(&app, host_os()).as_str())
    );

    let dav = server.dav();
    let (remote_manifest, _) = dav
        .get(&remote_manifest_path(&app, host_os()))
        .unwrap_or_else(|e| panic!("the published manifest: {e}"));
    assert_eq!(
        remote_manifest,
        fs::read(src.join("manifest.json")).unwrap()
    );
    for (rel, bytes) in &files {
        let (remote, _) = dav
            .get(&remote_file_path(&app, host_os(), rel))
            .unwrap_or_else(|e| panic!("the published {rel}: {e}"));
        assert_eq!(&remote, bytes, "{rel} on the server");
    }
}

/// A download into an empty folder installs every file at its manifest size and SHA-256.
#[test]
#[ignore = "needs a WebDAV server: see the file comment"]
fn download_installs_every_file_with_its_size_and_hash() {
    let Some(server) = Server::from_vars() else {
        eprintln!(
            "SKIPPED: SR_WEBDAV_SERVER, SR_WEBDAV_USER or SR_WEBDAV_PASSWORD is unset; nothing was checked"
        );
        return;
    };
    let (machine, _cleanup) = machine_of("download", &server);
    let app = app();
    let files = dataset();
    let src = source_folder(&machine, &files);
    run_manifest(&machine, &app, &src);
    run_publish(&machine, &app, &src);

    let dest = machine.root.join("game");
    let state = machine.root.join("state");
    fs::create_dir_all(&dest).unwrap();
    fs::create_dir_all(&state).unwrap();
    let (code, envelope) = run_download(&machine, &app, &dest, &state);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["command"], "game-files-download");
    assert_eq!(envelope["data"]["state"], "complete");
    assert_eq!(envelope["data"]["files_done"], 3);
    assert_eq!(envelope["data"]["downloaded_files"], 3);
    assert_eq!(envelope["data"]["skipped_files"], 0);
    // The empty file needs no range request: only the other two payloads were fetched.
    assert_eq!(
        envelope["data"]["bytes_fetched"].as_u64(),
        Some(total_bytes(&files))
    );
    assert_installed(&dest, &files);
}

/// A download killed once the big file's first chunk is durable resumes on the next run: the
/// two files before it in manifest order are already verified and are not fetched again, and
/// the big file lands whole. The counts come from the command's own `--json` envelope, not
/// from timing.
#[test]
#[ignore = "needs a WebDAV server: see the file comment"]
fn a_killed_download_resumes_and_skips_the_verified_files() {
    let Some(server) = Server::from_vars() else {
        eprintln!(
            "SKIPPED: SR_WEBDAV_SERVER, SR_WEBDAV_USER or SR_WEBDAV_PASSWORD is unset; nothing was checked"
        );
        return;
    };
    let (machine, _cleanup) = machine_of("resume", &server);
    let app = app();
    let files = dataset();
    let src = source_folder(&machine, &files);
    run_manifest(&machine, &app, &src);
    run_publish(&machine, &app, &src);

    let dest = machine.root.join("game");
    let state = machine.root.join("state");
    fs::create_dir_all(&dest).unwrap();
    fs::create_dir_all(&state).unwrap();
    let args = [
        "game-files",
        "download",
        app.as_str(),
        "--dest",
        dest.to_str().unwrap(),
        "--state",
        state.to_str().unwrap(),
        "--chunk",
        CHUNK,
    ];

    // The first run, killed once the big file's part file holds its first chunk. The part
    // file exists only once the engine reached the big file, so the two smaller files are
    // already installed by then.
    let mut child = machine.spawn(&args);
    let part = state
        .join("parts")
        .join(format!("{}.part", part_id("zz-big.bin")));
    let deadline = Instant::now() + Duration::from_secs(120);
    let killed_at = loop {
        if let Some(status) = child
            .try_wait()
            .expect("wait for the first download to end")
        {
            panic!("the first download ended on its own ({status}); the big file is too small to stop mid-way");
        }
        let len = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if len >= CHUNK.parse::<u64>().unwrap() {
            break len;
        }
        assert!(
            Instant::now() < deadline,
            "the first download never reached its first chunk"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    child.kill().expect("stop the first download");
    child.wait().expect("reap the first download");
    assert!(
        killed_at < BIG as u64,
        "the big file finished before the kill"
    );
    assert!(dest.join("empty.bin").is_file());
    assert!(dest.join("sub/inside.bin").is_file());
    assert!(
        !dest.join("zz-big.bin").exists(),
        "the killed file is not in the destination"
    );

    // The second run finishes it: the verified files are skipped, the big one fetched.
    let (code, envelope) = machine.json(&args, "");
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["command"], "game-files-download");
    assert_eq!(envelope["data"]["state"], "complete");
    assert_eq!(envelope["data"]["downloaded_files"], 1);
    assert_eq!(envelope["data"]["skipped_files"], 2);
    let fetched = envelope["data"]["bytes_fetched"].as_u64().unwrap();
    assert!(
        fetched > 0 && fetched <= BIG as u64,
        "the resumed run fetched {fetched} bytes: {envelope}"
    );
    assert_installed(&dest, &files);
}

/// A machine that syncs saves has a stand-in save file beside the game-files tree: the
/// download leaves it byte for byte as it was, and writes nothing else into its folder.
#[test]
#[ignore = "needs a WebDAV server: see the file comment"]
fn a_standin_save_file_beside_the_tree_is_untouched() {
    let Some(server) = Server::from_vars() else {
        eprintln!(
            "SKIPPED: SR_WEBDAV_SERVER, SR_WEBDAV_USER or SR_WEBDAV_PASSWORD is unset; nothing was checked"
        );
        return;
    };
    let (machine, _cleanup) = machine_of("saves", &server);
    let app = app();

    // A remembered game whose saves folder is a sibling of the tree, with a stand-in save in
    // it: the game-files commands must see the folder and leave it alone.
    let saves = machine.root.join("saves");
    fs::create_dir_all(&saves).unwrap();
    let save = saves.join("slot1.sav");
    let save_bytes = b"stand-in save, chapter one";
    fs::write(&save, save_bytes).unwrap();
    let records = machine.data_dir().join("save-relay").join("games");
    fs::create_dir_all(&records).unwrap();
    let record = serde_json::json!({
        "manifest": {
            "format": 1,
            "id": "sr-cli-game",
            "name": "SR CLI stand-in game",
            "saves": {},
            "saves_from": "launcher",
            "include": ["**/*.sav"],
        },
        "saves_dir": saves.to_str().unwrap(),
    });
    fs::write(records.join("sr-cli-game.json"), record.to_string()).unwrap();

    let files = dataset();
    let src = source_folder(&machine, &files);
    run_manifest(&machine, &app, &src);
    run_publish(&machine, &app, &src);

    let dest = machine.root.join("game");
    let state = machine.root.join("state");
    fs::create_dir_all(&dest).unwrap();
    fs::create_dir_all(&state).unwrap();
    let (code, envelope) = run_download(&machine, &app, &dest, &state);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["data"]["state"], "complete");
    assert_installed(&dest, &files);

    assert_eq!(
        fs::read(&save).unwrap(),
        save_bytes.to_vec(),
        "the stand-in save"
    );
    let mut names: Vec<String> = fs::read_dir(&saves)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["slot1.sav".to_string()],
        "nothing else in the saves folder"
    );
}
