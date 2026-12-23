//! The one door to the network. Every backend (`webdav`, `dropbox`, `gdrive`) and the sign-in
//! (`oauth`) build `Request`s and send them through a `Transport`; they never open a socket
//! themselves. The real transport (`UreqTransport`: ureq with rustls, no OpenSSL) is behind the
//! `http` feature, so the core builds with no network stack, the fakes in `fake` stand in for
//! Google Drive and Dropbox in tests, and a mobile build can bring its own (docs/adr/0002).
//!
//! A `Transport` returns every HTTP answer, 4xx and 5xx included, as a `Response`; only a
//! connection, DNS, TLS or timeout failure is an error (`Error::Unreachable`).
//!
//! `CallbackTransport` and `parse_wire` are for a Rust app that sends each request through its
//! own callback (#495, no feature needed). Their names and behaviour follow ACNH-Universal
//! (MIT, `crates/runtime/src/relay_android_parts.rs`); see `NOTICE`.

use crate::error::{Error, Result};
use std::fmt;
use std::io::{Read, Write};
#[cfg(feature = "http")]
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

/// One HTTP request. `Debug` prints `***` for the value of an `Authorization` header, so a
/// token or password cannot leak through a log line. On purpose: the redaction must exist
/// before anything can print one.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// `GET`, `PUT`, `POST`, `PROPFIND`, ...
    pub method: String,
    /// The full URL, query included.
    pub url: String,
    /// In the order added; names as given.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Optional bound for the response body; the transport must stop after this many bytes.
    pub max_response_bytes: Option<usize>,
}

impl Request {
    pub fn new(method: &str, url: &str) -> Request {
        Request {
            method: method.to_string(),
            url: url.to_string(),
            headers: Vec::new(),
            body: Vec::new(),
            max_response_bytes: None,
        }
    }

    /// Add a header (builder style).
    pub fn header(mut self, name: &str, value: &str) -> Request {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Add an `Authorization: Bearer <token>` header, pre-sized so the token never reallocates
    /// into an unwiped buffer and wiped when this `Request` is dropped (K8).
    pub fn bearer(mut self, token: &str) -> Request {
        let mut value = String::with_capacity("Bearer ".len() + token.len());
        value.push_str("Bearer ");
        value.push_str(token);
        self.headers.push(("Authorization".to_string(), value));
        self
    }

    /// Set the body (builder style).
    pub fn body(mut self, body: Vec<u8>) -> Request {
        self.body = body;
        self
    }

    /// Limit how many response body bytes a transport may read.
    pub fn max_response_bytes(mut self, bytes: usize) -> Request {
        self.max_response_bytes = Some(bytes);
        self
    }

    /// The first header called `name`, compared without case.
    pub fn header_value(&self, name: &str) -> Option<&str> {
        find(&self.headers, name)
    }

    /// Overwrite every header value with zeros (what `Drop` does, K8).
    fn wipe_headers(&mut self) {
        for (_, value) in &mut self.headers {
            value.zeroize();
            #[cfg(test)]
            HEADER_WIPES.with(|count| count.set(count.get() + 1));
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static HEADER_WIPES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Drop for Request {
    fn drop(&mut self) {
        self.wipe_headers();
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if k.eq_ignore_ascii_case("authorization") {
                    (k.as_str(), "***")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("body_len", &self.body.len())
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

/// One HTTP answer, whatever its status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// Add a header (builder style).
    pub fn header(mut self, name: &str, value: &str) -> Response {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// The first header called `name`, compared without case.
    pub fn header_value(&self, name: &str) -> Option<&str> {
        find(&self.headers, name)
    }

    /// The body as text (lossy UTF-8).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn find<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// The network as the caller supplies it (`UreqTransport`, or an app's own).
///
/// A transport must not follow redirects. It returns a 3xx answer as it is, `Location` header
/// included: the caller judges it. `dropbox::LinkSource` checks every hop before sending to it,
/// and a `Response` carries no final URL, so it cannot notice a hop the transport took on its own.
pub trait Transport {
    /// Send one request and return the answer, whatever its status. A connection, DNS, TLS
    /// or timeout failure is `Error::Unreachable(<short reason>)`, never naming a header value.
    /// If `request.max_response_bytes` is set, implementations must cap bytes read from the
    /// response stream and fail when the response is larger than that bound.
    fn send(&self, request: &Request) -> Result<Response>;

    /// Send `request` with a body of exactly `len` bytes read from `body` (`request.body` is
    /// ignored), so a large save is never held in memory whole (K5). The default reads the
    /// body into memory and calls `send`: a transport that cannot stream (an app's, through
    /// the C interface) still works up to `MAX_REQUEST_BODY`; past it the answer is
    /// `Error::TooLarge` before anything is sent. `UreqTransport` streams with a
    /// `Content-Length` header.
    fn send_streaming(&self, request: &Request, body: &mut dyn Read, len: u64) -> Result<Response> {
        if len > MAX_REQUEST_BODY as u64 {
            return Err(Error::TooLarge(format!(
                "a {len}-byte request body is over the {MAX_REQUEST_BODY}-byte limit of this transport"
            )));
        }
        let mut bytes = Vec::with_capacity(len as usize);
        body.take(len).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != len {
            return Err(Error::Io(
                "the file got shorter while it was uploaded".into(),
            ));
        }
        self.send(&request.clone().body(bytes))
    }

    /// Send `request`; a success answer (2xx) has its body copied into `sink`, at most `max`
    /// bytes, and comes back with an empty `Response::body`. More than `max` is
    /// `Error::TooLarge` (what was copied so far is the caller's to discard). Any other status
    /// comes back as from `send`, its body bounded by `request.max_response_bytes` (or
    /// `ERROR_BODY_BYTES` when unset), so an error can still be read. The default sends with
    /// the bound `max` (at least `ERROR_BODY_BYTES`), then copies: memory is bounded by `max`
    /// but not streamed. `UreqTransport` streams to `sink`.
    fn send_to(&self, request: &Request, sink: &mut dyn Write, max: u64) -> Result<Response> {
        let bound = usize::try_from(max)
            .unwrap_or(usize::MAX)
            .max(ERROR_BODY_BYTES);
        let mut bounded = request.clone();
        bounded.max_response_bytes = Some(bound);
        let mut response = self.send(&bounded)?;
        if (200..300).contains(&response.status) {
            if response.body.len() as u64 > max {
                return Err(over_answer_limit(max));
            }
            sink.write_all(&response.body)?;
            response.body = Vec::new();
        }
        Ok(response)
    }
}

/// The most request body bytes a transport sends. A body is held in memory whole, so this is
/// the bound on that memory: a larger one is refused before any connection is made.
pub const MAX_REQUEST_BODY: usize = 256 * 1024 * 1024;

/// The bound on a JSON or XML answer of a backend (a listing page, metadata, an upload's
/// reply): every backend request that sets no bound of its own gets this one (K5).
pub const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;

/// Room for an error answer's body on a `send_to` call, whatever its `max`.
pub const ERROR_BODY_BYTES: usize = 64 * 1024;

/// `request` with `MAX_ANSWER_BYTES` as its bound when it sets none.
pub fn bounded(mut request: Request) -> Request {
    if request.max_response_bytes.is_none() {
        request.max_response_bytes = Some(MAX_ANSWER_BYTES);
    }
    request
}

fn over_answer_limit(max: u64) -> Error {
    Error::TooLarge(format!("the answer is over the {max}-byte limit"))
}

/// Whether `error` is a transport refusing an answer past the request's bound: `TooLarge`,
/// `UreqTransport`'s `Server("... exceeds the N-byte limit")`, or the C interface's
/// `Unreachable("the answer is larger than allowed")`.
pub fn is_over_limit(error: &Error) -> bool {
    match error {
        Error::TooLarge(_) => true,
        Error::Server(message) => message.contains("exceeds the"),
        Error::Unreachable(message) => message.contains("larger than allowed"),
        _ => false,
    }
}

/// An over-bound refusal (`is_over_limit`) as `Error::TooLarge` naming `what` and `limit`;
/// any other error as it is.
pub fn too_large(error: Error, what: &str, limit: u64) -> Error {
    if is_over_limit(&error) {
        Error::TooLarge(format!("{what} is over the {limit}-byte limit"))
    } else {
        error
    }
}

/// The error of a transport over an app's callback for a body past the request's bound;
/// `is_over_limit` knows it.
pub(crate) fn answer_too_large() -> Error {
    Error::Unreachable("the answer is larger than allowed".into())
}

/// Join `headers` as `Name: value\n` lines, for a transport over an app's callback. They may
/// carry `Authorization`: pre-sized so pushing never reallocates an unwiped prefix, and wiped on
/// drop (K8). One byte is left spare, so the C interface can push a NUL without reallocating.
pub(crate) fn format_header_lines(headers: &[(String, String)]) -> Zeroizing<String> {
    let total: usize = headers
        .iter()
        .map(|(name, value)| name.len() + value.len() + 3)
        .sum();
    let mut lines = Zeroizing::new(String::with_capacity(total + 1));
    for (name, value) in headers {
        lines.push_str(name);
        lines.push_str(": ");
        lines.push_str(value);
        lines.push('\n');
    }
    debug_assert_eq!(lines.len(), total);
    lines
}

/// The status, header lines and body of a wire answer (`parse_wire`), borrowed from it.
fn split_wire(wire: &[u8]) -> Result<(u16, &str, &[u8])> {
    // Fixed reasons only: the bytes may hold tokens, so nothing of them is echoed.
    let bad = |what: &str| Error::Unreachable(format!("the app's answer {what}"));
    let [s0, s1, s2, s3, l0, l1, l2, l3, rest @ ..] = wire else {
        return Err(bad("is too short"));
    };
    let status = u16::try_from(u32::from_be_bytes([*s0, *s1, *s2, *s3]))
        .map_err(|_| bad("has no valid status"))?;
    let length = usize::try_from(u32::from_be_bytes([*l0, *l1, *l2, *l3])).ok();
    let (headers, body) = length
        .and_then(|length| Some((rest.get(..length)?, rest.get(length..)?)))
        .ok_or_else(|| bad("ends inside its headers"))?;
    let headers =
        std::str::from_utf8(headers).map_err(|_| bad("has headers that are not UTF-8"))?;
    Ok((status, headers, body))
}

fn wire_response(status: u16, headers: &str, body: &[u8]) -> Response {
    let mut response = Response::new(status, body.to_vec());
    for line in headers.lines() {
        if let Some((name, value)) = line.split_once(':') {
            response = response.header(name.trim(), value.trim());
        }
    }
    response
}

/// Read one answer in the wire layout of the Android wrapper's `SaveRelayResponse.toWire`: a
/// big-endian u32 status, a big-endian u32 header length, that many bytes of UTF-8
/// `Name: value\n` lines, then the body. Anything else is `Error::Unreachable`.
pub fn parse_wire(wire: &[u8]) -> Result<Response> {
    let (status, headers, body) = split_wire(wire)?;
    Ok(wire_response(status, headers, body))
}

type HttpCallback = dyn Fn(&str, &str, &str, &[u8], usize) -> Option<Vec<u8>> + Send + Sync;

/// A `Transport` over the app's own callback, for a Rust app that borrows its host's network
/// (a Java `HttpURLConnection`, say).
///
/// The callback gets `(method, url, header_lines, body, max_response_bytes)`: `header_lines`
/// are `Name: value\n` lines and `max_response_bytes` is 0 for no bound. It returns the answer
/// in the `parse_wire` layout, or `None` when the connection, DNS, TLS or a timeout failed.
/// Under a bound it reads at most one byte more than the bound and returns what it read: a
/// longer body is refused here as too large, which `None` would turn into a network failure.
/// As any `Transport`, it must not follow redirects.
///
/// Nothing is added to the request. `HttpURLConnection`'s `Content-Type:
/// application/octet-stream` on a bare `POST` and `Accept-Encoding: identity` belong to the
/// host, as in the Android wrapper's `HttpUrlConnectionHost.kt`.
pub struct CallbackTransport {
    callback: Box<HttpCallback>,
}

impl CallbackTransport {
    pub fn new(
        callback: impl Fn(&str, &str, &str, &[u8], usize) -> Option<Vec<u8>> + Send + Sync + 'static,
    ) -> CallbackTransport {
        CallbackTransport {
            callback: Box::new(callback),
        }
    }
}

impl Transport for CallbackTransport {
    fn send(&self, request: &Request) -> Result<Response> {
        let bad = |what: &str| Error::Unreachable(format!("request {what} is not sendable"));
        if request.method.contains('\0') {
            return Err(bad("method"));
        }
        if request.url.contains('\0') {
            return Err(bad("url"));
        }
        if request
            .headers
            .iter()
            .any(|(name, value)| name.contains('\0') || value.contains('\0'))
        {
            return Err(bad("headers"));
        }
        let lines = format_header_lines(&request.headers);
        let answer = (self.callback)(
            &request.method,
            &request.url,
            &lines,
            &request.body,
            request.max_response_bytes.unwrap_or(0),
        );
        drop(lines);
        // An OAuth answer carries tokens: the wire buffer is wiped when this returns (K8).
        let wire = Zeroizing::new(
            answer.ok_or_else(|| Error::Unreachable("the app gave no answer".into()))?,
        );
        let (status, headers, body) = split_wire(&wire)?;
        if request
            .max_response_bytes
            .is_some_and(|max| body.len() > max)
        {
            return Err(answer_too_large());
        }
        Ok(wire_response(status, headers, body))
    }
}

/// The default idle timeout: each read or write step may wait this long before the request
/// fails as unreachable. The CLI's retry notice quotes it.
pub const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The real transport: ureq with rustls (pure Rust TLS). The connect timeout is 5 s; reads and
/// writes each time out after 60 s of no progress, so a slow upload of a large save finishes
/// while a stalled connection still ends (M5) as `Unreachable`. There is no total deadline for
/// a whole request. No retries here: each backend decides what to retry. Added by its issue
/// (docs/code-map.md).
#[cfg(feature = "http")]
#[derive(Debug)]
pub struct UreqTransport {
    agent: ureq::Agent,
}

#[cfg(feature = "http")]
impl UreqTransport {
    pub fn new() -> UreqTransport {
        UreqTransport::with_idle_timeout(IDLE_TIMEOUT)
    }

    /// A transport whose reads and writes each time out after `idle` without progress.
    pub fn with_idle_timeout(idle: Duration) -> UreqTransport {
        UreqTransport {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
                .timeout_read(idle)
                .timeout_write(idle)
                .redirects(0)
                .build(),
        }
    }
}

#[cfg(feature = "http")]
impl Default for UreqTransport {
    fn default() -> UreqTransport {
        UreqTransport::new()
    }
}

#[cfg(feature = "http")]
impl Transport for UreqTransport {
    fn send_streaming(&self, request: &Request, body: &mut dyn Read, len: u64) -> Result<Response> {
        let host = host_of(&request.url);
        let mut outgoing = self.outgoing(request);
        outgoing = outgoing.set("Content-Length", &len.to_string());
        let mut exact = Exact {
            inner: body,
            left: len,
            failed: None,
        };
        let response = match outgoing.send(&mut exact) {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(error)) => {
                if let Some(message) = exact.failed {
                    return Err(Error::Io(message));
                }
                return Err(Error::Unreachable(format!("{host}: {:?}", error.kind())));
            }
        };
        read_answer(request, response, None)
    }

    fn send_to(&self, request: &Request, sink: &mut dyn Write, max: u64) -> Result<Response> {
        let response = self.call(request)?;
        read_answer(request, response, Some((sink, max)))
    }

    fn send(&self, request: &Request) -> Result<Response> {
        if request.body.len() > MAX_REQUEST_BODY {
            return Err(Error::Server(format!(
                "request body exceeds the {MAX_REQUEST_BODY}-byte limit"
            )));
        }
        let response = self.call(request)?;
        read_answer(request, response, None)
    }
}

#[cfg(feature = "http")]
impl UreqTransport {
    /// The ureq request for `request`: method, URL and headers, no body yet.
    fn outgoing(&self, request: &Request) -> ureq::Request {
        let mut outgoing = self.agent.request(&request.method, &request.url);
        for (name, value) in &request.headers {
            outgoing = outgoing.set(name, value);
        }
        outgoing
    }

    /// Send `request` with its in-memory body; any status is an answer.
    fn call(&self, request: &Request) -> Result<ureq::Response> {
        let host = host_of(&request.url);
        match self.outgoing(request).send_bytes(&request.body) {
            Ok(response) => Ok(response),
            Err(ureq::Error::Status(_, response)) => Ok(response),
            Err(ureq::Error::Transport(error)) => {
                Err(Error::Unreachable(format!("{host}: {:?}", error.kind())))
            }
        }
    }
}

/// A body reader that gives exactly `left` bytes: ending early is an error, so a file that
/// shrank mid-upload never leaves the server waiting for bytes that will not come.
#[cfg(feature = "http")]
struct Exact<'a> {
    inner: &'a mut dyn Read,
    left: u64,
    /// Set when reading from `inner` itself failed (not a network write error), so
    /// `send_streaming` can surface `Error::Io` instead of `Error::Unreachable`.
    failed: Option<String>,
}

#[cfg(feature = "http")]
impl Read for Exact<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = match self.inner.read(&mut buf[..want]) {
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => return Err(error),
            Err(error) => {
                self.failed = Some(error.to_string());
                return Err(error);
            }
        };
        if n == 0 {
            let message = "the file got shorter while it was uploaded";
            self.failed = Some(message.into());
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                message,
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Read `response` into a `Response`. With a `sink`, a 2xx body is streamed into it (at most
/// `max` bytes, else `TooLarge`; a failed write is `Error::Io`) and the returned body is empty;
/// otherwise the body is read whole, bounded by `request.max_response_bytes` (with a `sink`,
/// by `ERROR_BODY_BYTES` when unset).
#[cfg(feature = "http")]
fn read_answer(
    request: &Request,
    response: ureq::Response,
    sink: Option<(&mut dyn Write, u64)>,
) -> Result<Response> {
    let host = host_of(&request.url);
    let status = response.status();
    let mut headers = Vec::new();
    for name in response.headers_names() {
        for value in response.all(&name) {
            headers.push((name.clone(), value.to_string()));
        }
    }
    trace_if_on(
        &mut std::io::stderr(),
        std::env::var(TRACE_VARIABLE).ok().as_deref(),
        request,
        status,
        &headers,
    );
    let reading =
        |error: std::io::Error| Error::Unreachable(format!("{host}: reading the answer: {error}"));
    let mut body = Vec::new();
    match sink {
        Some((sink, max)) if (200..300).contains(&status) => {
            let mut reader = response.into_reader();
            let mut buffer = vec![0u8; 64 * 1024];
            let mut total: u64 = 0;
            loop {
                let n = match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(reading(error)),
                };
                total += n as u64;
                if total > max {
                    return Err(over_answer_limit(max));
                }
                sink.write_all(&buffer[..n])?;
            }
        }
        sink => {
            let limit = request
                .max_response_bytes
                .or(sink.map(|_| ERROR_BODY_BYTES));
            // `read_wiping`, not `read_to_end`: a token answer comes through here too and must
            // not leave unwiped copies in the buffers a growing body outgrows (K8).
            if let Some(limit) = limit {
                body = crate::creds::read_wiping(
                    response.into_reader().take(limit.saturating_add(1) as u64),
                )
                .map_err(reading)?;
                if body.len() > limit {
                    body.zeroize();
                    return Err(Error::Server(format!(
                        "HTTP response body exceeds the {limit}-byte limit"
                    )));
                }
            } else {
                body = crate::creds::read_wiping(response.into_reader()).map_err(reading)?;
            }
        }
    }
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// The host part of `url`, so an error can name the server without ever repeating a header.
#[cfg(feature = "http")]
fn host_of(url: &str) -> &str {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// The wait a `Retry-After` header asks for, in seconds: either a non-empty all-digit delta
/// (as `u64`), or an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) as the seconds from
/// `now_unix` (zero at or before it). Anything else is `None`.
pub fn retry_after_seconds(value: &str, now_unix: u64) -> Option<u64> {
    let value = value.trim_matches(|ch: char| ch.is_ascii_whitespace());
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse::<u64>().ok();
    }
    if !value.is_ascii() || value.len() != 29 {
        return None;
    }
    let bytes = value.as_bytes();
    let day_names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    if !day_names.contains(&&value[0..3]) || bytes[3] != b',' || bytes[4] != b' ' {
        return None;
    }
    if bytes[7] != b' ' || bytes[11] != b' ' || bytes[16] != b' ' || bytes[25] != b' ' {
        return None;
    }
    if bytes[19] != b':' || bytes[22] != b':' || &value[26..29] != "GMT" {
        return None;
    }
    let digits = |text: &str| -> Option<u32> {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    };
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = months.iter().position(|name| *name == &value[8..11])? as u32 + 1;
    let day = digits(&value[5..7])?;
    let year = digits(&value[12..16])?;
    let hour = digits(&value[17..19])?;
    let minute = digits(&value[20..22])?;
    let second = digits(&value[23..25])?;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if leap => 29,
        _ => 28,
    };
    if !(1..=max_day).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let y = year as i64 - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if month > 2 {
        i64::from(month) - 3
    } else {
        i64::from(month) + 9
    };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let seconds =
        days * 86400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second);
    let seconds = seconds.max(0) as u64;
    Some(seconds.saturating_sub(now_unix))
}

/// The environment variable that opts into the HTTP request trace (#801). When it is set to a
/// value that is neither empty nor `0`, `read_answer` prints one stderr line per request, so a
/// failure through a proxy can be read from the requests themselves.
pub const TRACE_VARIABLE: &str = "SAVE_RELAY_HTTP_TRACE";

/// Whether the trace variable asks for output: true only for a `Some` value that is neither
/// empty nor exactly `0`. Unset (`None`) is off.
pub fn trace_on(value: Option<&str>) -> bool {
    match value {
        Some(value) => !value.is_empty() && value != "0",
        None => false,
    }
}

/// The path part of `url`: no scheme, userinfo, host, port, query or fragment. The trace prints
/// this and never the server, so a request line cannot name the host it went to (#801). Any
/// `scheme://` prefix (a letter followed by letters, digits, `+`, `-` or `.`, in any case) and
/// any scheme-relative `//` prefix drop their whole authority, so a userinfo `u:p` is never
/// printed (#804).
fn path_of(url: &str) -> &str {
    let bytes = url.as_bytes();
    let mut body = url;
    if bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        let mut i = 1;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'+' | b'-' | b'.'))
        {
            i += 1;
        }
        if bytes[i..].starts_with(b"://") {
            body = &body[i + 3..];
        }
    } else if bytes.starts_with(b"//") {
        body = &body[2..];
    }
    let authority_end = body.find(['/', '?', '#']).unwrap_or(body.len());
    let after = &body[authority_end..];
    if !after.starts_with('/') {
        return "";
    }
    let end = after.find(['?', '#']).unwrap_or(after.len());
    &after[..end]
}

/// Write one trace line to `out`, ignoring any write error so a closed or broken stderr can
/// never fail the request (#802).
#[cfg(feature = "http")]
fn emit_trace(out: &mut dyn Write, line: &str) {
    let _ = writeln!(out, "{line}");
}

/// Print the trace line to `out` only when `value` turns tracing on, building nothing when it
/// is off (#801, #802).
#[cfg(feature = "http")]
fn trace_if_on(
    out: &mut dyn Write,
    value: Option<&str>,
    request: &Request,
    status: u16,
    response_headers: &[(String, String)],
) {
    if trace_on(value) {
        emit_trace(out, &trace_line(request, status, response_headers));
    }
}

/// Append one `Name=<value>` pair to `line`, separated by a single space.
fn push_trace_pair(line: &mut String, name: &str, value: &str) {
    line.push(' ');
    line.push_str(name);
    line.push('=');
    line.push_str(value);
}

/// Append a `Name=<value>` pair only when `value` is present.
fn push_trace_header(line: &mut String, name: &str, value: Option<&str>) {
    if let Some(value) = value {
        push_trace_pair(line, name, value);
    }
}

/// One line of the opt-in trace (#801): `http-trace`, the method, the URL path only, the status,
/// then the headers worth reading, each as `Name=<value>`. Request headers come first (`If-Match`,
/// `If-None-Match`, `Destination` as its path only), then response headers (`Content-Length`,
/// `ETag`, `Content-Encoding`, `Via`, and every `X-Forwarded-*`). `Authorization`, `Cookie` and
/// `Set-Cookie` are always `REDACTED`; no other header and no body is ever printed. A request
/// that fails before an answer prints no line: the trace is emitted only once an answer is read.
pub fn trace_line(request: &Request, status: u16, response_headers: &[(String, String)]) -> String {
    let mut line = String::from("http-trace ");
    line.push_str(&request.method);
    line.push(' ');
    line.push_str(path_of(&request.url));
    line.push(' ');
    line.push_str(&status.to_string());

    push_trace_header(&mut line, "If-Match", request.header_value("If-Match"));
    push_trace_header(
        &mut line,
        "If-None-Match",
        request.header_value("If-None-Match"),
    );
    if let Some(destination) = request.header_value("Destination") {
        push_trace_pair(&mut line, "Destination", path_of(destination));
    }
    push_trace_header(
        &mut line,
        "Content-Length",
        find(response_headers, "Content-Length"),
    );

    push_trace_header(&mut line, "ETag", find(response_headers, "ETag"));
    push_trace_header(
        &mut line,
        "Content-Encoding",
        find(response_headers, "Content-Encoding"),
    );
    push_trace_header(&mut line, "Via", find(response_headers, "Via"));
    for (name, value) in response_headers {
        if let Some(prefix) = name.get(..12) {
            if prefix.eq_ignore_ascii_case("X-Forwarded-") {
                push_trace_pair(&mut line, name, value);
            }
        }
    }

    if request.header_value("Authorization").is_some() {
        push_trace_pair(&mut line, "Authorization", "REDACTED");
    }
    if request.header_value("Cookie").is_some() {
        push_trace_pair(&mut line, "Cookie", "REDACTED");
    }
    if find(response_headers, "Set-Cookie").is_some() {
        push_trace_pair(&mut line, "Set-Cookie", "REDACTED");
    }
    line
}

/// `bytes 0-99/1000` as `(0, 99, 1000)`, the parts of the `Content-Range` header the game-file
/// installer checks (docs/assets.md). The unit must be `bytes` (one space, case-sensitive) and
/// the rest is split once at `/` and once at `-`; each of the first, last and total numbers is
/// trimmed and read as a `u64`. Anything else -- a missing part, an empty part, a sign, a
/// non-digit or a `*` total -- is `None`. The numbers come back as written; the caller applies
/// the HTTP rules.
pub fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    fn part(value: &str) -> &str {
        value.trim_matches(|c: char| c.is_ascii_whitespace())
    }
    fn number(value: &str) -> Option<u64> {
        let value = part(value);
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    }
    let rest = part(value).strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    Some((number(first)?, number(last)?, number(total)?))
}

#[cfg(test)]
mod wipe_tests {
    use super::*;

    #[test]
    fn request_header_values_are_wiped_on_drop_and_bearer_is_pre_sized() {
        let mut request = Request::new("GET", "https://example.invalid/files")
            .bearer("secret-access-token-12345")
            .header("X-Extra", "extra-value");

        let auth = &request.headers[0].1;
        assert_eq!(auth, "Bearer secret-access-token-12345");
        assert_eq!(
            auth.capacity(),
            auth.len(),
            "bearer value must be pre-sized without extra growth"
        );
        assert!(format!("{request:?}").contains("***"));
        assert!(!format!("{request:?}").contains("secret-access-token-12345"));

        // Inspect the allocation in place after `wipe_headers()` (same as `Drop`).
        let (auth_ptr, auth_cap) = (
            request.headers[0].1.as_ptr(),
            request.headers[0].1.capacity(),
        );
        let (extra_ptr, extra_cap) = (
            request.headers[1].1.as_ptr(),
            request.headers[1].1.capacity(),
        );
        request.wipe_headers();
        // SAFETY: `zeroize` keeps the allocation and initializes every byte of capacity to zero.
        let auth_bytes = unsafe { std::slice::from_raw_parts(auth_ptr, auth_cap) };
        let extra_bytes = unsafe { std::slice::from_raw_parts(extra_ptr, extra_cap) };
        assert_eq!(request.headers[0].1.as_ptr(), auth_ptr);
        assert!(auth_bytes.iter().all(|&b| b == 0), "{auth_bytes:?}");
        assert_eq!(request.headers[1].1.as_ptr(), extra_ptr);
        assert!(extra_bytes.iter().all(|&b| b == 0), "{extra_bytes:?}");
        assert_eq!(request.header_value("Authorization"), Some(""));
        drop(request);

        // Verify `Drop` itself invokes `wipe_headers` for both an original `Request` and a clone.
        let before = HEADER_WIPES.with(|c| c.get());
        let original = Request::new("POST", "https://example.invalid/upload")
            .bearer("another-secret-token")
            .header("Content-Type", "application/json");
        let cloned = original.clone();
        drop(cloned);
        assert_eq!(HEADER_WIPES.with(|c| c.get()) - before, 2);
        drop(original);
        assert_eq!(HEADER_WIPES.with(|c| c.get()) - before, 4);
    }

    #[test]
    fn trace_never_prints_authorization_or_cookie() {
        let request = Request::new("GET", "https://h.example/files")
            .header("Authorization", "Basic ZGV2LW1hcmtlci0x")
            .header("Cookie", "sid=dev-marker-2");
        let response_headers = vec![("Set-Cookie".to_string(), "s=dev-marker-3".to_string())];
        let line = trace_line(&request, 200, &response_headers);
        assert!(!line.contains("ZGV2LW1hcmtlci0x"));
        assert!(!line.contains("dev-marker-2"));
        assert!(!line.contains("dev-marker-3"));
        assert!(line.contains("REDACTED"));
    }

    #[test]
    fn trace_line_shows_if_match_and_status() {
        let request = Request::new(
            "PUT",
            "https://h.example:18082/remote.php/dav/files/u/x.json?q=1",
        )
        .header("If-Match", "\"abc\"");
        let response_headers = vec![("ETag".to_string(), "\"def\"".to_string())];
        let line = trace_line(&request, 412, &response_headers);
        assert!(line.contains("If-Match=\"abc\""));
        assert!(line.contains(" 412"));
        assert!(line.contains("ETag=\"def\""));
        assert!(line.contains("/remote.php/dav/files/u/x.json"));
        assert!(!line.contains("h.example"));
        assert!(!line.contains("18082"));
        assert!(!line.contains("q=1"));
    }

    #[test]
    fn trace_destination_is_a_path_only() {
        let request = Request::new("MOVE", "https://h.example/old")
            .header("Destination", "https://h.example/a/b");
        let response_headers: Vec<(String, String)> = Vec::new();
        let line = trace_line(&request, 201, &response_headers);
        assert!(line.contains("Destination=/a/b"));
        assert!(!line.contains("h.example"));
    }

    #[test]
    fn trace_is_off_unless_the_variable_is_set() {
        assert!(!trace_on(None));
        assert!(!trace_on(Some("")));
        assert!(!trace_on(Some("0")));
        assert!(trace_on(Some("1")));
    }

    #[cfg(feature = "http")]
    struct FailingWriter;

    #[cfg(feature = "http")]
    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("closed"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("closed"))
        }
    }

    #[cfg(feature = "http")]
    #[test]
    fn trace_failing_writer_does_not_panic() {
        let request = Request::new("GET", "https://h.example/files");
        let mut out = FailingWriter;
        trace_if_on(
            &mut out,
            Some("1"),
            &request,
            200,
            &[("Content-Length".to_string(), "2".to_string())],
        );
        emit_trace(&mut out, "http-trace GET /files 200");
    }

    #[cfg(feature = "http")]
    #[test]
    fn trace_writes_nothing_when_off_and_one_line_when_on() {
        let request = Request::new("GET", "https://h.example/files");
        let headers = vec![("Content-Length".to_string(), "7".to_string())];
        for value in [None, Some(""), Some("0")] {
            let mut out: Vec<u8> = Vec::new();
            trace_if_on(&mut out, value, &request, 200, &headers);
            assert!(out.is_empty(), "trace wrote with {value:?}");
        }
        let mut out: Vec<u8> = Vec::new();
        trace_if_on(&mut out, Some("1"), &request, 200, &headers);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("http-trace GET /files 200"));
        assert!(text.contains("Content-Length=7"));
        assert_eq!(text.lines().count(), 1);
    }

    #[test]
    fn trace_redirect_location_query_secret_is_not_printed() {
        let request = Request::new("GET", "https://h.example/old");
        let response_headers = vec![(
            "Location".to_string(),
            "https://h.example/new?token=SECRET-TOKEN-123".to_string(),
        )];
        let line = trace_line(&request, 302, &response_headers);
        assert!(!line.contains("SECRET-TOKEN-123"));
        assert!(!line.contains("token="));
    }

    #[test]
    fn trace_destination_userinfo_and_query_are_not_printed() {
        let request = Request::new("MOVE", "https://h.example/old")
            .header("Destination", "https://user:secret@host/path?token=abc");
        let line = trace_line(&request, 201, &[]);
        assert!(line.contains("Destination=/path"));
        assert!(!line.contains("user"));
        assert!(!line.contains("secret"));
        assert!(!line.contains("token=abc"));
        assert!(!line.contains("host"));
    }

    #[test]
    fn path_of_drops_any_scheme_authority_and_userinfo() {
        for url in [
            "ftp://u:p@h/x",
            "//u:p@h/y",
            "HTTPS://u:p@h/z",
            "http://h:8080/a/b?q#f",
            "/plain/path?x",
            "https://host",
        ] {
            let expected = match url {
                "ftp://u:p@h/x" => "/x",
                "//u:p@h/y" => "/y",
                "HTTPS://u:p@h/z" => "/z",
                "http://h:8080/a/b?q#f" => "/a/b",
                "/plain/path?x" => "/plain/path",
                "https://host" => "",
                other => panic!("untested URL {other}"),
            };
            assert_eq!(path_of(url), expected);
            assert!(!path_of(url).contains("u:p"), "{url} kept the userinfo");
        }
    }
}
