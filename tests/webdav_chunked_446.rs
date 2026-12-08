//! Locked tests for #446:
//! 1. With `Precondition::Absent`, a retry after a completed `MOVE` (e.g. dropped read-back)
//!    checks the destination's size and SHA-256 and succeeds without uploading any chunk.
//! 2. `MKCOL` of the upload folder carries `OC-Total-Length` (and `507` on `MKCOL` stops before
//!    any chunk `PUT`).
//! 3. `docs/code-map.md` lists `src/webdav/upload.rs`, `webdav_chunked`, `webdav_chunked_live`,
//!    `webdav_chunked_446`, the accurate `tests/` file count, and `webdav_chunked_live` in the
//!    `integration` CI row.

use save_relay::creds::Secret;
use save_relay::http::{Request, Response, Transport};
use save_relay::remote::Precondition;
use save_relay::webdav::{WebDav, MIN_CHUNK};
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
    files: HashMap<String, (Vec<u8>, u32)>,
    uploads: HashMap<String, BTreeMap<u64, Vec<u8>>>,
    log: Vec<(String, String)>,
    fail_next_get: bool,
    full_on_mkcol: bool,
    next_etag: u32,
}

struct Fake {
    state: Mutex<State>,
}

impl Fake {
    fn new() -> Arc<Fake> {
        Arc::new(Fake {
            state: Mutex::new(State::default()),
        })
    }

    fn count_from(&self, start: usize, method: &str, under: &str) -> usize {
        self.state.lock().unwrap().log[start..]
            .iter()
            .filter(|(m, url)| m == method && url.starts_with(under))
            .count()
    }

    fn log_len(&self) -> usize {
        self.state.lock().unwrap().log.len()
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
            "GET" => {
                if state.fail_next_get {
                    state.fail_next_get = false;
                    return Err(Error::Unreachable("connection reset on read-back".into()));
                }
                Ok(match state.files.get(&path) {
                    Some((bytes, etag)) => {
                        Response::new(200, bytes.clone()).header("ETag", &format!("\"e{etag}\""))
                    }
                    None => Response::new(404, ""),
                })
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
                if state.full_on_mkcol {
                    return Ok(Response::new(507, ""));
                }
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
                let number: u64 = name.parse().expect("a numbered chunk");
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
                let bytes: Vec<u8> = chunks.values().flatten().copied().collect();
                if bytes.len() != total {
                    return Ok(Response::new(400, ""));
                }
                if request.header_value("Overwrite") == Some("F")
                    && state.files.contains_key(&destination)
                {
                    return Ok(Response::new(412, ""));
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
        assert_eq!(bytes.len() as u64, len);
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

fn data(len: u64) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn three_chunks() -> Vec<u8> {
    data(2 * CHUNK + 12_345)
}

#[test]
fn retry_after_completed_move_with_absent_succeeds_without_uploading_chunks() {
    let fake = Fake::new();
    let bytes = three_chunks();
    let size = bytes.len() as u64;

    // First attempt: MOVE succeeds, then the read-back GET drops.
    fake.state.lock().unwrap().fail_next_get = true;
    let first = dav(&fake).upload_large(
        "pub/big.bin",
        &mut Cursor::new(bytes.clone()),
        &Precondition::Absent,
        CHUNK,
        &mut |_, _| {},
    );
    assert!(matches!(first, Err(Error::Unreachable(_))), "{first:?}");
    assert_eq!(fake.file("pub/big.bin").as_deref(), Some(bytes.as_slice()));

    // Second attempt: must detect the matching destination and succeed with 0 chunks uploaded.
    let mark = fake.log_len();
    let mut seen = Vec::new();
    let second = dav(&fake).upload_large(
        "pub/big.bin",
        &mut Cursor::new(bytes.clone()),
        &Precondition::Absent,
        CHUNK,
        &mut |held, total| seen.push((held, total)),
    );
    let uploaded = second.expect("retry after completed MOVE should succeed");
    assert_eq!(uploaded.size, size);
    assert_eq!(uploaded.sha256, sha(&bytes));
    assert_eq!(uploaded.chunks_sent, 0);
    assert_eq!(fake.count_from(mark, "PUT", UPLOADS), 0);
    assert_eq!(fake.count_from(mark, "MKCOL", UPLOADS), 0);
    assert_eq!(fake.count_from(mark, "MOVE", UPLOADS), 0);
    assert!(
        seen.contains(&(size, size)),
        "progress reports completion: {seen:?}"
    );
}

#[test]
fn absent_still_refuses_same_size_different_bytes() {
    let fake = Fake::new();
    let bytes = three_chunks();
    let mut other = bytes.clone();
    other[0] ^= 0xff;
    fake.put_file("pub/big.bin", &other);

    let result = dav(&fake).upload_large(
        "pub/big.bin",
        &mut Cursor::new(bytes),
        &Precondition::Absent,
        CHUNK,
        &mut |_, _| {},
    );
    assert!(matches!(result, Err(Error::Changed)), "{result:?}");
    assert_eq!(fake.file("pub/big.bin").unwrap(), other);
}

#[test]
fn mkcol_carries_oc_total_length_and_refuses_507_before_any_chunk() {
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

    let fake = Fake::new();
    let recording = Arc::new(Recording(fake.clone(), Mutex::new(Vec::new())));
    let transport: Arc<dyn Transport> = recording.clone();
    let dav_rec = WebDav::new(FILES, "alex", Secret::new("s3cret"), transport);
    let bytes = three_chunks();

    dav_rec
        .upload_large(
            "pub/a b.bin",
            &mut Cursor::new(bytes.clone()),
            &Precondition::Absent,
            CHUNK,
            &mut |_, _| {},
        )
        .unwrap();

    let requests = recording.1.lock().unwrap();
    let mkcol = requests
        .iter()
        .find(|r| r.method == "MKCOL" && r.url.starts_with(UPLOADS))
        .expect("MKCOL request");
    assert_eq!(
        mkcol.header_value("OC-Total-Length"),
        Some(bytes.len().to_string().as_str()),
        "MKCOL must send OC-Total-Length"
    );
    assert_eq!(
        mkcol.header_value("Destination"),
        Some(format!("{FILES}pub/a%20b.bin").as_str())
    );

    // 507 on MKCOL stops before any chunk PUT is sent.
    let fake_full = Fake::new();
    fake_full.state.lock().unwrap().full_on_mkcol = true;
    let res = dav(&fake_full).upload_large(
        "pub/full.bin",
        &mut Cursor::new(bytes),
        &Precondition::Any,
        CHUNK,
        &mut |_, _| {},
    );
    assert!(matches!(res, Err(Error::AccountFull(_))), "{res:?}");
    assert_eq!(fake_full.count_from(0, "PUT", UPLOADS), 0);
}

#[test]
fn code_map_lists_upload_module_chunked_tests_file_count_and_integration_row() {
    let map = include_str!("../docs/code-map.md");

    assert!(
        map.lines()
            .any(|l| l.starts_with("| `src/webdav/upload.rs` |")),
        "docs/code-map.md Modules table must list `src/webdav/upload.rs`"
    );

    let webdav_tests_row = map
        .lines()
        .find(|l| l.starts_with("| WebDAV |"))
        .expect("docs/code-map.md Tests table has a WebDAV row");
    for name in [
        "webdav_chunked",
        "webdav_chunked_live",
        "webdav_chunked_446",
    ] {
        assert!(
            webdav_tests_row.contains(name),
            "WebDAV row in docs/code-map.md must list `{name}`: {webdav_tests_row}"
        );
    }

    let integration_row = map
        .lines()
        .find(|l| l.starts_with("| `integration` |"))
        .expect("docs/code-map.md CI table has an `integration` row");
    assert!(
        integration_row.contains("webdav_chunked_live"),
        "`integration` row in docs/code-map.md must mention `webdav_chunked_live`: {integration_row}"
    );

    let actual_test_files = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("rs"))
        .count();
    let count_line = map
        .lines()
        .find(|l| l.contains("integration test files in `tests/`"))
        .expect("docs/code-map.md has the integration test files count line");
    let expected_prefix = format!("{actual_test_files} integration test files in `tests/`");
    assert!(
        count_line.starts_with(&expected_prefix),
        "docs/code-map.md must say `{expected_prefix}`, got: {count_line}"
    );
}
