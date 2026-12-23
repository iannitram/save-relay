//! `setup` on a Nextcloud where a file has the main folder's name (#897): `MKCOL` answers 405 for
//! a file and a folder alike, so setup asks once what is there. Invented bytes, no network.

#[path = "common/fake_dav.rs"]
mod fake_dav;

use fake_dav::{FakeDav, FILES};
use save_relay::cli::run_with;
use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::LocalStore;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::{Precondition, Remote};
use save_relay::webdav::WebDav;
use save_relay::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The fake server, with each request noted as `METHOD Depth path`.
struct Noted {
    server: Arc<FakeDav>,
    log: Mutex<Vec<String>>,
}

impl Transport for Noted {
    fn send(&self, request: &Request) -> Result<Response> {
        self.log.lock().unwrap().push(format!(
            "{} {} {}",
            request.method,
            request.header_value("Depth").unwrap_or("-"),
            request.url.strip_prefix(FILES).unwrap()
        ));
        self.server.send(request)
    }
}

struct Machine {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
    server: Arc<Noted>,
    dav: WebDav,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Machine {
    fn new() -> Machine {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "save-relay-setup-folder-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("saves")).unwrap();
        let server = Arc::new(Noted {
            server: FakeDav::new(),
            log: Mutex::new(Vec::new()),
        });
        Machine {
            store: LocalStore::new(AppDirs {
                config: root.join("config").join("save-relay"),
                data: root.join("data").join("save-relay"),
            }),
            vars: PathVars {
                home: root.join("home"),
                data: root.join("data"),
                config: root.join("config"),
                documents: None,
            },
            creds: MemoryStore::new(),
            dav: WebDav::new(FILES, "alex", Secret::new("pw"), server.clone()),
            server,
            root,
        }
    }

    /// Runs `args`; the exit code, the output and the requests it sent.
    fn run(&self, args: &[&str]) -> (i32, String, Vec<String>) {
        self.server.log.lock().unwrap().clear();
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let mut output = Vec::new();
        let code = run_with(
            &args,
            &mut "pw\n".as_bytes(),
            &mut output,
            &self.dav,
            &self.creds,
            &self.store,
            &self.vars,
            1_793_476_260,
        );
        let log = self.server.log.lock().unwrap().clone();
        (code, String::from_utf8(output).unwrap(), log)
    }

    fn setup(&self) -> (i32, String, Vec<String>) {
        self.run(&[
            "setup",
            "--server",
            "https://cloud.test",
            "--user",
            "alex",
            "--device",
            "tablet",
            "--json",
        ])
    }
}

/// The depth-0 `PROPFIND`s in `log`.
fn checks(log: &[String]) -> Vec<&str> {
    log.iter()
        .filter(|line| line.starts_with("PROPFIND 0 "))
        .map(String::as_str)
        .collect()
}

#[test]
fn setup_says_that_a_file_is_in_the_way_and_changes_nothing() {
    let machine = Machine::new();
    let etag = machine
        .dav
        .put("save-relay", b"a note", &Precondition::Absent)
        .unwrap();
    let (code, out, _) = machine.setup();
    assert_ne!(code, 0, "{out}");
    assert!(
        out.contains("a file named 'save-relay' is in the way"),
        "{out}"
    );
    assert!(machine.store.load_config().unwrap().is_none());
    let account = save_relay::creds::account("https://cloud.test", "alex").unwrap();
    assert!(machine.creds.get(&account).unwrap().is_none());
    assert_eq!(
        machine.dav.get("save-relay").unwrap(),
        (b"a note".to_vec(), etag)
    );
}

#[test]
fn setup_checks_the_main_folder_once_and_a_push_never_does() {
    let machine = Machine::new();
    // The first setup makes the folder, the second finds it there.
    for _ in 0..2 {
        let (code, out, log) = machine.setup();
        assert_eq!(code, 0, "{out}");
        assert_eq!(checks(&log), ["PROPFIND 0 save-relay"], "{log:?}");
    }
    let manifest = machine.root.join("demo.json");
    std::fs::write(
        &manifest,
        r#"{"format":1,"id":"demo-game","name":"Demo Game",
            "saves_from":"launcher","saves":{},"include":["**/*.sav"]}"#,
    )
    .unwrap();
    std::fs::write(machine.root.join("saves").join("slot1.sav"), "one").unwrap();
    let (code, out, log) = machine.run(&[
        "push",
        "demo-game",
        "--manifest",
        manifest.to_str().unwrap(),
        "--saves-dir",
        machine.root.join("saves").to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(log.iter().any(|line| line.starts_with("PUT ")), "{log:?}");
    assert!(checks(&log).is_empty(), "{log:?}");
}
