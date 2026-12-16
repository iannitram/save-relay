//! Locked tests for #580: `layout.validate()` in `publish()`, catching a same-size local
//! edit during upload, and the three missing `game-files publish` tests.
#![allow(clippy::arc_with_non_send_sync)]

use save_relay::cli::{run_with_net, Net};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::fake::{FakeDropbox, REFRESH_TOKEN};
use save_relay::gamefiles::manifest::Manifest;
use save_relay::gamefiles::publish::publish;
use save_relay::gamefiles::{HostOs, Layout};
use save_relay::http::Transport;
use save_relay::local::{Config, LocalStore};
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::{ensure_dir, MemoryRemote, Precondition, ReadSeek, Remote, RemoteEntry};
use save_relay::service::{token_account, Service};
use save_relay::{Error, Result};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const T0: u64 = 1_793_476_260;
const ACCOUNT: &str = "fake@example.com";
const APP: &str = "pub-game";

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = save_relay::gamefiles::readonly::remove_tree_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(label: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "sr-580-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn write_prepared(folder: &Path, files: &[(&str, &[u8])]) {
    fs::create_dir_all(folder).unwrap();
    for (path, bytes) in files {
        let full = folder.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, bytes).unwrap();
    }
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            (i as u8)
                .wrapping_mul(31)
                .wrapping_add(seed)
                .wrapping_add((i >> 8) as u8)
        })
        .collect()
}

struct CountingRemote {
    inner: MemoryRemote,
    calls: AtomicUsize,
}

impl CountingRemote {
    fn new() -> Self {
        Self {
            inner: MemoryRemote::new(),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Remote for CountingRemote {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.put(path, bytes, pre)
    }
    fn get_to(&self, path: &str, out: &mut dyn Write, max: u64) -> Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_to(path, out, max)
    }
    fn put_file(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        len: u64,
        pre: &Precondition,
    ) -> Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.put_file(path, source, len, pre)
    }
    fn mkcol(&self, dir: &str) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(path)
    }
}

struct CliEnv {
    root: TempDir,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
}

impl CliEnv {
    fn new() -> Self {
        let root = temp_dir("cli");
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
        store
            .save_config(&Config {
                format: 1,
                server: "dropbox".into(),
                user: ACCOUNT.into(),
                root: "save-relay".into(),
                device: "desk".into(),
            })
            .unwrap();
        let creds = MemoryStore::new();
        creds
            .set(
                &token_account(Service::Dropbox, ACCOUNT).unwrap(),
                &Secret::new(REFRESH_TOKEN),
            )
            .unwrap();
        Self {
            root,
            store,
            vars,
            creds,
        }
    }

    fn json(&self, transport: Arc<dyn Transport>, line: &str) -> (i32, Value) {
        let net = Net {
            transport,
            open_browser: &|_| Err(Error::SignInFailed("no browser".into())),
            clients: ClientSet {
                google_desktop: Client {
                    id: "test-google-desktop-id",
                    secret: Some("test-google-desktop-secret"),
                },
                google_device: Client {
                    id: "test-google-device-id",
                    secret: Some("test-google-device-secret"),
                },
                dropbox: Client {
                    id: "test-dropbox-app-key",
                    secret: None,
                },
            },
            game_mode: false,
            clock: || T0,
        };
        let args: Vec<String> = format!("{line} --json")
            .split_whitespace()
            .map(String::from)
            .collect();
        let mut out = Vec::new();
        let code = run_with_net(
            &args,
            &mut std::io::empty(),
            &mut out,
            &MemoryRemote::new(),
            &self.creds,
            &self.store,
            &self.vars,
            T0,
            &net,
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text.trim_end().lines().count(),
            1,
            "one envelope line: {text}"
        );
        (code, serde_json::from_str(text.trim_end()).unwrap())
    }
}

#[test]
fn publish_with_unvalidated_legacy_layout_fails_before_any_remote_call() {
    let dir = temp_dir("legacy-validate");
    let prepared = dir.join("prepared");
    write_prepared(&prepared, &[("a.bin", b"hello")]);
    let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();
    let remote = CountingRemote::new();

    let err = publish(
        &remote,
        &prepared,
        &manifest,
        &Layout::Legacy {
            root: "../escape".into(),
        },
        HostOs::Linux,
        &mut |_| {},
    )
    .expect_err("unvalidated legacy layout must fail");

    assert!(matches!(err, Error::Usage(_)), "unexpected error: {err}");
    assert_eq!(
        remote.calls(),
        0,
        "publish must validate layout before making any remote call"
    );
}

#[test]
fn publish_fails_when_local_file_changes_in_place_to_same_size_after_scan() {
    let dir = temp_dir("same-size-edit");
    let prepared = dir.join("prepared");
    let mut a_bytes = body(1, 4096);
    let b_bytes = body(2, 512);
    write_prepared(&prepared, &[("data/a.bin", &a_bytes), ("b.bin", &b_bytes)]);
    let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();

    // Same-size in-place edit after the manifest scan.
    a_bytes[0] ^= 0xff;
    fs::write(prepared.join("data/a.bin"), &a_bytes).unwrap();

    let remote = MemoryRemote::new();
    let err = publish(
        &remote,
        &prepared,
        &manifest,
        &Layout::Standard,
        HostOs::Linux,
        &mut |_| {},
    )
    .expect_err("same-size in-place edit must fail publish");

    assert!(
        err.to_string().contains("data/a.bin"),
        "error should name the modified file: {err}"
    );
    assert!(
        remote
            .get(&format!("game-files/{APP}/linux/manifest.json"))
            .is_err(),
        "manifest.json must not be written when an uploaded file fails hash verification"
    );
}

#[test]
fn cli_publish_rejects_unknown_os_token() {
    let env = CliEnv::new();
    let prepared = env.root.join("prepared");
    write_prepared(&prepared, &[("a.bin", b"hello")]);
    let fake = Arc::new(FakeDropbox::new());

    let (code, e) = env.json(
        fake.clone(),
        &format!(
            "game-files publish {APP} plan9 --folder {}",
            prepared.display()
        ),
    );

    assert_eq!(code, 2, "{e}");
    assert_eq!(e["ok"], false, "{e}");
    assert_eq!(e["command"], "game-files-publish", "{e}");
    assert_eq!(e["error"]["code"], "usage", "{e}");
    assert!(fake.file_paths().is_empty(), "nothing uploaded: {e}");
}

#[test]
fn cli_publish_rejects_invalid_legacy_root() {
    let env = CliEnv::new();
    let prepared = env.root.join("prepared");
    write_prepared(&prepared, &[("a.bin", b"hello")]);
    let fake = Arc::new(FakeDropbox::new());

    let (code, e) = env.json(
        fake.clone(),
        &format!(
            "game-files publish {APP} linux --folder {} --legacy-root ../escape",
            prepared.display()
        ),
    );

    assert_eq!(code, 2, "{e}");
    assert_eq!(e["ok"], false, "{e}");
    assert_eq!(e["command"], "game-files-publish", "{e}");
    assert_eq!(e["error"]["code"], "usage", "{e}");
    assert!(fake.file_paths().is_empty(), "nothing uploaded: {e}");
}

#[test]
fn publish_ignores_publishing_record_with_different_manifest_digest() {
    let dir = temp_dir("stale-record");
    let prepared = dir.join("prepared");
    let a_bytes = body(3, 1024);
    let b_bytes = body(4, 2048);
    write_prepared(&prepared, &[("a.bin", &a_bytes), ("b.bin", &b_bytes)]);
    let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();

    let remote = MemoryRemote::new();
    let remote_root = format!("game-files/{APP}/linux");
    ensure_dir(&remote, &format!("{remote_root}/files")).unwrap();
    remote
        .put(
            &format!("{remote_root}/files/a.bin"),
            &a_bytes,
            &Precondition::Any,
        )
        .unwrap();
    let other_digest = "0".repeat(64);
    assert_ne!(other_digest, manifest.digest);
    let stale_record = serde_json::to_vec(&json!({
        "manifest_digest": other_digest,
        "files": [{
            "path": "a.bin",
            "size": manifest.files[0].size,
            "sha256": manifest.files[0].sha256,
        }]
    }))
    .unwrap();
    remote
        .put(
            &format!("{remote_root}/.publishing.json"),
            &stale_record,
            &Precondition::Any,
        )
        .unwrap();

    let published = publish(
        &remote,
        &prepared,
        &manifest,
        &Layout::Standard,
        HostOs::Linux,
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(published.files_total, 2);
    assert_eq!(published.files_uploaded, 2);
    assert_eq!(published.files_skipped, 0);
    assert_eq!(published.bytes_uploaded, manifest.total_bytes);
}

#[test]
fn publish_revalidates_mutated_payload_paths_before_any_remote_call() {
    let dir = temp_dir("mutated-path");
    let prepared = dir.join("prepared");
    write_prepared(&prepared, &[("a.bin", b"hello")]);
    let original = Manifest::scan(&prepared, APP, None, None).unwrap();
    for layout in [
        Layout::Standard,
        Layout::Legacy {
            root: "demo-universal-game/linux".into(),
        },
    ] {
        for path in [
            "user/save.bin",
            "root/user/save.bin",
            "root/config.ini",
            "ROOT/USER/save.bin",
            "../escape.bin",
            "/escape.bin",
        ] {
            let mut manifest = original.clone();
            manifest.files[0].path = path.into();
            let remote = CountingRemote::new();
            let error = publish(
                &remote,
                &prepared,
                &manifest,
                &layout,
                HostOs::Linux,
                &mut |_| {},
            )
            .unwrap_err();
            assert!(
                matches!(error, Error::ManifestInvalid(_)),
                "{path}: {error}"
            );
            assert_eq!(
                remote.calls(),
                0,
                "{path}: validate before touching the service"
            );
        }
    }
}
