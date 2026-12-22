//! A `GameSource` for public Dropbox shared links (#808).

use crate::error::{Class, Error, Result};
use crate::gamefiles::http_get::{game_get, range_answer};
use crate::gamefiles::{
    check_file_path, over_manifest_bound, range_end, range_response_bound, GameSource, RangeAnswer,
    MANIFEST_MAX_BYTES,
};
use crate::http::{Request, Response, Transport};
use std::collections::BTreeMap;
use std::sync::Arc;
use url::{Host, Url};

/// The most redirects followed; the next redirect answer is refused.
const MAX_REDIRECTS: usize = 4;
const LABEL: &str = "dropbox-link";

/// Reads game files from public Dropbox shared links, one link per file path. Built with the
/// `public-links` feature (which `http` implies).
///
/// The source follows redirects itself and checks every hop (`https`, a Dropbox host, at most
/// `MAX_REDIRECTS`) before sending to it. The transport must therefore not follow redirects: it
/// returns each 3xx answer, `Location` header included, as a `Response`. A transport that follows
/// one reaches a host this source never checked, and the source cannot notice: a `Response`
/// carries no final URL. `http::UreqTransport` follows none; a host transport must be set up the
/// same way.
pub struct LinkSource {
    links: BTreeMap<String, String>,
    transport: Arc<dyn Transport>,
}

impl LinkSource {
    /// A source over `links` (file path to shared link), sending through `transport`.
    pub fn new(links: BTreeMap<String, String>, transport: Arc<dyn Transport>) -> LinkSource {
        LinkSource { links, transport }
    }

    /// The first URL for `path`: its link with `dl=1`, checked and normalised.
    fn first_url(&self, path: &str) -> Result<String> {
        let link = self
            .links
            .get(path)
            .ok_or_else(|| Error::NotFound(path.to_string()))?;
        let url = force_dl(link);
        Ok(check_target(&url)?.as_str().to_string())
    }

    /// GET along the redirect chain; the first non-redirect answer, after `game_get`'s mapping.
    fn follow(&self, path: &str, extra: &[(&str, String)], max: usize) -> Result<Response> {
        let mut url = self.first_url(path)?;
        let mut visited = vec![url.clone()];
        for hop in 0..=MAX_REDIRECTS {
            let response = game_get(
                &Quiet(&*self.transport),
                &url,
                None,
                LABEL,
                path,
                extra,
                max,
            )?;
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let next = response.header_value("Location").map(str::to_string);
            match next {
                Some(next) if hop < MAX_REDIRECTS => {
                    let next = check_target(&next)?.as_str().to_string();
                    if visited.contains(&next) {
                        return Err(refused());
                    }
                    visited.push(next.clone());
                    url = next;
                }
                _ => return Err(refused()),
            }
        }
        Err(refused())
    }
}

fn refused() -> Error {
    Error::Server("link redirect refused".into())
}

/// `LinkSource`'s transport with every failure rewritten by `no_answer`: a transport's own text
/// (the host, the link's path or its `rlkey`) can never reach an error the caller sees. Only
/// `Transport::send` is used here; the trait's other methods fall back to it.
struct Quiet<'a>(&'a dyn Transport);

impl Transport for Quiet<'_> {
    fn send(&self, request: &Request) -> Result<Response> {
        self.0.send(request).map_err(no_answer)
    }
}

/// The fixed sentence a transport failure becomes: the transport's own text can name the host or
/// the link's query (its key).
const NO_ANSWER: &str = "dropbox-link: no answer";

/// The fixed text an over-limit `Server` becomes. It keeps the phrase `http::is_over_limit`
/// looks for (`"exceeds the"`) so `over_bound` still maps it to
/// `range_unsupported`/`manifest_invalid`.
const OVER_LIMIT_SERVER: &str = "dropbox-link: the answer exceeds the limit";

/// The fixed text an over-limit `Unreachable` becomes. It keeps the phrase `http::is_over_limit`
/// looks for (`"larger than allowed"`) so `over_bound` still maps it.
const OVER_LIMIT_UNREACHABLE: &str = "dropbox-link: the answer is larger than allowed";

/// Rewrites every failure a transport can hand back (`Transport::send`) so none of the
/// transport's own text — the host, the link's path or its `rlkey` — can reach an error the
/// caller sees. The variant, the retry class and `RateLimited`'s `retry_after_secs` are kept.
///
/// - An over-limit refusal (`http::is_over_limit`): `TooLarge`, a `Server` whose text says
///   `"exceeds the"`, or an `Unreachable` that says `"larger than allowed"`. Each keeps its
///   variant and, where the check needs one, the phrase, so `is_over_limit` still holds and
///   `over_bound` maps it to `range_unsupported`/`manifest_invalid` as before; only the text is
///   replaced (with `NO_ANSWER`, `OVER_LIMIT_SERVER` or `OVER_LIMIT_UNREACHABLE`).
/// - `Unreachable` (DNS, connect, TLS, timeout) and `Io` (a local read or write) become
///   `NO_ANSWER` text, keeping their kind; `Unreachable` stays retryable.
/// - `Server` keeps its retry class: a busy answer becomes `"dropbox-link 503"` (still
///   retryable by its status), any other becomes `NO_ANSWER`.
/// - `TooLarge` keeps its variant with `NO_ANSWER` text, so `is_over_limit` still holds.
/// - `RateLimited` keeps `retry_after_secs` and its retry class, with `NO_ANSWER` as its message.
/// - Every other variant that carries free text (the `String` of `NotFound`, `ReauthNeeded`,
///   `Usage`, ... ) is rebuilt as the same variant with `NO_ANSWER`; `MissingDriveClaim`'s
///   three strings become `NO_ANSWER` with its `version` kept.
/// - A unit variant (`AuthFailed`, `NotSetUp`, `Changed`, `SteamRunning`) and `Pairing` (which
///   carries an enum, not text) are passed through unchanged.
fn no_answer(error: Error) -> Error {
    if crate::http::is_over_limit(&error) {
        return match error {
            Error::TooLarge(_) => Error::TooLarge(NO_ANSWER.into()),
            Error::Server(_) => Error::Server(OVER_LIMIT_SERVER.into()),
            Error::Unreachable(_) => Error::Unreachable(OVER_LIMIT_UNREACHABLE.into()),
            other => other,
        };
    }
    match error {
        Error::Unreachable(_) => Error::Unreachable(NO_ANSWER.into()),
        Error::Server(message) => {
            if Error::Server(message).class() == Class::Retryable {
                Error::Server(format!("{LABEL} 503"))
            } else {
                Error::Server(NO_ANSWER.into())
            }
        }
        Error::Io(_) => Error::Io(NO_ANSWER.into()),
        Error::TooLarge(_) => Error::TooLarge(NO_ANSWER.into()),
        Error::RateLimited {
            retry_after_secs, ..
        } => Error::RateLimited {
            message: NO_ANSWER.into(),
            retry_after_secs,
        },
        Error::Usage(_) => Error::Usage(NO_ANSWER.into()),
        Error::ManifestInvalid(_) => Error::ManifestInvalid(NO_ANSWER.into()),
        Error::GameUnknown(_) => Error::GameUnknown(NO_ANSWER.into()),
        Error::StateInvalid(_) => Error::StateInvalid(NO_ANSWER.into()),
        Error::ChangedRepair(_) => Error::ChangedRepair(NO_ANSWER.into()),
        Error::MissingDriveClaim { version, .. } => Error::MissingDriveClaim {
            path: NO_ANSWER.into(),
            file_id: NO_ANSWER.into(),
            version,
            claim: NO_ANSWER.into(),
        },
        Error::NoSuchEntry(_) => Error::NoSuchEntry(NO_ANSWER.into()),
        Error::NotFound(_) => Error::NotFound(NO_ANSWER.into()),
        Error::Credentials(_) => Error::Credentials(NO_ANSWER.into()),
        Error::ReauthNeeded(_) => Error::ReauthNeeded(NO_ANSWER.into()),
        Error::TokenNotStored(_) => Error::TokenNotStored(NO_ANSWER.into()),
        Error::SignInFailed(_) => Error::SignInFailed(NO_ANSWER.into()),
        Error::SaveLocationUnclear(_) => Error::SaveLocationUnclear(NO_ANSWER.into()),
        Error::SteamNotFound(_) => Error::SteamNotFound(NO_ANSWER.into()),
        Error::NoPendingChoice(_) => Error::NoPendingChoice(NO_ANSWER.into()),
        Error::RangeUnsupported(_) => Error::RangeUnsupported(NO_ANSWER.into()),
        Error::RemoteChanged(_) => Error::RemoteChanged(NO_ANSWER.into()),
        Error::RemoteRevised(_) => Error::RemoteRevised(NO_ANSWER.into()),
        Error::IntegrityFailed(_) => Error::IntegrityFailed(NO_ANSWER.into()),
        Error::DestinationConflict(_) => Error::DestinationConflict(NO_ANSWER.into()),
        Error::StorageFull(_) => Error::StorageFull(NO_ANSWER.into()),
        Error::AccountFull(_) => Error::AccountFull(NO_ANSWER.into()),
        Error::Busy(_) => Error::Busy(NO_ANSWER.into()),
        Error::NotYetUploaded(_) => Error::NotYetUploaded(NO_ANSWER.into()),
        Error::IncompatibleGameFiles(_) => Error::IncompatibleGameFiles(NO_ANSWER.into()),
        Error::DownloadHostBlocked(_) => Error::DownloadHostBlocked(NO_ANSWER.into()),
        Error::Hub(_) => Error::Hub(NO_ANSWER.into()),
        other => other,
    }
}

/// `link` with `dl=1`: an existing `dl` replaced in place, else appended; no fragment.
fn force_dl(link: &str) -> String {
    let link = link.split('#').next().unwrap_or("");
    let Some((base, query)) = link.split_once('?') else {
        return format!("{link}?dl=1");
    };
    let mut found = false;
    let mut params: Vec<&str> = query
        .split('&')
        .map(|param| {
            if param.split('=').next() == Some("dl") {
                found = true;
                "dl=1"
            } else {
                param
            }
        })
        .collect();
    if !found {
        params.push("dl=1");
    }
    format!("{base}?{}", params.join("&"))
}

/// Whether `host` is `domain` itself or a subdomain of it, with no empty label: a host such as
/// `a..dropbox.com` or `dropbox.com.` could otherwise pass a plain dot-bounded suffix test.
fn in_domain(host: &str, domain: &str) -> bool {
    host.split('.').all(|label| !label.is_empty())
        && (host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|rest| rest.ends_with('.') && rest.len() > 1))
}

/// `Ok` for the `https` URL `target` on Dropbox, with no userinfo and no port but 443, parsed by
/// the `url` crate (a real WHATWG parser, never hand-rolled slicing). The returned `Url` is the
/// normalised form the caller sends, its fragment removed, so the same URL spelled two ways is
/// seen as one (a fragment-only redirect cannot loop).
fn check_target(target: &str) -> Result<Url> {
    // Refuse a backslash, whitespace or a control character in the raw text *before* parsing:
    // a parser that reads `\` as `/` or trims whitespace must not be able to hide them.
    if target
        .chars()
        .any(|c| c == '\\' || c.is_whitespace() || c.is_control())
    {
        return Err(refused());
    }
    let mut url = Url::parse(target).map_err(|_| refused())?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|port| port != 443)
        || url.port_or_known_default() != Some(443)
    {
        return Err(refused());
    }
    let host = match url.host() {
        Some(Host::Domain(host)) => host.to_ascii_lowercase(),
        _ => return Err(refused()),
    };
    if !(in_domain(&host, "dropbox.com") || in_domain(&host, "dropboxusercontent.com")) {
        return Err(refused());
    }
    url.set_fragment(None);
    Ok(url)
}

/// `NotFound(path)` for a `text/html` answer (a removed link's page). The media type is html
/// only when it is exactly `text/html`, or `text/html` followed by `;` or whitespace: a type
/// such as `text/htmlish` is not html, and the file it claims to be is returned unjudged.
fn reject_html(response: &Response, path: &str) -> Result<()> {
    let html = response
        .header_value("Content-Type")
        .is_some_and(is_html_media_type);
    if html {
        return Err(Error::NotFound(path.to_string()));
    }
    Ok(())
}

/// Whether a `Content-Type` value is `text/html` itself or `text/html` with parameters, ignoring
/// case. `text/htmlish`, `text/htmlx` and `text/html2` are not `text/html`.
fn is_html_media_type(value: &str) -> bool {
    let Some(kind) = value.get(..9) else {
        return false;
    };
    if !kind.eq_ignore_ascii_case("text/html") {
        return false;
    }
    let rest = &value[9..];
    rest.is_empty() || rest.starts_with(';') || rest.starts_with(char::is_whitespace)
}

impl GameSource for LinkSource {
    fn service(&self) -> &'static str {
        LABEL
    }

    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        check_file_path(path)?;
        let max = max.min(MANIFEST_MAX_BYTES);
        let response = self
            .follow(path, &[], max)
            .map_err(|error| over_manifest_bound(error, path, max))?;
        if response.status != 200 {
            let status = response.status;
            return Err(Error::Server(format!("{LABEL} {status} for {path}")));
        }
        reject_html(&response, path)?;
        Ok(response.body)
    }

    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<RangeAnswer> {
        check_file_path(path)?;
        let end = range_end(start, len)?;
        let extra = [("Range", format!("bytes={start}-{end}"))];
        let response = self.follow(path, &extra, range_response_bound(len))?;
        if matches!(response.status, 200 | 206) {
            reject_html(&response, path)?;
        }
        let mut answer = range_answer(response, LABEL, path)?;
        answer.identity = None;
        Ok(answer)
    }
}
