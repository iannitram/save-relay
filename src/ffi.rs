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
use crate::http::{Request, Response, Transport};
use crate::local::LocalStore;
use crate::manifest::Manifest;
use crate::oauth::{self, PlatformSignIn};
use crate::platform::{AppDirs, PathVars, Platform};
use crate::remote::{MemoryRemote, Remote};
use crate::service::{self, Service};
use crate::stamp;
use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    /// The host installed on this thread by the most recent `save_relay_init` (or its test-only
    /// variants). `host()` prefers it over the process-wide `HOST`, so two threads that each
    /// install their own host (the tests that run at once) never see each other's callbacks,
    /// folders or credential store. A thread that never installed one, such as a worker the app
    /// starts after `save_relay_init`, falls back to `HOST`.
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

/// An answer longer than the request's `max_response_bytes` (`gamefiles::over_bound` knows it).
fn too_large() -> Error {
    Error::Unreachable("the answer is larger than allowed".into())
}

/// Join `headers` as `Name: value\n` lines with a trailing NUL for `SaveRelayHttpRequest`.
/// Pre-sized to the exact byte length so pushing never reallocates an unwiped copy of an
/// `Authorization` header, and wrapped in `Zeroizing` so it is wiped on drop (K8).
fn format_header_lines(headers: &[(String, String)]) -> Zeroizing<String> {
    let total: usize = headers
        .iter()
        .map(|(name, value)| name.len() + value.len() + 3)
        .sum::<usize>()
        + 1;
    let mut lines = Zeroizing::new(String::with_capacity(total));
    for (name, value) in headers {
        lines.push_str(name);
        lines.push_str(": ");
        lines.push_str(value);
        lines.push('\n');
    }
    lines.push('\0');
    debug_assert_eq!(lines.len(), total);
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
        let lines = format_header_lines(&request.headers);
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
            return Err(too_large());
        }
        match (status, sink.response) {
            (0, Some(response)) => match request.max_response_bytes {
                Some(max) if response.body.len() > max => Err(too_large()),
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
    })
}

fn install(host: Host) -> Result<String> {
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
    let installed = Arc::new(host);
    *lock(&HOST) = Some(installed.clone());
    // This thread now uses the new host itself, whatever the process-wide one holds (tests each
    // install their own on their own thread).
    THREAD_HOST.with(|slot| *slot.borrow_mut() = Some(installed));
    drop(slot);
    Ok(api::success("init", &serde_json::json!({})))
}

/// Tell the library what the app supplies. Call once before any other function; a second call
/// replaces the first. Returns an envelope (`command` "init", empty `data`).
///
/// # Safety
/// `host` must point to a valid `SaveRelayHost` whose text pointers are NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn save_relay_init(host: *const SaveRelayHost) -> *mut c_char {
    guard("init", || {
        let native = host
            .as_ref()
            .ok_or_else(|| Error::Usage("host is null".into()))?;
        install(build_host(native, None, None, ClientSet::shipped())?)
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
    match build_host(host, remote, transport, clients).and_then(install) {
        Ok(line) => line,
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

/// Set while a `save_relay_push_bounded` push runs, so a second one does not queue behind it.
static FINAL_PUSH: AtomicBool = AtomicBool::new(false);

/// Clears `FINAL_PUSH` whenever a claimed bounded push fails to start, panics or finishes.
struct FinalPushGuard;

impl Drop for FinalPushGuard {
    fn drop(&mut self) {
        FINAL_PUSH.store(false, Ordering::SeqCst);
    }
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
/// - `taken`: another final push already owns `FINAL_PUSH` (a new one is allowed once it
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
        if FINAL_PUSH.swap(true, Ordering::SeqCst) {
            return Ok(api::success(
                "push",
                &serde_json::json!({
                    "state": "taken",
                    "message": "a final push is already running",
                }),
            ));
        }
        let slot_guard = FinalPushGuard;
        stage_manifest(&host, manifest_json)?;
        // Raise push-waiting synchronously before spawning so a short timeout or immediate
        // process termination never returns without the flag durably on disk.
        let store = LocalStore::new(AppDirs::from_vars(&host.vars));
        if store.load_config().ok().flatten().is_some() {
            let _ = store.mark_push_waiting(&manifest.id, stamp::now());
        }
        let (done, finished) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("save-relay final push".into())
            .spawn(move || {
                let line = catch_unwind(AssertUnwindSafe(|| {
                    run_json_with_host("push", host, args, None)
                }))
                .unwrap_or_else(|_| Err(Error::Io("internal error".into())));
                drop(slot_guard);
                let _ = done.send(line);
            });
        if spawned.is_err() {
            return Err(Error::Io(
                "the final push could not start its thread".into(),
            ));
        }
        match finished.recv_timeout(std::time::Duration::from_millis(timeout_ms.into())) {
            Ok(Ok(line)) => with_done_state(line),
            Ok(Err(error)) => Err(error),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(Error::Io("internal error".into()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(api::success(
                "push",
                &serde_json::json!({
                    "state": "late",
                    "message": format!(
                        "the push did not finish within {timeout_ms} ms; it goes on while the app runs, and the saves stay marked waiting for the next start"
                    ),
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
/// `installed`, which may finish an interrupted update but otherwise reads only file sizes.
pub const GAME_FILES_ABI_VERSION: c_int = 3;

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
        download_game_files(app_id, dest, state, None, Vec::new(), None)
    })
}

/// Whether `app_id` is installed in `dest_dir` with its state in `state_dir`: the envelope
/// `game-files-installed` whose `data` is the engine's `Installed` (`app_id`, `ready`, `busy`,
/// the first missing or wrong-size file as `missing`, and the adopt `hint`). Offline: it reads
/// the state and game folders only and makes no network request. It takes the state lock, so it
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
        // The host must be initialised like every other game-files call, but its folders and
        // network are not used: the engine reads the two given folders only.
        let _host = host()?;
        let installed = engine::installed(
            app_id,
            std::path::Path::new(dest),
            std::path::Path::new(state),
        )?;
        Ok(api::success("game-files-installed", &installed))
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
        download_game_files(app_id, dest, state, Some(root), Vec::new(), None)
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
        download_game_files(app_id, dest, state, None, expect_build_ids, expect_abi)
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
) -> Result<String> {
    let (host, _run, stop) = claim_download(Some(app_id))?;
    let mut observe = |progress: &Progress| {
        *lock(&GAME_FILES_PROGRESS) = Some(progress.clone());
    };
    let options = game_files_options(
        &host,
        game_files_layout(legacy_root)?,
        expect_build_ids,
        expect_abi,
    )?;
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

/// The version of the game-files functions (`GAME_FILES_ABI_VERSION`, 3 today): a host built
/// against one header can check at start-up that the library it loaded speaks the same one.
#[no_mangle]
pub extern "C" fn save_relay_game_files_version() -> c_int {
    GAME_FILES_ABI_VERSION
}

/// Remove the library's checkpoints and `.part` files in `state_dir` (never anything in the
/// game folder), so the next download starts every unfinished file again. Refused with `busy`
/// while a download runs.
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
        engine::cleanup(std::path::Path::new(state))?;
        *lock(&GAME_FILES_PROGRESS) = None;
        drop(slot);
        Ok(api::success("game-files-cleanup", &serde_json::json!({})))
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

    #[test]
    fn host_transport_header_lines_are_pre_sized_and_nul_terminated() {
        let empty = format_header_lines(&[]);
        assert_eq!(empty.as_str(), "\0");
        assert_eq!(empty.capacity(), empty.len());

        let token = format!("Bearer {}", "a".repeat(200));
        let headers = vec![
            ("Authorization".to_string(), token.clone()),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        let lines = format_header_lines(&headers);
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
