//! Resume and identity through the no-sign-in public sources (#809): drives `PublicShare` and
//! the Dropbox shared-link `LinkSource` on fake transports that record every request, alone and
//! through the C fallback (`MirrorSource`), and pins what a resume protects and what only the
//! engine's final size and SHA-256 check does. Each test cuts its first run deterministically by
//! cancelling at the first durable checkpoint (no sleeps, no real network) and asserts the exact
//! byte ranges the transport was asked for. Built with the `public-links`
//! feature, like `LinkSource`.

#![cfg(feature = "public-links")]

mod support_gamefiles;

use save_relay::dropbox::LinkSource;
use save_relay::gamefiles::engine::{self, Options};
use save_relay::gamefiles::mirror::MirrorSource;
use save_relay::gamefiles::{GameSource, Progress, State};
use save_relay::http::{Request, Response, Transport};
use save_relay::webdav::PublicShare;
use save_relay::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use support_gamefiles::*;

const APP: &str = "game-one";
const BIG: &str = "big.bin";
const BASE: &str = "https://cloud.test";
const TOKEN: &str = "tok123";
/// The chunk these tests ask for, small so one file spans several ranges.
const CHUNK: u64 = 1000;

/// What the fake public-share transport holds and has seen.
struct ShareState {
    /// Service path -> bytes.
    files: HashMap<String, Vec<u8>>,
    /// Service path -> strong `ETag` (quoted).
    revs: HashMap<String, String>,
    /// Every request, in order.
    log: Vec<Request>,
    /// Answer every request with 403, as a revoked share does.
    forbidden: bool,
}

/// A fake `Transport` for a public share: a whole-file GET (no `Range`) answers 200 with the
/// bytes, a ranged GET answers a 206 with the slice, its strong `ETag` and a `Content-Range`
/// naming the file's current total. Every request is recorded. Clone the handle to keep
/// reading the log while the `PublicShare` owns the transport.
#[derive(Clone)]
struct Share {
    state: Arc<Mutex<ShareState>>,
}

impl Share {
    fn new() -> Share {
        Share {
            state: Arc::new(Mutex::new(ShareState {
                files: HashMap::new(),
                revs: HashMap::new(),
                log: Vec::new(),
                forbidden: false,
            })),
        }
    }
}

impl Transport for Share {
    fn send(&self, request: &Request) -> Result<Response> {
        let mut state = self.state.lock().unwrap();
        state.log.push(request.clone());
        if state.forbidden {
            return Ok(Response::new(403, ""));
        }
        let path = service_path(&request.url);
        let Some(bytes) = state.files.get(&path).cloned() else {
            return Ok(Response::new(404, ""));
        };
        let rev = state
            .revs
            .get(&path)
            .cloned()
            .unwrap_or_else(|| "\"rev-1\"".into());
        match request.header_value("Range") {
            None => Ok(Response::new(200, bytes).header("ETag", &rev)),
            Some(range) => {
                let (start, end) = parse_range(range).expect("a byte range");
                let len = bytes.len() as u64;
                if start >= len {
                    return Ok(
                        Response::new(416, "").header("Content-Range", &format!("bytes */{len}"))
                    );
                }
                let end = end.min(len - 1);
                let body = bytes[start as usize..=end as usize].to_vec();
                Ok(Response::new(206, body)
                    .header("Content-Range", &format!("bytes {start}-{end}/{len}"))
                    .header("ETag", &rev))
            }
        }
    }
}

/// The service path of a request URL (`<base>/public.php/dav/files/<token>/<path>`).
fn service_path(url: &str) -> String {
    let marker = format!("/public.php/dav/files/{TOKEN}/");
    url.split_once(&marker)
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_default()
}

/// `bytes=1000-1999` as `(1000, 1999)`.
fn parse_range(value: &str) -> Option<(u64, u64)> {
    let rest = value.strip_prefix("bytes=")?;
    let (start, end) = rest.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?))
}

/// The remote path of the manifest of the standard layout.
fn manifest_path() -> String {
    format!("game-files/{APP}/{OS}/manifest.json")
}

/// The remote path of one payload file of the standard layout.
fn file_path(rel: &str) -> String {
    format!("game-files/{APP}/{OS}/files/{rel}")
}

/// Put the manifest and a payload's bytes in the share.
fn seed(share: &Share, files: &[(&str, &[u8])]) {
    set_manifest(share, files);
    for (path, bytes) in files {
        set_file(share, path, bytes);
    }
}

fn set_file(share: &Share, rel: &str, bytes: &[u8]) {
    share
        .state
        .lock()
        .unwrap()
        .files
        .insert(file_path(rel), bytes.to_vec());
}

fn set_manifest(share: &Share, files: &[(&str, &[u8])]) {
    share
        .state
        .lock()
        .unwrap()
        .files
        .insert(manifest_path(), manifest(APP, files));
}

fn set_rev(share: &Share, rel: &str, rev: &str) {
    share
        .state
        .lock()
        .unwrap()
        .revs
        .insert(file_path(rel), rev.to_string());
}

/// Every `Range` the share was asked for, in order.
fn ranges(share: &Share) -> Vec<(u64, u64)> {
    share
        .state
        .lock()
        .unwrap()
        .log
        .iter()
        .filter_map(|request| request.header_value("Range").and_then(parse_range))
        .collect()
}

fn any_if_match(share: &Share) -> bool {
    share
        .state
        .lock()
        .unwrap()
        .log
        .iter()
        .any(|request| request.header_value("If-Match").is_some())
}

fn clear_log(share: &Share) {
    share.state.lock().unwrap().log.clear();
}

/// What the fake Dropbox-link transport holds and has seen.
struct LinkState {
    /// File-name token -> bytes (the manifest and the payload).
    files: Vec<(&'static str, Vec<u8>)>,
    /// The content host answers `Unreachable` for a range starting at or past this offset.
    fail_from: Option<u64>,
    /// Every request, in order.
    log: Vec<Request>,
}

/// A fake `Transport` for public Dropbox shared links: the `www.dropbox.com` link answers a 302
/// to a `dropboxusercontent.com` content host, which then answers a whole-file GET with 200 or a
/// ranged GET with a 206 and a `Content-Range` naming the file's current total. The content host
/// can be made to stop answering (`Unreachable`) from a chosen offset on. Every request is
/// recorded; clone the handle to keep reading the log while the `LinkSource` owns the transport.
#[derive(Clone)]
struct Links {
    state: Arc<Mutex<LinkState>>,
}

impl Links {
    fn new(files: &[(&'static str, &[u8])]) -> Arc<Links> {
        Arc::new(Links {
            state: Arc::new(Mutex::new(LinkState {
                files: files
                    .iter()
                    .map(|(name, bytes)| (*name, bytes.to_vec()))
                    .collect(),
                fail_from: None,
                log: Vec::new(),
            })),
        })
    }
}

impl Transport for Links {
    fn send(&self, request: &Request) -> Result<Response> {
        let mut state = self.state.lock().unwrap();
        state.log.push(request.clone());
        let url = request.url.as_str();
        let Some((name, bytes)) = state
            .files
            .iter()
            .find(|(name, _)| url.contains(*name))
            .map(|(name, bytes)| (*name, bytes.clone()))
        else {
            return Ok(Response::new(404, ""));
        };
        // The public link redirects once to the content host that serves the bytes.
        if !url.contains("dropboxusercontent.com") {
            let location = format!("https://uc1.dropboxusercontent.com/cd/0/get/{name}");
            return Ok(Response::new(302, "").header("Location", &location));
        }
        let total = bytes.len() as u64;
        match request.header_value("Range") {
            None => {
                Ok(Response::new(200, bytes).header("Content-Type", "application/octet-stream"))
            }
            Some(range) => {
                let (start, end) = parse_range(range).expect("a byte range");
                if state.fail_from.is_some_and(|from| start >= from) {
                    return Err(Error::Unreachable("the link stopped answering".into()));
                }
                let end = end.min(total - 1);
                let body = bytes[start as usize..=end as usize].to_vec();
                Ok(Response::new(206, body)
                    .header("Content-Range", &format!("bytes {start}-{end}/{total}"))
                    .header("Content-Type", "application/octet-stream"))
            }
        }
    }
}

/// The `LinkSource` link table of the standard layout: one shared link per file path.
fn link_map() -> BTreeMap<String, String> {
    let mut links = BTreeMap::new();
    links.insert(
        manifest_path(),
        "https://www.dropbox.com/scl/fi/zzmanifest.json?rlkey=K1&dl=0".into(),
    );
    links.insert(
        file_path(BIG),
        "https://www.dropbox.com/scl/fi/zzbig.bin?rlkey=K2&dl=0".into(),
    );
    links
}

/// Every `Range` the content host was asked for, in order. The redirect hop repeats the header,
/// so only the content host's own requests are counted: one per chunk.
fn content_ranges(links: &Links) -> Vec<(u64, u64)> {
    links
        .state
        .lock()
        .unwrap()
        .log
        .iter()
        .filter(|request| request.url.contains("dropboxusercontent.com"))
        .filter_map(|request| request.header_value("Range").and_then(parse_range))
        .collect()
}

fn clear_link_log(links: &Links) {
    links.state.lock().unwrap().log.clear();
}

fn options() -> Options {
    Options {
        chunk: CHUNK,
        retries: 0,
        sleep: Arc::new(|_| {}),
        ..Options::default()
    }
}

/// Run to the end (or the first error), no cancellation.
fn run_to_end(source: &dyn GameSource, root: &Path) -> Result<Progress> {
    engine::run(
        source,
        APP,
        &root.join("game"),
        &root.join("state"),
        &options(),
        &AtomicBool::new(false),
        &mut |_| {},
    )
}

/// Run and cancel right after the first chunk is durable, leaving one checkpointed range.
fn run_cut(source: &dyn GameSource, root: &Path) -> Result<Progress> {
    let stop = Arc::new(AtomicBool::new(false));
    let setter = stop.clone();
    engine::run(
        source,
        APP,
        &root.join("game"),
        &root.join("state"),
        &options(),
        &stop,
        &mut move |progress: &Progress| {
            if progress.bytes_done >= CHUNK {
                setter.store(true, Ordering::SeqCst);
            }
        },
    )
}

/// This library's staging under the state folder (`parts/*.part` and their checkpoints).
fn part_files(state: &Path) -> Vec<PathBuf> {
    fs::read_dir(state.join("parts"))
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default()
}

/// The service identity the single partial checkpoint under `parts/` recorded (the engine's
/// session identity for the file in flight), or `None` when there is no checkpoint left.
fn checkpoint_rev(state: &Path) -> Option<String> {
    let json = part_files(state)
        .into_iter()
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))?;
    let value: serde_json::Value = serde_json::from_slice(&fs::read(json).ok()?).ok()?;
    value.get("rev")?.as_str().map(str::to_string)
}

fn assert_file(root: &Path, want: &[u8]) {
    let got = fs::read(root.join("game").join(BIG)).unwrap();
    assert_eq!(
        sha(&got),
        sha(want),
        "the installed bytes hash to the manifest"
    );
    assert_eq!(got, want, "the installed file is the current content");
}

#[test]
fn public_share_resumes_from_the_checkpoint() {
    let content = body(1, 2500);
    let share = Share::new();
    seed(&share, &[(BIG, &content)]);
    let handle = share.clone();
    let source = PublicShare::new(BASE, TOKEN, Box::new(share));
    let root = folder("public-resume");

    let first = run_cut(&source, &root).unwrap();
    assert_eq!(first.state, State::Cancelled);
    assert_eq!(
        ranges(&handle),
        vec![(0, 999)],
        "the first run got the first chunk only"
    );
    assert!(
        !part_files(&root.join("state")).is_empty(),
        "the checkpoint and its part survived the cut"
    );

    clear_log(&handle);
    let second = run_to_end(&source, &root).unwrap();
    assert_eq!(second.state, State::Complete);
    assert_eq!(
        ranges(&handle),
        vec![(1000, 1999), (2000, 2499)],
        "only the ranges after the checkpoint, none before it"
    );
    assert_file(&root, &content);
}

#[test]
fn a_changed_content_range_total_restarts_the_file() {
    let old = body(1, 2500);
    let new = body(2, 3500);
    let share = Share::new();
    seed(&share, &[(BIG, &old)]);
    let handle = share.clone();
    let source = PublicShare::new(BASE, TOKEN, Box::new(share));
    let root = folder("public-total");

    let first = run_cut(&source, &root).unwrap();
    assert_eq!(first.state, State::Cancelled);
    assert_eq!(ranges(&handle), vec![(0, 999)]);

    // Between the runs the file is a different revision with a different total, but the
    // manifest still describes the old content: only the `Content-Range` total differs.
    set_file(&handle, BIG, &new);
    clear_log(&handle);

    // The engine refuses to extend bytes it cannot bind to the manifest's total: the resume is
    // attempted from the checkpoint, then the answer's total (3500) is judged against the
    // manifest's size (2500) and the file is not resumed (`remote_changed`, class `fatal`, so a
    // rerun reads the same answer). Nothing of the old partial is published.
    let second = run_to_end(&source, &root);
    assert!(
        matches!(second, Err(Error::RemoteChanged(_))),
        "a changed total is refused, never resumed: {second:?}"
    );
    assert_eq!(
        ranges(&handle),
        vec![(1000, 1999)],
        "the resume reached the checkpoint before the total was judged"
    );
    assert!(
        !root.join("game").join(BIG).exists(),
        "no mixed file is published"
    );

    // Once the manifest describes the new content, the file is fetched again from the start: the
    // stale partial no longer matches, so it is dropped and the whole file is asked for. A full
    // file is still requested with a `Range` from byte 0 (`bytes=0-...`), never with no `Range`.
    set_manifest(&handle, &[(BIG, &new)]);
    clear_log(&handle);

    let third = run_to_end(&source, &root).unwrap();
    assert_eq!(third.state, State::Complete);
    assert_eq!(
        ranges(&handle),
        vec![(0, 999), (1000, 1999), (2000, 2999), (3000, 3499)],
        "a full restart asks from byte 0, not from the checkpoint"
    );
    assert_file(&root, &new);
}

#[test]
fn a_changed_etag_is_not_seen_through_a_mirror() {
    let content = body(1, 2500);
    // A same-size new revision: same total, different bytes.
    let changed = body(9, 2500);
    let share = Share::new();
    seed(&share, &[(BIG, &content)]);
    let handle = share.clone();
    let primary = PublicShare::new(BASE, TOKEN, Box::new(share));
    let secondary = MemorySource::new(APP, &[(BIG, &content)]);
    let mirror = MirrorSource::new(&primary, secondary.as_ref());
    let root = folder("public-mirror-etag");

    // The mirror gives every answer its own identity, read from the Content-Range total.
    let probe = mirror.fetch(&file_path(BIG), 0, CHUNK).unwrap();
    assert_eq!(probe.identity.as_deref(), Some("mirror:2500"));
    clear_log(&handle);

    let first = run_cut(&mirror, &root).unwrap();
    assert_eq!(first.state, State::Cancelled);
    assert!(!part_files(&root.join("state")).is_empty());

    set_file(&handle, BIG, &changed);
    clear_log(&handle);

    let second = run_to_end(&mirror, &root);
    assert!(
        matches!(second, Err(Error::IntegrityFailed(_))),
        "the final size and SHA-256 check refuses the mixed file: {second:?}"
    );
    assert!(
        !root.join("game").join(BIG).exists(),
        "nothing is published"
    );
    assert!(
        part_files(&root.join("state")).is_empty(),
        "the partial and its checkpoint are dropped"
    );
    assert!(
        !any_if_match(&handle),
        "no If-Match is forwarded through the mirror"
    );

    let asked = ranges(&handle);
    assert_eq!(
        asked.first().copied(),
        Some((1000, 1999)),
        "the same mirror:<total> identity lets the resume continue"
    );
    assert!(
        asked.contains(&(0, 999)),
        "the one retry restarts the file from byte 0"
    );
}

#[test]
fn a_partial_resumes_across_different_pairs_when_the_total_matches() {
    let content = body(1, 2500);
    let share = Share::new();
    seed(&share, &[(BIG, &content)]);
    let handle = share.clone();
    let primary = PublicShare::new(BASE, TOKEN, Box::new(share));
    let secondary = MemorySource::new(APP, &[(BIG, &content)]);
    let pair = MirrorSource::new(&primary, secondary.as_ref());
    assert_eq!(
        pair.service(),
        "mirror",
        "every pair uses the same session key"
    );
    let root = folder("public-pairs");

    let first = run_cut(&pair, &root).unwrap();
    assert_eq!(first.state, State::Cancelled);
    assert_eq!(ranges(&handle), vec![(0, 999)]);

    // A different pair of sources (different raw revisions) serving the same total: the
    // mirror's own identity is `mirror:<total>` for both, so the partial resumes; the final
    // SHA-256 check is the only guard.
    let share = Share::new();
    seed(&share, &[(BIG, &content)]);
    set_rev(&share, BIG, "\"rev-2\"");
    let handle = share.clone();
    let primary = PublicShare::new(BASE, TOKEN, Box::new(share));
    let secondary = MemorySource::new(APP, &[(BIG, &content)]);
    secondary
        .revs
        .lock()
        .unwrap()
        .insert(file_path(BIG), "rev-9".into());
    let other = MirrorSource::new(&primary, secondary.as_ref());
    assert_eq!(other.service(), pair.service());

    let second = run_to_end(&other, &root).unwrap();
    assert_eq!(second.state, State::Complete);
    assert_eq!(
        ranges(&handle),
        vec![(1000, 1999), (2000, 2499)],
        "resumed from the checkpoint made by the first pair"
    );
    assert_file(&root, &content);
}

#[test]
fn a_revoked_share_serves_the_second_source() {
    let content = body(1, 2500);
    let share = Share::new();
    share.state.lock().unwrap().forbidden = true;
    let handle = share.clone();
    let primary = PublicShare::new(BASE, TOKEN, Box::new(share));
    let secondary = MemorySource::new(APP, &[(BIG, &content)]);
    let mirror = MirrorSource::new(&primary, secondary.as_ref());
    let root = folder("public-revoked");

    let result = run_to_end(&mirror, &root).unwrap();
    assert_eq!(result.state, State::Complete);
    assert_file(&root, &content);

    let asked = ranges(&handle);
    assert_eq!(
        asked,
        vec![(0, 999), (1000, 1999), (2000, 2499)],
        "the revoked share is asked exactly once per range, never retried"
    );
    let served: Vec<(u64, u64)> = secondary
        .fetches()
        .into_iter()
        .map(|(_, start, len)| (start, start + len - 1))
        .collect();
    assert_eq!(
        served, asked,
        "the second source answered those same ranges"
    );
}

#[test]
fn link_source_resumes_from_the_checkpoint() {
    let content = body(1, 2500);
    let descriptor = manifest(APP, &[(BIG, &content)]);
    let links = Links::new(&[("manifest.json", &descriptor), ("big.bin", &content)]);
    let handle = links.clone();
    let source = LinkSource::new(link_map(), links);
    let root = folder("link-resume");

    let first = run_cut(&source, &root).unwrap();
    assert_eq!(first.state, State::Cancelled);
    assert_eq!(
        content_ranges(&handle),
        vec![(0, 999)],
        "the first run got the first chunk only"
    );
    assert!(
        !part_files(&root.join("state")).is_empty(),
        "the checkpoint and its part survived the cut"
    );

    clear_link_log(&handle);
    let second = run_to_end(&source, &root).unwrap();
    assert_eq!(second.state, State::Complete);
    assert_eq!(
        content_ranges(&handle),
        vec![(1000, 1999), (2000, 2499)],
        "only the ranges after the checkpoint, none before it"
    );
    assert_file(&root, &content);
}

#[test]
fn fallback_continues_the_same_partial() {
    let content = body(1, 2500);
    let descriptor = manifest(APP, &[(BIG, &content)]);

    // The link serves the manifest and the first chunk, then stops answering past it.
    let links = Links::new(&[("manifest.json", &descriptor), ("big.bin", &content)]);
    links.state.lock().unwrap().fail_from = Some(CHUNK);
    let link_handle = links.clone();
    let primary = LinkSource::new(link_map(), links);

    let share = Share::new();
    seed(&share, &[(BIG, &content)]);
    let handle = share.clone();
    let secondary = PublicShare::new(BASE, TOKEN, Box::new(share));

    let mirror = MirrorSource::new(&primary, &secondary);
    let root = folder("link-public-fallback");

    // The engine's session identity through the mirror is the mirror's own `mirror:<total>`,
    // so the link's missing identity (`None`) can never stop a resume mid-file.
    let probe = mirror.fetch(&file_path(BIG), 0, CHUNK).unwrap();
    assert_eq!(probe.identity.as_deref(), Some("mirror:2500"));

    let first = run_cut(&mirror, &root).unwrap();
    assert_eq!(first.state, State::Cancelled);
    assert_eq!(
        checkpoint_rev(&root.join("state")).as_deref(),
        Some("mirror:2500"),
        "the checkpoint bound the mirror's identity, not the link's"
    );

    clear_log(&handle);
    clear_link_log(&link_handle);
    let second = run_to_end(&mirror, &root).unwrap();
    assert_eq!(second.state, State::Complete);
    assert_eq!(
        ranges(&handle),
        vec![(1000, 1999), (2000, 2499)],
        "the fallback source is asked only for the ranges after the checkpoint"
    );
    assert_eq!(
        content_ranges(&link_handle),
        vec![(1000, 1999), (2000, 2499)],
        "the link source is asked to resume at the partial's length (1000), never from byte 0"
    );
    assert_file(&root, &content);
    assert_eq!(
        checkpoint_rev(&root.join("state")),
        None,
        "the partial and its checkpoint are dropped once the file is published"
    );
}
