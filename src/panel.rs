//! `save-relay panel [--port N] [--no-open]`: the Save Relay panel in the browser (SPEC.md M15;
//! docs/adr/0003-baton-wrap-cards-panel.md). The same views as the Game Mode panel (`decky/`),
//! from the same front end (`panel/`), served on `127.0.0.1` by a tiny HTTP/1.1 server on
//! `std::net` (no new dependency).
//!
//! - `GET /` (also `/index.html`): the front end's page. Its `./app.js` and `./app.css`
//!   references carry the token (`served_page`), so the browser sends it for those files too.
//!   The files are embedded in the binary at build time from `panel/dist` with the `panel-dist`
//!   feature (after `pnpm --dir panel build`, which writes fixed names); without it, the
//!   placeholder page `panel/placeholder/index.html`, so `cargo build` never needs Node. No build
//!   script.
//! - `GET /<file>` (`/app.js`, `/app.css`): the front end's other files, with the token like
//!   every request.
//! - `POST /api/<command>` with a JSON object body: runs the same code as the command line
//!   (`api_args`, then `cli::run`) and answers its `--json` envelope with status 200, failures
//!   included. A refused request (an unknown or missing field, a command the panel does not run)
//!   is a usage envelope with status 400; an unknown command is 404. Pictures use GET only.
//! - `GET /picture/<game>/<entry>` (or `.../<game>/<entry>/<file>`, which the front end sends):
//!   a save card's picture, as `image/jpeg` or `image/png` by its magic bytes.
//!
//! A random token is injected into the initial page (the opened URL contains no secret). That
//! page is served only to a top-level navigation (`Sec-Fetch-Dest`/`-Site`, see `route`), never
//! to a frame or a cross-site request, and every answer says `X-Frame-Options: DENY` and
//! `frame-ancestors 'none'`. The token must come with every later request (`X-Save-Relay-Token`
//! header or `token` query for GET).
//! So other pages in the browser cannot call it; a missing or wrong token is 403. The browser
//! opens like `oauth::open_browser`. Up to [`MAX_CONNECTIONS`] connections are handled concurrently.

use crate::api::{self, PanelData};
use crate::card;
use crate::error::{Error, Result};
use crate::oauth;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// The front end, embedded: (path, bytes, content type).
pub mod assets {
    /// The built front end (`--features panel-dist`).
    #[cfg(feature = "panel-dist")]
    pub const ASSETS: &[(&str, &[u8], &str)] = &[
        (
            "index.html",
            include_bytes!("../panel/dist/index.html"),
            "text/html; charset=utf-8",
        ),
        (
            "app.js",
            include_bytes!("../panel/dist/app.js"),
            "text/javascript; charset=utf-8",
        ),
        (
            "app.css",
            include_bytes!("../panel/dist/app.css"),
            "text/css; charset=utf-8",
        ),
    ];

    /// The placeholder page: this build has no panel.
    #[cfg(not(feature = "panel-dist"))]
    pub const ASSETS: &[(&str, &[u8], &str)] = &[(
        "index.html",
        include_bytes!("../panel/placeholder/index.html"),
        "text/html; charset=utf-8",
    )];
}

/// The header that carries the token.
pub const TOKEN_HEADER: &str = "X-Save-Relay-Token";

/// The commands `POST /api/<command>` may run. `setup` only starts Google Drive or Dropbox
/// sign-in with `no-browser` and completes it with `finish` (Dropbox's typed `code` goes to
/// standard input); never `wrap`, `panel` or a Nextcloud setup (its password stays on standard
/// input). Steam game commands are
/// available to the M16 panel, which delegates launch-option writes to Steam's own client. The
/// two mirror commands (X9, ADR 0012) run `save-relay mirror status` and `save-relay mirror
/// sync` for the second cloud; they take no fields.
pub const API_COMMANDS: [&str; 12] = [
    "status",
    "history",
    "restore",
    "pull",
    "answer",
    "where",
    "setup",
    "steam-games",
    "install-wrap",
    "launch-option",
    "mirror-status",
    "mirror-sync",
];

/// Maximum concurrent request workers `serve` runs at once.
pub const MAX_CONNECTIONS: usize = 16;
/// Request headers larger than this are refused.
const MAX_HEAD: usize = 16 * 1024;
/// Request bodies larger than this are refused.
const MAX_BODY: usize = 1024 * 1024;
/// A connection that sends nothing for this long is dropped.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection that cannot receive its answer within this time is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an over-limit connection may take to send its request head before `503`.
const BUSY_READ_TIMEOUT: Duration = Duration::from_millis(25);
/// The flags of `api_args` that are switches (`true` adds the flag, `false` leaves it out).
const SWITCHES: [&str; 5] = ["anyway", "finish", "no-browser", "refresh", "remove"];
/// The longest Dropbox sign-in code the panel passes on (Dropbox's are about 43 characters).
const MAX_CODE: usize = 512;
const TEXT: &str = "text/plain; charset=utf-8";
const JSON: &str = "application/json; charset=utf-8";

/// The token from 32 random bytes (`oauth::random_bytes`): their base64url, 43 characters.
pub fn token_from_bytes(bytes: &[u8; 32]) -> String {
    oauth::base64url(bytes)
}

/// One request, as `parse_request` read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// The path, percent-decoded, without the query.
    pub path: String,
    /// The query's pairs, percent-decoded.
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Read one HTTP/1.1 request from the bytes received so far: the request line, the headers and
/// a `Content-Length` body of at most 1 MiB. `Ok(None)` while it is incomplete. A malformed one
/// (a chunked body, an encoded slash in the path, a bad percent-escape) is `Error::Usage`.
pub fn parse_request(bytes: &[u8]) -> Result<Option<Request>> {
    let Some(head_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
        if bytes.len() > MAX_HEAD {
            return Err(usage_error("the request headers are too large"));
        }
        return Ok(None);
    };
    if head_end > MAX_HEAD {
        return Err(usage_error("the request headers are too large"));
    }
    let head = std::str::from_utf8(&bytes[..head_end])
        .map_err(|_| usage_error("the request headers are not text"))?;
    let mut lines = head.split("\r\n");
    let (method, target) = request_line(lines.next().unwrap_or(""))?;
    let (raw_path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };
    if !raw_path.starts_with('/') || raw_path.to_ascii_lowercase().contains("%2f") {
        return Err(usage_error("the request target is not a path"));
    }
    let path = percent_decode(raw_path, false)?;
    let query = parse_query(raw_query)?;
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(usage_error("a header line has no colon"));
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(usage_error("a header name is not valid"));
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Err(usage_error("chunked request bodies are not supported"));
    }
    let lengths: Vec<&str> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.as_str())
        .collect();
    let length = match lengths.as_slice() {
        [] => 0,
        [one] if !one.is_empty() && one.bytes().all(|byte| byte.is_ascii_digit()) => one
            .parse::<usize>()
            .map_err(|_| usage_error("Content-Length is too large"))?,
        _ => return Err(usage_error("Content-Length must be one whole number")),
    };
    if length > MAX_BODY {
        return Err(usage_error("the request body is over 1 MiB"));
    }
    let start = head_end + 4;
    if bytes.len() < start + length {
        return Ok(None);
    }
    Ok(Some(Request {
        method,
        path,
        query,
        headers,
        body: bytes[start..start + length].to_vec(),
    }))
}

/// Where a request goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// An embedded file, by its path in `assets::ASSETS`.
    Asset(&'static str),
    /// `POST /api/<command>` with one of `API_COMMANDS`.
    Api(String),
    /// `GET /picture/<game>/<entry>`.
    Picture {
        game: String,
        entry: String,
    },
    /// No token, or a wrong one (compared in constant time).
    Forbidden,
    NotFound,
}

/// Route `request`. The initial page supplies the token; other requests check the header,
/// or the `token` query for GET only. Then `/` and `/index.html` are the page, `GET /<file>` is one of the
/// front end's other files, `POST /api/<command>` runs a command and `GET /picture/<game>/<entry>`
/// (with or without a file segment) is a picture. Pure.
pub fn route(request: &Request, token: &str) -> Route {
    // A token-bearing document must only be readable through the loopback origin, including
    // when a hostile site's DNS changes to loopback after its page has loaded.
    if !header(request, "Host").is_some_and(|host| {
        host == "127.0.0.1"
            || host.strip_prefix("127.0.0.1:").is_some_and(|port| {
                !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
            })
    }) {
        return Route::Forbidden;
    }
    // The initial document is the sole unauthenticated request. It injects the token into the
    // page without putting it in the browser URL or in the browser launch arguments.
    if request.method == "GET"
        && (request.path == "/" || request.path == "/index.html")
        && query_value(request, "token").is_none()
        && header(request, TOKEN_HEADER).is_none()
    {
        // The page carries the token, so only the user's own top-level navigation may get it:
        // not a frame, an embed or a request another site started. A page cannot forge the
        // `Sec-Fetch-*` headers; a client that sends none (curl, an old browser) is not a
        // cross-site page, and `frame-ancestors` / `X-Frame-Options` still stop it being framed.
        let own_navigation = header(request, "Sec-Fetch-Site")
            .is_none_or(|site| matches!(site, "none" | "same-origin"))
            && header(request, "Sec-Fetch-Dest").is_none_or(|dest| dest == "document");
        return if own_navigation {
            Route::Asset("index.html")
        } else {
            Route::Forbidden
        };
    }
    let given = header(request, TOKEN_HEADER).or_else(|| {
        (request.method == "GET")
            .then(|| query_value(request, "token"))
            .flatten()
    });
    if !given.is_some_and(|given| same_token(given, token)) {
        return Route::Forbidden;
    }
    let path = request.path.as_str();
    match request.method.as_str() {
        "GET" if path == "/" || path == "/index.html" => Route::Asset("index.html"),
        "GET" => match asset_named(path) {
            Some(name) => Route::Asset(name),
            None => match path.strip_prefix("/picture/") {
                Some(rest) => picture_route(rest),
                None => Route::NotFound,
            },
        },
        "POST" => match path.strip_prefix("/api/") {
            Some(command) if API_COMMANDS.contains(&command) => Route::Api(command.to_string()),
            _ => Route::NotFound,
        },
        _ => Route::NotFound,
    }
}

/// The embedded file that `path` names (`/app.js`), other than the page itself.
fn asset_named(path: &str) -> Option<&'static str> {
    let name = path.strip_prefix('/')?;
    assets::ASSETS
        .iter()
        .find(|entry| entry.0 != "index.html" && entry.0 == name)
        .map(|entry| entry.0)
}

/// Inject the token for the front end and its asset requests. The opened URL has no token.
pub fn served_page(token: &str, html: &[u8]) -> Vec<u8> {
    let mut page = String::from_utf8_lossy(html).into_owned();
    if page.contains("</head>") {
        page = page.replace(
            "</head>",
            &format!("<meta name=\"save-relay-token\" content=\"{token}\"></head>"),
        );
    }
    for file in ["app.js", "app.css"] {
        page = page.replace(
            &format!("\"./{file}\""),
            &format!("\"./{file}?token={token}\""),
        );
    }
    page.into_bytes()
}

/// One API call as the command line runs it: its arguments and what goes to its standard input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiCall {
    pub argv: Vec<String>,
    /// Empty, or a Dropbox sign-in code and a newline (`setup --finish`); wiped when dropped.
    pub stdin: zeroize::Zeroizing<Vec<u8>>,
}

/// The command-line arguments for an API call: `<command>` with its fields as flags
/// (`{"game":"g","entry":"e"}` for `restore` -> `["restore","g","e","--json"]`), always ending
/// in `--json`. The mirror commands run a two-word command (`mirror-status` ->
/// `["mirror","status","--json"]`). An empty body is `{}`. A field the command does not take, or
/// a missing one, is `Error::Usage`; so is a Nextcloud setup, a setup with neither or both of
/// `no-browser` and `finish`, and any command not in `API_COMMANDS`. `api_call` also gives the
/// standard input.
pub fn api_args(command: &str, body: &[u8]) -> Result<Vec<String>> {
    api_call(command, body).map(|call| call.argv)
}

/// `api_args` with the standard input: a Dropbox `setup` with `finish` takes the typed `code`
/// field, which goes to standard input (first line), never into the arguments.
pub fn api_call(command: &str, body: &[u8]) -> Result<ApiCall> {
    if !API_COMMANDS.contains(&command) {
        return Err(usage_error(format!("'{command}' is not a panel command")));
    }
    let mut fields = body_fields(body)?;
    let code = if command == "setup" {
        fields.remove("code")
    } else {
        None
    };
    let (positionals, flags) = fields_of(command);
    if let Some(key) = fields
        .keys()
        .find(|key| !positionals.contains(&key.as_str()) && !flags.contains(&key.as_str()))
    {
        return Err(usage_error(format!("{command} does not take '{key}'")));
    }
    let stdin = if command == "setup" {
        check_setup(&fields, code.as_ref())?
    } else {
        Vec::new()
    };
    let mut argv = command_words(command);
    for name in positionals {
        if *name == "app-ids" {
            if let Some(Value::Array(values)) = fields.get(*name) {
                for value in values {
                    let app_id = value
                        .as_u64()
                        .filter(|id| (1..=u64::from(u32::MAX)).contains(id))
                        .ok_or_else(|| {
                            usage_error("app-ids must contain only positive whole numbers")
                        })?;
                    argv.push(app_id.to_string());
                }
            } else if fields.contains_key(*name) {
                return Err(usage_error("app-ids must be an array of whole numbers"));
            }
            continue;
        }
        let text = match (*name, fields.get(*name)) {
            ("appid", Some(Value::String(_))) if command == "launch-option" => {
                return Err(usage_error("appid must be a whole number"));
            }
            ("appid", Some(Value::Number(number))) => number
                .as_u64()
                .filter(|appid| (1..=u64::from(u32::MAX)).contains(appid))
                .map(|appid| appid.to_string())
                .ok_or_else(|| usage_error("appid must be a whole number"))?,
            (_, Some(Value::String(text))) => text.clone(),
            _ => return Err(usage_error(format!("{command} needs {name}"))),
        };
        check_value(name, &text)?;
        argv.push(text);
    }
    for name in flags {
        let Some(value) = fields.get(*name) else {
            continue;
        };
        if *name == "slot" {
            let slot = match value {
                Value::Number(number) => number
                    .as_u64()
                    .filter(|slot| (1..=10).contains(slot))
                    .ok_or_else(|| usage_error("slot must be a whole number from 1 to 10"))?,
                _ => return Err(usage_error("'slot' has the wrong type")),
            };
            argv.push("--slot".to_string());
            argv.push(slot.to_string());
            continue;
        }
        match value {
            Value::Bool(on) if SWITCHES.contains(name) => {
                if *on {
                    argv.push(format!("--{name}"));
                }
            }
            Value::String(text) if !SWITCHES.contains(name) => {
                if *name == "current" {
                    if text.contains('\n') || text.contains('\r') || text.contains('\0') {
                        return Err(usage_error(
                            "'current' must be single-line text without NUL",
                        ));
                    }
                    argv.push(format!("--current={text}"));
                } else {
                    check_value(name, text)?;
                    argv.push(format!("--{name}"));
                    argv.push(text.clone());
                }
            }
            _ => return Err(usage_error(format!("'{name}' has the wrong type"))),
        }
    }
    argv.push("--json".to_string());
    Ok(ApiCall {
        argv,
        stdin: zeroize::Zeroizing::new(stdin),
    })
}

/// One HTTP/1.1 answer: status line, `Content-Type`, `Content-Length`,
/// `Cache-Control: no-store`, the anti-framing headers (`X-Frame-Options: DENY` and
/// `Content-Security-Policy: frame-ancestors 'none'`, on every answer), `X-Content-Type-Options:
/// nosniff`, `Referrer-Policy: no-referrer`, `Connection: close`, then the body.
pub fn response(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors 'none'\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

/// Runs one command line (the arguments after the program name) and returns its exit code and
/// stdout, given what goes to its standard input; `cli::run` behind a closure.
pub type RunCommand = dyn Fn(&[String], &[u8]) -> (i32, Vec<u8>) + Sync;

/// Listen on `127.0.0.1:<port>` (any free port when `None`), announce the URL without a token
/// (`api::PanelData`: printed as the `--json` envelope or as text by the caller) through
/// `announce`, open it unless `open` is false, and answer requests on separate threads until the
/// process is stopped. `run` runs one command line and returns (exit code, its stdout);
/// `cli::run` passes itself. Only returns with an error (the port is taken, no random bytes).
pub fn serve(
    port: Option<u16>,
    open: bool,
    announce: &dyn Fn(&PanelData),
    run: &RunCommand,
) -> Result<()> {
    let wanted = port.unwrap_or(0);
    let listener = TcpListener::bind(("127.0.0.1", wanted))
        .map_err(|error| Error::Io(format!("cannot listen on 127.0.0.1:{wanted}: {error}")))?;
    let bound = listener
        .local_addr()
        .map_err(|error| Error::Io(error.to_string()))?
        .port();
    let token = token_from_bytes(&oauth::random_bytes()?);
    let url = format!("http://127.0.0.1:{bound}/");
    announce(&PanelData {
        url: url.clone(),
        port: bound,
    });
    if open {
        // The URL is already printed, so a browser that does not open is not an error.
        let _ = oauth::open_browser(&url);
    }
    let active = Arc::new(AtomicUsize::new(0));
    thread::scope(|scope| {
        for stream in listener.incoming().flatten() {
            match ConnectionPermit::try_acquire(&active) {
                Some(permit) => {
                    let token = &token;
                    scope.spawn(move || {
                        let _permit = permit;
                        handle_connection(stream, token, run);
                    });
                }
                None => reject_busy(stream),
            }
        }
    });
    Ok(())
}

struct ConnectionPermit(Arc<AtomicUsize>);

impl ConnectionPermit {
    fn try_acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        let mut count = active.load(Ordering::Acquire);
        loop {
            if count >= MAX_CONNECTIONS {
                return None;
            }
            match active.compare_exchange_weak(
                count,
                count + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(Arc::clone(active))),
                Err(observed) => count = observed,
            }
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn reject_busy(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(BUSY_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let deadline = Instant::now() + BUSY_READ_TIMEOUT;
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    while received.len() <= MAX_HEAD && Instant::now() < deadline {
        match parse_request(&received) {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {}
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => received.extend_from_slice(&chunk[..read]),
        }
    }
    let _ = write_answer(&mut stream, (503, TEXT, b"the panel is busy".to_vec()));
    let _ = stream.shutdown(Shutdown::Write);
}

fn handle_connection(mut stream: TcpStream, token: &str, run: &RunCommand) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    // A command that panics is this request's 500; the accept loop and other requests continue.
    let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle(&mut stream, token, run)
    }));
    if handled.is_err() {
        let _ = write_answer(
            &mut stream,
            (500, TEXT, b"the command failed unexpectedly".to_vec()),
        );
    }
}

/// What a request is answered with: status, content type, body.
type Answer = (u16, &'static str, Vec<u8>);

/// Read one request from `stream`, answer it and close the connection.
fn handle(stream: &mut TcpStream, token: &str, run: &RunCommand) -> std::io::Result<()> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut received = Vec::new();
    let mut chunk = [0u8; 8192];
    let request = loop {
        match parse_request(&received) {
            Ok(Some(request)) => break request,
            Ok(None) => {}
            Err(error) => {
                return write_answer(stream, (400, TEXT, error.to_string().into_bytes()));
            }
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return write_answer(stream, (400, TEXT, b"the request ended early".to_vec()));
        }
        received.extend_from_slice(&chunk[..read]);
    };
    write_answer(stream, answer(&request, token, run))
}

fn write_answer(
    stream: &mut TcpStream,
    (status, content_type, body): Answer,
) -> std::io::Result<()> {
    stream.write_all(&response(status, content_type, &body))?;
    stream.flush()
}

fn answer(request: &Request, token: &str, run: &RunCommand) -> Answer {
    match route(request, token) {
        Route::Asset(name) => match assets::ASSETS.iter().find(|entry| entry.0 == name) {
            Some(entry) if name == "index.html" => (200, entry.2, served_page(token, entry.1)),
            Some(entry) => (200, entry.2, entry.1.to_vec()),
            None => (404, TEXT, b"not found".to_vec()),
        },
        Route::Api(command) => api_answer(&command, &request.body, run),
        Route::Picture { game, entry } => match picture_bytes(&game, &entry, run) {
            Some((kind, bytes)) => (200, kind.mime(), bytes),
            None => (404, TEXT, b"no picture".to_vec()),
        },
        Route::Forbidden => (403, TEXT, b"forbidden".to_vec()),
        Route::NotFound => (404, TEXT, b"not found".to_vec()),
    }
}

fn api_answer(command: &str, body: &[u8], run: &RunCommand) -> Answer {
    let call = match api_call(command, body) {
        Ok(call) => call,
        Err(error) => return (400, JSON, api::failure(command, &error).into_bytes()),
    };
    let (_, stdout) = run(&call.argv, &call.stdin);
    if serde_json::from_slice::<Value>(&stdout).is_ok() {
        (200, JSON, stdout)
    } else {
        let error = Error::Server("the command did not print an envelope".into());
        (500, JSON, api::failure(command, &error).into_bytes())
    }
}

/// A save card's picture, when the command wrote one that `card::check_picture` accepts. The
/// command writes into a fresh folder under the temporary directory, which is removed here.
struct TempDir(PathBuf);

impl TempDir {
    fn create() -> Option<Self> {
        let random = oauth::random_bytes().ok()?;
        let folder = std::env::temp_dir().join(format!(
            "save-relay-panel-{}",
            oauth::base64url(&random[..12])
        ));
        fs::create_dir(&folder).ok()?;
        Some(Self(folder))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn picture_bytes(
    game: &str,
    entry: &str,
    run: &RunCommand,
) -> Option<(card::PictureKind, Vec<u8>)> {
    let folder = TempDir::create()?;
    let out = folder.path().join("picture");
    // The picture GET route has already validated these identifiers. This internal command
    // is deliberately separate from the public POST allowlist.
    let argv = vec![
        "picture".to_string(),
        game.to_string(),
        entry.to_string(),
        "--out".to_string(),
        out.to_string_lossy().into_owned(),
        "--json".to_string(),
    ];
    let (code, _) = run(&argv, &[]);
    if code != 0 {
        return None;
    }
    let bytes = fs::read(&out).ok()?;
    let kind = card::check_picture(&bytes).ok()?;
    Some((kind, bytes))
}

/// `<game>/<entry>` or `<game>/<entry>/<file>` after `/picture/`.
fn picture_route(rest: &str) -> Route {
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [game, entry] | [game, entry, _]
            if crate::manifest::check_id(game).is_ok() && valid_id(entry) =>
        {
            Route::Picture {
                game: game.to_string(),
                entry: entry.to_string(),
            }
        }
        _ => Route::NotFound,
    }
}

fn valid_id(text: &str) -> bool {
    !text.is_empty() && !text.starts_with('-') && !text.contains('\0')
}

fn usage_error(message: impl Into<String>) -> Error {
    Error::Usage(message.into())
}

fn request_line(line: &str) -> Result<(String, &str)> {
    let mut parts = line.split(' ');
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if parts.next().is_some()
        || method.is_empty()
        || target.is_empty()
        || version != "HTTP/1.1"
        || !method.bytes().all(|byte| byte.is_ascii_uppercase())
    {
        return Err(usage_error("the request line is not HTTP/1.1"));
    }
    Ok((method.to_string(), target))
}

fn parse_query(text: &str) -> Result<Vec<(String, String)>> {
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| -> Result<(String, String)> {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((percent_decode(key, true)?, percent_decode(value, true)?))
        })
        .collect()
}

/// Percent-decode a path (`plus_is_space` false) or a query part (true). A bad escape or bytes
/// that are not UTF-8 are `Error::Usage`.
fn percent_decode(text: &str, plus_is_space: bool) -> Result<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = bytes.get(index + 1).and_then(|byte| hex_value(*byte));
                let low = bytes.get(index + 2).and_then(|byte| hex_value(*byte));
                match (high, low) {
                    (Some(high), Some(low)) => out.push(high * 16 + low),
                    _ => return Err(usage_error("the request has a bad percent-escape")),
                }
                index += 3;
            }
            b'+' if plus_is_space => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| usage_error("the request is not UTF-8"))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn query_value<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .query
        .iter()
        .find(|(key, _)| key.as_str() == name)
        .map(|(_, value)| value.as_str())
}

/// Compares every byte, so the time taken does not show how much of a guess was right.
fn same_token(given: &str, token: &str) -> bool {
    let (given, token) = (given.as_bytes(), token.as_bytes());
    given.len() == token.len()
        && given
            .iter()
            .zip(token)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

fn body_fields(body: &[u8]) -> Result<serde_json::Map<String, Value>> {
    if body.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => Err(usage_error("the body must be a JSON object")),
        Err(error) => Err(usage_error(format!("the body is not JSON: {error}"))),
    }
}

/// The first words of a command's command line: most commands are one word, but the panel's
/// mirror commands (`mirror-status`, `mirror-sync`) run the two-word `save-relay mirror ...`.
fn command_words(command: &str) -> Vec<String> {
    match command {
        "mirror-status" => vec!["mirror".to_string(), "status".to_string()],
        "mirror-sync" => vec!["mirror".to_string(), "sync".to_string()],
        _ => vec![command.to_string()],
    }
}

/// The positional fields and the flag fields of each command.
fn fields_of(command: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match command {
        "history" => (&["game"], &["slot"]),
        "status" => (&["game"], &["slot"]),
        "pull" => (&["game"], &["anyway", "slot"]),
        "restore" => (&["game", "entry"], &["slot"]),
        "answer" => (&["game", "answer"], &["slot"]),
        "steam-games" => (&[], &["refresh"]),
        "install-wrap" => (&["app-ids"], &["remove"]),
        "launch-option" => (&["appid"], &["remove", "current"]),
        "setup" => (&[], &["service", "no-browser", "finish"]),
        _ => (&[], &[]),
    }
}

/// A panel setup starts Google Drive or Dropbox sign-in with `no-browser`, or completes it with
/// `finish`; a Dropbox finish needs the `code` Dropbox showed, returned as the standard input.
/// Supplying a Nextcloud password requires the terminal.
fn check_setup(fields: &serde_json::Map<String, Value>, code: Option<&Value>) -> Result<Vec<u8>> {
    match fields.get("service").and_then(Value::as_str) {
        Some("gdrive" | "dropbox") => {}
        Some("nextcloud") => {
            return Err(usage_error(
                "the Nextcloud password is read from standard input: run `save-relay setup` in a terminal",
            ));
        }
        _ => return Err(usage_error("setup needs service gdrive or dropbox")),
    }
    let start = fields.get("no-browser") == Some(&Value::Bool(true));
    let finish = fields.get("finish") == Some(&Value::Bool(true));
    if start == finish {
        return Err(usage_error(
            "setup from the panel needs no-browser (it never opens a browser itself) or finish, not both",
        ));
    }
    let dropbox_finish = finish && fields.get("service") == Some(&Value::from("dropbox"));
    match (dropbox_finish, code) {
        (false, None) => Ok(Vec::new()),
        (false, Some(_)) => Err(usage_error(
            "'code' is only for finishing a Dropbox sign-in",
        )),
        (true, Some(Value::String(text))) => {
            let text = text.trim();
            if text.is_empty() || text.len() > MAX_CODE || text.contains(['\n', '\r', '\0']) {
                return Err(usage_error(
                    "'code' must be the one-line code Dropbox shows",
                ));
            }
            Ok(format!("{text}\n").into_bytes())
        }
        (true, _) => Err(usage_error(
            "finishing a Dropbox sign-in needs the code Dropbox shows",
        )),
    }
}

fn check_value(name: &str, text: &str) -> Result<()> {
    if name == "game" && crate::manifest::check_id(text).is_err() {
        return Err(usage_error("invalid <game> id"));
    }
    if text.is_empty() || text.starts_with('-') || text.contains('\0') {
        return Err(usage_error(format!("'{name}' is not a valid value")));
    }
    Ok(())
}
