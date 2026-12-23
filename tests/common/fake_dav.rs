//! A local WebDAV server for the Nextcloud client, over `http::Transport` with no network:
//! folders and files with fresh ETags, PROPFIND (Depth: 0 or 1), MKCOL, GET with Range, PUT with
//! `If-Match` and `If-None-Match: *`, COPY, MOVE and DELETE. Chunked upload answers 404, as a
//! server without it. Included by path from the tests that use it, so no other test compiles it.

use save_relay::http::{Request, Response, Transport};
use save_relay::webdav::encode_segment;
use save_relay::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// The files URL of the one user this server knows. The server also answers as an install in a
/// subfolder of its site, `https://cloud.test/<folder>/remote.php/dav/files/alex/`.
#[allow(dead_code)]
pub const FILES: &str = "https://cloud.test/remote.php/dav/files/alex/";

#[derive(Default)]
struct DavState {
    files: BTreeMap<String, (Vec<u8>, String)>,
    /// Every folder but the files root, which always exists.
    dirs: BTreeSet<String>,
    next_etag: u64,
}

impl DavState {
    fn is_dir(&self, path: &str) -> bool {
        path.is_empty() || self.dirs.contains(path)
    }

    fn exists(&self, path: &str) -> bool {
        self.is_dir(path) || self.files.contains_key(path)
    }

    fn etag(&mut self) -> String {
        self.next_etag += 1;
        format!("\"e{}\"", self.next_etag)
    }

    /// Removes a file, or a folder and everything in it.
    fn remove(&mut self, path: &str) {
        let inside = format!("{path}/");
        let keep = |key: &str| key != path && !key.starts_with(&inside);
        self.files.retain(|key, _| keep(key));
        self.dirs.retain(|key| keep(key));
    }

    /// COPY or MOVE with `Overwrite: F`.
    fn transfer(&mut self, from: &str, to: &str, remove: bool) -> u16 {
        if !self.exists(from) {
            return 404;
        }
        if self.exists(to) {
            return 412;
        }
        if !self.is_dir(parent(to)) {
            return 409;
        }
        let inside = format!("{from}/");
        let moved = |key: &str| {
            (key == from || key.starts_with(&inside)).then(|| format!("{to}{}", &key[from.len()..]))
        };
        let dirs: Vec<String> = self.dirs.iter().filter_map(|key| moved(key)).collect();
        let files: Vec<(String, Vec<u8>)> = self
            .files
            .iter()
            .filter_map(|(key, (bytes, _))| Some((moved(key)?, bytes.clone())))
            .collect();
        if remove {
            self.remove(from);
        }
        self.dirs.extend(dirs);
        for (path, bytes) in files {
            let etag = self.etag();
            self.files.insert(path, (bytes, etag));
        }
        201
    }
}

pub struct FakeDav {
    state: Mutex<DavState>,
}

impl FakeDav {
    pub fn new() -> Arc<FakeDav> {
        Arc::new(FakeDav {
            state: Mutex::new(DavState::default()),
        })
    }

    /// Every file on the server, sorted, folders left out.
    #[allow(dead_code)]
    pub fn file_paths(&self) -> Vec<String> {
        self.state.lock().unwrap().files.keys().cloned().collect()
    }

    fn handle(&self, request: &Request) -> Result<Response> {
        if request.url.contains("/remote.php/dav/uploads/") {
            return Ok(Response::new(404, ""));
        }
        let mut state = self.state.lock().unwrap();
        let path = files_path(&request.url);
        let status = |code: u16| Ok(Response::new(code, ""));
        match request.method.as_str() {
            "MKCOL" => {
                if state.exists(&path) {
                    return status(405);
                }
                if !state.is_dir(parent(&path)) {
                    return status(409);
                }
                state.dirs.insert(path);
                status(201)
            }
            "PROPFIND" => {
                if !state.exists(&path) {
                    return status(404);
                }
                let children = request.header_value("Depth") != Some("0");
                let body = multistatus(&state, &request.url, &path, children);
                Ok(Response::new(207, body).header("Content-Type", "application/xml"))
            }
            "PUT" => {
                // Nextcloud answers a PUT under a missing folder with 404.
                if !state.is_dir(parent(&path)) {
                    return status(404);
                }
                if state.is_dir(&path) {
                    return status(405);
                }
                let current = state.files.get(&path).map(|(_, etag)| etag.as_str());
                let stale = request
                    .header_value("If-Match")
                    .is_some_and(|wanted| current != Some(wanted));
                let taken = request.header_value("If-None-Match") == Some("*") && current.is_some();
                if stale || taken {
                    return status(412);
                }
                let etag = state.etag();
                state
                    .files
                    .insert(path, (request.body.clone(), etag.clone()));
                Ok(Response::new(201, "").header("ETag", &etag))
            }
            "GET" => {
                let Some((bytes, etag)) = state.files.get(&path) else {
                    return status(404);
                };
                Ok(get(request, bytes, etag))
            }
            method @ ("COPY" | "MOVE") => {
                let to = files_path(request.header_value("Destination").expect("a Destination"));
                status(state.transfer(&path, &to, method == "MOVE"))
            }
            "DELETE" => {
                if !state.exists(&path) {
                    return status(404);
                }
                state.remove(&path);
                status(204)
            }
            other => panic!("unexpected WebDAV method {other}"),
        }
    }
}

impl Transport for FakeDav {
    fn send(&self, request: &Request) -> Result<Response> {
        self.handle(request)
    }
}

/// The decoded path under the files root that `url` names, with no trailing `/`.
fn files_path(url: &str) -> String {
    let (_, raw) = href(url)
        .split_once("/remote.php/dav/files/alex/")
        .unwrap_or_else(|| panic!("a files URL: {url}"));
    let path = raw.split('?').next().unwrap_or(raw).trim_end_matches('/');
    path.split('/').map(decode).collect::<Vec<_>>().join("/")
}

/// The whole path of `url`, which is what a server names in an href.
fn href(url: &str) -> &str {
    url.strip_prefix("https://cloud.test")
        .unwrap_or_else(|| panic!("a URL on this server: {url}"))
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// The `207` body for the file or folder `dir` at `url`: itself, then with `children` a
/// folder's direct children.
fn multistatus(state: &DavState, url: &str, dir: &str, children: bool) -> String {
    let base = href(url).trim_end_matches('/');
    let name_in_dir = |key: &str| {
        let name = if dir.is_empty() {
            key
        } else {
            key.strip_prefix(dir)?.strip_prefix('/')?
        };
        (!name.contains('/')).then(|| encode_segment(name))
    };
    let response = |href: String, props: String| {
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>{props}\
             </d:prop></d:propstat></d:response>"
        )
    };
    let folder = "<d:resourcetype><d:collection/></d:resourcetype>";
    let file = |bytes: &[u8], etag: &str| {
        format!(
            "<d:resourcetype/><d:getcontentlength>{}</d:getcontentlength>\
             <d:getetag>{etag}</d:getetag>",
            bytes.len()
        )
    };
    let mut xml = String::from("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\">");
    match state.files.get(dir) {
        Some((bytes, etag)) => xml.push_str(&response(base.to_string(), file(bytes, etag))),
        None => xml.push_str(&response(format!("{base}/"), folder.into())),
    }
    if children {
        for name in state.dirs.iter().filter_map(|key| name_in_dir(key)) {
            xml.push_str(&response(format!("{base}/{name}/"), folder.into()));
        }
        for (key, (bytes, etag)) in &state.files {
            if let Some(name) = name_in_dir(key) {
                xml.push_str(&response(format!("{base}/{name}"), file(bytes, etag)));
            }
        }
    }
    xml.push_str("</d:multistatus>");
    xml
}

/// A whole file, or the `206` a `Range` asks for.
fn get(request: &Request, bytes: &[u8], etag: &str) -> Response {
    let Some(range) = request.header_value("Range") else {
        return Response::new(200, bytes.to_vec()).header("ETag", etag);
    };
    let (start, end) = parse_range(range, bytes.len());
    if start >= bytes.len() {
        return Response::new(416, "").header("Content-Range", &format!("bytes */{}", bytes.len()));
    }
    let end = end.min(bytes.len() - 1);
    Response::new(206, bytes[start..=end].to_vec())
        .header("ETag", etag)
        .header("Content-Type", "application/octet-stream")
        .header(
            "Content-Range",
            &format!("bytes {start}-{end}/{}", bytes.len()),
        )
}

fn parse_range(range: &str, len: usize) -> (usize, usize) {
    let text = range.strip_prefix("bytes=").unwrap_or(range);
    let (start, end) = text.split_once('-').unwrap_or((text, ""));
    let start = start.trim().parse::<usize>().unwrap_or(0);
    let end = if end.trim().is_empty() {
        len.saturating_sub(1)
    } else {
        end.trim().parse::<usize>().unwrap_or(len.saturating_sub(1))
    };
    (start, end)
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
