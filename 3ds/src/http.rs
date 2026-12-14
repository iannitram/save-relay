//! save-relay's [`Transport`] over libcurl, for the 3DS console app (#341, #623, #780).
//!
//! Adapted from dwalker109/cloudpoint (MIT licence, Copyright (c) 2026 dwalker109),
//! `cloudpoint_lib/src/http.rs` at commit 51a71d61b107fa92ed014f0b05f8a7c006f7f851; the full
//! licence text is in `NOTICE`. Cloudpoint's note on why: ureq and minreq build for the
//! console, "but it has many problems, namely inability to use HTTPS or timeouts", so the
//! console uses devkitPro's libcurl (3ds-curl, with 3ds-mbedtls and 3ds-zlib).
//!
//! Changed from Cloudpoint's `CurlHttpClient`:
//! - `send` and streaming `send_to` for any method and body, implementing save-relay's `Transport`
//!   (Cloudpoint had GET, HEAD and PUT; Dropbox and Drive need POST, and `send_to` streams 2xx
//!   chunks straight to a writer without holding an archive in RAM);
//! - buffered response bodies grow through [`WipingBuf`], zeroizing outgrown heap allocations and
//!   failed transfers so OAuth token replies leave no unwiped copies behind (K8);
//! - certificate and host-name checks set on explicitly; nothing can turn them off, and a
//!   missing CA bundle is an error, never a panic or an unchecked connection;
//! - [`CurlTransport::probe_tls`] opens a fresh verified HTTPS connection and extracts only the
//!   negotiated TLS version and leaf certificate subject (`CURLOPT_CERTINFO` + `CURLINFO_TEXT`
//!   callback, wiping scratch lines and ignoring headers/bodies, #623);
//! - the CA bundle is the one shipped in the app's romfs first, then `sdmc:/config/ssl/`;
//! - no redirects followed (as save-relay's `UreqTransport`), an idle timeout instead of a
//!   30-second total one (a large save on slow console Wi-Fi must not be cut off), and the
//!   request's `max_response_bytes` enforced while reading;
//! - headers come back as name and value pairs, cleared at each new status line;
//! - no `Expect: 100-continue`, and `Content-Type: application/octet-stream` only when a
//!   request with a body method has none (Dropbox's content calls reject a form type).

use curl_sys::*;
use libc::{c_char, c_int, c_long, c_void, size_t};
use save_relay::http::{Request, Response, Transport, ERROR_BODY_BYTES, MAX_REQUEST_BODY};
use save_relay::{Error, Result};
use std::ffi::{CStr, CString};
use std::io::Write;
use std::path::Path;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use zeroize::Zeroize;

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

/// Verified TLS handshake summary returned by [`CurlTransport::probe_tls`] (#623).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsProbe {
    /// HTTP status code received over the verified TLS connection.
    pub status: u16,
    /// Negotiated TLS protocol version reported by libcurl (for example `"TLSv1.2"` or `"TLSv1.3"`).
    pub tls_version: String,
    /// Server leaf certificate subject distinguished name reported by libcurl.
    pub cert_subject: String,
}

/// True when `err` came from libcurl rejecting a peer's TLS certificate, host name, or handshake,
/// rather than a pre-TLS DNS, TCP connection, timeout, or local CA-file read error (#623).
pub fn is_tls_refusal(err: &Error) -> bool {
    let Error::Unreachable(msg) = err else {
        return false;
    };
    let Some((_, after)) = msg.split_once("libcurl error ") else {
        return false;
    };
    let Some((digits, _)) = after.split_once(':') else {
        return false;
    };
    let Ok(code) = digits.trim().parse::<u32>() else {
        return false;
    };
    // 35: CURLE_SSL_CONNECT_ERROR
    // 51: legacy CURLE_PEER_FAILED_VERIFICATION (pre-7.62)
    // 58: CURLE_SSL_CERTPROBLEM
    // 59: CURLE_SSL_CIPHER
    // 60: CURLE_PEER_FAILED_VERIFICATION / CURLE_SSL_CACERT
    // 64: CURLE_USE_SSL_FAILED
    // 83: CURLE_SSL_ISSUER_ERROR
    // 90: CURLE_SSL_PINNEDPUBKEYNOTMATCH
    // 91: CURLE_SSL_INVALIDCERTSTATUS
    matches!(code, 35 | 51 | 58 | 59 | 60 | 64 | 83 | 90 | 91)
}

/// A growing byte buffer that wipes every outgrown heap allocation before freeing it and wipes any
/// remaining bytes on drop (K8), so OAuth token JSON replies (`access_token`, `refresh_token`) do
/// not leave unwiped copies in freed heap blocks.
struct WipingBuf {
    buf: Vec<u8>,
    #[cfg(test)]
    growth_wipes: usize,
}

impl WipingBuf {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            #[cfg(test)]
            growth_wipes: 0,
        }
    }

    #[cfg(test)]
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            growth_wipes: 0,
        }
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn extend_from_slice(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let need = self
            .buf
            .len()
            .checked_add(chunk.len())
            .expect("response buffer size overflow");
        if need > self.buf.capacity() {
            let next_cap = self.buf.capacity().saturating_mul(2).max(need).max(64);
            let mut bigger = Vec::with_capacity(next_cap);
            bigger.extend_from_slice(&self.buf);
            let mut old = std::mem::replace(&mut self.buf, bigger);
            if old.capacity() > 0 {
                old.zeroize();
                #[cfg(test)]
                {
                    // SAFETY: `old` is still live and `Vec::zeroize` initialized `0..capacity` to 0.
                    let wiped = unsafe { std::slice::from_raw_parts(old.as_ptr(), old.capacity()) };
                    debug_assert!(wiped.iter().all(|&b| b == 0));
                    self.growth_wipes += 1;
                }
            }
            drop(old);
        }
        debug_assert!(self.buf.len() + chunk.len() <= self.buf.capacity());
        self.buf.extend_from_slice(chunk);
    }

    /// Move the finished buffer out into [`Response::body`], leaving an empty `Vec` so [`Drop`]
    /// does not wipe the returned bytes.
    fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }

    fn wipe(&mut self) {
        if self.buf.capacity() > 0 {
            self.buf.zeroize();
        }
    }
}

impl Drop for WipingBuf {
    fn drop(&mut self) {
        self.wipe();
    }
}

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

    /// A transport that trusts only the PEM CA bundle at `ca_pem_path`, keeping certificate
    /// (`CURLOPT_SSL_VERIFYPEER = 1`) and host-name (`CURLOPT_SSL_VERIFYHOST = 2`) checks on.
    pub fn with_ca_bundle(
        user_agent: &str,
        ca_pem_path: impl AsRef<Path>,
    ) -> Result<CurlTransport> {
        let path = ca_pem_path
            .as_ref()
            .to_str()
            .ok_or_else(|| Error::Server("CA bundle path must be valid UTF-8".to_string()))?;
        CurlTransport::with_ca_file(user_agent, Some(path))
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
            // Clear any default CA directory on backends that support CAPATH (such as OpenSSL) so
            // `ca_file` is the sole trust root; backends without CAPATH (mbedTLS) return
            // CURLE_NOT_BUILT_IN, which is harmless.
            let _ = unsafe { curl_easy_setopt(handle.0, CURLOPT_CAPATH, ptr::null::<c_void>()) };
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

    /// Perform one fresh HTTPS request with certificate and host-name verification strictly on,
    /// returning the HTTP status, negotiated TLS version, and leaf certificate subject (#623).
    ///
    /// Never captures headers, request bodies, or response bodies (any HTTP response bytes are
    /// zeroized and discarded).
    pub fn probe_tls(&self, request: &Request) -> Result<TlsProbe> {
        let is_https = request
            .url
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
        if !is_https {
            return Err(Error::Server(
                "TLS probe requires an https:// URL".to_string(),
            ));
        }
        let mut capture = callbacks::TlsProbeCapture::default();
        let limit = Some(request.max_response_bytes.unwrap_or(ERROR_BODY_BYTES));
        let mut resp = self.exchange_inner(
            request,
            callbacks::BodyTarget::Buffer { limit },
            Some(&mut capture),
        )?;
        resp.body.zeroize();

        let tls_version = capture.tls_version.ok_or_else(|| {
            Error::Server("libcurl did not report the negotiated TLS protocol version".to_string())
        })?;
        let cert_subject = capture.cert_subject.ok_or_else(|| {
            Error::Server("libcurl did not report the server certificate subject".to_string())
        })?;
        Ok(TlsProbe {
            status: resp.status,
            tls_version,
            cert_subject,
        })
    }

    /// Run `request` without TLS probe metadata capture.
    fn exchange(&self, request: &Request, target: callbacks::BodyTarget<'_>) -> Result<Response> {
        self.exchange_inner(request, target, None)
    }

    /// Execute one HTTP/HTTPS request on the locked libcurl handle, optionally capturing verified
    /// TLS handshake metadata (`tls_capture`) on a fresh connection.
    fn exchange_inner(
        &self,
        request: &Request,
        target: callbacks::BodyTarget<'_>,
        mut tls_capture: Option<&mut callbacks::TlsProbeCapture>,
    ) -> Result<Response> {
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

        if let Some(cap) = tls_capture.as_deref_mut() {
            set_long(&h, CURLOPT_FRESH_CONNECT, 1)?;
            set_long(&h, CURLOPT_FORBID_REUSE, 1)?;
            let _ = unsafe { curl_easy_setopt(h.0, CURLOPT_CERTINFO, 1 as c_long) };
            set_ptr(
                &h,
                CURLOPT_DEBUGFUNCTION,
                callbacks::debug_cb as *const c_void,
            )?;
            set_ptr(
                &h,
                CURLOPT_DEBUGDATA,
                cap as *mut callbacks::TlsProbeCapture as *mut c_void,
            )?;
            set_long(&h, CURLOPT_VERBOSE, 1)?;
        }

        let streamed = matches!(target, callbacks::BodyTarget::Stream { .. });
        let mut state = callbacks::TransferState::new(Some(h.0), target);
        let state_ptr = &mut state as *mut callbacks::TransferState<'_> as *mut c_void;
        set_ptr(&h, CURLOPT_WRITEDATA, state_ptr)?;
        set_ptr(&h, CURLOPT_HEADERDATA, state_ptr)?;

        let code = unsafe { curl_easy_perform(h.0) };
        if code == CURLE_OK {
            if let Some(cap) = tls_capture {
                if let Some(subject) = read_leaf_certinfo_subject(&h) {
                    cap.cert_subject = Some(subject);
                }
            }
        }
        // The pointers to `state`, `read`, `headers`, `tls_capture` and the strings are only valid
        // for this call: clear them before the handle can be used again.
        guard.finish()?;
        if let Some(abort) = state.abort.take() {
            return Err(match abort {
                callbacks::AbortReason::BodyLimit(limit) => {
                    Error::Server(format!("HTTP response body exceeds the {limit}-byte limit"))
                }
                callbacks::AbortReason::StreamMax(max) => {
                    Error::TooLarge(format!("the answer is over the {max}-byte limit"))
                }
                callbacks::AbortReason::SinkIo(message) => Error::Io(message),
            });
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
        let body = if streamed && (200..300).contains(&status) {
            Vec::new()
        } else {
            state.buf.take()
        };
        Ok(Response {
            status,
            headers: state.headers,
            body,
        })
    }
}

impl Transport for CurlTransport {
    fn send(&self, request: &Request) -> Result<Response> {
        self.exchange(
            request,
            callbacks::BodyTarget::Buffer {
                limit: request.max_response_bytes,
            },
        )
    }

    fn send_to(&self, request: &Request, sink: &mut dyn Write, max: u64) -> Result<Response> {
        self.exchange(
            request,
            callbacks::BodyTarget::Stream {
                writer: sink,
                max,
                written: 0,
                error_limit: request.max_response_bytes.unwrap_or(ERROR_BODY_BYTES),
            },
        )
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
    set_long(h, CURLOPT_VERBOSE, 0)?;
    set_long(h, CURLOPT_FRESH_CONNECT, 0)?;
    set_long(h, CURLOPT_FORBID_REUSE, 0)?;
    let _ = unsafe { curl_easy_setopt(h.0, CURLOPT_CERTINFO, 0 as c_long) };
    set_ptr(h, CURLOPT_DEBUGFUNCTION, ptr::null())?;
    set_ptr(h, CURLOPT_DEBUGDATA, ptr::null())?;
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

/// Read the leaf certificate's `Subject:` line from `CURLINFO_CERTINFO` when supported by the
/// active libcurl TLS backend (OpenSSL, LibreSSL, and mbedTLS).
fn read_leaf_certinfo_subject(h: &Handle) -> Option<String> {
    let mut certinfo_ptr: *const curl_certinfo = ptr::null();
    let rc = unsafe { curl_easy_getinfo(h.0, CURLINFO_CERTINFO, &mut certinfo_ptr) };
    if rc != CURLE_OK || certinfo_ptr.is_null() {
        return None;
    }
    // SAFETY: libcurl owns the `curl_certinfo` struct until the next `perform` or handle cleanup.
    let info = unsafe { &*certinfo_ptr };
    if info.num_of_certs <= 0 || info.certinfo.is_null() {
        return None;
    }
    // Index 0 is always the server's leaf certificate.
    let mut slist = unsafe { *info.certinfo };
    while !slist.is_null() {
        let node = unsafe { &*slist };
        if !node.data.is_null() {
            let entry = unsafe { CStr::from_ptr(node.data) }.to_string_lossy();
            if entry
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("Subject:"))
            {
                let clean = collapse_one_line(&entry[8..]);
                if !clean.is_empty() && clean != "[NONE]" {
                    return Some(clean);
                }
            }
        }
        slist = node.next;
    }
    None
}

/// Trim and collapse control characters and repeated whitespace into single spaces.
fn collapse_one_line(raw: &str) -> String {
    let mut out = String::new();
    for word in raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
    {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Extract the negotiated TLS version (such as `"TLSv1.2"` or `"TLSv1.3"`) from one libcurl
/// `CURLINFO_TEXT` handshake summary line across OpenSSL, LibreSSL, SecureTransport, and mbedTLS.
fn extract_tls_version(line: &str) -> Option<String> {
    let trimmed = line.trim().trim_start_matches('*').trim();
    if let Some(rest) = trimmed.strip_prefix("SSL connection using ") {
        let raw_ver = rest.split('/').next().unwrap_or(rest).trim();
        return normalize_tls_version(raw_ver);
    }
    if let Some(rest) = trimmed.strip_prefix("mbedTLS: ") {
        if let Some((raw_ver, _)) = rest.split_once(" Handshake complete") {
            return normalize_tls_version(raw_ver.trim());
        }
    }
    None
}

/// Canonicalize `"TLS 1.2"` / `"TLSv1.2"` / `"TLS 1.3"` / `"TLSv1.3"` strings while rejecting
/// non-TLS tokens.
fn normalize_tls_version(raw: &str) -> Option<String> {
    let clean = collapse_one_line(raw);
    if let Some(ver) = clean.strip_prefix("TLS ") {
        if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Some(format!("TLSv{ver}"));
        }
    }
    if clean.starts_with("TLSv")
        && clean.len() > 4
        && clean[4..].bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return Some(clean);
    }
    None
}

/// Extract the server certificate subject DN from one libcurl `CURLINFO_TEXT` certificate dump
/// line across OpenSSL/LibreSSL (`"subject: ..."`) and mbedTLS (`"subject name      : ..."`).
fn extract_cert_subject(line: &str) -> Option<String> {
    let trimmed = line.trim().trim_start_matches('*').trim();
    if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("subject:"))
    {
        let clean = collapse_one_line(&trimmed[8..]);
        if !clean.is_empty() && clean != "[NONE]" {
            return Some(clean);
        }
    }
    if trimmed
        .get(..12)
        .is_some_and(|p| p.eq_ignore_ascii_case("subject name"))
    {
        let after = trimmed[12..].trim_start();
        if let Some(rest) = after.strip_prefix(':') {
            let clean = collapse_one_line(rest);
            if !clean.is_empty() && clean != "[NONE]" {
                return Some(clean);
            }
        }
    }
    None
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

    /// Per-probe capture state storing only the negotiated TLS protocol version and leaf
    /// certificate subject (#623).
    #[derive(Default)]
    pub(super) struct TlsProbeCapture {
        pub(super) tls_version: Option<String>,
        pub(super) cert_subject: Option<String>,
    }

    /// libcurl `CURLOPT_DEBUGFUNCTION` inspecting ONLY `CURLINFO_TEXT` handshake lines for TLS
    /// version and leaf certificate subject while ignoring all header and body buffers and wiping
    /// temporary text immediately.
    pub(super) extern "C" fn debug_cb(
        _handle: *mut CURL,
        infotype: curl_infotype,
        data: *mut c_char,
        size: size_t,
        userptr: *mut c_void,
    ) -> c_int {
        if infotype != CURLINFO_TEXT || data.is_null() || userptr.is_null() || size == 0 {
            return 0;
        }
        let capture = unsafe { &mut *(userptr as *mut TlsProbeCapture) };
        if capture.tls_version.is_some() && capture.cert_subject.is_some() {
            return 0;
        }
        let capped = size.min(2048);
        let raw = unsafe { std::slice::from_raw_parts(data as *const u8, capped) };
        let mut scratch = String::from_utf8_lossy(raw).into_owned();
        for line in scratch.lines() {
            if capture.tls_version.is_none() {
                capture.tls_version = extract_tls_version(line);
            }
            if capture.cert_subject.is_none() {
                capture.cert_subject = extract_cert_subject(line);
            }
        }
        scratch.zeroize();
        0
    }

    pub(super) enum BodyTarget<'a> {
        Buffer {
            limit: Option<usize>,
        },
        Stream {
            writer: &'a mut dyn Write,
            max: u64,
            written: u64,
            error_limit: usize,
        },
    }

    pub(super) enum AbortReason {
        BodyLimit(usize),
        StreamMax(u64),
        SinkIo(String),
    }

    pub(super) struct TransferState<'a> {
        easy: Option<*mut CURL>,
        pub(super) headers: Vec<(String, String)>,
        pub(super) status: Option<u16>,
        pub(super) buf: WipingBuf,
        pub(super) target: BodyTarget<'a>,
        pub(super) abort: Option<AbortReason>,
    }

    impl<'a> TransferState<'a> {
        pub(super) fn new(easy: Option<*mut CURL>, target: BodyTarget<'a>) -> Self {
            Self {
                easy,
                headers: Vec::new(),
                status: None,
                buf: WipingBuf::new(),
                target,
                abort: None,
            }
        }

        fn resolved_status(&mut self) -> u16 {
            if let Some(code) = self.status {
                return code;
            }
            if let Some(easy) = self.easy {
                let mut raw: c_long = 0;
                let rc = unsafe { curl_easy_getinfo(easy, CURLINFO_RESPONSE_CODE, &mut raw) };
                if rc == CURLE_OK && raw > 0 {
                    if let Ok(code) = u16::try_from(raw) {
                        self.status = Some(code);
                        return code;
                    }
                }
            }
            0
        }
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
        let state = unsafe { &mut *(data as *mut TransferState<'_>) };
        let buf = unsafe { std::slice::from_raw_parts(ptr as *const u8, total) };
        let status = state.resolved_status();
        match &mut state.target {
            BodyTarget::Buffer { limit } => {
                if let Some(limit) = *limit {
                    if state.buf.len().saturating_add(total) > limit {
                        state.abort = Some(AbortReason::BodyLimit(limit));
                        return 0;
                    }
                }
                state.buf.extend_from_slice(buf);
                total
            }
            BodyTarget::Stream {
                writer,
                max,
                written,
                error_limit,
            } => {
                if (200..300).contains(&status) {
                    let next = match written.checked_add(total as u64) {
                        Some(n) if n <= *max => n,
                        _ => {
                            state.abort = Some(AbortReason::StreamMax(*max));
                            return 0;
                        }
                    };
                    if let Err(error) = writer.write_all(buf) {
                        state.abort = Some(AbortReason::SinkIo(error.to_string()));
                        return 0;
                    }
                    *written = next;
                    total
                } else {
                    if state.buf.len().saturating_add(total) > *error_limit {
                        state.abort = Some(AbortReason::BodyLimit(*error_limit));
                        return 0;
                    }
                    state.buf.extend_from_slice(buf);
                    total
                }
            }
        }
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
        let state = unsafe { &mut *(data as *mut TransferState<'_>) };
        if let Ok(line) = std::str::from_utf8(buf) {
            let line = line.trim_end();
            if line
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("HTTP/"))
            {
                // A new status line (after `100 Continue`, say): only the last answer's
                // headers and status count.
                state.headers.clear();
                state.status = line
                    .split_ascii_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse::<u16>().ok());
            } else if let Some((name, value)) = line.split_once(':') {
                state
                    .headers
                    .push((name.trim().to_string(), value.trim().to_string()));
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
    use std::io::{self, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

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
            // Client may abort early on size limits or sink write failures.
            let _ = s.write_all(&reply);
            let _ = s.flush();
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
        let mut state =
            callbacks::TransferState::new(None, callbacks::BodyTarget::Buffer { limit: Some(16) });
        let state_ptr = &mut state as *mut callbacks::TransferState<'_> as *mut c_void;
        assert_eq!(callbacks::write_cb(ptr::null_mut(), 1, 0, state_ptr), 0);
        assert_eq!(
            callbacks::write_cb(ptr::null_mut(), usize::MAX, 2, state_ptr),
            0
        );
        assert!(state.buf.is_empty());

        assert_eq!(callbacks::header_cb(ptr::null_mut(), 1, 0, state_ptr), 0);
        assert_eq!(
            callbacks::header_cb(ptr::null_mut(), usize::MAX, 2, state_ptr),
            0
        );
        assert!(state.headers.is_empty());

        let mut read_state = callbacks::ReadState {
            data: b"abc",
            offset: 0,
        };
        let read_ptr = &mut read_state as *mut callbacks::ReadState<'_> as *mut c_void;
        assert_eq!(callbacks::read_cb(ptr::null_mut(), 1, 0, read_ptr), 0);
        assert_eq!(
            callbacks::read_cb(ptr::null_mut(), usize::MAX, 2, read_ptr),
            CURL_READFUNC_ABORT
        );
        assert_eq!(
            callbacks::read_cb(ptr::null_mut(), 1, 4, read_ptr),
            CURL_READFUNC_ABORT
        );
        assert_eq!(read_state.offset, 0);
    }

    /// Verify TLS version and subject extraction across OpenSSL, LibreSSL, SecureTransport, and mbedTLS while ignoring headers.
    #[test]
    fn tls_probe_parsers_cover_openssl_libressl_securetransport_and_mbedtls_without_capturing_headers(
    ) {
        // ClientHello record-layer framing must NOT be mistaken for the negotiated version.
        assert_eq!(
            extract_tls_version("TLSv1.2 (OUT), TLS handshake, Client hello (1):"),
            None
        );
        assert_eq!(
            extract_tls_version(
                "SSL connection using TLSv1.3 / TLS_AES_256_GCM_SHA384 / x25519 / RSASSA-PSS"
            )
            .as_deref(),
            Some("TLSv1.3")
        );
        assert_eq!(
            extract_tls_version("SSL connection using TLS 1.2 / ECDHE-RSA-AES128-GCM-SHA256")
                .as_deref(),
            Some("TLSv1.2")
        );
        assert_eq!(
            extract_tls_version(
                "mbedTLS: TLSv1.2 Handshake complete, cipher is TLS-ECDHE-RSA-WITH-AES-128-GCM-SHA256"
            )
            .as_deref(),
            Some("TLSv1.2")
        );

        assert_eq!(
            extract_cert_subject("  subject: CN=api.dropboxapi.com\n").as_deref(),
            Some("CN=api.dropboxapi.com")
        );
        assert_eq!(
            extract_cert_subject(" subject name      : CN=api.dropboxapi.com, O=Dropbox")
                .as_deref(),
            Some("CN=api.dropboxapi.com, O=Dropbox")
        );

        // `debug_cb` ignores `CURLINFO_HEADER_OUT` and `CURLINFO_DATA_IN` completely.
        let mut cap = callbacks::TlsProbeCapture::default();
        let cap_ptr = &mut cap as *mut callbacks::TlsProbeCapture as *mut c_void;
        let auth_hdr = b"Authorization: Bearer top-secret-token\r\nsubject: CN=evil\r\n";
        callbacks::debug_cb(
            ptr::null_mut(),
            CURLINFO_HEADER_OUT,
            auth_hdr.as_ptr() as *mut c_char,
            auth_hdr.len(),
            cap_ptr,
        );
        assert!(cap.cert_subject.is_none());
        assert!(cap.tls_version.is_none());

        let mbed_lines =
            b"mbedTLS: TLSv1.2 Handshake complete, cipher is AES\n subject name : CN=localhost\n";
        callbacks::debug_cb(
            ptr::null_mut(),
            CURLINFO_TEXT,
            mbed_lines.as_ptr() as *mut c_char,
            mbed_lines.len(),
            cap_ptr,
        );
        assert_eq!(cap.tls_version.as_deref(), Some("TLSv1.2"));
        assert_eq!(cap.cert_subject.as_deref(), Some("CN=localhost"));

        // Plain `http://` is rejected by `probe_tls`.
        let err = transport()
            .probe_tls(&Request::new("GET", "http://127.0.0.1:1/plain"))
            .unwrap_err();
        assert!(matches!(err, Error::Server(_)), "{err:?}");

        assert!(is_tls_refusal(&Error::Unreachable(
            "bad: libcurl error 60: peer certificate could not be verified".into()
        )));
        assert!(is_tls_refusal(&Error::Unreachable(
            "bad: libcurl error 35: SSL connect error".into()
        )));
        assert!(!is_tls_refusal(&Error::Unreachable(
            "dns: libcurl error 6: Couldn't resolve host name".into()
        )));
        assert!(!is_tls_refusal(&Error::Unreachable(
            "tcp: libcurl error 7: Couldn't connect to server".into()
        )));
        assert!(!is_tls_refusal(&Error::Unreachable(
            "ca: libcurl error 77: error reading CA cert file".into()
        )));
    }

    #[test]
    fn concurrent_transport_creation_is_safe() {
        let handles: Vec<_> = (0..4).map(|_| thread::spawn(transport)).collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn wiping_buf_preserves_bytes_across_growth_and_zeroes_outgrown_and_wiped_buffers() {
        let mut wb = WipingBuf::with_capacity(4);
        let chunks: &[&[u8]] = &[
            b"{\"access_token\":\"",
            b"secret-access-token-0123456789-abcdef",
            b"\",\"refresh_token\":\"",
            b"secret-refresh-token-9876543210-fedcba-extra-padding-to-force-another-reallocation\"}",
        ];
        let mut expected = Vec::new();
        for chunk in chunks {
            wb.extend_from_slice(chunk);
            expected.extend_from_slice(chunk);
        }
        assert!(
            wb.growth_wipes >= 2,
            "expected multiple zeroed reallocations, got {}",
            wb.growth_wipes
        );
        let ptr_before_take = wb.buf.as_ptr();
        let taken = wb.take();
        assert_eq!(taken, expected);
        assert_eq!(
            taken.as_ptr(),
            ptr_before_take,
            "take() moves without copying"
        );
        assert_eq!(wb.len(), 0);
        assert_eq!(wb.buf.capacity(), 0);

        // Verify in-place zeroization on wipe/drop before the allocation is released.
        let mut aborted = WipingBuf::with_capacity(32);
        aborted.extend_from_slice(b"refresh_token=top-secret");
        let (ptr, cap) = (aborted.buf.as_ptr(), aborted.buf.capacity());
        aborted.wipe();
        // SAFETY: `aborted.buf` still owns `ptr..ptr + cap`, initialized to 0 by `Vec::zeroize`.
        let mem = unsafe { std::slice::from_raw_parts(ptr, cap) };
        assert_eq!(aborted.buf.as_ptr(), ptr);
        assert!(mem.iter().all(|&b| b == 0), "{mem:?}");
    }

    #[test]
    fn send_to_streams_multi_mib_2xx_body_incrementally_without_buffering_response() {
        let payload: Vec<u8> = (0..(2 * 1024 * 1024 + 137))
            .map(|i| (i % 251) as u8)
            .collect();
        let total_len = payload.len();
        let first_burst = 128 * 1024;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/archive.bin", listener.local_addr().unwrap());
        let (first_seen_tx, first_seen_rx) = mpsc::channel::<()>();
        let server_payload = payload.clone();

        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_nodelay(true).unwrap();
            let mut raw = Vec::new();
            let mut byte = [0u8; 1];
            while !raw.ends_with(b"\r\n\r\n") {
                if s.read(&mut byte).unwrap() == 0 {
                    break;
                }
                raw.push(byte[0]);
            }
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\nX-Stream: yes\r\n\r\n"
            )
            .unwrap();
            s.write_all(&server_payload[..first_burst]).unwrap();
            s.flush().unwrap();
            // Wait until the client's `Write` sink confirms it received bytes before we send the
            // remaining ~1.9 MiB: proves `CurlTransport::send_to` streams incrementally rather
            // than buffering the whole body first.
            first_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("client sink did not receive streamed chunks incrementally");
            for chunk in server_payload[first_burst..].chunks(64 * 1024) {
                s.write_all(chunk).unwrap();
            }
            s.flush().unwrap();
        });

        struct IncrementalSink {
            out: Vec<u8>,
            writes: usize,
            notify: Option<mpsc::Sender<()>>,
        }

        impl Write for IncrementalSink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.out.extend_from_slice(buf);
                if self.out.len() >= 32 * 1024 {
                    if let Some(tx) = self.notify.take() {
                        let _ = tx.send(());
                    }
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut sink = IncrementalSink {
            out: Vec::new(),
            writes: 0,
            notify: Some(first_seen_tx),
        };
        // Set a small `max_response_bytes` (like `webdav.rs` does for error bodies) while `max`
        // bounds the streamed 2xx body.
        let req = Request::new("GET", &url).max_response_bytes(1024);
        let resp = transport()
            .send_to(&req, &mut sink, total_len as u64)
            .unwrap();
        server.join().unwrap();

        assert_eq!(resp.status, 200);
        assert_eq!(resp.header_value("x-stream"), Some("yes"));
        assert!(
            resp.body.is_empty(),
            "2xx send_to must return an empty Response.body"
        );
        assert!(
            sink.writes >= 2,
            "expected multiple incremental writes, got {}",
            sink.writes
        );
        assert_eq!(sink.out, payload);
    }

    #[test]
    fn send_to_non_2xx_writes_zero_bytes_to_sink_and_returns_error_body() {
        struct UntouchedSink(usize);
        impl Write for UntouchedSink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0 += buf.len();
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let t = transport();
        for (reply, expected_status, expected_body) in [
            (
                &b"HTTP/1.1 404 Not Found\r\nContent-Length: 19\r\n\r\n{\"error\":\"missing\"}"[..],
                404u16,
                &b"{\"error\":\"missing\"}"[..],
            ),
            (
                &b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 409 Conflict\r\nContent-Length: 20\r\n\r\n{\"error\":\"conflict\"}"[..],
                409u16,
                &b"{\"error\":\"conflict\"}"[..],
            ),
        ] {
            let (url, _seen) = serve_once(reply.to_vec());
            let mut sink = UntouchedSink(0);
            let resp = t
                .send_to(&Request::new("GET", &format!("{url}/item")), &mut sink, 0)
                .unwrap();
            assert_eq!(sink.0, 0, "status {expected_status} must write 0 bytes");
            assert_eq!(resp.status, expected_status);
            assert_eq!(resp.body, expected_body);
        }
    }

    #[test]
    fn send_to_refuses_bodies_over_max_and_surfaces_writer_io_errors() {
        let t = transport();

        // 2xx exceeding `max` returns `Error::TooLarge` and never writes past `max` into `sink`.
        let body = vec![b'a'; 8192];
        let mut reply =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        reply.extend_from_slice(&body);
        let (url, _seen) = serve_once(reply.clone());
        let mut partial = Vec::new();
        let err = t
            .send_to(
                &Request::new("GET", &format!("{url}/big")),
                &mut partial,
                1000,
            )
            .unwrap_err();
        assert!(matches!(err, Error::TooLarge(_)), "{err:?}");
        assert!(save_relay::http::is_over_limit(&err));
        assert!(partial.len() <= 1000, "wrote {} > 1000", partial.len());

        // Non-2xx exceeding `request.max_response_bytes` returns `Error::Server` without touching `sink`.
        let (url, _seen) = serve_once(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 32\r\n\r\n0123456789abcdef0123456789abcdef".to_vec(),
        );
        let mut untouched = Vec::new();
        let err = t
            .send_to(
                &Request::new("GET", &format!("{url}/err")).max_response_bytes(8),
                &mut untouched,
                1024,
            )
            .unwrap_err();
        assert!(matches!(err, Error::Server(_)), "{err:?}");
        assert!(save_relay::http::is_over_limit(&err));
        assert!(untouched.is_empty());

        // Sink write failure aborts transfer and surfaces `Error::Io`, leaving the handle clean.
        struct FailingSink;
        impl Write for FailingSink {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("sd card write failed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (url, _seen) = serve_once(reply);
        let err = t
            .send_to(
                &Request::new("GET", &format!("{url}/io")),
                &mut FailingSink,
                16 * 1024,
            )
            .unwrap_err();
        match err {
            Error::Io(msg) => assert!(msg.contains("sd card write failed"), "{msg}"),
            other => panic!("expected Error::Io, got {other:?}"),
        }

        // Reuse the exact same transport handle immediately afterwards.
        let (url, _seen) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
        let mut clean = Vec::new();
        let resp = t
            .send_to(&Request::new("GET", &format!("{url}/after")), &mut clean, 8)
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(clean, b"ok");
    }
}
