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

    /// The first URL for `path`: its link with `dl=1`, checked.
    fn first_url(&self, path: &str) -> Result<String> {
        let link = self
            .links
            .get(path)
            .ok_or_else(|| Error::NotFound(path.to_string()))?;
        let url = force_dl(link);
        check_target(&url)?;
        Ok(url)
    }

    /// GET along the redirect chain; the first non-redirect answer, after `game_get`'s mapping.
    fn follow(&self, path: &str, extra: &[(&str, String)], max: usize) -> Result<Response> {
        let mut url = self.first_url(path)?;
        let mut visited = vec![url.clone()];
        for hop in 0..=MAX_REDIRECTS {
            let response = game_get(&*self.transport, &url, None, LABEL, path, extra, max)?;
            if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let next = response.header_value("Location").map(str::to_string);
            match next {
                Some(next) if hop < MAX_REDIRECTS && check_target(&next).is_ok() => {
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

/// Whether `host` is `domain` or a subdomain of it.
fn in_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.') && rest.len() > 1)
}

/// `Ok` for an `https` URL on Dropbox, with no userinfo and no port but 443.
fn check_target(url: &str) -> Result<()> {
    let bad = url.chars().any(|c| c.is_whitespace() || c.is_control());
    let rest = match url.get(..8) {
        Some(scheme) if scheme.eq_ignore_ascii_case("https://") => &url[8..],
        _ => return Err(refused()),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = match authority.split_once(':') {
        Some((host, "443")) => host,
        Some(_) => return Err(refused()),
        None => authority,
    };
    let host = host.to_ascii_lowercase();
    let allowed = in_domain(&host, "dropbox.com") || in_domain(&host, "dropboxusercontent.com");
    if bad || host.contains(['@', ':']) || !allowed {
        return Err(refused());
    }
    Ok(())
}

/// `NotFound(path)` for a `text/html` answer (a removed link's page).
fn reject_html(response: &Response, path: &str) -> Result<()> {
    let html = response.header_value("Content-Type").is_some_and(|value| {
        value
            .get(..9)
            .is_some_and(|start| start.eq_ignore_ascii_case("text/html"))
    });
    if html {
        return Err(Error::NotFound(path.to_string()));
    }
    Ok(())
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
