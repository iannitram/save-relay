//! The publisher's Nextcloud upload (#385, part of #328) against an in-memory server that speaks
//! chunked upload v2 (or, switched off, plain WebDAV only): a multi-chunk upload, an interrupted
//! one that resumes and sends only the missing chunks, a wrong-size chunk sent again, the
//! one-`PUT` fallback and its size limit, the destination guards, a full account, and a
//! read-back that does not match. Synthetic bytes only; no game data.

use save_relay::creds::Secret;
use save_relay::http::{Request, Response, Transport};
use save_relay::remote::{Precondition, Remote};
use save_relay::webdav::{Uploaded, WebDav, MIN_CHUNK};
use save_relay::{Error, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};

const FILES: &str = "https://cloud.test/remote.php/dav/files/alex/";
const UPLOADS: &str = "https://cloud.test/remote.php/dav/uploads/alex/";
const CHUNK: u64 = MIN_CHUNK;

#[derive(Default)]
struct State {
    /// Files-root path -> (bytes, etag number).
    files: HashMap<String, (Vec<u8>, u32)>,
    /// Upload folder name -> chunk number -> bytes.
    uploads: HashMap<String, BTreeMap<u64, Vec<u8>>>,
    /// (method, url) of every request.
    log: Vec<(String, String)>,
    /// Fail the chunk PUTs after this many more succeed (an interrupted connection).
    chunk_puts_left: Option<usize>,
    /// Answer chunk PUTs with 507.
    full: bool,
    /// Flip one byte of the assembled file (a server that stores other bytes).
    corrupt: bool,
    next_etag: u32,
}

/// A Nextcloud with chunked upload v2, or with `chunking` off a plain WebDAV server whose
/// `uploads` folder does not exist (404), as `rclone serve webdav` answers.
struct Fake {
    chunking: bool,
    state: Mutex<State>,
}

impl Fake {
    fn new(chunking: bool) -> Arc<Fake> {
        Arc::new(Fake {
            chunking,
            state: Mutex::new(State::default()),
        })
    }

    fn log(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().log.clone()
    }

    fn count(&self, method: &str, under: &str) -> usize {
        self.log()
            .iter()
            .filter(|(m, url)| m == method && url.starts_with(under))
            .count()
    }

    fn file(&self, path: &str) -> Option<Vec<u8>> {
        self.state
            .lock()
            .unwrap()
            .files
            .get(path)
            .map(|(bytes, _)| bytes.clone())
    }

    fn put_file(&self, path: &str, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap();
        state.next_etag += 1;
        let etag = state.next_etag;
        state.files.insert(path.into(), (bytes.to_vec(), etag));
    }

    fn handle(&self, request: &Request, body: Vec<u8>) -> Result<Response> {
        let mut state = self.state.lock().unwrap();
        state
            .log
            .push((request.method.clone(), request.url.clone()));
        if let Some(rest) = request.url.strip_prefix(UPLOADS) {
            if !self.chunking {
                return Ok(Response::new(404, ""));
            }
            return Self::upload(&mut state, request, rest, body);
        }
        let path = request
            .url
            .strip_prefix(FILES)
            .expect("a files URL")
            .to_string();
        match request.method.as_str() {
            "PROPFIND" => Ok(Self::listing(
                &format!("/remote.php/dav/files/alex/{path}"),
                state
                    .files
                    .iter()
                    .filter(|(name, _)| parent(name) == path)
                    .map(|(name, (bytes, etag))| {
                        (leaf(name).to_string(), bytes.len() as u64, *etag)
                    })
                    .collect(),
            )),
            "GET" => Ok(match state.files.get(&path) {
                Some((bytes, etag)) => {
                    Response::new(200, bytes.clone()).header("ETag", &format!("\"e{etag}\""))
                }
                None => Response::new(404, ""),
            }),
            "PUT" => {
                if request.header_value("If-None-Match") == Some("*")
                    && state.files.contains_key(&path)
                {
                    return Ok(Response::new(412, ""));
                }
                state.next_etag += 1;
                let etag = state.next_etag;
                state.files.insert(path, (body, etag));
                Ok(Response::new(201, "").header("ETag", &format!("\"e{etag}\"")))
            }
            other => panic!("unexpected {other} on the files root"),
        }
    }

    fn upload(state: &mut State, request: &Request, rest: &str, body: Vec<u8>) -> Result<Response> {
        let (folder, item) = rest.split_once('/').unwrap_or((rest, ""));
        let folder = folder.to_string();
        match (request.method.as_str(), item) {
            ("MKCOL", "") => {
                assert!(request.header_value("Destination").is_some());
                assert!(
                    request.header_value("OC-Total-Length").is_some(),
                    "MKCOL carries the final size (#446)"
                );
                if state.uploads.contains_key(&folder) {
                    return Ok(Response::new(405, ""));
                }
                state.uploads.insert(folder, BTreeMap::new());
                Ok(Response::new(201, ""))
            }
            ("PROPFIND", "") => match state.uploads.get(&folder) {
                Some(chunks) => Ok(Self::listing(
                    &format!("/remote.php/dav/uploads/alex/{folder}"),
                    chunks
                        .iter()
                        .map(|(n, bytes)| (format!("{n:05}"), bytes.len() as u64, 0))
                        .collect(),
                )),
                None => Ok(Response::new(404, "")),
            },
            ("PUT", name) => {
                assert!(request.header_value("Destination").is_some());
                assert!(request.header_value("OC-Total-Length").is_some());
                if state.full {
                    return Ok(Response::new(507, ""));
                }
                if let Some(left) = state.chunk_puts_left.as_mut() {
                    if *left == 0 {
                        return Err(Error::Unreachable("connection reset".into()));
                    }
                    *left -= 1;
                }
                let number: u64 = name.parse().expect("a numbered chunk");
                assert!((1..=10_000).contains(&number));
                let Some(chunks) = state.uploads.get_mut(&folder) else {
                    return Ok(Response::new(404, ""));
                };
                chunks.insert(number, body);
                Ok(Response::new(201, ""))
            }
            ("MOVE", ".file") => {
                let destination = request
                    .header_value("Destination")
                    .and_then(|url| url.strip_prefix(FILES))
                    .expect("a Destination in the files root")
                    .to_string();
                let total: usize = request
                    .header_value("OC-Total-Length")
                    .expect("OC-Total-Length")
                    .parse()
                    .unwrap();
                let Some(chunks) = state.uploads.get(&folder) else {
                    return Ok(Response::new(404, ""));
                };
                let mut bytes: Vec<u8> = chunks.values().flatten().copied().collect();
                if bytes.len() != total {
                    return Ok(Response::new(400, ""));
                }
                if request.header_value("Overwrite") == Some("F")
                    && state.files.contains_key(&destination)
                {
                    return Ok(Response::new(412, ""));
                }
                if state.corrupt {
                    bytes[0] ^= 1;
                }
                state.uploads.remove(&folder);
                state.next_etag += 1;
                let etag = state.next_etag;
                state.files.insert(destination, (bytes, etag));
                Ok(Response::new(201, "").header("ETag", &format!("\"e{etag}\"")))
            }
            ("DELETE", "") => Ok(match state.uploads.remove(&folder) {
                Some(_) => Response::new(204, ""),
                None => Response::new(404, ""),
            }),
            (method, item) => panic!("unexpected {method} {item} in the uploads folder"),
        }
    }

    /// A Depth 1 `207` for the folder at `href`, with its files.
    fn listing(href: &str, files: Vec<(String, u64, u32)>) -> Response {
        let mut xml = format!(
            r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>{href}/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>"#
        );
        let href = href.trim_end_matches('/');
        for (name, len, etag) in files {
            xml.push_str(&format!(
                r#"<d:response><d:href>{href}/{name}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>{len}</d:getcontentlength><d:getetag>"e{etag}"</d:getetag></d:prop></d:propstat></d:response>"#
            ));
        }
        xml.push_str("</d:multistatus>");
        Response::new(207, xml)
    }
}

impl Transport for Fake {
    fn send(&self, request: &Request) -> Result<Response> {
        self.handle(request, request.body.clone())
    }

    fn send_streaming(&self, request: &Request, body: &mut dyn Read, len: u64) -> Result<Response> {
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes)?;
        assert_eq!(
            bytes.len() as u64,
            len,
            "the streamed body is its stated length"
        );
        self.handle(request, bytes)
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn dav(fake: &Arc<Fake>) -> WebDav {
    let transport: Arc<dyn Transport> = fake.clone();
    WebDav::new(FILES, "alex", Secret::new("s3cret"), transport)
}

/// Synthetic bytes: `len` of them, counting up.
fn data(len: u64) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Upload `bytes` to `path`, with the progress reports seen.
fn upload(
    dav: &WebDav,
    path: &str,
    bytes: &[u8],
    pre: &Precondition,
) -> (Result<Uploaded>, Vec<(u64, u64)>) {
    let mut seen = Vec::new();
    let result = dav.upload_large(
        path,
        &mut Cursor::new(bytes.to_vec()),
        pre,
        CHUNK,
        &mut |held, size| seen.push((held, size)),
    );
    (result, seen)
}

/// Two and a bit chunks.
fn three_chunks() -> Vec<u8> {
    data(2 * CHUNK + 12_345)
}

#[test]
fn a_large_file_goes_up_in_numbered_chunks_and_is_checked() {
    let fake = Fake::new(true);
    let bytes = three_chunks();
    let (result, seen) = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Any);
    let uploaded = result.unwrap();
    assert_eq!(uploaded.size, bytes.len() as u64);
    assert_eq!(uploaded.sha256, sha(&bytes));
    assert!(uploaded.chunked);
    assert_eq!(uploaded.chunks_sent, 3);
    assert_eq!(fake.file("pub/big.bin").unwrap(), bytes);

    let log = fake.log();
    let chunk_urls: Vec<&str> = log
        .iter()
        .filter(|(m, url)| m == "PUT" && url.starts_with(UPLOADS))
        .map(|(_, url)| url.rsplit('/').next().unwrap())
        .collect();
    assert_eq!(chunk_urls, ["00001", "00002", "00003"]);
    assert_eq!(fake.count("MKCOL", UPLOADS), 1);
    assert_eq!(fake.count("MOVE", UPLOADS), 1);
    assert_eq!(fake.count("GET", FILES), 1, "the read-back");
    assert!(
        fake.state.lock().unwrap().uploads.is_empty(),
        "the upload folder is gone"
    );
    let size = bytes.len() as u64;
    assert_eq!(
        seen,
        [(0, size), (CHUNK, size), (2 * CHUNK, size), (size, size)]
    );
}

#[test]
fn the_move_carries_the_destination_and_the_final_size() {
    struct Recording(Arc<Fake>, Mutex<Vec<Request>>);
    impl Transport for Recording {
        fn send(&self, request: &Request) -> Result<Response> {
            self.1.lock().unwrap().push(request.clone());
            self.0.send(request)
        }
        fn send_streaming(&self, r: &Request, b: &mut dyn Read, l: u64) -> Result<Response> {
            self.1.lock().unwrap().push(r.clone());
            self.0.send_streaming(r, b, l)
        }
    }
    let fake = Fake::new(true);
    let recording = Arc::new(Recording(fake.clone(), Mutex::new(Vec::new())));
    let transport: Arc<dyn Transport> = recording.clone();
    let dav = WebDav::new(FILES, "alex", Secret::new("s3cret"), transport);
    let bytes = three_chunks();
    dav.upload_large(
        "pub/a b.bin",
        &mut Cursor::new(bytes.clone()),
        &Precondition::Absent,
        CHUNK,
        &mut |_, _| {},
    )
    .unwrap();
    let requests = recording.1.lock().unwrap();
    let destination = format!("{FILES}pub/a%20b.bin");
    for request in requests.iter().filter(|r| r.url.starts_with(UPLOADS)) {
        if request.method != "DELETE" {
            assert_eq!(
                request.header_value("Destination"),
                Some(destination.as_str()),
                "{} {}",
                request.method,
                request.url
            );
        }
        assert!(request.header_value("Authorization").is_some());
    }
    let mkcol = requests.iter().find(|r| r.method == "MKCOL").unwrap();
    assert_eq!(
        mkcol.header_value("OC-Total-Length"),
        Some(bytes.len().to_string().as_str())
    );
    let mv = requests.iter().find(|r| r.method == "MOVE").unwrap();
    assert!(mv.url.ends_with("/.file"));
    assert_eq!(
        mv.header_value("OC-Total-Length"),
        Some(bytes.len().to_string().as_str())
    );
    assert_eq!(mv.header_value("Overwrite"), Some("F"));
}

#[test]
fn an_interrupted_upload_resumes_with_only_the_missing_chunks() {
    let fake = Fake::new(true);
    let bytes = three_chunks();
    fake.state.lock().unwrap().chunk_puts_left = Some(1);
    let (first, _) = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Any);
    assert!(matches!(first, Err(Error::Unreachable(_))), "{first:?}");
    assert!(fake.file("pub/big.bin").is_none());
    assert_eq!(
        fake.count("PUT", UPLOADS),
        2,
        "one chunk landed, the next failed"
    );

    fake.state.lock().unwrap().chunk_puts_left = None;
    let before = fake.count("PUT", UPLOADS);
    let (second, seen) = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Any);
    let uploaded = second.unwrap();
    assert_eq!(uploaded.chunks_sent, 2);
    assert_eq!(fake.count("PUT", UPLOADS) - before, 2);
    assert_eq!(fake.count("MKCOL", UPLOADS), 2);
    assert_eq!(
        fake.count("PROPFIND", UPLOADS),
        1,
        "the resume lists the folder"
    );
    assert_eq!(
        seen[0],
        (CHUNK, bytes.len() as u64),
        "it starts from what is there"
    );
    assert_eq!(fake.file("pub/big.bin").unwrap(), bytes);
}

#[test]
fn a_chunk_of_the_wrong_size_is_sent_again() {
    let fake = Fake::new(true);
    let bytes = three_chunks();
    fake.state.lock().unwrap().chunk_puts_left = Some(2);
    let (first, _) = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Any);
    assert!(first.is_err());
    {
        let mut state = fake.state.lock().unwrap();
        state.chunk_puts_left = None;
        let chunks = state.uploads.values_mut().next().unwrap();
        chunks.get_mut(&2).unwrap().truncate(10);
    }
    let (second, _) = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Any);
    assert_eq!(second.unwrap().chunks_sent, 2, "chunks 2 and 3");
    assert_eq!(fake.file("pub/big.bin").unwrap(), bytes);
}

#[test]
fn other_bytes_to_the_same_path_do_not_reuse_the_chunks() {
    let fake = Fake::new(true);
    let bytes = three_chunks();
    fake.state.lock().unwrap().chunk_puts_left = Some(1);
    assert!(
        upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Any)
            .0
            .is_err()
    );
    fake.state.lock().unwrap().chunk_puts_left = None;
    let mut other = bytes.clone();
    other[0] ^= 0xff;
    let uploaded = upload(&dav(&fake), "pub/big.bin", &other, &Precondition::Any)
        .0
        .unwrap();
    assert_eq!(uploaded.chunks_sent, 3);
    assert_eq!(fake.file("pub/big.bin").unwrap(), other);
}

#[test]
fn a_plain_webdav_server_gets_one_streamed_put() {
    let fake = Fake::new(false);
    let bytes = three_chunks();
    let (result, seen) = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Any);
    let uploaded = result.unwrap();
    assert!(!uploaded.chunked);
    assert_eq!(uploaded.chunks_sent, 0);
    assert_eq!(uploaded.sha256, sha(&bytes));
    assert_eq!(fake.file("pub/big.bin").unwrap(), bytes);
    assert_eq!(fake.count("PUT", FILES), 1);
    assert_eq!(fake.count("PUT", UPLOADS), 0);
    let size = bytes.len() as u64;
    assert_eq!(seen, [(size, size)]);
}

#[test]
fn a_plain_webdav_server_refuses_a_file_over_the_limit_before_sending_it() {
    let fake = Fake::new(false);
    let dav = dav(&fake).with_plain_put_max(CHUNK);
    let bytes = three_chunks();
    let result = dav.upload_large(
        "pub/big.bin",
        &mut Cursor::new(bytes),
        &Precondition::Any,
        CHUNK,
        &mut |_, _| {},
    );
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    assert_eq!(fake.count("PUT", FILES), 0);
}

#[test]
fn an_empty_file_goes_up_as_one_put() {
    let fake = Fake::new(true);
    let uploaded = upload(&dav(&fake), "pub/empty.bin", &[], &Precondition::Any)
        .0
        .unwrap();
    assert!(!uploaded.chunked);
    assert_eq!(fake.file("pub/empty.bin").unwrap(), Vec::<u8>::new());
}

#[test]
fn absent_refuses_a_file_that_is_there() {
    let fake = Fake::new(true);
    fake.put_file("pub/big.bin", b"older");
    let (result, _) = upload(
        &dav(&fake),
        "pub/big.bin",
        &three_chunks(),
        &Precondition::Absent,
    );
    assert!(matches!(result, Err(Error::Changed)), "{result:?}");
    assert_eq!(fake.file("pub/big.bin").unwrap(), b"older");
    assert_eq!(fake.count("MKCOL", UPLOADS), 0, "refused before any upload");
    assert_eq!(fake.count("PUT", UPLOADS), 0);
}

#[test]
fn a_retry_after_an_upload_that_went_through_sends_nothing() {
    // The first call's MOVE landed; the retry (say, after the read-back dropped) finds the
    // file there with the same bytes and counts it as done, even under `Absent` (#446).
    let fake = Fake::new(true);
    let bytes = three_chunks();
    let first = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Absent)
        .0
        .unwrap();
    assert!(!first.already_there);
    let before = fake.log().len();
    let (again, seen) = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Absent);
    let again = again.unwrap();
    assert!(again.already_there);
    assert!(!again.chunked);
    assert_eq!(again.chunks_sent, 0);
    assert_eq!(again.etag, first.etag);
    assert_eq!(again.sha256, sha(&bytes));
    let size = bytes.len() as u64;
    assert_eq!(seen, [(size, size)]);
    let methods: Vec<String> = fake.log()[before..]
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    assert_eq!(
        methods,
        ["PROPFIND", "GET"],
        "a listing and a read-back, nothing sent"
    );
}

#[test]
fn a_file_there_with_the_same_size_but_other_bytes_is_uploaded_over_under_any() {
    let fake = Fake::new(true);
    let bytes = three_chunks();
    let mut other = bytes.clone();
    other[7] ^= 0xff;
    fake.put_file("pub/big.bin", &other);
    let uploaded = upload(&dav(&fake), "pub/big.bin", &bytes, &Precondition::Any)
        .0
        .unwrap();
    assert!(!uploaded.already_there);
    assert_eq!(uploaded.chunks_sent, 3);
    assert_eq!(fake.file("pub/big.bin").unwrap(), bytes);
}

#[test]
fn a_full_account_is_refused_at_the_mkcol() {
    struct FullAtMkcol(Arc<Fake>);
    impl Transport for FullAtMkcol {
        fn send(&self, request: &Request) -> Result<Response> {
            if request.method == "MKCOL" {
                return Ok(Response::new(507, ""));
            }
            self.0.send(request)
        }
        fn send_streaming(&self, r: &Request, b: &mut dyn Read, l: u64) -> Result<Response> {
            self.0.send_streaming(r, b, l)
        }
    }
    let fake = Fake::new(true);
    let transport: Arc<dyn Transport> = Arc::new(FullAtMkcol(fake.clone()));
    let dav = WebDav::new(FILES, "alex", Secret::new("s3cret"), transport);
    let (result, _) = upload(&dav, "pub/big.bin", &three_chunks(), &Precondition::Any);
    assert!(matches!(result, Err(Error::AccountFull(_))), "{result:?}");
    assert_eq!(fake.count("PUT", UPLOADS), 0, "no chunk was sent");
}

#[test]
fn match_refuses_another_etag_and_takes_its_own() {
    let fake = Fake::new(true);
    fake.put_file("pub/big.bin", b"older");
    let bytes = three_chunks();
    let (stale, _) = upload(
        &dav(&fake),
        "pub/big.bin",
        &bytes,
        &Precondition::Match("\"e999\"".into()),
    );
    assert!(matches!(stale, Err(Error::Changed)), "{stale:?}");
    assert_eq!(fake.file("pub/big.bin").unwrap(), b"older");

    let etag = dav(&fake)
        .list("pub")
        .unwrap()
        .into_iter()
        .find(|entry| entry.name == "big.bin")
        .and_then(|entry| entry.etag)
        .unwrap();
    let (fresh, _) = upload(
        &dav(&fake),
        "pub/big.bin",
        &bytes,
        &Precondition::Match(etag.clone()),
    );
    let uploaded = fresh.unwrap();
    assert_ne!(uploaded.etag, etag);
    assert_eq!(fake.file("pub/big.bin").unwrap(), bytes);
}

#[test]
fn a_full_account_is_account_full() {
    let fake = Fake::new(true);
    fake.state.lock().unwrap().full = true;
    let (result, _) = upload(
        &dav(&fake),
        "pub/big.bin",
        &three_chunks(),
        &Precondition::Any,
    );
    assert!(matches!(result, Err(Error::AccountFull(_))), "{result:?}");
}

#[test]
fn a_read_back_with_other_bytes_is_an_error() {
    let fake = Fake::new(true);
    fake.state.lock().unwrap().corrupt = true;
    let (result, _) = upload(
        &dav(&fake),
        "pub/big.bin",
        &three_chunks(),
        &Precondition::Any,
    );
    match result {
        Err(Error::Server(message)) => assert!(message.contains("SHA-256"), "{message}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn chunk_sizes_outside_nextclouds_bounds_are_refused() {
    let fake = Fake::new(true);
    for chunk in [0, MIN_CHUNK - 1, 6 * 1024 * 1024 * 1024] {
        let result = dav(&fake).upload_large(
            "pub/big.bin",
            &mut Cursor::new(vec![1]),
            &Precondition::Any,
            chunk,
            &mut |_, _| {},
        );
        assert!(
            matches!(result, Err(Error::Usage(_))),
            "{chunk}: {result:?}"
        );
    }
    assert!(fake.log().is_empty());
}
