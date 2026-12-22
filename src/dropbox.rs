//! Dropbox (HTTP API v2) as a `Remote`, inside the app's App folder only (SPEC.md M9, M10;
//! docs/adr/0002-storage-backends.md). Paths map one to one: `"a/b"` is `"/a/b"` in the App
//! folder and `""` is its root. A file's etag is its Dropbox `rev`.
//!
//! The overwrite guard that M9 needs is Dropbox's own: an upload with
//! `mode: {".tag": "update", "update": <rev>}` and `strict_conflict: true` succeeds only while
//! the file is still at that rev, and `mode: add` only while it does not exist.
//!
//! The request builders and answer parsers are pure; `Dropbox` sends them through a
//! `http::Transport` with a bearer token from `oauth::TokenSource`.
//!
//! Large files for the publisher (#328) go up through an upload session (`upload`):
//! `Dropbox::upload_large`, with Dropbox's `content_hash` and `Dropbox::matching_file`.

use crate::error::{Error, Result};
use crate::gamefiles::{
    over_bound, over_manifest_bound, range_end, range_response_bound, GameSource, RangeAnswer,
};
use crate::http::{Request, Response, Transport};
use crate::oauth::TokenSource;
use crate::remote::{Precondition, Remote, RemoteEntry};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "public-links")]
mod public;
mod upload;
#[cfg(feature = "public-links")]
pub use public::LinkSource;
pub use upload::{
    content_hash, ContentHasher, ReadSeek, UploadCursor, Uploaded, HASH_BLOCK, UPLOAD_CHUNK,
    UPLOAD_CHUNK_MAX,
};

/// The longest a single retry waits, whatever `Retry-After` says: a buggy or hostile
/// server cannot stall a sync for hours.
const MAX_RETRY_WAIT_SECS: u64 = 60;

/// RPC endpoints (`files/list_folder`, `files/create_folder_v2`, ...).
pub const API: &str = "https://api.dropboxapi.com/2";
/// Content endpoints (`files/upload`, `files/download`).
pub const CONTENT: &str = "https://content.dropboxapi.com/2";

/// A `Remote` path as a Dropbox path: `""` -> `""` (the App folder's root, as `list_folder`
/// wants it); `"a/b c"` -> `"/a/b c"`.
pub fn api_path(path: &str) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!("/{path}")
    }
}

/// A `Remote` path checked the way `Manifest::validate` checks a pattern, before any request
/// is sent: no `\`, and no empty, `.` or `..` segment (so no leading or trailing `/`). `""`, the
/// App folder's root, is allowed. Anything else is `Error::NotFound(path)`.
fn checked(path: &str) -> Result<()> {
    if path.is_empty() {
        return Ok(());
    }
    if path.contains('\\')
        || path
            .split('/')
            .any(|segment| matches!(segment, "" | "." | ".."))
    {
        return Err(Error::NotFound(path.into()));
    }
    Ok(())
}

/// `value` as compact JSON safe for an HTTP header (`Dropbox-API-Arg`): every character
/// from U+007F up written as `\uXXXX` (lowercase hex; two escapes, a UTF-16 pair, above U+FFFF),
/// so the header is ASCII and parses back to the same value.
pub fn header_json(value: &serde_json::Value) -> String {
    let text = value.to_string();
    let mut out = String::with_capacity(text.len());
    let mut units = [0u16; 2];
    for ch in text.chars() {
        if ch.is_ascii() && ch != '\u{7f}' {
            out.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// The `Dropbox-API-Arg` of an upload, through `header_json`:
/// `{"path": api_path(path), "mode": M, "autorename": false, "mute": true,
/// "strict_conflict": true}` where `M` is `"overwrite"` for `Precondition::Any`, `"add"` for
/// `Absent`, `{".tag": "update", "update": <rev>}` for `Match(rev)`.
pub fn upload_arg(path: &str, pre: &Precondition) -> String {
    let mode = match pre {
        Precondition::Any => serde_json::json!("overwrite"),
        Precondition::Absent => serde_json::json!("add"),
        Precondition::Match(rev) => serde_json::json!({".tag": "update", "update": rev}),
    };
    let value = serde_json::json!({
        "path": api_path(path),
        "mode": mode,
        "autorename": false,
        "mute": true,
        "strict_conflict": true,
    });
    header_json(&value)
}

/// Which `Remote` call an answer belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    List,
    Get,
    Put,
    Mkcol,
    Copy,
    Move,
    Delete,
    /// A ranged download (`GameSource::fetch`): 206 is success, and 200 and 416 are handed to
    /// the caller, which judges the range.
    Range,
    /// An upload session call (`upload_session/start`, `append_v2`, `finish`): a 409 is handed
    /// to the caller, which reads its offset, lost-session or conflict error.
    Session,
}

/// What a backend does with an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Use the answer.
    Ok,
    /// Get a new access token (`TokenSource::invalidate`) and send once more.
    Refresh,
    /// Wait (the `Retry-After` header, else 1 s, 2 s, 4 s; never over 60 s) and send again, at most 3 times;
    /// then `Error::Server`.
    Retry,
    Err(Error),
}

/// Sort a Dropbox answer by its status and, for 409, its `error_summary` (a `/`-separated
/// tag path such as `"path/not_found/.."`). `path` is the `Remote` path of the call (`from`
/// for Copy and Move).
///
/// | status | summary starts with | op | outcome |
/// |---|---|---|---|
/// | 200 | | any | Ok |
/// | 206, 416 | | Range | Ok (the caller judges the range) |
/// | 409 | | Session | Ok (the caller reads the error) |
/// | 401 | | any | Refresh |
/// | 429, 500-599 | | any | Retry |
/// | 409 | `path/conflict/folder` | Mkcol | Ok (already a folder) |
/// | 409 | `path/conflict` | Put | Err(Changed) |
/// | 409 | `path/conflict` | Mkcol | Err(Server("a file is there: <path>")) |
/// | 409 | `to/conflict` | Copy, Move | Err(Server("exists: <summary>")) |
/// | 409 | `path/not_found`, `path_lookup/not_found`, `from_lookup/not_found` | any | Err(NotFound(path)) |
/// | 409 | `path/not_file`, `path/not_folder` | Get, List | Err(NotFound(path)) |
/// | 409 | any tag is `insufficient_space` | Put, Mkcol, Copy, Move | Err(AccountFull("Dropbox")) |
/// | other | | any | Err(Server("dropbox <status>: <summary or body>")) |
///
/// Rows are checked top to bottom; the first that fits wins. A body that is not JSON counts
/// as an empty summary.
pub fn classify(op: Op, status: u16, body: &str, path: &str) -> Outcome {
    let summary = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error_summary")
                .and_then(|s| s.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    match status {
        200 => return Outcome::Ok,
        206 | 416 if op == Op::Range => return Outcome::Ok,
        409 if op == Op::Session => return Outcome::Ok,
        401 => return Outcome::Refresh,
        429 | 500..=599 => return Outcome::Retry,
        409 => {}
        _ => {}
    }
    if status == 409 {
        if summary.starts_with("path/conflict/folder") && op == Op::Mkcol {
            return Outcome::Ok;
        }
        if summary.starts_with("path/conflict") && op == Op::Put {
            return Outcome::Err(Error::Changed);
        }
        if summary.starts_with("path/conflict") && op == Op::Mkcol {
            return Outcome::Err(Error::Server(format!("a file is there: {path}")));
        }
        if summary.starts_with("to/conflict") && matches!(op, Op::Copy | Op::Move) {
            return Outcome::Err(Error::Server(format!("exists: {summary}")));
        }
        if summary.starts_with("path/not_found")
            || summary.starts_with("path_lookup/not_found")
            || summary.starts_with("from_lookup/not_found")
        {
            return Outcome::Err(Error::NotFound(path.into()));
        }
        if matches!(op, Op::Get | Op::List)
            && (summary.starts_with("path/not_file") || summary.starts_with("path/not_folder"))
        {
            return Outcome::Err(Error::NotFound(path.into()));
        }
        // The account is full (`path/insufficient_space/..`, `to/insufficient_space/..`): say
        // so, instead of a bare status nobody can act on.
        if matches!(op, Op::Put | Op::Mkcol | Op::Copy | Op::Move)
            && summary.split('/').any(|tag| tag == "insufficient_space")
        {
            return Outcome::Err(Error::AccountFull("Dropbox".into()));
        }
    }
    let what = if summary.is_empty() { body } else { &summary };
    Outcome::Err(Error::Server(format!("dropbox {status}: {what}")))
}

/// One page of `files/list_folder` (or `/continue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListPage {
    /// `"file"` entries (size, etag = rev) and `"folder"` entries (size 0, etag `None`);
    /// `"deleted"` entries left out. Sorted by name.
    pub entries: Vec<RemoteEntry>,
    pub cursor: String,
    pub has_more: bool,
}

/// Parse a `list_folder` answer. Not JSON, or an entry without `.tag`/`name`, is
/// `Error::Server("dropbox: bad list answer")`.
pub fn parse_list(body: &str) -> Result<ListPage> {
    let bad = || Error::Server("dropbox: bad list answer".into());
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| bad())?;
    let object = value.as_object().ok_or_else(bad)?;
    let entries = object
        .get("entries")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(bad)?;
    let mut parsed = Vec::new();
    for entry in entries {
        let entry = entry.as_object().ok_or_else(bad)?;
        let tag = entry
            .get(".tag")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(bad)?;
        let name = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(bad)?;
        match tag {
            "file" => parsed.push(RemoteEntry {
                name: name.into(),
                is_dir: false,
                size: entry
                    .get("size")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                etag: entry
                    .get("rev")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            }),
            "folder" => parsed.push(RemoteEntry {
                name: name.into(),
                is_dir: true,
                size: 0,
                etag: None,
            }),
            _ => {}
        }
    }
    parsed.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(ListPage {
        entries: parsed,
        cursor: object
            .get("cursor")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .into(),
        has_more: object
            .get("has_more")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    })
}

/// The `rev` of a file metadata answer (an upload's reply, or the `Dropbox-API-Result` header
/// of a download). Missing, or not JSON, is `Error::Server("dropbox: no rev in the answer")`.
pub fn parse_rev(body: &str) -> Result<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("rev")?.as_str().map(str::to_string))
        .ok_or_else(|| Error::Server("dropbox: no rev in the answer".into()))
}

/// The real Dropbox, one App folder. Dropbox creates missing parent folders on its own, so
/// `put`, `mkcol`, `copy` and `move_to` check the parent first, keeping the `Remote`
/// contract's `NotFound(parent)`. Never logs a token.
pub struct Dropbox {
    tokens: TokenSource,
    transport: Arc<dyn Transport>,
    sleep: Box<dyn Fn(Duration)>,
    /// `Remote::put_file` sends a file larger than this through an upload session.
    stream_threshold: u64,
    /// The bytes per upload session request of `Remote::put_file`.
    upload_chunk: usize,
}

/// The chunk of a save-sync upload session (`Remote::put_file`): two hash blocks, so memory
/// stays small while Dropbox's advice (a multiple of `HASH_BLOCK`) holds.
pub const SYNC_UPLOAD_CHUNK: usize = 2 * HASH_BLOCK;

impl Dropbox {
    pub fn new(tokens: TokenSource, transport: Arc<dyn Transport>) -> Dropbox {
        Self::with_sleep(tokens, transport, std::thread::sleep)
    }

    /// Inject the retry wait, so fake-backed tests never need to sleep.
    pub fn with_sleep(
        tokens: TokenSource,
        transport: Arc<dyn Transport>,
        sleep: impl Fn(Duration) + 'static,
    ) -> Dropbox {
        Dropbox {
            tokens,
            transport,
            sleep: Box::new(sleep),
            stream_threshold: crate::remote::STREAM_THRESHOLD,
            upload_chunk: SYNC_UPLOAD_CHUNK,
        }
    }

    /// `Remote::put_file` sends a file over `threshold` bytes through an upload session in
    /// `chunk`-byte requests (clamped to 1 to `UPLOAD_CHUNK_MAX`); tests pass a few bytes.
    pub fn with_streaming(mut self, threshold: u64, chunk: usize) -> Dropbox {
        self.stream_threshold = threshold;
        self.upload_chunk = chunk.clamp(1, UPLOAD_CHUNK_MAX);
        self
    }

    fn send(&self, request: Request, op: Op, path: &str) -> Result<Response> {
        self.send_with(request, op, path, 3)
    }

    /// `send` with `max_retries` waits on 429/5xx inside the call. The game-file reads pass 0:
    /// the engine owns their retry budget and waits in stop-aware slices, so a cancel is never
    /// stuck behind this loop's sleeps and the budgets do not multiply.
    fn send_with(
        &self,
        request: Request,
        op: Op,
        path: &str,
        max_retries: u32,
    ) -> Result<Response> {
        self.exchange(request, op, path, max_retries, None)
    }

    /// `send_with`; with a `sink`, a success answer's body is streamed into it (at most its
    /// `u64` bytes) through `Transport::send_to`. A request with no bound of its own gets
    /// `http::MAX_ANSWER_BYTES` (K5); an answer past its bound is `Error::TooLarge`.
    fn exchange(
        &self,
        request: Request,
        op: Op,
        path: &str,
        max_retries: u32,
        mut sink: Option<(&mut dyn std::io::Write, u64)>,
    ) -> Result<Response> {
        let request = crate::http::bounded(request);
        let limit = request.max_response_bytes.unwrap_or(0) as u64;
        let mut refreshed = false;
        let mut retries = 0;
        loop {
            let token = self.tokens.bearer()?;
            // `bearer` pre-sizes the header and the `Request` wipes it when dropped (K8).
            let outgoing = request.clone().bearer(token.expose());
            drop(token);
            let sent = match sink.as_mut() {
                Some((out, max)) => self.transport.send_to(&outgoing, &mut **out, *max),
                None => self.transport.send(&outgoing),
            };
            drop(outgoing);
            let response = sent.map_err(|error| {
                let limit = sink.as_ref().map_or(limit, |(_, max)| *max);
                crate::http::too_large(error, &format!("the dropbox answer for {path}"), limit)
            })?;
            // The body is read for an error summary only on an error status: a successful range
            // answer is up to 32 MiB of payload, never copied into a String.
            let outcome = if matches!(response.status, 200 | 206) {
                classify(op, response.status, "", path)
            } else {
                classify(op, response.status, &response.text(), path)
            };
            match outcome {
                Outcome::Ok => return Ok(response),
                Outcome::Refresh if !refreshed => {
                    self.tokens.invalidate();
                    refreshed = true;
                }
                Outcome::Refresh => return Err(Error::ReauthNeeded("Dropbox".into())),
                Outcome::Retry if retries < max_retries => {
                    let seconds = response
                        .header_value("Retry-After")
                        .and_then(|value| {
                            crate::http::retry_after_seconds(value, crate::stamp::now())
                        })
                        .unwrap_or(1 << retries)
                        .min(MAX_RETRY_WAIT_SECS);
                    (self.sleep)(Duration::from_secs(seconds));
                    retries += 1;
                }
                // Out of waits: the caller (the engine) owns the rest of the retrying, and
                // is told how long the service asked it to wait. Never echo service-controlled
                // text, which may contain a token.
                Outcome::Retry => {
                    let message = format!("dropbox {}", response.status);
                    return Err(
                        match response.header_value("Retry-After").and_then(|value| {
                            crate::http::retry_after_seconds(value, crate::stamp::now())
                        }) {
                            Some(seconds) => Error::RateLimited {
                                message,
                                retry_after_secs: Some(seconds),
                            },
                            None => Error::Server(message),
                        },
                    );
                }
                Outcome::Err(Error::Server(_)) => {
                    return Err(Error::Server(format!("dropbox {}", response.status)));
                }
                Outcome::Err(error) => return Err(error),
            }
        }
    }

    fn rpc(&self, endpoint: &str, body: Value, op: Op, path: &str) -> Result<Response> {
        self.send(
            Request::new("POST", &format!("{API}/{endpoint}"))
                .header("Content-Type", "application/json")
                .body(body.to_string().into_bytes()),
            op,
            path,
        )
    }

    fn parent(&self, path: &str) -> Result<()> {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        if parent.is_empty() {
            return Ok(());
        }
        // Resolve once per operation: a folder cached across calls could have been deleted
        // by another machine, letting Dropbox silently recreate it during an upload.
        let response = self.rpc(
            "files/get_metadata",
            json!({"path": api_path(parent)}),
            Op::List,
            parent,
        )?;
        let metadata: Value = serde_json::from_slice(&response.body)
            .map_err(|_| Error::Server("dropbox: bad metadata answer".into()))?;
        if metadata[".tag"] == "folder" {
            Ok(())
        } else {
            Err(Error::NotFound(parent.into()))
        }
    }

    fn relocate(&self, from: &str, to: &str, op: Op) -> Result<()> {
        checked(from)?;
        checked(to)?;
        self.parent(to)?;
        let endpoint = if op == Op::Copy {
            "files/copy_v2"
        } else {
            "files/move_v2"
        };
        self.rpc(
            endpoint,
            json!({"from_path": api_path(from), "to_path": api_path(to), "autorename": false}),
            op,
            from,
        )?;
        Ok(())
    }

    /// The signed-in account's e-mail address (`users/get_current_account`).
    pub fn account_email(&self) -> Result<String> {
        let response = self.rpc("users/get_current_account", Value::Null, Op::Get, "")?;
        serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|v| v["email"].as_str().map(str::to_string))
            .ok_or_else(|| Error::Server("dropbox: no email in the answer".into()))
    }
}

/// The longest body `GameSource::read_bounded` accepts for a manifest (docs/assets.md).
const MAX_SMALL_FILE: usize = crate::gamefiles::MANIFEST_MAX_BYTES;

impl GameSource for Dropbox {
    fn service(&self) -> &'static str {
        "dropbox"
    }

    fn content_host(&self) -> Option<&'static str> {
        Some("content.dropboxapi.com")
    }

    /// `users/get_current_account` on the API host, once, with no retry or wait. Any HTTP
    /// answer counts (a 5xx or 429 means the host is up); a dropped connection or a sign-in
    /// problem found before any request does not.
    fn api_reachable(&self) -> bool {
        let answer = self.send_with(
            Request::new("POST", &format!("{API}/users/get_current_account"))
                .header("Content-Type", "application/json")
                .body(Value::Null.to_string().into_bytes()),
            Op::Get,
            "",
            0,
        );
        matches!(
            answer,
            Ok(_) | Err(Error::Server(_)) | Err(Error::RateLimited { .. })
        )
    }

    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        checked(path)?;
        let response = self.send_with(
            Request::new("POST", &format!("{CONTENT}/files/download"))
                .header("Content-Type", "application/octet-stream")
                .header("Accept-Encoding", "identity")
                .header(
                    "Dropbox-API-Arg",
                    &header_json(&json!({"path": api_path(path)})),
                )
                .max_response_bytes(max.min(MAX_SMALL_FILE)),
            Op::Get,
            path,
            0,
        );
        response
            .map(|response| response.body)
            .map_err(|error| over_manifest_bound(error, path, MAX_SMALL_FILE))
    }

    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<RangeAnswer> {
        checked(path)?;
        let end = range_end(start, len)?;
        let response = self.send_with(
            Request::new("POST", &format!("{CONTENT}/files/download"))
                .header("Content-Type", "application/octet-stream")
                .header("Accept-Encoding", "identity")
                .header("Range", &format!("bytes={start}-{end}"))
                .header(
                    "Dropbox-API-Arg",
                    &header_json(&json!({"path": api_path(path)})),
                )
                .max_response_bytes(range_response_bound(len)),
            Op::Range,
            path,
            0,
        );
        let response = response.map_err(|error| over_bound(error, path))?;
        let header = |name: &str| response.header_value(name).map(str::to_string);
        // A 206 is bound to the file version by its `rev`: without a valid one the engine
        // could not tell a replaced file from this one, so it is an error, never `None`.
        let identity = response
            .header_value("Dropbox-API-Result")
            .and_then(|result| parse_rev(result).ok());
        if response.status == 206 && identity.is_none() {
            return Err(Error::Server(
                "dropbox: a ranged answer without a valid rev in Dropbox-API-Result".into(),
            ));
        }
        Ok(RangeAnswer {
            status: response.status,
            content_range: header("Content-Range"),
            content_encoding: header("Content-Encoding"),
            content_type: header("Content-Type"),
            identity,
            body: response.body,
        })
    }
}

impl Remote for Dropbox {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        checked(dir)?;
        let mut response = self.rpc(
            "files/list_folder",
            json!({"path": api_path(dir)}),
            Op::List,
            dir,
        )?;
        let mut entries = Vec::new();
        loop {
            let page = parse_list(&response.text())?;
            entries.extend(page.entries);
            if !page.has_more {
                break;
            }
            if page.cursor.is_empty() {
                return Err(Error::Server("dropbox: missing cursor".into()));
            }
            response = self.rpc(
                "files/list_folder/continue",
                json!({"cursor": page.cursor}),
                Op::List,
                dir,
            )?;
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        checked(path)?;
        let response = self.send(
            Request::new("POST", &format!("{CONTENT}/files/download"))
                .header(
                    "Dropbox-API-Arg",
                    &header_json(&json!({"path": api_path(path)})),
                )
                .max_response_bytes(crate::remote::MAX_GET_BYTES),
            Op::Get,
            path,
        )?;
        let rev = parse_rev(response.header_value("Dropbox-API-Result").unwrap_or(""))?;
        Ok((response.body, rev))
    }
    fn get_to(&self, path: &str, out: &mut dyn std::io::Write, max: u64) -> Result<String> {
        checked(path)?;
        let response = self.exchange(
            Request::new("POST", &format!("{CONTENT}/files/download"))
                .header(
                    "Dropbox-API-Arg",
                    &header_json(&json!({"path": api_path(path)})),
                )
                .max_response_bytes(crate::http::ERROR_BODY_BYTES),
            Op::Get,
            path,
            3,
            Some((out, max)),
        )?;
        parse_rev(response.header_value("Dropbox-API-Result").unwrap_or(""))
    }
    fn put_file(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        len: u64,
        pre: &Precondition,
    ) -> Result<String> {
        if len <= self.stream_threshold {
            let bytes = crate::remote::read_whole(source, len)?;
            return self.put(path, &bytes, pre);
        }
        checked(path)?;
        if path.is_empty() {
            return Err(Error::Server("cannot write the files root".into()));
        }
        // Dropbox makes missing parents on its own; the `Remote` contract wants NotFound.
        self.parent(path)?;
        let uploaded =
            self.upload_large(path, source, pre, self.upload_chunk, None, &mut |_| {})?;
        if uploaded.size != len {
            return Err(Error::Io(format!(
                "{path} changed size while it was uploaded"
            )));
        }
        Ok(uploaded.rev)
    }
    fn publish_file(&self, path: &str, source: &mut dyn ReadSeek, len: u64) -> Result<String> {
        checked(path)?;
        self.parent(path)?;
        let uploaded = self.upload_large(
            path,
            source,
            &Precondition::Any,
            self.upload_chunk,
            None,
            &mut |_| {},
        )?;
        if uploaded.size != len {
            return Err(Error::Io(format!(
                "{path} changed size while it was uploaded"
            )));
        }
        Ok(uploaded.rev)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        checked(path)?;
        if path.is_empty() {
            return Err(Error::Server("cannot write the files root".into()));
        }
        self.parent(path)?;
        let response = self.send(
            Request::new("POST", &format!("{CONTENT}/files/upload"))
                .header("Content-Type", "application/octet-stream")
                .header("Dropbox-API-Arg", &upload_arg(path, pre))
                .body(bytes.to_vec()),
            Op::Put,
            path,
        );
        match response {
            Err(Error::NotFound(_)) if matches!(pre, Precondition::Match(_)) => Err(Error::Changed),
            Err(Error::Changed) if matches!(pre, Precondition::Any) => {
                Err(Error::Server("dropbox: a folder is there".into()))
            }
            // A retry after a 5xx finds the write it already made: the same bytes at the
            // revision that write produced. That is our write, not a conflict.
            Err(Error::Changed) if matches!(pre, Precondition::Match(_) | Precondition::Absent) => {
                match self.get(path) {
                    Ok((current, rev)) if current == bytes => Ok(rev),
                    _ => Err(Error::Changed),
                }
            }
            other => parse_rev(&other?.text()),
        }
    }
    fn mkcol(&self, dir: &str) -> Result<()> {
        checked(dir)?;
        self.parent(dir)?;
        self.rpc(
            "files/create_folder_v2",
            json!({"path": api_path(dir), "autorename": false}),
            Op::Mkcol,
            dir,
        )?;
        Ok(())
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.relocate(from, to, Op::Copy)
    }
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.relocate(from, to, Op::Move)
    }
    fn delete(&self, path: &str) -> Result<()> {
        checked(path)?;
        self.rpc(
            "files/delete_v2",
            json!({"path": api_path(path)}),
            Op::Delete,
            path,
        )?;
        Ok(())
    }
}
