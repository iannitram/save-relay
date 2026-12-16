//! Large uploads to Dropbox for the publisher (#328, #349): Dropbox's `content_hash`, a check
//! that a path already holds a file with that hash, and an upload session
//! (`files/upload_session/start`, `append_v2`, `finish`) in bounded chunks, so a multi-GB file
//! never sits in memory and never meets `files/upload`'s 150 MB cap.
//!
//! Ported from ACNH-Universal's Linux cloud upload (`crates/core/src/relay/cloud_stream.rs`,
//! <https://github.com/iannitram/ACNH-Universal/commit/398266b50832eeed077a14756e1aa2743080a176>,
//! MIT), made generic over `http::Transport` and `oauth::TokenSource`. Beyond that source:
//! an empty file hashes as Dropbox's reference hasher does, a retried append that had already
//! landed (`incorrect_offset`) moves on from the server's offset, a session can be resumed from
//! a saved cursor, and the committed file is checked against the size and hash of the bytes
//! that were read.

use super::{api_path, checked, header_json, Dropbox, Op, CONTENT};
use crate::error::{Error, Result};
use crate::http::Request;
use crate::remote::Precondition;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, SeekFrom};

/// Dropbox hashes a file in blocks of this many bytes.
pub const HASH_BLOCK: usize = 4 * 1024 * 1024;
/// The most one session request may carry (Dropbox's limit per call).
pub const UPLOAD_CHUNK_MAX: usize = 150 * 1024 * 1024;
/// A good chunk for `Dropbox::upload_large`: a multiple of `HASH_BLOCK`, as Dropbox advises.
pub const UPLOAD_CHUNK: usize = 8 * HASH_BLOCK;
/// How many times one upload may start a new session after the old one was lost.
const MAX_RESTARTS: u32 = 2;

/// Dropbox's content hash, streaming: the SHA-256 of the concatenated SHA-256 digests of each
/// `HASH_BLOCK` of the file, as lowercase hex
/// (<https://www.dropbox.com/developers/reference/content-hash>). No bytes means no blocks, so
/// an empty file hashes to the SHA-256 of nothing.
#[derive(Clone, Default)]
pub struct ContentHasher {
    overall: Sha256,
    block: Sha256,
    in_block: usize,
    len: u64,
}

impl ContentHasher {
    pub fn new() -> ContentHasher {
        ContentHasher::default()
    }

    /// Add the next bytes of the file.
    pub fn update(&mut self, mut bytes: &[u8]) {
        self.len += bytes.len() as u64;
        while !bytes.is_empty() {
            let take = (HASH_BLOCK - self.in_block).min(bytes.len());
            self.block.update(&bytes[..take]);
            self.in_block += take;
            bytes = &bytes[take..];
            if self.in_block == HASH_BLOCK {
                let digest = std::mem::take(&mut self.block).finalize();
                self.overall.update(digest);
                self.in_block = 0;
            }
        }
    }

    /// How many bytes went in so far.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether no bytes went in yet.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The hash of everything added, as lowercase hex.
    pub fn finish(mut self) -> String {
        if self.in_block > 0 {
            let digest = self.block.finalize();
            self.overall.update(digest);
        }
        hex(&self.overall.finalize())
    }
}

/// The size and `content_hash` of everything `reader` holds, read to its end in 1 MiB steps.
pub fn content_hash(reader: &mut dyn Read) -> std::io::Result<(u64, String)> {
    let mut hasher = ContentHasher::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buffer[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok((hasher.len(), hasher.finish()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Where an upload session stands: the session and the offset Dropbox has confirmed. A caller
/// that keeps it (on disk, say) passes it back to `upload_large` to carry on after a crash.
/// Dropbox keeps an open session for about a week; a lost one starts over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadCursor {
    pub session_id: String,
    pub offset: u64,
}

/// A committed upload: the file's new `rev`, and the size and `content_hash` Dropbox reports,
/// which equal those of the bytes read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uploaded {
    pub rev: String,
    pub size: u64,
    pub content_hash: String,
}

/// What a session call's 409 says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionError {
    /// The session holds this many bytes, not the offset sent.
    IncorrectOffset(u64),
    /// The session is gone or closed (expired, finished, or never there).
    Lost,
    /// The commit target is taken (`path/conflict`): a file or folder is there, or the rev
    /// moved on.
    Conflict,
    /// The commit target is missing (`path/not_found`), e.g. `Precondition::Match` on a
    /// deleted or absent file.
    NotFound,
    /// The account is full (`path/insufficient_space`).
    InsufficientSpace,
    /// Anything else, by its summary.
    Other(String),
}

/// Sort a session call's 409 body. Dropbox nests the lookup error under `lookup_failed` for
/// `finish` (`lookup_failed/incorrect_offset/..`) and puts it at the top for `append_v2`
/// (`incorrect_offset/..`); the commit's own error is `path/...`.
fn session_error(body: &str) -> SessionError {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let summary = value["error_summary"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let error = &value["error"];
    let lookup = if error[".tag"] == "lookup_failed" {
        &error["lookup_failed"]
    } else {
        error
    };
    match lookup[".tag"].as_str() {
        Some("incorrect_offset") => match lookup["correct_offset"].as_u64() {
            Some(offset) => SessionError::IncorrectOffset(offset),
            None => SessionError::Other(summary),
        },
        Some("not_found" | "closed" | "not_closed" | "too_large") => SessionError::Lost,
        _ if summary.starts_with("path/conflict") => SessionError::Conflict,
        _ if summary.starts_with("path/not_found") => SessionError::NotFound,
        _ if summary.split('/').any(|tag| tag == "insufficient_space")
            || error["path"][".tag"] == "insufficient_space" =>
        {
            SessionError::InsufficientSpace
        }
        _ => SessionError::Other(summary),
    }
}

/// The `commit` of `upload_session/finish`, with the same mode rules as `upload_arg`.
fn commit_arg(path: &str, pre: &Precondition) -> Value {
    let mode = match pre {
        Precondition::Any => json!("overwrite"),
        Precondition::Absent => json!("add"),
        Precondition::Match(rev) => json!({".tag": "update", "update": rev}),
    };
    json!({
        "path": api_path(path),
        "mode": mode,
        "autorename": false,
        "mute": true,
        "strict_conflict": true,
    })
}

/// Fill `buffer` from `source`; fewer bytes than asked is `Error::Io`, since the size was
/// measured before the upload started.
fn read_chunk(source: &mut dyn Read, buffer: &mut [u8]) -> Result<()> {
    source.read_exact(buffer).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::Io("the file got shorter while it was uploaded".into())
        } else {
            error.into()
        }
    })
}

/// Hash `source` from byte 0 up to `offset` (the part a resumed session already holds).
fn hash_prefix(source: &mut dyn Read, offset: u64, hasher: &mut ContentHasher) -> Result<()> {
    let mut left = offset;
    let mut buffer = vec![0u8; 1024 * 1024];
    while left > 0 {
        let take = left.min(buffer.len() as u64) as usize;
        read_chunk(source, &mut buffer[..take])?;
        hasher.update(&buffer[..take]);
        left -= take as u64;
    }
    Ok(())
}

impl Dropbox {
    /// One session call: `endpoint` under `files/upload_session/`, with `arg` in
    /// `Dropbox-API-Arg` and `body` as the content. A 409 comes back as the answer, for
    /// `session_error`; everything else is sorted as `send` sorts it (refresh, retry, error).
    fn session_call(
        &self,
        endpoint: &str,
        arg: &Value,
        body: Vec<u8>,
        path: &str,
    ) -> Result<crate::http::Response> {
        self.send(
            Request::new(
                "POST",
                &format!("{CONTENT}/files/upload_session/{endpoint}"),
            )
            .header("Content-Type", "application/octet-stream")
            .header("Dropbox-API-Arg", &header_json(arg))
            .body(body),
            Op::Session,
            path,
        )
    }

    /// The `rev` of the file at `path` when it is `size` bytes with this `content_hash`
    /// (compared without regard to case); `None` when there is no file there, a folder, or a
    /// file with other bytes. Lets a publisher skip a file that is already up.
    pub fn matching_file(
        &self,
        path: &str,
        size: u64,
        content_hash: &str,
    ) -> Result<Option<String>> {
        checked(path)?;
        if path.is_empty() {
            return Ok(None);
        }
        let response = match self.rpc(
            "files/get_metadata",
            json!({"path": api_path(path)}),
            Op::Get,
            path,
        ) {
            Ok(response) => response,
            Err(Error::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata: Value = serde_json::from_slice(&response.body)
            .map_err(|_| Error::Server("dropbox: bad metadata answer".into()))?;
        let same = metadata[".tag"] == "file"
            && metadata["size"].as_u64() == Some(size)
            && metadata["content_hash"]
                .as_str()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(content_hash));
        Ok(if same {
            metadata["rev"].as_str().map(str::to_string)
        } else {
            None
        })
    }

    /// Upload everything `source` holds to `path` through an upload session, `chunk` bytes per
    /// request (1 to `UPLOAD_CHUNK_MAX`; `UPLOAD_CHUNK` is a good pick). The size is measured
    /// first by seeking to the end. `pre` guards the commit as it guards `Remote::put`
    /// (`overwrite`, `add`, `update` with `strict_conflict`); a taken target is
    /// `Error::Changed`. Dropbox makes missing parent folders, so none are checked here.
    ///
    /// After each confirmed request `progress` gets the cursor; passing a kept cursor as
    /// `resume` carries on from it (the bytes before it are read again to hash them, not sent).
    /// When Dropbox says the session holds a different offset (`incorrect_offset`: a retried
    /// request that had already landed), the upload moves on from Dropbox's offset when it lies
    /// within what was sent. On the first resumed request, a stale cursor is reconciled to
    /// any server-confirmed offset within the file; other inconsistent offsets start over.
    /// A lost session (expired, closed or unknown) also starts over, at most twice. A `finish`
    /// whose session is gone first checks whether the file it was committing is already there.
    ///
    /// The committed file must be the size and `content_hash` of the bytes read, else
    /// `Error::Server` names both: the file changed while it was read, or the service holds
    /// something else.
    pub fn upload_large(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        pre: &Precondition,
        chunk: usize,
        resume: Option<UploadCursor>,
        progress: &mut dyn FnMut(&UploadCursor),
    ) -> Result<Uploaded> {
        checked(path)?;
        if path.is_empty() {
            return Err(Error::Server("cannot write the files root".into()));
        }
        if chunk == 0 || chunk > UPLOAD_CHUNK_MAX {
            return Err(Error::Usage(format!(
                "the upload chunk must be 1 to {UPLOAD_CHUNK_MAX} bytes"
            )));
        }
        let size = source.seek(SeekFrom::End(0))?;
        let mut resume = resume.filter(|cursor| cursor.offset <= size);
        let mut restarts = 0;
        loop {
            match self.one_session(path, source, pre, chunk, size, resume.take(), progress)? {
                Some(uploaded) => return Ok(uploaded),
                None if restarts < MAX_RESTARTS => restarts += 1,
                None => {
                    return Err(Error::Server(
                        "dropbox: the upload session was lost again; try again later".into(),
                    ))
                }
            }
        }
    }

    /// One pass of `upload_large`: `None` when the session was lost and a new one must start
    /// from byte 0.
    #[allow(clippy::too_many_arguments)]
    fn one_session(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        pre: &Precondition,
        chunk: usize,
        size: u64,
        resume: Option<UploadCursor>,
        progress: &mut dyn FnMut(&UploadCursor),
    ) -> Result<Option<Uploaded>> {
        let mut hasher = ContentHasher::new();
        let mut reconcile = resume.is_some();
        source.seek(SeekFrom::Start(0))?;
        let mut session = match resume {
            Some(cursor) => {
                hash_prefix(source, cursor.offset, &mut hasher)?;
                Some(cursor)
            }
            None => None,
        };
        let mut buffer = Vec::new();
        let mut buf_start = session.as_ref().map_or(0, |cursor| cursor.offset);
        loop {
            let offset = session.as_ref().map_or(0, |cursor| cursor.offset);
            let take = (size - offset).min(chunk as u64) as usize;
            // `finish` carries no bytes: every byte is appended first, so a lost `finish`
            // answer never leaves a chunk whose fate is unknown. Retain any unacknowledged
            // tail in `buffer` across `IncorrectOffset` so `source` is never sought backward.
            if take > 0 || session.is_none() {
                if offset >= buf_start && offset <= buf_start + buffer.len() as u64 {
                    buffer.drain(..(offset - buf_start) as usize);
                    buf_start = offset;
                } else {
                    buffer.clear();
                    buf_start = offset;
                }
                if buffer.len() < take {
                    let have = buffer.len();
                    let read_at = buf_start + have as u64;
                    buffer.resize(take, 0);
                    source.seek(SeekFrom::Start(read_at))?;
                    read_chunk(source, &mut buffer[have..])?;
                }
            }
            let (endpoint, arg, body) = match &session {
                None => ("start", json!({"close": false}), buffer.clone()),
                Some(cursor) if take > 0 => (
                    "append_v2",
                    json!({"cursor": {"session_id": cursor.session_id, "offset": offset}, "close": false}),
                    buffer.clone(),
                ),
                Some(cursor) => (
                    "finish",
                    json!({
                        "cursor": {"session_id": cursor.session_id, "offset": offset},
                        "commit": commit_arg(path, pre),
                    }),
                    Vec::new(),
                ),
            };
            let response = self.session_call(endpoint, &arg, body, path)?;
            if response.status == 409 {
                match session_error(&response.text()) {
                    // Some of what was sent landed (a retry of a request that had gone
                    // through): hash that much and carry on from the server's offset. A
                    // saved cursor can also need reconciliation outside the current chunk.
                    SessionError::IncorrectOffset(server) if session.is_some() => {
                        let landed = server.saturating_sub(offset);
                        if landed == 0 || landed > take as u64 {
                            if reconcile && server != offset && server <= size {
                                // The saved cursor may lag an accepted request, or lead the
                                // server. Rehash its confirmed prefix without starting over.
                                hasher = ContentHasher::new();
                                source.seek(SeekFrom::Start(0))?;
                                hash_prefix(source, server, &mut hasher)?;
                                buffer.clear();
                                buf_start = server;
                                if let Some(cursor) = session.as_mut() {
                                    cursor.offset = server;
                                    progress(cursor);
                                }
                                reconcile = false;
                                continue;
                            }
                            return Ok(None);
                        }
                        hasher.update(&buffer[..landed as usize]);
                        if let Some(cursor) = session.as_mut() {
                            cursor.offset = server;
                            progress(cursor);
                        }
                        reconcile = false;
                        continue;
                    }
                    SessionError::IncorrectOffset(_) => {
                        return Err(Error::Server(
                            "dropbox: an offset error to a session start".into(),
                        ))
                    }
                    SessionError::Lost => {
                        // A `finish` retried after it had committed finds its session gone.
                        if endpoint == "finish" {
                            let hash = hasher.clone().finish();
                            if let Some(rev) = self.matching_file(path, size, &hash)? {
                                return Ok(Some(Uploaded {
                                    rev,
                                    size,
                                    content_hash: hash,
                                }));
                            }
                        }
                        return Ok(None);
                    }
                    SessionError::Conflict => {
                        // A retried `finish` that had already committed meets its own file.
                        if !matches!(pre, Precondition::Any) {
                            let hash = hasher.clone().finish();
                            if let Some(rev) = self.matching_file(path, size, &hash)? {
                                return Ok(Some(Uploaded {
                                    rev,
                                    size,
                                    content_hash: hash,
                                }));
                            }
                            return Err(Error::Changed);
                        }
                        return Err(Error::Server("dropbox: a folder is there".into()));
                    }
                    SessionError::NotFound if matches!(pre, Precondition::Match(_)) => {
                        return Err(Error::Changed);
                    }
                    SessionError::NotFound => return Err(Error::NotFound(path.into())),
                    SessionError::InsufficientSpace => {
                        return Err(Error::AccountFull("Dropbox".into()))
                    }
                    // Never echo service-controlled text (such as `error_summary`), which may
                    // contain a token.
                    SessionError::Other(_) => return Err(Error::Server("dropbox 409".into())),
                }
            }
            reconcile = false;
            match endpoint {
                "start" => {
                    let id = serde_json::from_slice::<Value>(&response.body)
                        .ok()
                        .and_then(|value| value["session_id"].as_str().map(str::to_string))
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            Error::Server("dropbox: no session id in the answer".into())
                        })?;
                    hasher.update(&buffer);
                    let cursor = UploadCursor {
                        session_id: id,
                        offset: take as u64,
                    };
                    progress(&cursor);
                    session = Some(cursor);
                }
                "append_v2" => {
                    hasher.update(&buffer);
                    if let Some(cursor) = session.as_mut() {
                        cursor.offset += take as u64;
                        progress(cursor);
                    }
                }
                _ => {
                    let metadata: Value = serde_json::from_slice(&response.body)
                        .map_err(|_| Error::Server("dropbox: bad metadata answer".into()))?;
                    let hash = hasher.finish();
                    let got_size = metadata["size"].as_u64();
                    let got_hash = metadata["content_hash"].as_str().unwrap_or_default();
                    if got_size != Some(size) || !got_hash.eq_ignore_ascii_case(&hash) {
                        let got_hash_label = if got_hash.len() == 64
                            && got_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                        {
                            got_hash
                        } else if got_hash.is_empty() {
                            "missing"
                        } else {
                            "invalid"
                        };
                        return Err(Error::Server(format!(
                            "dropbox: the uploaded file is {} bytes with content hash {got_hash_label}, but {size} bytes with {hash} were read",
                            got_size.map_or("an unknown number of".into(), |n| n.to_string()),
                        )));
                    }
                    let rev = metadata["rev"]
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| Error::Server("dropbox: no rev in the answer".into()))?;
                    return Ok(Some(Uploaded {
                        rev,
                        size,
                        content_hash: hash,
                    }));
                }
            }
        }
    }
}

/// What `upload_large` reads from: a file, or a `Cursor` in tests (`remote::ReadSeek`).
pub use crate::remote::ReadSeek;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_errors_are_read_at_either_depth() {
        assert_eq!(
            session_error(
                r#"{"error_summary":"incorrect_offset/..","error":{".tag":"incorrect_offset","correct_offset":12}}"#
            ),
            SessionError::IncorrectOffset(12)
        );
        assert_eq!(
            session_error(
                r#"{"error_summary":"lookup_failed/incorrect_offset/..","error":{".tag":"lookup_failed","lookup_failed":{".tag":"incorrect_offset","correct_offset":7}}}"#
            ),
            SessionError::IncorrectOffset(7)
        );
        assert_eq!(
            session_error(
                r#"{"error_summary":"lookup_failed/not_found/..","error":{".tag":"lookup_failed","lookup_failed":{".tag":"not_found"}}}"#
            ),
            SessionError::Lost
        );
        assert_eq!(
            session_error(r#"{"error_summary":"closed/..","error":{".tag":"closed"}}"#),
            SessionError::Lost
        );
        assert_eq!(
            session_error(
                r#"{"error_summary":"path/conflict/file/..","error":{".tag":"path","path":{".tag":"conflict"}}}"#
            ),
            SessionError::Conflict
        );
        assert_eq!(
            session_error(
                r#"{"error_summary":"path/not_found/..","error":{".tag":"path","path":{".tag":"not_found"}}}"#
            ),
            SessionError::NotFound
        );
        assert_eq!(
            session_error(
                r#"{"error_summary":"path/insufficient_space/..","error":{".tag":"path","path":{".tag":"insufficient_space"}}}"#
            ),
            SessionError::InsufficientSpace
        );
        assert_eq!(
            session_error("not json"),
            SessionError::Other(String::new())
        );
    }
}
