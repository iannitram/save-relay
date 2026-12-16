//! Installing from either cloud (X14, ADR 0012; docs/assets.md, docs/services.md): a
//! `MirrorSource` wraps two `GameSource`s, a primary and a second cloud, and asks the second
//! whenever the first cannot answer. A download that started on one cloud finishes on the
//! other, a cloud that is down is skipped, and the engine's own final size and SHA-256 check
//! still decides what is published. The two clouds' own versions (Dropbox `rev`, Drive
//! `<id>:<version>`) differ for the same bytes, so a range answer's identity is replaced with
//! the mirror's own `mirror:<total bytes>`: the same bytes then carry one identity whichever
//! cloud answered, and a stale or different partial is caught by the engine's final check,
//! which restarts the file.

use crate::error::{Error, Result};
use crate::gamefiles::{GameSource, RangeAnswer};

/// A service's own answer the mirror treats as "ask the other cloud": a cloud that does not
/// answer, does not have the file, refuses the request, is busy or needs a new sign-in.
/// `AuthFailed` and `ReauthNeeded` are fall-back triggers, so a revoked or private share (403)
/// answers the second source, not an error; if both fail the second source's error is returned.
/// A hash or size mismatch is the engine's, not this module's, so it is passed through.
fn fall_back(error: &Error) -> bool {
    matches!(
        error,
        Error::Unreachable(_)
            | Error::NotFound(_)
            | Error::Server(_)
            | Error::RateLimited { .. }
            | Error::AuthFailed
            | Error::ReauthNeeded(_)
    )
}

/// The total a `Content-Range` header names (`bytes a-b/<total>`), or `0` when it is missing or
/// unreadable. Used only for the mirror's own identity, never for a size check.
fn content_range_total(value: &str) -> u64 {
    value
        .trim()
        .strip_prefix("bytes ")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(_, total)| total.trim().parse().ok())
        .unwrap_or(0)
}

/// Replace a range answer's identity with the mirror's own, read from its `Content-Range`. The
/// two clouds' versions differ for the same bytes, so passing them through would make the
/// engine abandon a half-finished file whenever the source changes.
fn restamp(answer: RangeAnswer) -> RangeAnswer {
    let total = answer
        .content_range
        .as_deref()
        .map(content_range_total)
        .unwrap_or(0);
    RangeAnswer {
        identity: Some(format!("mirror:{total}")),
        ..answer
    }
}

/// A `GameSource` over two others: the primary is asked first and the secondary only for the
/// answers `fall_back` names. `AuthFailed` and `ReauthNeeded` are fall-back triggers, so a
/// revoked or private share (403) answers the second source, not an error; if both fail the
/// second source's error is returned. `fetch_matching` does not forward the expected tag, so
/// `If-Match` is lost through a mirror and the engine's final size and SHA-256 check is the
/// guard. `service()` is `"mirror"`, so a saved session of one cloud never resumes as the other's,
/// and a session started through the mirror resumes through the mirror.
pub struct MirrorSource<'a> {
    primary: &'a dyn GameSource,
    secondary: &'a dyn GameSource,
}

impl<'a> MirrorSource<'a> {
    pub fn new(primary: &'a dyn GameSource, secondary: &'a dyn GameSource) -> Self {
        MirrorSource { primary, secondary }
    }
}

impl GameSource for MirrorSource<'_> {
    fn service(&self) -> &'static str {
        "mirror"
    }

    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        match self.primary.read_bounded(path, max) {
            Ok(bytes) => Ok(bytes),
            Err(error) if fall_back(&error) => self.secondary.read_bounded(path, max),
            Err(error) => Err(error),
        }
    }

    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<RangeAnswer> {
        match self.primary.fetch(path, start, len) {
            Ok(answer) => Ok(restamp(answer)),
            Err(error) if fall_back(&error) => self.secondary.fetch(path, start, len).map(restamp),
            Err(error) => Err(error),
        }
    }

    fn api_reachable(&self) -> bool {
        self.primary.api_reachable() || self.secondary.api_reachable()
    }
}

/// The two sources Hangar uses (the Dropbox shared link and the Nextcloud/Drive source) owned
/// together, so one `Box<dyn GameSource>` can be handed back while `MirrorSource` borrows both
/// for each request. `AuthFailed` and `ReauthNeeded` are fall-back triggers, so a revoked or
/// private share (403) answers the second source, not an error; if both fail the second source's
/// error is returned. `fetch_matching` does not forward the expected tag, so `If-Match` is lost
/// through a mirror and the engine's final size and SHA-256 check is the guard. `content_host`
/// stays `None`: a block on one cloud's content host cannot be told from the other's being
/// offline.
pub struct MirrorSources {
    primary: Box<dyn GameSource>,
    secondary: Box<dyn GameSource>,
}

impl MirrorSources {
    pub fn new(primary: Box<dyn GameSource>, secondary: Box<dyn GameSource>) -> Self {
        MirrorSources { primary, secondary }
    }

    fn mirror(&self) -> MirrorSource<'_> {
        MirrorSource::new(self.primary.as_ref(), self.secondary.as_ref())
    }
}

impl GameSource for MirrorSources {
    fn service(&self) -> &'static str {
        self.mirror().service()
    }

    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        self.mirror().read_bounded(path, max)
    }

    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<RangeAnswer> {
        self.mirror().fetch(path, start, len)
    }

    fn api_reachable(&self) -> bool {
        self.mirror().api_reachable()
    }
}
