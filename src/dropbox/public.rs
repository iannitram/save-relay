//! A `GameSource` for public Dropbox shared links (#808).

use crate::error::{Error, Result};
use crate::gamefiles::http_get::{game_get, range_answer};
use crate::gamefiles::{
    check_file_path, over_manifest_bound, range_end, range_response_bound, GameSource, RangeAnswer,
    MANIFEST_MAX_BYTES,
};
use crate::http::{Response, Transport};
use std::collections::BTreeMap;
use std::sync::Arc;
use url::{Host, Url};

/// The most redirects followed; the next redirect answer is refused.
const MAX_REDIRECTS: usize = 4;
const LABEL: &str = "dropbox-link";

/// Reads game files from public Dropbox shared links, one link per file path.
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
            let response = game_get(&*self.transport, &url, None, LABEL, path, extra, max)
                .map_err(no_answer)?;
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

/// A transport that never answered (DNS, connect, TLS, timeout) becomes one fixed sentence: the
/// transport's own text can name the host or the link's query (its key). Same kind, same class.
fn no_answer(error: Error) -> Error {
    match error {
        Error::Unreachable(_) => Error::Unreachable("dropbox-link: no answer".into()),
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
