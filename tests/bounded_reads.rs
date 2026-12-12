//! K5 (#380): every backend read is bounded, and a save larger than a service's stream
//! threshold goes up in chunks (Dropbox upload session, Google Drive resumable upload) or as
//! one streamed PUT (WebDAV), never held whole. The thresholds and chunks are injected small
//! (a few KiB), so no test needs a 256 MiB file: the proof that memory does not grow with the
//! file is that no request body ever exceeds the threshold while the file is many times it.
//! Synthetic bytes only; files under `$TMPDIR` (`std::env::temp_dir`).

// `Transport`'s seam is an `Arc<dyn Transport>`; `FakeDrive` (and so every wrapper here) is
// used on one thread only.
#![allow(clippy::arc_with_non_send_sync)]

use save_relay::clients::{Client, GOOGLE_DESKTOP};
use save_relay::creds::Secret;
use save_relay::dropbox::Dropbox;
use save_relay::fake::{FakeDrive, FakeDropbox, REFRESH_TOKEN};
use save_relay::gdrive::Drive;
use save_relay::http::{Request, Response, Transport, MAX_ANSWER_BYTES, MAX_REQUEST_BODY};
use save_relay::layout::Layout;
use save_relay::oauth::{TokenSource, DROPBOX, GOOGLE};
use save_relay::remote::{MemoryRemote, Precondition, Remote, MAX_GET_BYTES};
use save_relay::scan::{scan, SaveSet};
use save_relay::transfer::{download_entry, upload_entry};
use save_relay::webdav::WebDav;
use save_relay::{Error, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const GAME: &str = "g";
const ENTRY: &str = "20261205T120000Z-deck";
/// A file over this goes up streamed or chunked.
const THRESHOLD: u64 = 8 * 1024;
/// The bytes per chunked request.
const CHUNK: usize = 4 * 1024;
/// The big save: many times the threshold.
const BIG: usize = 200 * 1024;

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
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp(name: &str) -> TempDir {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "save-relay-k5-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// Synthetic bytes: `len` of them, counting up.
fn data(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8 ^ seed).collect()
}

fn layout() -> Layout {
    Layout::new("save-relay").unwrap()
}

/// A saves folder with one big save and one small one.
fn saves(name: &str) -> (TempDir, SaveSet) {
    let dir = temp(name);
    fs::write(dir.join("big.sav"), data(BIG, 0)).unwrap();
    fs::create_dir_all(dir.join("slots")).unwrap();
    fs::write(dir.join("slots").join("small.sav"), b"small").unwrap();
    let set = scan(&dir, &["**".to_string()], &[]).unwrap();
    assert_eq!(set.files.len(), 2);
    (dir, set)
}

/// Upload `set` from `src`, download it into a fresh folder, and check every byte.
fn round_trip(remote: &dyn Remote, src: &Path, set: &SaveSet, name: &str) {
    upload_entry(remote, &layout(), GAME, ENTRY, src, set).unwrap();
    let dest = temp(name);
    download_entry(
        remote,
        &layout(),
        GAME,
        ENTRY,
        set,
        &dest,
        &SaveSet::default(),
    )
    .unwrap();
    assert_eq!(fs::read(dest.join("big.sav")).unwrap(), data(BIG, 0));
    assert_eq!(
        fs::read(dest.join("slots").join("small.sav")).unwrap(),
        b"small"
    );
}

fn is_token(url: &str) -> bool {
    url.contains("oauth2")
}

/// What a transport saw: the largest request body, any request (other than the sign-in's
/// token endpoint) sent with no response bound, and the URLs.
#[derive(Default)]
struct Seen {
    max_body: usize,
    unbounded: Vec<String>,
    urls: Vec<String>,
}

impl Seen {
    fn note(&mut self, request: &Request) {
        self.max_body = self.max_body.max(request.body.len());
        if !is_token(&request.url) && request.max_response_bytes.is_none() {
            self.unbounded
                .push(format!("{} {}", request.method, request.url));
        }
        self.urls.push(request.url.clone());
    }
}

/// Wraps a fake service and records every request.
struct Watch {
    inner: Arc<dyn Transport>,
    seen: Mutex<Seen>,
}

impl Watch {
    fn new(inner: Arc<dyn Transport>) -> Arc<Watch> {
        Arc::new(Watch {
            inner,
            seen: Mutex::new(Seen::default()),
        })
    }
}

impl Transport for Watch {
    fn send(&self, request: &Request) -> Result<Response> {
        self.seen.lock().unwrap().note(request);
        self.inner.send(request)
    }

    fn send_to(&self, request: &Request, sink: &mut dyn Write, max: u64) -> Result<Response> {
        self.seen.lock().unwrap().note(request);
        self.inner.send_to(request, sink, max)
    }

    fn send_streaming(&self, _: &Request, _: &mut dyn Read, _: u64) -> Result<Response> {
        panic!("this service sends chunks, never one streamed body");
    }
}

fn dropbox_tokens(transport: Arc<dyn Transport>) -> TokenSource {
    TokenSource::new(
        &DROPBOX,
        Client {
            id: "test",
            secret: None,
        },
        Secret::new(REFRESH_TOKEN),
        transport,
        || 1000,
    )
}

fn dropbox() -> (Dropbox, Arc<FakeDropbox>, Arc<Watch>) {
    let fake = Arc::new(FakeDropbox::new());
    let watch = Watch::new(fake.clone());
    let backend = Dropbox::with_sleep(dropbox_tokens(watch.clone()), watch.clone(), |_| {})
        .with_streaming(THRESHOLD, CHUNK);
    (backend, fake, watch)
}

fn clock() -> u64 {
    1793476260
}

fn drive() -> (Drive, Arc<FakeDrive>, Arc<Watch>) {
    let fake = Arc::new(FakeDrive::new());
    let watch = Watch::new(fake.clone());
    let tokens = TokenSource::new(
        &GOOGLE,
        GOOGLE_DESKTOP,
        Secret::new(REFRESH_TOKEN),
        watch.clone(),
        clock,
    );
    let backend = Drive::new(tokens, watch.clone(), clock)
        .with_wait(Arc::new(|_| panic!("unexpected retry")))
        .with_streaming(THRESHOLD, CHUNK);
    (backend, fake, watch)
}

#[test]
fn dropbox_sends_a_big_save_through_an_upload_session_in_bounded_chunks() {
    let (src, set) = saves("dropbox");
    let (backend, fake, watch) = dropbox();
    round_trip(&backend, &src, &set, "dropbox-out");
    let seen = watch.seen.lock().unwrap();
    // The big save went up through a session, a chunk at a time.
    let appends = fake
        .requests()
        .iter()
        .filter(|line| line.ends_with("/files/upload_session/append_v2"))
        .count();
    assert_eq!(appends, BIG / CHUNK - 1, "{:?}", fake.requests());
    // Memory does not grow with the file: no request carried more than the threshold.
    assert!(
        seen.max_body <= THRESHOLD as usize,
        "a {}-byte request body for a {BIG}-byte save",
        seen.max_body
    );
    assert!(seen.unbounded.is_empty(), "unbounded: {:?}", seen.unbounded);
}

#[test]
fn drive_sends_a_big_save_as_a_resumable_upload_in_bounded_chunks() {
    let (src, set) = saves("drive");
    let (backend, _fake, watch) = drive();
    round_trip(&backend, &src, &set, "drive-out");
    let seen = watch.seen.lock().unwrap();
    let opened = seen
        .urls
        .iter()
        .filter(|url| url.contains("uploadType=resumable") && !url.contains("upload_id="))
        .count();
    let chunks = seen
        .urls
        .iter()
        .filter(|url| url.contains("upload_id="))
        .count();
    assert_eq!((opened, chunks), (1, BIG / CHUNK), "{:?}", seen.urls);
    assert!(
        seen.max_body <= THRESHOLD as usize,
        "a {}-byte request body for a {BIG}-byte save",
        seen.max_body
    );
    assert!(seen.unbounded.is_empty(), "unbounded: {:?}", seen.unbounded);
}

#[test]
fn drive_resumable_upload_replaces_an_existing_file_and_guards_absent() {
    let (backend, _fake, _watch) = drive();
    backend.mkcol("dir").unwrap();
    let first = data(3 * CHUNK + 17, 1);
    let second = data(5 * CHUNK + 3, 2);
    let put = |bytes: &[u8], pre: &Precondition| {
        backend.put_file(
            "dir/f.bin",
            &mut Cursor::new(bytes.to_vec()),
            bytes.len() as u64,
            pre,
        )
    };
    put(&first, &Precondition::Absent).unwrap();
    assert_eq!(backend.get("dir/f.bin").unwrap().0, first);
    assert_eq!(put(&second, &Precondition::Absent), Err(Error::Changed));
    put(&second, &Precondition::Any).unwrap();
    assert_eq!(backend.get("dir/f.bin").unwrap().0, second);
    assert_eq!(backend.list("dir").unwrap().len(), 1);
}

#[test]
fn dropbox_streamed_put_keeps_the_put_contract() {
    let (backend, _fake, _watch) = dropbox();
    let bytes = data(3 * CHUNK + 5, 3);
    let other = data(3 * CHUNK + 5, 4);
    let put = |path: &str, bytes: &[u8], pre: &Precondition| {
        backend.put_file(
            path,
            &mut Cursor::new(bytes.to_vec()),
            bytes.len() as u64,
            pre,
        )
    };
    assert_eq!(
        put("missing/f.bin", &bytes, &Precondition::Any),
        Err(Error::NotFound("missing".into()))
    );
    backend.mkcol("dir").unwrap();
    let rev = put("dir/f.bin", &bytes, &Precondition::Absent).unwrap();
    // As `put`: the same bytes again are our own write; other bytes are refused.
    assert_eq!(
        put("dir/f.bin", &bytes, &Precondition::Absent),
        Ok(rev.clone())
    );
    assert_eq!(
        put("dir/f.bin", &other, &Precondition::Absent),
        Err(Error::Changed)
    );
    let mut out = Vec::new();
    assert_eq!(
        backend
            .get_to("dir/f.bin", &mut out, bytes.len() as u64)
            .unwrap(),
        rev
    );
    assert_eq!(out, bytes);
}

/// A WebDAV server in memory: PUT (whole or streamed), GET, MKCOL, MOVE. A streamed PUT is
/// read through a fixed buffer; the largest single read and every buffered body are recorded.
#[derive(Default)]
struct Dav {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    seen: Mutex<Seen>,
    streamed: Mutex<Vec<u64>>,
    largest_read: Mutex<usize>,
}

impl Dav {
    fn put(&self, url: &str, bytes: Vec<u8>) -> Response {
        let mut files = self.files.lock().unwrap();
        let etag = format!("\"{}\"", files.len() + 1);
        files.insert(url.to_string(), bytes);
        Response::new(201, "").header("ETag", &etag)
    }
}

impl Transport for Dav {
    fn send(&self, request: &Request) -> Result<Response> {
        self.seen.lock().unwrap().note(request);
        let response = match request.method.as_str() {
            "PUT" => self.put(&request.url, request.body.clone()),
            "MKCOL" => Response::new(201, ""),
            "GET" => match self.files.lock().unwrap().get(&request.url) {
                Some(bytes) => Response::new(200, bytes.clone()).header("ETag", "\"g\""),
                None => Response::new(404, ""),
            },
            "MOVE" => {
                let to = request.header_value("Destination").unwrap().to_string();
                let mut files = self.files.lock().unwrap();
                let from = format!("{}/", request.url);
                let moved: Vec<String> = files
                    .keys()
                    .filter(|key| key.starts_with(&from))
                    .cloned()
                    .collect();
                for key in moved {
                    let bytes = files.remove(&key).unwrap();
                    files.insert(format!("{to}/{}", &key[from.len()..]), bytes);
                }
                Response::new(201, "")
            }
            other => panic!("unexpected {other}"),
        };
        // Bounded as UreqTransport bounds it.
        if let Some(limit) = request.max_response_bytes {
            if response.body.len() > limit {
                return Err(Error::Server(format!(
                    "HTTP response body exceeds the {limit}-byte limit"
                )));
            }
        }
        Ok(response)
    }

    fn send_streaming(&self, request: &Request, body: &mut dyn Read, len: u64) -> Result<Response> {
        assert_eq!(request.method, "PUT");
        assert!(request.body.is_empty(), "a streamed PUT carries no body");
        self.seen.lock().unwrap().note(request);
        self.streamed.lock().unwrap().push(len);
        let mut stored = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let n = body.read(&mut buffer).unwrap();
            if n == 0 {
                break;
            }
            let mut largest = self.largest_read.lock().unwrap();
            *largest = (*largest).max(n);
            stored.extend_from_slice(&buffer[..n]);
        }
        assert_eq!(stored.len() as u64, len);
        Ok(self.put(&request.url, stored))
    }
}

fn webdav(dav: &Arc<Dav>) -> WebDav {
    WebDav::new(
        "https://cloud.test/remote.php/dav/files/me/",
        "me",
        Secret::new("app-password"),
        dav.clone(),
    )
    .with_stream_threshold(THRESHOLD)
}

#[test]
fn webdav_streams_a_big_save_in_one_put_and_downloads_it_to_disk() {
    let (src, set) = saves("webdav");
    let dav = Arc::new(Dav::default());
    round_trip(&webdav(&dav), &src, &set, "webdav-out");
    assert_eq!(*dav.streamed.lock().unwrap(), vec![BIG as u64]);
    assert!(*dav.largest_read.lock().unwrap() <= 1024);
    let seen = dav.seen.lock().unwrap();
    assert!(
        seen.max_body <= THRESHOLD as usize,
        "a {}-byte request body for a {BIG}-byte save",
        seen.max_body
    );
    assert!(seen.unbounded.is_empty(), "unbounded: {:?}", seen.unbounded);
}

#[test]
fn a_save_the_game_rewrites_during_a_streamed_upload_is_refused() {
    let (src, set) = saves("rewritten");
    // Same size, other bytes: only the hash taken while streaming can tell.
    fs::write(src.join("big.sav"), data(BIG, 9)).unwrap();
    let (backend, fake, _watch) = dropbox();
    let err = upload_entry(&backend, &layout(), GAME, ENTRY, &src, &set).unwrap_err();
    assert_eq!(err, Error::Io("big.sav changed while uploading".into()));
    assert!(fake.file_paths().is_empty(), "{:?}", fake.file_paths());
}

/// Answers every request but the sign-in's as though its body were longer than the bound
/// the request set, as `UreqTransport` does; a request with no bound fails the test.
struct Oversized {
    inner: Arc<dyn Transport>,
}

impl Transport for Oversized {
    fn send(&self, request: &Request) -> Result<Response> {
        if is_token(&request.url) {
            return self.inner.send(request);
        }
        let limit = request
            .max_response_bytes
            .unwrap_or_else(|| panic!("unbounded: {} {}", request.method, request.url));
        Err(Error::Server(format!(
            "HTTP response body exceeds the {limit}-byte limit"
        )))
    }
}

fn too_large<T: std::fmt::Debug>(result: Result<T>) {
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
}

#[test]
fn an_answer_past_its_bound_is_too_large_on_every_service() {
    let fake = Arc::new(FakeDropbox::new());
    let over: Arc<dyn Transport> = Arc::new(Oversized { inner: fake });
    let dropbox = Dropbox::with_sleep(dropbox_tokens(over.clone()), over, |_| {});

    let fake = Arc::new(FakeDrive::new());
    let over: Arc<dyn Transport> = Arc::new(Oversized { inner: fake });
    let tokens = TokenSource::new(
        &GOOGLE,
        GOOGLE_DESKTOP,
        Secret::new(REFRESH_TOKEN),
        over.clone(),
        clock,
    );
    let drive = Drive::new(tokens, over, clock);

    let over: Arc<dyn Transport> = Arc::new(Oversized {
        inner: Arc::new(NoSignIn),
    });
    let webdav = WebDav::new(
        "https://cloud.test/remote.php/dav/files/me/",
        "me",
        Secret::new("app-password"),
        over,
    );

    for remote in [&dropbox as &dyn Remote, &drive, &webdav] {
        too_large(remote.list("save-relay"));
        too_large(remote.get("save-relay/g/state.json"));
        too_large(remote.get_to("save-relay/g/big.sav", &mut Vec::new(), 10));
    }
}

/// The WebDAV case has no sign-in to pass through.
struct NoSignIn;

impl Transport for NoSignIn {
    fn send(&self, request: &Request) -> Result<Response> {
        panic!("not expected: {}", request.url);
    }
}

#[test]
fn the_bounds_are_the_documented_ones() {
    assert_eq!(MAX_ANSWER_BYTES, 16 * 1024 * 1024);
    assert_eq!(MAX_GET_BYTES, 64 * 1024 * 1024);
    // A whole-file `get` is bounded below what a request may send, and an answer below that.
    const { assert!(MAX_ANSWER_BYTES < MAX_GET_BYTES && MAX_GET_BYTES < MAX_REQUEST_BODY) };
}

#[test]
fn a_download_longer_than_its_recorded_size_is_refused_and_leaves_no_part_file() {
    let (src, set) = saves("longer");
    let remote = MemoryRemote::new();
    upload_entry(&remote, &layout(), GAME, ENTRY, &src, &set).unwrap();
    let path = format!("save-relay/{GAME}/history/{ENTRY}/big.sav");
    let mut longer = data(BIG, 0);
    longer.extend_from_slice(b"and more");
    remote.put(&path, &longer, &Precondition::Any).unwrap();
    let dest = temp("longer-out");
    let err = download_entry(
        &remote,
        &layout(),
        GAME,
        ENTRY,
        &set,
        &dest,
        &SaveSet::default(),
    )
    .unwrap_err();
    assert_eq!(err, Error::Server("hash mismatch: big.sav".into()));
    let left: Vec<_> = fs::read_dir(&dest).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn remote_get_to_refuses_more_than_its_bound() {
    let remote = MemoryRemote::new();
    remote.put("f", b"12345", &Precondition::Any).unwrap();
    let mut out = Vec::new();
    too_large(remote.get_to("f", &mut out, 4));
    assert!(remote.get_to("f", &mut out, 5).is_ok());
    assert_eq!(out, b"12345");
}

/// A transport with only `send`, like an app's through the C interface.
#[derive(Default)]
struct Plain {
    sent: Mutex<Vec<Request>>,
    answer: Mutex<Option<Response>>,
}

impl Transport for Plain {
    fn send(&self, request: &Request) -> Result<Response> {
        self.sent.lock().unwrap().push(request.clone());
        Ok(self.answer.lock().unwrap().clone().unwrap())
    }
}

/// A reader that must never be read (supports `Seek` so `Remote::put_file` can test it too).
struct Untouched;

impl Read for Untouched {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        panic!("read")
    }
}

impl std::io::Seek for Untouched {
    fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
        Ok(0)
    }
}

#[test]
fn webdav_put_file_on_non_streaming_transport_preserves_request_body_too_large() {
    let plain = Arc::new(Plain::default());
    let dav = WebDav::new(
        "https://cloud.test/remote.php/dav/files/me/",
        "me",
        Secret::new("app-password"),
        plain.clone(),
    )
    .with_stream_threshold(THRESHOLD);
    let err = dav
        .put_file(
            "save-relay/g/big.sav",
            &mut Untouched,
            MAX_REQUEST_BODY as u64 + 1,
            &Precondition::Any,
        )
        .unwrap_err();
    match err {
        Error::TooLarge(message) => {
            assert!(
                message.contains("request body") && message.contains(&MAX_REQUEST_BODY.to_string()),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected TooLarge, got {other:?}"),
    }
    assert!(plain.sent.lock().unwrap().is_empty());
}

#[test]
fn drive_resumable_upload_resumes_partial_chunk_without_rereading_modified_bytes() {
    struct PartialDrive {
        inner: Arc<FakeDrive>,
        cut_once: Mutex<Option<PathBuf>>,
    }
    impl Transport for PartialDrive {
        fn send(&self, request: &Request) -> Result<Response> {
            if request.method == "PUT" && request.url.contains("upload_id=") {
                if let Some(path) = self.cut_once.lock().unwrap().take() {
                    // Simulate Drive committing only half of the first chunk, while the game
                    // rewrites the unacknowledged second half on disk before the next PUT.
                    let mut shorter = request.clone();
                    shorter.body.truncate(CHUNK / 2);
                    let response = self.inner.send(&shorter)?;
                    let mut modified = fs::read(&path).unwrap();
                    for byte in &mut modified[CHUNK / 2..CHUNK] {
                        *byte ^= 0xFF;
                    }
                    fs::write(&path, modified).unwrap();
                    return Ok(response);
                }
            }
            self.inner.send(request)
        }
    }

    let (src, set) = saves("drive-partial");
    let fake = Arc::new(FakeDrive::new());
    let transport: Arc<dyn Transport> = Arc::new(PartialDrive {
        inner: fake.clone(),
        cut_once: Mutex::new(Some(src.join("big.sav"))),
    });
    let tokens = TokenSource::new(
        &GOOGLE,
        GOOGLE_DESKTOP,
        Secret::new(REFRESH_TOKEN),
        transport.clone(),
        clock,
    );
    let backend = Drive::new(tokens, transport, clock)
        .with_wait(Arc::new(|_| panic!("unexpected retry")))
        .with_streaming(THRESHOLD, CHUNK);

    upload_entry(&backend, &layout(), GAME, ENTRY, &src, &set).unwrap();
    let dest = temp("drive-partial-out");
    download_entry(
        &backend,
        &layout(),
        GAME,
        ENTRY,
        &set,
        &dest,
        &SaveSet::default(),
    )
    .unwrap();
    // The uploaded bytes must be the original scanned bytes, never the mid-upload mutation.
    assert_eq!(fs::read(dest.join("big.sav")).unwrap(), data(BIG, 0));
}

#[test]
fn drive_resumable_upload_rejects_bad_308_ranges() {
    struct BadRangeDrive {
        inner: Arc<FakeDrive>,
        puts: Mutex<usize>,
        reply_range: String,
        on_put: usize,
    }
    impl Transport for BadRangeDrive {
        fn send(&self, request: &Request) -> Result<Response> {
            if request.method == "PUT" && request.url.contains("upload_id=") {
                let mut puts = self.puts.lock().unwrap();
                *puts += 1;
                if *puts == self.on_put {
                    return Ok(Response::new(308, "").header("Range", &self.reply_range));
                }
            }
            self.inner.send(request)
        }
    }

    let bytes = data(3 * CHUNK, 7);
    for (on_put, reply_range) in [
        // Claims bytes beyond what was sent (skipping unsent bytes).
        (1, format!("bytes=0-{}", 2 * CHUNK - 1)),
        // Moves backwards below the previously confirmed offset.
        (2, "bytes=0-0".to_string()),
    ] {
        let fake = Arc::new(FakeDrive::new());
        let transport: Arc<dyn Transport> = Arc::new(BadRangeDrive {
            inner: fake,
            puts: Mutex::new(0),
            reply_range,
            on_put,
        });
        let tokens = TokenSource::new(
            &GOOGLE,
            GOOGLE_DESKTOP,
            Secret::new(REFRESH_TOKEN),
            transport.clone(),
            clock,
        );
        let backend = Drive::new(tokens, transport, clock)
            .with_wait(Arc::new(|_| panic!("unexpected retry")))
            .with_streaming(THRESHOLD, CHUNK);
        backend.mkcol("dir").unwrap();
        let err = backend
            .put_file(
                "dir/f.bin",
                &mut Cursor::new(bytes.clone()),
                bytes.len() as u64,
                &Precondition::Any,
            )
            .unwrap_err();
        assert!(
            matches!(err, Error::Server(ref msg) if msg.contains("bad upload range")),
            "expected bad upload range for put #{on_put}, got {err:?}"
        );
    }
}

#[test]
fn a_transport_that_cannot_stream_refuses_a_body_over_its_limit_before_reading_it() {
    let plain = Plain::default();
    let request = Request::new("PUT", "https://cloud.test/f");
    let result = plain.send_streaming(&request, &mut Untouched, MAX_REQUEST_BODY as u64 + 1);
    too_large(result);
    assert!(plain.sent.lock().unwrap().is_empty());
    // Within the limit it buffers and sends.
    *plain.answer.lock().unwrap() = Some(Response::new(201, ""));
    plain
        .send_streaming(&request, &mut &b"bytes"[..], 5)
        .unwrap();
    assert_eq!(plain.sent.lock().unwrap()[0].body, b"bytes");
}

#[test]
fn a_transport_that_cannot_stream_still_bounds_send_to() {
    let plain = Plain::default();
    let request = Request::new("GET", "https://cloud.test/f");
    *plain.answer.lock().unwrap() = Some(Response::new(200, "123456"));
    let mut out = Vec::new();
    too_large(plain.send_to(&request, &mut out, 5));
    let answer = plain.send_to(&request, &mut out, 6).unwrap();
    assert!(answer.body.is_empty());
    assert_eq!(out, b"123456");
    // The bound sent leaves room for an error body; an error answer keeps its body.
    assert_eq!(
        plain.sent.lock().unwrap()[0].max_response_bytes,
        Some(save_relay::http::ERROR_BODY_BYTES)
    );
    *plain.answer.lock().unwrap() = Some(Response::new(404, "gone"));
    let mut out = Vec::new();
    let answer = plain.send_to(&request, &mut out, 0).unwrap();
    assert_eq!(
        (answer.status, answer.text(), out.len()),
        (404, "gone".into(), 0)
    );
}

#[cfg(feature = "http")]
mod ureq_transport {
    use super::*;
    use save_relay::http::UreqTransport;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;

    /// What `serve_once` received: the request's head lines and its body.
    type Received = thread::JoinHandle<(Vec<String>, Vec<u8>)>;

    /// Serve one request: return its head (lines) and body (by Content-Length), and answer
    /// `status` with `body`.
    fn serve_once(status: u16, body: Vec<u8>) -> (String, Received) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end().to_string();
                if line.is_empty() {
                    break;
                }
                head.push(line);
            }
            let length = head
                .iter()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut received = vec![0; length];
            reader.read_exact(&mut received).unwrap();
            // The client may stop reading early (a refused answer): ignore a broken pipe.
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
            let _ = stream.flush();
            (head, received)
        });
        (format!("http://{address}"), handle)
    }

    #[test]
    fn send_streaming_sends_a_sized_body_not_chunked() {
        let (base, server) = serve_once(201, b"made".to_vec());
        let bytes = data(3 * 64 * 1024 + 7, 4);
        let answer = UreqTransport::new()
            .send_streaming(
                &Request::new("PUT", &format!("{base}/f")),
                &mut &bytes[..],
                bytes.len() as u64,
            )
            .unwrap();
        assert_eq!((answer.status, answer.text()), (201, "made".to_string()));
        let (head, received) = server.join().unwrap();
        assert!(
            head.iter()
                .any(|line| line.eq_ignore_ascii_case(&format!("content-length: {}", bytes.len()))),
            "{head:?}"
        );
        assert!(
            !head
                .iter()
                .any(|line| line.to_ascii_lowercase().starts_with("transfer-encoding")),
            "{head:?}"
        );
        assert_eq!(received, bytes);
    }

    #[test]
    fn send_to_streams_a_success_and_refuses_one_past_its_bound() {
        let bytes = data(100_000, 5);
        let (base, server) = serve_once(200, bytes.clone());
        let mut out = Vec::new();
        let answer = UreqTransport::new()
            .send_to(
                &Request::new("GET", &format!("{base}/f")),
                &mut out,
                bytes.len() as u64,
            )
            .unwrap();
        server.join().unwrap();
        assert!(answer.body.is_empty());
        assert_eq!(out, bytes);

        let (base, server) = serve_once(200, bytes.clone());
        let mut out = Vec::new();
        too_large(UreqTransport::new().send_to(
            &Request::new("GET", &format!("{base}/f")),
            &mut out,
            1000,
        ));
        server.join().unwrap();
        assert!(out.len() <= 1000);

        let (base, server) = serve_once(404, b"not here".to_vec());
        let mut out = Vec::new();
        let answer = UreqTransport::new()
            .send_to(&Request::new("GET", &format!("{base}/f")), &mut out, 0)
            .unwrap();
        server.join().unwrap();
        assert_eq!(
            (answer.status, answer.text()),
            (404, "not here".to_string())
        );
        assert!(out.is_empty());
    }

    #[test]
    fn send_streaming_reports_a_shrunk_file_as_io_not_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
        });
        let err = UreqTransport::new()
            .send_streaming(
                &Request::new("PUT", &format!("http://{address}/f")),
                &mut &b"short"[..],
                1024 * 1024,
            )
            .unwrap_err();
        server.join().unwrap();
        assert!(
            matches!(err, Error::Io(ref msg) if msg.contains("got shorter")),
            "expected Io(\"..got shorter..\"), got {err:?}"
        );
    }
}
