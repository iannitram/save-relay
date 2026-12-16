//! #800: every WebDAV GET and PROPFIND asks for `Accept-Encoding: identity`, so an HTTPS front
//! end that compresses answers cannot suffix the ETag (`"<hash>-gzip"`) that later goes back as
//! `If-Match`. A fake server stands in for that front end.
use save_relay::creds::Secret;
use save_relay::http::{Request, Response, Transport};
use save_relay::remote::{Precondition, Remote};
use save_relay::webdav::WebDav;
use save_relay::{Error, Result};
use std::sync::{Arc, Mutex};

const FILES: &str = "https://cloud.test/remote.php/dav/files/alex/";
const STATE: &str = "https://cloud.test/remote.php/dav/files/alex/save-relay/state.json";

const LISTING: &str = r#"<d:multistatus xmlns:d="DAV:">
  <d:response><d:href>/remote.php/dav/files/alex/save-relay/</d:href>
  <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop>
  <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
</d:multistatus>"#;

struct Fake {
    log: Mutex<Vec<Request>>,
    tag: Mutex<String>,
}

fn identity(request: &Request) -> bool {
    request
        .header_value("Accept-Encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("identity"))
}

impl Transport for Fake {
    fn send(&self, request: &Request) -> Result<Response> {
        self.log.lock().unwrap().push(request.clone());
        let mut tag = self.tag.lock().unwrap();
        Ok(match (request.method.as_str(), request.url.as_str()) {
            ("GET", STATE) => {
                // The proxy compresses, and suffixes the tag, unless told not to.
                let shown = if identity(request) {
                    tag.clone()
                } else {
                    format!("\"{}-gzip\"", tag.trim_matches('"'))
                };
                Response::new(200, "{}").header("ETag", &shown)
            }
            ("PUT", STATE) => {
                if request.header_value("If-Match") == Some(tag.as_str()) {
                    *tag = "\"def456\"".to_string();
                    Response::new(204, "").header("ETag", &tag)
                } else {
                    Response::new(412, "")
                }
            }
            ("PROPFIND", _) => Response::new(207, LISTING),
            ("MKCOL", _) => Response::new(201, ""),
            ("MOVE", _) => Response::new(201, ""),
            _ => Response::new(404, ""),
        })
    }
}

fn dav() -> (WebDav, Arc<Fake>) {
    let fake = Arc::new(Fake {
        log: Mutex::new(Vec::new()),
        tag: Mutex::new("\"abc123\"".to_string()),
    });
    let transport: Arc<dyn Transport> = fake.clone();
    (
        WebDav::new(FILES, "alex", Secret::new("s3cret"), transport),
        fake,
    )
}

fn sent(fake: &Fake, method: &str) -> Vec<Request> {
    fake.log
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == method)
        .cloned()
        .collect()
}

#[test]
fn the_get_asks_for_identity_and_the_update_put_is_not_412() {
    let (webdav, fake) = dav();
    let (_, etag) = webdav.get("save-relay/state.json").unwrap();
    let get = &sent(&fake, "GET")[0];
    assert_eq!(get.header_value("Accept-Encoding"), Some("identity"));
    assert_eq!(etag, "\"abc123\"");
    let new = webdav
        .put("save-relay/state.json", b"{}", &Precondition::Match(etag))
        .expect("the update PUT is accepted");
    assert_eq!(new, "\"def456\"");
}

#[test]
fn without_identity_the_fake_proxy_suffixes_the_tag_and_the_put_fails() {
    // Documents the fake: a client that sent no Accept-Encoding gets "-gzip" and a 412.
    let (webdav, _) = dav();
    let err = webdav
        .put(
            "save-relay/state.json",
            b"{}",
            &Precondition::Match("\"abc123-gzip\"".into()),
        )
        .unwrap_err();
    assert_eq!(err, Error::Changed);
}

#[test]
fn the_listing_propfind_asks_for_identity() {
    let (webdav, fake) = dav();
    webdav.list("save-relay").unwrap();
    let propfind = &sent(&fake, "PROPFIND")[0];
    assert_eq!(propfind.header_value("Accept-Encoding"), Some("identity"));
    assert_eq!(propfind.header_value("Depth"), Some("1"));
}

#[test]
fn put_mkcol_and_move_carry_no_accept_encoding() {
    let (webdav, fake) = dav();
    webdav
        .put("save-relay/state.json", b"{}", &Precondition::Any)
        .ok();
    webdav.mkcol("save-relay/rev").unwrap();
    webdav.move_to("save-relay/a", "save-relay/b").unwrap();
    for method in ["PUT", "MKCOL", "MOVE"] {
        let requests = sent(&fake, method);
        assert_eq!(requests.len(), 1, "{method}");
        assert_eq!(
            requests[0].header_value("Accept-Encoding"),
            None,
            "{method}"
        );
    }
}
