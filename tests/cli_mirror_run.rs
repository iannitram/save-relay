//! `pull`, `push`, `checkpoint`, `wrap`, `restore`, `status`, `history`, `where`, `picture` and
//! `remark` with a second cloud, plus `save-relay mirror status` and `mirror sync` (X8, #776),
//! end to end through `cli::run_with_net` against the in-memory Dropbox and Drive fakes, either of
//! which a test can take down. No network, no browser, invented saves only.
#![allow(clippy::arc_with_non_send_sync)]
use save_relay::cli::{run_with_net, Net};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{CredentialStore, MemoryStore};
use save_relay::fake::{FakeDrive, FakeDropbox, SIGN_IN_CODE};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::LocalStore;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::{ensure_dir, MemoryRemote, Precondition};
use save_relay::service::{token_account, Service};
use save_relay::{Error, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const T0: u64 = 1_793_476_260;
const ACCOUNT: &str = "fake@example.com";

/// Minimal valid 1x1 RGB PNG (67 bytes) for card picture failover tests.
const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xde, 0x00, 0x00, 0x00, 0x0c, b'I', b'D', b'A', b'T', 0x08, 0xd7, 0x63, 0xf8, 0xcf, 0xc0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N',
    b'D', 0xae, 0x42, 0x60, 0x82,
];

static CLOCK: AtomicU64 = AtomicU64::new(T0);
static WRAP_LOCK: Mutex<()> = Mutex::new(());

struct Router {
    dbx: FakeDropbox,
    drv: FakeDrive,
    dbx_down: AtomicBool,
    drv_down: AtomicBool,
}
impl Transport for Router {
    fn send(&self, request: &Request) -> Result<Response> {
        let dropbox = request.url.contains("dropbox");
        if (dropbox && self.dbx_down.load(Ordering::SeqCst))
            || (!dropbox && self.drv_down.load(Ordering::SeqCst))
        {
            return Err(Error::Unreachable("this cloud is down".into()));
        }
        if dropbox {
            self.dbx.send(request)
        } else {
            self.drv.send(request)
        }
    }
}

struct Machine {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
    router: Arc<Router>,
    now: AtomicU64,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn clock() -> u64 {
    CLOCK.fetch_add(1, Ordering::SeqCst)
}
fn no_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser here".into()))
}

fn wrap_child_plan_path() -> PathBuf {
    let dir_hash = save_relay::scan::hash_bytes(env!("CARGO_MANIFEST_DIR").as_bytes());
    std::env::temp_dir().join(format!(
        "save-relay-cli-mirror-wrap-plan-{}",
        &dir_hash[..12]
    ))
}

#[test]
#[ignore = "child process spawned by wrap tests in this file"]
fn wrap_child_helper() {
    let plan_path = wrap_child_plan_path();
    let Ok(plan) = fs::read_to_string(&plan_path) else {
        return;
    };
    let mut lines = plan.lines();
    let save_path = PathBuf::from(lines.next().unwrap());
    let expected = lines.next().unwrap();
    let next_bytes = lines.next().unwrap();
    assert_eq!(fs::read_to_string(&save_path).unwrap(), expected);
    fs::write(&save_path, next_bytes).unwrap();
}

impl Machine {
    fn new(name: &str, with_mirror: bool) -> Machine {
        let router = Arc::new(Router {
            dbx: FakeDropbox::new(),
            drv: FakeDrive::new(),
            dbx_down: AtomicBool::new(false),
            drv_down: AtomicBool::new(false),
        });
        Machine::on(name, "desk", with_mirror, router)
    }
    /// A machine called `device` on the clouds behind `router`.
    fn on(name: &str, device: &str, with_mirror: bool, router: Arc<Router>) -> Machine {
        let root = std::env::temp_dir().join(format!(
            "save-relay-cli-mirror-run-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("saves")).unwrap();
        fs::write(root.join("demo.json"), r#"{"format":1,"id":"demo-game","name":"Demo Game","saves_from":"launcher","saves":{},"include":["**/*.sav"]}"#).unwrap();
        let vars = PathVars {
            home: root.join("home"),
            data: root.join("data"),
            config: root.join("config"),
            documents: None,
        };
        let store = LocalStore::new(AppDirs {
            config: root.join("config/save-relay"),
            data: root.join("data/save-relay"),
        });
        let m = Machine {
            root,
            store,
            vars,
            creds: MemoryStore::new(),
            router,
            now: AtomicU64::new(T0),
        };
        assert_eq!(
            m.json(
                &format!("setup --service dropbox --no-browser --device {device}"),
                ""
            )
            .0,
            0
        );
        assert_eq!(
            m.json(
                &format!("setup --service dropbox --finish --device {device}"),
                &format!("{SIGN_IN_CODE}\n")
            )
            .0,
            0
        );
        if with_mirror {
            assert_eq!(
                m.json(
                    &format!("setup --service gdrive --mirror --no-browser --device {device}"),
                    ""
                )
                .0,
                0
            );
            assert_eq!(
                m.json(
                    &format!("setup --service gdrive --mirror --finish --device {device}"),
                    ""
                )
                .0,
                0
            );
        }
        m
    }
    fn run_args(&self, args: &[String], stdin: &str) -> (i32, String) {
        let client = Client {
            id: "test-id",
            secret: Some("test-secret"),
        };
        let transport: Arc<dyn Transport> = self.router.clone();
        let tick = self.now.fetch_add(60, Ordering::SeqCst);
        let net = Net {
            transport,
            open_browser: &no_browser,
            game_mode: false,
            clock,
            clients: ClientSet {
                google_desktop: client,
                google_device: client,
                dropbox: Client {
                    id: "test-key",
                    secret: None,
                },
            },
        };
        let (mut input, mut output) = (stdin.as_bytes(), Vec::new());
        let code = run_with_net(
            args,
            &mut input,
            &mut output,
            &MemoryRemote::new(),
            &self.creds,
            &self.store,
            &self.vars,
            tick,
            &net,
        );
        (code, String::from_utf8(output).unwrap())
    }
    fn json(&self, line: &str, stdin: &str) -> (i32, Value) {
        let args: Vec<String> = format!("{line} --json")
            .split_whitespace()
            .map(String::from)
            .collect();
        let (code, text) = self.run_args(&args, stdin);
        (
            code,
            serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {text}")),
        )
    }
    fn flags(&self) -> String {
        format!(
            "demo-game --manifest {} --saves-dir {}",
            self.root.join("demo.json").display(),
            self.root.join("saves").display()
        )
    }
    fn save(&self, text: &str) {
        fs::write(self.root.join("saves/demo.sav"), text).unwrap();
    }
}

#[test]
fn a_push_goes_to_both_clouds_and_mirror_status_says_they_agree() {
    let m = Machine::new("push", true);
    m.save("first");
    let (code, out) = m.json(&format!("push {}", m.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["action"], "pushed");
    assert_eq!(
        out["data"]["mirror"],
        json!({"served_by": "primary", "verdict": "seed", "pending": false})
    );
    let (code, out) = m.json("mirror status", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["primary"], "dropbox");
    assert_eq!(out["data"]["secondary"], "gdrive");
    assert_eq!(
        out["data"]["games"],
        json!([{"game": "demo-game", "verdict": "in_sync"}])
    );
    assert_eq!(out["data"]["pending"], json!([]));
}

#[test]
fn a_pull_with_the_primary_down_is_served_by_the_secondary() {
    let m = Machine::new("pull", true);
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    fs::remove_file(m.root.join("saves/demo.sav")).unwrap();
    m.router.dbx_down.store(true, Ordering::SeqCst);
    let (code, out) = m.json(&format!("pull {}", m.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["action"], "pulled");
    assert_eq!(out["data"]["mirror"]["served_by"], "secondary");
    assert_eq!(
        fs::read_to_string(m.root.join("saves/demo.sav")).unwrap(),
        "first"
    );
}

#[test]
fn a_secondary_that_was_down_is_pending_until_mirror_sync_catches_it_up() {
    let m = Machine::new("pending", true);
    m.save("first");
    m.router.drv_down.store(true, Ordering::SeqCst);
    let (code, out) = m.json(&format!("push {}", m.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["action"], "pushed");
    assert_eq!(out["data"]["mirror"]["pending"], true);
    let (_, out) = m.json("mirror status", "");
    assert_eq!(out["data"]["pending"], json!(["demo-game"]));
    m.router.drv_down.store(false, Ordering::SeqCst);
    let (code, out) = m.json("mirror sync", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["synced"], json!(["demo-game"]));
    let (_, out) = m.json("mirror status", "");
    assert_eq!(out["data"]["pending"], json!([]));
    assert_eq!(
        out["data"]["games"],
        json!([{"game": "demo-game", "verdict": "in_sync"}])
    );
}

#[test]
fn mirror_sync_reports_no_games_when_the_clouds_are_already_in_step() {
    let m = Machine::new("already-in-step", true);
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    let (code, out) = m.json("mirror sync", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["synced"], json!([]));
    assert_eq!(out["data"]["pending"], json!([]));
}

#[test]
fn with_no_second_cloud_pull_and_push_are_as_before_and_mirror_commands_say_so() {
    let m = Machine::new("single", false);
    m.save("first");
    let (code, out) = m.json(&format!("push {}", m.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert!(out["data"]["mirror"].is_null());
    let (code, out) = m.json("mirror status", "");
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["error"]["code"], "usage");
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--mirror"),
        "{out}"
    );
}

#[test]
fn missing_secondary_token_degrades_sync_and_read_commands_to_primary_and_keeps_mirror_strict() {
    let m = Machine::new("degrade-no-token", true);
    m.creds
        .delete(&token_account(Service::Gdrive, ACCOUNT).unwrap())
        .unwrap();

    m.save("v1");
    let (code, pushed) = m.json(&format!("push {}", m.flags()), "");
    assert_eq!(code, 0, "{pushed}");
    assert_eq!(pushed["data"]["action"], "pushed");
    assert_eq!(pushed["data"]["mirror"]["served_by"], "primary");
    assert_eq!(pushed["data"]["mirror"]["pending"], true);
    assert_eq!(m.store.mirror_pending().unwrap(), vec!["demo-game"]);

    m.store.clear_mirror_pending("demo-game").unwrap();
    m.save("v2");
    let (code, cp) = m.json(&format!("push --checkpoint {}", m.flags()), "");
    assert_eq!(code, 0, "{cp}");
    assert_eq!(cp["data"]["mirror"]["served_by"], "primary");
    assert_eq!(cp["data"]["mirror"]["pending"], true);
    assert_eq!(m.store.mirror_pending().unwrap(), vec!["demo-game"]);

    m.store.clear_mirror_pending("demo-game").unwrap();
    let (code, pulled) = m.json(&format!("pull {}", m.flags()), "");
    assert_eq!(code, 0, "{pulled}");
    assert_eq!(pulled["data"]["mirror"]["served_by"], "primary");
    assert_eq!(pulled["data"]["mirror"]["pending"], true);
    assert_eq!(m.store.mirror_pending().unwrap(), vec!["demo-game"]);

    let (code, hist) = m.json("history demo-game", "");
    assert_eq!(code, 0, "{hist}");
    let entries = hist["data"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let first_entry = entries[1]["entry"].as_str().unwrap().to_string();

    m.store.clear_mirror_pending("demo-game").unwrap();
    let (code, restored) = m.json(&format!("restore {} {first_entry}", m.flags()), "");
    assert_eq!(code, 0, "{restored}");
    assert_eq!(
        fs::read_to_string(m.root.join("saves/demo.sav")).unwrap(),
        "v1"
    );
    assert_eq!(m.store.mirror_pending().unwrap(), vec!["demo-game"]);

    let (code, st) = m.json(&format!("status {}", m.flags()), "");
    assert_eq!(code, 0, "{st}");
    assert_eq!(st["data"]["reachable"], true);
    assert_eq!(st["data"]["mirror"]["signed_in"], false);

    assert_eq!(m.json("where", "").0, 0);
    assert_eq!(m.json("remark demo-game", "").0, 0);

    // Explicit `save-relay mirror ...` commands still require both clouds to open.
    let (code, mstatus) = m.json("mirror status", "");
    assert_eq!(code, 4, "{mstatus}");
    assert_eq!(mstatus["error"]["code"], "not_set_up");
    let (code, msync) = m.json("mirror sync", "");
    assert_eq!(code, 4, "{msync}");
    assert_eq!(msync["error"]["code"], "not_set_up");
}

#[test]
fn restore_updates_both_clouds_and_fails_over_when_primary_is_down() {
    let m = Machine::new("restore-mirrored", true);
    m.save("v1");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    let (_, hist1) = m.json("history demo-game", "");
    let entry1 = hist1["data"]["current"].as_str().unwrap().to_string();

    m.save("v2");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    let (_, hist2) = m.json("history demo-game", "");
    let entry2 = hist2["data"]["current"].as_str().unwrap().to_string();

    // Both clouds online: restore updates primary and reconciles secondary immediately.
    let (code, restored1) = m.json(&format!("restore {} {entry1}", m.flags()), "");
    assert_eq!(code, 0, "{restored1}");
    assert_eq!(restored1["data"]["revision"], 3);
    assert_eq!(
        fs::read_to_string(m.root.join("saves/demo.sav")).unwrap(),
        "v1"
    );
    let (_, mstatus) = m.json("mirror status", "");
    assert_eq!(
        mstatus["data"]["games"],
        json!([{"game": "demo-game", "verdict": "in_sync"}])
    );
    assert_eq!(mstatus["data"]["pending"], json!([]));

    // Primary down: restore fails over to secondary and marks primary pending.
    m.router.dbx_down.store(true, Ordering::SeqCst);
    let (code, restored2) = m.json(&format!("restore {} {entry2}", m.flags()), "");
    assert_eq!(code, 0, "{restored2}");
    assert_eq!(restored2["data"]["revision"], 4);
    assert_eq!(
        fs::read_to_string(m.root.join("saves/demo.sav")).unwrap(),
        "v2"
    );
    assert_eq!(m.store.mirror_pending().unwrap(), vec!["demo-game"]);

    m.router.dbx_down.store(false, Ordering::SeqCst);
    let (code, synced) = m.json("mirror sync", "");
    assert_eq!(code, 0, "{synced}");
    assert_eq!(synced["data"]["synced"], json!(["demo-game"]));
    let (_, mstatus) = m.json("mirror status", "");
    assert_eq!(
        mstatus["data"]["games"],
        json!([{"game": "demo-game", "verdict": "in_sync"}])
    );
}

/// #894: a restore through two clouds, through the second one alone, or with no sign-in for the
/// second one settles the question that waited: a late answer does not undo it.
#[test]
fn a_mirrored_restore_leaves_no_question_for_a_late_answer() {
    for case in ["both", "primary-down", "no-second-sign-in"] {
        let m = Machine::new(&format!("restore-answer-{case}"), true);
        m.save("v1");
        assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
        let (_, history) = m.json("history demo-game", "");
        let entry = history["data"]["current"].as_str().unwrap().to_string();
        m.save("v2");
        assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
        let choice = save_relay::pending::PendingChoice::from_json(
            r#"{"format":1,"game":"demo-game","kind":"conflict","server":null,"local":null,
                "time":"2026-10-31T19:54:00Z"}"#,
        )
        .unwrap();
        m.store.save_pending(&choice).unwrap();

        match case {
            "primary-down" => m.router.dbx_down.store(true, Ordering::SeqCst),
            "no-second-sign-in" => m
                .creds
                .delete(&token_account(Service::Gdrive, ACCOUNT).unwrap())
                .unwrap(),
            _ => {}
        }
        let (code, out) = m.json(&format!("restore {} {entry}", m.flags()), "");
        assert_eq!(code, 0, "{case}: {out}");
        m.save("played after the restore");
        let (code, out) = m.json("answer demo-game keep-server", "");
        assert_eq!(
            fs::read_to_string(m.root.join("saves/demo.sav")).unwrap(),
            "played after the restore",
            "{case}: {out}"
        );
        assert_eq!(code, 2, "{case}: {out}");
        assert_eq!(out["error"]["code"], "no_pending_choice", "{case}");
    }
}

#[test]
fn status_history_where_picture_and_remark_fail_over_and_keep_marks_across_both_clouds() {
    let m = Machine::new("readonly-and-remark", true);
    fs::write(m.root.join("saves/shot.png"), TINY_PNG).unwrap();
    fs::write(
        m.root.join("saves/.save-relay-meta.json"),
        r#"{"place":"Chapter 1","picture":"shot.png"}"#,
    )
    .unwrap();
    m.save("v1");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    let (_, hist) = m.json("history demo-game", "");
    let entry = hist["data"]["current"].as_str().unwrap().to_string();

    // Pull while both clouds are up so both carry the open-elsewhere mark.
    assert_eq!(m.json(&format!("pull {}", m.flags()), "").0, 0);

    // Take primary down: status, history, where, and picture all fail over to secondary.
    m.router.dbx_down.store(true, Ordering::SeqCst);

    let (code, st) = m.json(&format!("status {}", m.flags()), "");
    assert_eq!(code, 0, "{st}");
    assert_eq!(st["data"]["reachable"], true, "{st}");
    assert_eq!(st["data"]["mirror"]["service"], "gdrive");
    assert_eq!(st["data"]["mirror"]["signed_in"], true);

    let (code, h) = m.json("history demo-game", "");
    assert_eq!(code, 0, "{h}");
    assert_eq!(h["data"]["current"], entry);

    let (code, w) = m.json("where", "");
    assert_eq!(code, 0, "{w}");
    assert_eq!(w["data"]["games"][0]["game"], "demo-game");
    assert_eq!(w["data"]["games"][0]["held"]["device"], "desk");

    let out_pic = m.root.join("pulled-shot.png");
    let (code, pic) = m.json(
        &format!("picture demo-game {entry} --out {}", out_pic.display()),
        "",
    );
    assert_eq!(code, 0, "{pic}");
    assert_eq!(fs::read(&out_pic).unwrap(), TINY_PNG);

    // Bring primary back up, clear marks via push, then test mirrored remark on both clouds.
    m.router.dbx_down.store(false, Ordering::SeqCst);
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    assert!(m.json("where", "").1["data"]["games"][0]["held"].is_null());

    m.store.mark_mark_waiting("demo-game", T0 + 500).unwrap();
    let (code, rem) = m.json("remark demo-game", "");
    assert_eq!(code, 0, "{rem}");
    assert_eq!(rem["data"]["outcome"], "kept");
    assert!(!m.store.mark_waiting("demo-game"));
    // Both primary and secondary now carry this device's mark.
    assert_eq!(
        m.json("where", "").1["data"]["games"][0]["held"]["device"],
        "desk"
    );
    m.router.dbx_down.store(true, Ordering::SeqCst);
    assert_eq!(
        m.json("where", "").1["data"]["games"][0]["held"]["device"],
        "desk"
    );

    // Remark also succeeds when primary is down and secondary is online.
    m.router.dbx_down.store(false, Ordering::SeqCst);
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    m.store.mark_mark_waiting("demo-game", T0 + 600).unwrap();
    m.router.dbx_down.store(true, Ordering::SeqCst);
    let (code, rem_failover) = m.json("remark demo-game", "");
    assert_eq!(code, 0, "{rem_failover}");
    assert_eq!(rem_failover["data"]["outcome"], "kept");
    assert!(!m.store.mark_waiting("demo-game"));
}

/// #858 and #859 with two clouds: offline, a late answer fails and the choice stays; applied, it
/// leaves no mark on either cloud.
#[test]
fn a_late_answer_with_two_clouds_needs_one_and_leaves_no_mark() {
    let m = Machine::new("late-answer", true);
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    // Remember the game, as `wrap` does.
    m.store
        .save_game(&save_relay::local::GameRecord {
            manifest: save_relay::manifest::Manifest::from_json(
                &fs::read_to_string(m.root.join("demo.json")).unwrap(),
            )
            .unwrap(),
            saves_dir: Some(m.root.join("saves")),
        })
        .unwrap();
    let choice = save_relay::pending::PendingChoice::from_json(
        r#"{"format":1,"game":"demo-game","kind":"conflict","server":null,"local":null,
            "time":"2026-10-31T19:54:00Z"}"#,
    )
    .unwrap();
    m.store.save_pending(&choice).unwrap();

    m.router.dbx_down.store(true, Ordering::SeqCst);
    m.router.drv_down.store(true, Ordering::SeqCst);
    let (code, out) = m.json("answer demo-game keep-server", "");
    assert_eq!(code, 5, "{out}");
    assert_eq!(out["error"]["code"], "server_unreachable");
    assert_eq!(m.store.load_pending("demo-game").unwrap(), Some(choice));

    m.router.dbx_down.store(false, Ordering::SeqCst);
    m.router.drv_down.store(false, Ordering::SeqCst);
    let (code, out) = m.json("answer demo-game keep-server", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(m.store.load_pending("demo-game").unwrap(), None);
    assert!(m.json("where", "").1["data"]["games"][0]["held"].is_null());
    m.router.dbx_down.store(true, Ordering::SeqCst);
    assert!(m.json("where", "").1["data"]["games"][0]["held"].is_null());
}

/// #852: `desk` pushed revision 2 to Dropbox while Drive was down, then `laptop` pushed its own
/// revision 2 to Drive while Dropbox was down (it is down on return). `laptop_later` says whose
/// save is the newer one.
fn forked(name: &str, laptop_later: bool) -> (Machine, Machine) {
    let desk = Machine::new(name, true);
    let laptop = Machine::on(
        &format!("{name}-laptop"),
        "laptop",
        true,
        desk.router.clone(),
    );
    let (early, late) = (T0 + 10_000, T0 + 20_000);
    desk.save("base");
    assert_eq!(desk.json(&format!("push {}", desk.flags()), "").0, 0);
    assert_eq!(laptop.json(&format!("pull {}", laptop.flags()), "").0, 0);
    // Quit with both clouds up, so no open-elsewhere mark is left on either.
    assert_eq!(laptop.json(&format!("push {}", laptop.flags()), "").0, 0);

    desk.router.drv_down.store(true, Ordering::SeqCst);
    desk.now
        .store(if laptop_later { early } else { late }, Ordering::SeqCst);
    desk.save("from desk");
    let (code, out) = desk.json(&format!("push {}", desk.flags()), "");
    assert_eq!(out["data"]["revision"], 2, "{code} {out}");

    desk.router.dbx_down.store(true, Ordering::SeqCst);
    desk.router.drv_down.store(false, Ordering::SeqCst);
    laptop
        .now
        .store(if laptop_later { late } else { early }, Ordering::SeqCst);
    laptop.save("from laptop");
    let (code, out) = laptop.json(&format!("push {}", laptop.flags()), "");
    assert_eq!(out["data"]["revision"], 2, "{code} {out}");
    desk.now.store(T0 + 30_000, Ordering::SeqCst);
    laptop.now.store(T0 + 90_000, Ordering::SeqCst);

    // Remember the game, as `wrap` does.
    desk.store
        .save_game(&save_relay::local::GameRecord {
            manifest: save_relay::manifest::Manifest::from_json(
                &fs::read_to_string(desk.root.join("demo.json")).unwrap(),
            )
            .unwrap(),
            saves_dir: Some(desk.root.join("saves")),
        })
        .unwrap();
    (desk, laptop)
}

/// The conflict `desk` finds at launch, left pending as `wrap` leaves it.
fn leave_pending(desk: &Machine) {
    let (code, out) = desk.json(&format!("pull {} --anyway", desk.flags()), "");
    assert_eq!(code, 3, "{out}");
    let choice = save_relay::pending::PendingChoice::from_json(
        r#"{"format":1,"game":"demo-game","kind":"conflict","server":null,"local":null,
            "time":"2026-11-01T08:00:00Z"}"#,
    )
    .unwrap();
    desk.store.save_pending(&choice).unwrap();
}

/// `desk` kept its save: it is on disk, it is what `laptop` gets from either cloud, and the save
/// it replaced is still in the history.
fn assert_desk_kept_its_save(desk: &Machine, laptop: &Machine) {
    let on_disk = |m: &Machine| fs::read_to_string(m.root.join("saves/demo.sav")).unwrap();
    assert_eq!(on_disk(desk), "from desk");
    let (_, status) = desk.json("mirror status", "");
    assert_eq!(status["data"]["games"][0]["verdict"], "in_sync", "{status}");
    let (_, history) = desk.json("history demo-game", "");
    assert!(history.to_string().contains("-laptop"), "{history}");
    let (code, out) = laptop.json(&format!("pull {} --anyway", laptop.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(on_disk(laptop), "from desk");
}

/// #852: the cloud that was down is back before the late answer, and the merge makes the other
/// device's newer save the current one. `keep-local` still keeps this machine's.
#[test]
fn a_late_keep_local_holds_when_the_clouds_settled_on_the_other_save_meanwhile() {
    let (desk, laptop) = forked("late-keep-local", true);
    leave_pending(&desk);
    desk.router.dbx_down.store(false, Ordering::SeqCst);

    let (code, out) = desk.json("answer demo-game keep-local", "");
    assert_eq!(code, 0, "{out}");
    let message = out["data"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("Applied keep-local for demo-game: Pushed revision 4 from desk"),
        "{message}"
    );
    assert_eq!(desk.store.load_pending("demo-game").unwrap(), None);
    assert_desk_kept_its_save(&desk, &laptop);
}

/// #852, the other way round: the clouds settled on this machine's save, so there is no other
/// save on the server to take, and `answer` does not say `keep-server` was applied.
#[test]
fn a_late_keep_server_says_when_the_clouds_settled_on_this_machines_save() {
    let (desk, _laptop) = forked("late-keep-server", false);
    leave_pending(&desk);
    desk.router.dbx_down.store(false, Ordering::SeqCst);

    let (code, out) = desk.json("answer demo-game keep-server", "");
    assert_eq!(code, 0, "{out}");
    let message = out["data"]["message"].as_str().unwrap();
    assert!(message.starts_with("Nothing to take"), "{message}");
    let (_, history) = desk.json("history demo-game", "");
    assert!(history.to_string().contains("-laptop"), "{history}");
}

/// #852: the same when `wrap` still waits: the cloud comes back between the question and the
/// answer.
#[cfg(unix)]
#[test]
fn keep_local_holds_when_the_cloud_comes_back_while_wrap_waits() {
    let (desk, laptop) = forked("waiting-keep-local", true);
    let wrap: Vec<String> = format!(
        "wrap --game demo-game --manifest {} --saves-dir {} -- true",
        desk.root.join("demo.json").display(),
        desk.root.join("saves").display()
    )
    .split_whitespace()
    .map(String::from)
    .collect();
    // The player: the primary answers again, then the answer is given.
    let (store, dbx_down) = (&desk.store, &desk.router.dbx_down);
    std::thread::scope(|scope| {
        let player = scope.spawn(move || {
            for _ in 0..1000 {
                if store.load_pending("demo-game").unwrap().is_some() {
                    dbx_down.store(false, Ordering::SeqCst);
                    save_relay::pending::answer(
                        store,
                        "demo-game",
                        save_relay::pending::Answer::KeepLocal,
                    )
                    .unwrap();
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            false
        });
        assert_eq!(desk.run_args(&wrap, "").0, 0);
        assert!(player.join().unwrap(), "wrap never asked");
    });
    assert_eq!(desk.store.load_pending("demo-game").unwrap(), None);
    assert_desk_kept_its_save(&desk, &laptop);
}

#[test]
fn wrap_fails_over_to_secondary_on_launch_and_reconciles_both_clouds_on_exit() {
    let _guard = WRAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let plan_path = wrap_child_plan_path();
    struct PlanGuard(PathBuf);
    impl Drop for PlanGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _plan_guard = PlanGuard(plan_path.clone());

    let m = Machine::new("wrap-mirrored", true);
    m.save("v1");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    fs::remove_file(m.root.join("saves/demo.sav")).unwrap();

    // Primary down at launch: wrap pulls v1 from secondary, child writes v2, exit push lands on secondary.
    m.router.dbx_down.store(true, Ordering::SeqCst);
    let save_file = m.root.join("saves/demo.sav");
    fs::write(&plan_path, format!("{}\nv1\nv2\n", save_file.display())).unwrap();
    let exe = std::env::current_exe().unwrap();
    let wrap_args = vec![
        "wrap".into(),
        "--game".into(),
        "demo-game".into(),
        "--manifest".into(),
        m.root.join("demo.json").to_string_lossy().into_owned(),
        "--saves-dir".into(),
        m.root.join("saves").to_string_lossy().into_owned(),
        "--".into(),
        exe.to_string_lossy().into_owned(),
        "--exact".into(),
        "wrap_child_helper".into(),
        "--ignored".into(),
    ];
    let (code, _) = m.run_args(&wrap_args, "");
    assert_eq!(code, 0);
    assert_eq!(fs::read_to_string(&save_file).unwrap(), "v2");
    assert_eq!(m.store.mirror_pending().unwrap(), vec!["demo-game"]);

    // Primary back up: next wrapped session reconciles both clouds on launch and exit.
    m.router.dbx_down.store(false, Ordering::SeqCst);
    fs::write(&plan_path, format!("{}\nv2\nv3\n", save_file.display())).unwrap();
    let (code, _) = m.run_args(&wrap_args, "");
    assert_eq!(code, 0);
    assert_eq!(fs::read_to_string(&save_file).unwrap(), "v3");
    let (_, mstatus) = m.json("mirror status", "");
    assert_eq!(
        mstatus["data"]["games"],
        json!([{"game": "demo-game", "verdict": "in_sync"}])
    );
    assert_eq!(mstatus["data"]["pending"], json!([]));
}

/// #861: one game whose `state.json` does not parse is named, and every other game is still
/// caught up.
#[test]
fn mirror_sync_tries_every_game_and_names_the_one_that_failed() {
    let m = Machine::new("one-bad-game", true);
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    m.router.drv_down.store(true, Ordering::SeqCst);
    m.save("second");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    m.router.drv_down.store(false, Ordering::SeqCst);
    let config = m.store.load_config().unwrap().unwrap();
    let remote = save_relay::service::open(&config, &m.creds, m.router.clone(), clock).unwrap();
    let folder = format!("{}/another", config.root);
    ensure_dir(&*remote, &folder).unwrap();
    remote
        .put(
            &format!("{folder}/state.json"),
            b"not json",
            &Precondition::Any,
        )
        .unwrap();
    // The bad game comes first in the pending list.
    fs::write(
        m.root.join("data/save-relay/mirror-pending.json"),
        r#"["another","demo-game"]"#,
    )
    .unwrap();

    let (code, out) = m.json("mirror sync", "");

    assert_eq!(code, 5, "{out}");
    assert_eq!(out["ok"], false);
    assert_eq!(out["error"]["code"], "state_invalid");
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("another"),
        "{out}"
    );
    assert_eq!(out["data"]["synced"], json!(["demo-game"]));
    assert_eq!(out["data"]["pending"], json!(["another"]));
    assert_eq!(out["data"]["failed"][0]["game"], "another");
    assert_eq!(
        m.store.mirror_pending().unwrap(),
        vec!["another".to_string()]
    );

    let (code, text) = m.run_args(&["mirror".into(), "sync".into()], "");
    assert_eq!(code, 5, "{text}");
    assert!(text.contains("Could not sync another:"), "{text}");
}
