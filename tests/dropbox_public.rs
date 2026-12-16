//! `LinkSource` (#808): public Dropbox shared links as a `GameSource`, driven over a scripted
//! fake `Transport`. Invented names and bytes only. Built with the `http` feature, like `LinkSource`.

#![cfg(feature = "http")]

use save_relay::dropbox::LinkSource;
use save_relay::error::Class;
use save_relay::gamefiles::{GameSource, RangeAnswer};
use save_relay::http::{Request, Response, Transport, UreqTransport};
use save_relay::{Error, Result};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const PATH: &str = "saves/a.bin";
const LINK: &str = "https://www.dropbox.com/scl/fi/zzpathzz/game.bin?rlkey=MARK123&dl=0";
const REFUSED: &str = "link redirect refused";

/// Records every request and answers from a queue, in order.
struct Fake {
    seen: Mutex<Vec<Request>>,
    answers: Mutex<Vec<Result<Response>>>,
}

impl Fake {
    fn new(answers: Vec<Result<Response>>) -> Arc<Fake> {
        let mut answers = answers;
        answers.reverse();
        Arc::new(Fake {
            seen: Mutex::new(Vec::new()),
            answers: Mutex::new(answers),
        })
    }
    fn seen(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }
}

impl Transport for Fake {
    fn send(&self, request: &Request) -> Result<Response> {
        self.seen.lock().unwrap().push(request.clone());
        self.answers
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| panic!("an unscripted request to {}", request.url))
    }
}

fn source(link: &str, fake: &Arc<Fake>) -> LinkSource {
    let mut links = BTreeMap::new();
    links.insert(PATH.to_string(), link.to_string());
    LinkSource::new(links, fake.clone())
}

fn ok(answers: Vec<Response>) -> Vec<Result<Response>> {
    answers.into_iter().map(Ok).collect()
}

fn redirect(status: u16, location: &str) -> Response {
    Response::new(status, "")
        .header("Location", location)
        .header("Set-Cookie", "gvc=secret; Path=/")
}

fn part(body: &str) -> Response {
    Response::new(206, body)
        .header("Content-Range", "bytes 0-3/9")
        .header("Content-Type", "application/octet-stream")
}

fn fetch_run(link: &str, answers: Vec<Result<Response>>) -> (Result<RangeAnswer>, Vec<Request>) {
    let fake = Fake::new(answers);
    let result = source(link, &fake).fetch(PATH, 0, 4);
    (result, fake.seen())
}

fn read_run(link: &str, answers: Vec<Result<Response>>) -> (Result<Vec<u8>>, Vec<Request>) {
    let fake = Fake::new(answers);
    let result = source(link, &fake).read_bounded(PATH, 100);
    (result, fake.seen())
}

fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_string(), value.to_string())
}

fn fetch_headers() -> Vec<(String, String)> {
    vec![
        pair("Range", "bytes=0-3"),
        pair("Accept-Encoding", "identity"),
    ]
}

/// Header lists compared without regard to order or the case of names.
fn sorted(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut list: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect();
    list.sort();
    list
}

/// The n-th distinct, allowed redirect target.
fn hop(n: usize) -> String {
    format!("https://uc{n}.dropboxusercontent.com/cd/0/get/{n}")
}

fn assert_refused<T: std::fmt::Debug>(result: Result<T>) {
    match result {
        Err(Error::Server(text)) => assert_eq!(text, REFUSED),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_path_without_a_link_is_not_found_and_sends_nothing() {
    let fake = Fake::new(vec![]);
    let source = source(LINK, &fake);
    assert_eq!(source.service(), "dropbox-link");
    match source.fetch("saves/other.bin", 0, 4) {
        Err(Error::NotFound(text)) => assert_eq!(text, "saves/other.bin"),
        other => panic!("{other:?}"),
    }
    match source.read_bounded("saves/other.bin", 100) {
        Err(Error::NotFound(text)) => assert_eq!(text, "saves/other.bin"),
        other => panic!("{other:?}"),
    }
    assert!(fake.seen().is_empty());
}

#[test]
fn the_chain_is_followed() {
    let www = "https://www.dropbox.com/scl/fi/zzpathzz/mid.bin?rlkey=MARK123&dl=1";
    let bare = "https://dropbox.com/scl/fi/zzpathzz/mid2.bin?rlkey=MARK123&dl=1";
    let hop1 = "https://uc1.dropboxusercontent.com/cd/0/get/a?dl=1";
    let hop2 = "https://dl.dropboxusercontent.com/cd/0/get/b";
    let hop3 = "https://dropboxusercontent.com/cd/0/get/c";
    let (result, seen) = fetch_run(
        LINK,
        ok(vec![
            redirect(302, www),
            redirect(302, bare),
            redirect(302, hop1),
            redirect(302, hop3),
            part("abcd"),
        ]),
    );
    let answer = result.unwrap();
    assert_eq!(answer.status, 206);
    assert_eq!(answer.body, b"abcd");
    assert_eq!(answer.content_range.as_deref(), Some("bytes 0-3/9"));
    assert_eq!(seen.len(), 5);
    let urls: Vec<&str> = seen.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(&urls[1..], &[www, bare, hop1, hop3]);
    for request in &seen {
        assert_eq!(request.method, "GET");
        assert_eq!(sorted(&request.headers), sorted(&fetch_headers()));
    }

    // Two redirects, other 3xx codes, a read_bounded on the same chain.
    let (result, seen) = fetch_run(
        LINK,
        ok(vec![redirect(301, hop1), redirect(307, hop2), part("abcd")]),
    );
    assert_eq!(result.unwrap().body, b"abcd");
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2].url, hop2);

    let (result, seen) = read_run(
        LINK,
        ok(vec![
            redirect(303, hop1),
            redirect(308, hop2),
            Response::new(200, "whole"),
        ]),
    );
    assert_eq!(result.unwrap(), b"whole");
    assert_eq!(seen.len(), 3);
    for request in &seen {
        assert_eq!(
            sorted(&request.headers),
            sorted(&[pair("Accept-Encoding", "identity")])
        );
    }

    // Four redirects then the answer: still served (five requests).
    let (result, seen) = fetch_run(
        LINK,
        ok(vec![
            redirect(302, hop1),
            redirect(302, hop2),
            redirect(302, hop3),
            redirect(302, &hop(4)),
            part("abcd"),
        ]),
    );
    assert_eq!(result.unwrap().body, b"abcd");
    assert_eq!(seen.len(), 5);
}

#[test]
fn a_fifth_hop_is_refused() {
    let five = || -> Vec<Response> { (1..=5).map(|n| redirect(302, &hop(n))).collect() };
    let (result, seen) = fetch_run(LINK, ok(five()));
    assert_refused(result);
    assert_eq!(seen.len(), 5);

    let five: Vec<Response> = five();
    let (result, seen) = read_run(LINK, ok(five));
    assert_refused(result);
    assert_eq!(seen.len(), 5);
}

#[test]
fn unsafe_targets_are_refused() {
    let targets = [
        "http://uc1.dropboxusercontent.com/cd/0/get/a",
        "https://evil.example/x",
        "https://dropbox.com.evil.example/x",
        "https://evil-dropbox.com/x",
        "https://notdropboxusercontent.com/x",
        "https://dropboxusercontent.com.evil.example/x",
        "https://user@www.dropbox.com/x",
        "https://user:pw@uc1.dropboxusercontent.com/x",
        "https://www.dropbox.com:8443/x",
        "https://uc1.dropboxusercontent.com:8080/x",
        "file:///etc/passwd",
        "ftp://www.dropbox.com/x",
        "//www.dropbox.com/x",
        "/cd/0/get/a",
        "get/a",
        "not a url",
        "https://",
        "",
        "https://evil.example\\.dropbox.com/x",
        "https://%zz.dropbox.com/x",
        "https://a..dropbox.com/x",
        "https://dropbox.com./x",
        "https://www.dropbox.com@evil.example/x",
        "https://www.dropbox.com:443@evil.example/x",
        "https://[::1]/x",
        "https://127.0.0.1/x",
        "https://www.dropbox.com%2f@evil.example/",
    ];
    for target in targets {
        let (result, seen) = fetch_run(LINK, ok(vec![redirect(302, target)]));
        assert_refused(result);
        assert_eq!(seen.len(), 1, "{target}");
        let (result, seen) = read_run(LINK, ok(vec![redirect(302, target)]));
        assert_refused(result);
        assert_eq!(seen.len(), 1, "{target}");
    }
    // An explicit `:443` and a mixed-case scheme and host are the same allowed target: the
    // parser lowercases both and drops the default port, so it must be followed.
    let (result, seen) = fetch_run(
        LINK,
        ok(vec![
            redirect(302, "HTTPS://WWW.DROPBOX.COM:443/x"),
            part("abcd"),
        ]),
    );
    assert_eq!(result.unwrap().body, b"abcd");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].url, "https://www.dropbox.com/x");
    // A redirect loop: back to the first URL, and a cycle between two targets. No request
    // follows the repeat.
    let first = "https://www.dropbox.com/scl/fi/zzpathzz/game.bin?rlkey=MARK123&dl=1";
    let (result, seen) = fetch_run(LINK, ok(vec![redirect(302, first)]));
    assert_refused(result);
    assert_eq!(seen.len(), 1);
    // The same URL with a fragment only: normalised without its fragment it is the first URL,
    // so no second request is sent.
    let again = format!("{first}#again");
    let (result, seen) = fetch_run(LINK, ok(vec![redirect(302, &again)]));
    assert_refused(result);
    assert_eq!(seen.len(), 1);
    let (result, seen) = fetch_run(
        LINK,
        ok(vec![
            redirect(302, &hop(1)),
            redirect(302, &hop(2)),
            redirect(302, &hop(1)),
        ]),
    );
    assert_refused(result);
    assert_eq!(seen.len(), 3);
    let (result, seen) = read_run(
        LINK,
        ok(vec![redirect(302, &hop(1)), redirect(302, &hop(1))]),
    );
    assert_refused(result);
    assert_eq!(seen.len(), 2);
    // A 3xx without Location, for every redirect status.
    for status in [301, 302, 303, 307, 308] {
        let (result, seen) = fetch_run(LINK, ok(vec![Response::new(status, "")]));
        assert_refused(result);
        assert_eq!(seen.len(), 1);
    }
    // An invalid link is refused before anything is sent.
    for link in [
        "http://www.dropbox.com/s/x?dl=0",
        "https://evil.example/s/x?dl=0",
        "https://evil.example\\.dropbox.com/s/x?dl=0",
        "https://dropbox.com.evil.example/s/x",
        "https://user@www.dropbox.com/s/x",
        "https://www.dropbox.com:8443/s/x",
        "ftp://www.dropbox.com/s/x",
        "not a url",
    ] {
        let (result, seen) = fetch_run(link, vec![]);
        assert_refused(result);
        assert!(seen.is_empty(), "{link}");
        let (result, seen) = read_run(link, vec![]);
        assert_refused(result);
        assert!(seen.is_empty(), "{link}");
    }
}

#[test]
fn a_raw_backslash_is_refused_before_parsing() {
    // The `url` parser reads a raw `\` as `/` (WHATWG), so without the check on the raw text
    // each of these would parse to an allowed Dropbox URL and be sent. The backslash itself is
    // the only reason they are refused.
    for target in [
        "https://www.dropbox.com\\@evil.example/",
        "https://www.dropbox.com\\x",
        "https://uc1.dropboxusercontent.com\\@evil.example/",
    ] {
        let (result, seen) = fetch_run(LINK, ok(vec![redirect(302, target)]));
        assert_refused(result);
        assert_eq!(seen.len(), 1, "{target}");
        let (result, seen) = read_run(LINK, ok(vec![redirect(302, target)]));
        assert_refused(result);
        assert_eq!(seen.len(), 1, "{target}");
    }
}

#[test]
fn dl_is_forced_to_one() {
    let base = "https://www.dropbox.com/s/abc/game.bin";
    let cases: [(String, Vec<&str>); 5] = [
        (format!("{base}?dl=0"), vec!["dl=1"]),
        (base.to_string(), vec!["dl=1"]),
        (format!("{base}?rlkey=K&dl=0"), vec!["rlkey=K", "dl=1"]),
        (format!("{base}?dl=1"), vec!["dl=1"]),
        (format!("{base}?dl=0&rlkey=K"), vec!["rlkey=K", "dl=1"]),
    ];
    for (link, wanted) in cases {
        let (result, seen) = fetch_run(&link, ok(vec![part("abcd")]));
        result.unwrap();
        let url = &seen[0].url;
        assert!(url.starts_with(base), "{url}");
        let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params: Vec<&str> = query.split('&').collect();
        assert_eq!(params.len(), wanted.len(), "{url}");
        for want in wanted {
            assert_eq!(params.iter().filter(|p| **p == want).count(), 1, "{url}");
        }
        assert_eq!(params.iter().filter(|p| p.starts_with("dl=")).count(), 1);
        if link.ends_with("?dl=1") {
            assert_eq!(url, &link);
        }
        let (result, seen) = read_run(&link, ok(vec![Response::new(200, "x")]));
        result.unwrap();
        assert!(seen[0].url.split('?').nth(1).unwrap().contains("dl=1"));
    }
}

#[test]
fn a_removed_link_is_not_found() {
    for content_type in [
        "text/html",
        "text/html; charset=utf-8",
        "TEXT/HTML",
        "Text/Html; Charset=UTF-8",
    ] {
        let page = || Response::new(200, "<html>gone</html>").header("Content-Type", content_type);
        let (result, _) = fetch_run(LINK, ok(vec![page()]));
        match result {
            Err(Error::NotFound(text)) => assert_eq!(text, PATH),
            other => panic!("{content_type}: {other:?}"),
        }
        let (result, _) = read_run(LINK, ok(vec![page()]));
        match result {
            Err(Error::NotFound(text)) => assert_eq!(text, PATH),
            other => panic!("{content_type}: {other:?}"),
        }
        // After a redirect too.
        let hop = "https://uc1.dropboxusercontent.com/cd/0/get/a";
        let (result, _) = fetch_run(LINK, ok(vec![redirect(302, hop), page()]));
        assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
    }
    // Anything else is returned unjudged, including a `text/htmlish` type that merely starts
    // with `text/html`.
    for status in [200, 206] {
        for content_type in [Some("application/octet-stream"), Some("text/htmlish"), None] {
            let mut response = Response::new(status, "abcd");
            if let Some(content_type) = content_type {
                response = response.header("Content-Type", content_type);
            }
            let (result, _) = fetch_run(LINK, ok(vec![response]));
            let answer = result.unwrap();
            assert_eq!(answer.status, status);
            assert_eq!(answer.body, b"abcd");
            assert_eq!(answer.content_type.as_deref(), content_type);
        }
    }
    for content_type in [Some("application/octet-stream"), Some("text/htmlish"), None] {
        let mut response = Response::new(200, "abcd");
        if let Some(content_type) = content_type {
            response = response.header("Content-Type", content_type);
        }
        let (result, _) = read_run(LINK, ok(vec![response]));
        assert_eq!(result.unwrap(), b"abcd");
    }
    let (result, _) = fetch_run(LINK, ok(vec![Response::new(416, "")]));
    let answer = result.unwrap();
    assert_eq!(answer.status, 416);
    assert!(answer.body.is_empty());
}

#[test]
fn status_mapping() {
    for status in [401, 403] {
        let (result, _) = fetch_run(LINK, ok(vec![Response::new(status, "")]));
        assert!(matches!(result, Err(Error::AuthFailed)), "{status}");
        let (result, _) = read_run(LINK, ok(vec![Response::new(status, "")]));
        assert!(matches!(result, Err(Error::AuthFailed)), "{status}");
    }
    let (result, _) = fetch_run(LINK, ok(vec![Response::new(404, "")]));
    match result {
        Err(Error::NotFound(text)) => assert_eq!(text, PATH),
        other => panic!("{other:?}"),
    }
    let (result, _) = read_run(LINK, ok(vec![Response::new(404, "")]));
    assert!(matches!(result, Err(Error::NotFound(_))));
    for status in std::iter::once(429).chain(500..=599) {
        let (result, _) = fetch_run(LINK, ok(vec![Response::new(status, "")]));
        assert!(matches!(result, Err(Error::Server(_))), "{status}");
        let (result, _) = read_run(LINK, ok(vec![Response::new(status, "")]));
        assert!(matches!(result, Err(Error::Server(_))), "{status}");
    }
    // A busy service is retryable by its status, not a fixed text: 429 and 503 alike.
    for status in [429, 503] {
        for error in [
            fetch_run(LINK, ok(vec![Response::new(status, "")]))
                .0
                .unwrap_err(),
            read_run(LINK, ok(vec![Response::new(status, "")]))
                .0
                .unwrap_err(),
        ] {
            assert_eq!(error.class(), Class::Retryable, "{status}: {error:?}");
        }
    }
    // read_bounded takes 200 only; any other status is an `Error::Server`.
    let (result, _) = read_run(LINK, ok(vec![part("abcd")]));
    assert!(matches!(result, Err(Error::Server(_))), "{result:?}");
    // The same status after a redirect maps the same way.
    let hop = "https://uc1.dropboxusercontent.com/cd/0/get/a";
    let (result, _) = fetch_run(LINK, ok(vec![redirect(302, hop), Response::new(403, "")]));
    assert!(matches!(result, Err(Error::AuthFailed)));
}

#[test]
fn identity_is_always_none() {
    let (result, _) = fetch_run(LINK, ok(vec![part("abcd").header("ETag", "\"abc\"")]));
    assert_eq!(result.unwrap().identity, None);
    let (result, _) = fetch_run(
        LINK,
        ok(vec![Response::new(200, "abcd").header("ETag", "\"abc\"")]),
    );
    assert_eq!(result.unwrap().identity, None);
    let (result, _) = fetch_run(LINK, ok(vec![part("abcd")]));
    assert_eq!(result.unwrap().identity, None);
}

#[test]
fn no_link_or_key_in_any_error() {
    let one = "https://uc1.dropboxusercontent.com/cd/0/get/a";
    let page = || Response::new(200, "<html></html>").header("Content-Type", "text/html");
    let mut scripts: Vec<Vec<Result<Response>>> = vec![
        ok(vec![Response::new(302, "")]),
        ok(vec![redirect(
            302,
            "https://evil.example/zzpathzz?rlkey=MARK123",
        )]),
        ok(vec![redirect(302, "http://www.dropbox.com/zzpathzz")]),
        ok((1..=5).map(|n| redirect(302, &hop(n))).collect()),
        ok(vec![redirect(302, one), page()]),
        ok(vec![page()]),
        vec![Err(Error::Unreachable(
            "connect to www.dropbox.com failed for /scl/fi/zzpathzz?rlkey=MARK123".into(),
        ))],
        vec![
            Ok(redirect(302, one)),
            Err(Error::Unreachable(
                "connect to www.dropbox.com failed for /scl/fi/zzpathzz?rlkey=MARK123".into(),
            )),
        ],
    ];
    for status in [401, 403, 404, 429, 500, 503, 599, 301] {
        scripts.push(ok(vec![Response::new(status, "")]));
    }
    let leaks = [
        "MARK123",
        "zzpathzz",
        "/scl/fi",
        "dropbox.com",
        "dropboxusercontent.com",
        "evil.example",
    ];
    let check = |error: &Error| {
        for text in [format!("{error}"), format!("{error:?}")] {
            for leak in leaks {
                assert!(!text.contains(leak), "{leak} in {text}");
            }
        }
    };
    for script in &scripts {
        for kind in 0..2 {
            let answers: Vec<Result<Response>> = script
                .iter()
                .map(|r| match r {
                    Ok(r) => Ok(r.clone()),
                    Err(error) => Err(error.clone()),
                })
                .collect();
            let error = if kind == 0 {
                fetch_run(LINK, answers).0.unwrap_err()
            } else {
                read_run(LINK, answers).0.unwrap_err()
            };
            check(&error);
        }
    }
    // Every transport variant that can carry free text — the host, the link's path or its
    // `rlkey` — becomes a fixed sentence with none of it, and keeps its kind and retry class.
    let noisy = "connect to www.dropbox.com failed for /scl/fi/zzpathzz?rlkey=MARK123";
    for error in [
        Error::Unreachable(noisy.into()),
        Error::Io(noisy.into()),
        Error::Server(noisy.into()),
        Error::Server(format!("dropbox-link 503 {noisy}")),
    ] {
        let class = error.class();
        for kind in 0..2 {
            let answers = vec![Err(error.clone())];
            let surfaced = if kind == 0 {
                fetch_run(LINK, answers).0.unwrap_err()
            } else {
                read_run(LINK, answers).0.unwrap_err()
            };
            check(&surfaced);
            assert_eq!(surfaced.class(), class, "{surfaced:?}");
            match (&error, &surfaced) {
                (Error::Unreachable(_), Error::Unreachable(_))
                | (Error::Io(_), Error::Io(_))
                | (Error::Server(_), Error::Server(_)) => {}
                other => panic!("the kind changed: {other:?}"),
            }
        }
    }
    // An unsafe link and a missing link too.
    check(
        &fetch_run("https://evil.example/zzpathzz?rlkey=MARK123", vec![])
            .0
            .unwrap_err(),
    );
    check(
        &read_run("http://www.dropbox.com/zzpathzz?rlkey=MARK123", vec![])
            .0
            .unwrap_err(),
    );
    // The errors are the real ones, not a stub's: each failing case keeps its own kind. A
    // transport that never answered is rewritten to a fixed sentence, still retryable, so
    // nothing of the host or the link's key can leak through it.
    let error = fetch_run(
        LINK,
        vec![Err(Error::Unreachable(
            "connect to www.dropbox.com failed for /scl/fi/zzpathzz?rlkey=MARK123".into(),
        ))],
    )
    .0
    .unwrap_err();
    assert!(matches!(error, Error::Unreachable(_)), "{error:?}");
    assert_eq!(error.class(), Class::Retryable);
    let error = fetch_run(LINK, ok(vec![page()])).0.unwrap_err();
    assert!(matches!(error, Error::NotFound(_)), "{error:?}");
    assert_refused(fetch_run(LINK, ok((1..=5).map(|n| redirect(302, &hop(n))).collect())).0);
}

#[test]
fn every_transport_error_variant_is_scrubbed() {
    // The host, the link's path and its `rlkey` in every place a transport could put them.
    let noisy = "connect to www.dropbox.com failed for /scl/fi/zzpathzz?rlkey=MARK123";
    let leaks = ["MARK123", "zzpathzz", "/scl/fi", "dropbox.com"];
    let check = |error: &Error| {
        for text in [format!("{error}"), format!("{error:?}")] {
            for leak in leaks {
                assert!(!text.contains(leak), "{leak} in {text}");
            }
        }
    };
    let surfaced = |error: &Error, read: bool| {
        let answers = vec![Err(error.clone())];
        if read {
            read_run(LINK, answers).0.unwrap_err()
        } else {
            fetch_run(LINK, answers).0.unwrap_err()
        }
    };

    // An over-limit refusal keeps `is_over_limit`'s verdict, so `over_bound` still maps it to
    // `range_unsupported` (a range read) / `manifest_invalid` (a whole read), naming only the
    // game path, whatever text the transport used.
    for error in [
        Error::TooLarge(format!("the answer is too large for {noisy}")),
        Error::Server(format!(
            "HTTP response body exceeds the 4-byte limit for {noisy}"
        )),
        Error::Unreachable(format!("the answer is larger than allowed: {noisy}")),
    ] {
        let caught = surfaced(&error, false);
        check(&caught);
        assert!(matches!(caught, Error::RangeUnsupported(_)), "{caught:?}");
        let caught = surfaced(&error, true);
        check(&caught);
        assert!(matches!(caught, Error::ManifestInvalid(_)), "{caught:?}");
    }

    // A busy service keeps its variant, its retry class and the seconds it was told to wait;
    // only the message text is gone.
    let busy = Error::RateLimited {
        message: noisy.into(),
        retry_after_secs: Some(42),
    };
    for read in [false, true] {
        let caught = surfaced(&busy, read);
        check(&caught);
        assert_eq!(caught.class(), Class::Retryable, "{caught:?}");
        match caught {
            Error::RateLimited {
                message,
                retry_after_secs,
            } => {
                assert_eq!(retry_after_secs, Some(42), "{message}");
            }
            other => panic!("the kind changed: {other:?}"),
        }
    }

    // Any other text a transport carries is scrubbed with its kind and class kept.
    for error in [
        Error::NotFound(noisy.into()),
        Error::ReauthNeeded(noisy.into()),
        Error::Io(noisy.into()),
        Error::Server(noisy.into()),
        Error::Unreachable(noisy.into()),
    ] {
        let class = error.class();
        for read in [false, true] {
            let caught = surfaced(&error, read);
            check(&caught);
            assert_eq!(caught.class(), class, "{caught:?}");
            assert_eq!(
                std::mem::discriminant(&caught),
                std::mem::discriminant(&error),
                "the kind changed: {caught:?} vs {error:?}"
            );
        }
    }
}

#[test]
fn a_real_transport_error_carries_no_host_path_or_key() {
    // A transport that sends the request the real one built the way a redirect would, with a
    // URL that names a closed port, the link's path and its `rlkey`: the genuine error text
    // from the real transport carries the host, so this proves `LinkSource` scrubs it.
    struct Replacing {
        inner: UreqTransport,
        url: String,
    }
    impl Transport for Replacing {
        fn send(&self, request: &Request) -> Result<Response> {
            let mut request = request.clone();
            request.url = self.url.clone();
            self.inner.send(&request)
        }
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let url = format!("http://127.0.0.1:{port}/scl/fi/zzpathzz?rlkey=MARK123");

    // The raw transport error from the same call does name the host: the check below can fail.
    let raw = UreqTransport::new()
        .send(&Request::new("GET", &url))
        .unwrap_err();
    assert!(format!("{raw}").contains("127.0.0.1"), "{raw:?}");

    let transport = Arc::new(Replacing {
        inner: UreqTransport::new(),
        url,
    });
    let mut links = BTreeMap::new();
    links.insert(PATH.to_string(), LINK.to_string());
    let source = LinkSource::new(links, transport);
    let leaks = [
        "127.0.0.1".to_string(),
        port.to_string(),
        "zzpathzz".to_string(),
        "MARK123".to_string(),
    ];
    for error in [
        source.fetch(PATH, 0, 4).unwrap_err(),
        source.read_bounded(PATH, 100).unwrap_err(),
    ] {
        for text in [format!("{error}"), format!("{error:?}")] {
            for leak in &leaks {
                assert!(!text.contains(leak), "{leak} in {text}");
            }
        }
    }
}
