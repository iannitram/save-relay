//! WebDAV game-file 429/5xx answers carry a parsed `Retry-After` as `RateLimited`.

use save_relay::creds::Secret;
use save_relay::error::Class;
use save_relay::gamefiles::GameSource;
use save_relay::http::{Request, Response, Transport};
use save_relay::webdav::WebDav;
use save_relay::{Error, Result};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const FILES: &str = "https://cloud.test/remote.php/dav/files/alex/";

struct Fake {
    replies: Mutex<VecDeque<Result<Response>>>,
}

impl Transport for Fake {
    fn send(&self, _: &Request) -> Result<Response> {
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("a reply was queued for this request")
    }
}

fn dav(reply: Response) -> WebDav {
    let fake = Arc::new(Fake {
        replies: Mutex::new(VecDeque::from([Ok(reply)])),
    });
    let transport: Arc<dyn Transport> = fake;
    WebDav::new(FILES, "alex", Secret::new("s3cret"), transport)
}

#[test]
fn integer_retry_after_is_rate_limited() {
    let webdav = dav(Response::new(429, "").header("Retry-After", "7"));
    let error = webdav.read_bounded("game/manifest.json", 1024).unwrap_err();
    assert_eq!(
        error,
        Error::RateLimited {
            message: "webdav 429".into(),
            retry_after_secs: Some(7),
        }
    );
    assert_eq!(error.class(), Class::Retryable);
    assert!(error.to_string().contains("webdav 429"));
}

#[test]
fn server_errors_with_retry_after_are_rate_limited_too() {
    for status in [500, 503, 599] {
        let webdav = dav(Response::new(status, "").header("Retry-After", "3"));
        let error = webdav.read_bounded("game/manifest.json", 1024).unwrap_err();
        assert_eq!(
            error,
            Error::RateLimited {
                message: format!("webdav {status}"),
                retry_after_secs: Some(3),
            }
        );
        assert_eq!(error.class(), Class::Retryable);
    }
}

#[test]
fn http_date_retry_after_carries_seconds_until_then() {
    let target = save_relay::stamp::parse_rfc3339("2100-01-01T00:00:00Z").unwrap();
    let before = save_relay::stamp::now();
    let webdav = dav(Response::new(503, "").header("Retry-After", "Fri, 01 Jan 2100 00:00:00 GMT"));
    let error = webdav.read_bounded("game/manifest.json", 1024).unwrap_err();
    let after = save_relay::stamp::now();
    match error {
        Error::RateLimited {
            message,
            retry_after_secs: Some(seconds),
        } => {
            assert_eq!(message, "webdav 503");
            assert!(
                seconds >= target - after && seconds <= target - before,
                "{seconds} not in {}..={}",
                target - after,
                target - before
            );
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[test]
fn past_http_date_is_zero_seconds() {
    let webdav = dav(Response::new(429, "").header("Retry-After", "Sun, 06 Nov 1994 08:49:37 GMT"));
    let error = webdav.read_bounded("game/manifest.json", 1024).unwrap_err();
    assert_eq!(
        error,
        Error::RateLimited {
            message: "webdav 429".into(),
            retry_after_secs: Some(0),
        }
    );
}

#[test]
fn no_header_or_bad_header_keeps_server_error() {
    for reply in [
        Response::new(429, ""),
        Response::new(503, ""),
        Response::new(429, "").header("Retry-After", "soon"),
        Response::new(503, "").header("Retry-After", ""),
    ] {
        let status = reply.status;
        let webdav = dav(reply);
        let error = webdav.read_bounded("game/manifest.json", 1024).unwrap_err();
        assert_eq!(error, Error::Server(format!("webdav {status}")));
        assert_eq!(error.class(), Class::Retryable);
    }
}
