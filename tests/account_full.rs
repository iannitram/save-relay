//! A full cloud account (#371, ROADMAP K18): where the service says the account is full on an
//! upload, the error is `account_full`, not a bare status. Dropbox answers 409
//! `insufficient_space`, a WebDAV server 507, Google Drive 403 `storageQuotaExceeded`. Each
//! client runs over its fake; only the upload itself is answered as a full account would.
//! `WebDav`'s locked tests pin a 507 to `Error::Server("PUT <path>: 507")`, so there the value
//! keeps that shape and the code, the class and the text are what say "full".

use save_relay::clients::Client;
use save_relay::creds::Secret;
use save_relay::dropbox::{classify, Dropbox, Op, Outcome};
use save_relay::error::Class;
use save_relay::fake::{FakeDrive, FakeDropbox, REFRESH_TOKEN};
use save_relay::gdrive::{Drive, UPLOAD};
use save_relay::http::{Request, Response, Transport};
use save_relay::oauth::{TokenSource, DROPBOX, GOOGLE};
use save_relay::remote::{Precondition, Remote};
use save_relay::webdav::WebDav;
use save_relay::{Error, Result};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// Passes every request to the fake service, except an upload: that gets `answer`.
struct FullAccount<T: Transport> {
    inner: Arc<T>,
    is_upload: fn(&Request) -> bool,
    answer: fn() -> Response,
    refused: AtomicU32,
}

impl<T: Transport> Transport for FullAccount<T> {
    fn send(&self, request: &Request) -> Result<Response> {
        if (self.is_upload)(request) {
            self.refused.fetch_add(1, Ordering::SeqCst);
            return Ok((self.answer)());
        }
        self.inner.send(request)
    }
}

fn client() -> Client {
    Client {
        id: "test",
        secret: None,
    }
}

fn assert_full(error: Error, service: &str) {
    assert_eq!(error.code(), "account_full", "{error:?}");
    assert_eq!(error.class(), Class::Fatal);
    let text = error.to_string();
    assert!(text.contains(service) && text.contains("full"), "{text}");
    assert_eq!(save_relay::api::exit_code(&error), 5);
}

#[test]
fn dropbox_insufficient_space_on_an_upload_is_account_full() {
    let fake = Arc::new(FakeDropbox::new());
    let full = Arc::new(FullAccount {
        inner: fake.clone(),
        is_upload: |request| request.url.contains("/files/upload"),
        answer: || {
            Response::new(
                409,
                r#"{"error_summary":"path/insufficient_space/..","error":{".tag":"path"}}"#,
            )
        },
        refused: AtomicU32::new(0),
    });
    let tokens = TokenSource::new(
        &DROPBOX,
        client(),
        Secret::new(REFRESH_TOKEN),
        full.clone(),
        || 1000,
    );
    let dropbox = Dropbox::with_sleep(tokens, full.clone(), |_| {
        panic!("a full account is not retried")
    });
    dropbox.mkcol("game").unwrap();
    let error = dropbox
        .put("game/state.json", b"{}", &Precondition::Any)
        .unwrap_err();
    assert_eq!(error, Error::AccountFull("Dropbox".into()));
    assert_full(error, "Dropbox");
    assert_eq!(full.refused.load(Ordering::SeqCst), 1, "asked once");
    assert!(fake.file_paths().is_empty(), "nothing was written");

    // The same tag under a copy or move destination; never on a read.
    assert_eq!(
        classify(
            Op::Copy,
            409,
            r#"{"error_summary":"to/insufficient_space/."}"#,
            "a"
        ),
        Outcome::Err(Error::AccountFull("Dropbox".into()))
    );
    assert!(matches!(
        classify(
            Op::Get,
            409,
            r#"{"error_summary":"path/insufficient_space/."}"#,
            "a"
        ),
        Outcome::Err(Error::Server(_))
    ));
}

#[test]
fn dropbox_insufficient_space_on_a_streamed_upload_is_account_full() {
    let fake = Arc::new(FakeDropbox::new());
    let full = Arc::new(FullAccount {
        inner: fake.clone(),
        is_upload: |request| request.url.contains("/files/upload_session/finish"),
        answer: || {
            Response::new(
                409,
                r#"{"error_summary":"path/insufficient_space/..","error":{".tag":"path","path":{".tag":"insufficient_space"}}}"#,
            )
        },
        refused: AtomicU32::new(0),
    });
    let tokens = TokenSource::new(
        &DROPBOX,
        client(),
        Secret::new(REFRESH_TOKEN),
        full.clone(),
        || 1000,
    );
    let dropbox = Dropbox::with_sleep(tokens, full.clone(), |_| {
        panic!("a full account is not retried")
    })
    .with_streaming(4, 4);
    dropbox.mkcol("game").unwrap();
    let mut body = std::io::Cursor::new(b"0123456789".to_vec());
    let error = dropbox
        .put_file("game/big.sav", &mut body, 10, &Precondition::Any)
        .unwrap_err();
    assert_eq!(error, Error::AccountFull("Dropbox".into()));
    assert_full(error, "Dropbox");
    assert_eq!(full.refused.load(Ordering::SeqCst), 1, "asked once");
    assert!(fake.file_paths().is_empty(), "nothing was written");
}

struct Scripted(fn(&Request) -> Response);

impl Transport for Scripted {
    fn send(&self, request: &Request) -> Result<Response> {
        Ok((self.0)(request))
    }
}

#[test]
fn a_webdav_507_on_an_upload_is_account_full() {
    let webdav = WebDav::new(
        "https://cloud.test/remote.php/dav/files/alex/",
        "alex",
        Secret::new("app-password"),
        Arc::new(Scripted(|request| match request.method.as_str() {
            "PUT" | "MKCOL" | "COPY" | "MOVE" => Response::new(507, "Insufficient Storage"),
            _ => Response::new(500, ""),
        })),
    );
    assert_full(
        webdav
            .put("save-relay/game/state.json", b"{}", &Precondition::Any)
            .unwrap_err(),
        "Nextcloud",
    );
    assert_full(webdav.mkcol("save-relay/game").unwrap_err(), "Nextcloud");
    assert_full(webdav.copy("a", "b").unwrap_err(), "Nextcloud");
    assert_full(webdav.move_to("a", "b").unwrap_err(), "Nextcloud");
    // A read that fails with a 5xx is not a full account.
    assert_eq!(webdav.get("a").unwrap_err().code(), "server_error");
}

#[test]
// The fake's re-entrant hooks run on one thread; `Transport`'s seam still takes an `Arc`.
#[allow(clippy::arc_with_non_send_sync)]
fn drive_storage_quota_exceeded_on_an_upload_is_account_full() {
    let fake = Arc::new(FakeDrive::new());
    let full = Arc::new(FullAccount {
        inner: fake.clone(),
        is_upload: |request| request.url.starts_with(UPLOAD),
        answer: || {
            Response::new(
                403,
                r#"{"error":{"code":403,"errors":[{"domain":"global","reason":"storageQuotaExceeded","message":"quota"}]}}"#,
            )
        },
        refused: AtomicU32::new(0),
    });
    let tokens = TokenSource::new(
        &GOOGLE,
        client(),
        Secret::new(REFRESH_TOKEN),
        full.clone(),
        || 1000,
    );
    let drive = Drive::new(tokens, full.clone(), || 1000)
        .with_wait(Arc::new(|_| panic!("a full account is not retried")));
    let error = drive
        .put("state.json", b"{}", &Precondition::Any)
        .unwrap_err();
    assert_eq!(error, Error::AccountFull("Google Drive".into()));
    assert_full(error, "Google Drive");
    assert_eq!(full.refused.load(Ordering::SeqCst), 1, "asked once");
    assert!(fake.file_paths().is_empty(), "nothing was written");
}
