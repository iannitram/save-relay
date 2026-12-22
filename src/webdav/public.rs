//! A Nextcloud public share (`<base>/public.php/dav/files/<token>/`), the no-sign-in game-file
//! source (#807). It reads the way `WebDav` does (a bounded plain GET for the manifest, `Range`
//! for chunks, the strong ETag as identity, `If-Match` on resume) through the same
//! `gamefiles::http_get` helpers, but it holds no credential and sends no `Authorization`.

use crate::error::{Error, Result};
use crate::gamefiles::http_get::{game_get, range_answer};
use crate::gamefiles::{
    check_file_path, over_manifest_bound, range_end, range_response_bound, GameSource, RangeAnswer,
    MANIFEST_MAX_BYTES,
};
use crate::http::{Response, Transport};
use crate::webdav::{encode_path, encode_segment, strong_etag};

/// The label every error from this source carries (`nextcloud-public 500 for <path>`).
const LABEL: &str = "nextcloud-public";

/// A Nextcloud public share: game files read with the share token and no sign-in.
///
/// A 401 or 403 is `AuthFailed`. A removed share is not one of those on Nextcloud 33: it
/// answers 503, a `Server` (tests/gamefiles_public_live.rs). `MirrorSource` falls back on
/// both, so either way the second source silently serves. Without a mirror that `Server` is
/// fatal, not retried: `Error::class` does not read a status after this source's label.
///
/// The base URL and token are never in an error: a failure names the path only.
pub struct PublicShare {
    /// `<base without a trailing slash>/public.php/dav/files/<token>`; a path is appended.
    files_url: String,
    transport: Box<dyn Transport>,
}

impl PublicShare {
    /// The share at `base` (a server, with or without a path) with its `token`, reached
    /// through `transport`.
    pub fn new(base: &str, token: &str, transport: Box<dyn Transport>) -> PublicShare {
        PublicShare {
            files_url: format!(
                "{}/public.php/dav/files/{}",
                base.trim_end_matches('/'),
                encode_segment(token)
            ),
            transport,
        }
    }

    /// A GET of `path` in the share, with no `Authorization`, bounded to `max` bytes.
    fn get(&self, path: &str, extra: &[(&str, String)], max: usize) -> Result<Response> {
        let url = format!("{}/{}", self.files_url, encode_path(path));
        game_get(&*self.transport, &url, None, LABEL, path, extra, max).map_err(|error| match error
        {
            Error::Unreachable(message) if message.contains("larger than allowed") => {
                Error::Unreachable(message)
            }
            Error::Unreachable(_) => Error::Unreachable("the share did not answer".into()),
            other => other,
        })
    }
}

impl GameSource for PublicShare {
    fn service(&self) -> &'static str {
        LABEL
    }

    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        check_file_path(path)?;
        let max = max.min(MANIFEST_MAX_BYTES);
        let response = self
            .get(path, &[], max)
            .map_err(|error| over_manifest_bound(error, path, max))?;
        match response.status {
            200 => Ok(response.body),
            status => Err(Error::Server(format!("{LABEL} {status} for {path}"))),
        }
    }

    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<RangeAnswer> {
        self.fetch_matching(path, start, len, None)
    }

    fn fetch_matching(
        &self,
        path: &str,
        start: u64,
        len: u64,
        expected: Option<&str>,
    ) -> Result<RangeAnswer> {
        check_file_path(path)?;
        let end = range_end(start, len)?;
        let mut extra = vec![("Range", format!("bytes={start}-{end}"))];
        // Only a strong tag binds the bytes; a weak one is never sent or kept.
        if let Some(tag) = strong_etag(expected) {
            extra.push(("If-Match", tag));
        }
        let response = self.get(path, &extra, range_response_bound(len))?;
        range_answer(response, LABEL, path)
    }
}
