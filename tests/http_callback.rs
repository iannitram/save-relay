//! `http::CallbackTransport` and `http::parse_wire` (#495): a crate consumer's own network behind
//! a closure that answers in the `SaveRelayResponse.toWire` layout. No feature is needed.

use save_relay::error::{Error, Result};
use save_relay::http::{
    is_over_limit, parse_wire, CallbackTransport, Request, Response, Transport,
};
use std::sync::{Arc, Mutex};

/// `SaveRelayResponse.toWire`: big-endian u32 status, u32 header length, header lines, body.
fn wire(status: u32, headers: &[u8], body: &[u8]) -> Vec<u8> {
    let mut wire = status.to_be_bytes().to_vec();
    wire.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    wire.extend_from_slice(headers);
    wire.extend_from_slice(body);
    wire
}

/// A transport whose callback always gives `answer`.
fn answering(answer: Option<Vec<u8>>) -> CallbackTransport {
    CallbackTransport::new(move |_, _, _, _, _| answer.clone())
}

fn send(answer: Option<Vec<u8>>, request: Request) -> Result<Response> {
    answering(answer).send(&request)
}

fn assert_unreachable(result: Result<Response>, case: &str) -> String {
    match result {
        Err(Error::Unreachable(message)) => message,
        other => panic!("{case}: expected Unreachable, got {other:?}"),
    }
}

#[test]
fn a_wire_answer_parses_into_status_headers_and_body() {
    let answer = wire(
        207,
        b"ETag: \"a:b\"\nContent-Type: text/xml\n",
        b"<d/>\0\xff",
    );
    let expected = Response::new(207, b"<d/>\0\xff".to_vec())
        .header("ETag", "\"a:b\"")
        .header("Content-Type", "text/xml");
    assert_eq!(parse_wire(&answer).unwrap(), expected);
    let sent = send(Some(answer), Request::new("PROPFIND", "https://h.example/")).unwrap();
    assert_eq!(sent, expected);
}

#[test]
fn a_wire_answer_may_have_no_headers_and_no_body() {
    assert_eq!(
        parse_wire(&wire(204, b"", b"")).unwrap(),
        Response::new(204, Vec::new())
    );
    assert_eq!(
        parse_wire(&wire(65535, b"", b"x")).unwrap(),
        Response::new(65535, b"x".to_vec())
    );
}

#[test]
fn a_malformed_or_missing_answer_is_unreachable() {
    let mut past_the_end = wire(200, b"A: b\n", b"");
    past_the_end[7] += 1;
    let mut huge_length = wire(200, b"", b"body");
    huge_length[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
    let cases = [
        ("empty", Vec::new()),
        ("7 bytes", wire(200, b"", b"")[..7].to_vec()),
        ("status 65536", wire(65536, b"", b"")),
        ("header length past the end", past_the_end),
        ("header length u32::MAX", huge_length),
        (
            "non-UTF-8 headers",
            wire(200, b"Authorization: SECRET-\xff\n", b""),
        ),
    ];
    for (case, answer) in cases {
        assert_unreachable(parse_wire(&answer), case);
        let request = Request::new("GET", "https://h.example/");
        let message = assert_unreachable(send(Some(answer), request), case);
        assert!(!message.contains("SECRET"), "{case}: {message}");
    }
    assert_unreachable(
        send(None, Request::new("GET", "https://h.example/")),
        "None",
    );
}

#[test]
fn the_callback_gets_the_request_as_header_lines_body_and_bound() {
    type Seen = (String, String, String, Vec<u8>, usize);
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let log = seen.clone();
    let transport = CallbackTransport::new(move |method, url, headers, body, max| {
        log.lock().unwrap().push((
            method.into(),
            url.into(),
            headers.into(),
            body.to_vec(),
            max,
        ));
        Some(wire(200, b"", b""))
    });
    transport
        .send(
            &Request::new("PUT", "https://h.example/a?b=c")
                .bearer("token")
                .header("If-Match", "\"1\"")
                .body(b"save\0bytes".to_vec())
                .max_response_bytes(4096),
        )
        .unwrap();
    transport
        .send(&Request::new("GET", "https://h.example/"))
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0],
        (
            "PUT".to_string(),
            "https://h.example/a?b=c".to_string(),
            "Authorization: Bearer token\nIf-Match: \"1\"\n".to_string(),
            b"save\0bytes".to_vec(),
            4096
        )
    );
    assert_eq!(
        seen[1],
        (
            "GET".to_string(),
            "https://h.example/".to_string(),
            String::new(),
            Vec::new(),
            0
        )
    );
}

#[test]
fn a_nul_in_method_url_or_headers_is_never_handed_to_the_callback() {
    let transport =
        CallbackTransport::new(|_, _, _, _, _| panic!("the callback must not be called"));
    let url = "https://h.example/";
    for (case, request) in [
        ("method", Request::new("GE\0T", url)),
        ("url", Request::new("GET", "https://h.example/\0")),
        ("header name", Request::new("GET", url).header("A\0", "b")),
        (
            "header value",
            Request::new("GET", url).header("A", "SECRET\0"),
        ),
    ] {
        let message = assert_unreachable(transport.send(&request), case);
        assert!(!message.contains("SECRET"), "{case}: {message}");
    }
}

#[test]
fn a_body_past_the_bound_is_the_too_large_error_and_one_at_the_bound_passes() {
    // The bound is on the body: the wire answer is longer than 4 bytes both times.
    let bounded = || Request::new("GET", "https://h.example/").max_response_bytes(4);
    let at = send(Some(wire(200, b"A: b\n", b"1234")), bounded()).unwrap();
    assert_eq!(at.body, b"1234");
    let error = send(Some(wire(200, b"A: b\n", b"12345")), bounded()).unwrap_err();
    assert!(is_over_limit(&error), "{error:?}");
    // What `HostTransport` answers (`src/ffi.rs` tests the same text through the C interface).
    match error {
        Error::Unreachable(message) => assert_eq!(message, "the answer is larger than allowed"),
        other => panic!("expected Unreachable, got {other:?}"),
    }
}
