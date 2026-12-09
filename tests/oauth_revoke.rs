//! `oauth::revoke` (K20): the provider endpoints, the request shapes, and which answers count as
//! revoked already. No network: a recording transport stands in for the provider.

use save_relay::creds::Secret;
use save_relay::http::{Request, Response, Transport};
use save_relay::oauth;
use save_relay::service::Service;
use save_relay::{Error, Result};
use std::sync::Mutex;

const TOKEN: &str = "refresh-token";

#[derive(Debug, Default, PartialEq, Eq)]
struct Seen {
    method: String,
    url: String,
    content_type: Option<String>,
    authorization: Option<String>,
    body: String,
}

#[derive(Clone, Copy)]
enum Answer {
    Status(u16, &'static str),
    Unreachable,
}

struct Recorder {
    answer: Answer,
    seen: Mutex<Option<Seen>>,
}

impl Recorder {
    fn answering(status: u16, body: &'static str) -> Recorder {
        Recorder {
            answer: Answer::Status(status, body),
            seen: Mutex::new(None),
        }
    }

    fn unreachable() -> Recorder {
        Recorder {
            answer: Answer::Unreachable,
            seen: Mutex::new(None),
        }
    }

    fn seen(&self) -> Option<Seen> {
        self.seen.lock().unwrap().take()
    }

    fn seen_once(&self) -> Seen {
        self.seen().expect("a request was expected")
    }
}

impl Transport for Recorder {
    fn send(&self, request: &Request) -> Result<Response> {
        *self.seen.lock().unwrap() = Some(Seen {
            method: request.method.clone(),
            url: request.url.clone(),
            content_type: request.header_value("Content-Type").map(str::to_string),
            authorization: request.header_value("Authorization").map(str::to_string),
            body: String::from_utf8_lossy(&request.body).into_owned(),
        });
        match self.answer {
            Answer::Status(status, body) => Ok(Response::new(status, body)),
            Answer::Unreachable => Err(Error::Unreachable("offline".into())),
        }
    }
}

fn token() -> Secret {
    Secret::new(TOKEN)
}

#[test]
fn google_revoke_posts_the_token_as_a_form() {
    let recorder = Recorder::answering(200, "{}");
    oauth::revoke(Service::Gdrive, &token(), &recorder).unwrap();
    let seen = recorder.seen_once();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.url, "https://oauth2.googleapis.com/revoke");
    assert_eq!(
        seen.content_type.as_deref(),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(seen.authorization, None);
    assert_eq!(seen.body, format!("token={TOKEN}"));
}

#[test]
fn google_400_with_invalid_token_is_already_revoked() {
    let recorder = Recorder::answering(400, r#"{"error":"invalid_token"}"#);
    assert!(oauth::revoke(Service::Gdrive, &token(), &recorder).is_ok());
}

#[test]
fn google_other_answers_are_server_errors() {
    for (status, body) in [
        (400, "not json"),
        (401, r#"{"error":"invalid_token"}"#),
        (500, r#"{"error":"invalid_token"}"#),
    ] {
        let recorder = Recorder::answering(status, body);
        match oauth::revoke(Service::Gdrive, &token(), &recorder) {
            Err(Error::Server(message)) => {
                assert_eq!(message, format!("token endpoint: {status}"));
            }
            other => panic!("expected a server error, got {other:?}"),
        }
    }
}

#[test]
fn dropbox_revoke_uses_a_bearer_and_an_empty_body() {
    let recorder = Recorder::answering(200, "{}");
    oauth::revoke(Service::Dropbox, &token(), &recorder).unwrap();
    let seen = recorder.seen_once();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.url, "https://api.dropboxapi.com/2/auth/token/revoke");
    assert_eq!(seen.content_type, None);
    assert_eq!(seen.authorization, Some(format!("Bearer {TOKEN}")));
    assert!(seen.body.is_empty());
}

#[test]
fn dropbox_401_is_already_revoked() {
    let recorder = Recorder::answering(401, r#"{"error_summary":"invalid_access_token/"}"#);
    assert!(oauth::revoke(Service::Dropbox, &token(), &recorder).is_ok());
}

#[test]
fn dropbox_other_answers_are_server_errors() {
    for status in [400, 403, 500] {
        let recorder = Recorder::answering(status, "{}");
        match oauth::revoke(Service::Dropbox, &token(), &recorder) {
            Err(Error::Server(message)) => {
                assert_eq!(message, format!("token endpoint: {status}"));
            }
            other => panic!("expected a server error, got {other:?}"),
        }
    }
}

#[test]
fn nextcloud_has_no_revocation_endpoint() {
    let recorder = Recorder::answering(200, "{}");
    match oauth::revoke(Service::Nextcloud, &token(), &recorder) {
        Err(Error::Usage(message)) => {
            assert_eq!(
                message,
                "Nextcloud uses an app password, not a token to revoke"
            );
        }
        other => panic!("expected a usage error, got {other:?}"),
    }
    assert!(recorder.seen().is_none(), "Nextcloud must not be called");
}

#[test]
fn a_network_failure_comes_back() {
    let recorder = Recorder::unreachable();
    match oauth::revoke(Service::Dropbox, &token(), &recorder) {
        Err(Error::Unreachable(why)) => assert_eq!(why, "offline"),
        other => panic!("expected an unreachable error, got {other:?}"),
    }
}
