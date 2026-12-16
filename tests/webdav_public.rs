//! The Nextcloud public share (#807): no request carries an `Authorization` header, the URL
//! has the public.php shape, bad paths are refused before anything is sent, the status
//! mapping and the 206 answer match WebDAV's, and no error names the host, base or token.
//! Each test uses a fake `Transport` that records every request.

use save_relay::creds::Secret;
use save_relay::gamefiles::{GameSource, MANIFEST_MAX_BYTES};
use save_relay::http::{Request, Response, Transport};
use save_relay::webdav::{PublicShare, WebDav};
use save_relay::{Error, Result};
use std::sync::{Arc, Mutex};

const BASE: &str = "https://cloud.test";
const TOKEN: &str = "tok123";

type Seen = Arc<Mutex<Vec<Request>>>;

/// Records every request and answers the first with a canned result.
struct Fake {
    seen: Seen,
    answer: Mutex<Option<Result<Response>>>,
}

impl Transport for Fake {
    fn send(&self, request: &Request) -> Result<Response> {
        self.seen.lock().unwrap().push(request.clone());
        self.answer
            .lock()
            .unwrap()
            .take()
            .expect("one request per case")
    }
}

/// Like `Fake`, but it enforces `max_response_bytes` the way a transport does: a body over the
/// bound is refused (`TooLarge`) rather than handed back.
struct Bounded {
    seen: Seen,
    body: usize,
}

impl Transport for Bounded {
    fn send(&self, request: &Request) -> Result<Response> {
        self.seen.lock().unwrap().push(request.clone());
        let body = vec![b'x'; self.body];
        if request
            .max_response_bytes
            .is_some_and(|max| body.len() > max)
        {
            return Err(Error::TooLarge(
                "the answer is larger than the bound".into(),
            ));
        }
        Ok(Response::new(200, body))
    }
}

fn share_at(base: &str, answer: Result<Response>) -> (PublicShare, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        seen: seen.clone(),
        answer: Mutex::new(Some(answer)),
    };
    (PublicShare::new(base, TOKEN, Box::new(fake)), seen)
}

fn share_with(answer: Result<Response>) -> (PublicShare, Seen) {
    share_at(BASE, answer)
}

#[derive(Clone, Copy, Debug)]
enum Op {
    ReadBounded,
    Fetch,
    FetchMatching,
}

const OPS: [Op; 3] = [Op::ReadBounded, Op::Fetch, Op::FetchMatching];

/// One read of `a/f`: a 4-byte range at 0 for the range reads, with a strong expected tag so
/// `If-Match` is sent too.
fn read(share: &PublicShare, op: Op) -> Result<()> {
    match op {
        Op::ReadBounded => share.read_bounded("a/f", 1024).map(|_| ()),
        Op::Fetch => share.fetch("a/f", 0, 4).map(|_| ()),
        Op::FetchMatching => share
            .fetch_matching("a/f", 0, 4, Some("\"v1\""))
            .map(|_| ()),
    }
}

fn error_for(op: Op, status: u16) -> Error {
    let (share, _) = share_with(Ok(Response::new(status, "")));
    read(&share, op).expect_err("an error status")
}

fn has_authorization(request: &Request) -> bool {
    request
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
}

#[test]
fn no_request_carries_an_authorization_header() {
    for status in [200, 206, 401, 404] {
        for op in OPS {
            let (share, seen) = share_with(Ok(Response::new(status, "x")));
            let _ = read(&share, op);
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "{op:?} {status}");
            assert!(!has_authorization(&seen[0]), "{op:?} {status}");
        }
    }
}

#[test]
fn url_shape() {
    let path = "game dir/save #1.dat";
    let want = "public.php/dav/files/tok123/game%20dir/save%20%231.dat";
    for base in ["https://cloud.test", "https://cloud.test/"] {
        let (share, seen) = share_at(base, Ok(Response::new(200, "")));
        share.read_bounded(path, 10).unwrap();
        assert_eq!(
            seen.lock().unwrap()[0].url,
            format!("https://cloud.test/{want}"),
            "base {base:?}"
        );
    }
    let (share, seen) = share_at("https://example.org/nextcloud/", Ok(Response::new(200, "")));
    share.read_bounded(path, 10).unwrap();
    assert_eq!(
        seen.lock().unwrap()[0].url,
        format!("https://example.org/nextcloud/{want}")
    );
}

#[test]
fn bad_paths_are_refused_before_sending() {
    for path in ["../x", "a//b", "a\\b", ""] {
        let (share, seen) = share_with(Ok(Response::new(200, "")));
        assert!(
            matches!(share.read_bounded(path, 10), Err(Error::NotFound(_))),
            "read_bounded {path:?}"
        );
        assert!(
            matches!(share.fetch(path, 0, 4), Err(Error::NotFound(_))),
            "fetch {path:?}"
        );
        assert!(
            matches!(
                share.fetch_matching(path, 0, 4, Some("\"v1\"")),
                Err(Error::NotFound(_))
            ),
            "fetch_matching {path:?}"
        );
        assert!(seen.lock().unwrap().is_empty(), "{path:?} sent a request");
    }
}

#[test]
fn status_mapping() {
    for op in OPS {
        match error_for(op, 404) {
            Error::NotFound(text) => assert_eq!(text, "a/f", "{op:?}"),
            other => panic!("{op:?}: {other:?}"),
        }
        for status in [401, 403] {
            assert!(
                matches!(error_for(op, status), Error::AuthFailed),
                "{op:?} {status}"
            );
        }
        for status in [429, 500] {
            assert!(
                matches!(error_for(op, status), Error::Server(_)),
                "{op:?} {status}"
            );
        }
        assert!(
            matches!(error_for(op, 412), Error::RemoteRevised(_)),
            "{op:?} 412"
        );
    }
}

#[test]
fn a_206_becomes_a_range_answer() {
    let strong = Response::new(206, "abc")
        .header("Content-Range", "bytes 0-2/9")
        .header("ETag", "\"v1\"");
    let (share, seen) = share_with(Ok(strong));
    let answer = share.fetch("a/f", 0, 3).unwrap();
    assert_eq!(answer.status, 206);
    assert_eq!(answer.content_range.as_deref(), Some("bytes 0-2/9"));
    assert_eq!(answer.identity.as_deref(), Some("\"v1\""));
    assert_eq!(answer.body, b"abc");
    assert_eq!(
        seen.lock().unwrap()[0].header_value("Range"),
        Some("bytes=0-2")
    );

    for tag in [Some("W/\"v1\""), None] {
        let mut response = Response::new(206, "abc").header("Content-Range", "bytes 0-2/9");
        if let Some(tag) = tag {
            response = response.header("ETag", tag);
        }
        let (share, _) = share_with(Ok(response));
        let answer = share.fetch("a/f", 0, 3).unwrap();
        assert_eq!(answer.identity, None, "{tag:?}");
    }

    for status in [200, 416] {
        let (share, _) = share_with(Ok(Response::new(status, "abcdef")));
        let answer = share.fetch("a/f", 0, 3).unwrap();
        assert_eq!(answer.status, status, "returned unjudged");
    }
}

#[test]
fn if_match_only_for_a_strong_expected_tag() {
    for (expected, want) in [
        (None, None),
        (Some("\"v1\""), Some("\"v1\"")),
        (Some("W/\"v1\""), None),
        (Some("v1"), None),
        (Some(""), None),
    ] {
        let (share, seen) = share_with(Ok(Response::new(206, "abcd")));
        share.fetch_matching("a/f", 4, 4, expected).unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].header_value("If-Match"), want, "{expected:?}");
        assert_eq!(seen[0].header_value("Range"), Some("bytes=4-7"));
    }
}

#[test]
fn read_bounded_is_bounded() {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let over = Bounded {
        seen: seen.clone(),
        body: MANIFEST_MAX_BYTES + 1,
    };
    let share = PublicShare::new(BASE, TOKEN, Box::new(over));
    let error = share.read_bounded("a/f", usize::MAX).unwrap_err();
    assert!(matches!(error, Error::ManifestInvalid(_)), "{error:?}");
    assert_eq!(
        seen.lock().unwrap()[0].max_response_bytes,
        Some(MANIFEST_MAX_BYTES)
    );

    let at_bound = Bounded {
        seen,
        body: MANIFEST_MAX_BYTES,
    };
    let share = PublicShare::new(BASE, TOKEN, Box::new(at_bound));
    assert_eq!(
        share.read_bounded("a/f", usize::MAX).unwrap().len(),
        MANIFEST_MAX_BYTES
    );
}

#[test]
fn no_error_names_the_host_base_or_token() {
    let base = "http://127.0.0.1:9/";
    let answers: [(&str, Result<Response>); 5] = [
        (
            "unreachable",
            Err(Error::Unreachable("127.0.0.1: ConnectionFailed".into())),
        ),
        (
            "unreachable with token",
            Err(Error::Unreachable(
                "127.0.0.1: reading the answer: tok123".into(),
            )),
        ),
        ("404", Ok(Response::new(404, ""))),
        ("403", Ok(Response::new(403, ""))),
        ("500", Ok(Response::new(500, ""))),
    ];
    for (case, answer) in answers {
        for op in OPS {
            let (share, _) = share_at(base, answer_clone(&answer));
            let error = read(&share, op).unwrap_err();
            let text = error.to_string();
            let debug = format!("{error:?}");
            for secret in ["127.0.0.1", "tok123", "public.php"] {
                assert!(!text.contains(secret), "{case} {op:?}: {text}");
                assert!(!debug.contains(secret), "{case} {op:?}: {debug}");
            }
        }
    }
}

/// A fresh copy of one of the canned answers in `no_error_names_the_host_base_or_token`.
fn answer_clone(answer: &Result<Response>) -> Result<Response> {
    match answer {
        Ok(response) => Ok(Response::new(response.status, "")),
        Err(error) => Err(error.clone()),
    }
}

#[test]
fn an_oversized_answer_keeps_its_bound_text() {
    let bound = Err(Error::Unreachable(
        "the answer is larger than allowed".into(),
    ));
    let (share, _) = share_with(bound.clone());
    let error = share.read_bounded("a/f", MANIFEST_MAX_BYTES).unwrap_err();
    assert_eq!(error, Error::ManifestInvalid("longer than 4 MiB".into()));

    let fake = Arc::new(Fake {
        seen: Arc::new(Mutex::new(Vec::new())),
        answer: Mutex::new(Some(bound)),
    });
    let webdav = WebDav::new(
        "https://cloud.test/remote.php/dav/files/tok123/",
        "tok123",
        Secret::new("app-password"),
        fake,
    );
    assert_eq!(
        webdav.read_bounded("a/f", MANIFEST_MAX_BYTES).unwrap_err(),
        error
    );
}

#[cfg(feature = "http")]
mod real_transport {
    use super::*;
    use save_relay::gamefiles::range_response_bound;
    use save_relay::http::UreqTransport;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(2);

    /// Start a one-connection fake server; returns its port and its thread.
    fn serve(answer: impl FnOnce(TcpStream) + Send + 'static) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            answer(stream);
        });
        (port, handle)
    }

    fn read_request(stream: &TcpStream) {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim_end().is_empty() {
                break;
            }
        }
    }

    fn new_share(port: u16) -> PublicShare {
        PublicShare::new(
            &format!("http://127.0.0.1:{port}/"),
            TOKEN,
            Box::new(UreqTransport::new()),
        )
    }

    fn assert_no_leak(case: &str, op: &str, port: u16, result: Result<()>) {
        let error = result.expect_err(&format!("{case} {op}"));
        let text = error.to_string();
        let debug = format!("{error:?}");
        let port = port.to_string();
        for secret in ["127.0.0.1", "tok123", "public.php", port.as_str()] {
            assert!(!text.contains(secret), "{case} {op}: {text}");
            assert!(!debug.contains(secret), "{case} {op}: {debug}");
        }
    }

    fn check_case(case: &str, start: impl Fn() -> (u16, thread::JoinHandle<()>)) {
        let (port, server) = start();
        let result = new_share(port)
            .read_bounded("a/f", MANIFEST_MAX_BYTES)
            .map(|_| ());
        server.join().unwrap();
        assert_no_leak(case, "read_bounded", port, result);

        let (port, server) = start();
        let result = new_share(port).fetch("a/f", 0, 16).map(|_| ());
        server.join().unwrap();
        assert_no_leak(case, "fetch", port, result);
    }

    #[test]
    fn the_real_transport_never_puts_the_host_or_token_in_an_error() {
        check_case("closes at once", || {
            serve(|stream| {
                let _ = stream.set_read_timeout(Some(TIMEOUT));
                let _ = stream.set_write_timeout(Some(TIMEOUT));
                drop(stream);
            })
        });

        check_case("short body", || {
            serve(|mut stream| {
                let _ = stream.set_read_timeout(Some(TIMEOUT));
                let _ = stream.set_write_timeout(Some(TIMEOUT));
                read_request(&stream);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n0123456789",
                );
                let _ = stream.flush();
            })
        });

        check_case("over the bound", || {
            serve(|mut stream| {
                let _ = stream.set_read_timeout(Some(TIMEOUT));
                let _ = stream.set_write_timeout(Some(TIMEOUT));
                read_request(&stream);
                let total = MANIFEST_MAX_BYTES.max(range_response_bound(16)) + 1;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let chunk = vec![b'x'; 64 * 1024];
                let mut left = total;
                while left > 0 {
                    let n = left.min(chunk.len());
                    if stream.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                    left -= n;
                }
                let _ = stream.flush();
            })
        });

        for status in [500u16, 404, 403] {
            let case = format!("status {status}");
            check_case(&case, move || {
                serve(move |mut stream| {
                    let _ = stream.set_read_timeout(Some(TIMEOUT));
                    let _ = stream.set_write_timeout(Some(TIMEOUT));
                    read_request(&stream);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.flush();
                })
            });
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let result = new_share(port)
            .read_bounded("a/f", MANIFEST_MAX_BYTES)
            .map(|_| ());
        assert_no_leak("nothing listening", "read_bounded", port, result);
        let result = new_share(port).fetch("a/f", 0, 16).map(|_| ());
        assert_no_leak("nothing listening", "fetch", port, result);
    }
}
