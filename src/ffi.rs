//! The C interface for Android and iOS apps that embed save-relay (feature `ffi`, header
//! `include/save_relay.h`). It is a thin door over the CLI's own `run_with_net` with `--json`:
//! every function builds the same arguments a launcher would pass, runs the same code, and
//! returns the same one-line envelope (docs/code-map.md, API shape). There is no second JSON
//! shape.
//!
//! The app supplies what the core takes from the platform, through `SaveRelayHost`, once, with
//! `save_relay_init`:
//! - its folders (`PathVars`: home, data, config, documents);
//! - its credential store (`cred_get`, `cred_set`, `cred_delete`): the only place a password or
//!   token is ever written;
//! - its network (`http`): one callback that sends a request and hands the answer back through
//!   `save_relay_http_respond`, so the core needs no TLS or system library here.
//!
//! Every `*mut c_char` returned is freed with `save_relay_free`. A null pointer or text that is
//! not UTF-8 gives an error envelope, and no panic crosses the boundary.

use crate::api;
use crate::cli::{self, Args, Command};
use crate::clients::{self, Client, ClientSet};
use crate::creds::{CredentialStore, Secret};
use crate::error::{Error, Result};
use crate::game_files::{self, GameFilesManifest};
use crate::gamefiles::{self, engine, GameSource, Progress, State};
use crate::http::{answer_too_large, format_header_lines, Request, Response, Transport};
use crate::local::{Config, GameRecord, LocalStore, MirrorConfig};
use crate::manifest::Manifest;
use crate::oauth::{self, PlatformSignIn};
use crate::platform::{AppDirs, PathVars, Platform};
use crate::remote::{MemoryRemote, Precondition, ReadSeek, Remote, RemoteEntry};
use crate::service::{self, Service};
use crate::session::{
    self, Blocked, BlockedAnswer, Conflict, Connector, Controller, HeldAnswer, PlayState, Prompt,
    SignInAnswer, SignInForm, Start, SyncNow, SyncNowSlot, SyncReady, TransportConnector,
};
use crate::stamp;
use crate::sync::{Game, Resolve};
use crate::threeds::tie;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

/// The largest secret `cred_get` may hand back (a refresh token is a few hundred bytes).
const MAX_SECRET: usize = 16 * 1024;

type CredGet =
    unsafe extern "C" fn(*mut c_void, *const c_char, *mut u8, usize, *mut usize) -> c_int;
type CredSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type CredDelete = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
type HttpSend =
    unsafe extern "C" fn(*mut c_void, *const SaveRelayHttpRequest, *mut SaveRelayHttpSink) -> c_int;

/// Host prompt callback for `save_relay_session_before_game`: receives a NUL-terminated UTF-8 JSON
/// prompt request (valid only during the call), blocks until the player answers, and returns a
/// `malloc`-allocated NUL-terminated UTF-8 JSON reply (`{"answer":"..."}`) that save-relay wipes
/// and frees with `free`, or null when the UI cannot be reached.
pub type SaveRelayAskFn = Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char>;

extern "C" {
    /// C allocator `free` used to release `malloc`-allocated prompt replies after zero-wiping them.
    fn free(pointer: *mut c_void);
}

/// What the app supplies (`save_relay_init`). Text pointers are copied during the call.
#[repr(C)]
pub struct SaveRelayHost {
    /// Passed back to every callback.
    pub user_data: *mut c_void,
    pub home: *const c_char,
    pub data: *const c_char,
    pub config: *const c_char,
    /// May be null.
    pub documents: *const c_char,
    /// Write the secret for `account` into `buf` (at most `cap` bytes), its length into `*len`;
    /// return 0 when found, 1 when there is none, anything else for a failure.
    pub cred_get: Option<CredGet>,
    /// Store (or replace) `secret` under `account`; 0 on success.
    pub cred_set: Option<CredSet>,
    /// Remove `account` (a missing one is success); 0 on success.
    pub cred_delete: Option<CredDelete>,
    /// Send `request`; call `save_relay_http_respond(sink, ...)` with the answer, whatever its
    /// status, and return 0. Return nonzero for a connection, DNS, TLS or timeout failure.
    /// Do not follow redirects: hand over a 3xx answer as it is, `Location` header included. The
    /// library judges every hop itself and cannot see one the callback followed.
    pub http: Option<HttpSend>,
}

/// One HTTP request for the app's `http` callback. Pointers are valid only during the call.
#[repr(C)]
pub struct SaveRelayHttpRequest {
    pub method: *const c_char,
    pub url: *const c_char,
    /// `Name: value` lines, each ended by `\n`.
    pub headers: *const c_char,
    pub body: *const u8,
    pub body_len: usize,
    /// Read at most this many bytes plus one; 0 means no bound. A longer answer is still handed
    /// to `save_relay_http_respond`, which refuses it as too large (not a connection failure).
    pub max_response_bytes: usize,
}

/// Where the app's `http` callback puts the answer (`save_relay_http_respond`). Opaque.
pub struct SaveRelayHttpSink {
    response: Option<Response>,
    /// The request's `max_response_bytes`: a longer answer is refused before it is copied.
    max_response_bytes: Option<usize>,
    /// The app handed over an answer longer than `max_response_bytes` (refused, not copied).
    too_large: bool,
}

struct Host {
    user_data: usize,
    vars: PathVars,
    cred_get: CredGet,
    cred_set: CredSet,
    cred_delete: CredDelete,
    http: HttpSend,
    /// Tests: a remote used instead of connecting through `http`.
    remote: Option<Arc<dyn Remote + Send + Sync>>,
    /// Tests: a transport used instead of the app's `http` callback (the app is never asked).
    transport: Option<Arc<dyn Transport + Send + Sync>>,
    /// The build's app registrations; tests may pass their own.
    clients: ClientSet,
    /// Per-game play session state for `save_relay_session_*` (#514).
    /// Shared with the host a later `save_relay_init` for the same folders installs (#866).
    sessions: Arc<Mutex<BTreeMap<String, Arc<GameSession>>>>,
}

/// A platform browser sign-in (`save_relay_sign_in_start`) waiting for the app's redirect.
static SIGN_IN: Mutex<Option<PendingSignIn>> = Mutex::new(None);

struct PendingSignIn {
    sign_in: PlatformSignIn,
    device: Option<String>,
    root: String,
    /// True for `save_relay_mirror_sign_in_start`: the finish writes `mirror.json`, not
    /// `config.json` (X10, #719).
    mirror: bool,
}

/// The transport the core talks through: a test's, or the app's `http` callback.
fn transport_for(host: &Arc<Host>) -> Arc<dyn Transport> {
    match &host.transport {
        Some(transport) => {
            let transport: Arc<dyn Transport> = transport.clone();
            transport
        }
        None => Arc::new(HostTransport(host.clone())),
    }
}

static HOST: Mutex<Option<Arc<Host>>> = Mutex::new(None);

thread_local! {
    /// Tests only: the host this thread installed through `init_with_remote` or `init_with_net`.
    /// `host()` prefers it over the process-wide `HOST`, so tests that run at once never see each
    /// other's callbacks, folders or credential store. `save_relay_init` never sets it (and
    /// clears the calling thread's), so an app's threads all use the latest host (#866).
    static THREAD_HOST: RefCell<Option<Arc<Host>>> = const { RefCell::new(None) };
}

fn host() -> Result<Arc<Host>> {
    if let Some(host) = THREAD_HOST.with(|slot| slot.borrow().clone()) {
        return Ok(host);
    }
    HOST.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .ok_or_else(|| Error::Usage("save_relay_init has not been called".into()))
}

/// A required text argument: null or not UTF-8 is `Error::Usage`.
unsafe fn text<'a>(pointer: *const c_char, what: &str) -> Result<&'a str> {
    if pointer.is_null() {
        return Err(Error::Usage(format!("{what} is null")));
    }
    CStr::from_ptr(pointer)
        .to_str()
        .map_err(|_| Error::Usage(format!("{what} is not valid UTF-8")))
}

unsafe fn optional_text<'a>(pointer: *const c_char, what: &str) -> Result<Option<&'a str>> {
    if pointer.is_null() {
        Ok(None)
    } else {
        text(pointer, what).map(Some)
    }
}

fn c_string(value: &str, what: &str) -> Result<CString> {
    CString::new(value).map_err(|_| Error::Usage(format!("{what} contains a NUL byte")))
}

struct HostCreds(Arc<Host>);

impl CredentialStore for HostCreds {
    fn get(&self, account: &str) -> Result<Option<Secret>> {
        let account = c_string(account, "account")?;
        // The app's secret lands here: wiped when this returns (K8).
        let mut buffer = Zeroizing::new(vec![0u8; MAX_SECRET]);
        let mut length = 0usize;
        // SAFETY: the app's callback gets a buffer of the capacity it is told.
        let status = unsafe {
            (self.0.cred_get)(
                self.0.user_data as *mut c_void,
                account.as_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut length,
            )
        };
        match status {
            0 if length <= buffer.len() => match std::str::from_utf8(&buffer[..length]) {
                Ok(value) => Ok(Some(Secret::new(value))),
                Err(_) => Err(Error::Credentials(
                    "the credential store gave non-UTF-8".into(),
                )),
            },
            0 => Err(Error::Credentials("the stored secret is too large".into())),
            1 => Ok(None),
            _ => Err(Error::Credentials("the credential store failed".into())),
        }
    }

    fn set(&self, account: &str, secret: &Secret) -> Result<()> {
        let account = c_string(account, "account")?;
        let raw = secret.expose();
        if raw.contains('\0') {
            return Err(Error::Usage("secret contains a NUL byte".into()));
        }
        // The NUL-terminated copy the app reads: pre-sized so it never reallocates, and wiped as
        // soon as the callback returns or on unwind (K8).
        let mut value = Zeroizing::new(String::with_capacity(raw.len() + 1));
        value.push_str(raw);
        value.push('\0');
        // SAFETY: both pointers are NUL-terminated and live through the call.
        let status = unsafe {
            (self.0.cred_set)(
                self.0.user_data as *mut c_void,
                account.as_ptr(),
                value.as_ptr().cast::<c_char>(),
            )
        };
        drop(value);
        if status == 0 {
            Ok(())
        } else {
            Err(Error::Credentials(
                "the app's cred_set callback failed".into(),
            ))
        }
    }

    fn delete(&self, account: &str) -> Result<()> {
        let account = c_string(account, "account")?;
        // SAFETY: the pointer is NUL-terminated and lives through the call.
        let status =
            unsafe { (self.0.cred_delete)(self.0.user_data as *mut c_void, account.as_ptr()) };
        if status == 0 {
            Ok(())
        } else {
            Err(Error::Credentials("the credential store failed".into()))
        }
    }

    fn kind(&self) -> &'static str {
        "host-app"
    }
}

struct HostTransport(Arc<Host>);

/// `format_header_lines` with the trailing NUL `SaveRelayHttpRequest` needs, pushed into the
/// byte it leaves spare (K8).
fn c_header_lines(headers: &[(String, String)]) -> Zeroizing<String> {
    let mut lines = format_header_lines(headers);
    lines.push('\0');
    lines
}

impl Transport for HostTransport {
    fn send(&self, request: &Request) -> Result<Response> {
        let bad = |what: &str| Error::Unreachable(format!("request {what} is not sendable"));
        let method = c_string(&request.method, "method").map_err(|_| bad("method"))?;
        let url = c_string(&request.url, "url").map_err(|_| bad("url"))?;
        if request
            .headers
            .iter()
            .any(|(name, value)| name.contains('\0') || value.contains('\0'))
        {
            return Err(bad("headers"));
        }
        // Headers may carry Authorization: pre-sized so pushing never reallocates an unwiped
        // prefix, NUL-terminated in place, and wiped once the callback returns (K8).
        let lines = c_header_lines(&request.headers);
        let native = SaveRelayHttpRequest {
            method: method.as_ptr(),
            url: url.as_ptr(),
            headers: lines.as_ptr().cast::<c_char>(),
            body: request.body.as_ptr(),
            body_len: request.body.len(),
            max_response_bytes: request.max_response_bytes.unwrap_or(0),
        };
        let mut sink = SaveRelayHttpSink {
            response: None,
            max_response_bytes: request.max_response_bytes,
            too_large: false,
        };
        // SAFETY: every pointer in `native` lives through the call.
        let status = unsafe { (self.0.http)(self.0.user_data as *mut c_void, &native, &mut sink) };
        drop(lines);
        // An answer past the bound is the same error the Rust transport gives, whatever the
        // callback returned: game files read it as `range_unsupported` (a whole file for a
        // range) or `manifest_invalid`, never as a dropped connection to retry.
        if sink.too_large {
            return Err(answer_too_large());
        }
        match (status, sink.response) {
            (0, Some(response)) => match request.max_response_bytes {
                Some(max) if response.body.len() > max => Err(answer_too_large()),
                _ => Ok(response),
            },
            (0, None) => Err(Error::Unreachable("the app gave no answer".into())),
            _ => Err(Error::Unreachable("the app's network call failed".into())),
        }
    }
}

/// The app's `http` callback hands its answer here. `headers` is `Name: value` lines (may be
/// null); `body` may be null with `body_len` 0. Returns 0, or 1 on invalid input or panic.
/// A `body_len` past the request's `max_response_bytes` is refused (1) before anything is read
/// and recorded as an answer that is too large, whatever the callback then returns.
///
/// # Safety
/// `sink` must be the pointer the callback received; `headers` a NUL-terminated string or null;
/// `body` valid for `body_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn save_relay_http_respond(
    sink: *mut SaveRelayHttpSink,
    status: u16,
    headers: *const c_char,
    body: *const u8,
    body_len: usize,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(sink) = sink.as_mut() else { return 1 };
        if sink.max_response_bytes.is_some_and(|max| body_len > max) {
            sink.too_large = true;
            return 1;
        }
        if (body.is_null() && body_len != 0) || body_len > isize::MAX as usize {
            return 1;
        }
        let headers = match optional_text(headers, "headers") {
            Ok(headers) => headers,
            Err(_) => return 1,
        };
        let mut response = Response::new(
            status,
            if body_len == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(body, body_len).to_vec()
            },
        );
        if let Some(headers) = headers {
            for line in headers.lines() {
                if let Some((name, value)) = line.split_once(':') {
                    response = response.header(name.trim(), value.trim());
                }
            }
        }
        // An app that answers twice: the first answer may carry tokens, so it is wiped (K8).
        if let Some(mut earlier) = sink.response.replace(response) {
            zeroize::Zeroize::zeroize(&mut earlier.body);
        }
        0
    }))
    .unwrap_or(1)
}

/// Run a closure for one command and turn any failure or panic into its error envelope.
fn guard(command: &str, body: impl FnOnce() -> Result<String>) -> *mut c_char {
    // The game-files commands tell the app what to do next (`error.class`).
    let failure = if command.starts_with("game-files") {
        api::failure_with_class
    } else {
        api::failure
    };
    let line = match catch_unwind(AssertUnwindSafe(body)) {
        Ok(Ok(line)) => line,
        Ok(Err(error)) => failure(command, &error),
        Err(_) => failure(command, &Error::Io("internal error".into())),
    };
    CString::new(line.replace('\0', ""))
        .unwrap_or_default()
        .into_raw()
}

fn build_host(
    native: &SaveRelayHost,
    remote: Option<Arc<dyn Remote + Send + Sync>>,
    transport: Option<Arc<dyn Transport + Send + Sync>>,
    clients: ClientSet,
) -> Result<Host> {
    // SAFETY: the app promises NUL-terminated strings (or null where allowed).
    let (home, data, config, documents) = unsafe {
        (
            text(native.home, "home")?,
            text(native.data, "data")?,
            text(native.config, "config")?,
            optional_text(native.documents, "documents")?,
        )
    };
    let missing = |what: &str| Error::Usage(format!("{what} callback is null"));
    Ok(Host {
        user_data: native.user_data as usize,
        vars: PathVars {
            home: PathBuf::from(home),
            data: PathBuf::from(data),
            config: PathBuf::from(config),
            documents: documents.map(PathBuf::from),
        },
        cred_get: native.cred_get.ok_or_else(|| missing("cred_get"))?,
        cred_set: native.cred_set.ok_or_else(|| missing("cred_set"))?,
        cred_delete: native.cred_delete.ok_or_else(|| missing("cred_delete"))?,
        http: native.http.ok_or_else(|| missing("http"))?,
        remote,
        transport,
        clients,
        sessions: Arc::default(),
    })
}

/// Make `host` the process-wide one, for every thread. With `keep_sessions`, a game that runs
/// under the replaced host keeps its play session when both hosts use the same folders, so its
/// final push still runs and clears the mark (#866).
fn install(mut host: Host, keep_sessions: bool) -> Result<Arc<Host>> {
    // The run slot is taken first (the order `claim_download` uses), so a download that holds
    // the old host can never overlap a replacement: its callbacks stay valid until it returns.
    let slot = lock(&DOWNLOAD);
    if slot.active.is_some() {
        return Err(Error::Busy(
            "a game-file download is running; cancel it and wait for it to return before \
             calling save_relay_init again"
                .into(),
        ));
    }
    let mut current = lock(&HOST);
    if let Some(replaced) = current.as_ref().filter(|_| keep_sessions) {
        if AppDirs::from_vars(&replaced.vars) == AppDirs::from_vars(&host.vars) {
            host.sessions = replaced.sessions.clone();
        }
    }
    let installed = Arc::new(host);
    *current = Some(installed.clone());
    drop(current);
    drop(slot);
    Ok(installed)
}

fn init_answer() -> String {
    api::success("init", &serde_json::json!({}))
}

/// Tell the library what the app supplies. Call once before any other function; a second call
/// replaces the first, on every thread; a game that is running keeps its play session when the
/// folders are the same. Returns an envelope (`command` "init", empty `data`).
///
/// # Safety
/// `host` must point to a valid `SaveRelayHost` whose text pointers are NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn save_relay_init(host: *const SaveRelayHost) -> *mut c_char {
    guard("init", || {
        let native = host
            .as_ref()
            .ok_or_else(|| Error::Usage("host is null".into()))?;
        install(build_host(native, None, None, ClientSet::shipped())?, true)?;
        THREAD_HOST.with(|slot| *slot.borrow_mut() = None);
        Ok(init_answer())
    })
}

/// `save_relay_init` for tests: sync through `remote` (a `MemoryRemote`) instead of connecting
/// through the app's `http` callback.
///
/// # Safety
/// As `save_relay_init`.
#[doc(hidden)]
pub unsafe fn init_with_remote(
    host: &SaveRelayHost,
    remote: Arc<dyn Remote + Send + Sync>,
) -> String {
    init_with_net(host, Some(remote), None, ClientSet::shipped())
}

/// `save_relay_init` for tests: sync through `remote` and, when given, send the core's requests
/// through `transport` instead of the app's `http` callback (the platform sign-in tests use a
/// fake service transport).
///
/// # Safety
/// As `save_relay_init`.
#[doc(hidden)]
pub unsafe fn init_with_net(
    host: &SaveRelayHost,
    remote: Option<Arc<dyn Remote + Send + Sync>>,
    transport: Option<Arc<dyn Transport + Send + Sync>>,
    clients: ClientSet,
) -> String {
    // Many tests run in one process: each starts with no play session of its own or another's.
    match build_host(host, remote, transport, clients).and_then(|host| install(host, false)) {
        Ok(installed) => {
            THREAD_HOST.with(|slot| *slot.borrow_mut() = Some(installed));
            init_answer()
        }
        Err(error) => api::failure("init", &error),
    }
}

/// Run `cli::run_with_net` with `--json` and return its envelope line. `password` is setup's,
/// given on the standard input the CLI reads it from, and goes nowhere else.
fn run_json(command: &str, args: Vec<String>, password: Option<String>) -> Result<String> {
    // Every copy of the password is wiped when this returns, the `host()` failure included (K8).
    let password = password.map(Zeroizing::new);
    run_json_with_host(command, host()?, args, password)
}

fn run_json_with_host(
    command: &str,
    host: Arc<Host>,
    args: Vec<String>,
    password: Option<Zeroizing<String>>,
) -> Result<String> {
    let store = LocalStore::new(AppDirs::from_vars(&host.vars));
    let creds = HostCreds(host.clone());
    let transport = transport_for(&host);
    let for_connect = transport.clone();
    let connect = move |server: &str, user: &str, secret: Secret| {
        cli::connect_with(server, user, secret, for_connect.clone())
    };
    let parsed = cli::parse(&args);
    let owned: Box<dyn Remote>;
    let remote: &dyn Remote = match (&host.remote, &parsed) {
        (Some(remote), _) => &**remote,
        (
            None,
            Ok(Args {
                command: Command::Setup { server, user, .. },
                ..
            }),
        ) => {
            let secret = Secret::new(
                password
                    .as_ref()
                    .map(|p| p.as_str().to_owned())
                    .unwrap_or_default(),
            );
            owned = connect(server, user, secret)?;
            &*owned
        }
        (None, Ok(parsed)) => {
            owned = cli::connect_before_via(&parsed.command, &store, &creds, &connect)?;
            &*owned
        }
        // `run_with_net` reports the parse error itself.
        (None, Err(_)) => {
            owned = Box::new(MemoryRemote::new());
            &*owned
        }
    };
    let net = cli::Net {
        transport: transport.clone(),
        open_browser: &|_| {
            Err(Error::SignInFailed(
                "sign-in through a browser is the app's job".into(),
            ))
        },
        clients: host.clients,
        game_mode: false,
        clock: crate::stamp::now,
    };
    // One exact allocation: `format!` would grow it and free smaller copies unwiped (K8).
    let mut stdin = std::io::Cursor::new(
        password
            .as_ref()
            .map(|p| crate::creds::line(p))
            .unwrap_or_default(),
    );
    let mut out = Vec::new();
    cli::run_with_net(
        &args,
        &mut stdin,
        &mut out,
        remote,
        &creds,
        &store,
        &host.vars,
        crate::stamp::now(),
        &net,
    );
    let line = String::from_utf8_lossy(&out).trim_end().to_string();
    if line.is_empty() {
        return Err(Error::Io(format!("{command} printed nothing")));
    }
    Ok(line)
}

/// Write the app's manifest JSON where the CLI reads a manifest file, and return the game id and
/// that file (no secrets are in a manifest).
fn stage_manifest(host: &Host, json: &str) -> Result<(String, PathBuf)> {
    let manifest = Manifest::from_json(json)?;
    let folder = AppDirs::from_vars(&host.vars).data.join("ffi");
    std::fs::create_dir_all(&folder)
        .map_err(|e| Error::Io(format!("cannot create {}: {e}", folder.display())))?;
    let path = folder.join(format!("{}.manifest.json", manifest.id));
    craft_atomic::atomic_write(&path, json.as_bytes())
        .map_err(|e| Error::Io(format!("cannot write {}: {e}", path.display())))?;
    Ok((manifest.id, path))
}

fn game_args(
    command: &str,
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    resolve: *const c_char,
    with_resolve: bool,
) -> Result<Vec<String>> {
    let host = host()?;
    // SAFETY: the app promises NUL-terminated strings or null; null is refused above.
    let (manifest_json, saves_dir, resolve) = unsafe {
        (
            text(manifest_json, "manifest_json")?,
            text(saves_dir, "saves_dir")?,
            optional_text(resolve, "resolve")?,
        )
    };
    let (id, path) = stage_manifest(&host, manifest_json)?;
    let mut args = vec![
        command.to_string(),
        id,
        "--manifest".into(),
        path.to_string_lossy().into_owned(),
        "--saves-dir".into(),
        saves_dir.to_string(),
    ];
    if let Some(resolve) = resolve.filter(|_| with_resolve) {
        if !matches!(resolve, "keep-server" | "keep-local") {
            return Err(Error::Usage(format!(
                "unknown --resolve '{resolve}': use keep-server or keep-local"
            )));
        }
        args.push("--resolve".into());
        args.push(resolve.to_string());
    }
    args.push("--json".into());
    Ok(args)
}

/// Pull `manifest_json`'s game into `saves_dir`. `resolve` is null, `"keep-server"` or
/// `"keep-local"` (the answer to a `conflict`). Returns the `--json` envelope (`pull`).
///
/// # Safety
/// Each pointer is null (refused, except `resolve`) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_pull(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    resolve: *const c_char,
) -> *mut c_char {
    guard("pull", || {
        let args = game_args("pull", manifest_json, saves_dir, resolve, true)?;
        run_json("pull", args, None)
    })
}

/// Push `saves_dir` for `manifest_json`'s game. Arguments and result as `save_relay_pull`.
///
/// # Safety
/// As `save_relay_pull`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_push(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    resolve: *const c_char,
) -> *mut c_char {
    guard("push", || {
        let args = game_args("push", manifest_json, saves_dir, resolve, true)?;
        run_json("push", args, None)
    })
}

/// A checkpoint push (owner ruling 2026-12-05: "Keep the lock until quit"): the saves of
/// `saves_dir` go up as `save_relay_push` sends them, but this device keeps its open-elsewhere
/// mark and its play session, because the game goes on. A phone app calls it when it goes to the
/// background; only `save_relay_push` (the real quit) clears the mark. Arguments and result as
/// `save_relay_push` (the envelope's command is `push`).
///
/// # Safety
/// As `save_relay_pull`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_checkpoint(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    resolve: *const c_char,
) -> *mut c_char {
    guard("push", || {
        let mut args = game_args("push", manifest_json, saves_dir, resolve, true)?;
        // Before the trailing `--json`.
        args.insert(args.len() - 1, "--checkpoint".into());
        run_json("push", args, None)
    })
}

/// Retry the open-elsewhere mark a checkpoint could not write back (#504). Call it on resume (the
/// app is back in front), before `save_relay_pull`, with the game id. When `save_relay_status`'s
/// `data.mark_waiting` is false it does nothing and touches no server. Returns the `--json`
/// envelope (`remark`); `data.outcome` is `nothing_to_do`, `kept`, `elsewhere` or `moved_on`.
///
/// # Safety
/// `game` is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_remark(game: *const c_char) -> *mut c_char {
    guard("remark", || {
        let game = text(game, "game")?;
        // The CLI's own check and words, before the id can be read as a flag.
        if crate::manifest::check_id(game).is_err() {
            return Err(Error::Usage("invalid <game> id".into()));
        }
        run_json(
            "remark",
            vec!["remark".into(), game.into(), "--json".into()],
            None,
        )
    })
}

/// Adds `"state":"done"` to a `push` success envelope's `data` object while leaving error
/// envelopes (`ok: false`) unchanged.
fn with_done_state(line: String) -> Result<String> {
    let mut envelope: serde_json::Value =
        serde_json::from_str(&line).map_err(|_| Error::Io("push returned invalid JSON".into()))?;
    if envelope.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        let data = envelope
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| Error::Io("push envelope data is not an object".into()))?;
        data.insert("state".into(), serde_json::Value::String("done".into()));
        return serde_json::to_string(&envelope)
            .map_err(|_| Error::Io("cannot serialize push envelope".into()));
    }
    Ok(line)
}

/// The final push of an app that is ending (an Android activity being destroyed, an iOS app in
/// `applicationWillTerminate`): `save_relay_push` on a worker thread, waited for at most
/// `timeout_ms` (more than 0), so the calling thread never hangs. Returns a `push` envelope
/// (`ok: true`) with `data.state`:
/// - `done`: the push finished within the bound; `data` also carries the normal `SyncReport`.
/// - `late`: still running past the bound; it goes on while the process lives, and its
///   push-waiting flag (raised before spawning) stays up until it finishes, so the next start
///   (`status`'s `push_waiting`) sees it and its `pull` sends the saves first.
/// - `taken`: another final push already holds the final-push claim (a new one is allowed once it
///   finishes).
///
/// Inner push failures within the bound and invalid arguments return the normal `push` error
/// envelope (`ok: false`). Ported from ACNH-Universal's `FinalPush::run_bounded` (#365).
///
/// # Safety
/// As `save_relay_pull`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_push_bounded(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    resolve: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    guard("push", || {
        if timeout_ms == 0 {
            return Err(Error::Usage("timeout_ms must be more than 0".into()));
        }
        let host = host()?;
        // Copied to owned strings here: the app frees its pointers when this returns.
        let (manifest_json, saves_dir, resolve) = (
            text(manifest_json, "manifest_json")?,
            text(saves_dir, "saves_dir")?,
            optional_text(resolve, "resolve")?,
        );
        let manifest = Manifest::from_json(manifest_json)?;
        let staged_path = AppDirs::from_vars(&host.vars)
            .data
            .join("ffi")
            .join(format!("{}.manifest.json", manifest.id));
        let mut args = vec![
            "push".to_string(),
            manifest.id.clone(),
            "--manifest".into(),
            staged_path.to_string_lossy().into_owned(),
            "--saves-dir".into(),
            saves_dir.to_string(),
        ];
        if let Some(resolve) = resolve {
            args.push("--resolve".into());
            args.push(resolve.to_string());
        }
        args.push("--json".into());
        cli::parse(&args)?;
        let prepare_host = host.clone();
        let game_id = manifest.id;
        match crate::session::run_bounded(
            std::time::Duration::from_millis(timeout_ms.into()),
            || {
                stage_manifest(&prepare_host, manifest_json)?;
                // Raise push-waiting synchronously before spawning so a short timeout or immediate
                // process termination never returns without the flag durably on disk.
                let store = LocalStore::new(AppDirs::from_vars(&prepare_host.vars));
                if store.load_config().ok().flatten().is_some() {
                    let _ = store.mark_push_waiting(&game_id, stamp::now());
                }
                Ok(())
            },
            move || run_json_with_host("push", host, args, None),
        )? {
            crate::session::Bounded::Done(line) => with_done_state(line),
            crate::session::Bounded::Late => Ok(api::success(
                "push",
                &serde_json::json!({
                    "state": "late",
                    "message": format!(
                        "the push did not finish within {timeout_ms} ms; it goes on while the app runs, and the saves stay marked waiting for the next start"
                    ),
                }),
            )),
            crate::session::Bounded::Taken => Ok(api::success(
                "push",
                &serde_json::json!({
                    "state": "taken",
                    "message": "a final push is already running",
                }),
            )),
        }
    })
}

/// What a pull or push would do, changing nothing. Returns the `--json` envelope (`status`).
///
/// # Safety
/// As `save_relay_pull`; there is no `resolve`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_status(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
) -> *mut c_char {
    guard("status", || {
        let args = game_args("status", manifest_json, saves_dir, std::ptr::null(), false)?;
        run_json("status", args, None)
    })
}

/// Play anyway (M11): `pull --anyway`, for a game another device has open (`pull` answered
/// `held`). The saves come down as `save_relay_pull` brings them, past the other device's
/// open-elsewhere mark, and this device writes its own. Arguments and result as
/// `save_relay_pull` (the envelope's command is `pull`).
///
/// # Safety
/// As `save_relay_pull`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_pull_anyway(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    resolve: *const c_char,
) -> *mut c_char {
    guard("pull", || {
        let mut args = game_args("pull", manifest_json, saves_dir, resolve, true)?;
        // Before the trailing `--json`.
        args.insert(args.len() - 1, "--anyway".into());
        run_json("pull", args, None)
    })
}

/// The server's history of `game` (a manifest id, `<id>-slot-<n>` for a slot), newest first:
/// the `--json` envelope of `history <game>` (`history`, `HistoryData`). An entry name is what
/// `save_relay_restore` takes.
///
/// # Safety
/// `game` is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_history(game: *const c_char) -> *mut c_char {
    guard("history", || {
        let game = text(game, "game")?;
        // The CLI's own check and words, before the id can be read as a flag.
        if crate::manifest::check_id(game).is_err() {
            return Err(Error::Usage("invalid <game> id".into()));
        }
        run_json(
            "history",
            vec!["history".into(), game.into(), "--json".into()],
            None,
        )
    })
}

/// Restore `manifest_json`'s game from the history entry `entry` into `saves_dir`: the `--json`
/// envelope of `restore` (`restore`, `RestoreData`). Unsynced local changes are kept first as a
/// history entry (`data.backup`); a safety copy of the local files it replaces is named in
/// `data.safety_copy`, and a save the game wrote since the scan answers `io` with nothing
/// replaced and the server unchanged (K6).
///
/// # Safety
/// Each pointer is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_restore(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    entry: *const c_char,
) -> *mut c_char {
    guard("restore", || {
        let entry = text(entry, "entry")?;
        // A history entry never starts with '-'; reject flag-shaped values before `cli::parse`
        // can read them as flags (such as `--manifest`, `--slot`, `--json` or `--password`).
        if entry.starts_with('-') {
            return Err(Error::Usage("invalid <entry>".into()));
        }
        let mut args = game_args("restore", manifest_json, saves_dir, std::ptr::null(), false)?;
        // `restore <game> <entry> ...`.
        args.insert(2, entry.to_string());
        run_json("restore", args, None)
    })
}

/// Which copy a `conflict` report resolves to, by the one rule of `threeds::tie` (newest wins,
/// the service's copy on a first sync and on a tie): the envelope `resolve-conflict` whose `data`
/// is `"keep-server"`, `"keep-local"` or `null` (ask the player). `report_json` is the `data` of
/// a `pull`, `push` or `checkpoint` report; its other fields are ignored. Pure: no network, no
/// files and no lock, so it works before `save_relay_init`.
///
/// # Safety
/// `report_json` is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_resolve_conflict(report_json: *const c_char) -> *mut c_char {
    guard("resolve-conflict", || {
        let report: api::SyncData = serde_json::from_str(text(report_json, "report_json")?)
            .map_err(|_| Error::Usage("report_json is not a sync report".into()))?;
        let resolve = tie::resolve_conflict(&report).map(|resolve| match resolve {
            Resolve::KeepServer => "keep-server",
            Resolve::KeepLocal => "keep-local",
        });
        Ok(api::success("resolve-conflict", &resolve))
    })
}

/// Every game this device remembers, with who has it open and the server's current side: the
/// `--json` envelope of `where` (`where`, `WhereData`).
#[no_mangle]
pub extern "C" fn save_relay_where_open() -> *mut c_char {
    guard("where", || {
        run_json("where", vec!["where".into(), "--json".into()], None)
    })
}

/// Sign this device out: the `--json` envelope of `sign-out` (`sign-out`, empty `data`). Every
/// credential the setup used goes through the app's `cred_delete`, then the setup is forgotten;
/// a browser sign-in still waiting for `save_relay_sign_in_finish` is dropped first. The saves and
/// the games this device remembers stay.
#[no_mangle]
pub extern "C" fn save_relay_sign_out() -> *mut c_char {
    guard("sign-out", || {
        *SIGN_IN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        run_json("sign-out", vec!["sign-out".into(), "--json".into()], None)
    })
}

/// Turn save sync off: the `--json` envelope of `sync-off` (`sync-off`, empty `data`). The sync
/// setup is forgotten, but a small game-files setup record and a game-files account keep the
/// secret, so game-file installs keep working; saves and remembered games stay. A browser sign-in
/// still waiting for `save_relay_sign_in_finish` is dropped first.
#[no_mangle]
pub extern "C" fn save_relay_sync_off() -> *mut c_char {
    guard("sync-off", || {
        *SIGN_IN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        run_json("sync-off", vec!["sync-off".into(), "--json".into()], None)
    })
}

/// Whether this device is set up, for which service and which account, read from the saved
/// setup without touching a credential or the network: the `--json` envelope of `status` with no
/// game (`status`; `data` is `configured`, `service`, `account`).
#[no_mangle]
pub extern "C" fn save_relay_account_status() -> *mut c_char {
    guard("status", || {
        run_json("status", vec!["status".into(), "--json".into()], None)
    })
}

/// The two-cloud status (X8, X10): the `--json` envelope of `mirror status` (`mirror`), for each
/// game this machine knows what the two clouds hold and the verdict, plus the games whose second
/// cloud is behind. Read-only. Answers error code `usage` when no second cloud is set up.
#[no_mangle]
pub extern "C" fn save_relay_mirror_status() -> *mut c_char {
    guard("mirror", || {
        run_json(
            "mirror",
            vec!["mirror".into(), "status".into(), "--json".into()],
            None,
        )
    })
}

/// Catch up a second cloud that is behind, for every game this machine knows: the `--json`
/// envelope of `mirror sync` (`mirror`; `data.synced` names the games left level). Call it after
/// the app returns to the foreground. Answers error code `usage` when no second cloud is set up.
#[no_mangle]
pub extern "C" fn save_relay_mirror_sync() -> *mut c_char {
    guard("mirror", || {
        run_json(
            "mirror",
            vec!["mirror".into(), "sync".into(), "--json".into()],
            None,
        )
    })
}

/// Turn the second cloud off (`sign-out --mirror`): its refresh token goes through
/// `cred_delete`, then `mirror.json` is forgotten; the primary's setup, token and pending sign-in
/// stay, and saves and remembered games stay. The `--json` envelope of `sign-out`
/// (`sign-out`; data.revocation is `revoked`, `failed` or `not_applicable`). Nothing to turn off
/// is not an error (a stray `mirror.json` is still removed).
#[no_mangle]
pub extern "C" fn save_relay_mirror_off() -> *mut c_char {
    guard("sign-out", || {
        // A waiting mirror sign-in belongs to the second cloud that is going: drop it. A
        // waiting primary sign-in is left for its own finish.
        {
            let mut slot = SIGN_IN
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.as_ref().is_some_and(|pending| pending.mirror) {
                *slot = None;
            }
        }
        run_json(
            "sign-out",
            vec!["sign-out".into(), "--mirror".into(), "--json".into()],
            None,
        )
    })
}

/// The app registration and Google client kind a platform sign-in uses (the same public
/// registrations as the desktop browser sign-in).
fn platform_client(host: &Host, service: Service) -> Result<(Client, &'static str)> {
    match service {
        Service::Gdrive => Ok((
            clients::registered(host.clients.google_desktop, "Google Drive")?,
            "desktop",
        )),
        Service::Dropbox => Ok((clients::registered(host.clients.dropbox, "Dropbox")?, "")),
        Service::Nextcloud => Err(Error::Usage(
            "Nextcloud signs in with an app password, not a browser session".into(),
        )),
    }
}

/// Start a Google Drive or Dropbox sign-in in the app's own browser session (Android Custom
/// Tabs, iOS `ASWebAuthenticationSession`): the same PKCE parts as the desktop browser sign-in.
/// Returns the `--json` envelope (`setup`) with a `SignInPrompt` whose `url` is the page to open
/// and whose `code` is null (the app receives the redirect at `redirect_uri` itself).
///
/// The app then hands the redirect URL to `save_relay_sign_in_finish`, which exchanges the code
/// and writes the refresh token through `cred_set` only. `device` and `root` are the setup
/// settings (null: the CLI's default name and root). No password is involved.
///
/// # Safety
/// Each pointer is null (refused, except `device` and `root`) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_sign_in_start(
    service: *const c_char,
    redirect_uri: *const c_char,
    device: *const c_char,
    root: *const c_char,
) -> *mut c_char {
    start_sign_in(service, redirect_uri, device, root, false)
}

/// Start the second cloud's sign-in (`save_relay_setup --service <gdrive|dropbox> --mirror`):
/// as `save_relay_sign_in_start`, but refused when no primary is set up or the service is the
/// primary's, and the redirect is finished with `save_relay_mirror_sign_in_finish`, which writes
/// `mirror.json`, not `config.json` (X10, #719).
///
/// # Safety
/// As `save_relay_sign_in_start`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_mirror_sign_in_start(
    service: *const c_char,
    redirect_uri: *const c_char,
    device: *const c_char,
    root: *const c_char,
) -> *mut c_char {
    start_sign_in(service, redirect_uri, device, root, true)
}

/// The body of both `save_relay_sign_in_start` and `save_relay_mirror_sign_in_start`. `mirror`
/// picks which one this is: the second cloud is refused when the primary is missing or the same
/// service, and the pending sign-in remembers which finish it belongs to.
unsafe fn start_sign_in(
    service: *const c_char,
    redirect_uri: *const c_char,
    device: *const c_char,
    root: *const c_char,
    mirror: bool,
) -> *mut c_char {
    guard("setup", || {
        let host = host()?;
        let service = Service::parse(text(service, "service")?)?;
        let redirect_uri = text(redirect_uri, "redirect_uri")?;
        let device = optional_text(device, "device")?.map(str::to_string);
        let root = optional_text(root, "root")?
            .unwrap_or(cli::DEFAULT_ROOT)
            .to_string();
        if mirror {
            let store = LocalStore::new(AppDirs::from_vars(&host.vars));
            let primary = store.load_config()?.ok_or_else(|| {
                Error::Usage(
                    "set up the primary cloud first: save-relay setup --service gdrive|dropbox"
                        .into(),
                )
            })?;
            if Service::from_server(&primary.server)? == service {
                return Err(Error::Usage(
                    "the second cloud must be a different service".into(),
                ));
            }
        }
        let provider = oauth::provider(service)
            .ok_or_else(|| Error::Usage("this service does not use a browser sign-in".into()))?;
        let (client, _) = platform_client(&host, service)?;
        let sign_in = oauth::start_platform_sign_in(provider, client, redirect_uri, stamp::now())?;
        let finish = if mirror {
            "save_relay_mirror_sign_in_finish"
        } else {
            "save_relay_sign_in_finish"
        };
        let data = api::SignInPrompt {
            service: service.key().to_string(),
            url: sign_in.url.clone(),
            code: None,
            expires_at: stamp::rfc3339(sign_in.expires_at),
            message: format!(
                "Open this page in the app's browser session, sign in to {}, then hand the redirect back to {finish}.",
                service.label()
            ),
        };
        *SIGN_IN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(PendingSignIn {
            sign_in,
            device,
            root,
            mirror,
        });
        Ok(api::success("setup", &data))
    })
}

/// Finish the sign-in `save_relay_sign_in_start` began: `redirect_url` is the app's browser
/// session's answer (the URL its redirect URI received). The `state` must match this sign-in's;
/// the code is exchanged with the PKCE verifier through the app's network callback, and the
/// refresh token goes to `cred_set` only. Returns the `--json` envelope (`setup`, `SetupData`).
/// A transient network or server failure keeps the sign-in for another try; a refused, expired
/// or mismatched answer ends it.
///
/// # Safety
/// `redirect_url` is a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_sign_in_finish(redirect_url: *const c_char) -> *mut c_char {
    finish_sign_in(redirect_url, false)
}

/// Finish the second cloud's sign-in `save_relay_mirror_sign_in_start` began: as
/// `save_relay_sign_in_finish`, but the refresh token is written under the second cloud and
/// `mirror.json` is written, not `config.json` (X10, #719).
///
/// # Safety
/// `redirect_url` is a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_mirror_sign_in_finish(
    redirect_url: *const c_char,
) -> *mut c_char {
    finish_sign_in(redirect_url, true)
}

/// The body of both `save_relay_sign_in_finish` and `save_relay_mirror_sign_in_finish`. `mirror`
/// picks which one this is: the waiting sign-in must be the matching one, a mirror finish writes
/// `mirror.json` through `cli::finish_platform_mirror_setup`, and a primary one `config.json`.
unsafe fn finish_sign_in(redirect_url: *const c_char, mirror: bool) -> *mut c_char {
    guard("setup", || {
        let host = host()?;
        let redirect = text(redirect_url, "redirect_url")?;
        let pending = SIGN_IN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .ok_or_else(|| {
                Error::SignInFailed(
                    "no sign-in is waiting: call save_relay_sign_in_start first".into(),
                )
            })?;
        if pending.mirror != mirror {
            // The waiting sign-in belongs to the other finish: keep it for its own call.
            let expected = if mirror {
                "save_relay_mirror_sign_in_start"
            } else {
                "save_relay_sign_in_start"
            };
            *SIGN_IN
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pending);
            return Err(Error::SignInFailed(format!(
                "the waiting sign-in was not started by {expected}"
            )));
        }
        let service = pending.sign_in.service;
        let provider = oauth::provider(service)
            .ok_or_else(|| Error::Usage("this service does not use a browser sign-in".into()))?;
        let (client, kind) = platform_client(&host, service)?;
        let transport = transport_for(&host);
        let tokens = match oauth::finish_platform_sign_in(
            provider,
            client,
            &pending.sign_in,
            redirect,
            &*transport,
            stamp::now,
        ) {
            Ok(tokens) => tokens,
            Err(error) => {
                // A dropped link can be retried with the same redirect; a refusal cannot.
                if matches!(error, Error::Unreachable(_) | Error::Server(_)) {
                    *SIGN_IN
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pending);
                }
                return Err(error);
            }
        };
        let creds = HostCreds(host.clone());
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        if mirror {
            cli::finish_platform_mirror_setup(
                service,
                tokens,
                client,
                kind,
                &creds,
                &store,
                transport,
                stamp::now,
            )
        } else {
            cli::finish_platform_setup(
                service,
                tokens,
                client,
                kind,
                pending.device.as_deref(),
                &pending.root,
                &creds,
                &store,
                transport,
                stamp::now,
            )
        }
    })
}

/// Set this device up for a Nextcloud server (once per machine). The password goes to the app's
/// `cred_set` callback and nowhere else. `device` and `root` may be null (device name from the
/// CLI's default, root `save-relay`). Returns the `--json` envelope (`setup`). Signing in to
/// Google Drive or Dropbox is `save_relay_sign_in_start` / `_finish` (#254), not this function.
///
/// # Safety
/// Each pointer is null (refused, except `device` and `root`) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_setup(
    server: *const c_char,
    user: *const c_char,
    password: *const c_char,
    device: *const c_char,
    root: *const c_char,
) -> *mut c_char {
    guard("setup", || {
        let server = text(server, "server")?;
        let user = text(user, "user")?;
        let password = text(password, "password")?;
        let device = optional_text(device, "device")?;
        let root = optional_text(root, "root")?;
        if password.contains(['\n', '\r']) {
            return Err(Error::Usage("password must be one line".into()));
        }
        let mut args = vec![
            "setup".to_string(),
            "--server".into(),
            server.into(),
            "--user".into(),
            user.into(),
        ];
        for (flag, value) in [("--device", device), ("--root", root)] {
            if let Some(value) = value {
                args.push(flag.into());
                args.push(value.into());
            }
        }
        args.push("--json".into());
        run_json("setup", args, Some(password.to_string()))
    })
}

// ---------------------------------------------------------------------------------------------
// Phone save-sync session controller (#514): C interface over `crate::session::Controller` with
// ACNH-Universal's `BridgePrompt` JSON prompt protocol.
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): crates/runtime/src/relay_android_parts.rs
// (`BridgePrompt`) and crates/runtime/src/relay_android.rs (`before_game`, `after_game`,
// `terminate`, `background`, `resume`, `sync_now`, `sync_status`). See NOTICE.
// ---------------------------------------------------------------------------------------------

/// One background "Sync now" at a time (`save_relay_session_sync_now`), polled via
/// `save_relay_session_status`.
static SYNC_NOW: SyncNowSlot = SyncNowSlot::new();

/// Per-game in-memory lifecycle state (`PlayState`, active sync count, and final-push guard) on `Host`.
struct GameSession {
    play: Mutex<Arc<PlayState>>,
    last_synced: AtomicU64,
    active_syncs: AtomicUsize,
    final_push_in_flight: AtomicBool,
    seen_sync_now: AtomicBool,
}

impl GameSession {
    /// Create an idle per-game session state with no recorded play start or active syncs.
    fn new() -> Self {
        Self {
            play: Mutex::new(Arc::new(PlayState::new())),
            last_synced: AtomicU64::new(0),
            active_syncs: AtomicUsize::new(0),
            final_push_in_flight: AtomicBool::new(false),
            seen_sync_now: AtomicBool::new(false),
        }
    }

    /// Clone the current `PlayState` handle for this game.
    fn current_play(&self) -> Arc<PlayState> {
        lock(&self.play).clone()
    }

    /// Install a fresh `PlayState` recording `start`, updating `last_synced` when `start` is `Start::Synced`.
    fn record_start(&self, start: Start, now: u64) {
        let fresh = PlayState::new();
        fresh.record(start);
        *lock(&self.play) = Arc::new(fresh);
        if start == Start::Synced {
            self.last_synced.store(now, Ordering::SeqCst);
        }
    }

    /// Replace `play` with a fresh unbooted `PlayState` after `session_after_game` finishes.
    fn reset_play(&self) {
        *lock(&self.play) = Arc::new(PlayState::new());
    }
}

impl Host {
    /// Look up or lazily create the `GameSession` tracking `game_id` on this initialized host.
    fn session_for(&self, game_id: &str) -> Arc<GameSession> {
        let mut map = lock(&self.sessions);
        map.entry(game_id.to_string())
            .or_insert_with(|| Arc::new(GameSession::new()))
            .clone()
    }
}

/// RAII counter incrementing `GameSession::active_syncs` while a foreground or background sync is running.
struct ActiveSyncGuard<'a>(&'a GameSession);

impl<'a> ActiveSyncGuard<'a> {
    /// Increment `session.active_syncs` and return a guard that decrements it on drop.
    fn enter(session: &'a GameSession) -> Self {
        session.active_syncs.fetch_add(1, Ordering::SeqCst);
        Self(session)
    }
}

impl Drop for ActiveSyncGuard<'_> {
    /// Decrement `active_syncs` when the guarded sync scope exits.
    fn drop(&mut self) {
        self.0.active_syncs.fetch_sub(1, Ordering::SeqCst);
    }
}

/// RAII guard clearing `final_push_in_flight` when a bounded quit-time push worker exits.
struct FinalPushInFlightGuard(Arc<GameSession>);

impl Drop for FinalPushInFlightGuard {
    /// Mark the background final-push worker finished so a later session can push normally.
    fn drop(&mut self) {
        self.0.final_push_in_flight.store(false, Ordering::SeqCst);
    }
}

/// `Box<dyn Remote>` adapter forwarding all `Remote` operations to a shared `Arc<dyn Remote + Send + Sync>`.
struct SharedRemote(Arc<dyn Remote + Send + Sync>);

impl Remote for SharedRemote {
    /// Forward directory listing to the shared `Remote`.
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.0.list(dir)
    }

    /// Forward whole-object download to the shared `Remote`.
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.0.get(path)
    }

    /// Forward conditional byte upload to the shared `Remote`.
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        self.0.put(path, bytes, pre)
    }

    /// Forward streaming download into `out` (bounded by `max` bytes) to the shared `Remote`.
    fn get_to(&self, path: &str, out: &mut dyn std::io::Write, max: u64) -> Result<String> {
        self.0.get_to(path, out, max)
    }

    /// Forward streaming file upload to the shared `Remote`.
    fn put_file(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        len: u64,
        pre: &Precondition,
    ) -> Result<String> {
        self.0.put_file(path, source, len, pre)
    }

    /// Forward remote directory creation to the shared `Remote`.
    fn mkcol(&self, dir: &str) -> Result<()> {
        self.0.mkcol(dir)
    }

    /// Forward the check that a folder is not a file to the shared `Remote`.
    fn check_folder(&self, dir: &str) -> Result<()> {
        self.0.check_folder(dir)
    }

    /// Forward server-side object copy to the shared `Remote`.
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.0.copy(from, to)
    }

    /// Forward server-side object move/rename to the shared `Remote`.
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.0.move_to(path_str(from), path_str(to))
    }

    /// Forward remote object deletion to the shared `Remote`.
    fn delete(&self, path: &str) -> Result<()> {
        self.0.delete(path)
    }

    /// Report whether the underlying service uses WebDAV `rev/<n>` markers.
    fn needs_rev_marker(&self) -> bool {
        self.0.needs_rev_marker()
    }

    /// Forward Google Drive missing-state claim inspection or repair to the shared `Remote`.
    fn repair_missing_state_claim(
        &self,
        path: &str,
        evidence: Option<&crate::local::DriveClaimEvidence>,
        apply: bool,
    ) -> Result<Option<String>> {
        self.0.repair_missing_state_claim(path, evidence, apply)
    }
}

/// Identity helper tying `from`/`to` lifetimes cleanly when delegating `SharedRemote::move_to`.
#[inline]
fn path_str(s: &str) -> &str {
    s
}

/// Connector over the host's configured transport (or an injected test `Remote` from
/// `init_with_remote`).
struct HostConnector {
    remote: Option<Arc<dyn Remote + Send + Sync>>,
    inner: TransportConnector,
}

impl HostConnector {
    /// Build a session `Connector` backed by `host`'s HTTP transport (or its injected test `Remote`).
    fn new(host: &Arc<Host>) -> Self {
        Self {
            remote: host.remote.clone(),
            inner: TransportConnector::new(transport_for(host), host.clients, stamp::now),
        }
    }
}

impl Connector for HostConnector {
    /// Open the primary cloud service configured in `config`, verifying credentials exist in `creds`.
    fn open(&self, config: &Config, creds: &dyn CredentialStore) -> Result<service::Opened> {
        if let Some(remote) = &self.remote {
            let service = Service::from_server(&config.server)?;
            let account = match service {
                Service::Nextcloud => crate::creds::account(&config.server, &config.user)?,
                _ => service::token_account(service, &config.user)?,
            };
            let _ = creds.get(&account)?.ok_or(Error::NotSetUp)?;
            return Ok(service::Opened {
                remote: Box::new(SharedRemote(remote.clone())),
                tokens: None,
            });
        }
        self.inner.open(config, creds)
    }

    /// Open the secondary mirror cloud service configured alongside `primary`.
    fn open_mirror(
        &self,
        primary: &Config,
        mirror: &MirrorConfig,
        creds: &dyn CredentialStore,
    ) -> Result<service::Opened> {
        if self.remote.is_some() {
            let synthetic = Config {
                format: crate::local::FORMAT,
                server: mirror.server.clone(),
                user: mirror.user.clone(),
                root: primary.root.clone(),
                device: primary.device.clone(),
            };
            return self.open(&synthetic, creds);
        }
        self.inner.open_mirror(primary, mirror, creds)
    }
}

/// NULL replies in a row after which `BridgePrompt` takes the app's screens to be gone. With
/// the doubling wait between them that is a little over four seconds.
const NULL_REPLIES_LIMIT: u32 = 10;

/// JSON prompt bridge speaking ACNH-Universal's `BridgePrompt` protocol over a C callback.
struct BridgePrompt {
    ask: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char,
    user_data: *mut c_void,
    pause: std::time::Duration,
    /// NULL replies since the last reply that was not NULL.
    nulls: std::cell::Cell<u32>,
    /// Set by a `"quit"` reply or the `NULL_REPLIES_LIMIT`th NULL in a row; never unset.
    gone: std::cell::Cell<bool>,
}

impl BridgePrompt {
    /// Wrap C callback `ask` and `user_data` with a 20 ms initial retry backoff for unrecognized replies.
    fn new(
        ask: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char,
        user_data: *mut c_void,
    ) -> Self {
        Self {
            ask,
            user_data,
            pause: std::time::Duration::from_millis(20),
            nulls: std::cell::Cell::new(0),
            gone: std::cell::Cell::new(false),
        }
    }

    /// Invoke `ask` with serialized `request`, zero-wipe and `free` the C reply buffer, and extract `"answer"`.
    fn answer(&self, request: &serde_json::Value) -> Option<Zeroizing<String>> {
        let encoded = CString::new(request.to_string().replace('\0', "")).ok()?;
        // SAFETY: `encoded` is NUL-terminated and valid for the duration of the call. Any non-null
        // pointer returned by `self.ask` was allocated by the host with `malloc`/`strdup`; we read
        // it, wipe its bytes through a volatile write (K8), and release it with `free`.
        let raw = unsafe { (self.ask)(self.user_data, encoded.as_ptr()) };
        if raw.is_null() {
            self.null_reply();
            return None;
        }
        self.nulls.set(0);
        let reply = unsafe {
            let bytes = CStr::from_ptr(raw).to_bytes();
            let text = Zeroizing::new(String::from_utf8_lossy(bytes).into_owned());
            for i in 0..bytes.len() {
                std::ptr::write_volatile(raw.add(i), 0);
            }
            free(raw.cast::<c_void>());
            text
        };
        if reply.trim().is_empty() {
            return None;
        }
        let parsed: serde_json::Value = serde_json::from_str(&reply).ok()?;
        let answer = parsed.get("answer").and_then(serde_json::Value::as_str)?;
        if answer == "quit" {
            self.gone.set(true);
        }
        Some(Zeroizing::new(answer.to_string()))
    }

    /// Count a NULL reply: give up at the limit, else wait longer than after the one before.
    fn null_reply(&self) {
        let count = self.nulls.get() + 1;
        self.nulls.set(count);
        if count >= NULL_REPLIES_LIMIT {
            self.gone.set(true);
        } else if !self.pause.is_zero() {
            let wait = self.pause * (1 << (count - 1));
            std::thread::sleep(wait.min(std::time::Duration::from_secs(1)));
        }
    }

    /// Sleep briefly (`self.pause`) before falling back or re-prompting when the host returns no valid choice.
    fn pause_once(&self) {
        if !self.pause.is_zero() {
            std::thread::sleep(self.pause);
        }
    }
}

/// `2026-11-18 07:15 UTC` from Unix seconds (civil-from-days, matching ACNH `describe_card`).
fn utc_minutes(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let rest = unix % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3_600,
        rest % 3_600 / 60
    )
}

/// Format one conflict side as ACNH `describe_card` shows it: `<device>, saved <UTC>, <played>`.
fn describe_side(side: Option<&api::Side>, card: Option<&crate::card::Card>) -> String {
    let device = side
        .map(|s| s.device.as_str())
        .filter(|d| !d.is_empty())
        .or_else(|| card.map(|c| c.device.as_str()).filter(|d| !d.is_empty()))
        .unwrap_or("unknown device");
    let raw_time = side
        .map(|s| s.time.as_str())
        .filter(|t| !t.is_empty())
        .or_else(|| card.map(|c| c.time.as_str()).filter(|t| !t.is_empty()));
    let saved = raw_time
        .and_then(crate::stamp::parse_rfc3339)
        .map(utc_minutes)
        .unwrap_or_else(|| utc_minutes(0));
    let play_seconds = card.and_then(|c| c.playtime_secs).unwrap_or(0);
    let played = if play_seconds == 0 {
        "play time unknown".to_string()
    } else {
        let hours = play_seconds / 3_600;
        let minutes = (play_seconds % 3_600) / 60;
        format!("played {hours} h {minutes} min")
    };
    format!("{device}, saved {saved}, {played}")
}

impl Prompt for BridgePrompt {
    /// Ask the host UI to run or skip cloud sign-in (`"kind": "sign_in"`), defaulting to `Cancel`.
    /// A NULL is asked again: on a first start `Cancel` starts the game with sync off, which one
    /// screen that could not be shown must not decide for the player (#865).
    fn sign_in(&self, form: &SignInForm) -> SignInAnswer {
        // Requests never hold a secret, the account's user name, or a path (#514).
        let request = serde_json::json!({
            "kind": "sign_in",
            "again": !form.allow_not_now,
            "allow_not_now": form.allow_not_now,
            "message": form.message,
        });
        loop {
            match self.answer(&request).as_deref().map(String::as_str) {
                Some("signed_in") => return SignInAnswer::SignedIn,
                Some("not_now") if form.allow_not_now => return SignInAnswer::NotNow,
                Some("cancel") => return SignInAnswer::Cancel,
                _ if self.gone.get() => return SignInAnswer::Cancel,
                // The last reply was NULL (`null_reply` has waited).
                None if self.nulls.get() > 0 => {}
                _ => {
                    self.pause_once();
                    return SignInAnswer::Cancel;
                }
            }
        }
    }

    /// Ask the player whether to keep the `"server"` or `"local"` save set on a conflict, retrying until chosen.
    fn conflict(&self, conflict: &Conflict) -> Resolve {
        let request = serde_json::json!({
            "kind": "conflict",
            "server": describe_side(conflict.server.as_ref(), conflict.server_card.as_ref()),
            "local": describe_side(conflict.local.as_ref(), conflict.local_card.as_ref()),
        });
        let mut delay = self.pause;
        let max_delay = std::time::Duration::from_millis(250);
        // Which save to keep is the player's choice alone: ask again until one is picked, or
        // until there is nobody to ask (then the controller drops this answer).
        loop {
            match self.answer(&request).as_deref().map(String::as_str) {
                Some("server") => return Resolve::KeepServer,
                Some("local") => return Resolve::KeepLocal,
                _ if self.gone.get() => return Resolve::KeepLocal,
                _ => {
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(max_delay);
                    }
                }
            }
        }
    }

    /// Ask the player whether to check again or play anyway when another device's open-elsewhere mark is present.
    fn held(&self, device: &str, since: &str) -> HeldAnswer {
        let request = serde_json::json!({
            "kind": "held",
            "device": device,
            "since": since,
        });
        match self.answer(&request).as_deref().map(String::as_str) {
            Some("play_anyway") => HeldAnswer::PlayAnyway,
            Some("check_again") => HeldAnswer::CheckAgain,
            _ => {
                self.pause_once();
                HeldAnswer::CheckAgain
            }
        }
    }

    /// Ask the player how to proceed when launch sync is offline, errored, or had sign-in cancelled.
    fn blocked(&self, why: &Blocked) -> BlockedAnswer {
        let (why_key, message, can_turn_off) = match why {
            Blocked::Offline => ("offline", None, false),
            Blocked::Error(message) => ("error", Some(message.as_str()), true),
            Blocked::SignInCancelled => ("sign_in_cancelled", None, true),
        };
        let request = serde_json::json!({
            "kind": "blocked",
            "why": why_key,
            "message": message,
            "can_turn_off": can_turn_off,
        });
        match self.answer(&request).as_deref().map(String::as_str) {
            Some("retry") => BlockedAnswer::Retry,
            Some("sign_in_again") if *why == Blocked::SignInCancelled => BlockedAnswer::SignInAgain,
            Some("turn_off") if can_turn_off => BlockedAnswer::TurnOff,
            _ => {
                self.pause_once();
                BlockedAnswer::Retry
            }
        }
    }

    fn gone(&self) -> bool {
        self.gone.get()
    }
}

/// Prompt used by non-interactive in-game session calls (`background`, `resume`, `sync_now`,
/// `status`), which never open a modal prompt.
struct SilentPrompt;

impl Prompt for SilentPrompt {
    /// Decline interactive sign-in during silent background, resume, or status checks.
    fn sign_in(&self, _: &SignInForm) -> SignInAnswer {
        SignInAnswer::Cancel
    }

    /// Preserve local files untouched if a non-interactive path ever queries conflict resolution.
    fn conflict(&self, _: &Conflict) -> Resolve {
        Resolve::KeepLocal
    }

    /// Never override another device's open-elsewhere mark silently.
    fn held(&self, _: &str, _: &str) -> HeldAnswer {
        HeldAnswer::CheckAgain
    }

    /// Never turn sync off silently when a non-interactive check is blocked.
    fn blocked(&self, _: &Blocked) -> BlockedAnswer {
        BlockedAnswer::Retry
    }
}

/// Validate `manifest_json` and `saves_dir` (rejecting 3DS slot suffixes) and optionally persist the game record.
fn parse_session_game(
    host: &Host,
    store: &LocalStore,
    manifest_json: &str,
    saves_dir: &str,
    remember: bool,
) -> Result<Game> {
    if saves_dir.trim().is_empty() {
        return Err(Error::Usage("saves_dir must not be empty".into()));
    }
    let manifest = Manifest::from_json(manifest_json)?;
    let base_id = manifest
        .id
        .rsplit_once("-slot-")
        .filter(|(_, slot)| (1..=10).any(|n| *slot == n.to_string()))
        .map(|(base, _)| base)
        .unwrap_or(&manifest.id);
    if base_id != manifest.id && crate::threeds::layout::is_title_game(base_id) {
        return Err(Error::Usage(format!(
            "a 3DS game has no slots: '{base_id}' is one title and one relay game"
        )));
    }
    let saves_path = PathBuf::from(saves_dir);
    if remember {
        stage_manifest(host, manifest_json)?;
        store.save_game(&GameRecord {
            manifest: manifest.clone(),
            saves_dir: Some(saves_path.clone()),
        })?;
    }
    Ok(Game {
        manifest,
        saves_dir: saves_path,
    })
}

/// Map a `session::SyncNow` outcome to its JSON wire token (`"synced"`, `"nothing_new"`, etc.).
fn sync_now_name(outcome: SyncNow) -> &'static str {
    match outcome {
        SyncNow::Synced => "synced",
        SyncNow::NothingNew => "nothing_new",
        SyncNow::Newer => "newer",
        SyncNow::TakenOver => "taken_over",
        SyncNow::Off => "off",
        SyncNow::SignedOut => "signed_out",
        SyncNow::Offline => "offline",
        SyncNow::Error => "error",
    }
}

/// Decode `SyncNowSlot`'s atomic status code (`-1` running, `0` none, `1..=8` finished) to its JSON token.
fn sync_now_name_from_code(code: i32) -> &'static str {
    match code {
        -1 => "running",
        0 => "none",
        1 => "synced",
        2 => "nothing_new",
        3 => "newer",
        4 => "taken_over",
        5 => "off",
        6 => "signed_out",
        7 => "offline",
        _ => "error",
    }
}

/// Map a `session::SyncReady` readiness state to its JSON wire token for `session-status`.
fn sync_ready_name(ready: SyncReady) -> &'static str {
    match ready {
        SyncReady::Ready => "ready",
        SyncReady::Off => "off",
        SyncReady::StartedOff => "started_off",
        SyncReady::Busy => "busy",
        SyncReady::SignedOut => "signed_out",
        SyncReady::NotBooted => "not_booted",
    }
}

/// Rewrite a bounded-push JSON envelope as `command: "session-after-game"` with `data.state = "done"` and report whether saves synced.
fn rewrite_after_game_envelope(line: String) -> Result<(String, bool)> {
    let mut envelope: serde_json::Value =
        serde_json::from_str(&line).map_err(|_| Error::Io("push returned invalid JSON".into()))?;
    if let Some(obj) = envelope.as_object_mut() {
        obj.insert(
            "command".into(),
            serde_json::Value::String("session-after-game".into()),
        );
    }
    let mut synced = false;
    if envelope.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        let data = envelope
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| Error::Io("push envelope data is not an object".into()))?;
        synced = matches!(
            data.get("action").and_then(serde_json::Value::as_str),
            Some("pushed" | "noop" | "adopted")
        );
        data.insert("state".into(), serde_json::Value::String("done".into()));
    }
    let out = serde_json::to_string(&envelope)
        .map_err(|_| Error::Io("cannot serialize session-after-game envelope".into()))?;
    Ok((out, synced))
}

/// Run the before-Play session controller (`session::Controller::before_play`, #514) for
/// `manifest_json`'s game in `saves_dir`, driving all user prompts (`sign_in`, `conflict`,
/// `held`, `blocked`) through `ask(user_data, request_json)`.
///
/// Blocks on the caller's worker thread until the game may start (`data.start` is `"synced"` or
/// `"sync_off"`), or until the app's screens are gone (a `"quit"` reply, or
/// `NULL_REPLIES_LIMIT` NULLs in a row), which answers error code `"cancelled"`. An app that closes
/// while a sync runs with no prompt up calls `save_relay_session_after_game` once this returns.
/// `ask` must allocate its returned UTF-8 JSON string (`{"answer":"..."}`) with
/// `malloc`/`strdup` (or return null); save-relay wipes and frees it with `free`.
///
/// # Safety
/// `manifest_json` and `saves_dir` must be NUL-terminated UTF-8 strings; `ask` must be non-null
/// and follow the header's `CALLBACKS RETURN NORMALLY` rule.
#[no_mangle]
pub unsafe extern "C" fn save_relay_session_before_game(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    ask: SaveRelayAskFn,
    user_data: *mut c_void,
) -> *mut c_char {
    guard("session-before-game", || {
        let host = host()?;
        let manifest_json = text(manifest_json, "manifest_json")?;
        let saves_dir = text(saves_dir, "saves_dir")?;
        let ask_fn = ask.ok_or_else(|| Error::Usage("ask callback is null".into()))?;
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        let game = parse_session_game(&host, &store, manifest_json, saves_dir, true)?;
        let session = host.session_for(&game.manifest.id);
        let _active = ActiveSyncGuard::enter(&session);
        let creds = HostCreds(host.clone());
        let connector = HostConnector::new(&host);
        let prompt = BridgePrompt::new(ask_fn, user_data);
        let controller = Controller {
            game: &game,
            store: &store,
            creds: &creds,
            connector: &connector,
            prompt: &prompt,
            clock: stamp::now,
            log: Box::new(|_| {}),
        };
        let start = controller.before_play();
        let start_name = match start {
            Start::Synced => "synced",
            Start::SyncOff => "sync_off",
            // Nothing is recorded, so `session-after-game` pushes nothing and leaves no mark.
            Start::Abandoned => return Err(Error::Cancelled),
        };
        session.record_start(start, stamp::now());
        Ok(api::success(
            "session-before-game",
            &serde_json::json!({
                "game": game.manifest.id,
                "start": start_name,
                "synced": start == Start::Synced,
            }),
        ))
    })
}

/// Run the session's final push when the game quits or the activity is destroyed (#514), reusing
/// `session::run_bounded` (no second competing `Bounded` slot).
///
/// - Before `save_relay_session_before_game` has run (and with no final push in flight): does
///   nothing and answers `data.state = "not_booted"`.
/// - When the session started with save sync off: resets the play state without pushing and
///   answers `data.state = "sync_off"`.
/// - Otherwise raises `push_waiting` synchronously before spawning the final-push worker, resets
///   the play state, clears `mark_waiting`, and waits up to `timeout_ms` (when `timeout_ms == 0`,
///   waits until the push completes; on Android `onDestroy`, pass ~`3000`). Answers `data.state`
///   of `"done"` (with the `SyncReport` fields), `"late"`, or `"taken"`.
///
/// # Safety
/// `manifest_json` and `saves_dir` must be NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn save_relay_session_after_game(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    guard("session-after-game", || {
        let host = host()?;
        let manifest_json = text(manifest_json, "manifest_json")?;
        let saves_dir = text(saves_dir, "saves_dir")?;
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        let game = parse_session_game(&host, &store, manifest_json, saves_dir, false)?;
        let game_id = game.manifest.id.clone();
        let session = host.session_for(&game_id);
        let play = session.current_play();
        if !play.booted() && !session.final_push_in_flight.load(Ordering::SeqCst) {
            return Ok(api::success(
                "session-after-game",
                &serde_json::json!({
                    "game": game_id,
                    "state": "not_booted",
                    "message": "the game has not started yet",
                }),
            ));
        }
        if play.booted() && !play.pulled() {
            session.reset_play();
            return Ok(api::success(
                "session-after-game",
                &serde_json::json!({
                    "game": game_id,
                    "state": "sync_off",
                    "message": "this game started with save sync off",
                }),
            ));
        }
        let staged_path = AppDirs::from_vars(&host.vars)
            .data
            .join("ffi")
            .join(format!("{game_id}.manifest.json"));
        let args = vec![
            "push".to_string(),
            game_id.clone(),
            "--manifest".into(),
            staged_path.to_string_lossy().into_owned(),
            "--saves-dir".into(),
            saves_dir.to_string(),
            "--json".into(),
        ];
        cli::parse(&args)?;
        let bound = if timeout_ms == 0 {
            std::time::Duration::from_secs(86_400)
        } else {
            std::time::Duration::from_millis(timeout_ms.into())
        };
        let prepare_host = host.clone();
        let prepare_game_id = game_id.clone();
        let prepare_session = session.clone();
        let work_host = host.clone();
        let work_session = session.clone();
        match session::run_bounded(
            bound,
            || {
                stage_manifest(&prepare_host, manifest_json)?;
                let prepare_store = LocalStore::new(AppDirs::from_vars(&prepare_host.vars));
                prepare_store.save_game(&GameRecord {
                    manifest: game.manifest.clone(),
                    saves_dir: Some(game.saves_dir.clone()),
                })?;
                let _ = prepare_store.clear_mark_waiting(&prepare_game_id);
                if prepare_store.load_config().ok().flatten().is_some() {
                    let _ = prepare_store.mark_push_waiting(&prepare_game_id, stamp::now());
                }
                prepare_session
                    .final_push_in_flight
                    .store(true, Ordering::SeqCst);
                prepare_session.reset_play();
                Ok(())
            },
            move || {
                let _flight = FinalPushInFlightGuard(work_session.clone());
                let _active = ActiveSyncGuard::enter(&work_session);
                let line = run_json_with_host("push", work_host, args, None)?;
                let (rewritten, synced) = rewrite_after_game_envelope(line)?;
                if synced {
                    work_session
                        .last_synced
                        .store(stamp::now(), Ordering::SeqCst);
                }
                Ok(rewritten)
            },
        )? {
            session::Bounded::Done(line) => Ok(line),
            session::Bounded::Late => Ok(api::success(
                "session-after-game",
                &serde_json::json!({
                    "game": game_id,
                    "state": "late",
                    "message": format!(
                        "the push did not finish within {timeout_ms} ms; it goes on while the app runs, and the saves stay marked waiting for the next start"
                    ),
                }),
            )),
            session::Bounded::Taken => Ok(api::success(
                "session-after-game",
                &serde_json::json!({
                    "game": game_id,
                    "state": "taken",
                    "message": "a final push is already running",
                }),
            )),
        }
    })
}

/// Checkpoint push when the app moves to the background (`onPause`), keeping this device's
/// open-elsewhere mark and play session (#514). Runs synchronously on the calling worker thread
/// with no second timeout bound, never pulls under a running game, and does nothing before
/// `save_relay_session_before_game` or when the session started with save sync off.
///
/// # Safety
/// `manifest_json` and `saves_dir` must be NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn save_relay_session_background(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
) -> *mut c_char {
    guard("session-background", || {
        let host = host()?;
        let manifest_json = text(manifest_json, "manifest_json")?;
        let saves_dir = text(saves_dir, "saves_dir")?;
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        let game = parse_session_game(&host, &store, manifest_json, saves_dir, false)?;
        let session = host.session_for(&game.manifest.id);
        let play = session.current_play();
        let _active = ActiveSyncGuard::enter(&session);
        let creds = HostCreds(host.clone());
        let connector = HostConnector::new(&host);
        let prompt = SilentPrompt;
        let controller = Controller {
            game: &game,
            store: &store,
            creds: &creds,
            connector: &connector,
            prompt: &prompt,
            clock: stamp::now,
            log: Box::new(|_| {}),
        };
        let outcome = controller.sync_now(&play);
        if matches!(
            outcome,
            SyncNow::Synced | SyncNow::NothingNew | SyncNow::TakenOver
        ) && play.booted()
            && play.pulled()
        {
            session.last_synced.store(stamp::now(), Ordering::SeqCst);
        }
        Ok(api::success(
            "session-background",
            &serde_json::json!({
                "game": game.manifest.id,
                "outcome": sync_now_name(outcome),
                "code": outcome.code(),
            }),
        ))
    })
}

/// Retry writing this device's open-elsewhere mark when the app returns to the foreground
/// (`onResume`), if a prior background checkpoint left `mark_waiting` set (#514). Touches no
/// network when `mark_waiting` is false or when the game started with save sync off.
///
/// # Safety
/// `manifest_json` and `saves_dir` must be NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn save_relay_session_resume(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
) -> *mut c_char {
    guard("session-resume", || {
        let host = host()?;
        let manifest_json = text(manifest_json, "manifest_json")?;
        let saves_dir = text(saves_dir, "saves_dir")?;
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        let game = parse_session_game(&host, &store, manifest_json, saves_dir, false)?;
        let session = host.session_for(&game.manifest.id);
        let play = session.current_play();
        let was_waiting = store.mark_waiting(&game.manifest.id);
        let attempted = play.booted() && play.pulled() && was_waiting;
        let _active = ActiveSyncGuard::enter(&session);
        let creds = HostCreds(host.clone());
        let connector = HostConnector::new(&host);
        let prompt = SilentPrompt;
        let controller = Controller {
            game: &game,
            store: &store,
            creds: &creds,
            connector: &connector,
            prompt: &prompt,
            clock: stamp::now,
            log: Box::new(|_| {}),
        };
        controller.resume(&play);
        Ok(api::success(
            "session-resume",
            &serde_json::json!({
                "game": game.manifest.id,
                "booted": play.booted(),
                "attempted": attempted,
                "mark_waiting": store.mark_waiting(&game.manifest.id),
            }),
        ))
    })
}

/// Start an on-demand in-game checkpoint push ("Sync now", #514) on `SyncNowSlot`'s worker thread
/// and return at once. `data.started` is `false` when one is already running (never queued); poll
/// `save_relay_session_status` for `data.outcome` / `data.outcome_code`.
///
/// # Safety
/// `manifest_json` and `saves_dir` must be NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn save_relay_session_sync_now(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
) -> *mut c_char {
    guard("session-sync-now", || {
        let host = host()?;
        let manifest_json = text(manifest_json, "manifest_json")?;
        let saves_dir = text(saves_dir, "saves_dir")?;
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        let game = parse_session_game(&host, &store, manifest_json, saves_dir, false)?;
        let game_id = game.manifest.id.clone();
        let session = host.session_for(&game_id);
        let play = session.current_play();
        let worker_host = host.clone();
        let worker_session = session.clone();
        let started = SYNC_NOW.start(move || {
            let _active = ActiveSyncGuard::enter(&worker_session);
            let worker_store = LocalStore::new(AppDirs::from_vars(&worker_host.vars));
            let creds = HostCreds(worker_host.clone());
            let connector = HostConnector::new(&worker_host);
            let prompt = SilentPrompt;
            let controller = Controller {
                game: &game,
                store: &worker_store,
                creds: &creds,
                connector: &connector,
                prompt: &prompt,
                clock: stamp::now,
                log: Box::new(|_| {}),
            };
            let outcome = controller.sync_now(&play);
            if matches!(
                outcome,
                SyncNow::Synced | SyncNow::NothingNew | SyncNow::TakenOver
            ) && play.booted()
                && play.pulled()
            {
                worker_session
                    .last_synced
                    .store(stamp::now(), Ordering::SeqCst);
            }
            outcome
        });
        if started {
            session.seen_sync_now.store(true, Ordering::SeqCst);
        }
        Ok(api::success(
            "session-sync-now",
            &serde_json::json!({
                "game": game_id,
                "started": started,
            }),
        ))
    })
}

/// Offline session status for a game (#514): reads only the local config and credential store
/// (never the network), returning Sync now readiness (`ready`, `ready_code`), the last Sync now
/// result (`outcome`, `outcome_code`), `booted`, `pulled`, `restored_ready`, `push_waiting`,
/// `mark_waiting`, `last_synced`, and the configured `service` / `service_label`.
///
/// # Safety
/// `manifest_json` and `saves_dir` must be NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn save_relay_session_status(
    manifest_json: *const c_char,
    saves_dir: *const c_char,
) -> *mut c_char {
    guard("session-status", || {
        let host = host()?;
        let manifest_json = text(manifest_json, "manifest_json")?;
        let saves_dir = text(saves_dir, "saves_dir")?;
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        let game = parse_session_game(&host, &store, manifest_json, saves_dir, false)?;
        let session = host.session_for(&game.manifest.id);
        let play = session.current_play();
        let busy = SYNC_NOW.running()
            || session.active_syncs.load(Ordering::SeqCst) > 0
            || session.final_push_in_flight.load(Ordering::SeqCst);
        let creds = HostCreds(host.clone());
        let connector = HostConnector::new(&host);
        let prompt = SilentPrompt;
        let controller = Controller {
            game: &game,
            store: &store,
            creds: &creds,
            connector: &connector,
            prompt: &prompt,
            clock: stamp::now,
            log: Box::new(|_| {}),
        };
        let ready = controller.sync_now_ready(&play, busy);
        let restored_ready = controller.restored_into_game(&play);
        let outcome_code = if SYNC_NOW.running() {
            -1
        } else if session.seen_sync_now.load(Ordering::SeqCst) {
            SYNC_NOW.poll()
        } else {
            0
        };
        let configured_service = store
            .load_config()
            .ok()
            .flatten()
            .and_then(|cfg| Service::from_server(&cfg.server).ok());
        Ok(api::success(
            "session-status",
            &serde_json::json!({
                "game": game.manifest.id,
                "ready": sync_ready_name(ready),
                "ready_code": ready.code(),
                "outcome": sync_now_name_from_code(outcome_code),
                "outcome_code": outcome_code,
                "booted": play.booted(),
                "pulled": play.pulled(),
                "final_push_running": session.final_push_in_flight.load(Ordering::SeqCst),
                "restored_ready": restored_ready,
                "push_waiting": store.push_waiting(&game.manifest.id),
                "mark_waiting": store.mark_waiting(&game.manifest.id),
                "last_synced": session.last_synced.load(Ordering::SeqCst),
                "service": configured_service.map(Service::key),
                "service_label": configured_service.map(Service::label),
            }),
        ))
    })
}

/// What the one-download-at-a-time slot holds. Claiming, cancelling, cleaning up and replacing
/// the host all happen under this one lock, so none of them can interleave with another.
struct DownloadSlot {
    /// The run in flight, if any.
    active: Option<ActiveRun>,
    /// The id the next claimed run gets.
    next_run: u64,
}

struct ActiveRun {
    id: u64,
    /// This run's own stop flag: a cancel can only ever reach the run that was active when it
    /// took the lock, and a new run starts with a fresh flag.
    stop: Arc<AtomicBool>,
}

static DOWNLOAD: Mutex<DownloadSlot> = Mutex::new(DownloadSlot {
    active: None,
    next_run: 1,
});
/// The latest progress of the running (or last) download. Lock order: `DOWNLOAD`, then this.
static GAME_FILES_PROGRESS: Mutex<Option<Progress>> = Mutex::new(None);
/// Tests: the chunk size the C functions ask for (0 = the default).
static GAME_FILES_CHUNK: AtomicU64 = AtomicU64::new(0);

/// The version of the whole C interface (`save_relay_interface_version`): save sync and game
/// files. Raised only for a change a host must notice, that is one that breaks a host built
/// against the earlier header (`docs/adr/0007-compatibility-rule.md`).
pub const INTERFACE_VERSION: c_int = 1;

/// The version of the game-files part of the C interface (`save_relay_game_files_version`).
/// Raised only for a change a host must notice; existing signatures never change within one.
/// 1 shipped in 1.0.0-rc.3. 2 (#371): the standard layout is `game-files/<app_id>/<os>/` (the
/// flat folder of version 1 is still read in place), the two `_legacy` calls exist, plan data
/// carries `remote_root` and `bytes_free`, and the error code `storage_full` exists. 3 (#502)
/// adds `save_relay_game_files_installed`, the offline installed check behind the engine's
/// `installed`, which may finish an interrupted update but otherwise reads only file sizes. 4
/// (#818, PM ruling 2026-12-15) adds `save_relay_game_files_installed_with_verify`, the same
/// check with an explicit `verify` flag that also hashes every recorded file against the record.
/// 5 (#733) adds `save_relay_game_files_list`, the apps published for this system, so a host
/// knows whether it can show a library. 6 (#370) adds `save_relay_game_files_publish_external`,
/// which verifies and publishes one file the app downloaded itself. 7 (#882) adds
/// `save_relay_game_files_download_read_only`, the download that installs the game files
/// read-only.
pub const GAME_FILES_ABI_VERSION: c_int = 7;

/// The version of the home-network hub part of the C interface (`save_relay_hub_version`):
/// `1` when built with the `hub` feature, `0` when built without it (#532).
pub const HUB_ABI_VERSION: c_int = if cfg!(feature = "hub") { 1 } else { 0 };

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Tests: make the C functions ask for `bytes` per request instead of the 4 MiB default, so a
/// small fixture spans several chunks. 0 restores the default.
#[doc(hidden)]
pub fn set_game_files_chunk_for_tests(bytes: u64) {
    GAME_FILES_CHUNK.store(bytes, Ordering::SeqCst);
}

/// The layout a C call reads: the standard one, or the legacy root the host's own code names
/// (`legacy_root`, validated as a plain relative folder; never read from a manifest).
fn game_files_layout(legacy_root: Option<&str>) -> Result<gamefiles::Layout> {
    match legacy_root {
        None => Ok(gamefiles::Layout::Standard),
        Some(root) => {
            gamefiles::manifest::check_remote_root(root)?;
            Ok(gamefiles::Layout::Legacy {
                root: root.to_string(),
            })
        }
    }
}

/// Parse the `expect_build_ids` and `expect_abi` arguments of the `_expecting` functions:
/// `expect_build_ids` is a JSON array of the build ids this host accepts (compared without
/// regard to case; any one matching passes), or null for none; `expect_abi` is the runtime
/// ABI this host accepts (compared exactly), or null for none. An invalid array, or an
/// element that is not a string, is a usage error.
fn parse_expectations(
    expect_build_ids: Option<&str>,
    expect_abi: Option<&str>,
) -> Result<(Vec<String>, Option<String>)> {
    let build_ids = match expect_build_ids {
        None => Vec::new(),
        Some(raw) => {
            let parsed: Vec<String> = serde_json::from_str(raw).map_err(|_| {
                Error::Usage(format!(
                    "expect_build_ids is not a JSON array of strings: {raw}"
                ))
            })?;
            if parsed.iter().any(|id| id.is_empty()) {
                return Err(Error::Usage("expect_build_ids has an empty string".into()));
            }
            parsed
        }
    };
    let abi = match expect_abi {
        None | Some("") => None,
        Some(value) => Some(value.to_string()),
    };
    Ok((build_ids, abi))
}

fn game_files_options(
    host: &Host,
    layout: gamefiles::Layout,
    expect_build_ids: Vec<String>,
    expect_abi: Option<String>,
) -> Result<engine::Options> {
    let mut options = engine::Options {
        protected: protected_saves(host)?,
        layout,
        ..engine::Options::default()
    };
    let chunk = GAME_FILES_CHUNK.load(Ordering::SeqCst);
    if chunk > 0 {
        options.chunk = chunk;
    }
    options.expect_build_ids = expect_build_ids;
    options.expect_abi = expect_abi;
    Ok(options)
}

/// Every saves folder the library's remembered games name on this platform (the records
/// `save_relay_push` and `save_relay_pull` keep), so a game-file download never lands in one.
/// A record that cannot be read refuses the call (`destination_conflict`): the check never
/// passes by not looking.
fn protected_saves(host: &Host) -> Result<Vec<std::path::PathBuf>> {
    let store = LocalStore::new(AppDirs::from_vars(&host.vars));
    Ok(
        gamefiles::saves_folders(&store, Platform::current(), &host.vars)?
            .into_iter()
            .map(|(_, path)| path)
            .collect(),
    )
}

/// Holds the slot for one run; however the run ends (return, error or panic) the progress is
/// left in a terminal state and the slot is freed.
struct RunGuard {
    id: u64,
    reports_progress: bool,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut slot = lock(&DOWNLOAD);
        if self.reports_progress {
            // A run that did not reach `complete` or `cancelled` ended in an error or a panic:
            // a poller waiting for a terminal state must see one.
            if let Some(progress) = lock(&GAME_FILES_PROGRESS).as_mut() {
                if matches!(progress.state, State::Ready | State::Running) {
                    progress.state = State::Error;
                }
            }
        }
        if slot.active.as_ref().is_some_and(|run| run.id == self.id) {
            slot.active = None;
        }
    }
}

/// Take the slot, or fail with `busy`. The host is read under the same lock, so a replacement
/// (`save_relay_init`) either happens before the run, which then uses it, or is refused.
/// A cancellable run (`app_id` given) starts with a fresh stop flag and a `running` progress.
fn claim_download(app_id: Option<&str>) -> Result<(Arc<Host>, RunGuard, Arc<AtomicBool>)> {
    let mut slot = lock(&DOWNLOAD);
    if slot.active.is_some() {
        return Err(Error::Busy(
            "a game-file download is already running".into(),
        ));
    }
    let host = host()?;
    let id = slot.next_run;
    slot.next_run += 1;
    let stop = Arc::new(AtomicBool::new(false));
    slot.active = Some(ActiveRun {
        id,
        stop: stop.clone(),
    });
    if let Some(app_id) = app_id {
        let mut progress = Progress::new(app_id);
        progress.state = State::Running;
        *lock(&GAME_FILES_PROGRESS) = Some(progress);
    }
    Ok((
        host,
        RunGuard {
            id,
            reports_progress: app_id.is_some(),
        },
        stop,
    ))
}

/// Run `work` with the game-file source of the configured service. A refresh token the service
/// rotates goes to the app's `cred_set` the moment it is issued (`service::storing_rotation`);
/// a `cred_set` that fails ends the call with `token_not_stored`. Every service has a source
/// (`service::open_game_source`).
fn with_game_source<T>(
    host: &Arc<Host>,
    work: impl FnOnce(&dyn GameSource) -> Result<T>,
) -> Result<T> {
    let store = LocalStore::new(AppDirs::from_vars(&host.vars));
    let creds = HostCreds(host.clone());
    let opened = service::open_game_files_source(
        &store,
        &creds,
        transport_for(host),
        stamp::now,
        &host.clients,
    )?;
    service::storing_game_rotation(&opened, &creds, || work(opened.source.as_ref()))
}

/// What a game-file download would do: reads the app's manifest from the service and compares
/// it with `dest_dir` and `state_dir` by file size, changing nothing. Returns the envelope
/// `game-files-plan` whose `data` is the plan (files and bytes present, partial and missing,
/// and the files in the way). `dest_dir` is where the game's files go and `state_dir` where
/// the library keeps its checkpoints; both are app-private folders on the same file system,
/// neither inside the other and neither the saves folder. Blocks for one request.
///
/// # Safety
/// Each pointer is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_plan(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
) -> *mut c_char {
    guard("game-files-plan", || {
        let (app_id, dest, state) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
        );
        plan_game_files(app_id, dest, state, None, Vec::new(), None)
    })
}

/// `save_relay_game_files_plan` for an app whose files sit in a legacy folder the host names
/// (`legacy_root`, ACNH's `acnh-universal-game/android`): the manifest is
/// `<legacy_root>/manifest.json` (it may omit `app_id`) and the payload sits directly beside
/// it. The folder is read in place; nothing on the service is moved or rewritten. The root
/// comes from the host's own code, never from a manifest. Same envelope, `game-files-plan`.
///
/// # Safety
/// Each pointer is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_plan_legacy(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    legacy_root: *const c_char,
) -> *mut c_char {
    guard("game-files-plan", || {
        let (app_id, dest, state, root) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
            text(legacy_root, "legacy_root")?,
        );
        plan_game_files(app_id, dest, state, Some(root), Vec::new(), None)
    })
}

fn plan_game_files(
    app_id: &str,
    dest: &str,
    state: &str,
    legacy_root: Option<&str>,
    expect_build_ids: Vec<String>,
    expect_abi: Option<String>,
) -> Result<String> {
    let host = host()?;
    let options = game_files_options(
        &host,
        game_files_layout(legacy_root)?,
        expect_build_ids,
        expect_abi,
    )?;
    let plan = with_game_source(&host, |source| {
        engine::plan(
            source,
            app_id,
            std::path::Path::new(dest),
            std::path::Path::new(state),
            &options,
        )
    })?;
    Ok(api::success("game-files-plan", &plan))
}

/// Download (or resume) every file of `app_id` that `dest_dir` does not have yet. Blocks until
/// it finishes, fails or is cancelled, so call it from a background thread; poll
/// `save_relay_game_files_progress` from another. A killed process, a dead battery or a dropped
/// network loses at most one chunk: call it again and it continues. Returns the envelope
/// `game-files-download` whose `data` is the final progress, with `state` `complete`, or
/// `cancelled` after `save_relay_game_files_cancel`; a failure is the usual error envelope
/// with a `class` of `retryable`, `not_yet_uploaded`, `reauth_needed` or `fatal`. One download
/// runs at a time (`busy`).
///
/// # Safety
/// As `save_relay_game_files_plan`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_download(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
) -> *mut c_char {
    guard("game-files-download", || {
        let (app_id, dest, state) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
        );
        download_game_files(app_id, dest, state, None, Vec::new(), None, false)
    })
}

/// The apps published for this system (`HostOs`) on the configured service and, when one is
/// recorded, the second cloud: the envelope `game-files-list` whose `data` is `games` (each
/// `app_id` with the `clouds` it is on, sorted by id), `unreachable` (the clouds that did not
/// answer) and `reauth_needed` (the clouds that want a new sign-in). Lists folder names only,
/// caches nothing and changes no game file. It is the usual error envelope with a `class` when no
/// cloud answers (`reauth_needed` or `retryable`), and also when a cloud gives an answer the
/// library cannot use (`fatal`), even if the other cloud answered. Blocks for several requests.
#[no_mangle]
pub extern "C" fn save_relay_game_files_list() -> *mut c_char {
    guard("game-files-list", || {
        let host = host()?;
        let os = gamefiles::HostOs::current()
            .ok_or_else(|| Error::Usage("this system has no game-files folder name".into()))?;
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        let creds = HostCreds(host.clone());
        let found = service::with_game_files_remotes(
            &store,
            &creds,
            transport_for(&host),
            stamp::now,
            &host.clients,
            |clouds| gamefiles::library::published(clouds, os),
        )?;
        Ok(api::success("game-files-list", &found))
    })
}

/// Whether `app_id` is installed in `dest_dir` with its state in `state_dir`: the envelope
/// `game-files-installed` whose `data` is the engine's `Installed` (`app_id`, `ready`, `busy`,
/// `verified`, the first missing or wrong-size file as `missing`, the first file whose SHA-256
/// differs from the record as `changed`, and the adopt `hint`). This call is size-only: it never
/// runs the hash pass, so `verified` is false and `changed` is absent. Offline: it reads the
/// state and game folders only and makes no network request. It takes the state lock, so it
/// may block while it finishes an interrupted update; a download in this process holding the
/// lock answers `busy` without waiting. Without an interrupted update it checks sizes only and
/// never a file's contents, so it is safe on a UI thread. This differs from the compatibility
/// call `save_relay_game_files_status`, which hashes every file and takes an inline manifest.
///
/// # Safety
/// Each pointer is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_installed(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
) -> *mut c_char {
    guard("game-files-installed", || {
        let (app_id, dest, state) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
        );
        installed_game_files(app_id, dest, state, false)
    })
}

/// The `game-files-installed` answer for `save_relay_game_files_installed` and its `_with_verify`
/// companion: the same envelope and offline rules, choosing `engine::installed` (size only) or
/// `engine::installed_verified` (the hash pass) by `verify`.
fn installed_game_files(app_id: &str, dest: &str, state: &str, verify: bool) -> Result<String> {
    // The host must be initialised like every other game-files call, but its folders and
    // network are not used: the engine reads the two given folders only.
    let _host = host()?;
    let installed = if verify {
        engine::installed_verified(
            app_id,
            std::path::Path::new(dest),
            std::path::Path::new(state),
        )?
    } else {
        engine::installed(
            app_id,
            std::path::Path::new(dest),
            std::path::Path::new(state),
        )?
    };
    Ok(api::success("game-files-installed", &installed))
}

/// `save_relay_game_files_installed` with an explicit `verify` flag (any nonzero value asks for
/// the hash pass, 0 is the same as the call above): when set, every recorded file that passed
/// the size check is also hashed and compared with the install record, so `verified` is true
/// only when every file matched and `changed` names the first file whose SHA-256 differs (which
/// also makes `ready` false). Same envelope, offline rules, lock and `data`. Since version 4
/// (#818, PM ruling 2026-12-15; the new function adds and changes no signature).
///
/// # Safety
/// Each pointer is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_installed_with_verify(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    verify: c_int,
) -> *mut c_char {
    guard("game-files-installed", || {
        let (app_id, dest, state) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
        );
        installed_game_files(app_id, dest, state, verify != 0)
    })
}

/// `save_relay_game_files_download` for an app whose files sit in a legacy folder the host
/// names (see `save_relay_game_files_plan_legacy`). The same rules: it blocks, one download
/// runs at a time per process, a cancel keeps the checkpoint and a later call continues. A
/// partial legacy folder (the manifest is up, some files are not yet) installs what is there
/// and ends in `not_yet_uploaded`; the next call continues. Same envelope,
/// `game-files-download`.
///
/// # Safety
/// As `save_relay_game_files_plan_legacy`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_download_legacy(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    legacy_root: *const c_char,
) -> *mut c_char {
    guard("game-files-download", || {
        let (app_id, dest, state, root) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
            text(legacy_root, "legacy_root")?,
        );
        download_game_files(app_id, dest, state, Some(root), Vec::new(), None, false)
    })
}

/// `save_relay_game_files_plan` with build id and ABI expectations: `expect_build_ids` is a
/// JSON array of the build ids this host accepts (compared without regard to case; any one
/// matching passes), or null for none; `expect_abi` is the runtime ABI this host accepts
/// (compared exactly), or null for none. A manifest whose `build_id` or `nx_game_abi` is not
/// one the host accepts is refused (`incompatible_game_files`, class `fatal`) before any
/// range request.
///
/// # Safety
/// `app_id`, `dest_dir`, `state_dir` must each be a NUL-terminated string (a null one is
/// refused with a `usage` envelope); `expect_build_ids` and `expect_abi` may be null,
/// meaning no expectation.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_plan_expecting(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    expect_build_ids: *const c_char,
    expect_abi: *const c_char,
) -> *mut c_char {
    guard("game-files-plan", || {
        let (app_id, dest, state) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
        );
        let (expect_build_ids, expect_abi) = parse_expectations(
            optional_text(expect_build_ids, "expect_build_ids")?,
            optional_text(expect_abi, "expect_abi")?,
        )?;
        plan_game_files(app_id, dest, state, None, expect_build_ids, expect_abi)
    })
}

/// `save_relay_game_files_plan_legacy` with build id and ABI expectations, for an app whose
/// files sit in a legacy folder the host names (see `save_relay_game_files_plan_legacy`).
/// Same rules as `save_relay_game_files_plan_expecting`.
///
/// # Safety
/// `app_id`, `dest_dir`, `state_dir`, `legacy_root` must each be a NUL-terminated string
/// (a null one is refused with a `usage` envelope); `expect_build_ids` and `expect_abi`
/// may be null, meaning no expectation.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_plan_legacy_expecting(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    legacy_root: *const c_char,
    expect_build_ids: *const c_char,
    expect_abi: *const c_char,
) -> *mut c_char {
    guard("game-files-plan", || {
        let (app_id, dest, state, root) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
            text(legacy_root, "legacy_root")?,
        );
        let (expect_build_ids, expect_abi) = parse_expectations(
            optional_text(expect_build_ids, "expect_build_ids")?,
            optional_text(expect_abi, "expect_abi")?,
        )?;
        plan_game_files(
            app_id,
            dest,
            state,
            Some(root),
            expect_build_ids,
            expect_abi,
        )
    })
}

/// `save_relay_game_files_download` with build id and ABI expectations: `expect_build_ids`
/// is a JSON array of the build ids this host accepts (compared without regard to case; any
/// one matching passes), or null for none; `expect_abi` is the runtime ABI this host accepts
/// (compared exactly), or null for none. The arguments are parsed before the download claims
/// its run slot, so a bad `expect_build_ids` answers "usage" without touching the progress.
/// A manifest whose `build_id` or `nx_game_abi` is not one the host accepts is refused
/// (`incompatible_game_files`, class `fatal`) before any range request.
///
/// # Safety
/// As `save_relay_game_files_plan`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_download_expecting(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    expect_build_ids: *const c_char,
    expect_abi: *const c_char,
) -> *mut c_char {
    guard("game-files-download", || {
        let (app_id, dest, state) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
        );
        let (expect_build_ids, expect_abi) = parse_expectations(
            optional_text(expect_build_ids, "expect_build_ids")?,
            optional_text(expect_abi, "expect_abi")?,
        )?;
        download_game_files(
            app_id,
            dest,
            state,
            None,
            expect_build_ids,
            expect_abi,
            false,
        )
    })
}

/// `save_relay_game_files_download_legacy` with build id and ABI expectations, for an app
/// whose files sit in a legacy folder the host names (see
/// `save_relay_game_files_download_legacy`). Same rules as
/// `save_relay_game_files_download_expecting`.
///
/// # Safety
/// As `save_relay_game_files_plan`.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_download_legacy_expecting(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    legacy_root: *const c_char,
    expect_build_ids: *const c_char,
    expect_abi: *const c_char,
) -> *mut c_char {
    guard("game-files-download", || {
        let (app_id, dest, state, root) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
            text(legacy_root, "legacy_root")?,
        );
        let (expect_build_ids, expect_abi) = parse_expectations(
            optional_text(expect_build_ids, "expect_build_ids")?,
            optional_text(expect_abi, "expect_abi")?,
        )?;
        download_game_files(
            app_id,
            dest,
            state,
            Some(root),
            expect_build_ids,
            expect_abi,
            false,
        )
    })
}

/// `save_relay_game_files_download` with the game files installed read-only, as
/// `game-files download --read-only` does (#497): once the download is complete every file the
/// manifest names, and every folder under `dest_dir` that holds nothing else, has no write
/// permission (the read-only attribute on Windows). `dest_dir` itself, `user/`, `root/user/`,
/// `root/config.ini`, `logs/` and saves folders are never changed. One function for all four
/// plain forms: a null `legacy_root` is the standard layout (otherwise as
/// `save_relay_game_files_download_legacy`, so an empty one is `usage`), and `expect_build_ids`
/// and `expect_abi` are those of `save_relay_game_files_download_expecting`. Same envelope,
/// `game-files-download`, data, progress, cancel, one-download slot and errors.
///
/// The lock is recorded when an install completes, and every later download with the same folder
/// paths, updates included, keeps it; there is no unlock. A call that did not complete records
/// nothing, and a folder that moved is not recognised, so ask on every download. A lock that
/// cannot be set is `io` (class `fatal`), with the files already installed. Blocks, so never
/// call it on a UI thread. Since version 7 (#882).
///
/// # Safety
/// `app_id`, `dest_dir`, `state_dir` must each be a NUL-terminated string (a null one is
/// refused with a `usage` envelope); `legacy_root`, `expect_build_ids` and `expect_abi` may
/// each be null.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_download_read_only(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    legacy_root: *const c_char,
    expect_build_ids: *const c_char,
    expect_abi: *const c_char,
) -> *mut c_char {
    guard("game-files-download", || {
        let (app_id, dest, state) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
        );
        let root = optional_text(legacy_root, "legacy_root")?;
        let (expect_build_ids, expect_abi) = parse_expectations(
            optional_text(expect_build_ids, "expect_build_ids")?,
            optional_text(expect_abi, "expect_abi")?,
        )?;
        download_game_files(
            app_id,
            dest,
            state,
            root,
            expect_build_ids,
            expect_abi,
            true,
        )
    })
}

fn download_game_files(
    app_id: &str,
    dest: &str,
    state: &str,
    legacy_root: Option<&str>,
    expect_build_ids: Vec<String>,
    expect_abi: Option<String>,
    read_only: bool,
) -> Result<String> {
    let (host, _run, stop) = claim_download(Some(app_id))?;
    let mut observe = |progress: &Progress| {
        *lock(&GAME_FILES_PROGRESS) = Some(progress.clone());
    };
    let mut options = game_files_options(
        &host,
        game_files_layout(legacy_root)?,
        expect_build_ids,
        expect_abi,
    )?;
    options.read_only = read_only;
    let done = with_game_source(&host, |source| {
        engine::run(
            source,
            app_id,
            std::path::Path::new(dest),
            std::path::Path::new(state),
            &options,
            &stop,
            &mut observe,
        )
    })?;
    Ok(api::success("game-files-download", &done))
}

/// Verify one file the app downloaded itself and take it into the install: the entry `path` of
/// `manifest_json`, with its bytes at `downloaded_file` (an absolute path outside `dest_dir`,
/// `state_dir` and every saves folder). Returns the envelope `game-files-publish-external` whose
/// `data` is `path`, `state` (`published`: in `dest_dir`; `staged`: verified and kept for the
/// call that brings the last file), `files_done`, `files_total`, `ready` and, while not ready,
/// `missing` (the first manifest path still to hand over, a staged file found damaged included).
/// A file there that matches neither the manifest nor the install record is never replaced:
/// handing over its path is `destination_conflict` until that file is moved away or removed.
///
/// On ok the library owns the file and it is gone from its old path. On an error it is still at
/// that path, unless it had already reached the game folder or an update that had begun its
/// commit; the same call then works with nothing there. A file that fails the size or SHA-256
/// check is `integrity_failed` and never moved. Blocks while it hashes, so never call it on a
/// UI thread; it takes the one-download slot (`busy`), cannot be cancelled and makes no network
/// request. Since version 6 (#370).
///
/// # Safety
/// Each pointer is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_publish_external(
    app_id: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
    manifest_json: *const c_char,
    path: *const c_char,
    downloaded_file: *const c_char,
) -> *mut c_char {
    guard("game-files-publish-external", || {
        let (app_id, dest, state) = (
            text(app_id, "app_id")?,
            text(dest_dir, "dest_dir")?,
            text(state_dir, "state_dir")?,
        );
        let (manifest, path, file) = (
            text(manifest_json, "manifest_json")?,
            text(path, "path")?,
            text(downloaded_file, "downloaded_file")?,
        );
        let (host, _run, _stop) = claim_download(None)?;
        let options = game_files_options(&host, game_files_layout(None)?, Vec::new(), None)?;
        let manifest = gamefiles::manifest::parse(manifest.as_bytes(), app_id)?;
        let done = engine::external::publish_file(
            &manifest,
            path,
            std::path::Path::new(file),
            std::path::Path::new(dest),
            std::path::Path::new(state),
            &options,
        )?;
        Ok(api::success("game-files-publish-external", &done))
    })
}

/// The latest progress of the running or last game-file download: the envelope
/// `game-files-progress` whose `data` has `state`, `files_done`, `files_total`, `bytes_done`,
/// `bytes_total` and `current`, or `null` before any download. Cheap; poll it twice a second.
#[no_mangle]
pub extern "C" fn save_relay_game_files_progress() -> *mut c_char {
    guard("game-files-progress", || {
        let progress = lock(&GAME_FILES_PROGRESS).clone();
        Ok(api::success("game-files-progress", &progress))
    })
}

/// Ask the running download to stop after the chunk it is on has been made durable. The
/// download call then returns `cancelled`, and a later download continues from there. The
/// envelope `game-files-cancel` says in `data.running` whether a download was running.
#[no_mangle]
pub extern "C" fn save_relay_game_files_cancel() -> *mut c_char {
    guard("game-files-cancel", || {
        // Under the claim's lock: the cancel reaches the run that is active right now, never a
        // later one, and a call that is only waiting to start cannot erase it.
        let slot = lock(&DOWNLOAD);
        let running = match slot.active.as_ref().map(|run| &run.stop) {
            Some(stop) => {
                stop.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        };
        drop(slot);
        Ok(api::success(
            "game-files-cancel",
            &serde_json::json!({ "running": running }),
        ))
    })
}

/// The version of the whole C interface (`INTERFACE_VERSION`, 1 today): a host built against one
/// header can check at start-up that the library it loaded speaks the same one. No allocation,
/// no envelope, callable before `save_relay_init`.
#[no_mangle]
pub extern "C" fn save_relay_interface_version() -> c_int {
    INTERFACE_VERSION
}

/// The version of the game-files functions (`GAME_FILES_ABI_VERSION`, 7 today): a host built
/// against one header can check at start-up that the library it loaded speaks the same one.
#[no_mangle]
pub extern "C" fn save_relay_game_files_version() -> c_int {
    GAME_FILES_ABI_VERSION
}

/// Remove the library's checkpoints and `.part` files in `state_dir` (never anything in the
/// game folder), so the next download starts every unfinished file again. Refused with `busy`
/// while a download runs. `data.cleaned` is false, and nothing was removed, while an unfinished
/// update is waiting for a game folder that is not there.
///
/// # Safety
/// `state_dir` is null (refused) or a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_cleanup(state_dir: *const c_char) -> *mut c_char {
    guard("game-files-cleanup", || {
        let state = text(state_dir, "state_dir")?;
        // Held across the cleanup: a download cannot start between the check and the removal,
        // and cannot have its fresh progress wiped by the reset below.
        let slot = lock(&DOWNLOAD);
        if slot.active.is_some() {
            return Err(Error::Busy("a game-file download is running".into()));
        }
        let cleaned = engine::cleanup(std::path::Path::new(state))?;
        *lock(&GAME_FILES_PROGRESS) = None;
        drop(slot);
        Ok(api::success(
            "game-files-cleanup",
            &serde_json::json!({ "cleaned": cleaned }),
        ))
    })
}

/// Free a string any function above returned. Null is ignored.
///
/// # Safety
/// `pointer` is null or came from this library and has not been freed.
#[no_mangle]
pub unsafe extern "C" fn save_relay_free(pointer: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !pointer.is_null() {
            drop(CString::from_raw(pointer));
        }
    }));
}

/// Compatibility wrapper (#324) over the `gamefiles` engine: download the files of an inline
/// manifest from the configured service resumably. New code uses `save_relay_game_files_download`.
///
/// # Safety
/// `manifest_json` and `dest_dir` must be NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn save_relay_download_game_files(
    manifest_json: *const c_char,
    dest_dir: *const c_char,
) -> *mut c_char {
    guard("game-files", || {
        let manifest_str = text(manifest_json, "manifest_json")?;
        let dest = text(dest_dir, "dest_dir")?;
        let manifest = GameFilesManifest::parse(manifest_str)?;
        // Holds the one-download slot like the functions above (so it also keeps
        // `save_relay_init` out), is cancelled by `save_relay_game_files_cancel` like the others,
        // and reports no progress.
        let (host, _run, stop) = claim_download(None)?;
        let protected = protected_saves(&host)?;
        let report = with_game_source(&host, |source| {
            game_files::download_game_files_until(
                source,
                &manifest,
                std::path::Path::new(dest),
                game_files::DEFAULT_CHUNK_SIZE,
                &protected,
                &stop,
            )
        })?;
        Ok(api::success("game-files", &report))
    })
}

/// Compatibility wrapper (#324): what `dest_dir` already holds of an inline manifest, offline.
/// New code uses `save_relay_game_files_plan`.
///
/// # Safety
/// `manifest_json` and `dest_dir` must be NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn save_relay_game_files_status(
    manifest_json: *const c_char,
    dest_dir: *const c_char,
) -> *mut c_char {
    guard("game-files-status", || {
        let _host = host()?;
        let manifest_str = text(manifest_json, "manifest_json")?;
        let dest = text(dest_dir, "dest_dir")?;
        let manifest = GameFilesManifest::parse(manifest_str)?;
        let status = game_files::status_game_files(&manifest, std::path::Path::new(dest))?;
        Ok(api::success("game-files-status", &status))
    })
}

// ---------------------------------------------------------------------------------------------
// Phone home-network hub C interface (#532, #534): discovery, offline paired-hub status, two-step
// six-digit pairing, and resumable manifest-driven pull sharing the one-download-at-a-time
// game-files slot (`claim_download`, `GAME_FILES_PROGRESS`, `save_relay_game_files_progress`,
// `save_relay_game_files_cancel`).
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see
// NOTICE): crates/runtime/src/hub_android.rs (lines 17-55, 79-98, 102-127, 129-219, 224-261),
// whose discovery and framed hub channel adapted iannitram/totk-universal at 80148e16.
// ---------------------------------------------------------------------------------------------

/// Default mDNS browse window (ms) when `save_relay_hub_pull` resolves a paired hub with an
/// omitted/empty `address` (matches `src/cli/hub.rs`'s `DEFAULT_WAIT_MS`).
#[cfg(feature = "hub")]
const DEFAULT_HUB_WAIT_MS: u64 = 2000;

/// Tests: optional override for `DEFAULT_HUB_WAIT_MS` (`u64::MAX` = use `DEFAULT_HUB_WAIT_MS`;
/// `0` = resolve from `hub.json` offline without starting mDNS multicast on non-Linux runners).
#[cfg(feature = "hub")]
static HUB_WAIT_MS_OVERRIDE: AtomicU64 = AtomicU64::new(u64::MAX);

/// Tests: override the mDNS browse timeout (ms) used when `save_relay_hub_pull` resolves a paired
/// hub with a null or empty `address` (`None` restores `DEFAULT_HUB_WAIT_MS`).
#[cfg(feature = "hub")]
#[doc(hidden)]
pub fn set_hub_wait_ms_for_tests(wait_ms: Option<u64>) {
    HUB_WAIT_MS_OVERRIDE.store(wait_ms.unwrap_or(u64::MAX), Ordering::SeqCst);
}

/// An in-progress device pairing exchange waiting for `save_relay_hub_pair_finish`.
#[cfg(feature = "hub")]
struct PendingHubPair {
    pairing: crate::hub::DevicePairing,
    host: Arc<Host>,
    app_id: String,
    hub_name: String,
    addr: std::net::SocketAddr,
}

#[cfg(feature = "hub")]
impl PendingHubPair {
    /// End an unanswered pairing attempt as Back (`finish(false)`), writing no peer or hub record.
    fn decline(self) {
        let app_dir = app_hub_dir(&self.host, &self.app_id);
        let creds = HostCreds(self.host.clone());
        let peers = crate::hub::HubPeers {
            hub_dir: &app_dir,
            store: &creds,
            app: &self.app_id,
        };
        let _ = self.pairing.finish(false, &self.hub_name, &peers);
    }
}

/// Process-wide slot holding at most one pending two-step phone pairing exchange (#532).
#[cfg(feature = "hub")]
static PENDING_HUB_PAIR: Mutex<Option<PendingHubPair>> = Mutex::new(None);

/// Per-app hub state folder `<data>/save-relay/hub/<app_id>` matching `src/cli/hub.rs`.
#[cfg(feature = "hub")]
fn app_hub_dir(host: &Host, app_id: &str) -> PathBuf {
    AppDirs::from_vars(&host.vars).data.join("hub").join(app_id)
}

/// Current target OS for phone/desktop hub operations (`HostOs::Threeds` does not use the hub wire).
#[cfg(feature = "hub")]
fn hub_target_os() -> Result<crate::gamefiles::HostOs> {
    crate::gamefiles::HostOs::current()
        .filter(|os| *os != crate::gamefiles::HostOs::Threeds)
        .ok_or_else(|| Error::Hub("this platform cannot use a home-network hub".into()))
}

/// Whether `name` is valid both on the hub routing wire (`name_ok`) and as a `peers.json` entry.
#[cfg(feature = "hub")]
fn hub_peer_name_ok(name: &str) -> bool {
    crate::hub::name_ok(name)
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

/// Validate a non-empty peer or hub name against routing and filesystem/account rules.
#[cfg(feature = "hub")]
fn check_hub_peer_name(label: &str, name: &str) -> Result<String> {
    let trimmed = name.trim();
    if !hub_peer_name_ok(trimmed) {
        return Err(Error::Usage(format!(
            "{label} must be 1-128 UTF-8 bytes with no control characters, '/', '\\' or '..'"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Parse and validate a home-network `<ip:port>` hub socket address (non-zero port, home-network IP).
#[cfg(feature = "hub")]
fn check_hub_socket_addr(text: &str) -> Result<std::net::SocketAddr> {
    let trimmed = text.trim();
    let address = trimmed.parse::<std::net::SocketAddr>().map_err(|_| {
        Error::Usage(format!(
            "address must be an <ip:port> socket address (got '{text}')"
        ))
    })?;
    if address.port() == 0 {
        return Err(Error::Usage(
            "address port must be from 1 to 65535 (got 0)".into(),
        ));
    }
    if address.ip().is_unspecified() || !crate::hub::is_home_network(address.ip()) {
        return Err(Error::Usage(format!(
            "address {} is outside the home network",
            address.ip()
        )));
    }
    Ok(address)
}

/// Generate a fresh random fallback device label (`device-` + 12 hex digits) when no host name is usable.
#[cfg(feature = "hub")]
fn random_hub_device_label() -> String {
    let mut bytes = [0u8; 6];
    if getrandom::getrandom(&mut bytes).is_ok() {
        let mut hex = String::with_capacity(19);
        hex.push_str("device-");
        for byte in bytes {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    } else {
        format!("device-{:x}", std::process::id())
    }
}

/// Resolve and persist this host's hub device label under `<config>/save-relay/hub/device-id.txt`
/// so `save_relay_hub_pair_start` and later `save_relay_hub_pull` calls always present the same
/// paired device name even when cloud save sync has not been set up or changes later.
#[cfg(feature = "hub")]
fn hub_device_name(host: &Host) -> Result<String> {
    let dirs = AppDirs::from_vars(&host.vars);
    let hub_cfg_dir = dirs.config.join("hub");
    let id_path = hub_cfg_dir.join("device-id.txt");
    if let Ok(existing) = std::fs::read_to_string(&id_path) {
        let trimmed = existing.trim();
        if hub_peer_name_ok(trimmed) {
            return Ok(trimmed.to_owned());
        }
    }
    let store = LocalStore::new(dirs);
    let from_config = store
        .load_config()
        .ok()
        .flatten()
        .map(|cfg| cfg.device)
        .filter(|name| hub_peer_name_ok(name));
    let chosen = match from_config {
        Some(device) => device,
        None => {
            let machine = crate::platform::machine_name();
            let unusable_localhost =
                cfg!(target_os = "android") && machine.eq_ignore_ascii_case("localhost");
            if !unusable_localhost && hub_peer_name_ok(&machine) {
                machine
            } else {
                random_hub_device_label()
            }
        }
    };
    std::fs::create_dir_all(&hub_cfg_dir)
        .map_err(|e| Error::Io(format!("cannot create {}: {e}", hub_cfg_dir.display())))?;
    craft_atomic::atomic_write(&id_path, format!("{chosen}\n").as_bytes())
        .map_err(|e| Error::Io(format!("cannot write {}: {e}", id_path.display())))?;
    Ok(chosen)
}

/// Keep only discovered hubs whose `targets` include `target` and convert them into `api::HubFound` records.
#[cfg(feature = "hub")]
fn filter_discovered_hubs(
    found: Vec<crate::hub::Found>,
    target: crate::gamefiles::HostOs,
) -> Vec<api::HubFound> {
    found
        .into_iter()
        .filter(|hub| hub.targets.contains(&target))
        .map(|hub| api::HubFound {
            hub: hub.hub,
            addr: hub.addr.to_string(),
            port: u64::from(hub.port),
            targets: hub
                .targets
                .into_iter()
                .map(|os| os.token().to_string())
                .collect(),
        })
        .collect()
}

/// Refuse a `dest_dir` or `state_dir` that overlaps save-relay's own `config` or `data` folders.
#[cfg(feature = "hub")]
fn refuse_host_dir_overlap(
    host: &Host,
    dest: &std::path::Path,
    state: &std::path::Path,
) -> Result<()> {
    let resolve = |p: &std::path::Path| {
        crate::gamefiles::fsx::resolve_lenient(p).unwrap_or_else(|_| p.to_path_buf())
    };
    let fold = |p: &std::path::Path| -> Vec<String> {
        p.components()
            .map(|c| {
                let s = c.as_os_str().to_string_lossy().into_owned();
                if cfg!(any(
                    windows,
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "android"
                )) {
                    s.to_lowercase()
                } else {
                    s
                }
            })
            .collect()
    };
    let overlaps = |a: &[String], b: &[String]| a.starts_with(b) || b.starts_with(a);

    let dirs = AppDirs::from_vars(&host.vars);
    let dest_key = fold(&resolve(dest));
    let state_key = fold(&resolve(state));
    for (what, own) in [
        ("save-relay's config folder", dirs.config),
        ("save-relay's data folder", dirs.data),
    ] {
        let own_key = fold(&resolve(&own));
        if overlaps(&dest_key, &own_key) {
            return Err(Error::DestinationConflict(format!(
                "the game folder may not overlap {what}"
            )));
        }
        if overlaps(&state_key, &own_key) {
            return Err(Error::DestinationConflict(format!(
                "the state folder may not overlap {what}"
            )));
        }
    }
    Ok(())
}

/// Standard `Error::Hub` returned when save-relay was compiled without the `hub` Cargo feature.
#[cfg(not(feature = "hub"))]
fn hub_disabled_error() -> Error {
    Error::Hub("built without the hub feature".into())
}

/// Discover hubs on the home network serving `app_id` for this platform (`HostOs::current()`),
/// waiting up to `timeout_ms` milliseconds (`command` `"hub-find"`).
#[cfg(feature = "hub")]
unsafe fn hub_discover_impl(app_id: *const c_char, timeout_ms: u32) -> Result<String> {
    let _host = host()?;
    let app_id = text(app_id, "app_id")?;
    gamefiles::manifest::check_app_id(app_id)?;
    let target = hub_target_os()?;
    if timeout_ms == 0 {
        return Ok(api::success(
            "hub-find",
            &api::HubFindData { hubs: Vec::new() },
        ));
    }
    let found = crate::hub::discover(app_id, u64::from(timeout_ms))?;
    let hubs = filter_discovered_hubs(found, target);
    Ok(api::success("hub-find", &api::HubFindData { hubs }))
}

/// Stub returning error code `"hub"` when compiled without the `hub` feature.
#[cfg(not(feature = "hub"))]
unsafe fn hub_discover_impl(app_id: *const c_char, timeout_ms: u32) -> Result<String> {
    let _ = (app_id, timeout_ms);
    Err(hub_disabled_error())
}

/// Read the offline paired-hub record (`hub.json` + `peers.json`) for `app_id` without running
/// mDNS discovery (`command` `"hub-paired"`).
#[cfg(feature = "hub")]
unsafe fn hub_paired_impl(app_id: *const c_char) -> Result<String> {
    let host = host()?;
    let app_id = text(app_id, "app_id")?;
    gamefiles::manifest::check_app_id(app_id)?;
    let app_dir = app_hub_dir(&host, app_id);
    let creds = HostCreds(host.clone());
    let paired = crate::hub::read_paired_state(&app_dir, &creds, app_id)?;
    let (hub_name, hub_address) = match paired.hub {
        Some((name, addr)) => (name, addr.to_string()),
        None => (String::new(), String::new()),
    };
    Ok(api::success(
        "hub-paired",
        &api::HubPairedData {
            app_id: app_id.to_string(),
            hub_name,
            hub_address,
            peers: paired.peers,
        },
    ))
}

/// Stub returning error code `"hub"` when compiled without the `hub` feature.
#[cfg(not(feature = "hub"))]
unsafe fn hub_paired_impl(app_id: *const c_char) -> Result<String> {
    let _ = app_id;
    Err(hub_disabled_error())
}

/// Begin two-step six-digit numeric-comparison pairing with `hub_name` at `address`, ending any
/// unanswered earlier attempt as Back first (`command` `"hub-pair"`).
#[cfg(feature = "hub")]
unsafe fn hub_pair_start_impl(
    app_id: *const c_char,
    address: *const c_char,
    hub_name: *const c_char,
) -> Result<String> {
    let host = host()?;
    let (app_id, address, hub_name) = (
        text(app_id, "app_id")?,
        text(address, "address")?,
        text(hub_name, "hub_name")?,
    );
    gamefiles::manifest::check_app_id(app_id)?;
    let sock = check_hub_socket_addr(address)?;
    let hub_name = check_hub_peer_name("hub_name", hub_name)?;
    let target = hub_target_os()?;
    let device = hub_device_name(&host)?;

    if let Some(old) = lock(&PENDING_HUB_PAIR).take() {
        old.decline();
    }

    let route_wire = crate::hub::RouteWire::for_app(app_id);
    let pair_wire = crate::hub::PairWire::for_app(app_id);
    let pairing =
        crate::hub::DevicePairing::connect(sock, &route_wire, &pair_wire, &device, target)?;
    let digits = pairing.digits().to_string();
    let addr_text = sock.to_string();
    let prompt = api::HubPairPromptData {
        app_id: app_id.to_string(),
        hub: hub_name.clone(),
        address: addr_text,
        digits,
    };
    {
        let mut slot = lock(&PENDING_HUB_PAIR);
        if let Some(raced) = slot.take() {
            raced.decline();
        }
        *slot = Some(PendingHubPair {
            pairing,
            host,
            app_id: app_id.to_string(),
            hub_name,
            addr: sock,
        });
    }
    Ok(api::success("hub-pair", &prompt))
}

/// Stub returning error code `"hub"` when compiled without the `hub` feature.
#[cfg(not(feature = "hub"))]
unsafe fn hub_pair_start_impl(
    app_id: *const c_char,
    address: *const c_char,
    hub_name: *const c_char,
) -> Result<String> {
    let _ = (app_id, address, hub_name);
    Err(hub_disabled_error())
}

/// Finish the pending pairing attempt started by `save_relay_hub_pair_start` (`accept != 0`
/// confirms and stores the pairing key in `HostCreds`; `accept == 0` declines as Back).
#[cfg(feature = "hub")]
fn hub_pair_finish_impl(accept: c_int) -> Result<String> {
    let _host = host()?;
    let pending = lock(&PENDING_HUB_PAIR).take().ok_or_else(|| {
        Error::Hub("no pairing is waiting: call save_relay_hub_pair_start first".into())
    })?;
    let app_dir = app_hub_dir(&pending.host, &pending.app_id);
    let creds = HostCreds(pending.host.clone());
    let peers = crate::hub::HubPeers {
        hub_dir: &app_dir,
        store: &creds,
        app: &pending.app_id,
    };
    let accepted = accept != 0;
    pending
        .pairing
        .finish(accepted, &pending.hub_name, &peers)?;
    Ok(api::success(
        "hub-pair",
        &api::HubPairData {
            app_id: pending.app_id,
            hub: pending.hub_name,
            address: pending.addr.to_string(),
        },
    ))
}

/// Stub returning error code `"hub"` when compiled without the `hub` feature.
#[cfg(not(feature = "hub"))]
fn hub_pair_finish_impl(accept: c_int) -> Result<String> {
    let _ = accept;
    Err(hub_disabled_error())
}

/// Pull published game files for `app_id` and `HostOs::current()` from a paired home-network hub
/// into `dest_dir` staged under `state_dir`, sharing the one-download-at-a-time game-files slot.
#[cfg(feature = "hub")]
unsafe fn hub_pull_impl(
    app_id: *const c_char,
    address: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
) -> Result<String> {
    let (app_id, raw_addr, dest, state) = (
        text(app_id, "app_id")?,
        optional_text(address, "address")?,
        text(dest_dir, "dest_dir")?,
        text(state_dir, "state_dir")?,
    );
    if dest.is_empty() {
        return Err(Error::Usage("dest_dir must not be empty".into()));
    }
    if state.is_empty() {
        return Err(Error::Usage("state_dir must not be empty".into()));
    }
    let explicit_addr = match raw_addr.map(str::trim).filter(|s| !s.is_empty()) {
        Some(addr_text) => Some(check_hub_socket_addr(addr_text)?),
        None => None,
    };

    let (host, _run, stop) = claim_download(Some(app_id))?;
    gamefiles::manifest::check_app_id(app_id)?;
    let target = hub_target_os()?;
    let dest_path = std::path::Path::new(dest);
    let state_path = std::path::Path::new(state);
    refuse_host_dir_overlap(&host, dest_path, state_path)?;
    let protected = protected_saves(&host)?;
    let device = hub_device_name(&host)?;

    let app_dir = app_hub_dir(&host, app_id);
    let creds = HostCreds(host.clone());
    let (resolved_addr, chosen_hub) = match explicit_addr {
        Some(addr) => (addr, None),
        None => {
            let known = crate::hub::read_peers(&app_dir, &creds, app_id)?;
            let configured_wait = match HUB_WAIT_MS_OVERRIDE.load(Ordering::SeqCst) {
                u64::MAX => DEFAULT_HUB_WAIT_MS,
                override_ms => override_ms,
            };
            let wait_ms = if known.is_empty() { 0 } else { configured_wait };
            let choice = crate::hub::find_paired(&app_dir, &creds, app_id, target, wait_ms)?;
            (choice.hub_address, Some(choice.hub_name))
        }
    };

    let hub_peers = crate::hub::HubPeers {
        hub_dir: &app_dir,
        store: &creds,
        app: app_id,
    };
    let route_wire = crate::hub::RouteWire::for_app(app_id);
    let files_wire = crate::hub::FilesWire::for_app(app_id);
    let addr_text = resolved_addr.to_string();

    let mut on_progress = |done: u64, total: u64| {
        if let Some(progress) = lock(&GAME_FILES_PROGRESS).as_mut() {
            progress.state = State::Running;
            progress.bytes_done = done;
            progress.bytes_total = total;
        }
    };
    let mut pull_opts = crate::hub::PullOptions::new(&stop, &mut on_progress);
    pull_opts.engine.protected = protected;
    let chunk = GAME_FILES_CHUNK.load(Ordering::SeqCst);
    if chunk > 0 {
        pull_opts.engine.chunk = chunk;
    }

    let (hub_name, outcome_pull) = crate::hub::pull_hub(
        resolved_addr,
        &route_wire,
        &files_wire,
        &device,
        target,
        chosen_hub.as_deref(),
        &hub_peers,
        dest_path,
        state_path,
        &mut pull_opts,
    )?;
    let report = outcome_pull.into_report();
    *lock(&GAME_FILES_PROGRESS) = Some(report.progress.clone());
    let state_str = match report.progress.state {
        State::Cancelled => "cancelled",
        _ => "complete",
    };
    let data = api::HubPullData {
        app_id: app_id.to_string(),
        hub: hub_name,
        address: addr_text,
        state: state_str.to_string(),
        build_id: report.build_id,
        files_done: report.progress.files_done,
        files_total: report.progress.files_total,
        bytes_done: report.progress.bytes_done,
        bytes_total: report.progress.bytes_total,
        downloaded_files: report.downloaded_files,
        skipped_files: report.skipped_files,
        bytes_fetched: report.bytes_fetched,
    };
    Ok(api::success("hub-pull", &data))
}

/// Stub returning error code `"hub"` when compiled without the `hub` feature.
#[cfg(not(feature = "hub"))]
unsafe fn hub_pull_impl(
    app_id: *const c_char,
    address: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
) -> Result<String> {
    let _ = (app_id, address, dest_dir, state_dir);
    Err(hub_disabled_error())
}

/// The version of the home-network hub functions (`HUB_ABI_VERSION`: `1` when built with the `hub`
/// feature, `0` when built without it). No allocation, no envelope, callable before
/// `save_relay_init` (#532).
#[no_mangle]
pub extern "C" fn save_relay_hub_version() -> c_int {
    HUB_ABI_VERSION
}

/// Discover home-network hubs over mDNS serving `app_id` and this platform (`HostOs::current()`),
/// waiting up to `timeout_ms` milliseconds (#532). When `timeout_ms == 0`, validates `host()` and
/// `app_id` and returns an empty `hubs` list immediately without starting mDNS. Returns the
/// `"hub-find"` envelope (`HubFindData`).
///
/// # Safety
/// `app_id` is null (refused) or a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_hub_discover(
    app_id: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    guard("hub-find", || hub_discover_impl(app_id, timeout_ms))
}

/// Read the remembered paired hub (`hub.json`) and paired peer names (`peers.json`) for `app_id`
/// under `<data>/save-relay/hub/<app_id>/` without touching mDNS or the network (#532). Returns
/// the `"hub-paired"` envelope (`HubPairedData`: `app_id`, `hub_name`, `hub_address`, `peers`;
/// `hub_name` and `hub_address` are `""` when no paired hub is remembered).
///
/// # Safety
/// `app_id` is null (refused) or a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_hub_paired(app_id: *const c_char) -> *mut c_char {
    guard("hub-paired", || hub_paired_impl(app_id))
}

/// Start pairing with the home-network hub `hub_name` at `address` (`"<ip>:<port>"`) for `app_id`
/// (#532): runs the X25519 + commitment key exchange, holds the pending `DevicePairing` attempt in
/// memory (ending any unanswered earlier attempt as Back first), and returns the `"hub-pair"`
/// envelope (`HubPairPromptData`: `app_id`, `hub`, `address`, `digits`). Finish the attempt with
/// `save_relay_hub_pair_finish`.
///
/// # Safety
/// `app_id`, `address`, and `hub_name` must each be null (refused) or a NUL-terminated UTF-8
/// string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_hub_pair_start(
    app_id: *const c_char,
    address: *const c_char,
    hub_name: *const c_char,
) -> *mut c_char {
    guard("hub-pair", || {
        hub_pair_start_impl(app_id, address, hub_name)
    })
}

/// Finish the pending pairing attempt started by `save_relay_hub_pair_start` (#532). When
/// `accept != 0` (Codes match), exchanges confirmation MACs with the hub, stores the 32-byte
/// pairing key in the host's credential store (`hub/<app_id>/<hub_name>`), records the peer in
/// `peers.json` and `(hub_name, address)` in `hub.json`, and returns the `"hub-pair"` envelope
/// (`HubPairData`). When `accept == 0` (Back), sends refusal on the stream, writes nothing, and
/// returns a `"hub-pair"` error envelope (`code` `"hub"`).
#[no_mangle]
pub extern "C" fn save_relay_hub_pair_finish(accept: c_int) -> *mut c_char {
    guard("hub-pair", || hub_pair_finish_impl(accept))
}

/// Pull the published game-files build for `app_id` and this platform (`HostOs::current()`) from a
/// paired home-network hub into `dest_dir` staged resumably under `state_dir` (#534). `address`
/// may be null or `""` to resolve the paired hub automatically (`find_paired` / `hub.json`), or an
/// explicit home-network `"<ip>:<port>"`. Shares the one-download-at-a-time game-files slot,
/// `save_relay_game_files_progress`, and `save_relay_game_files_cancel`. Returns the `"hub-pull"`
/// envelope (`HubPullData`, with `data.state` set to `"complete"` or `"cancelled"`).
///
/// # Safety
/// `app_id`, `dest_dir`, and `state_dir` must each be null (refused) or a NUL-terminated UTF-8
/// string; `address` may be null or a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn save_relay_hub_pull(
    app_id: *const c_char,
    address: *const c_char,
    dest_dir: *const c_char,
    state_dir: *const c_char,
) -> *mut c_char {
    guard("hub-pull", || {
        hub_pull_impl(app_id, address, dest_dir, state_dir)
    })
}

#[cfg(test)]
mod range_sink_tests {
    use super::*;

    #[test]
    fn rejects_oversized_response_before_copying() {
        let mut sink = SaveRelayHttpSink {
            response: None,
            max_response_bytes: Some(2),
            too_large: false,
        };
        let bytes = [0u8; 3];
        // SAFETY: the sink and the byte pointer live through the call.
        let result = unsafe {
            save_relay_http_respond(
                &mut sink,
                200,
                std::ptr::null(),
                bytes.as_ptr(),
                bytes.len(),
            )
        };
        assert_eq!(result, 1);
        assert!(sink.response.is_none());
        assert!(sink.too_large);
    }

    #[test]
    fn accepts_a_response_within_the_bound() {
        let mut sink = SaveRelayHttpSink {
            response: None,
            max_response_bytes: Some(3),
            too_large: false,
        };
        let bytes = [7u8; 3];
        // SAFETY: as above.
        let result = unsafe {
            save_relay_http_respond(
                &mut sink,
                206,
                std::ptr::null(),
                bytes.as_ptr(),
                bytes.len(),
            )
        };
        assert_eq!(result, 0);
        assert_eq!(sink.response.unwrap().body, bytes);
    }

    unsafe extern "C" fn no_cred_get(
        _: *mut c_void,
        _: *const c_char,
        _: *mut u8,
        _: usize,
        _: *mut usize,
    ) -> c_int {
        1
    }
    unsafe extern "C" fn no_cred_set(_: *mut c_void, _: *const c_char, _: *const c_char) -> c_int {
        0
    }
    unsafe extern "C" fn no_cred_delete(_: *mut c_void, _: *const c_char) -> c_int {
        0
    }

    /// A server that ignores Range: the app's callback hands over a 200 with one byte more
    /// than the request's bound, then returns what `user_data` says (0, or 1 as a host that
    /// gives up on a refused answer would).
    unsafe extern "C" fn whole_file(
        user_data: *mut c_void,
        request: *const SaveRelayHttpRequest,
        sink: *mut SaveRelayHttpSink,
    ) -> c_int {
        let max = (*request).max_response_bytes;
        assert!(max > 0, "every game-file request is bounded");
        let body = vec![b'x'; max + 1];
        let refused =
            save_relay_http_respond(sink, 200, std::ptr::null(), body.as_ptr(), body.len());
        assert_eq!(refused, 1);
        user_data as usize as c_int
    }

    fn host_source(returns: c_int) -> crate::webdav::WebDav {
        let host = Arc::new(Host {
            user_data: returns as usize,
            vars: PathVars {
                home: PathBuf::from("h"),
                data: PathBuf::from("d"),
                config: PathBuf::from("c"),
                documents: None,
            },
            cred_get: no_cred_get,
            cred_set: no_cred_set,
            cred_delete: no_cred_delete,
            http: whole_file,
            remote: None,
            transport: None,
            clients: ClientSet::shipped(),
            sessions: Arc::default(),
        });
        crate::webdav::WebDav::new(
            "https://cloud.example.test/remote.php/dav/files/player",
            "player",
            Secret::new("app-password"),
            Arc::new(HostTransport(host)),
        )
    }

    #[test]
    fn an_answer_past_the_bound_through_the_app_callback_is_never_retryable() {
        for returns in [0, 1] {
            let source = host_source(returns);
            let error = source
                .fetch("game-files/app/files/big.bin", 0, 1024)
                .unwrap_err();
            assert_eq!(error.code(), "range_unsupported", "{returns}: {error:?}");
            assert_eq!(error.class(), crate::error::Class::Fatal);
            let error = source
                .read_bounded("game-files/app/manifest.json", 1000)
                .unwrap_err();
            assert_eq!(error.code(), "manifest_invalid", "{returns}: {error:?}");
        }
    }

    /// Verify `c_header_lines` allocates exact capacity upfront and appends a trailing NUL byte (#778).
    #[test]
    fn host_transport_header_lines_are_pre_sized_and_nul_terminated() {
        let empty = c_header_lines(&[]);
        assert_eq!(empty.as_str(), "\0");
        assert_eq!(empty.capacity(), empty.len());

        let token = format!("Bearer {}", "a".repeat(200));
        let headers = vec![
            ("Authorization".to_string(), token.clone()),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        let lines = c_header_lines(&headers);
        assert_eq!(
            lines.capacity(),
            lines.len(),
            "header lines buffer must be pre-sized without reallocation"
        );
        assert_eq!(
            lines.as_str(),
            format!("Authorization: {token}\nContent-Type: application/json\n\0")
        );
    }
}

#[cfg(test)]
mod bridge_prompt_tests {
    use super::*;

    extern "C" {
        /// C allocator `malloc` matching `BridgePrompt::answer`'s `free` contract.
        fn malloc(size: usize) -> *mut c_void;
    }

    /// Captures outgoing JSON prompt requests and pops scripted C reply strings.
    struct ScriptedAsk {
        requests: Vec<serde_json::Value>,
        replies: std::collections::VecDeque<Option<String>>,
    }

    /// Test `SaveRelayAskFn` callback recording `request_json` and returning `malloc`-backed replies.
    unsafe extern "C" fn scripted_ask_cb(
        user_data: *mut c_void,
        request_json: *const c_char,
    ) -> *mut c_char {
        let state = &mut *(user_data as *mut ScriptedAsk);
        let req_str = CStr::from_ptr(request_json).to_str().unwrap();
        state
            .requests
            .push(serde_json::from_str(req_str).expect("valid prompt JSON"));
        let Some(Some(reply)) = state.replies.pop_front() else {
            return std::ptr::null_mut();
        };
        let bytes = reply.as_bytes();
        let buf = malloc(bytes.len() + 1).cast::<u8>();
        assert!(!buf.is_null());
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
        }
        *buf.add(bytes.len()) = 0;
        buf.cast::<c_char>()
    }

    /// Verify `BridgePrompt` serializes all four prompt kinds, retries invalid conflict answers, and frees C replies.
    #[test]
    fn bridge_prompt_round_trips_all_four_kinds_and_frees_malloc_replies() {
        let mut state = ScriptedAsk {
            requests: Vec::new(),
            replies: std::collections::VecDeque::from([
                Some(r#"{"answer":"signed_in"}"#.to_string()),
                None,
                Some(String::new()),
                Some("not-json".to_string()),
                Some(r#"{"answer":"unknown"}"#.to_string()),
                Some(r#"{"answer":"server"}"#.to_string()),
                Some(r#"{"answer":"play_anyway"}"#.to_string()),
                Some(r#"{"answer":"turn_off"}"#.to_string()),
                Some(r#"{"answer":"turn_off"}"#.to_string()),
            ]),
        };
        let prompt = BridgePrompt {
            pause: std::time::Duration::ZERO,
            ..BridgePrompt::new(
                scripted_ask_cb,
                (&mut state as *mut ScriptedAsk).cast::<c_void>(),
            )
        };

        let form = SignInForm {
            service: Some(Service::Dropbox),
            server: "dropbox".into(),
            user: "alice".into(),
            allow_not_now: false,
            message: Some("Dropbox refused this device's sign-in.".into()),
        };
        assert_eq!(prompt.sign_in(&form), SignInAnswer::SignedIn);

        let conflict = Conflict {
            server: Some(api::Side {
                device: "deck".into(),
                time: "2026-12-12T01:00:00Z".into(),
                revision: Some(2),
            }),
            local: Some(api::Side {
                device: "phone".into(),
                time: "2026-12-12T02:00:00Z".into(),
                revision: Some(1),
            }),
            server_card: None,
            local_card: None,
        };
        // Four invalid/missing replies re-ask until `"server"` is picked.
        assert_eq!(prompt.conflict(&conflict), Resolve::KeepServer);

        assert_eq!(
            prompt.held("deck", "2026-12-12T01:00:00Z"),
            HeldAnswer::PlayAnyway
        );

        // Offline never permits turn_off, even if the host replies `"turn_off"`.
        assert_eq!(prompt.blocked(&Blocked::Offline), BlockedAnswer::Retry);
        assert_eq!(
            prompt.blocked(&Blocked::Error("boom".into())),
            BlockedAnswer::TurnOff
        );

        assert_eq!(state.requests.len(), 9);
        assert_eq!(state.requests[0]["kind"], "sign_in");
        assert_eq!(state.requests[0]["again"], true);
        assert_eq!(state.requests[0]["allow_not_now"], false);
        assert_eq!(state.requests[0].as_object().unwrap().len(), 4);
        assert!(!state.requests[0].to_string().contains("alice"));
        assert_eq!(state.requests[1]["kind"], "conflict");
        assert_eq!(state.requests[1].as_object().unwrap().len(), 3);
        assert_eq!(
            state.requests[1]["server"],
            "deck, saved 2026-12-12 01:00 UTC, play time unknown"
        );
        assert_eq!(
            state.requests[1]["local"],
            "phone, saved 2026-12-12 02:00 UTC, play time unknown"
        );
        assert_eq!(state.requests[6]["kind"], "held");
        assert_eq!(state.requests[6]["device"], "deck");
        assert_eq!(state.requests[7]["kind"], "blocked");
        assert_eq!(state.requests[7]["why"], "offline");
        assert_eq!(state.requests[7]["can_turn_off"], false);
        assert_eq!(state.requests[8]["why"], "error");
        assert_eq!(state.requests[8]["can_turn_off"], true);
    }
}

#[cfg(all(test, feature = "hub"))]
mod hub_filter_tests {
    use super::*;
    use crate::gamefiles::HostOs;
    use crate::hub::Found;
    use std::net::{IpAddr, Ipv4Addr};

    /// Verify `filter_discovered_hubs` keeps only hubs advertising the caller's `HostOs` target.
    #[test]
    fn filter_discovered_hubs_keeps_only_matching_host_os() {
        let found = vec![
            Found {
                hub: "desktop-only".into(),
                addr: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
                port: 4100,
                targets: vec![HostOs::Linux, HostOs::Windows],
            },
            Found {
                hub: "phone-ready".into(),
                addr: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 11)),
                port: 4101,
                targets: vec![HostOs::Linux, HostOs::Android],
            },
        ];
        let android = filter_discovered_hubs(found.clone(), HostOs::Android);
        assert_eq!(android.len(), 1);
        assert_eq!(android[0].hub, "phone-ready");
        assert_eq!(android[0].addr, "192.168.1.11");
        assert_eq!(android[0].port, 4101);
        assert_eq!(android[0].targets, vec!["linux", "android"]);

        let ios = filter_discovered_hubs(found, HostOs::Ios);
        assert!(ios.is_empty());
    }
}
