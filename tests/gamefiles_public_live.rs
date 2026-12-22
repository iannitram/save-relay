//! The two no-sign-in game-file sources against real services (#811): `PublicShare` against a
//! Nextcloud public share the test creates and removes itself, and `LinkSource` against Dropbox
//! shared links the caller supplies. Each records a manifest read through `read_bounded`, a ranged
//! read of the first 16 bytes, a download cut after its first chunk and resumed, and what a
//! removed share or link answers. Ignored by default; the `integration` job's Linux leg in
//! `.github/workflows/check.yml` runs it against its Nextcloud container:
//!
//! ```text
//! SR_WEBDAV_SERVER=http://127.0.0.1:8080 SR_WEBDAV_USER=admin SR_WEBDAV_PASSWORD=<app password> \
//!   cargo test --locked --test gamefiles_public_live -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! The Dropbox test takes `SR_PUBLIC_DROPBOX_MANIFEST_LINK` (a link to a `manifest.json`),
//! `SR_PUBLIC_DROPBOX_FILE_LINK` (a link to one small file that manifest names) and, optionally,
//! `SR_PUBLIC_DROPBOX_REMOVED_LINK` (a removed link). CI sets none of them.
//!
//! With a test's variables unset it prints that it was skipped and checks nothing: a pass then is
//! not evidence of anything. The printed lines hold statuses, `Content-Range`, byte counts and
//! error variant names only, never a link, a token or a host, so they can be pasted on an issue.
#![cfg(feature = "http")]

mod support_gamefiles;

use save_relay::creds::Secret;
use save_relay::dropbox::LinkSource;
use save_relay::gamefiles::engine::{self, Options};
use save_relay::gamefiles::mirror::MirrorSource;
use save_relay::gamefiles::{
    remote_file_path, remote_manifest_path, GameSource, Progress, RangeAnswer, State,
};
use save_relay::http::{Request, Response, Transport, UreqTransport};
use save_relay::remote::{Precondition, Remote};
use save_relay::webdav::{files_url, PublicShare, WebDav};
use save_relay::Error;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use support_gamefiles::{body, folder, host_os, manifest, sha, MemorySource};

const APP: &str = "sr-public-live";

/// What is kept of one request and its answer: no URL, and no header value but `Range`.
#[derive(Clone)]
struct Seen {
    headers: Vec<String>,
    range: Option<String>,
    status: u16,
    html: bool,
}

/// The real transport, keeping a `Seen` for every answered request. Clones share the log.
#[derive(Clone)]
struct Logged {
    real: Arc<UreqTransport>,
    log: Arc<Mutex<Vec<Seen>>>,
}

impl Logged {
    fn new() -> Logged {
        Logged {
            real: Arc::new(UreqTransport::new()),
            log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }

    fn last_status(&self) -> u16 {
        self.log.lock().unwrap().last().expect("a request").status
    }
}

impl Transport for Logged {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        let response = self.real.send(request)?;
        self.log.lock().unwrap().push(Seen {
            headers: request.headers.iter().map(|(n, _)| n.clone()).collect(),
            range: request.header_value("Range").map(str::to_string),
            status: response.status,
            html: response
                .header_value("Content-Type")
                .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/html")),
        });
        Ok(response)
    }
}

/// The lines a test prints, kept so they can be searched for what must not be in them.
#[derive(Default)]
struct Report(Vec<String>);

impl Report {
    fn say(&mut self, line: String) {
        println!("{line}");
        self.0.push(line);
    }

    /// No printed line holds any of `secrets`. The message names neither.
    fn assert_holds_none_of(&self, secrets: &[String]) {
        let clean = self
            .0
            .iter()
            .all(|line| secrets.iter().all(|secret| !line.contains(secret.as_str())));
        assert!(clean, "a printed line holds a link, a token or a host");
    }
}

/// The variant name of `error`, without its text.
fn variant(error: &Error) -> String {
    let text = format!("{error:?}");
    text.split(['(', ' ', '{']).next().unwrap().to_string()
}

/// The value, or a panic that names the step and the error variant only: an error's text from a
/// signed-in client can name the server.
fn must<T>(result: save_relay::Result<T>, step: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{step}: {}", variant(&error)),
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `SAVE_RELAY_HTTP_TRACE` prints each request's path, which holds the share token or link id.
fn refuse_http_trace() {
    assert!(
        var("SAVE_RELAY_HTTP_TRACE").is_none(),
        "unset SAVE_RELAY_HTTP_TRACE: it would print the share token or link id"
    );
}

/// The `Range`s answered with anything but a redirect, in order.
fn answered_ranges(seen: &[Seen]) -> Vec<String> {
    seen.iter()
        .filter(|s| !(300..400).contains(&s.status))
        .filter_map(|s| s.range.clone())
        .collect()
}

fn assert_no_authorization(seen: &[Seen]) {
    assert!(
        seen.iter()
            .flat_map(|s| &s.headers)
            .all(|name| !name.eq_ignore_ascii_case("authorization")),
        "a public source sent Authorization"
    );
}

/// Download the one file `source`'s manifest names, cut after its first chunk, then run again:
/// the second run asks for the missing ranges only and the installed file matches. Returns every
/// request both runs made.
fn cut_and_resume(
    source: &dyn GameSource,
    log: &Logged,
    name: &str,
    (app, rel, size, want_sha): (&str, &str, u64, &str),
    chunk: u64,
) -> Vec<Seen> {
    assert!(size > chunk, "the file must be longer than one chunk");
    let root = folder(name);
    let options = Options {
        chunk,
        retries: 2,
        sleep: Arc::new(|_| {}),
        ..Options::default()
    };
    let run = |stop: &AtomicBool, progress: &mut dyn FnMut(&Progress)| {
        engine::run(
            source,
            app,
            &root.join("game"),
            &root.join("state"),
            &options,
            stop,
            progress,
        )
    };
    let wanted: Vec<String> = (0..size.div_ceil(chunk))
        .map(|i| format!("bytes={}-{}", i * chunk, ((i + 1) * chunk).min(size) - 1))
        .collect();

    log.take();
    let stop = AtomicBool::new(false);
    let first = must(
        run(&stop, &mut |progress| {
            if progress.bytes_done >= chunk {
                stop.store(true, Ordering::SeqCst);
            }
        }),
        "the cut run",
    );
    assert_eq!(first.state, State::Cancelled);
    let mut seen = log.take();
    assert_eq!(answered_ranges(&seen), wanted[..1], "the cut run");

    let second = must(run(&AtomicBool::new(false), &mut |_| {}), "the resumed run");
    assert_eq!(second.state, State::Complete);
    let resumed = log.take();
    assert_eq!(answered_ranges(&resumed), wanted[1..], "the resumed run");
    assert!(
        resumed
            .iter()
            .filter(|s| s.range.is_some() && !(300..400).contains(&s.status))
            .all(|s| s.status == 206),
        "a resumed range was not answered 206"
    );
    seen.extend(resumed);
    assert_eq!(installed_sha(&root.join("game").join(rel)), want_sha);
    seen
}

fn installed_sha(path: &Path) -> String {
    sha(&std::fs::read(path).expect("the installed file"))
}

fn base64(bytes: &[u8]) -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for group in bytes.chunks(3) {
        let mut three = [0u8; 3];
        three[..group.len()].copy_from_slice(group);
        let n = u32::from_be_bytes([0, three[0], three[1], three[2]]);
        for i in 0..4 {
            if i <= group.len() {
                out.push(SET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// One call of the OCS share API with the account's app password; the parsed `ocs.data`.
fn ocs(method: &str, url: &str, user: &str, password: &str, form: &str) -> serde_json::Value {
    let request = Request::new(method, url)
        .header(
            "Authorization",
            &format!("Basic {}", base64(format!("{user}:{password}").as_bytes())),
        )
        .header("OCS-APIRequest", "true")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form.as_bytes().to_vec());
    let response = must(UreqTransport::new().send(&request), "the OCS share call");
    assert_eq!(response.status, 200, "the OCS share call ({method})");
    let value: serde_json::Value =
        serde_json::from_slice(&response.body).expect("an OCS JSON answer");
    value["ocs"]["data"].clone()
}

#[test]
#[ignore = "needs a Nextcloud server: see the file comment"]
fn nextcloud_public_share_reads_ranges_resumes_and_is_removed() {
    refuse_http_trace();
    let (Some(server), Some(user), Some(password)) = (
        var("SR_WEBDAV_SERVER"),
        var("SR_WEBDAV_USER"),
        var("SR_WEBDAV_PASSWORD"),
    ) else {
        eprintln!(
            "SKIPPED: SR_WEBDAV_SERVER, SR_WEBDAV_USER or SR_WEBDAV_PASSWORD is unset; nothing was checked"
        );
        return;
    };
    let server = server.trim_end_matches('/').to_string();
    let dav = WebDav::new(
        &must(files_url(&server, &user), "the files URL"),
        &user,
        Secret::new(&password),
        Arc::new(UreqTransport::new()),
    );
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let top = format!("sr-public-live-{}-{stamp}", std::process::id());
    let content = body(7, 300_000);
    let files = [("big.bin", content.as_slice())];
    let manifest_path = remote_manifest_path(APP, host_os());
    let file_path = remote_file_path(APP, host_os(), "big.bin");
    let manifest_bytes = manifest(APP, &files);

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut dir = top.clone();
        must(dav.mkcol(&dir), "mkcol");
        for part in file_path.rsplit_once('/').unwrap().0.split('/') {
            dir = format!("{dir}/{part}");
            must(dav.mkcol(&dir), "mkcol");
        }
        for (path, bytes) in [(&manifest_path, &manifest_bytes), (&file_path, &content)] {
            must(
                dav.put(&format!("{top}/{path}"), bytes, &Precondition::Any),
                "upload",
            );
        }

        let shares = format!("{server}/ocs/v2.php/apps/files_sharing/api/v1/shares");
        let share = ocs(
            "POST",
            &format!("{shares}?format=json"),
            &user,
            &password,
            &format!("shareType=3&permissions=1&path=/{top}"),
        );
        let token = share["token"].as_str().expect("a share token").to_string();
        let id = match &share["id"] {
            serde_json::Value::String(id) => id.clone(),
            other => other.to_string(),
        };
        let authority = server.split_once("://").map_or(&*server, |(_, rest)| rest);
        let secrets = vec![
            token.clone(),
            authority.split('/').next().unwrap().to_string(),
            password.clone(),
        ];
        let mut report = Report::default();
        let log = Logged::new();
        let source = PublicShare::new(&server, &token, Box::new(log.clone()));

        // 1. The manifest.
        let got = must(source.read_bounded(&manifest_path, 1 << 20), "read_bounded");
        assert_eq!(got, manifest_bytes);
        report.say(format!(
            "Nextcloud 1: manifest read through read_bounded: status {}, {} bytes",
            log.last_status(),
            got.len()
        ));

        // 2. The first 16 bytes.
        let answer = must(source.fetch(&file_path, 0, 16), "the first 16 bytes");
        let range = format!("bytes 0-15/{}", content.len());
        assert_eq!(answer.status, 206);
        assert_eq!(answer.content_range.as_deref(), Some(range.as_str()));
        assert_eq!(answer.body, content[..16]);
        let etag = answer.identity.expect("a strong ETag");
        assert!(etag.starts_with('"'), "the identity is not a strong ETag");
        report.say(format!(
            "Nextcloud 2: ranged read: status {}, Content-Range {range}, strong ETag yes",
            answer.status
        ));
        let mut seen = log.take();

        // 3. Cut after the first chunk, then resumed.
        let resumed = cut_and_resume(
            &source,
            &log,
            "public-live-nc",
            (APP, "big.bin", content.len() as u64, &sha(&content)),
            64 * 1024,
        );
        assert!(
            resumed
                .iter()
                .any(|s| s.headers.iter().any(|name| name == "If-Match")),
            "the resume sent no If-Match"
        );
        report.say(format!(
            "Nextcloud 3: {} bytes cut after one 65536-byte chunk and resumed: {} ranged GETs, only the missing ranges, SHA-256 ok",
            content.len(),
            answered_ranges(&resumed).len()
        ));
        seen.extend(resumed);

        // A stale If-Match is refused.
        let error = source
            .fetch_matching(&file_path, 16, 16, Some("\"not-the-etag\""))
            .expect_err("a stale If-Match was served");
        report.say(format!(
            "Nextcloud 3b: stale If-Match: status {}, {}",
            log.last_status(),
            variant(&error)
        ));
        assert!(
            matches!(error, Error::RemoteRevised(_)),
            "{}",
            variant(&error)
        );

        // 4. The share is removed. What it answers is recorded, not assumed.
        ocs(
            "DELETE",
            &format!("{shares}/{id}?format=json"),
            &user,
            &password,
            "",
        );
        let second_files: [(&str, &[u8]); 1] = [("other.bin", b"second")];
        let second = MemorySource::new(APP, &second_files);
        for (what, result) in [
            (
                "manifest read",
                source.read_bounded(&manifest_path, 1 << 20).map(drop),
            ),
            ("ranged read", source.fetch(&file_path, 0, 16).map(drop)),
        ] {
            let error = result.expect_err("a removed share was served");
            report.say(format!(
                "Nextcloud 4: removed share, {what}: status {}, {}",
                log.last_status(),
                variant(&error)
            ));
            let text = format!("{error} {error:?}");
            assert!(
                secrets.iter().all(|secret| !text.contains(secret.as_str())),
                "the error names the share or the server"
            );
        }
        let mirror = MirrorSource::new(&source, &*second);
        let served = must(mirror.read_bounded(&manifest_path, 1 << 20), "the mirror");
        assert_eq!(served, manifest(APP, &second_files));
        report.say("Nextcloud 4: MirrorSource falls back to the second source: yes".into());
        seen.extend(log.take());

        assert_no_authorization(&seen);
        report.say(format!(
            "Nextcloud: {} requests, none with Authorization",
            seen.len()
        ));
        report.assert_holds_none_of(&secrets);
    }));
    let _ = dav.delete(&top);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// A `LinkSource` with one link, for `path`.
fn one_link(path: &str, link: &str, log: &Logged) -> LinkSource {
    let links = BTreeMap::from([(path.to_string(), link.to_string())]);
    LinkSource::new(links, Arc::new(log.clone()))
}

/// The engine's view of one manifest entry whose bytes come from a shared link: the engine
/// downloads every file a manifest names, and only one has a link here.
struct OneFile {
    manifest: Vec<u8>,
    file: LinkSource,
}

impl GameSource for OneFile {
    fn service(&self) -> &'static str {
        self.file.service()
    }

    fn read_bounded(&self, _path: &str, _max: usize) -> save_relay::Result<Vec<u8>> {
        Ok(self.manifest.clone())
    }

    fn fetch(&self, path: &str, start: u64, len: u64) -> save_relay::Result<RangeAnswer> {
        self.file.fetch(path, start, len)
    }
}

/// The manifest entry the file link points at: the one of its size, and among several of that
/// size the one whose name the link ends in.
fn linked_entry<'a>(
    files: &'a [serde_json::Value],
    size: u64,
    link: &str,
) -> &'a serde_json::Value {
    let of_size: Vec<_> = files
        .iter()
        .filter(|f| f["size"].as_u64() == Some(size))
        .collect();
    if let [only] = of_size[..] {
        return only;
    }
    let name = link.split(['?', '#']).next().unwrap().rsplit('/').next();
    of_size
        .into_iter()
        .find(|f| f["path"].as_str().and_then(|p| p.rsplit('/').next()) == name)
        .expect("no single manifest entry has the linked file's size and name")
}

#[test]
#[ignore = "needs real Dropbox shared links: see the file comment"]
fn dropbox_shared_link_reads_ranges_resumes_and_is_removed() {
    refuse_http_trace();
    let (Some(manifest_link), Some(file_link)) = (
        var("SR_PUBLIC_DROPBOX_MANIFEST_LINK"),
        var("SR_PUBLIC_DROPBOX_FILE_LINK"),
    ) else {
        eprintln!(
            "SKIPPED: SR_PUBLIC_DROPBOX_MANIFEST_LINK or SR_PUBLIC_DROPBOX_FILE_LINK is unset; nothing was checked"
        );
        return;
    };
    let removed_link = var("SR_PUBLIC_DROPBOX_REMOVED_LINK");
    let mut secrets: Vec<String> = ["://", "dropbox.com", "dropboxusercontent.com", "rlkey"]
        .map(String::from)
        .to_vec();
    for link in [
        Some(&manifest_link),
        Some(&file_link),
        removed_link.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        // The whole link, and each long piece of it: an id, a key or a file name.
        secrets.push(link.clone());
        secrets.extend(
            link.split(['/', '?', '&', '='])
                .filter(|piece| piece.len() >= 8 && !piece.ends_with(".com"))
                .map(String::from),
        );
    }
    let mut report = Report::default();
    let log = Logged::new();

    // 1. The manifest.
    let got = must(
        one_link("manifest.json", &manifest_link, &log).read_bounded("manifest.json", 4 << 20),
        "read_bounded",
    );
    report.say(format!(
        "Dropbox 1: manifest read through read_bounded: status {}, {} bytes",
        log.last_status(),
        got.len()
    ));

    // 2. The first 16 bytes.
    let answer = must(
        one_link("file", &file_link, &log).fetch("file", 0, 16),
        "the first 16 bytes",
    );
    let content_range = answer.content_range.unwrap_or_default();
    report.say(format!(
        "Dropbox 2: ranged read: status {}, Content-Range {content_range}",
        answer.status
    ));
    assert_eq!(answer.status, 206);
    let size: u64 = content_range
        .strip_prefix("bytes 0-15/")
        .and_then(|total| total.parse().ok())
        .expect("Content-Range bytes 0-15/<size>");
    let mut seen = log.take();

    // 3. Cut after the first chunk, then resumed.
    let parsed: serde_json::Value = serde_json::from_slice(&got).expect("a JSON manifest");
    let app = parsed["app_id"].as_str().unwrap_or(APP);
    let entry = linked_entry(
        parsed["files"].as_array().expect("a files list"),
        size,
        &file_link,
    );
    let rel = entry["path"].as_str().expect("a path");
    let want_sha = entry["sha256"].as_str().expect("a sha256");
    let source = OneFile {
        manifest: serde_json::json!({"version": 1, "app_id": app, "files": [entry]})
            .to_string()
            .into_bytes(),
        file: one_link(&remote_file_path(app, host_os(), rel), &file_link, &log),
    };
    let chunk = size.div_ceil(4);
    let resumed = cut_and_resume(
        &source,
        &log,
        "public-live-dbx",
        (app, rel, size, want_sha),
        chunk,
    );
    report.say(format!(
        "Dropbox 3: {size} bytes cut after one {chunk}-byte chunk and resumed: {} ranged GETs, only the missing ranges, SHA-256 ok",
        answered_ranges(&resumed).len()
    ));
    seen.extend(resumed);

    // 4. A removed link.
    match &removed_link {
        Some(link) => {
            let error = one_link("removed", link, &log)
                .read_bounded("removed", 4 << 20)
                .expect_err("a removed link was served");
            let answer = log.log.lock().unwrap().last().expect("a request").clone();
            report.say(format!(
                "Dropbox 4: removed link: status {}, HTML page {}, {}",
                answer.status,
                if answer.html { "yes" } else { "no" },
                variant(&error)
            ));
            assert!(matches!(error, Error::NotFound(_)), "{}", variant(&error));
        }
        None => report.say(
            "Dropbox 4: removed link not checked (SR_PUBLIC_DROPBOX_REMOVED_LINK is unset)".into(),
        ),
    }
    seen.extend(log.take());

    assert_no_authorization(&seen);
    report.say(format!(
        "Dropbox: {} requests, none with Authorization",
        seen.len()
    ));
    report.assert_holds_none_of(&secrets);
}
