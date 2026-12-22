//! The GET and the ranged-answer step that every HTTP game-file source shares: one place for
//! the status mapping and the four headers the engine judges.

use crate::error::{Error, Result};
use crate::gamefiles::RangeAnswer;
use crate::http::{Request, Response, Transport};
use crate::webdav::strong_etag;

/// A game-file GET: `Accept-Encoding: identity`, the answer bounded to `max` bytes, with
/// `extra` headers in order, and `Authorization: <auth>` when `auth` is given. An
/// `Authorization` entry in `extra` is ignored: only `auth` can set it. 401/403 is
/// `AuthFailed`, 404 is `NotFound(path)`, 412 is `RemoteRevised`, 429 and 5xx are
/// `RateLimited("<label> <status>")` when a `Retry-After` parses, else
/// `Server("<label> <status>")` (retryable only when `<label> ` is one of the status prefixes
/// `Error::class` reads, so not for `nextcloud-public`), and a body past `max` is
/// `over_bound`'s `RangeUnsupported`. Any other status is returned for the caller to judge. No
/// response text reaches an error.
pub(crate) fn game_get(
    transport: &dyn Transport,
    url: &str,
    auth: Option<&str>,
    label: &str,
    path: &str,
    extra: &[(&str, String)],
    max: usize,
) -> Result<Response> {
    let mut request = Request::new("GET", url);
    if let Some(auth) = auth {
        request = request.header("Authorization", auth);
    }
    request = request
        .header("Accept-Encoding", "identity")
        .max_response_bytes(max);
    for (name, value) in extra {
        if name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        request = request.header(name, value);
    }
    let response = transport
        .send(&request)
        .map_err(|error| crate::gamefiles::over_bound(error, path))?;
    match response.status {
        401 | 403 => Err(Error::AuthFailed),
        404 => Err(Error::NotFound(path.to_string())),
        412 => Err(Error::RemoteRevised(format!(
            "{path} has another ETag on the server now"
        ))),
        status @ (429 | 500..=599) => {
            let message = format!("{label} {status}");
            match response
                .header_value("Retry-After")
                .and_then(|value| crate::http::retry_after_seconds(value, crate::stamp::now()))
            {
                Some(seconds) => Err(Error::RateLimited {
                    message,
                    retry_after_secs: Some(seconds),
                }),
                None => Err(Error::Server(message)),
            }
        }
        _ => Ok(response),
    }
}

/// The `200 | 206 | 416` answer to a ranged GET as a `RangeAnswer`, unjudged; any other status
/// is `Server("<label> <status> for <path>")`.
pub(crate) fn range_answer(response: Response, label: &str, path: &str) -> Result<RangeAnswer> {
    match response.status {
        200 | 206 | 416 => {}
        status => return Err(Error::Server(format!("{label} {status} for {path}"))),
    }
    let header = |name: &str| response.header_value(name).map(str::to_string);
    Ok(RangeAnswer {
        status: response.status,
        content_range: header("Content-Range"),
        content_encoding: header("Content-Encoding"),
        content_type: header("Content-Type"),
        identity: strong_etag(response.header_value("ETag")),
        body: response.body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Records every request and answers with a canned result.
    struct Fake {
        seen: Mutex<Vec<Request>>,
        answer: Mutex<Option<Result<Response>>>,
    }

    impl Fake {
        fn new(answer: Result<Response>) -> Fake {
            Fake {
                seen: Mutex::new(Vec::new()),
                answer: Mutex::new(Some(answer)),
            }
        }
        fn status(status: u16) -> Fake {
            Fake::new(Ok(Response::new(status, "")))
        }
        fn request(&self) -> Request {
            self.seen.lock().unwrap().remove(0)
        }
    }

    impl Transport for Fake {
        fn send(&self, request: &Request) -> Result<Response> {
            self.seen.lock().unwrap().push(request.clone());
            self.answer.lock().unwrap().take().expect("one request")
        }
    }

    fn get(fake: &Fake, auth: Option<&str>) -> Result<Response> {
        game_get(fake, "https://h.test/f", auth, "lbl", "a/f", &[], 10)
    }

    fn count(request: &Request, name: &str) -> usize {
        request
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .count()
    }

    #[test]
    fn auth_some_sends_the_header_once() {
        let fake = Fake::status(200);
        get(&fake, Some("Basic x")).unwrap();
        let request = fake.request();
        assert_eq!(count(&request, "Authorization"), 1);
        assert!(request
            .headers
            .contains(&("Authorization".to_string(), "Basic x".to_string())));
    }

    #[test]
    fn auth_none_sends_no_authorization_header() {
        let fake = Fake::status(200);
        get(&fake, None).unwrap();
        assert_eq!(count(&fake.request(), "Authorization"), 0);
    }

    #[test]
    fn every_request_asks_for_identity_encoding() {
        let fake = Fake::status(200);
        let extra = [
            ("Range", "bytes=0-9".to_string()),
            ("If-Match", "\"e\"".to_string()),
        ];
        game_get(&fake, "https://h.test/f", None, "lbl", "a/f", &extra, 77).unwrap();
        let request = fake.request();
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, "https://h.test/f");
        assert_eq!(
            request.headers,
            vec![
                ("Accept-Encoding".to_string(), "identity".to_string()),
                ("Range".to_string(), "bytes=0-9".to_string()),
                ("If-Match".to_string(), "\"e\"".to_string()),
            ]
        );
        assert_eq!(request.max_response_bytes, Some(77));
    }

    #[test]
    fn status_mapping_table() {
        for status in [401, 403] {
            let error = get(&Fake::status(status), None).unwrap_err();
            assert!(matches!(error, Error::AuthFailed), "{status}");
        }
        match get(&Fake::status(404), None).unwrap_err() {
            Error::NotFound(text) => assert_eq!(text, "a/f"),
            other => panic!("{other:?}"),
        }
        match get(&Fake::status(412), None).unwrap_err() {
            Error::RemoteRevised(text) => assert!(text.contains("a/f"), "{text}"),
            other => panic!("{other:?}"),
        }
        for status in [429, 500, 503] {
            match get(&Fake::status(status), None).unwrap_err() {
                Error::Server(text) => assert_eq!(text, format!("lbl {status}")),
                other => panic!("{other:?}"),
            }
        }
        for status in [200, 206, 416] {
            let response = get(&Fake::status(status), None).unwrap();
            assert_eq!(response.status, status);
        }
    }

    #[test]
    fn an_oversized_body_is_range_unsupported() {
        let fake = Fake::new(Err(Error::TooLarge("big".into())));
        let error = get(&fake, None).unwrap_err();
        assert!(matches!(error, Error::RangeUnsupported(_)), "{error:?}");
    }

    #[test]
    fn range_answer_copies_the_four_headers() {
        let response = Response::new(206, "abc")
            .header("Content-Range", "bytes 0-2/9")
            .header("Content-Encoding", "identity")
            .header("Content-Type", "application/octet-stream")
            .header("ETag", "\"x\"");
        let answer = range_answer(response, "lbl", "a/f").unwrap();
        assert_eq!(answer.status, 206);
        assert_eq!(answer.content_range.as_deref(), Some("bytes 0-2/9"));
        assert_eq!(answer.content_encoding.as_deref(), Some("identity"));
        assert_eq!(
            answer.content_type.as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(answer.identity.as_deref(), Some("\"x\""));
        assert_eq!(answer.body, b"abc");

        for tag in ["W/\"x\"", "x"] {
            let response = Response::new(206, "").header("ETag", tag);
            assert_eq!(range_answer(response, "lbl", "a/f").unwrap().identity, None);
        }
        for status in [200, 416] {
            assert_eq!(
                range_answer(Response::new(status, ""), "lbl", "a/f")
                    .unwrap()
                    .status,
                status
            );
        }
        for status in [404, 301] {
            match range_answer(Response::new(status, ""), "lbl", "a/f").unwrap_err() {
                Error::Server(text) => assert_eq!(text, format!("lbl {status} for a/f")),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn an_authorization_entry_in_extra_is_ignored() {
        let fake = Fake::status(200);
        let extra = [
            ("Authorization", "Bearer leak".to_string()),
            ("authorization", "Bearer leak2".to_string()),
        ];
        game_get(&fake, "https://h.test/f", None, "lbl", "a/f", &extra, 10).unwrap();
        let request = fake.request();
        assert_eq!(count(&request, "Authorization"), 0);

        let fake = Fake::status(200);
        let extra = [("AUTHORIZATION", "Bearer leak".to_string())];
        game_get(
            &fake,
            "https://h.test/f",
            Some("Basic x"),
            "lbl",
            "a/f",
            &extra,
            10,
        )
        .unwrap();
        let request = fake.request();
        assert_eq!(count(&request, "Authorization"), 1);
        assert!(request
            .headers
            .contains(&("Authorization".to_string(), "Basic x".to_string())));

        let fake = Fake::status(200);
        let extra = [
            ("AUTHORIZATION", "Bearer leak".to_string()),
            ("Range", "bytes=0-9".to_string()),
        ];
        game_get(
            &fake,
            "https://h.test/f",
            Some("Basic x"),
            "lbl",
            "a/f",
            &extra,
            10,
        )
        .unwrap();
        let request = fake.request();
        let names: Vec<&str> = request.headers.iter().map(|(n, _)| n.as_str()).collect();
        let encoding = names.iter().position(|n| *n == "Accept-Encoding").unwrap();
        let range = names.iter().position(|n| *n == "Range").unwrap();
        assert!(range > encoding);
        assert!(request
            .headers
            .contains(&("Range".to_string(), "bytes=0-9".to_string())));
    }

    #[test]
    fn webdav_error_text_is_unchanged() {
        let fake = Arc::new(Fake::status(429));
        let dav = crate::webdav::WebDav::new(
            "https://cloud.test/remote.php/dav/files/alex/",
            "alex",
            crate::creds::Secret::new("pw"),
            fake,
        );
        let error = crate::gamefiles::GameSource::fetch(&dav, "a/f", 0, 4).unwrap_err();
        match error {
            Error::Server(text) => assert_eq!(text, "webdav 429"),
            other => panic!("{other:?}"),
        }
    }
}
