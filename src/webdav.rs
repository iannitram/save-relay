//! Nextcloud over WebDAV, one of the three services (docs/adr/0002-storage-backends.md). The
//! URL helpers and the PROPFIND parser are pure; `WebDav` sends its requests through a
//! `http::Transport` (the real one is behind the `http` feature), so the core builds without a
//! network stack. Its overwrite guard is the server's own `If-Match`, backed by the revision
//! marker `sync` writes first (`Remote::needs_rev_marker`, #149).

use crate::error::{Error, Result};
use crate::remote::RemoteEntry;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;
use zeroize::Zeroizing;

mod upload;
pub use upload::{
    upload_folder, Uploaded, MAX_CHUNK, MAX_CHUNKS, MIN_CHUNK, PLAIN_PUT_MAX, UPLOAD_CHUNK,
};

/// The WebDAV files URL for `user` on the Nextcloud at `server`, ending in `/`:
/// `files_url("https://cloud.example.org/", "me")` ->
/// `"https://cloud.example.org/remote.php/dav/files/me/"`. `server` may carry a path
/// (`https://example.org/nextcloud`). It must start with `http://` or `https://`, else
/// `Error::Usage`. The user name is percent-encoded like a path segment (`encode_segment`).
pub fn files_url(server: &str, user: &str) -> Result<String> {
    if !server.starts_with("http://") && !server.starts_with("https://") {
        return Err(Error::Usage(
            "the WebDAV server must start with http:// or https://".into(),
        ));
    }
    Ok(format!(
        "{}/remote.php/dav/files/{}/",
        server.trim_end_matches('/'),
        encode_segment(user)
    ))
}

/// A warning for a `server` that uses plain `http://` outside localhost and private addresses:
/// the app password and saves would cross the network unencrypted. `None` for `https://` and
/// trusted local addresses.
pub fn http_warning(server: &str) -> Option<String> {
    let rest = server.strip_prefix("http://")?;
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    let local_ip = host.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
        std::net::IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        std::net::IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    });
    if host.eq_ignore_ascii_case("localhost") || local_ip {
        return None;
    }
    Some(format!(
        "Warning: {server} uses http://, so the app password and your saves cross the network unencrypted. Use https:// unless this is a network you trust."
    ))
}

/// Percent-encode one path segment: keep `A-Z a-z 0-9 - . _ ~`, encode every other byte of the
/// UTF-8 as `%XX` (uppercase hex). `"Uncharted 1"` -> `"Uncharted%201"`.
pub fn encode_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(encoded, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    encoded
}

/// `encode_segment` on each `/`-separated segment, joined with `/`.
pub fn encode_path(path: &str) -> String {
    path.split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// Parse a `PROPFIND` (Depth: 1) `207 Multi-Status` body into the children of the folder whose
/// href path is `dir_href` (the folder's own response is left out). Reads `href`,
/// `resourcetype/collection`, `getcontentlength`, `getetag` (quotes kept as sent), in any
/// namespace prefix. Names are percent-decoded. Sorted by name. Malformed XML: `Error::Server`.
pub fn parse_propfind(xml: &str, dir_href: &str) -> Result<Vec<RemoteEntry>> {
    let mut reader = NsReader::from_str(xml);
    let mut entries = Vec::new();
    let mut current: Option<Response> = None;
    let mut field: Option<(Field, String)> = None;
    let mut depth = 0usize;
    let own = dir_href.trim_end_matches('/');

    loop {
        let (ns, event) = reader.read_resolved_event().map_err(xml_error)?;
        match event {
            Event::Start(start) => {
                depth += 1;
                if !is_dav(&ns) {
                    continue;
                }
                match start.local_name().as_ref() {
                    "response" => {
                        current = Some(Response::default());
                        field = None;
                    }
                    "href" => field = Some((Field::Href, String::new())),
                    "getcontentlength" => field = Some((Field::Length, String::new())),
                    "getetag" => field = Some((Field::Etag, String::new())),
                    "collection" => {
                        if let Some(response) = current.as_mut() {
                            response.is_dir = true;
                        }
                    }
                    _ => {}
                }
            }
            Event::Empty(start) => {
                if !is_dav(&ns) {
                    continue;
                }
                match start.local_name().as_ref() {
                    "href" => {
                        if let Some(response) = current.as_mut() {
                            response.href = Some(String::new());
                        }
                    }
                    "collection" => {
                        if let Some(response) = current.as_mut() {
                            response.is_dir = true;
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(text) => {
                if let Some((_, buffer)) = field.as_mut() {
                    buffer.push_str(&text.xml10_content());
                }
            }
            // Since quick-xml 0.38 an entity or character reference in text is its own event.
            Event::GeneralRef(reference) => {
                if let Some((_, buffer)) = field.as_mut() {
                    match reference.resolve_char_ref().map_err(xml_error)? {
                        Some(ch) => buffer.push(ch),
                        None => buffer.push_str(resolve_predefined_entity(&reference).ok_or_else(
                            || {
                                Error::Server(format!(
                                    "the PROPFIND body has an unknown entity '&{};'",
                                    &*reference
                                ))
                            },
                        )?),
                    }
                }
            }
            Event::CData(text) => {
                if let Some((_, buffer)) = field.as_mut() {
                    buffer.push_str(&text.into_inner());
                }
            }
            Event::End(end) => {
                depth = depth.saturating_sub(1);
                if !is_dav(&ns) {
                    continue;
                }
                match end.local_name().as_ref() {
                    "href" | "getcontentlength" | "getetag" => {
                        if let Some((kind, text)) = field.take() {
                            if let Some(response) = current.as_mut() {
                                response.set(kind, &text)?;
                            }
                        }
                    }
                    "response" => {
                        field = None;
                        if let Some(response) = current.take() {
                            if let Some(entry) = response.into_entry(own) {
                                entries.push(entry);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    if depth != 0 || current.is_some() {
        return Err(Error::Server(
            "the PROPFIND body ended before the XML did".into(),
        ));
    }

    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

#[derive(Debug, Default)]
struct Response {
    href: Option<String>,
    is_dir: bool,
    size: Option<u64>,
    etag: Option<String>,
}

impl Response {
    fn set(&mut self, kind: Field, text: &str) -> Result<()> {
        let text = text.trim();
        match kind {
            Field::Href => self.href = Some(text.to_string()),
            Field::Length if text.is_empty() => self.size = None,
            Field::Length => {
                self.size = Some(text.parse().map_err(|_| {
                    Error::Server(format!("the PROPFIND body has a bad size: '{text}'"))
                })?);
            }
            Field::Etag if text.is_empty() => self.etag = None,
            Field::Etag => self.etag = Some(text.to_string()),
        }
        Ok(())
    }

    fn into_entry(self, own: &str) -> Option<RemoteEntry> {
        let href = self.href?;
        let path = href.split(['?', '#']).next().unwrap_or(&href);
        let path = path.trim_end_matches('/');
        if path == own {
            return None;
        }
        let segment = path.rsplit('/').next().unwrap_or("");
        if segment.is_empty() {
            return None;
        }
        Some(RemoteEntry {
            name: decode_percent(segment),
            is_dir: self.is_dir,
            size: if self.is_dir {
                0
            } else {
                self.size.unwrap_or(0)
            },
            etag: self.etag,
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum Field {
    Href,
    Length,
    Etag,
}

fn is_dav(ns: &ResolveResult<'_>) -> bool {
    matches!(ns, ResolveResult::Bound(namespace) if namespace.0 == "DAV:")
}

fn xml_error(error: impl std::fmt::Display) -> Error {
    Error::Server(format!("the PROPFIND body is not valid XML: {error}"))
}

fn decode_percent(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                decoded.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The folder above `path`: `"a/b/f"` -> `"a/b"`, `"f"` -> `""` (the files root).
fn parent_path(path: &str) -> String {
    match path.rfind('/') {
        Some(pos) => path[..pos].to_string(),
        None => String::new(),
    }
}

/// The real server, over any `Transport`. Every request carries Basic auth; 401/403 is `Error::AuthFailed`; a
/// connection, DNS, TLS or timeout failure is `Error::Unreachable`; 412 on PUT is `Error::Changed`
/// (on COPY/MOVE it is `Error::Server("exists")`); 404 is `Error::NotFound(path)`; 409 on
/// PUT/MKCOL/MOVE/COPY is `Error::NotFound(parent)`. 404 on PUT is `Error::NotFound(parent)` too:
/// Nextcloud answers a PUT under a missing folder with 404, not 409. `parent` is the path without
/// its last segment, `""` at the top of the files root.
/// The password is never logged or put in an error message.
pub struct WebDav {
    files_url: String,
    auth: Zeroizing<String>,
    transport: std::sync::Arc<dyn crate::http::Transport>,
    /// `Remote::put_file` streams a file larger than this (`Transport::send_streaming`).
    stream_threshold: u64,
    /// `upload_large` sends at most this many bytes in one `PUT` to a server without chunked
    /// upload (`PLAIN_PUT_MAX`).
    plain_put_max: u64,
}

impl WebDav {
    /// `files_url` from `files_url()`; the password from the credential store; `transport`
    /// is `http::UreqTransport` outside tests.
    pub fn new(
        files_url: &str,
        user: &str,
        password: crate::creds::Secret,
        transport: std::sync::Arc<dyn crate::http::Transport>,
    ) -> WebDav {
        // Pre-size both the `user:password` bytes and the `"Basic <b64>"` header value inside
        // `Zeroizing` so neither reallocates an unwiped copy and both are wiped on drop (K8).
        let mut credentials =
            Zeroizing::new(Vec::with_capacity(user.len() + 1 + password.expose().len()));
        credentials.extend_from_slice(user.as_bytes());
        credentials.push(b':');
        credentials.extend_from_slice(password.expose().as_bytes());
        let auth = Self::basic_auth(&credentials);
        drop(credentials);
        drop(password);
        WebDav {
            files_url: files_url.to_string(),
            auth,
            transport,
            stream_threshold: crate::remote::STREAM_THRESHOLD,
            plain_put_max: PLAIN_PUT_MAX,
        }
    }

    /// `Remote::put_file` streams a file over `threshold` bytes in one PUT instead of holding
    /// it in memory; tests pass a few bytes.
    pub fn with_stream_threshold(mut self, threshold: u64) -> WebDav {
        self.stream_threshold = threshold;
        self
    }

    /// `upload_large` refuses a file over `max` bytes on a server without chunked upload
    /// instead of `PLAIN_PUT_MAX`; tests pass a few bytes.
    pub fn with_plain_put_max(mut self, max: u64) -> WebDav {
        self.plain_put_max = max;
        self
    }

    fn basic_auth(bytes: &[u8]) -> Zeroizing<String> {
        const PREFIX: &str = "Basic ";
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let encoded_len = bytes.len().div_ceil(3) * 4;
        let mut result = Zeroizing::new(String::with_capacity(PREFIX.len() + encoded_len));
        result.push_str(PREFIX);
        let mut i = 0;

        while i < bytes.len() {
            let mut bits = 0u32;
            let mut bit_count = 0;

            // Take up to 3 bytes (24 bits) and shift them into the bits variable
            for j in 0..3 {
                if i + j < bytes.len() {
                    bits |= (bytes[i + j] as u32) << (16 - j * 8);
                    bit_count += 8;
                }
            }

            // Process 4 characters at a time
            for j in 0..4 {
                if bit_count >= (j * 6) {
                    let index = (bits >> (18 - j * 6)) & 0x3F;
                    result.push(ALPHABET[index as usize] as char);
                } else {
                    result.push('=');
                }
            }

            i += 3;
        }

        debug_assert_eq!(result.len(), PREFIX.len() + encoded_len);
        result
    }

    fn url(&self, path: &str) -> String {
        let encoded = encode_path(path);
        format!("{}{}", self.files_url, encoded)
    }

    /// The request for `method` on `path`: Basic auth, then `headers`.
    fn build(&self, method: &str, path: &str, headers: &[(&str, String)]) -> crate::http::Request {
        let url = self.url(path);
        let mut request = crate::http::Request::new(method, &url);
        request = request.header("Authorization", &self.auth);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request
    }

    /// Send with `max` as the answer's bound (`http::MAX_ANSWER_BYTES` when `None`); an answer
    /// past it is `Error::TooLarge` (K5).
    fn request_bounded(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Vec<u8>,
        max: Option<usize>,
    ) -> Result<crate::http::Response> {
        let mut request = self.build(method, path, headers);
        if !body.is_empty() {
            request = request.body(body);
        }
        let max = max.unwrap_or(crate::http::MAX_ANSWER_BYTES);
        self.transport
            .send(&request.max_response_bytes(max))
            .map_err(|error| {
                crate::http::too_large(error, &format!("the answer to {method} {path}"), max as u64)
            })
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Vec<u8>,
    ) -> Result<crate::http::Response> {
        self.request_bounded(method, path, headers, body, None)
    }

    /// COPY or MOVE `from` to `to` with `Overwrite: F`. Only the answers that differ from the
    /// common mapping in `send` are special here: 412 (the destination exists) and 409 (the
    /// parent of the destination is missing).
    fn transfer(&self, method: &str, from: &str, to: &str) -> Result<()> {
        let headers = [
            ("Destination", self.url(to)),
            ("Overwrite", "F".to_string()),
        ];
        let response = self.request(method, from, &headers, vec![])?;
        match response.status {
            201 | 204 => Ok(()),
            412 => Err(Error::Server("exists".into())),
            409 => Err(Error::NotFound(match to.rfind('/') {
                Some(pos) => to[..pos].to_string(),
                None => String::new(),
            })),
            404 => Err(Error::NotFound(from.to_string())),
            401 | 403 => Err(Error::AuthFailed),
            status => Err(Error::Server(format!("{} {}: {}", method, from, status))),
        }
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Vec<u8>,
        ok: &[u16],
    ) -> Result<crate::http::Response> {
        let response = self.request(method, path, headers, body)?;
        Self::judge(method, path, response, ok)
    }

    /// `response` when its status is in `ok`, else the error `send` documents.
    fn judge(
        method: &str,
        path: &str,
        response: crate::http::Response,
        ok: &[u16],
    ) -> Result<crate::http::Response> {
        if ok.contains(&response.status) {
            Ok(response)
        } else {
            match response.status {
                404 if method == "PUT" => Err(Error::NotFound(parent_path(path))),
                404 => Err(Error::NotFound(path.to_string())),
                409 => Err(Error::NotFound(parent_path(path))),
                412 if method == "PUT" => Err(Error::Changed),
                401 | 403 => Err(Error::AuthFailed),
                _ => Err(Error::Server(format!(
                    "{} {}: {}",
                    method, path, response.status
                ))),
            }
        }
    }
}

impl crate::remote::Remote for WebDav {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        let response = self.send("PROPFIND", dir, &[("Depth", "1".into())], vec![], &[207])?;
        // The href should be the path portion of the request URL (without the scheme and host)
        let url = self.url(dir);
        let href = if let Some(pos) = url.find("/remote.php/dav/files/") {
            // Extract everything from /remote.php/dav/files/ onwards
            &url[pos..]
        } else {
            // Fallback to just the path part
            let path_start = url.rfind('/').map(|i| i + 1).unwrap_or(0);
            &url[path_start..]
        };

        let entries = parse_propfind(&response.text(), href)?;
        Ok(entries)
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        let response =
            self.request_bounded("GET", path, &[], vec![], Some(crate::remote::MAX_GET_BYTES))?;
        let response = Self::judge("GET", path, response, &[200])?;
        let etag = response
            .header_value("ETag")
            .ok_or_else(|| Error::Server(format!("GET {}: no ETag", path)))?
            .to_string();
        Ok((response.body, etag))
    }

    fn get_to(&self, path: &str, out: &mut dyn std::io::Write, max: u64) -> Result<String> {
        let request = self
            .build("GET", path, &[])
            .max_response_bytes(crate::http::ERROR_BODY_BYTES);
        let response = self
            .transport
            .send_to(&request, out, max)
            .map_err(|error| crate::http::too_large(error, path, max))?;
        let response = Self::judge("GET", path, response, &[200])?;
        Ok(response
            .header_value("ETag")
            .ok_or_else(|| Error::Server(format!("GET {}: no ETag", path)))?
            .to_string())
    }

    fn put(&self, path: &str, bytes: &[u8], pre: &crate::remote::Precondition) -> Result<String> {
        let response = self.send(
            "PUT",
            path,
            &Self::put_headers(pre),
            bytes.to_vec(),
            &[200, 201, 204],
        )?;
        self.put_etag(path, response)
    }

    fn put_file(
        &self,
        path: &str,
        source: &mut dyn crate::remote::ReadSeek,
        len: u64,
        pre: &crate::remote::Precondition,
    ) -> Result<String> {
        if len <= self.stream_threshold {
            let bytes = crate::remote::read_whole(source, len)?;
            return self.put(path, &bytes, pre);
        }
        source.seek(std::io::SeekFrom::Start(0))?;
        let request = self
            .build("PUT", path, &Self::put_headers(pre))
            .max_response_bytes(crate::http::MAX_ANSWER_BYTES);
        let response = self
            .transport
            .send_streaming(&request, source, len)
            .map_err(|error| match error {
                // Preserve a request-body refusal (e.g. a non-streaming transport past 256 MiB)
                // instead of rewriting it as an oversized response.
                Error::TooLarge(_) => error,
                other => crate::http::too_large(
                    other,
                    &format!("the answer to PUT {path}"),
                    crate::http::MAX_ANSWER_BYTES as u64,
                ),
            })?;
        let response = Self::judge("PUT", path, response, &[200, 201, 204])?;
        self.put_etag(path, response)
    }
    fn publish_file(
        &self,
        path: &str,
        source: &mut dyn crate::remote::ReadSeek,
        len: u64,
    ) -> Result<String> {
        let uploaded = self.upload_large(
            path,
            source,
            &crate::remote::Precondition::Any,
            UPLOAD_CHUNK,
            &mut |_, _| {},
        )?;
        if uploaded.size != len {
            return Err(Error::Io(format!(
                "{path} changed size while it was uploaded"
            )));
        }
        // A resumed Nextcloud upload may read only missing chunks after hashing the whole
        // source. Give the publisher's hashing reader one complete final pass as well.
        source.seek(std::io::SeekFrom::Start(0))?;
        std::io::copy(source, &mut std::io::sink())?;
        Ok(uploaded.etag)
    }

    fn mkcol(&self, dir: &str) -> Result<()> {
        self.send("MKCOL", dir, &[], vec![], &[201, 405])?;
        Ok(())
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.transfer("COPY", from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.transfer("MOVE", from, to)
    }
    fn delete(&self, path: &str) -> Result<()> {
        self.send("DELETE", path, &[], vec![], &[200, 204])?;
        Ok(())
    }
    /// A WebDAV server's etag can repeat for two writes in one second with one size, so this guard
    /// does not rely on `If-Match` alone (#149). Nextcloud 33 gives every write a fresh etag, so
    /// there `If-Match` alone already refuses a stale push; the claim is an extra guard.
    fn needs_rev_marker(&self) -> bool {
        true
    }
}

impl WebDav {
    fn put_headers(pre: &crate::remote::Precondition) -> Vec<(&'static str, String)> {
        match pre {
            crate::remote::Precondition::Any => vec![],
            crate::remote::Precondition::Match(etag) => vec![("If-Match", etag.clone())],
            crate::remote::Precondition::Absent => vec![("If-None-Match", "*".to_string())],
        }
    }

    /// The etag of a PUT that succeeded: its `ETag` header, else read back from the folder.
    fn put_etag(&self, path: &str, response: crate::http::Response) -> Result<String> {
        if let Some(etag) = response.header_value("ETag") {
            return Ok(etag.to_string());
        }
        // Some WebDAV servers omit ETag from a successful PUT response. Read the properties
        // back from the containing collection to obtain the canonical ETag.
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        let name = path.rsplit('/').next().unwrap_or(path);
        crate::remote::Remote::list(self, parent)?
            .into_iter()
            .find(|entry| !entry.is_dir && entry.name == name)
            .and_then(|entry| entry.etag)
            .ok_or_else(|| Error::Server(format!("PUT {path}: no ETag after PROPFIND")))
    }
}

/// A strong entity tag as the server sent it (`"abc"`), or `None` for a missing, empty or weak
/// (`W/"abc"`) one. A weak tag may stay the same across byte-different versions, so it is never
/// an identity: no `If-Match`, and the download leans on the manifest's size (the
/// `Content-Range` total) and the final SHA-256 alone.
pub fn strong_etag(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    (value.len() >= 2 && value.starts_with('"') && value.ends_with('"')).then(|| value.to_string())
}

impl WebDav {
    /// A game-file GET: `Accept-Encoding: identity`, the answer bounded to `max` bytes, with
    /// `extra` headers. 401/403 is `AuthFailed`, 404 is `NotFound(path)`, 412 is
    /// `RemoteRevised`, 429 and 5xx are `RateLimited("webdav <status>")` when a `Retry-After`
    /// parses, else `Server("webdav <status>")` (retryable), and a body past `max` is
    /// `over_bound`'s `RangeUnsupported`. Any other status is returned for the caller to
    /// judge. No response text reaches an error.
    fn game_get(
        &self,
        path: &str,
        extra: &[(&str, String)],
        max: usize,
    ) -> Result<crate::http::Response> {
        let mut request = crate::http::Request::new("GET", &self.url(path))
            .header("Authorization", &self.auth)
            .header("Accept-Encoding", "identity")
            .max_response_bytes(max);
        for (name, value) in extra {
            request = request.header(name, value);
        }
        let response = self
            .transport
            .send(&request)
            .map_err(|error| crate::gamefiles::over_bound(error, path))?;
        match response.status {
            401 | 403 => Err(Error::AuthFailed),
            404 => Err(Error::NotFound(path.to_string())),
            412 => Err(Error::RemoteRevised(format!(
                "{path} has another ETag on the server now"
            ))),
            status @ (429 | 500..=599) => {
                let message = format!("webdav {status}");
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
}

/// Game files from the account's WebDAV files root (docs/assets.md): a plain GET for the
/// manifest and `GET` with `Range: bytes=start-end` for payload chunks. The identity of a file
/// is its strong `ETag`; a resumed or later chunk sends it as `If-Match`, so the server answers
/// 412 (`remote_changed`, retryable from the start of that file) rather than another version's
/// bytes. A 200 to a range, a 416, a multipart or encoded answer, or a body longer than asked
/// is judged by `engine::validate` (or refused by the response bound) as `range_unsupported`;
/// an unbounded body is never read.
impl crate::gamefiles::GameSource for WebDav {
    fn service(&self) -> &'static str {
        "nextcloud"
    }

    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        crate::gamefiles::check_file_path(path)?;
        let max = max.min(crate::gamefiles::MANIFEST_MAX_BYTES);
        let response = self
            .game_get(path, &[], max)
            .map_err(|error| crate::gamefiles::over_manifest_bound(error, path, max))?;
        match response.status {
            200 => Ok(response.body),
            status => Err(Error::Server(format!("webdav {status} for {path}"))),
        }
    }

    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<crate::gamefiles::RangeAnswer> {
        self.fetch_matching(path, start, len, None)
    }

    fn fetch_matching(
        &self,
        path: &str,
        start: u64,
        len: u64,
        expected: Option<&str>,
    ) -> Result<crate::gamefiles::RangeAnswer> {
        crate::gamefiles::check_file_path(path)?;
        let end = crate::gamefiles::range_end(start, len)?;
        let mut extra = vec![("Range", format!("bytes={start}-{end}"))];
        // Only a strong tag binds the bytes; a weak one is never sent or kept.
        if let Some(tag) = strong_etag(expected) {
            extra.push(("If-Match", tag));
        }
        let response = self.game_get(path, &extra, crate::gamefiles::range_response_bound(len))?;
        match response.status {
            200 | 206 | 416 => {}
            status => return Err(Error::Server(format!("webdav {status} for {path}"))),
        }
        let header = |name: &str| response.header_value(name).map(str::to_string);
        Ok(crate::gamefiles::RangeAnswer {
            status: response.status,
            content_range: header("Content-Range"),
            content_encoding: header("Content-Encoding"),
            content_type: header("Content-Type"),
            identity: strong_etag(response.header_value("ETag")),
            body: response.body,
        })
    }
}

#[cfg(test)]
mod wipe_tests {
    use super::*;

    struct NoopTransport;
    impl crate::http::Transport for NoopTransport {
        fn send(&self, _: &crate::http::Request) -> Result<crate::http::Response> {
            unreachable!("wipe test does not send requests")
        }
    }

    fn assert_wipes_on_drop<T: zeroize::ZeroizeOnDrop>(_: &T) {}

    #[test]
    fn webdav_auth_is_zeroizing_and_pre_sized() {
        let transport: std::sync::Arc<dyn crate::http::Transport> =
            std::sync::Arc::new(NoopTransport);
        for (user, password, want) in [
            ("alex", "s3cret", "Basic YWxleDpzM2NyZXQ="),
            ("u", "p", "Basic dTpw"),
            (
                "alice",
                "long-app-password-for-nextcloud-12345",
                "Basic YWxpY2U6bG9uZy1hcHAtcGFzc3dvcmQtZm9yLW5leHRjbG91ZC0xMjM0NQ==",
            ),
        ] {
            let dav = WebDav::new(
                "https://cloud.test/remote.php/dav/files/alex/",
                user,
                crate::creds::Secret::new(password),
                transport.clone(),
            );
            assert_wipes_on_drop(&dav.auth);
            assert_eq!(dav.auth.as_str(), want);
            assert_eq!(
                dav.auth.capacity(),
                dav.auth.len(),
                "Basic auth header must be pre-sized without reallocation"
            );
        }
    }
}
