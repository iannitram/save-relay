//! save-relay's [`Transport`] over libcurl, for the 3DS console app (#341).
//!
//! Adapted from dwalker109/cloudpoint (MIT licence, Copyright (c) 2026 dwalker109),
//! `cloudpoint_lib/src/http.rs` at commit 51a71d61b107fa92ed014f0b05f8a7c006f7f851; the full
//! licence text is in `NOTICE`. Cloudpoint's note on why: ureq and minreq build for the
//! console, "but it has many problems, namely inability to use HTTPS or timeouts", so the
//! console uses devkitPro's libcurl (3ds-curl, with 3ds-mbedtls and 3ds-zlib).
//!
//! Changed from Cloudpoint's `CurlHttpClient`:
//! - one `send` for any method and body, implementing save-relay's `Transport` (Cloudpoint had
//!   GET, HEAD and PUT; Dropbox needs POST);
//! - certificate and host-name checks set on explicitly; nothing can turn them off, and a
//!   missing CA bundle is an error, never a panic or an unchecked connection;
//! - the CA bundle is the one shipped in the app's romfs first, then `sdmc:/config/ssl/`;
//! - no redirects followed (as save-relay's `UreqTransport`), an idle timeout instead of a
//!   30-second total one (a large save on slow console Wi-Fi must not be cut off), and the
//!   request's `max_response_bytes` enforced while reading;
//! - headers come back as name and value pairs, cleared at each new status line;
//! - no `Expect: 100-continue`, and `Content-Type: application/octet-stream` only when a
//!   request with a body method has none (Dropbox's content calls reject a form type).

use curl_sys::*;
use libc::{c_char, c_long, c_void, size_t};
use save_relay::http::{Request, Response, Transport, MAX_REQUEST_BODY};
use save_relay::{Error, Result};
use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::{Mutex, OnceLock};

static CURL_INIT: OnceLock<CURLcode> = OnceLock::new();

fn init_libcurl() -> Result<()> {
    let code = *CURL_INIT.get_or_init(|| unsafe { curl_global_init(CURL_GLOBAL_DEFAULT) });
    if code == CURLE_OK {
        Ok(())
    } else {
        Err(Error::Unreachable(format!(
            "libcurl could not start: {}",
            strerror(code)
        )))
    }
}

/// Where the console looks for its CA bundle, first match wins. The romfs copy ships with the
/// app (Mozilla's bundle, as curl publishes it); the SD-card path is devkitPro's default.
#[cfg(target_os = "horizon")]
pub const CA_BUNDLE_PATHS: &[&str] = &["romfs:/cacert.pem", "sdmc:/config/ssl/cacert.pem"];

/// Seconds to wait for a connection.
const CONNECT_TIMEOUT_SECS: c_long = 10;
/// A transfer slower than one byte a second for this long is given up as unreachable.
const IDLE_TIMEOUT_SECS: c_long = 60;

struct Handle(*mut CURL);

// SAFETY: an easy handle may move between threads as long as two threads never use it at
// once. It is only reachable through the Mutex in CurlTransport.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { curl_easy_cleanup(self.0) };
    }
}

/// save-relay's `Transport` over one libcurl easy handle, reused for every request.
pub struct CurlTransport {
    handle: Mutex<Handle>,
}

impl std::fmt::Debug for CurlTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CurlTransport")
    }
}

impl CurlTransport {
    /// A transport with the console's CA bundle (`CA_BUNDLE_PATHS`); on a host, libcurl's own
    /// default store. `user_agent` is sent on every request, e.g. `save-relay-3ds/0.1.0`.
    pub fn new(user_agent: &str) -> Result<CurlTransport> {
        #[cfg(target_os = "horizon")]
        {
            let ca = CA_BUNDLE_PATHS
                .iter()
                .find(|p| std::path::Path::new(p).exists())
                .ok_or_else(|| {
                    Error::Unreachable(
                        "no CA bundle: the app's romfs cacert.pem is missing".to_string(),
                    )
                })?;
            CurlTransport::with_ca_file(user_agent, Some(ca))
        }
        #[cfg(not(target_os = "horizon"))]
        {
            CurlTransport::with_ca_file(user_agent, None)
        }
    }

    /// A transport that trusts the CA certificates in `ca_file` (PEM), or libcurl's default
    /// store when `None`. Certificate and host-name checks are on either way.
    pub fn with_ca_file(user_agent: &str, ca_file: Option<&str>) -> Result<CurlTransport> {
        init_libcurl()?;
        let raw = unsafe { curl_easy_init() };
        if raw.is_null() {
            return Err(Error::Unreachable("libcurl could not start".to_string()));
        }
        // Wrapped at once, so the handle is freed if anything below fails.
        let handle = Handle(raw);
        if let Some(ca) = ca_file {
            let ca = cstring(ca)?;
            set_ptr(&handle, CURLOPT_CAINFO, ca.as_ptr() as *const c_void)?;
        }
        set_long(&handle, CURLOPT_SSL_VERIFYPEER, 1)?;
        set_long(&handle, CURLOPT_SSL_VERIFYHOST, 2)?;
        set_long(
            &handle,
            CURLOPT_SSLVERSION,
            CURL_SSLVERSION_TLSv1_2 as c_long,
        )?;
        let allowed_protocols = (CURLPROTO_HTTP | CURLPROTO_HTTPS) as c_long;
        set_long(&handle, CURLOPT_PROTOCOLS, allowed_protocols)?;
        set_long(&handle, CURLOPT_REDIR_PROTOCOLS, allowed_protocols)?;
        let ua = cstring(user_agent)?;
        set_ptr(&handle, CURLOPT_USERAGENT, ua.as_ptr() as *const c_void)?;
        set_long(&handle, CURLOPT_CONNECTTIMEOUT, CONNECT_TIMEOUT_SECS)?;
        set_long(&handle, CURLOPT_LOW_SPEED_LIMIT, 1)?;
        set_long(&handle, CURLOPT_LOW_SPEED_TIME, IDLE_TIMEOUT_SECS)?;
        set_long(&handle, CURLOPT_FOLLOWLOCATION, 0)?;
        set_long(&handle, CURLOPT_NOSIGNAL, 1)?;
        set_ptr(
            &handle,
            CURLOPT_WRITEFUNCTION,
            callbacks::write_cb as *const c_void,
        )?;
        set_ptr(
            &handle,
            CURLOPT_HEADERFUNCTION,
            callbacks::header_cb as *const c_void,
        )?;
        Ok(CurlTransport {
            handle: Mutex::new(handle),
        })
    }
}

impl Transport for CurlTransport {
    fn send(&self, request: &Request) -> Result<Response> {
        if request.body.len() > MAX_REQUEST_BODY {
            return Err(Error::Server(format!(
                "request body exceeds the {MAX_REQUEST_BODY}-byte limit"
            )));
        }
        validate_url(&request.url)?;
        if request.method.is_empty()
            || request
                .method
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b == 0)
        {
            return Err(Error::Server("invalid HTTP method".to_string()));
        }
        let host = host_of(&request.url).to_string();
        let h = self
            .handle
            .lock()
            .map_err(|_| Error::Unreachable(format!("{host}: the transport is broken")))?;
        reset_request(&h)?;
        // Clears per-request pointers even if an error returns early before `perform`.
        let guard = ResetGuard::new(&h);

        let url = cstring(&request.url)?;
        set_ptr(&h, CURLOPT_URL, url.as_ptr() as *const c_void)?;

        let method = request.method.to_ascii_uppercase();
        let method_c = cstring(&method)?;
        let mut read = callbacks::ReadState {
            data: &request.body,
            offset: 0,
        };
        let mut headers = Slist::new();
        for (name, value) in &request.headers {
            validate_header(name, value)?;
            headers.append(&format!("{name}: {value}"))?;
        }
        match method.as_str() {
            "GET" if request.body.is_empty() => set_long(&h, CURLOPT_HTTPGET, 1)?,
            "HEAD" => set_long(&h, CURLOPT_NOBODY, 1)?,
            _ => {
                // Any other method sends the body (possibly empty) through the read callback,
                // with the method named outright.
                set_long(&h, CURLOPT_UPLOAD, 1)?;
                set_off_t(
                    &h,
                    CURLOPT_INFILESIZE_LARGE,
                    request.body.len() as curl_off_t,
                )?;
                set_ptr(
                    &h,
                    CURLOPT_READFUNCTION,
                    callbacks::read_cb as *const c_void,
                )?;
                set_ptr(
                    &h,
                    CURLOPT_READDATA,
                    &mut read as *mut callbacks::ReadState<'_> as *mut c_void,
                )?;
                set_ptr(
                    &h,
                    CURLOPT_CUSTOMREQUEST,
                    method_c.as_ptr() as *const c_void,
                )?;
                if request.header_value("Content-Type").is_none() {
                    headers.append("Content-Type: application/octet-stream")?;
                }
            }
        }
        // libcurl adds `Expect: 100-continue` to larger uploads; an empty value removes it.
        headers.append("Expect:")?;
        set_ptr(&h, CURLOPT_HTTPHEADER, headers.as_ptr() as *const c_void)?;

        let mut sink = callbacks::Sink {
            body: Vec::new(),
            limit: request.max_response_bytes,
            exceeded: false,
        };
        let mut response_headers: Vec<(String, String)> = Vec::new();
        set_ptr(
            &h,
            CURLOPT_WRITEDATA,
            &mut sink as *mut callbacks::Sink as *mut c_void,
        )?;
        set_ptr(
            &h,
            CURLOPT_HEADERDATA,
            &mut response_headers as *mut Vec<(String, String)> as *mut c_void,
        )?;

        let code = unsafe { curl_easy_perform(h.0) };
        // The pointers to `sink`, `read`, `headers` and the strings are only valid for this
        // call: clear them before the handle can be used again.
        guard.finish()?;
        if sink.exceeded {
            let limit = sink.limit.unwrap_or(0);
            return Err(Error::Server(format!(
                "HTTP response body exceeds the {limit}-byte limit"
            )));
        }
        if code != CURLE_OK {
            return Err(Error::Unreachable(format!("{host}: {}", strerror(code))));
        }
        let mut status: c_long = 0;
        let info_code = unsafe { curl_easy_getinfo(h.0, CURLINFO_RESPONSE_CODE, &mut status) };
        if info_code != CURLE_OK {
            return Err(Error::Unreachable(format!(
                "{host}: {}",
                strerror(info_code)
            )));
        }
        let status = u16::try_from(status)
            .map_err(|_| Error::Server(format!("invalid HTTP status code: {status}")))?;
        Ok(Response {
            status,
            headers: response_headers,
            body: sink.body,
        })
    }
}

struct ResetGuard<'a> {
    handle: &'a Handle,
    armed: bool,
}

impl<'a> ResetGuard<'a> {
    fn new(handle: &'a Handle) -> Self {
        Self {
            handle,
            armed: true,
        }
    }

    fn finish(mut self) -> Result<()> {
        self.armed = false;
        reset_request(self.handle)
    }
}

impl Drop for ResetGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = reset_request(self.handle);
        }
    }
}

fn validate_url(url: &str) -> Result<()> {
    let ok_scheme = url
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        || url
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    if !ok_scheme {
        return Err(Error::Server(
            "unsupported URL scheme: only http and https are allowed".to_string(),
        ));
    }
    if url.contains(['\r', '\n', '\0']) {
        return Err(Error::Server("invalid character in URL".to_string()));
    }
    Ok(())
}

fn validate_header(name: &str, value: &str) -> Result<()> {
    if name.is_empty()
        || name.contains(['\r', '\n', ':', '\0'])
        || value.contains(['\r', '\n', '\0'])
    {
        return Err(Error::Server("invalid HTTP header".to_string()));
    }
    Ok(())
}

fn reset_request(h: &Handle) -> Result<()> {
    set_long(h, CURLOPT_HTTPGET, 0)?;
    set_long(h, CURLOPT_NOBODY, 0)?;
    set_long(h, CURLOPT_UPLOAD, 0)?;
    set_long(h, CURLOPT_POST, 0)?;
    set_ptr(h, CURLOPT_URL, ptr::null())?;
    set_ptr(h, CURLOPT_CUSTOMREQUEST, ptr::null())?;
    set_ptr(h, CURLOPT_READFUNCTION, ptr::null())?;
    set_ptr(h, CURLOPT_READDATA, ptr::null())?;
    set_ptr(h, CURLOPT_HTTPHEADER, ptr::null())?;
    set_ptr(h, CURLOPT_WRITEDATA, ptr::null())?;
    set_ptr(h, CURLOPT_HEADERDATA, ptr::null())?;
    set_off_t(h, CURLOPT_INFILESIZE_LARGE, -1)?;
    Ok(())
}

fn set_long(h: &Handle, opt: CURLoption, val: c_long) -> Result<()> {
    check(unsafe { curl_easy_setopt(h.0, opt, val) }, opt)
}

fn set_ptr(h: &Handle, opt: CURLoption, val: *const c_void) -> Result<()> {
    check(unsafe { curl_easy_setopt(h.0, opt, val) }, opt)
}

fn set_off_t(h: &Handle, opt: CURLoption, val: curl_off_t) -> Result<()> {
    check(unsafe { curl_easy_setopt(h.0, opt, val) }, opt)
}

fn check(code: CURLcode, opt: CURLoption) -> Result<()> {
    if code == CURLE_OK {
        Ok(())
    } else {
        Err(Error::Unreachable(format!(
            "libcurl option {opt}: {}",
            strerror(code)
        )))
    }
}

fn strerror(code: CURLcode) -> String {
    let msg = unsafe { CStr::from_ptr(curl_easy_strerror(code)) };
    format!("libcurl error {code}: {}", msg.to_string_lossy())
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| Error::Server("a request held a NUL byte".to_string()))
}

/// The host part of `url`, so an error can name the server without repeating a header.
fn host_of(url: &str) -> &str {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

struct Slist(*mut curl_slist);

impl Slist {
    fn new() -> Slist {
        Slist(ptr::null_mut())
    }

    fn append(&mut self, s: &str) -> Result<()> {
        let cs = cstring(s)?;
        let next = unsafe { curl_slist_append(self.0, cs.as_ptr()) };
        if next.is_null() {
            Err(Error::Unreachable(
                "libcurl could not add a header".to_string(),
            ))
        } else {
            self.0 = next;
            Ok(())
        }
    }

    fn as_ptr(&self) -> *mut curl_slist {
        self.0
    }
}

impl Drop for Slist {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { curl_slist_free_all(self.0) };
        }
    }
}

mod callbacks {
    use super::*;

    pub(super) struct Sink {
        pub(super) body: Vec<u8>,
        pub(super) limit: Option<usize>,
        pub(super) exceeded: bool,
    }

    /// Returning less than it was given makes libcurl stop with a write error.
    pub(super) extern "C" fn write_cb(
        ptr: *mut c_char,
        size: size_t,
        nmemb: size_t,
        data: *mut c_void,
    ) -> size_t {
        let Some(total) = size.checked_mul(nmemb) else {
            return 0;
        };
        if total == 0 {
            return 0;
        }
        if ptr.is_null() || data.is_null() {
            return 0;
        }
        let sink = unsafe { &mut *(data as *mut Sink) };
        if let Some(limit) = sink.limit {
            if sink.body.len().saturating_add(total) > limit {
                sink.exceeded = true;
                return 0;
            }
        }
        let buf = unsafe { std::slice::from_raw_parts(ptr as *const u8, total) };
        sink.body.extend_from_slice(buf);
        total
    }

    pub(super) extern "C" fn header_cb(
        ptr: *mut c_char,
        size: size_t,
        nmemb: size_t,
        data: *mut c_void,
    ) -> size_t {
        let Some(total) = size.checked_mul(nmemb) else {
            return 0;
        };
        if total == 0 {
            return 0;
        }
        if ptr.is_null() || data.is_null() {
            return 0;
        }
        let buf = unsafe { std::slice::from_raw_parts(ptr as *const u8, total) };
        let headers = unsafe { &mut *(data as *mut Vec<(String, String)>) };
        if let Ok(line) = std::str::from_utf8(buf) {
            let line = line.trim_end();
            if line.starts_with("HTTP/") {
                // A new status line (after `100 Continue`, say): only the last answer's
                // headers count.
                headers.clear();
            } else if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_string(), value.trim().to_string()));
            }
        }
        total
    }

    pub(super) struct ReadState<'a> {
        pub(super) data: &'a [u8],
        pub(super) offset: usize,
    }

    pub(super) extern "C" fn read_cb(
        ptr: *mut c_char,
        size: size_t,
        nmemb: size_t,
        data: *mut c_void,
    ) -> size_t {
        let Some(cap) = size.checked_mul(nmemb) else {
            return CURL_READFUNC_ABORT;
        };
        if cap == 0 {
            return 0;
        }
        if ptr.is_null() || data.is_null() {
            return CURL_READFUNC_ABORT;
        }
        let state = unsafe { &mut *(data as *mut ReadState<'_>) };
        let buf = unsafe { std::slice::from_raw_parts_mut(ptr as *mut u8, cap) };
        let remaining = &state.data[state.offset..];
        let n = remaining.len().min(buf.len());
        buf[..n].copy_from_slice(&remaining[..n]);
        state.offset += n;
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    /// What the test server saw: the request head (lines) and body.
    struct Seen {
        head: Vec<String>,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<String> {
            self.head.iter().skip(1).find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| v.trim().to_string())
            })
        }
    }

    /// A one-shot HTTP server on 127.0.0.1 that answers with `reply` (raw bytes).
    fn serve_once(reply: Vec<u8>) -> (String, mpsc::Receiver<Seen>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut byte = [0u8; 1];
            while !raw.ends_with(b"\r\n\r\n") {
                if s.read(&mut byte).unwrap() == 0 {
                    break;
                }
                raw.push(byte[0]);
            }
            let head: Vec<String> = String::from_utf8_lossy(&raw)
                .split("\r\n")
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect();
            let len = head
                .iter()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            s.read_exact(&mut body).unwrap();
            s.write_all(&reply).unwrap();
            let _ = tx.send(Seen { head, body });
        });
        (url, rx)
    }

    fn transport() -> CurlTransport {
        CurlTransport::with_ca_file("save-relay-3ds-test", None).unwrap()
    }

    #[test]
    fn get_returns_status_headers_and_body() {
        let (url, seen) =
            serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Rev: 7\r\n\r\nhello".to_vec());
        let t = transport();
        let r = t
            .send(&Request::new("GET", &format!("{url}/a")).header("X-Test", "1"))
            .unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
        assert_eq!(r.header_value("x-rev"), Some("7"));
        let seen = seen.recv().unwrap();
        assert!(seen.head[0].starts_with("GET /a "));
        assert_eq!(seen.header("X-Test").as_deref(), Some("1"));
        assert_eq!(
            seen.header("User-Agent").as_deref(),
            Some("save-relay-3ds-test")
        );
    }

    #[test]
    fn post_sends_the_body_and_default_content_type() {
        let (url, seen) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec());
        let t = transport();
        let r = t
            .send(&Request::new("POST", &format!("{url}/upload")).body(b"payload".to_vec()))
            .unwrap();
        assert_eq!(r.status, 200);
        let seen = seen.recv().unwrap();
        assert!(seen.head[0].starts_with("POST /upload "));
        assert_eq!(seen.body, b"payload");
        assert_eq!(
            seen.header("Content-Type").as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(seen.header("Expect"), None);
    }

    #[test]
    fn bodyless_post_keeps_a_given_content_type() {
        let (url, seen) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec());
        let t = transport();
        t.send(
            &Request::new("POST", &format!("{url}/rpc")).header("Content-Type", "application/json"),
        )
        .unwrap();
        let seen = seen.recv().unwrap();
        assert_eq!(
            seen.header("Content-Type").as_deref(),
            Some("application/json")
        );
        assert!(seen.body.is_empty());
    }

    #[test]
    fn an_error_status_is_a_response() {
        let (url, _seen) =
            serve_once(b"HTTP/1.1 409 Conflict\r\nContent-Length: 4\r\n\r\nnope".to_vec());
        let r = transport()
            .send(&Request::new("GET", &format!("{url}/x")))
            .unwrap();
        assert_eq!(r.status, 409);
        assert_eq!(r.body, b"nope");
    }

    #[test]
    fn redirects_are_not_followed() {
        let (url, _seen) = serve_once(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n"
                .to_vec(),
        );
        let r = transport()
            .send(&Request::new("GET", &format!("{url}/x")))
            .unwrap();
        assert_eq!(r.status, 302);
    }

    #[test]
    fn a_body_over_the_limit_is_refused() {
        let (url, _seen) =
            serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789".to_vec());
        let err = transport()
            .send(&Request::new("GET", &format!("{url}/x")).max_response_bytes(4))
            .unwrap_err();
        assert!(matches!(err, Error::Server(_)), "{err:?}");
    }

    #[test]
    fn no_server_is_unreachable_and_names_no_header() {
        // Bind then drop, so the port is almost surely closed.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = transport()
            .send(
                &Request::new("GET", &format!("http://127.0.0.1:{port}/x"))
                    .header("Authorization", "Bearer secret-token"),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Unreachable(_)), "{err:?}");
        assert!(!format!("{err}").contains("secret-token"));
    }

    #[test]
    fn the_handle_is_reused_without_leaking_headers() {
        let t = transport();
        let (url, seen) = serve_once(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec());
        t.send(
            &Request::new("PUT", &format!("{url}/a"))
                .header("X-Id", "one")
                .body(b"1".to_vec()),
        )
        .unwrap();
        assert_eq!(seen.recv().unwrap().header("X-Id").as_deref(), Some("one"));
        let (url, seen) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec());
        t.send(&Request::new("GET", &format!("{url}/b"))).unwrap();
        let seen = seen.recv().unwrap();
        assert!(seen.head[0].starts_with("GET /b "));
        assert_eq!(seen.header("X-Id"), None);
        assert!(seen.body.is_empty());
    }

    #[test]
    fn non_http_url_schemes_are_refused() {
        let t = transport();
        for bad in ["file:///etc/passwd", "ftp://example.com/a", "gopher://x/"] {
            let err = t.send(&Request::new("GET", bad)).unwrap_err();
            assert!(matches!(err, Error::Server(_)), "{bad}: {err:?}");
        }
    }

    #[test]
    fn crlf_in_headers_is_refused_without_leaking_values() {
        let t = transport();
        let err = t
            .send(
                &Request::new("GET", "http://127.0.0.1:1/x")
                    .header("Authorization", "Bearer secret-val\r\nX-Injected: 1"),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Server(_)), "{err:?}");
        assert!(!format!("{err}").contains("secret-val"));

        let err = t
            .send(&Request::new("GET", "http://127.0.0.1:1/x").header("Bad\r\nName", "1"))
            .unwrap_err();
        assert!(matches!(err, Error::Server(_)), "{err:?}");
    }

    #[test]
    fn handle_stays_clean_after_early_header_error() {
        let t = transport();
        let err = t
            .send(&Request::new("GET", "http://127.0.0.1:1/bad").header("X-Bad", "a\r\nb"))
            .unwrap_err();
        assert!(matches!(err, Error::Server(_)));

        let (url, seen) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
        let r = t.send(&Request::new("GET", &format!("{url}/ok"))).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"ok");
        assert_eq!(seen.recv().unwrap().header("X-Bad"), None);
    }

    #[test]
    fn callbacks_handle_zero_length_null_and_overflow_safely() {
        let mut sink = callbacks::Sink {
            body: Vec::new(),
            limit: Some(16),
            exceeded: false,
        };
        let sink_ptr = &mut sink as *mut callbacks::Sink as *mut c_void;
        assert_eq!(callbacks::write_cb(ptr::null_mut(), 1, 0, sink_ptr), 0);
        assert_eq!(
            callbacks::write_cb(ptr::null_mut(), usize::MAX, 2, sink_ptr),
            0
        );
        assert!(sink.body.is_empty());

        let mut headers: Vec<(String, String)> = Vec::new();
        let hdr_ptr = &mut headers as *mut Vec<(String, String)> as *mut c_void;
        assert_eq!(callbacks::header_cb(ptr::null_mut(), 1, 0, hdr_ptr), 0);
        assert_eq!(
            callbacks::header_cb(ptr::null_mut(), usize::MAX, 2, hdr_ptr),
            0
        );
        assert!(headers.is_empty());

        let mut state = callbacks::ReadState {
            data: b"abc",
            offset: 0,
        };
        let state_ptr = &mut state as *mut callbacks::ReadState<'_> as *mut c_void;
        assert_eq!(callbacks::read_cb(ptr::null_mut(), 1, 0, state_ptr), 0);
        assert_eq!(
            callbacks::read_cb(ptr::null_mut(), usize::MAX, 2, state_ptr),
            CURL_READFUNC_ABORT
        );
        assert_eq!(
            callbacks::read_cb(ptr::null_mut(), 1, 4, state_ptr),
            CURL_READFUNC_ABORT
        );
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn concurrent_transport_creation_is_safe() {
        let handles: Vec<_> = (0..4).map(|_| thread::spawn(transport)).collect();
        for h in handles {
            h.join().unwrap();
        }
    }
}
