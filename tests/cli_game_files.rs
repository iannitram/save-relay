//! `save-relay game-files plan|download|cleanup` (#310) end to end through
//! `cli::run_with_net`: the real `Dropbox` source over a local server that speaks ranged
//! downloads (`support_gamefiles`), `MemoryStore` credentials and a temp-folder machine.
//! Envelopes, text progress, exit codes, the folder refusals, busy, resume after an
//! interruption and after Ctrl-C, and the explicit legacy root.
#![cfg(feature = "http")]
#![allow(clippy::arc_with_non_send_sync)]

mod support_gamefiles;

use save_relay::cli::{
    request_interrupt, run_with_net, run_with_net_and_stderr, Net, EXIT_CANCELLED,
};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::fake::{FakeDrive, REFRESH_TOKEN};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::{Config, GameRecord, LocalStore, MirrorConfig};
use save_relay::manifest::Manifest;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::MemoryRemote;
use save_relay::service::{token_account, Service};
use save_relay::{Error, Result};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use support_gamefiles::*;

const T0: u64 = 1_793_476_260;
const ACCOUNT: &str = "fake@example.com";
const APP: &str = "ios-one";
/// 64 KiB: a 300 kB file takes five requests.
const CHUNK: &str = "65536";

static NEXT: AtomicUsize = AtomicUsize::new(0);
/// The Ctrl-C flag is one per process, so the tests that download take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[test]
fn exhausted_download_retryable_error_says_how_to_resume_in_text_only() {
    let _turn = serial();
    let m = Machine::signed_in(&[("file.bin", b"payload")]);
    m.gate.left.store(0, Ordering::SeqCst);
    let text_command = m.with("download", "--retries 0");
    let (code, text) = m.line(&text_command);
    assert_eq!(code, 5);
    assert!(
        text.ends_with("Run the same command again to continue; what was fetched is kept.\n"),
        "{text}"
    );

    let (json_code, json) = m.json(&format!("{text_command} --json"));
    assert_eq!(json_code, 5);
    assert_eq!(
        json["error"]["message"],
        "the server is unreachable: the line went dead"
    );
}

fn stderr_of(m: &Machine, line: &str) -> (i32, String, String) {
    let args: Vec<String> = line.split_whitespace().map(String::from).collect();
    m.args_with_stderr(&args)
}

#[test]
fn a_silent_server_retry_goes_to_stderr_only_in_text_mode() {
    let _turn = serial();
    let m = Machine::signed_in(&[("file.bin", b"payload")]);
    m.gate.silent_first.store(1, Ordering::SeqCst);
    let command = m.with("download", "--retries 2");
    let (code, out, err) = stderr_of(&m, &command);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        err.contains("save-relay: no answer for 60 s; trying again in 1 s (attempt 1 of 2)\n"),
        "{err}"
    );
    assert!(!out.contains("trying again"), "{out}");
}

#[test]
fn a_silent_server_retry_leaves_json_stderr_empty_and_stdout_one_line() {
    let _turn = serial();
    let m = Machine::signed_in(&[("file.bin", b"payload")]);
    m.gate.silent_first.store(1, Ordering::SeqCst);
    let command = format!("{} --json", m.with("download", "--retries 2"));
    let (code, out, err) = stderr_of(&m, &command);
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(err, "");
    assert_eq!(out.trim_end().lines().count(), 1, "{out}");
    let envelope: Value = serde_json::from_str(out.trim_end()).unwrap();
    assert_eq!(envelope["ok"], true);
}

#[test]
fn a_busy_server_retry_says_the_server_asked_us_to_wait() {
    let _turn = serial();
    let m = Machine::signed_in(&[("file.bin", b"payload")]);
    m.gate.busy_first.store(1, Ordering::SeqCst);
    let command = m.with("download", "--retries 2");
    let (code, out, err) = stderr_of(&m, &command);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        err.contains(
            "save-relay: the server asked us to wait; trying again in 1 s (attempt 1 of 2)\n"
        ),
        "{err}"
    );
    assert!(!out.contains("asked us to wait"), "{out}");
}

fn clock() -> u64 {
    T0
}

fn no_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser".into()))
}

fn clients() -> ClientSet {
    ClientSet {
        google_desktop: Client {
            id: "g",
            secret: Some("s"),
        },
        google_device: Client {
            id: "g",
            secret: Some("s"),
        },
        dropbox: Client {
            id: "test-dropbox-app-key",
            secret: None,
        },
    }
}

/// Passes requests through, counting the ones that read file content (the manifest and every
/// chunk). Once `left` runs out it answers `Unreachable`; `interrupt_after` asks the download to
/// stop (as Ctrl-C does) when that many have been served.
struct Gate {
    inner: Arc<LocalTransport>,
    left: AtomicI64,
    interrupt_after: AtomicI64,
    /// The next download requests that fail with no answer, then the gate serves.
    silent_first: AtomicI64,
    /// The next download requests the server answers "busy" to, then the gate serves.
    busy_first: AtomicI64,
}

impl Gate {
    fn new(inner: Arc<LocalTransport>) -> Arc<Gate> {
        Arc::new(Gate {
            inner,
            left: AtomicI64::new(i64::MAX),
            interrupt_after: AtomicI64::new(i64::MAX),
            silent_first: AtomicI64::new(0),
            busy_first: AtomicI64::new(0),
        })
    }
}

impl Transport for Gate {
    fn send(&self, request: &Request) -> Result<Response> {
        if request.url.contains("/files/download") {
            if self.silent_first.fetch_sub(1, Ordering::SeqCst) > 0 {
                return Err(Error::Unreachable("the line went dead".into()));
            }
            if self.busy_first.fetch_sub(1, Ordering::SeqCst) > 0 {
                return Err(Error::RateLimited {
                    message: "slow down".into(),
                    retry_after_secs: None,
                });
            }
            if self.left.fetch_sub(1, Ordering::SeqCst) <= 0 {
                return Err(Error::Unreachable("the line went dead".into()));
            }
            if self.interrupt_after.fetch_sub(1, Ordering::SeqCst) == 1 {
                request_interrupt();
            }
        }
        self.inner.send(request)
    }
}

struct Machine {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
    server: RangeServer,
    gate: Arc<Gate>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = save_relay::gamefiles::readonly::remove_tree_writable(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Machine {
    /// A set-up Dropbox machine with `APP` on the server.
    fn new(files: &[(&str, &[u8])]) -> Machine {
        let machine = Machine::bare();
        machine.server.put_game(APP, files);
        machine
    }

    fn bare() -> Machine {
        let root = std::env::temp_dir().join(format!(
            "sr-cli-gf-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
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
        let server = RangeServer::start();
        let gate = Gate::new(server.transport());
        Machine {
            root,
            store,
            vars,
            creds: MemoryStore::new(),
            server,
            gate,
        }
    }

    fn sign_in(&self) {
        self.store
            .save_config(&Config {
                format: 1,
                server: "dropbox".into(),
                user: ACCOUNT.into(),
                root: "save-relay".into(),
                device: "desk".into(),
            })
            .unwrap();
        self.creds
            .set(
                &token_account(Service::Dropbox, ACCOUNT).unwrap(),
                &Secret::new(REFRESH_TOKEN.to_string()),
            )
            .unwrap();
    }

    fn signed_in(files: &[(&str, &[u8])]) -> Machine {
        let machine = Machine::new(files);
        machine.sign_in();
        machine
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Remember a game whose saves live in `saves`.
    fn game_with_saves(&self, saves: &Path) {
        let manifest = Manifest::from_json(
            r#"{"format":1,"id":"demo-game","name":"Demo Game","saves_from":"launcher","saves":{},"include":["**/*.sav"]}"#,
        )
        .unwrap();
        self.store
            .save_game(&GameRecord {
                manifest,
                saves_dir: Some(saves.to_path_buf()),
            })
            .unwrap();
    }

    fn line(&self, line: &str) -> (i32, String) {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        self.args(&args)
    }

    fn args(&self, args: &[String]) -> (i32, String) {
        let (code, out, _) = self.args_with_stderr(args);
        (code, out)
    }

    /// Like `args`, with what the command wrote to standard error as a third part.
    fn args_with_stderr(&self, args: &[String]) -> (i32, String, String) {
        let transport: Arc<dyn Transport> = self.gate.clone();
        let net = Net {
            transport,
            open_browser: &no_browser,
            clients: clients(),
            game_mode: false,
            clock,
        };
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let code = run_with_net_and_stderr(
            args,
            &mut std::io::empty(),
            &mut output,
            &MemoryRemote::new(),
            &self.creds,
            &self.store,
            &self.vars,
            T0,
            &net,
            &mut errors,
        );
        (
            code,
            String::from_utf8(output).unwrap(),
            String::from_utf8(errors).unwrap(),
        )
    }

    /// `line --json`, out of the one envelope line.
    fn json(&self, line: &str) -> (i32, Value) {
        let (code, out) = self.line(&format!("{line} --json"));
        assert_eq!(
            out.trim_end().lines().count(),
            1,
            "one envelope line: {out}"
        );
        let envelope: Value = serde_json::from_str(out.trim_end()).unwrap();
        assert!(
            !out.contains(REFRESH_TOKEN),
            "no token in the output: {out}"
        );
        (code, envelope)
    }

    fn with(&self, sub: &str, extra: &str) -> String {
        format!(
            "game-files {sub} {APP} --dest {} --state {} {extra}",
            self.dir("game").display(),
            self.dir("state").display()
        )
    }
}

fn two_files() -> (Vec<u8>, Vec<u8>) {
    (body(1, 300_000), body(2, 30_000))
}

#[test]
fn plan_reports_what_a_download_would_do_and_changes_nothing() {
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("data/big.bin", &big), ("small.bin", &small)]);
    let (code, e) = m.json(&m.with("plan", ""));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["ok"], true);
    assert_eq!(e["command"], "game-files-plan");
    assert_eq!(e["data"]["app_id"], APP);
    assert_eq!(e["data"]["files_total"], 2);
    assert_eq!(e["data"]["bytes_to_fetch"], 330_000);
    assert_eq!(e["data"]["files_missing"], 2);
    assert!(!m.dir("game").exists(), "plan wrote the destination");
    assert!(!m.dir("state").exists(), "plan wrote the state folder");

    let (code, text) = m.line(&m.with("plan", ""));
    assert_eq!(code, 0);
    assert!(text.contains("2 files"), "{text}");
}

#[test]
fn download_installs_the_files_with_progress_lines_in_text_mode() {
    let _turn = serial();
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("data/big.bin", &big), ("small.bin", &small)]);
    let (code, text) = m.line(&m.with("download", &format!("--chunk {CHUNK}")));
    assert_eq!(code, 0, "{text}");
    assert_eq!(fs::read(m.dir("game/data/big.bin")).unwrap(), big);
    assert_eq!(fs::read(m.dir("game/small.bin")).unwrap(), small);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= 3, "progress lines then a result: {text}");
    assert!(lines[0].starts_with(APP), "{text}");
    assert!(
        lines.last().unwrap().contains("complete"),
        "last line says complete: {text}"
    );
    assert!(text.contains("data/big.bin"), "{text}");
}

#[test]
fn download_json_is_one_envelope_with_the_final_progress() {
    let _turn = serial();
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("data/big.bin", &big), ("small.bin", &small)]);
    let (code, e) = m.json(&m.with("download", &format!("--chunk {CHUNK}")));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["command"], "game-files-download");
    let data = &e["data"];
    assert_eq!(data["state"], "complete");
    assert_eq!(data["files_done"], 2);
    assert_eq!(data["bytes_done"], 330_000);
    assert_eq!(data["downloaded_files"], 2);
    assert_eq!(data["skipped_files"], 0);
    assert_eq!(data["bytes_fetched"], 330_000);

    // A second run finds everything in place and fetches no payload.
    let (code, e) = m.json(&m.with("download", &format!("--chunk {CHUNK}")));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["downloaded_files"], 0);
    assert_eq!(e["data"]["skipped_files"], 2);
    assert_eq!(e["data"]["bytes_fetched"], 0);
}

// ---------------------------------------------------------------------------------------
// Errors and exit codes
// ---------------------------------------------------------------------------------------

#[test]
fn usage_errors_are_exit_2_envelopes_named_for_the_subcommand() {
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let d = m.dir("game");
    let s = m.dir("state");
    let (d, s) = (d.display(), s.display());
    let cases: Vec<(String, &str)> = vec![
        ("game-files".into(), "game-files"),
        ("game-files frobnicate".into(), "game-files"),
        ("game-files plan".into(), "game-files-plan"),
        (
            format!("game-files plan {APP} --state {s}"),
            "game-files-plan",
        ),
        (
            format!("game-files plan {APP} --dest {d}"),
            "game-files-plan",
        ),
        (
            format!("game-files plan Bad_ID --dest {d} --state {s}"),
            "game-files-plan",
        ),
        (
            format!("game-files download {APP} --dest {d} --state {s} --chunk 0"),
            "game-files-download",
        ),
        (
            format!("game-files download {APP} --dest {d} --state {s} --chunk x"),
            "game-files-download",
        ),
        (
            format!("game-files download {APP} --dest {d} --state {s} --retries 99"),
            "game-files-download",
        ),
        (
            format!("game-files download {APP} --dest {d} --state {s} --bogus"),
            "game-files-download",
        ),
        (
            format!("game-files download {APP} extra --dest {d} --state {s}"),
            "game-files-download",
        ),
        ("game-files cleanup".into(), "game-files-cleanup"),
        (
            format!("game-files cleanup --dest {d} --state {s}"),
            "game-files-cleanup",
        ),
        // `--legacy-root` must be relative, clean and explicit.
        (
            format!("game-files plan {APP} --dest {d} --state {s} --legacy-root /abs/root"),
            "game-files-plan",
        ),
        (
            format!("game-files plan {APP} --dest {d} --state {s} --legacy-root a/../b"),
            "game-files-plan",
        ),
        (
            format!("game-files plan {APP} --dest {d} --state {s} --legacy-root C:/x"),
            "game-files-plan",
        ),
        (
            format!("game-files plan {APP} --dest {d} --state {s} --legacy-root a//b"),
            "game-files-plan",
        ),
    ];
    for (line, name) in cases {
        let (code, e) = m.json(&line);
        assert_eq!(code, 2, "{line}: {e}");
        assert_eq!(e["ok"], false, "{line}");
        assert_eq!(e["command"], name, "{line}");
        assert_eq!(e["error"]["code"], "usage", "{line}: {e}");
        assert!(e["error"]["class"].is_string(), "{line}: class: {e}");
    }
    assert!(!m.dir("game").exists());
}

#[test]
fn a_machine_that_is_not_set_up_gets_not_set_up_exit_4() {
    let m = Machine::new(&[("a.bin", b"abc")]);
    for sub in ["plan", "download"] {
        let (code, e) = m.json(&m.with(sub, ""));
        assert_eq!(code, 4, "{e}");
        assert_eq!(e["error"]["code"], "not_set_up");
        assert_eq!(e["command"], format!("game-files-{sub}"));
    }
    // Set up, but the sign-in is gone from the credential store.
    m.sign_in();
    m.creds
        .delete(&token_account(Service::Dropbox, ACCOUNT).unwrap())
        .unwrap();
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 4, "{e}");
    assert_eq!(e["error"]["code"], "not_set_up");
    assert!(!m.dir("game").exists());
    let (code, text) = m.line(&m.with("plan", ""));
    assert_eq!(code, 4);
    assert!(text.starts_with("save-relay:"), "{text}");
}

/// Before the merge with the provider lane, Nextcloud had no game source and answered
/// `range_unsupported` (exit 5). Every service has one now (`service::open_game_source`), so a
/// Nextcloud setup without its stored app password is `not_set_up` (exit 4), like Dropbox
/// without its token above.
#[test]
fn a_nextcloud_setup_without_its_app_password_is_not_set_up() {
    let m = Machine::new(&[("a.bin", b"abc")]);
    m.store
        .save_config(&Config {
            format: 1,
            server: "https://cloud.example.org".into(),
            user: "alice".into(),
            root: "save-relay".into(),
            device: "desk".into(),
        })
        .unwrap();
    let (code, e) = m.json(&m.with("plan", ""));
    assert_eq!(code, 4, "{e}");
    assert_eq!(e["error"]["code"], "not_set_up");
}

#[test]
fn a_manifest_that_names_a_path_outside_the_folder_is_manifest_invalid_exit_2() {
    let _turn = serial();
    let m = Machine::signed_in(&[]);
    m.server.put(
        &format!("game-files/{APP}/{OS}/manifest.json"),
        manifest(APP, &[("../escape.bin", b"abc")]),
    );
    for sub in ["plan", "download"] {
        let (code, e) = m.json(&m.with(sub, ""));
        assert_eq!(code, 2, "{e}");
        assert_eq!(e["error"]["code"], "manifest_invalid");
    }
    assert!(!m.dir("escape.bin").exists());
}

#[test]
fn a_manifest_missing_on_the_server_is_not_yet_uploaded_exit_5() {
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let (code, e) = m.json(&format!(
        "game-files plan nothing-here --dest {} --state {}",
        m.dir("game").display(),
        m.dir("state").display()
    ));
    assert_eq!(code, 5, "{e}");
    assert_eq!(e["error"]["code"], "not_yet_uploaded");
}

#[test]
fn a_different_file_in_the_way_is_destination_conflict_exit_1_and_is_kept() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc"), ("b.bin", b"def")]);
    fs::create_dir_all(m.dir("game")).unwrap();
    fs::write(m.dir("game/a.bin"), b"player data").unwrap();
    let (code, e) = m.json(&m.with("plan", ""));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["conflict_count"], 1);
    assert_eq!(e["data"]["conflicts"][0], "a.bin");
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "destination_conflict");
    assert_eq!(fs::read(m.dir("game/a.bin")).unwrap(), b"player data");
}

#[test]
fn another_download_on_the_same_state_folder_is_busy_exit_1() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    fs::create_dir_all(m.dir("state")).unwrap();
    let held = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(m.dir("state/lock"))
        .unwrap();
    held.lock().unwrap();
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "busy");
    assert_eq!(e["error"]["class"], "retryable");
    drop(held);
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 0, "{e}");
}

// ---------------------------------------------------------------------------------------
// Folder refusals (the saves folder, each other, foreign state)
// ---------------------------------------------------------------------------------------

#[test]
fn dest_and_state_may_not_touch_the_saves_folder_or_each_other() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let saves = m.dir("games/demo/saves");
    fs::create_dir_all(&saves).unwrap();
    m.game_with_saves(&saves);
    let game = m.dir("games/demo");
    let other = m.dir("elsewhere");
    // (A game folder that holds a saves folder is allowed, if the manifest keeps clear of it:
    // see `a_game_folder_may_hold_the_saves_folder_unless_the_manifest_reaches_it`.)
    let cases: Vec<(PathBuf, PathBuf)> = vec![
        (saves.clone(), other.join("s")),
        (saves.join("inside"), other.join("s")),
        (other.join("g"), saves.clone()),
        (other.join("g"), saves.join("state")),
        (other.join("g"), game.clone()),
        // A `..` path to the same folder.
        (other.join("../games/demo/saves"), other.join("s")),
        // dest and state inside each other, or the same.
        (other.join("g"), other.join("g/state")),
        (other.join("g/dest"), other.join("g")),
        (other.join("g"), other.join("g")),
        // This program's own folders.
        (m.root.join("config/save-relay"), other.join("s")),
        (other.join("g"), m.root.join("data/save-relay/games")),
    ];
    for (dest, state) in cases {
        for sub in ["plan", "download"] {
            let line = format!(
                "game-files {sub} {APP} --dest {} --state {}",
                dest.display(),
                state.display()
            );
            let (code, e) = m.json(&line);
            assert_eq!(code, 1, "{line}: {e}");
            assert_eq!(e["error"]["code"], "destination_conflict", "{line}: {e}");
        }
    }
    // Nothing was created by any refusal.
    assert!(!other.exists());
    assert_eq!(fs::read_dir(&saves).unwrap().count(), 0);
    // And folders of their own are fine.
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 0, "{e}");
}

#[test]
fn a_game_folder_may_hold_the_saves_folder_unless_the_manifest_reaches_it() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc"), ("saves/b.bin", b"def")]);
    let game = m.dir("games/demo");
    let saves = game.join("user");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("slot1.sav"), b"precious").unwrap();
    m.game_with_saves(&saves);
    let state = m.dir("elsewhere/state");
    let line = |sub: &str| {
        format!(
            "game-files {sub} {APP} --dest {} --state {}",
            game.display(),
            state.display()
        )
    };
    // `a.bin` and `saves/b.bin` are clear of `user/`: plan and download work.
    for sub in ["plan", "download"] {
        let (code, e) = m.json(&line(sub));
        assert_eq!(code, 0, "{sub}: {e}");
    }
    assert_eq!(fs::read(game.join("a.bin")).unwrap(), b"abc");
    assert_eq!(fs::read(saves.join("slot1.sav")).unwrap(), b"precious");
    // A manifest that reaches the saves folder is refused, before anything is written.
    let m = Machine::signed_in(&[("a.bin", b"abc"), ("saves/x.bin", b"def")]);
    let game = m.dir("games/demo");
    let saves = game.join("saves");
    fs::create_dir_all(&saves).unwrap();
    m.game_with_saves(&saves);
    for sub in ["plan", "download"] {
        let line = format!(
            "game-files {sub} {APP} --dest {} --state {}",
            game.display(),
            m.dir("elsewhere/state").display()
        );
        let (code, e) = m.json(&line);
        assert_eq!(code, 1, "{sub}: {e}");
        assert_eq!(e["error"]["code"], "destination_conflict", "{sub}: {e}");
    }
    assert!(!game.join("a.bin").exists());
    assert_eq!(fs::read_dir(&saves).unwrap().count(), 0);
}

#[test]
fn cleanup_refuses_the_saves_folder() {
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let saves = m.dir("saves");
    fs::create_dir_all(saves.join("parts")).unwrap();
    fs::write(saves.join("parts/slot1.sav"), b"precious").unwrap();
    m.game_with_saves(&saves);
    for state in [saves.clone(), saves.join("parts"), m.root.clone()] {
        let (code, e) = m.json(&format!("game-files cleanup --state {}", state.display()));
        assert_eq!(code, 1, "{e}");
        assert_eq!(e["error"]["code"], "destination_conflict");
    }
    assert_eq!(
        fs::read(saves.join("parts/slot1.sav")).unwrap(),
        b"precious"
    );
}

#[test]
fn a_folder_with_other_files_is_never_used_as_state() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let state = m.dir("state");
    fs::create_dir_all(state.join("parts")).unwrap();
    fs::write(state.join("parts/notes.txt"), b"mine").unwrap();
    fs::write(state.join("notes.txt"), b"mine").unwrap();
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "destination_conflict");
    let (code, e) = m.json(&format!("game-files cleanup --state {}", state.display()));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "destination_conflict");
    assert_eq!(fs::read(state.join("notes.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(state.join("parts/notes.txt")).unwrap(), b"mine");
}

/// A `parts` folder of someone else's files is not ours, even with nothing else beside it.
#[test]
fn a_state_holding_only_a_foreign_parts_folder_is_never_swept_or_deleted() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let state = m.dir("state");
    fs::create_dir_all(state.join("parts")).unwrap();
    fs::write(state.join("parts/notes.txt"), b"mine").unwrap();
    fs::write(
        state.join("parts/ffffffffffffffffffffffffffffffff.part"),
        b"x",
    )
    .unwrap();
    for line in [
        m.with("download", ""),
        format!("game-files cleanup --state {}", state.display()),
    ] {
        let (code, e) = m.json(&line);
        assert_eq!(code, 1, "{e}");
        assert_eq!(e["error"]["code"], "destination_conflict", "{e}");
    }
    assert_eq!(fs::read(state.join("parts/notes.txt")).unwrap(), b"mine");
    // A subfolder or a stray `lock` folder is foreign too.
    fs::remove_file(state.join("parts/notes.txt")).unwrap();
    fs::remove_file(state.join("parts/ffffffffffffffffffffffffffffffff.part")).unwrap();
    fs::create_dir_all(state.join("parts/sub")).unwrap();
    let (code, e) = m.json(&format!("game-files cleanup --state {}", state.display()));
    assert_eq!(code, 1, "{e}");
    fs::remove_dir_all(state.join("parts/sub")).unwrap();
    fs::create_dir_all(state.join("lock")).unwrap();
    let (code, e) = m.json(&format!("game-files cleanup --state {}", state.display()));
    assert_eq!(code, 1, "{e}");
}

/// Leftovers of an interrupted run (a crashed atomic write) do not lock the user out. The
/// engine's atomic write (`fsx::Dir::write_atomic`) leaves `<name>.tmp`, so those are the
/// leftovers here (the lane's `craft_tmp` names came from the engine before the merge, which
/// no longer writes them).
#[test]
fn a_crashed_runs_leftovers_are_still_ours() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let state = m.dir("state");
    fs::create_dir_all(state.join("parts")).unwrap();
    // A run claims the folder (writes the ownership marker) before it writes anything else, so
    // a crashed run's leftovers always sit beside the marker. A markerless folder holding a
    // `session.json.tmp` is not adopted any more (a foreign file with that name must survive):
    // see `a_state_folder_holding_only_a_foreign_session_file_is_not_adopted`.
    fs::write(
        state.join(".save-relay-state"),
        b"save-relay game-files state folder; the library deletes only its own staging here
",
    )
    .unwrap();
    fs::write(state.join("session.json.tmp"), b"x").unwrap();
    fs::write(
        state.join("parts/0123456789abcdef0123456789abcdef.json.tmp"),
        b"x",
    )
    .unwrap();
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 0, "{e}");
}

/// A `parts` link (or Windows junction) into another folder is never swept through.
#[test]
fn a_parts_link_in_the_state_folder_is_refused_and_its_target_kept() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let target = m.dir("precious");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("keep.txt"), b"mine").unwrap();
    let state = m.dir("state");
    fs::create_dir_all(&state).unwrap();
    let link = state.join("parts");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).unwrap();
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        if !made.status.success() {
            eprintln!("cannot make a junction here; skipped");
            return;
        }
    }
    for line in [
        m.with("download", ""),
        format!("game-files cleanup --state {}", state.display()),
    ] {
        let (code, e) = m.json(&line);
        assert_eq!(code, 1, "{e}");
        assert_eq!(e["error"]["code"], "destination_conflict", "{e}");
    }
    assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"mine");
}

/// `link/..` is the parent of the link's target, so it cannot slip a dest into a saves folder.
#[cfg(unix)]
#[test]
fn a_dotdot_after_a_link_is_read_as_the_file_system_reads_it() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let saves = m.dir("srv/saves");
    fs::create_dir_all(saves.join("sub")).unwrap();
    m.game_with_saves(&saves);
    let other = m.dir("elsewhere");
    fs::create_dir_all(&other).unwrap();
    std::os::unix::fs::symlink(saves.join("sub"), other.join("l")).unwrap();
    // `elsewhere/l/../x` is `srv/saves/x`, not `elsewhere/x`.
    let line = format!(
        "game-files download {APP} --dest {} --state {}",
        other.join("l/../x").display(),
        other.join("s").display()
    );
    let (code, e) = m.json(&line);
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "destination_conflict", "{e}");
    assert!(!saves.join("x").exists());
}

/// A check that cannot read the remembered games must not pass.
#[test]
fn an_unreadable_game_record_refuses_instead_of_skipping_its_saves_folder() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let saves = m.dir("saves");
    fs::create_dir_all(&saves).unwrap();
    m.game_with_saves(&saves);
    let record = m.dir("data/save-relay/games/demo-game.json");
    assert!(record.exists(), "the record is where the test expects");
    fs::write(&record, b"{ not json").unwrap();
    for line in [
        m.with("plan", ""),
        m.with("download", ""),
        format!("game-files cleanup --state {}", m.dir("state").display()),
    ] {
        let (code, e) = m.json(&line);
        assert_eq!(code, 1, "{line}: {e}");
        assert_eq!(e["error"]["code"], "destination_conflict", "{line}: {e}");
    }
    assert!(!m.dir("game").exists());
}

// ---------------------------------------------------------------------------------------
// Resume, Ctrl-C, cleanup
// ---------------------------------------------------------------------------------------

#[test]
fn a_dropped_line_keeps_the_checkpoint_and_the_next_run_resumes_mid_file() {
    let _turn = serial();
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("a-big.bin", &big), ("b-small.bin", &small)]);
    // The manifest, then two chunks of the big file, then the line goes dead.
    m.gate.left.store(3, Ordering::SeqCst);
    let (code, e) = m.json(&m.with("download", &format!("--chunk {CHUNK} --retries 0")));
    assert_eq!(code, 5, "{e}");
    assert_eq!(e["error"]["code"], "server_unreachable");
    assert_eq!(e["error"]["class"], "retryable");
    assert!(!m.dir("game/a-big.bin").exists(), "nothing half-installed");
    assert!(m.dir("state/session.json").exists(), "the checkpoint stays");

    m.gate.left.store(i64::MAX, Ordering::SeqCst);
    m.server.clear_log();
    let (code, e) = m.json(&m.with("download", &format!("--chunk {CHUNK} --retries 0")));
    assert_eq!(code, 0, "{e}");
    assert_eq!(fs::read(m.dir("game/a-big.bin")).unwrap(), big);
    assert_eq!(fs::read(m.dir("game/b-small.bin")).unwrap(), small);
    let fetched = e["data"]["bytes_fetched"].as_u64().unwrap();
    assert!(
        fetched <= 330_000 - 65_536,
        "the durable chunks were not fetched again: {fetched}"
    );
    let starts: Vec<String> = m
        .server
        .log()
        .into_iter()
        .filter(|(path, _)| path.ends_with("a-big.bin"))
        .filter_map(|(_, range)| range)
        .collect();
    assert!(
        starts.first().is_some_and(|r| !r.starts_with("bytes=0-")),
        "resumed past the start: {starts:?}"
    );
}

#[test]
fn ctrl_c_stops_after_a_durable_chunk_with_exit_7_and_a_later_run_continues() {
    let _turn = serial();
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("a-big.bin", &big), ("b-small.bin", &small)]);
    // Ctrl-C arrives while the second chunk of the big file is being read.
    m.gate.interrupt_after.store(3, Ordering::SeqCst);
    let (code, e) = m.json(&m.with("download", &format!("--chunk {CHUNK}")));
    assert_eq!(code, EXIT_CANCELLED, "{e}");
    assert_eq!(e["ok"], true);
    assert_eq!(e["data"]["state"], "cancelled");
    assert!(e["data"]["bytes_done"].as_u64().unwrap() >= 65_536);
    assert!(!m.dir("game/a-big.bin").exists());
    assert!(m.dir("state/session.json").exists());

    m.gate.interrupt_after.store(i64::MAX, Ordering::SeqCst);
    let (code, e) = m.json(&m.with("download", &format!("--chunk {CHUNK}")));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["state"], "complete");
    assert_eq!(fs::read(m.dir("game/a-big.bin")).unwrap(), big);
    assert!(e["data"]["bytes_fetched"].as_u64().unwrap() < 330_000);

    // In text mode the stop is a sentence, not a failure.
    let m = Machine::signed_in(&[("a-big.bin", &big)]);
    m.gate.interrupt_after.store(2, Ordering::SeqCst);
    let (code, text) = m.line(&m.with("download", &format!("--chunk {CHUNK}")));
    assert_eq!(code, EXIT_CANCELLED, "{text}");
    assert!(text.contains("Run the same command again"), "{text}");
}

/// #864: with the game folder of an unfinished update missing, cleanup removes nothing and says so.
#[test]
fn cleanup_says_when_an_unfinished_update_still_needs_its_staging() {
    let _turn = serial();
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("a-big.bin", &big), ("b-small.bin", &small)]);
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 0, "{e}");
    let state = m.dir("state");
    let mut to: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("installed.json")).unwrap()).unwrap();
    to["manifest_sha256"] = "another".into();
    let journal = serde_json::json!({
        "version": 1, "app_id": to["app_id"], "from": "", "to": to, "steps": [],
    });
    fs::write(state.join("update.json"), journal.to_string()).unwrap();
    fs::remove_dir_all(m.dir("game")).unwrap();

    let (code, e) = m.json(&format!("game-files cleanup --state {}", state.display()));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["cleaned"], false);
    assert!(state.join("update.json").exists() && state.join("session.json").exists());
}

#[test]
fn cleanup_removes_staging_and_keeps_the_installed_files() {
    let _turn = serial();
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("a-big.bin", &big), ("b-small.bin", &small)]);
    m.gate.left.store(3, Ordering::SeqCst);
    let (code, _) = m.json(&m.with("download", &format!("--chunk {CHUNK} --retries 0")));
    assert_eq!(code, 5);
    m.gate.left.store(i64::MAX, Ordering::SeqCst);
    let installed = m.dir("game/keep.bin");
    fs::create_dir_all(m.dir("game")).unwrap();
    fs::write(&installed, b"already here").unwrap();

    let state = m.dir("state");
    let (code, e) = m.json(&format!("game-files cleanup --state {}", state.display()));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["command"], "game-files-cleanup");
    assert_eq!(e["data"]["cleaned"], true);
    assert!(!state.join("session.json").exists());
    assert!(!state.join("parts").exists());
    assert_eq!(fs::read(&installed).unwrap(), b"already here");

    // A state folder that does not exist yet is nothing to clean.
    let (code, e) = m.json(&format!(
        "game-files cleanup --state {}",
        m.dir("nope").display()
    ));
    assert_eq!(code, 0, "{e}");
    let (code, text) = m.line(&format!("game-files cleanup --state {}", state.display()));
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("Removed"), "{text}");
}

// ---------------------------------------------------------------------------------------
// The explicit legacy root
// ---------------------------------------------------------------------------------------

#[test]
fn the_legacy_root_is_the_operators_and_the_manifest_may_omit_its_app_id() {
    let _turn = serial();
    let m = Machine::bare();
    m.sign_in();
    let data = body(7, 5_000);
    let manifest = format!(
        r#"{{"version":1,"files":[{{"path":"lib/game.bin","size":{},"sha256":"{}"}}]}}"#,
        data.len(),
        sha(&data)
    );
    let root = "acnh-universal-game/android";
    m.server
        .put(&format!("{root}/manifest.json"), manifest.into_bytes());
    m.server.put(&format!("{root}/lib/game.bin"), data.clone());

    // Without the option the standard layout is read, and it has nothing for this app.
    let (code, e) = m.json(&m.with("plan", ""));
    assert_eq!(code, 5, "{e}");
    assert_eq!(e["error"]["code"], "not_yet_uploaded");

    let (code, e) = m.json(&m.with("plan", &format!("--legacy-root {root}")));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["files_total"], 1);
    let (code, e) = m.json(&m.with("download", &format!("--legacy-root {root}")));
    assert_eq!(code, 0, "{e}");
    assert_eq!(fs::read(m.dir("game/lib/game.bin")).unwrap(), data);

    // The player's own files are never a legacy manifest's to name.
    let evil = format!(
        r#"{{"version":1,"files":[{{"path":"user/save.dat","size":3,"sha256":"{}"}}]}}"#,
        sha(b"abc")
    );
    m.server
        .put(&format!("{root}/manifest.json"), evil.into_bytes());
    let (code, e) = m.json(&m.with("plan", &format!("--legacy-root {root}")));
    assert_eq!(code, 2, "{e}");
    assert_eq!(e["error"]["code"], "manifest_invalid");
}

#[test]
fn a_standard_manifest_cannot_choose_a_root_for_itself() {
    let m = Machine::signed_in(&[]);
    // A manifest that tries to point elsewhere has an unknown field and is refused.
    let sneaky = format!(
        r#"{{"version":1,"app_id":"{APP}","root":"other/place","files":[{{"path":"a.bin","size":3,"sha256":"{}"}}]}}"#,
        sha(b"abc")
    );
    m.server.put(
        &format!("game-files/{APP}/{OS}/manifest.json"),
        sneaky.into_bytes(),
    );
    let (code, e) = m.json(&m.with("plan", ""));
    assert_eq!(code, 2, "{e}");
    assert_eq!(e["error"]["code"], "manifest_invalid");
}

#[test]
fn help_lists_the_game_files_commands() {
    let m = Machine::bare();
    let (code, text) = m.line("help");
    assert_eq!(code, 0);
    for needle in [
        "game-files plan",
        "game-files download",
        "game-files cleanup",
        "game-files manifest",
        "game-files publish",
    ] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
}

#[cfg(unix)]
#[test]
fn a_link_into_the_saves_folder_is_seen_through() {
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let saves = m.dir("saves");
    fs::create_dir_all(&saves).unwrap();
    m.game_with_saves(&saves);
    std::os::unix::fs::symlink(&saves, m.dir("innocent")).unwrap();
    let line = format!(
        "game-files plan {APP} --dest {} --state {}",
        m.dir("innocent/game").display(),
        m.dir("state").display()
    );
    let (code, e) = m.json(&line);
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "destination_conflict");
    assert_eq!(fs::read_dir(&saves).unwrap().count(), 0);
}

// ---------------------------------------------------------------------------------------
// #371: the `<os>` layout, the flat layout read in place, a partial legacy folder, free space.
// ---------------------------------------------------------------------------------------

#[test]
fn plan_names_the_os_folder_it_read_and_the_free_space() {
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("data/big.bin", &big), ("small.bin", &small)]);
    let (code, e) = m.json(&m.with("plan", ""));
    assert_eq!(code, 0, "{e}");
    assert_eq!(
        e["data"]["remote_root"],
        format!("game-files/{APP}/{OS}"),
        "{e}"
    );
    assert!(e["data"]["bytes_free"].as_u64().is_some(), "{e}");
    let (_, text) = m.line(&m.with("plan", ""));
    assert!(text.contains(&format!("game-files/{APP}/{OS}")), "{text}");
    assert!(!text.contains("storage_full"), "{text}");
}

#[test]
fn the_flat_folder_of_rc3_is_read_in_place_when_the_os_folder_has_no_manifest() {
    let _turn = serial();
    let m = Machine::bare();
    m.sign_in();
    let (big, small) = two_files();
    m.server.put(
        &format!("game-files/{APP}/manifest.json"),
        manifest(APP, &[("data/big.bin", &big), ("small.bin", &small)]),
    );
    m.server
        .put(&format!("game-files/{APP}/files/data/big.bin"), big.clone());
    m.server
        .put(&format!("game-files/{APP}/files/small.bin"), small.clone());
    let (code, e) = m.json(&m.with("plan", ""));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["remote_root"], format!("game-files/{APP}"), "{e}");
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["state"], "complete", "{e}");
    assert_eq!(fs::read(m.dir("game/data/big.bin")).unwrap(), big);
    assert_eq!(fs::read(m.dir("game/small.bin")).unwrap(), small);
}

#[test]
fn a_partial_legacy_folder_installs_what_is_there_and_a_later_run_finishes() {
    let _turn = serial();
    let m = Machine::bare();
    m.sign_in();
    let (here, late) = (body(7, 5_000), body(8, 700));
    let listing = format!(
        r#"{{"version":1,"files":[{{"path":"lib/game.bin","size":{},"sha256":"{}"}},{{"path":"zz/late.bin","size":{},"sha256":"{}"}}]}}"#,
        here.len(),
        sha(&here),
        late.len(),
        sha(&late)
    );
    let root = "acnh-universal-game/android";
    m.server
        .put(&format!("{root}/manifest.json"), listing.into_bytes());
    m.server.put(&format!("{root}/lib/game.bin"), here.clone());
    let legacy = format!("--legacy-root {root}");

    let (code, e) = m.json(&m.with("plan", &legacy));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["remote_root"], root, "{e}");
    let (code, e) = m.json(&m.with("download", &legacy));
    assert_eq!(code, 5, "{e}");
    assert_eq!(e["error"]["code"], "not_yet_uploaded", "{e}");
    assert_eq!(e["error"]["class"], "not_yet_uploaded", "{e}");
    assert_eq!(fs::read(m.dir("game/lib/game.bin")).unwrap(), here);
    assert!(!m.dir("game/zz/late.bin").exists());

    m.server.put(&format!("{root}/zz/late.bin"), late.clone());
    m.server.clear_log();
    let (code, e) = m.json(&m.with("download", &legacy));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["downloaded_files"], 1, "{e}");
    assert_eq!(e["data"]["skipped_files"], 1, "{e}");
    assert_eq!(fs::read(m.dir("game/zz/late.bin")).unwrap(), late);
    assert!(
        m.server
            .log()
            .iter()
            .all(|(path, range)| range.is_none() || path.ends_with("zz/late.bin")),
        "{:?}",
        m.server.log()
    );
}

#[test]
fn a_download_the_drive_has_no_room_for_is_storage_full_exit_1() {
    let _turn = serial();
    let m = Machine::bare();
    m.sign_in();
    let small = body(2, 3_000);
    // A file of 2^60 bytes: no drive has room for it, and its bytes are never asked for.
    let huge: u64 = 1 << 60;
    let listing = format!(
        r#"{{"version":1,"app_id":"{APP}","files":[{{"path":"small.bin","size":{},"sha256":"{}"}},{{"path":"huge.bin","size":{huge},"sha256":"{}"}}]}}"#,
        small.len(),
        sha(&small),
        "ab".repeat(32)
    );
    m.server.put(
        &format!("game-files/{APP}/{OS}/manifest.json"),
        listing.into_bytes(),
    );
    m.server
        .put(&format!("game-files/{APP}/{OS}/files/small.bin"), small);

    let (code, e) = m.json(&m.with("plan", ""));
    assert_eq!(code, 0, "{e}");
    let free = e["data"]["bytes_free"].as_u64().unwrap();
    assert!(free < e["data"]["bytes_to_fetch"].as_u64().unwrap(), "{e}");
    let (_, text) = m.line(&m.with("plan", ""));
    assert!(text.contains("storage_full"), "{text}");

    m.server.clear_log();
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["command"], "game-files-download");
    assert_eq!(e["error"]["code"], "storage_full", "{e}");
    assert_eq!(e["error"]["class"], "fatal", "{e}");
    assert!(
        m.server.log().iter().all(|(_, range)| range.is_none()),
        "a payload byte was requested: {:?}",
        m.server.log()
    );
    assert!(!m.dir("game/small.bin").exists());
    let (code, text) = m.line(&m.with("download", ""));
    assert_eq!(code, 1, "{text}");
}

#[test]
fn cli_download_and_cleanup_recover_an_interrupted_update_with_old_folder() {
    use save_relay::gamefiles::engine::{self, Boundary, Options};
    use std::sync::atomic::AtomicBool;

    let _turn = serial();
    let (a1, a2, dropped, added) = (body(61, 800), body(62, 1_100), body(63, 500), body(64, 700));
    let setup_interrupted = || {
        let m = Machine::signed_in(&[("a.bin", &a1), ("drop.bin", &dropped)]);
        let (code, e) = m.json(&m.with("download", ""));
        assert_eq!(code, 0, "{e}");
        m.server
            .put_game(APP, &[("a.bin", &a2), ("add.bin", &added)]);
        // Interrupt the update after the first file moves out into `state/old/`.
        let seen = Arc::new(AtomicUsize::new(0));
        let options = Options {
            chunk: 500,
            sleep: Arc::new(|_| {}),
            crash_at: Some(Arc::new(move |b| {
                b == Boundary::MovedOut && seen.fetch_add(1, Ordering::SeqCst) == 0
            })),
            ..Options::default()
        };
        let v2_mem = MemorySource::new(APP, &[("a.bin", &a2), ("add.bin", &added)]);
        assert!(engine::run(
            &*v2_mem,
            APP,
            &m.dir("game"),
            &m.dir("state"),
            &options,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .is_err());
        assert!(m.dir("state/old").is_dir(), "state/old/ exists mid-update");
        assert!(m.dir("state/update.json").is_file());
        m
    };

    // CLI `download` accepts `state/old/` and finishes recovery.
    let m = setup_interrupted();
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["state"], "complete", "{e}");
    assert_eq!(fs::read(m.dir("game/a.bin")).unwrap(), a2);
    assert_eq!(fs::read(m.dir("game/add.bin")).unwrap(), added);
    assert!(!m.dir("game/drop.bin").exists());
    assert!(!m.dir("state/old").exists());
    assert!(!m.dir("state/update.json").exists());

    // CLI `cleanup` accepts `state/old/`, finishes recovery, then cleans staging.
    let m = setup_interrupted();
    let (code, e) = m.json(&format!(
        "game-files cleanup --state {}",
        m.dir("state").display()
    ));
    assert_eq!(code, 0, "{e}");
    assert_eq!(fs::read(m.dir("game/a.bin")).unwrap(), a2);
    assert_eq!(fs::read(m.dir("game/add.bin")).unwrap(), added);
    assert!(!m.dir("game/drop.bin").exists());
    assert!(!m.dir("state/old").exists());
    assert!(!m.dir("state/update.json").exists());
    assert!(m.dir("state/installed.json").is_file());

    // A foreign file inside `state/old/` (or `state/old` as a regular file) is refused.
    let m = setup_interrupted();
    fs::write(m.dir("state/old/notes.txt"), b"mine").unwrap();
    for line in [
        m.with("download", ""),
        format!("game-files cleanup --state {}", m.dir("state").display()),
    ] {
        let (code, e) = m.json(&line);
        assert_eq!(code, 1, "{line}: {e}");
        assert_eq!(e["error"]["code"], "destination_conflict", "{line}: {e}");
    }
    assert_eq!(fs::read(m.dir("state/old/notes.txt")).unwrap(), b"mine");
}

// ---------------------------------------------------------------------------------------
// #486: --expect-build-id (repeatable) and --expect-abi on plan and download, also with a
// legacy root. Ported from ACNH-Universal (MIT), `crates/core/tests/appgame_download.rs`
// (`download_refuses_mismatched_build_id_or_abi`), commit
// d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e.
// ---------------------------------------------------------------------------------------

fn labeled_manifest(
    app: &str,
    files: &[(&str, &[u8])],
    build_id: Option<&str>,
    abi: Option<&str>,
) -> Vec<u8> {
    let mut value: Value = serde_json::from_slice(&manifest(app, files)).unwrap();
    if let Some(build_id) = build_id {
        value["build_id"] = Value::String(build_id.into());
    }
    if let Some(abi) = abi {
        value["nx_game_abi"] = Value::String(abi.into());
    }
    serde_json::to_vec(&value).unwrap()
}

#[test]
fn the_command_line_checks_the_expected_build_and_abi_and_reports_the_labels() {
    let _turn = serial();
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("data/big.bin", &big), ("small.bin", &small)]);
    m.server.put(
        &format!("game-files/{APP}/{OS}/manifest.json"),
        labeled_manifest(
            APP,
            &[("data/big.bin", &big), ("small.bin", &small)],
            Some("Build-ABC"),
            Some("abi-v1"),
        ),
    );
    // Build ids compare without regard to case, and any one of several passes.
    let expect = "--expect-build-id other --expect-build-id bUILD-abc --expect-abi abi-v1";
    let (code, e) = m.json(&m.with("plan", expect));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["build_id"], "Build-ABC");
    assert_eq!(e["data"]["nx_game_abi"], "abi-v1");
    let (code, e) = m.json(&m.with("download", &format!("{expect} --chunk {CHUNK}")));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["state"], "complete");
    assert_eq!(fs::read(m.dir("game/data/big.bin")).unwrap(), big);

    // A wrong build id is refused before anything is created or fetched.
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    m.server.put(
        &format!("game-files/{APP}/{OS}/manifest.json"),
        labeled_manifest(
            APP,
            &[("a.bin", b"abc")],
            Some("OTHER_BUILD"),
            Some("abi-v1"),
        ),
    );
    let (code, e) = m.json(&m.with(
        "download",
        "--expect-build-id THE_BUILD --expect-abi abi-v1",
    ));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "incompatible_game_files");
    assert_eq!(e["error"]["class"], "fatal");
    assert!(!m.dir("game").exists());
    assert!(!m.dir("state").exists());
    assert!(m.server.log().iter().all(|(_, range)| range.is_none()));

    // A wrong runtime ABI through plan, and a missing label the host requires.
    let (code, e) = m.json(&m.with("plan", "--expect-abi abi-v2"));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "incompatible_game_files");
    assert!(!m.dir("game").exists());
    assert!(!m.dir("state").exists());
    m.server.put(
        &format!("game-files/{APP}/{OS}/manifest.json"),
        labeled_manifest(APP, &[("a.bin", b"abc")], None, Some("abi-v1")),
    );
    let (code, e) = m.json(&m.with("plan", "--expect-build-id THE_BUILD"));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "incompatible_game_files");
}

#[test]
fn the_expected_build_and_abi_are_checked_through_a_legacy_root_too() {
    let _turn = serial();
    let m = Machine::bare();
    m.sign_in();
    let data = body(7, 500);
    let root = "acnh-universal-game/android";
    m.server.put(
        &format!("{root}/manifest.json"),
        labeled_manifest_single(
            root,
            "lib/game.bin",
            &data,
            Some("OTHER_BUILD"),
            Some("abi-v1"),
        ),
    );
    m.server.put(&format!("{root}/lib/game.bin"), data.clone());
    let legacy = format!("--legacy-root {root}");
    let (code, e) = m.json(&m.with(
        "download",
        &format!("{legacy} --expect-build-id THE_BUILD --expect-abi abi-v1"),
    ));
    assert_eq!(code, 1, "{e}");
    assert_eq!(e["error"]["code"], "incompatible_game_files");
    assert!(!m.dir("game").exists());
    assert!(!m.dir("state").exists());
    assert!(m.server.log().iter().all(|(_, range)| range.is_none()));
}

fn labeled_manifest_single(
    _app: &str,
    path: &str,
    bytes: &[u8],
    build_id: Option<&str>,
    abi: Option<&str>,
) -> Vec<u8> {
    let mut value = serde_json::json!({
        "version": 1,
        "files": [{"path": path, "size": bytes.len(), "sha256": sha(bytes)}],
    });
    if let Some(build_id) = build_id {
        value["build_id"] = Value::String(build_id.into());
    }
    if let Some(abi) = abi {
        value["nx_game_abi"] = Value::String(abi.into());
    }
    serde_json::to_vec(&value).unwrap()
}

// ---------------------------------------------------------------------------------------
// #485: `save-relay game-files manifest`
// ---------------------------------------------------------------------------------------

#[test]
fn manifest_command_writes_parseable_manifest_without_setup() {
    let m = Machine::bare();
    let folder = m.dir("prepared");
    fs::create_dir_all(folder.join("bin")).unwrap();
    fs::create_dir_all(folder.join("logs")).unwrap();
    fs::write(folder.join("bin/game"), b"\x7fELF\x02\x01\x01\x00").unwrap();
    fs::write(folder.join("data.bin"), b"payload").unwrap();
    fs::write(folder.join(".DS_Store"), b"junk").unwrap();
    fs::write(folder.join("desktop.ini"), b"junk").unwrap();
    fs::write(folder.join("nx.log"), b"log").unwrap();
    fs::write(folder.join("logs/x"), b"log").unwrap();
    fs::write(folder.join("manifest.json"), b"old").unwrap();

    let (code, e) = m.json(&format!(
        "game-files manifest {APP} --folder {} --build-id b1 --abi nx-1",
        folder.display()
    ));
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["ok"], true);
    assert_eq!(e["command"], "game-files-manifest");
    assert_eq!(e["data"]["app_id"], APP);
    assert_eq!(e["data"]["files_total"], 2);
    assert_eq!(e["data"]["bytes_total"], 15);
    assert_eq!(e["data"]["build_id"], "b1");
    assert_eq!(e["data"]["nx_game_abi"], "nx-1");
    assert!(!folder.join("manifest.json.tmp").exists());

    let written = fs::read(folder.join("manifest.json")).unwrap();
    let parsed = save_relay::gamefiles::manifest::parse(&written, APP).unwrap();
    assert_eq!(parsed.digest, e["data"]["digest"].as_str().unwrap());
    assert_eq!(parsed.files[0].path, "bin/game");
    assert!(parsed.files[0].exec);
    assert_eq!(parsed.files[1].path, "data.bin");
    assert!(!parsed.files[1].exec);

    // Optional labels may be omitted, and text mode prints a summary line.
    let (code, text) = m.line(&format!(
        "game-files manifest {APP} --folder {}",
        folder.display()
    ));
    assert_eq!(code, 0, "{text}");
    assert!(text.contains(APP), "{text}");
    assert!(text.contains("2 files"), "{text}");
}

#[test]
fn manifest_command_legacy_root_refuses_logs_and_checks_usage() {
    let m = Machine::bare();
    let folder = m.dir("prepared");
    fs::create_dir_all(folder.join("logs")).unwrap();
    fs::write(folder.join("data.bin"), b"payload").unwrap();
    fs::write(folder.join("logs/x"), b"log").unwrap();

    let (code, e) = m.json(&format!(
        "game-files manifest {APP} --folder {} --legacy-root acnh-universal-game/android",
        folder.display()
    ));
    assert_eq!(code, 2, "{e}");
    assert_eq!(e["command"], "game-files-manifest");
    assert_eq!(e["error"]["code"], "manifest_invalid");
    assert!(!folder.join("manifest.json").exists());
    assert!(!folder.join("manifest.json.tmp").exists());

    // Without logs/, legacy mode succeeds and writes app_id.
    fs::remove_dir_all(folder.join("logs")).unwrap();
    let (code, e) = m.json(&format!(
        "game-files manifest {APP} --folder {} --legacy-root acnh-universal-game/android",
        folder.display()
    ));
    assert_eq!(code, 0, "{e}");
    let written = fs::read(folder.join("manifest.json")).unwrap();
    assert_eq!(
        save_relay::gamefiles::manifest::parse(&written, APP)
            .unwrap()
            .app_id,
        APP
    );

    // Usage errors return exit 2 with command "game-files-manifest".
    for line in [
        "game-files manifest".to_string(),
        format!("game-files manifest {APP}"),
        format!("game-files manifest Bad_ID --folder {}", folder.display()),
        format!(
            "game-files manifest {APP} --folder {} --build-id",
            folder.display()
        ),
        format!(
            "game-files manifest {APP} --folder {} --abi a\nb",
            folder.display()
        ),
        format!(
            "game-files manifest {APP} --folder {} --legacy-root /abs",
            folder.display()
        ),
        format!(
            "game-files manifest {APP} --folder {} --bogus",
            folder.display()
        ),
    ] {
        let args: Vec<String> = line.split(' ').map(String::from).collect();
        let (code, out) = m.args(&[args.as_slice(), &["--json".to_string()]].concat());
        let e: Value = serde_json::from_str(out.trim_end()).unwrap();
        assert_eq!(code, 2, "{line}: {e}");
        assert_eq!(e["command"], "game-files-manifest", "{line}: {e}");
        assert_eq!(e["error"]["code"], "usage", "{line}: {e}");
    }
}

#[test]
fn manifest_command_refuses_device_owned_and_install_metadata_before_writing() {
    for rel in ["user/save.dat", "root/config.ini", ".save-relay-state"] {
        let m = Machine::bare();
        let folder = m.dir("prepared");
        let target = folder.join(rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"x").unwrap();
        fs::write(folder.join("data.bin"), b"ok").unwrap();
        let (code, e) = m.json(&format!(
            "game-files manifest {APP} --folder {}",
            folder.display()
        ));
        assert_eq!(code, 2, "{rel}: {e}");
        assert_eq!(e["error"]["code"], "manifest_invalid", "{rel}: {e}");
        assert!(!folder.join("manifest.json").exists());
        assert!(!folder.join("manifest.json.tmp").exists());
    }
}

// ---------------------------------------------------------------------------------------
// #487: the offline "installed?" check.
// ---------------------------------------------------------------------------------------

#[test]
fn installed_is_ready_after_a_download_and_names_a_changed_file() {
    let _turn = serial();
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("data/big.bin", &big), ("small.bin", &small)]);
    let (code, text) = m.line(&m.with("download", &format!("--chunk {CHUNK}")));
    assert_eq!(code, 0, "{text}");

    let line = m.with("installed", "");
    let (code, e) = m.json(&line);
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["command"], "game-files-installed");
    assert_eq!(e["data"]["app_id"], APP);
    assert_eq!(e["data"]["ready"], true);
    assert_eq!(e["data"]["busy"], false);
    assert!(e["data"].get("missing").is_none(), "{e}");
    let (code, text) = m.line(&line);
    assert_eq!(code, 0);
    assert!(text.contains("ready"), "{text}");

    fs::write(m.dir("game/small.bin"), &small[..10]).unwrap();
    let (code, e) = m.json(&line);
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["ready"], false);
    assert_eq!(e["data"]["missing"], "small.bin");
    let (code, text) = m.line(&line);
    assert_eq!(code, 0);
    assert!(text.contains("small.bin"), "{text}");
}

#[test]
fn installed_without_a_record_points_at_one_complete_run() {
    let _turn = serial();
    let m = Machine::signed_in(&[("a.bin", b"abc")]);
    let (code, text) = m.line(&m.with("download", ""));
    assert_eq!(code, 0, "{text}");
    fs::remove_file(m.dir("state/installed.json")).unwrap();

    let line = m.with("installed", "");
    let (code, e) = m.json(&line);
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["ready"], false);
    let hint = e["data"]["hint"].as_str().unwrap();
    assert!(hint.contains("adopt"), "{e}");
    let (code, text) = m.line(&line);
    assert_eq!(code, 0);
    assert!(text.contains("not ready"), "{text}");
}

#[test]
fn installed_is_offline_and_answers_busy_with_exit_0_while_locked() {
    let m = Machine::bare();
    fs::create_dir_all(m.dir("state")).unwrap();
    let held = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(m.dir("state/lock"))
        .unwrap();
    held.try_lock().unwrap();
    let line = m.with("installed", "");
    let (code, e) = m.json(&line);
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["ready"], false);
    assert_eq!(e["data"]["busy"], true);
    let (code, text) = m.line(&line);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("busy"), "{text}");
    drop(held);
}

// ---------------------------------------------------------------------------------------
// #813: plain installed says sizes were only checked; --verify adds the hash pass.
// ---------------------------------------------------------------------------------------

fn downloaded_install(name: &str) -> (Machine, Vec<u8>, Vec<u8>) {
    let (big, small) = two_files();
    let m = Machine::signed_in(&[("data/big.bin", &big), ("small.bin", &small)]);
    let (code, text) = m.line(&m.with("download", &format!("--chunk {CHUNK}")));
    assert_eq!(code, 0, "{name}: {text}");
    (m, big, small)
}

#[test]
fn installed_default_says_contents_not_verified() {
    let _turn = serial();
    let (m, _big, _small) = downloaded_install("default");
    let line = m.with("installed", "");
    let (code, e) = m.json(&line);
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["command"], "game-files-installed");
    assert_eq!(e["data"]["ready"], true, "{e}");
    assert_eq!(e["data"]["verified"], false, "{e}");
    assert!(e["data"].get("changed").is_none(), "{e}");
    let (code, text) = m.line(&line);
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("sizes checked; file contents not verified; use --verify to check them"),
        "{text}"
    );
}

#[test]
fn installed_verify_catches_a_flipped_byte() {
    let _turn = serial();
    let (m, _big, _small) = downloaded_install("flipped");
    let path = m.dir("game/data/big.bin");
    let mut bytes = fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    fs::write(&path, &bytes).unwrap();

    let plain = m.with("installed", "");
    let (code, e) = m.json(&plain);
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["ready"], true, "{e}");
    assert_eq!(e["data"]["verified"], false, "{e}");
    assert!(e["data"].get("changed").is_none(), "{e}");
    let (code, text) = m.line(&plain);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("not verified"), "{text}");

    let verify = m.with("installed", "--verify");
    let (code, e) = m.json(&verify);
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["ready"], false, "{e}");
    assert_eq!(e["data"]["verified"], false, "{e}");
    assert_eq!(e["data"]["changed"], "data/big.bin", "{e}");
    assert!(e["data"].get("missing").is_none(), "{e}");
    let (code, text) = m.line(&verify);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("data/big.bin"), "{text}");
    assert!(text.contains("has changed"), "{text}");
    assert!(text.contains("SHA-256"), "{text}");
}

#[test]
fn installed_verify_passes_an_untouched_install() {
    let _turn = serial();
    let (m, _big, _small) = downloaded_install("untouched");
    let line = m.with("installed", "--verify");
    let (code, e) = m.json(&line);
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["ready"], true, "{e}");
    assert_eq!(e["data"]["verified"], true, "{e}");
    assert!(e["data"].get("changed").is_none(), "{e}");
    let (code, text) = m.line(&line);
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("every file verified against the install record"),
        "{text}"
    );
}

fn assert_verify_matches_plain(m: &Machine) -> Value {
    let (code, plain) = m.json(&m.with("installed", ""));
    assert_eq!(code, 0, "{plain}");
    let (code, verified) = m.json(&m.with("installed", "--verify"));
    assert_eq!(code, 0, "{verified}");
    assert_eq!(plain["data"], verified["data"], "{verified}");
    assert_eq!(verified["data"]["verified"], false, "{verified}");
    assert!(verified["data"].get("changed").is_none(), "{verified}");
    verified
}

#[test]
fn installed_verify_keeps_the_other_answers() {
    let _turn = serial();

    let (m, _big, _small) = downloaded_install("verify-missing");
    fs::remove_file(m.dir("game/small.bin")).unwrap();
    let e = assert_verify_matches_plain(&m);
    assert_eq!(e["data"]["missing"], "small.bin", "{e}");
    assert_eq!(e["data"]["ready"], false, "{e}");
    let (code, text) = m.line(&m.with("installed", "--verify"));
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("small.bin is missing or the wrong size"),
        "{text}"
    );

    let (m, _big, small) = downloaded_install("verify-wrong-size");
    fs::write(m.dir("game/small.bin"), &small[..10]).unwrap();
    let e = assert_verify_matches_plain(&m);
    assert_eq!(e["data"]["missing"], "small.bin", "{e}");

    let (m, _big, _small) = downloaded_install("verify-no-record");
    fs::remove_file(m.dir("state/installed.json")).unwrap();
    let e = assert_verify_matches_plain(&m);
    let hint = e["data"]["hint"].as_str().unwrap();
    assert!(hint.contains("adopt"), "{e}");

    let m = Machine::bare();
    let e = assert_verify_matches_plain(&m);
    let hint = e["data"]["hint"].as_str().unwrap();
    assert!(hint.contains("adopt"), "{e}");

    let m = Machine::bare();
    fs::create_dir_all(m.dir("state")).unwrap();
    let held = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(m.dir("state/lock"))
        .unwrap();
    held.try_lock().unwrap();
    let e = assert_verify_matches_plain(&m);
    assert_eq!(e["data"]["busy"], true, "{e}");
    assert_eq!(e["data"]["ready"], false, "{e}");
    drop(held);
}

#[test]
fn installed_verify_does_not_follow_a_link() {
    let _turn = serial();
    let (m, _big, small) = downloaded_install("verify-link");
    let link = m.dir("game/small.bin");
    let outside = m.dir("outside.bin");
    fs::write(&outside, &small).unwrap();
    fs::remove_file(&link).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(&outside, &link).is_err() {
        eprintln!("cannot make a file symlink here; skipped");
        return;
    }
    let e = assert_verify_matches_plain(&m);
    assert_eq!(e["data"]["ready"], false, "{e}");
    assert_eq!(e["data"]["missing"], "small.bin", "{e}");
    let _ = fs::remove_file(&link);
    let _ = fs::remove_file(&outside);
}

// ---------------------------------------------------------------------------------------
// X14 (ADR 0012): installing from either of two clouds.
// ---------------------------------------------------------------------------------------

/// A machine with two clouds set up: a primary Google Drive whose host is down and a second
/// cloud (Dropbox) that holds the game, so `game-files download` must fall back per request.
/// The primary is a `FakeDrive` set unreachable; the second cloud is a `RangeServer` reached
/// through the real transport, painted as Dropbox.
#[test]
fn download_falls_back_to_the_second_cloud_when_the_primary_is_down() {
    let _turn = serial();
    let (big, small) = two_files();
    struct TempRoot(PathBuf);
    impl std::ops::Deref for TempRoot {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TempRoot {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = save_relay::gamefiles::readonly::remove_tree_writable(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = TempRoot(std::env::temp_dir().join(format!(
        "sr-cli-gf-mirror-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    let _ = fs::remove_dir_all(&*root);
    fs::create_dir_all(&*root).unwrap();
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
    let creds = MemoryStore::new();

    // The primary cloud: Google Drive, whose fake is offline.
    let drive = FakeDrive::new();
    drive.set_reachable(false);
    // The second cloud: Dropbox, on a local server that speaks ranged downloads.
    let server = RangeServer::start();
    server.put_game(APP, &[("data/big.bin", &big), ("small.bin", &small)]);

    // Both clouds are set up; the game is only reachable on the second.
    store
        .save_config(&Config {
            format: 1,
            server: "gdrive".into(),
            user: ACCOUNT.into(),
            root: "save-relay".into(),
            device: "desk".into(),
        })
        .unwrap();
    store
        .save_mirror(&MirrorConfig {
            format: 1,
            server: "dropbox".into(),
            user: ACCOUNT.into(),
        })
        .unwrap();
    creds
        .set(
            &token_account(Service::Gdrive, ACCOUNT).unwrap(),
            &Secret::new(REFRESH_TOKEN.to_string()),
        )
        .unwrap();
    creds
        .set(
            &token_account(Service::Dropbox, ACCOUNT).unwrap(),
            &Secret::new(REFRESH_TOKEN.to_string()),
        )
        .unwrap();

    struct TwoClouds {
        drive: FakeDrive,
        dropbox: Arc<LocalTransport>,
    }
    impl Transport for TwoClouds {
        fn send(&self, request: &Request) -> Result<Response> {
            if request.url.contains("google") {
                self.drive.send(request)
            } else {
                self.dropbox.send(request)
            }
        }
    }
    let transport: Arc<dyn Transport> = Arc::new(TwoClouds {
        drive,
        dropbox: server.transport(),
    });
    let net = Net {
        transport,
        open_browser: &no_browser,
        clients: clients(),
        game_mode: false,
        clock,
    };

    let game = root.join("game");
    let state = root.join("state");
    let args: Vec<String> = format!(
        "game-files download {APP} --dest {} --state {} --chunk {CHUNK} --json",
        game.display(),
        state.display()
    )
    .split_whitespace()
    .map(String::from)
    .collect();
    let mut output = Vec::new();
    let code = run_with_net(
        &args,
        &mut std::io::empty(),
        &mut output,
        &MemoryRemote::new(),
        &creds,
        &store,
        &vars,
        T0,
        &net,
    );
    let out = String::from_utf8(output).unwrap();
    let envelope: Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert_eq!(code, 0, "{out}");
    assert_eq!(envelope["data"]["downloaded_files"], 2, "{envelope}");
    assert_eq!(fs::read(game.join("data/big.bin")).unwrap(), big);
    assert_eq!(fs::read(game.join("small.bin")).unwrap(), small);
}

/// #497: `--read-only` locks the installed files; a later download without it keeps them so.
#[cfg(unix)]
#[test]
fn download_read_only_locks_the_installed_files() {
    use std::os::unix::fs::PermissionsExt;
    let _turn = serial();
    let m = Machine::signed_in(&[("data/a.bin", b"payload")]);
    let locked = |rel: &str| {
        let mode = fs::metadata(m.dir(rel)).unwrap().permissions().mode();
        mode & 0o222 == 0
    };
    let (code, e) = m.json(&m.with("download", "--read-only"));
    assert_eq!(code, 0, "{e}");
    assert!(locked("game/data/a.bin") && locked("game/data"));
    assert!(!locked("game"));
    let (code, e) = m.json(&m.with("download", ""));
    assert_eq!(code, 0, "{e}");
    assert!(locked("game/data/a.bin") && locked("game/data"));
    // So the machine's folder can be removed when tests do not run as root.
    save_relay::gamefiles::readonly::unlock_tree(&m.dir("game")).unwrap();
}
