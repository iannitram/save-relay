//! Large uploads to Nextcloud for the publisher (#328, #385): Nextcloud's chunked upload v2
//! (<https://docs.nextcloud.com/server/latest/developer_manual/client_apis/WebDAV/chunking.html>).
//! An upload folder is made under `remote.php/dav/uploads/<user>/` (`MKCOL`), numbered chunks of
//! at most `chunk` bytes go into it (`PUT 00001`, `00002`, ...), each with the `Destination`
//! header, and `MOVE .file` assembles them at the destination with `OC-Total-Length` as the
//! final size. A multi-GB file never sits in memory: each chunk streams from the source
//! (`Transport::send_streaming`).
//!
//! The upload folder's name is derived from the destination, the size, the chunk size and the
//! SHA-256 of the bytes, so a second call for the same file finds the folder an interrupted call
//! left, lists it, and sends only the chunks that are missing or the wrong size. Another file,
//! or the same file to another place, gets a folder of its own. Nextcloud drops a folder after
//! 24 hours without a write; a resume after that starts over.
//!
//! A server without chunking (a plain WebDAV server such as `rclone serve webdav`, which answers
//! the `uploads` folder with 404) gets one streamed `PUT` of the whole file, up to
//! `PLAIN_PUT_MAX` bytes; a larger file is refused before a byte is sent.
//!
//! Either way the result is checked: its size as the server lists it, then a read-back of the
//! whole file whose SHA-256 must equal that of the bytes read.

use super::{parse_propfind, WebDav};
use crate::error::{Error, Result};
use crate::http::Request;
use crate::remote::{Precondition, ReadSeek, Remote};
use sha2::{Digest, Sha256};
use std::io::{Read, SeekFrom, Write};

/// Nextcloud's smallest chunk (5 MB, which it counts as MiB); only the last may be smaller.
pub const MIN_CHUNK: u64 = 5 * 1024 * 1024;
/// Nextcloud's largest chunk (5 GiB).
pub const MAX_CHUNK: u64 = 5 * 1024 * 1024 * 1024;
/// A good chunk for `WebDav::upload_large`.
pub const UPLOAD_CHUNK: u64 = 16 * 1024 * 1024;
/// Nextcloud names chunks 1 to 10000, so a file has at most this many; a larger file gets
/// larger chunks.
pub const MAX_CHUNKS: u64 = 10_000;
/// The largest file sent as one `PUT` to a server without chunked upload (4 GiB). Plain WebDAV
/// servers and the proxies in front of them often stop near 4 GiB, and one `PUT` cannot resume,
/// so a larger file is refused (`Error::TooLarge`) rather than sent and lost at the end.
pub const PLAIN_PUT_MAX: u64 = 4 * 1024 * 1024 * 1024;

/// A finished upload, checked: the file's etag, its size, and the SHA-256 (lowercase hex) of the
/// bytes read, which a read-back of the file matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uploaded {
    pub etag: String,
    pub size: u64,
    pub sha256: String,
    /// `true` through chunked upload v2, `false` through the one-`PUT` fallback.
    pub chunked: bool,
    /// How many chunks this call sent: fewer than the file has when it resumed. 0 for the
    /// fallback.
    pub chunks_sent: u64,
    /// `true` when the destination already held these bytes (a retry after an upload that
    /// went through): nothing was sent, and `chunked` is `false`.
    pub already_there: bool,
}

/// What the destination holds before an upload.
enum There {
    /// Nothing, or a folder.
    Nothing,
    /// A file with these bytes (checked by size and a read-back SHA-256): its etag.
    Same(String),
    /// A file with other bytes.
    Other,
}

/// The SHA-256 of what `reader` holds from where it is to its end, as lowercase hex, with the
/// number of bytes read.
fn sha256_of(reader: &mut dyn Read) -> Result<(u64, String)> {
    let mut hasher = HashWriter::default();
    let len = std::io::copy(reader, &mut hasher)?;
    Ok((len, hasher.finish()))
}

/// A `Write` that only hashes.
#[derive(Default)]
struct HashWriter {
    hasher: Sha256,
}

impl HashWriter {
    fn finish(self) -> String {
        hex(&self.hasher.finalize())
    }
}

impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The upload folder's name for these bytes at this destination, cut in this many bytes per
/// chunk. ASCII, so it needs no encoding.
pub fn upload_folder(path: &str, size: u64, chunk: u64, sha256: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [path, &size.to_string(), &chunk.to_string(), sha256] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    format!("save-relay-{}", &hex(&hasher.finalize())[..32])
}

/// The chunk's name: its number, 1-based, as five digits (`00001`), as Nextcloud's own clients
/// name them.
fn chunk_name(number: u64) -> String {
    format!("{number:05}")
}

/// The path part of `url` (from the first `/` after the host), for `parse_propfind`.
fn href_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.find('/').map_or("/", |at| &rest[at..])
}

/// How a `MKCOL` of the upload folder went.
enum Folder {
    /// Made now: no chunk is there yet.
    New,
    /// There already (405): an earlier call's chunks may be in it.
    Existing,
    /// The server has no chunked upload.
    Unsupported,
}

impl WebDav {
    /// `remote.php/dav/uploads/<user>/` for this account, from its files URL.
    fn uploads_url(&self) -> Option<String> {
        let at = self.files_url.rfind("/remote.php/dav/files/")?;
        Some(format!(
            "{}/remote.php/dav/uploads/{}",
            &self.files_url[..at],
            &self.files_url[at + "/remote.php/dav/files/".len()..]
        ))
    }

    /// A request to an absolute `url` with Basic auth and a bounded answer.
    fn raw(&self, method: &str, url: &str, headers: &[(&str, String)]) -> Request {
        let mut request = Request::new(method, url)
            .header("Authorization", &self.auth)
            .max_response_bytes(crate::http::MAX_ANSWER_BYTES);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request
    }

    fn send_raw(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        what: &str,
    ) -> Result<crate::http::Response> {
        self.transport
            .send(&self.raw(method, url, headers))
            .map_err(|error| {
                crate::http::too_large(
                    error,
                    &format!("the answer to {method} {what}"),
                    crate::http::MAX_ANSWER_BYTES as u64,
                )
            })
    }

    /// The error for an upload request's unexpected `status`. Never echoes the server's text.
    fn upload_error(method: &str, what: &str, status: u16) -> Error {
        match status {
            401 | 403 => Error::AuthFailed,
            507 => Error::AccountFull("Nextcloud".into()),
            status => Error::Server(format!("{method} {what}: {status}")),
        }
    }

    /// Upload everything `source` holds to `path`, through Nextcloud's chunked upload v2 in
    /// chunks of `chunk` bytes (`MIN_CHUNK` to `MAX_CHUNK`; `UPLOAD_CHUNK` is a good pick, and a
    /// file of more than `MAX_CHUNKS` chunks gets larger ones), or as one streamed `PUT` up to
    /// `PLAIN_PUT_MAX` (`WebDav::with_plain_put_max`) on a server without chunking. The parent folder must exist.
    ///
    /// The source is read once to measure and hash it before anything is sent. A call after an
    /// interrupted one, for the same bytes, `path` and `chunk`, finds the chunks already on the
    /// server and sends only the missing ones. `progress` gets the bytes the server holds and
    /// the size, after the listing and after each chunk.
    ///
    /// A destination that already holds these bytes (by size and a read-back SHA-256) is an
    /// upload already done, under any `pre`: nothing is sent (`Uploaded::already_there`).
    /// `pre` guards the destination: `Absent` refuses another file there before anything is
    /// sent, and sends `Overwrite: F` on the final `MOVE` (a file
    /// there is `Error::Changed`); `Match(etag)` checks the destination's etag in a listing
    /// just before the `MOVE` (a `MOVE` takes no `If-Match` for its destination), so a write
    /// between that check and the `MOVE` is not caught; `Any` overwrites. A full account is
    /// `Error::AccountFull`. The upload folder is removed after success (Nextcloud removes it
    /// itself on the `MOVE`; a failed removal is left to its 24-hour expiry).
    pub fn upload_large(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        pre: &Precondition,
        chunk: u64,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Uploaded> {
        if path.is_empty() || path.ends_with('/') {
            return Err(Error::Usage("the upload needs a file path".into()));
        }
        if !(MIN_CHUNK..=MAX_CHUNK).contains(&chunk) {
            return Err(Error::Usage(format!(
                "the upload chunk must be {MIN_CHUNK} to {MAX_CHUNK} bytes"
            )));
        }
        source.seek(SeekFrom::Start(0))?;
        let (size, sha256) = sha256_of(source)?;
        let chunk = chunk.max(size.div_ceil(MAX_CHUNKS));
        if chunk > MAX_CHUNK {
            return Err(Error::TooLarge(format!(
                "{path} is {size} bytes, more than {MAX_CHUNKS} chunks of {MAX_CHUNK} bytes"
            )));
        }
        // A retry after a MOVE (or PUT) that went through finds the file already there: it
        // is checked and counted as done, with nothing sent (#446). Under `Absent`, another
        // file there is `Changed` before any chunk goes up.
        match self.holds(path, size, &sha256)? {
            There::Same(etag) => {
                progress(size, size);
                return Ok(Uploaded {
                    etag,
                    size,
                    sha256,
                    chunked: false,
                    chunks_sent: 0,
                    already_there: true,
                });
            }
            There::Other if matches!(pre, Precondition::Absent) => return Err(Error::Changed),
            There::Other | There::Nothing => {}
        }
        let uploaded = match self.uploads_url() {
            Some(uploads) if size > 0 => {
                let folder = format!("{uploads}{}", upload_folder(path, size, chunk, &sha256));
                self.chunked(path, &folder, source, pre, chunk, size, progress)?
            }
            _ => None,
        };
        let (chunked, chunks_sent) = match uploaded {
            Some(sent) => (true, sent),
            None => {
                self.plain(path, source, pre, size)?;
                progress(size, size);
                (false, 0)
            }
        };
        let etag = self.check_upload(path, size, &sha256)?;
        Ok(Uploaded {
            etag,
            size,
            sha256,
            chunked,
            chunks_sent,
            already_there: false,
        })
    }

    /// The chunked path: `None` when the server has no chunked upload, else how many chunks
    /// were sent.
    #[allow(clippy::too_many_arguments)]
    fn chunked(
        &self,
        path: &str,
        folder: &str,
        source: &mut dyn ReadSeek,
        pre: &Precondition,
        chunk: u64,
        size: u64,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Option<u64>> {
        let destination = self.url(path);
        let total = size.to_string();
        let common = [
            ("Destination", destination.clone()),
            ("OC-Total-Length", total.clone()),
        ];
        let have = match self.make_upload_folder(folder, &destination, &total)? {
            Folder::Unsupported => return Ok(None),
            Folder::New => Vec::new(),
            Folder::Existing => self.chunks_present(folder)?,
        };
        let count = size.div_ceil(chunk);
        let want = |number: u64| (size - (number - 1) * chunk).min(chunk);
        let done = |number: u64| {
            have.iter()
                .any(|(name, len)| *name == number && *len == want(number))
        };
        let mut held: u64 = (1..=count).filter(|n| done(*n)).map(want).sum();
        progress(held, size);
        let mut sent = 0;
        for number in (1..=count).filter(|n| !done(*n)) {
            let len = want(number);
            source.seek(SeekFrom::Start((number - 1) * chunk))?;
            let url = format!("{folder}/{}", chunk_name(number));
            let request = self.raw("PUT", &url, &common);
            let what = format!("chunk {number} of {path}");
            let response = self
                .transport
                .send_streaming(&request, &mut (&mut *source).take(len), len)
                .map_err(|error| match error {
                    Error::TooLarge(_) => error,
                    other => crate::http::too_large(
                        other,
                        &format!("the answer to PUT {what}"),
                        crate::http::MAX_ANSWER_BYTES as u64,
                    ),
                })?;
            if !matches!(response.status, 200 | 201 | 204) {
                return Err(Self::upload_error("PUT", &what, response.status));
            }
            sent += 1;
            held += len;
            progress(held, size);
        }

        if let Precondition::Match(etag) = pre {
            match self.entry(path)? {
                Some(entry) if entry.etag.as_deref() == Some(etag.as_str()) => {}
                _ => return Err(Error::Changed),
            }
        }
        let overwrite = if matches!(pre, Precondition::Absent) {
            "F"
        } else {
            "T"
        };
        let mut headers = common.to_vec();
        headers.push(("Overwrite", overwrite.to_string()));
        let response = self.send_raw("MOVE", &format!("{folder}/.file"), &headers, path)?;
        match response.status {
            200 | 201 | 204 => {}
            412 => return Err(Error::Changed),
            409 => return Err(Error::NotFound(super::parent_path(path))),
            status => return Err(Self::upload_error("MOVE", path, status)),
        }
        // Nextcloud removes the folder on the MOVE; another server may not. Either way a
        // failure here leaves only a folder that expires on its own.
        let _ = self.send_raw("DELETE", folder, &[], "the upload folder");
        Ok(Some(sent))
    }

    /// `MKCOL` the upload folder with `Destination` and `OC-Total-Length`, so a server that
    /// cannot fit the file refuses it (507, `AccountFull`) before any chunk is sent.
    fn make_upload_folder(&self, folder: &str, destination: &str, total: &str) -> Result<Folder> {
        let response = self.send_raw(
            "MKCOL",
            folder,
            &[
                ("Destination", destination.to_string()),
                ("OC-Total-Length", total.to_string()),
            ],
            "the upload folder",
        )?;
        Ok(match response.status {
            201 => Folder::New,
            405 => Folder::Existing,
            // No `uploads` collection: a plain WebDAV server (rclone answers 404), or one
            // that does not know the method there.
            404 | 409 | 501 => Folder::Unsupported,
            status => return Err(Self::upload_error("MKCOL", "the upload folder", status)),
        })
    }

    /// The numbered chunks in `folder` with their sizes.
    fn chunks_present(&self, folder: &str) -> Result<Vec<(u64, u64)>> {
        let response = self.send_raw(
            "PROPFIND",
            folder,
            &[("Depth", "1".to_string())],
            "the upload folder",
        )?;
        if response.status != 207 {
            return Err(Self::upload_error(
                "PROPFIND",
                "the upload folder",
                response.status,
            ));
        }
        Ok(parse_propfind(&response.text(), href_of(folder))?
            .into_iter()
            .filter(|entry| !entry.is_dir)
            .filter_map(|entry| {
                let number: u64 = entry.name.parse().ok()?;
                (1..=MAX_CHUNKS)
                    .contains(&number)
                    .then_some((number, entry.size))
            })
            .collect())
    }

    /// The fallback: one streamed `PUT` of the whole file, up to `PLAIN_PUT_MAX`.
    fn plain(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        pre: &Precondition,
        size: u64,
    ) -> Result<()> {
        let max = self.plain_put_max;
        if size > max {
            return Err(Error::TooLarge(format!(
                "{path} is {size} bytes; this WebDAV server has no chunked upload, and one PUT is limited to {max} bytes"
            )));
        }
        Remote::put_file(&self.streaming_copy(), path, source, size, pre)?;
        Ok(())
    }

    /// A copy that shares the transport and auth and streams every `put_file`.
    fn streaming_copy(&self) -> WebDav {
        WebDav {
            files_url: self.files_url.clone(),
            auth: self.auth.clone(),
            transport: self.transport.clone(),
            stream_threshold: 0,
            plain_put_max: self.plain_put_max,
        }
    }

    /// The listing entry of the file at `path`, or `None`.
    fn entry(&self, path: &str) -> Result<Option<crate::remote::RemoteEntry>> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        Ok(self
            .list(parent)?
            .into_iter()
            .find(|entry| !entry.is_dir && entry.name == name))
    }

    /// What `path` holds now, against `size` bytes with this SHA-256. A missing parent folder
    /// is `Nothing`; the read-back happens only when the listed size matches.
    fn holds(&self, path: &str, size: u64, sha256: &str) -> Result<There> {
        let entry = match self.entry(path) {
            Ok(Some(entry)) => entry,
            Ok(None) | Err(Error::NotFound(_)) => return Ok(There::Nothing),
            Err(error) => return Err(error),
        };
        if entry.size != size {
            return Ok(There::Other);
        }
        let mut hasher = HashWriter::default();
        let etag = Remote::get_to(self, path, &mut hasher, size)?;
        Ok(if hasher.finish() == sha256 {
            There::Same(entry.etag.unwrap_or(etag))
        } else {
            There::Other
        })
    }

    /// Check the uploaded file: its listed size, then the SHA-256 of a read-back of it. The
    /// file's etag when both match.
    fn check_upload(&self, path: &str, size: u64, sha256: &str) -> Result<String> {
        let entry = self
            .entry(path)?
            .ok_or_else(|| Error::Server(format!("{path} is not there after its upload")))?;
        if entry.size != size {
            return Err(Error::Server(format!(
                "{path} is {} bytes on the server, but {size} bytes were read",
                entry.size
            )));
        }
        let mut hasher = HashWriter::default();
        let etag = Remote::get_to(self, path, &mut hasher, size)?;
        let got = hasher.finish();
        if got != sha256 {
            return Err(Error::Server(format!(
                "{path} reads back with SHA-256 {got}, but {sha256} was read"
            )));
        }
        Ok(entry.etag.unwrap_or(etag))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webdav::encode_segment;

    #[test]
    fn names_and_hrefs() {
        assert_eq!(chunk_name(1), "00001");
        assert_eq!(chunk_name(10_000), "10000");
        assert_eq!(
            href_of("https://c.test/nc/remote.php/dav/uploads/a%20b/x"),
            "/nc/remote.php/dav/uploads/a%20b/x"
        );
        let a = upload_folder("a/f.bin", 10, MIN_CHUNK, "00");
        assert_eq!(a.len(), "save-relay-".len() + 32);
        assert_eq!(encode_segment(&a), a, "the folder name needs no encoding");
        assert_ne!(a, upload_folder("a/g.bin", 10, MIN_CHUNK, "00"));
        assert_ne!(a, upload_folder("a/f.bin", 10, UPLOAD_CHUNK, "00"));
        assert_ne!(a, upload_folder("a/f.bin", 10, MIN_CHUNK, "01"));
    }
}
