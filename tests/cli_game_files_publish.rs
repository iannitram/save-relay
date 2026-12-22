//! `save-relay game-files publish` (#328), over all three services' fakes with no network:
//! a full publish, an interrupted publish that resumes, an unchanged republish, a refused path
//! (no upload at all), and the installer downloading what the publisher wrote. Nextcloud runs
//! on a local WebDAV fake that speaks PROPFIND/PUT/GET-with-Range; Dropbox and Drive on
//! `FakeDropbox` and `FakeDrive`. Synthetic bytes only.
#![cfg(feature = "http")]
#![allow(clippy::arc_with_non_send_sync)]

#[path = "common/fake_dav.rs"]
mod fake_dav;

use fake_dav::{FakeDav, FILES};

use save_relay::cli::{run_with_net, Net};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{self, CredentialStore, MemoryStore, Secret};
use save_relay::fake::{FakeDrive, FakeDropbox, REFRESH_TOKEN};
use save_relay::gamefiles::manifest::Manifest;
use save_relay::gamefiles::publish::publish;
use save_relay::gamefiles::{engine, GameSource, HostOs, Layout, RangeAnswer, State};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::{Config, LocalStore, MirrorConfig};
use save_relay::oauth::{TokenSource, DROPBOX, GOOGLE};
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::{MemoryRemote, Precondition, ReadSeek, Remote, RemoteEntry};
use save_relay::service::{token_account, Service};
use save_relay::webdav::WebDav;
use save_relay::{Error, Result};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const T0: u64 = 1_793_476_260;
const ACCOUNT: &str = "fake@example.com";
const APP: &str = "pub-game";

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn clock() -> u64 {
    T0
}

fn os() -> HostOs {
    HostOs::current().expect("a host os")
}

fn no_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser".into()))
}

fn clients() -> ClientSet {
    ClientSet {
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
    }
}

// ---------------------------------------------------------------------------------------
// One machine and one backend
// ---------------------------------------------------------------------------------------

struct Env {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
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
            "sr-publish-{}-{}",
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
        Env {
            root,
            store,
            vars,
            creds: MemoryStore::new(),
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn cli(&self, transport: Arc<dyn Transport>, line: &str) -> (i32, String) {
        let net = Net {
            transport,
            open_browser: &no_browser,
            clients: clients(),
            game_mode: false,
            clock,
        };
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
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
        (code, String::from_utf8(out).unwrap())
    }

    fn json(&self, transport: Arc<dyn Transport>, line: &str) -> (i32, Value) {
        let (code, out) = self.cli(transport, &format!("{line} --json"));
        assert_eq!(
            out.trim_end().lines().count(),
            1,
            "one envelope line: {out}"
        );
        (code, serde_json::from_str(out.trim_end()).unwrap())
    }
}

enum Backend {
    Nextcloud(Arc<FakeDav>),
    Dropbox(Arc<FakeDropbox>),
    Drive(Arc<FakeDrive>),
}

impl Backend {
    fn label(&self) -> &'static str {
        match self {
            Backend::Nextcloud(_) => "nextcloud",
            Backend::Dropbox(_) => "dropbox",
            Backend::Drive(_) => "drive",
        }
    }

    fn transport(&self) -> Arc<dyn Transport> {
        match self {
            Backend::Nextcloud(fake) => fake.clone(),
            Backend::Dropbox(fake) => fake.clone(),
            Backend::Drive(fake) => fake.clone(),
        }
    }

    fn remote(&self) -> Box<dyn Remote> {
        match self {
            Backend::Nextcloud(_) => Box::new(WebDav::new(
                FILES,
                "alex",
                Secret::new("pw"),
                self.transport(),
            )),
            Backend::Dropbox(_) => {
                let transport = self.transport();
                let tokens = TokenSource::new(
                    &DROPBOX,
                    Client {
                        id: "test",
                        secret: None,
                    },
                    Secret::new(REFRESH_TOKEN),
                    transport.clone(),
                    clock,
                );
                Box::new(save_relay::dropbox::Dropbox::with_sleep(
                    tokens,
                    transport,
                    |_| {},
                ))
            }
            Backend::Drive(_) => {
                let transport = self.transport();
                let tokens = TokenSource::new(
                    &GOOGLE,
                    save_relay::clients::GOOGLE_DESKTOP,
                    Secret::new(REFRESH_TOKEN),
                    transport.clone(),
                    clock,
                );
                Box::new(
                    save_relay::gdrive::Drive::new(tokens, transport, clock)
                        .with_wait(Arc::new(|_| {})),
                )
            }
        }
    }

    fn configure(&self, env: &Env) {
        match self {
            Backend::Nextcloud(_) => {
                env.store
                    .save_config(&Config {
                        format: 1,
                        server: "https://cloud.test".into(),
                        user: "alex".into(),
                        root: "save-relay".into(),
                        device: "desk".into(),
                    })
                    .unwrap();
                env.creds
                    .set(
                        &creds::account("https://cloud.test", "alex").unwrap(),
                        &Secret::new("pw"),
                    )
                    .unwrap();
            }
            Backend::Dropbox(_) => {
                env.store
                    .save_config(&Config {
                        format: 1,
                        server: "dropbox".into(),
                        user: ACCOUNT.into(),
                        root: "save-relay".into(),
                        device: "desk".into(),
                    })
                    .unwrap();
                env.creds
                    .set(
                        &token_account(Service::Dropbox, ACCOUNT).unwrap(),
                        &Secret::new(REFRESH_TOKEN),
                    )
                    .unwrap();
            }
            Backend::Drive(_) => {
                env.store
                    .save_config(&Config {
                        format: 1,
                        server: "gdrive".into(),
                        user: ACCOUNT.into(),
                        root: "save-relay".into(),
                        device: "desk".into(),
                    })
                    .unwrap();
                env.creds
                    .set(
                        &token_account(Service::Gdrive, ACCOUNT).unwrap(),
                        &Secret::new(REFRESH_TOKEN),
                    )
                    .unwrap();
            }
        }
    }

    fn file_paths(&self) -> Vec<String> {
        match self {
            Backend::Nextcloud(fake) => fake.file_paths(),
            Backend::Dropbox(fake) => fake.file_paths(),
            Backend::Drive(fake) => fake.file_paths(),
        }
    }

    fn remote_file(&self, path: &str) -> Option<Vec<u8>> {
        self.remote().get(path).ok().map(|(bytes, _)| bytes)
    }
}

fn backends() -> Vec<Backend> {
    vec![
        Backend::Nextcloud(FakeDav::new()),
        Backend::Dropbox(Arc::new(FakeDropbox::new())),
        Backend::Drive(Arc::new(FakeDrive::new())),
    ]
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

fn root(app: &str) -> String {
    format!("game-files/{app}/{}", os().token())
}

fn manifest_path(app: &str) -> String {
    format!("{}/manifest.json", root(app))
}

/// A `GameSource` over the published `Remote`: `FakeDropbox`/`FakeDrive` answer a whole file
/// (200) to a ranged request, which the real service sources refuse, so the installer downloads
/// through the `Remote` the publisher wrote and this adapter slices the 206 itself.
struct PublishedSource {
    remote: Box<dyn Remote>,
}

impl GameSource for PublishedSource {
    fn service(&self) -> &'static str {
        "published"
    }
    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        let (bytes, _) = self.remote.get(path)?;
        if bytes.len() > max {
            return Err(Error::Server("exceeds the limit".into()));
        }
        Ok(bytes)
    }
    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<RangeAnswer> {
        let (bytes, _) = self.remote.get(path)?;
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

// ---------------------------------------------------------------------------------------
// Full publish, then the installer downloads it
// ---------------------------------------------------------------------------------------

#[test]
fn a_full_publish_writes_the_files_then_the_manifest_and_the_installer_downloads_it() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        backend.configure(&env);
        let (big, small) = (body(1, 300_000), body(2, 30_000));
        let prepared = env.dir("prepared");
        write_prepared(&prepared, &[("data/big.bin", &big), ("small.bin", &small)]);
        let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();
        let remote = backend.remote();
        let mut lines = Vec::new();
        let published = publish(
            &*remote,
            &prepared,
            &manifest,
            &Layout::Standard,
            os(),
            &mut |line| lines.push(line.to_string()),
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));

        assert_eq!(published.files_total, 2, "{label}");
        assert_eq!(published.files_uploaded, 2, "{label}");
        assert_eq!(published.files_skipped, 0, "{label}");
        assert_eq!(published.bytes_uploaded, 330_000, "{label}");
        assert_eq!(published.remote_root, root(APP), "{label}");
        assert_eq!(published.manifest_path, manifest_path(APP), "{label}");
        assert!(
            lines.iter().any(|line| line.starts_with("uploading ")),
            "{label}"
        );
        assert!(
            backend.remote_file(&published.manifest_path).is_some(),
            "{label}: manifest.json is on the service"
        );
        assert!(
            !backend
                .file_paths()
                .iter()
                .any(|path| path.ends_with(".publishing.json")),
            "{label}: the resume record is gone after commit"
        );

        // The installer reads the manifest and fetches the payload the publisher wrote.
        let dest = env.dir("game");
        let state = env.dir("state");
        match &backend {
            // A local WebDAV fake already answers a Range with a 206, so the real source works.
            Backend::Nextcloud(_) => {
                let (code, e) = env.json(
                    backend.transport(),
                    &format!(
                        "game-files plan {APP} --dest {} --state {}",
                        dest.display(),
                        state.display()
                    ),
                );
                assert_eq!(code, 0, "{label}: {e}");
                assert_eq!(e["data"]["files_total"], 2, "{label}");
                let (code, e) = env.json(
                    backend.transport(),
                    &format!(
                        "game-files download {APP} --dest {} --state {}",
                        dest.display(),
                        state.display()
                    ),
                );
                assert_eq!(code, 0, "{label}: {e}");
                assert_eq!(e["data"]["state"], "complete", "{label}");
            }
            // Dropbox and Drive answer a whole file (200) to a ranged request, so go through
            // `PublishedSource` over the `Remote` the publisher wrote.
            Backend::Dropbox(_) | Backend::Drive(_) => {
                let source = PublishedSource { remote };
                let options = engine::Options {
                    sleep: Arc::new(|_| {}),
                    ..engine::Options::default()
                };
                let plan = engine::plan(&source, APP, &dest, &state, &options)
                    .unwrap_or_else(|error| panic!("{label}: {error}"));
                assert_eq!(plan.files_total, 2, "{label}");
                let stop = AtomicBool::new(false);
                let progress =
                    engine::run(&source, APP, &dest, &state, &options, &stop, &mut |_| {})
                        .unwrap_or_else(|error| panic!("{label}: {error}"));
                assert_eq!(progress.state, State::Complete, "{label}");
            }
        }
        assert_eq!(fs::read(dest.join("data/big.bin")).unwrap(), big, "{label}");
        assert_eq!(fs::read(dest.join("small.bin")).unwrap(), small, "{label}");
    }
}

// ---------------------------------------------------------------------------------------
// An interrupted publish resumes and only uploads what is missing
// ---------------------------------------------------------------------------------------

/// A `Remote` that fails its `n`th `put_file`, before the file is sent.
struct Failing<'a> {
    inner: &'a dyn Remote,
    fail_at: usize,
    puts: AtomicUsize,
}

impl<'a> Failing<'a> {
    fn new(inner: &'a dyn Remote, fail_at: usize) -> Failing<'a> {
        Failing {
            inner,
            fail_at,
            puts: AtomicUsize::new(0),
        }
    }
}

impl Remote for Failing<'_> {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        self.inner.put(path, bytes, pre)
    }
    fn put_file(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        len: u64,
        pre: &Precondition,
    ) -> Result<String> {
        if self.puts.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_at {
            return Err(Error::Unreachable("the upload stopped".into()));
        }
        self.inner.put_file(path, source, len, pre)
    }
    fn mkcol(&self, dir: &str) -> Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> Result<()> {
        self.inner.delete(path)
    }
}

#[test]
fn an_interrupted_publish_resumes_and_uploads_only_the_missing_files() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        let prepared = env.dir("prepared");
        let files = [
            ("a.bin", body(1, 1_000)),
            ("b.bin", body(2, 2_000)),
            ("c.bin", body(3, 3_000)),
        ];
        write_prepared(
            &prepared,
            &files
                .iter()
                .map(|(path, bytes)| (*path, bytes.as_slice()))
                .collect::<Vec<_>>(),
        );
        let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();

        let remote = backend.remote();
        let failing = Failing::new(&*remote, 2);
        let error = publish(
            &failing,
            &prepared,
            &manifest,
            &Layout::Standard,
            os(),
            &mut |_| {},
        )
        .expect_err("the second upload fails");
        assert!(matches!(error, Error::Unreachable(_)), "{label}: {error}");
        assert!(
            remote.get(&manifest_path(APP)).is_err(),
            "{label}: no manifest after a failed run"
        );
        assert!(
            backend
                .file_paths()
                .iter()
                .any(|path| path.ends_with(".publishing.json")),
            "{label}: the resume record stays"
        );

        let published = publish(
            &*remote,
            &prepared,
            &manifest,
            &Layout::Standard,
            os(),
            &mut |_| {},
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(
            published.files_uploaded, 2,
            "{label}: only the missing files"
        );
        assert_eq!(
            published.files_skipped, 1,
            "{label}: the landed file is skipped"
        );
        assert_eq!(published.bytes_uploaded, 5_000, "{label}");
        assert!(
            backend.remote_file(&manifest_path(APP)).is_some(),
            "{label}: the manifest is committed"
        );
    }
}

/// A `Remote` on which writing, or deleting, the resume record fails.
struct RecordFails<'a> {
    inner: &'a dyn Remote,
    put: bool,
    delete: bool,
}

impl RecordFails<'_> {
    fn check(fails: bool, path: &str) -> Result<()> {
        if fails && path.ends_with(".publishing.json") {
            return Err(Error::Unreachable("the record call stopped".into()));
        }
        Ok(())
    }
}

impl Remote for RecordFails<'_> {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        Self::check(self.put, path)?;
        self.inner.put(path, bytes, pre)
    }
    fn put_file(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        len: u64,
        pre: &Precondition,
    ) -> Result<String> {
        self.inner.put_file(path, source, len, pre)
    }
    fn mkcol(&self, dir: &str) -> Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> Result<()> {
        Self::check(self.delete, path)?;
        self.inner.delete(path)
    }
}

/// #863: build B replaced a file of an interrupted publish of build A and stopped before its
/// first record write. A's record must not vouch for B's bytes.
#[test]
fn a_record_of_another_build_does_not_outlive_that_builds_uploads() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        let (a, b) = (env.dir("a"), env.dir("b"));
        write_prepared(
            &a,
            &[("a.bin", &body(1, 1_000)), ("b.bin", &body(2, 2_000))],
        );
        write_prepared(
            &b,
            &[("a.bin", &body(7, 1_000)), ("b.bin", &body(2, 2_000))],
        );
        let manifest_a = Manifest::scan(&a, APP, None, None).unwrap();
        let manifest_b = Manifest::scan(&b, APP, None, None).unwrap();
        let remote = backend.remote();
        let run = |remote: &dyn Remote, folder: &Path, manifest: &Manifest| {
            publish(
                remote,
                folder,
                manifest,
                &Layout::Standard,
                os(),
                &mut |_| {},
            )
        };
        run(&Failing::new(&*remote, 2), &a, &manifest_a).unwrap_err();

        // The stale record cannot be removed: nothing is replaced.
        let stuck = RecordFails {
            inner: &*remote,
            put: false,
            delete: true,
        };
        run(&stuck, &b, &manifest_b).unwrap_err();
        let file = format!("{}/files/a.bin", root(APP));
        assert_eq!(backend.remote_file(&file), Some(body(1, 1_000)), "{label}");

        // B uploads, and its record is never written.
        let cut = RecordFails {
            inner: &*remote,
            put: true,
            delete: false,
        };
        run(&cut, &b, &manifest_b).unwrap_err();
        assert_eq!(backend.remote_file(&file), Some(body(7, 1_000)), "{label}");

        let done = run(&*remote, &a, &manifest_a).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(done.files_skipped, 0, "{label}");
        assert_eq!(backend.remote_file(&file), Some(body(1, 1_000)), "{label}");
    }
}

/// #863: the record lists a file that is gone from the service and is uploaded again, from a
/// folder that changed meanwhile. The record must not keep vouching for that file.
#[test]
fn a_recorded_file_that_is_replaced_leaves_the_record_first() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        let prepared = env.dir("prepared");
        let (first, second) = (body(1, 1_000), body(2, 2_000));
        write_prepared(&prepared, &[("a.bin", &first), ("b.bin", &second)]);
        let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();
        let remote = backend.remote();
        let run = |remote: &dyn Remote| {
            publish(
                remote,
                &prepared,
                &manifest,
                &Layout::Standard,
                os(),
                &mut |_| {},
            )
        };
        run(&Failing::new(&*remote, 2)).unwrap_err();
        let file = format!("{}/files/a.bin", root(APP));
        remote.delete(&file).unwrap();

        write_prepared(&prepared, &[("a.bin", &body(7, 1_000))]);
        run(&*remote).unwrap_err();
        write_prepared(&prepared, &[("a.bin", &first)]);
        run(&*remote).unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(backend.remote_file(&file), Some(first), "{label}");
    }
}

// ---------------------------------------------------------------------------------------
// An unchanged republish skips every file and only rewrites the manifest
// ---------------------------------------------------------------------------------------

#[test]
fn an_unchanged_republish_uploads_no_payload_and_only_rewrites_the_manifest() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        let prepared = env.dir("prepared");
        let (big, small) = (body(4, 40_000), body(5, 400));
        write_prepared(&prepared, &[("data/big.bin", &big), ("small.bin", &small)]);
        let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();
        let remote = backend.remote();
        let first = publish(
            &*remote,
            &prepared,
            &manifest,
            &Layout::Standard,
            os(),
            &mut |_| {},
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(first.files_uploaded, 2, "{label}");
        let before = backend.file_paths();

        let second = publish(
            &*remote,
            &prepared,
            &manifest,
            &Layout::Standard,
            os(),
            &mut |_| {},
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(second.files_total, 2, "{label}");
        assert_eq!(second.files_uploaded, 0, "{label}");
        assert_eq!(second.files_skipped, 2, "{label}");
        assert_eq!(second.bytes_uploaded, 0, "{label}");
        assert_eq!(backend.file_paths(), before, "{label}: no new file names");
        let written = backend.remote_file(&manifest_path(APP)).expect("manifest");
        let parsed = save_relay::gamefiles::manifest::parse(&written, APP).unwrap();
        assert_eq!(parsed.digest, manifest.digest, "{label}");
    }
}

#[test]
fn an_interrupted_update_removes_the_old_manifest_and_resumes_before_publishing_it() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        let prepared = env.dir("prepared");
        write_prepared(&prepared, &[("a.bin", b"old-a"), ("b.bin", b"old-b")]);
        let old = Manifest::scan(&prepared, APP, None, None).unwrap();
        let remote = backend.remote();
        publish(
            &*remote,
            &prepared,
            &old,
            &Layout::Standard,
            os(),
            &mut |_| {},
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));

        write_prepared(&prepared, &[("a.bin", b"new-a"), ("b.bin", b"new-b")]);
        let new = Manifest::scan(&prepared, APP, None, None).unwrap();
        let failing = Failing::new(&*remote, 2);
        let error = publish(
            &failing,
            &prepared,
            &new,
            &Layout::Standard,
            os(),
            &mut |line| {
                if line.starts_with("uploading ") {
                    assert!(
                        backend.remote_file(&manifest_path(APP)).is_none(),
                        "{label}: no ready manifest while replacing payload"
                    );
                }
            },
        )
        .unwrap_err();
        assert!(matches!(error, Error::Unreachable(_)), "{label}: {error}");
        assert!(
            backend.remote_file(&manifest_path(APP)).is_none(),
            "{label}"
        );

        let done = publish(
            &*remote,
            &prepared,
            &new,
            &Layout::Standard,
            os(),
            &mut |_| {},
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(done.files_skipped, 1, "{label}");
        assert_eq!(done.files_uploaded, 1, "{label}");
        assert_eq!(
            backend.remote_file(&manifest_path(APP)).unwrap(),
            new.to_json().unwrap().as_bytes(),
            "{label}"
        );
    }
}

// ---------------------------------------------------------------------------------------
// A refused path fails before any upload
// ---------------------------------------------------------------------------------------

#[test]
fn a_refused_path_fails_with_no_upload_at_all() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        backend.configure(&env);
        let prepared = env.dir("prepared");
        write_prepared(
            &prepared,
            &[("root/config.ini", b"device owned"), ("a.bin", b"fine")],
        );
        let (code, e) = env.json(
            backend.transport(),
            &format!(
                "game-files publish {APP} {} --folder {}",
                os().token(),
                prepared.display()
            ),
        );
        assert_eq!(code, 2, "{label}: {e}");
        assert_eq!(e["command"], "game-files-publish", "{label}");
        assert_eq!(e["error"]["code"], "manifest_invalid", "{label}");
        assert!(
            backend.file_paths().is_empty(),
            "{label}: nothing reached the service: {:?}",
            backend.file_paths()
        );
    }
}

// ---------------------------------------------------------------------------------------
// The command line: the --json envelope, and an explicit legacy root
// ---------------------------------------------------------------------------------------

#[test]
fn the_command_line_publishes_and_reports_the_envelope() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        backend.configure(&env);
        let prepared = env.dir("prepared");
        let (big, small) = (body(6, 12_000), body(7, 900));
        write_prepared(&prepared, &[("data/a.bin", &big), ("b.bin", &small)]);
        let (code, e) = env.json(
            backend.transport(),
            &format!(
                "game-files publish {APP} {} --folder {} --build-id b1 --abi nx-1",
                os().token(),
                prepared.display()
            ),
        );
        assert_eq!(code, 0, "{label}: {e}");
        assert_eq!(e["ok"], true, "{label}");
        assert_eq!(e["command"], "game-files-publish", "{label}");
        let data = &e["data"];
        assert_eq!(data["app_id"], APP, "{label}");
        assert_eq!(data["os"], os().token(), "{label}");
        assert_eq!(data["remote_root"], root(APP), "{label}");
        assert_eq!(data["files_total"], 2, "{label}");
        assert_eq!(data["files_uploaded"], 2, "{label}");
        assert_eq!(data["files_skipped"], 0, "{label}");
        assert_eq!(data["bytes_total"], 12_900, "{label}");
        assert_eq!(data["bytes_uploaded"], 12_900, "{label}");
        assert_eq!(data["manifest_path"], manifest_path(APP), "{label}");

        // The labels travel in the remote manifest and in the folder's own manifest.json.
        let written = backend.remote_file(&manifest_path(APP)).expect("manifest");
        let parsed = save_relay::gamefiles::manifest::parse(&written, APP).unwrap();
        assert_eq!(parsed.build_id.as_deref(), Some("b1"), "{label}");
        assert_eq!(parsed.nx_game_abi.as_deref(), Some("nx-1"), "{label}");
        assert!(prepared.join("manifest.json").is_file(), "{label}");
    }
}

#[test]
fn a_legacy_root_publishes_files_directly_under_it() {
    let backend = Backend::Nextcloud(FakeDav::new());
    let env = Env::new();
    backend.configure(&env);
    let prepared = env.dir("prepared");
    let data = body(8, 5_000);
    write_prepared(&prepared, &[("lib/game.bin", &data)]);
    let root = "acnh-universal-game/linux";
    let (code, e) = env.json(
        backend.transport(),
        &format!(
            "game-files publish {} linux --folder {} --legacy-root {root}",
            "acnh",
            prepared.display()
        ),
    );
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["remote_root"], root, "{e}");
    assert_eq!(
        e["data"]["manifest_path"],
        format!("{root}/manifest.json"),
        "{e}"
    );
    assert_eq!(
        backend.remote_file(&format!("{root}/lib/game.bin")),
        Some(data),
        "{e}"
    );
    assert!(backend
        .remote_file(&format!("{root}/manifest.json"))
        .is_some());
}

// ---------------------------------------------------------------------------------------
// A republish re-uploads a recorded file that was deleted from the service
// ---------------------------------------------------------------------------------------

#[test]
fn a_republish_reuploads_a_recorded_file_that_is_gone_from_the_service() {
    for backend in backends() {
        let label = backend.label();
        let env = Env::new();
        backend.configure(&env);
        let prepared = env.dir("prepared");
        let (big, extra, small) = (body(9, 20_000), body(10, 2_000), body(11, 500));
        write_prepared(
            &prepared,
            &[
                ("data/big.bin", &big),
                ("data/extra.bin", &extra),
                ("small.bin", &small),
            ],
        );
        let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();
        let remote = backend.remote();
        let first = publish(
            &*remote,
            &prepared,
            &manifest,
            &Layout::Standard,
            os(),
            &mut |_| {},
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(first.files_uploaded, 3, "{label}");

        // Delete one payload file from the service; its folder keeps another file, so it is
        // still there to list.
        let gone = format!("{}/files/data/big.bin", root(APP));
        remote
            .delete(&gone)
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert!(
            !backend.file_paths().contains(&gone),
            "{label}: the file is gone from the service"
        );

        let second = publish(
            &*remote,
            &prepared,
            &manifest,
            &Layout::Standard,
            os(),
            &mut |_| {},
        )
        .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(
            second.files_uploaded, 1,
            "{label}: the gone file is uploaded again"
        );
        assert_eq!(
            second.files_skipped, 2,
            "{label}: the files still on the service are skipped"
        );
        assert_eq!(
            backend.remote_file(&gone),
            Some(big.clone()),
            "{label}: the file is back with its bytes"
        );

        // The installer plan and download of the manifest then succeed.
        let dest = env.dir("game");
        let state = env.dir("state");
        match &backend {
            Backend::Nextcloud(_) => {
                let (code, e) = env.json(
                    backend.transport(),
                    &format!(
                        "game-files plan {APP} --dest {} --state {}",
                        dest.display(),
                        state.display()
                    ),
                );
                assert_eq!(code, 0, "{label}: {e}");
                let (code, e) = env.json(
                    backend.transport(),
                    &format!(
                        "game-files download {APP} --dest {} --state {}",
                        dest.display(),
                        state.display()
                    ),
                );
                assert_eq!(code, 0, "{label}: {e}");
                assert_eq!(e["data"]["state"], "complete", "{label}");
            }
            Backend::Dropbox(_) | Backend::Drive(_) => {
                let source = PublishedSource { remote };
                let options = engine::Options {
                    sleep: Arc::new(|_| {}),
                    ..engine::Options::default()
                };
                let plan = engine::plan(&source, APP, &dest, &state, &options)
                    .unwrap_or_else(|error| panic!("{label}: {error}"));
                assert_eq!(plan.files_total, 3, "{label}");
                let stop = AtomicBool::new(false);
                let progress =
                    engine::run(&source, APP, &dest, &state, &options, &stop, &mut |_| {})
                        .unwrap_or_else(|error| panic!("{label}: {error}"));
                assert_eq!(progress.state, State::Complete, "{label}");
            }
        }
        assert_eq!(fs::read(dest.join("data/big.bin")).unwrap(), big, "{label}");
        assert_eq!(
            fs::read(dest.join("data/extra.bin")).unwrap(),
            extra,
            "{label}"
        );
        assert_eq!(fs::read(dest.join("small.bin")).unwrap(), small, "{label}");
    }
}

// ---------------------------------------------------------------------------------------
// A mirrored publish writes the same files and manifest to both clouds (X13, ADR 0012)
// ---------------------------------------------------------------------------------------

/// One transport for both clouds of a mirrored publish: a request goes to the fake whose host
/// it names (`dropbox`, else Drive).
struct Router(Arc<FakeDropbox>, Arc<FakeDrive>);

impl Transport for Router {
    fn send(&self, request: &Request) -> Result<Response> {
        if request.url.contains("dropbox") {
            self.0.send(request)
        } else {
            self.1.send(request)
        }
    }
}

#[test]
fn a_mirrored_publish_writes_the_same_manifest_to_both_clouds() {
    let env = Env::new();
    let primary = Arc::new(FakeDropbox::new());
    let secondary = Arc::new(FakeDrive::new());
    env.store
        .save_config(&Config {
            format: 1,
            server: "dropbox".into(),
            user: ACCOUNT.into(),
            root: "save-relay".into(),
            device: "desk".into(),
        })
        .unwrap();
    env.creds
        .set(
            &token_account(Service::Dropbox, ACCOUNT).unwrap(),
            &Secret::new(REFRESH_TOKEN),
        )
        .unwrap();
    env.store
        .save_mirror(&MirrorConfig {
            format: 1,
            server: "gdrive".into(),
            user: ACCOUNT.into(),
        })
        .unwrap();
    env.creds
        .set(
            &token_account(Service::Gdrive, ACCOUNT).unwrap(),
            &Secret::new(REFRESH_TOKEN),
        )
        .unwrap();
    let transport: Arc<dyn Transport> = Arc::new(Router(primary.clone(), secondary.clone()));

    let prepared = env.dir("prepared");
    let (big, small) = (body(12, 30_000), body(13, 2_000));
    write_prepared(&prepared, &[("data/a.bin", &big), ("b.bin", &small)]);
    let (code, e) = env.json(
        transport,
        &format!(
            "game-files publish {APP} {} --folder {} --mirror",
            os().token(),
            prepared.display()
        ),
    );
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["data"]["files_uploaded"], 2, "{e}");
    assert_eq!(e["data"]["secondary"]["files_uploaded"], 2, "{e}");
    assert_eq!(e["data"]["secondary"]["remote_root"], root(APP), "{e}");

    // Both clouds hold byte-identical manifests and the same payload.
    let dropbox = Backend::Dropbox(primary.clone());
    let drive = Backend::Drive(secondary.clone());
    let path = manifest_path(APP);
    let a = dropbox.remote_file(&path).expect("the primary manifest");
    let b = drive.remote_file(&path).expect("the second cloud manifest");
    assert_eq!(a, b, "the two manifests are byte-identical");
    for cloud in [&dropbox, &drive] {
        assert_eq!(
            cloud.remote_file(&format!("{}/files/data/a.bin", root(APP))),
            Some(big.clone())
        );
        assert_eq!(
            cloud.remote_file(&format!("{}/files/b.bin", root(APP))),
            Some(small.clone())
        );
    }
}
