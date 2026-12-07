//! The publisher's Nextcloud upload (#385) against a real server. On Nextcloud (the
//! `integration` job's Linux leg, with `SR_WEBDAV_CHUNKED=1`) a multi-chunk upload goes through
//! chunked upload v2, and an upload cut off after its first chunk resumes and sends only the
//! missing ones; the upload folder is gone afterwards. On `rclone serve webdav` (the Windows and
//! macOS legs, `SR_WEBDAV_CHUNKED` unset) the same call falls back to one streamed `PUT`, and a
//! file over the fallback's limit is refused. Every upload is read back and hash-checked by
//! `upload_large` itself. Synthetic bytes only; no game data.
//!
//! ```text
//! SR_WEBDAV_SERVER=http://127.0.0.1:8080 SR_WEBDAV_USER=admin SR_WEBDAV_PASSWORD=<app password> \
//!   SR_WEBDAV_CHUNKED=1 cargo test --locked --test webdav_chunked_live -- --ignored --test-threads=1
//! ```
//!
//! With the server variables unset it prints that it was skipped and checks nothing. It works in
//! `sr-chunk-<pid>-<stamp>/` and deletes that folder at the end. The password is never printed.
#![cfg(feature = "http")]

use save_relay::creds::Secret;
use save_relay::http::{Request, Response, Transport, UreqTransport};
use save_relay::remote::{Precondition, Remote};
use save_relay::webdav::{files_url, upload_folder, WebDav, MIN_CHUNK};
use save_relay::Error;
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const CHUNK: u64 = MIN_CHUNK;

/// The real transport; it records every request, and with `cut_after` set it fails the chunk
/// `PUT` that follows that many good ones, as a dropped connection would.
struct Cutting {
    real: UreqTransport,
    cut_after: Option<usize>,
    chunk_puts: AtomicUsize,
    sent: Mutex<Vec<Request>>,
}

impl Cutting {
    fn new(cut_after: Option<usize>) -> Arc<Cutting> {
        Arc::new(Cutting {
            real: UreqTransport::new(),
            cut_after,
            chunk_puts: AtomicUsize::new(0),
            sent: Mutex::new(Vec::new()),
        })
    }

    fn chunk_puts(&self) -> usize {
        self.chunk_puts.load(Ordering::SeqCst)
    }
}

impl Transport for Cutting {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        self.sent.lock().unwrap().push(request.clone());
        self.real.send(request)
    }

    fn send_streaming(
        &self,
        request: &Request,
        body: &mut dyn Read,
        len: u64,
    ) -> save_relay::Result<Response> {
        self.sent.lock().unwrap().push(request.clone());
        if request.method == "PUT" && request.url.contains("/remote.php/dav/uploads/") {
            let done = self.chunk_puts.fetch_add(1, Ordering::SeqCst);
            if self.cut_after == Some(done) {
                return Err(Error::Unreachable("cut off by the test".into()));
            }
        }
        self.real.send_streaming(request, body, len)
    }
}

struct Server {
    url: String,
    user: String,
    password: String,
    chunked: bool,
}

fn server() -> Option<Server> {
    let get = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    Some(Server {
        url: get("SR_WEBDAV_SERVER")?,
        user: get("SR_WEBDAV_USER")?,
        password: get("SR_WEBDAV_PASSWORD")?,
        chunked: get("SR_WEBDAV_CHUNKED").as_deref() == Some("1"),
    })
}

impl Server {
    fn dav(&self, transport: Arc<Cutting>) -> WebDav {
        WebDav::new(
            &files_url(&self.url, &self.user).unwrap(),
            &self.user,
            Secret::new(&self.password),
            transport,
        )
    }
}

/// Synthetic bytes, different for each `seed`.
fn data(len: u64, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| ((index % 251) as u8).wrapping_add(seed))
        .collect()
}

fn folder() -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    format!("sr-chunk-{}-{stamp}", std::process::id())
}

fn upload(
    dav: &WebDav,
    path: &str,
    bytes: &[u8],
) -> save_relay::Result<save_relay::webdav::Uploaded> {
    dav.upload_large(
        path,
        &mut Cursor::new(bytes.to_vec()),
        &Precondition::Absent,
        CHUNK,
        &mut |_, _| {},
    )
}

fn skipped() {
    eprintln!(
        "SKIPPED: SR_WEBDAV_SERVER, SR_WEBDAV_USER or SR_WEBDAV_PASSWORD is unset; nothing was checked"
    );
}

#[test]
#[ignore = "needs a WebDAV server: see the file comment"]
fn a_large_upload_is_chunked_on_nextcloud_and_one_put_elsewhere() {
    let Some(server) = server() else {
        return skipped();
    };
    let dir = folder();
    let setup = server.dav(Cutting::new(None));
    setup.mkcol(&dir).unwrap();

    let bytes = data(2 * CHUNK + 4321, 7);
    let path = format!("{dir}/whole.bin");
    let transport = Cutting::new(None);
    let uploaded = upload(&server.dav(transport.clone()), &path, &bytes).unwrap();
    assert_eq!(uploaded.size, bytes.len() as u64);
    assert_eq!(
        uploaded.chunked, server.chunked,
        "chunked upload as expected"
    );
    if server.chunked {
        assert_eq!(uploaded.chunks_sent, 3);
        assert_eq!(transport.chunk_puts(), 3);
        // The upload folder is gone: a PROPFIND of it, with the same login, finds nothing.
        let auth = transport.sent.lock().unwrap()[0]
            .header_value("Authorization")
            .unwrap()
            .to_string();
        let uploads = files_url(&server.url, &server.user)
            .unwrap()
            .replace("/remote.php/dav/files/", "/remote.php/dav/uploads/");
        let name = upload_folder(&path, bytes.len() as u64, CHUNK, &uploaded.sha256);
        let answer = UreqTransport::new()
            .send(
                &Request::new("PROPFIND", &format!("{uploads}{name}"))
                    .header("Authorization", &auth)
                    .header("Depth", "0"),
            )
            .unwrap();
        assert_eq!(answer.status, 404, "the upload folder was removed");
    } else {
        assert_eq!(uploaded.chunks_sent, 0);
        assert_eq!(transport.chunk_puts(), 0);
        // The fallback refuses a file over its limit before sending it.
        let small = server.dav(Cutting::new(None)).with_plain_put_max(1024);
        let refused = upload(&small, &format!("{dir}/refused.bin"), &bytes);
        assert!(matches!(refused, Err(Error::TooLarge(_))), "{refused:?}");
    }
    eprintln!(
        "uploaded {} bytes, chunked: {}, chunks sent: {}",
        uploaded.size, uploaded.chunked, uploaded.chunks_sent
    );
    let _ = setup.delete(&dir);
}

#[test]
#[ignore = "needs a WebDAV server: see the file comment"]
fn an_interrupted_chunked_upload_resumes_on_nextcloud() {
    let Some(server) = server() else {
        return skipped();
    };
    if !server.chunked {
        eprintln!("SKIPPED: SR_WEBDAV_CHUNKED is not 1 (a server without chunked upload)");
        return;
    }
    let dir = folder();
    let setup = server.dav(Cutting::new(None));
    setup.mkcol(&dir).unwrap();

    let bytes = data(2 * CHUNK + 999, 42);
    let path = format!("{dir}/resumed.bin");
    let cut = Cutting::new(Some(1));
    let first = upload(&server.dav(cut.clone()), &path, &bytes);
    assert!(matches!(first, Err(Error::Unreachable(_))), "{first:?}");
    assert_eq!(
        cut.chunk_puts(),
        2,
        "one chunk landed, the second was cut off"
    );
    let listed = setup.list(&dir).unwrap();
    assert!(
        listed.iter().all(|entry| entry.name != "resumed.bin"),
        "nothing is published before the MOVE"
    );

    let again = Cutting::new(None);
    let uploaded = upload(&server.dav(again.clone()), &path, &bytes).unwrap();
    assert!(uploaded.chunked);
    assert_eq!(uploaded.chunks_sent, 2, "only the missing chunks");
    assert_eq!(again.chunk_puts(), 2);
    eprintln!(
        "resumed: {} of 3 chunks sent on the second call; {} bytes checked",
        uploaded.chunks_sent, uploaded.size
    );
    let _ = setup.delete(&dir);
}
