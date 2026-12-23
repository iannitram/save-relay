// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see
// NOTICE): crates/core/src/hub/host.rs lines 1-92 and 134-331 (`HostConfig`, `RequestHook`,
// `RequestRecord`, `HostStatus`, `MAX_CONNECTIONS`, `HubHost`), the display test at lines 395-435,
// app/src/hub_host.rs lines 16-18 and 361-387 (`HUB_LOG_MAX_BYTES`, `HUB_LOG_KEEP`, tailnet
// listener bind fallback, and serialized rotating `hub.log`), and crates/core/src/fsutil.rs lines
// 240-399 (`append_line_rotating`, `rotate`, `rotated_path`, `rename_ignoring_missing`, and its
// rotation tests), with hub discovery/transport roots in iannitram/totk-universal at 80148e16.
// Changes here: per-app `RouteWire` and `PairWire`, keys in `CredentialStore` with `peers.json`
// under `<hub_dir>/<app_id>/`, pluggable `FilesHandler` (optional for pairing-only hubs), immediate
// accept-and-close on the 33rd concurrent connection (and past a limit per address), and short-polled active-socket shutdown so
// `stop()` wakes blocked reads promptly across Linux, macOS, and Windows.
//! A running home-network hub (#526, #528): announces itself over mDNS when asked, binds an
//! optional tailnet listener beside the primary home-network listener, routes incoming pairing and
//! file-transfer connections under a per-app wire header, writes each finished request to a
//! size-rotated `hub.log` without pairing digits, and shows the owner any device waiting to pair.

use super::discover::announce;
use super::files::{serve_files, FilesWire};
use super::net::{is_home_network, pick_listen_addresses};
use super::pair::PairWire;
use super::peers::{HubPeers, Peer};
use super::publish::newest;
use super::service::{
    name_ok, serve_pair, serve_report, serve_request_hooked, FleetWire, RequestHandler, RouteWire,
    REQUEST_TIMEOUT,
};
use super::session::{PairingSession, WaitingDevice};
use super::stream::{Stream, TcpHubStream, IO_TIMEOUT};
use crate::creds::CredentialStore;
use crate::error::{Error, Result};
use crate::gamefiles::manifest::check_app_id;
use crate::gamefiles::HostOs;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Maximum concurrent connections served by a [`HubHost`]; a 33rd connection is accepted and
/// immediately closed without an answer.
pub const MAX_CONNECTIONS: usize = 32;

/// Maximum concurrent connections from one address; a further one is accepted and immediately
/// closed. Room for one device's parallel and not yet timed out connections, and never enough
/// for one address to hold every slot.
pub const MAX_CONNECTIONS_PER_ADDRESS: usize = 8;

/// Rotate `hub.log` at 1 MiB, keeping the current file and four older numbered files (#528).
pub const HUB_LOG_MAX_BYTES: u64 = 1024 * 1024;

/// Number of `hub.log` files kept across rotations (`hub.log` plus `hub.1.log` .. `hub.4.log`).
pub const HUB_LOG_KEEP: usize = 5;

/// Every [`HostOs`] target supported on the home-network hub wire (excludes `3ds`).
pub const ALL_HUB_TARGETS: [HostOs; 5] = [
    HostOs::Linux,
    HostOs::Windows,
    HostOs::Macos,
    HostOs::Ios,
    HostOs::Android,
];

/// Physical socket read poll slice used by [`StoppableStream`] so [`HubHost::stop`] wakes silent
/// connections within ~50 ms even on Windows Winsock2, where `TcpStream::shutdown` on a cloned
/// handle does not wake an in-progress blocking `recv`.
const STOP_POLL: Duration = Duration::from_millis(50);

/// Called with each finished request, for the hub's log.
pub type RequestHook = Arc<dyn Fn(&RequestRecord) + Send + Sync>;

/// Pluggable handler invoked for a paired device's routed [`Operation::Files`](super::Operation::Files)
/// request on a target OS this hub serves.
pub type FilesHandler = Arc<dyn Fn(&mut dyn Stream, &Peer, HostOs) -> Result<()> + Send + Sync>;

/// One finished request, as the hub writes it to its log.
///
/// The fields never carry a key, and the device is only a paired name (or `"unpaired"`), so a
/// record can hold no pairing digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRecord {
    /// The peer's address, when the listener knew it.
    pub addr: Option<SocketAddr>,
    /// The paired device's name, or `"unpaired"`; `None` when no routing header was read.
    pub device: Option<String>,
    /// The routed operation's stable name (`"pair"`, `"files"` or `"report"`); `None` without a
    /// header.
    pub op: Option<&'static str>,
    /// Bytes the hub wrote back for this request.
    pub bytes_sent: u64,
    /// How long the request took.
    pub elapsed: Duration,
    /// The request's outcome; a failure carries the error's `code: message`.
    pub result: std::result::Result<(), String>,
}

impl std::fmt::Display for RequestRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let addr = self
            .addr
            .map(|addr| addr.to_string())
            .unwrap_or_else(|| "unknown".into());
        let device = self.device.as_deref().unwrap_or("unknown");
        let op = self.op.unwrap_or("?");
        let bytes = self.bytes_sent;
        match &self.result {
            Ok(()) => write!(
                f,
                "hub: {addr} {device} {op} sent {bytes} bytes in {} s: ok",
                self.elapsed.as_secs()
            ),
            Err(text) => write!(
                f,
                "hub: {addr} {device} {op} sent {bytes} bytes in {} s: failed ({text})",
                self.elapsed.as_secs()
            ),
        }
    }
}

/// What a hub shows its owner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostStatus {
    /// Pairing is armed: a new device can ask to pair.
    pub pairing: bool,
    /// The device waiting for the owner's Codes match or Not mine, with its six digits.
    pub waiting: Option<WaitingDevice>,
    /// Requests answered successfully so far.
    pub served: u32,
    /// The code of the last failed request, if any.
    pub last_error: Option<String>,
}

/// What a [`HubHost`] serves and how it presents itself on the home network (#526).
pub struct HostConfig {
    /// The app id for `RouteWire::for_app`, `PairWire::for_app`, `HubPeers`, and mDNS `announce`.
    pub app_id: String,
    /// The hub's free-text name that devices pair with and pull from.
    pub name: String,
    /// The target systems this hub serves and advertises over mDNS.
    pub targets: Vec<HostOs>,
    /// The root hub folder holding `<app_id>/peers.json` and `<app_id>/<os>/<build>/`.
    pub hub_dir: PathBuf,
    /// The host credential store holding pairing keys under `hub/<app_id>/<peer>`.
    pub store: Arc<dyn CredentialStore + Send + Sync>,
    /// Optional files handler for paired `Files` requests; `None` runs a pairing-only hub.
    pub files: Option<FilesHandler>,
    /// Arm pairing. A window that is used up or has expired is armed again automatically; when
    /// `false`, pairing requests receive [`PairFailure::Closed`](crate::error::PairFailure::Closed).
    pub pair: bool,
    /// Announce on the home network over mDNS. Tests that only use the bound port turn it off.
    pub announce: bool,
    /// Called once per finished request, for the hub's log.
    pub on_request: Option<RequestHook>,
}

impl HostConfig {
    /// The per-app hub folder (`<hub_dir>/<app_id>`) holding `peers.json`.
    pub fn peers_dir(&self) -> PathBuf {
        self.hub_dir.join(&self.app_id)
    }

    /// Build a [`FilesHandler`] that serves published game-files trees from `hub_dir` for
    /// `app_id` over save-relay's default [`FilesWire::for_app`] (#521, #526).
    pub fn published_files(hub_dir: PathBuf, app_id: impl Into<String>) -> FilesHandler {
        let app_id = app_id.into();
        let wire = FilesWire::for_app(&app_id);
        Arc::new(move |stream, peer, target| {
            serve_files(stream, &wire, peer, &hub_dir, &app_id, target)
        })
    }

    /// List every hub target OS under `hub_dir` that currently has a valid published build for
    /// `app_id` (#528).
    pub fn published_targets(hub_dir: &Path, app_id: &str) -> Result<Vec<HostOs>> {
        check_app_id(app_id).map_err(|error| Error::Hub(format!("invalid app id: {error}")))?;
        let mut targets = Vec::new();
        for os in ALL_HUB_TARGETS {
            if newest(hub_dir, app_id, os)?.is_some() {
                targets.push(os);
            }
        }
        Ok(targets)
    }
}

/// Bind `primary` on the home network and best-effort bind `tailnet` on the same port (falling
/// back to port `0` when that port is busy).
///
/// A failure to bind `tailnet` is never fatal: when the second address cannot be bound, the hub
/// still serves `primary` (#528).
pub fn bind_listeners(primary: SocketAddr, tailnet: Option<IpAddr>) -> Result<Vec<TcpListener>> {
    if primary.ip().is_unspecified() || !is_home_network(primary.ip()) {
        return Err(Error::Hub(format!(
            "listener address {primary} is outside the home network"
        )));
    }
    let lan = TcpListener::bind(primary)?;
    let lan_addr = lan.local_addr()?;
    let mut listeners = vec![lan];
    let tailnet = pick_listen_addresses(None, tailnet)
        .into_iter()
        .next()
        .filter(|candidate| *candidate != lan_addr.ip());
    if let Some(tailnet) = tailnet {
        if let Ok(listener) = TcpListener::bind((tailnet, lan_addr.port()))
            .or_else(|_| TcpListener::bind((tailnet, 0)))
        {
            listeners.push(listener);
        }
    }
    Ok(listeners)
}

/// Append `line` and a newline to `path`, rotating `path` first when its size is at least
/// `max_bytes` (#528).
///
/// Just before appending, if `path` exists and is at least `max_bytes` long, it is rotated:
/// `<stem>.<keep-1>.<ext>` is removed, lower-numbered files shift up by one
/// (`<stem>.1.<ext>` -> `<stem>.2.<ext>`, ...), and `path` becomes `<stem>.1.<ext>`. At most
/// `keep` files remain (`hub.log` plus `hub.1.log` .. `hub.4.log` when `keep == 5`). `keep <= 1`
/// removes `path` when over the limit and starts fresh. Missing parent folders are created.
pub fn append_line_rotating(
    path: &Path,
    line: &str,
    max_bytes: u64,
    keep: usize,
) -> io::Result<()> {
    if fs::metadata(path).is_ok_and(|meta| meta.len() >= max_bytes) {
        rotate(path, keep)?;
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

/// Rotate `path` so that at most `keep` files remain: the active file plus `keep - 1` numbered backups.
fn rotate(path: &Path, keep: usize) -> io::Result<()> {
    if keep <= 1 {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
    }
    let _ = fs::remove_file(rotated_path(path, keep - 1));
    for index in (1..=keep - 2).rev() {
        rename_ignoring_missing(&rotated_path(path, index), &rotated_path(path, index + 1))?;
    }
    rename_ignoring_missing(path, &rotated_path(path, 1))
}

/// Build rotated backup path `<stem>.<index>.<ext>` (or `<stem>.<index>` when `path` has no extension).
fn rotated_path(path: &Path, index: usize) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default();
    let mut name = OsString::from(stem);
    name.push(format!(".{index}"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

/// Rename `from` onto `to`, removing `to` first for Windows compatibility and ignoring a missing `from`.
fn rename_ignoring_missing(from: &Path, to: &Path) -> io::Result<()> {
    let _ = fs::remove_file(to);
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Secondary line callback invoked by [`rotating_log_hook`] after each rotating `hub.log` write.
pub type LogLineSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Build a thread-safe [`RequestHook`] that serializes rotating writes to `log_path` behind one
/// [`Mutex`] and optionally forwards the formatted line to `also` (#528).
pub fn rotating_log_hook(
    log_path: PathBuf,
    max_bytes: u64,
    keep: usize,
    also: Option<LogLineSink>,
) -> RequestHook {
    let log_lock = Mutex::new(());
    Arc::new(move |record: &RequestRecord| {
        let line = record.to_string();
        {
            let _guard = log_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = append_line_rotating(&log_path, &line, max_bytes, keep);
        }
        if let Some(also) = &also {
            also(&line);
        }
    })
}

/// Wraps a `TcpHubStream` in short read slices so a blocked worker notices `stop` within `STOP_POLL`.
struct StoppableStream<'a> {
    inner: TcpHubStream,
    stop: &'a AtomicBool,
    logical_read_timeout: Option<Duration>,
}

impl<'a> StoppableStream<'a> {
    /// Capture `inner`'s logical read timeout and install a bounded poll-slice read timeout.
    fn new(mut inner: TcpHubStream, stop: &'a AtomicBool) -> io::Result<Self> {
        let logical_read_timeout = inner.read_timeout()?;
        let slice = Self::poll_slice(logical_read_timeout);
        inner.set_read_timeout(Some(slice))?;
        Ok(Self {
            inner,
            stop,
            logical_read_timeout,
        })
    }

    /// Choose one read poll slice capped at `STOP_POLL` (and at least 1 ms when `timeout` is zero).
    fn poll_slice(timeout: Option<Duration>) -> Duration {
        match timeout {
            Some(d) if d < STOP_POLL => {
                if d.is_zero() {
                    Duration::from_millis(1)
                } else {
                    d
                }
            }
            _ => STOP_POLL,
        }
    }
}

impl Read for StoppableStream<'_> {
    /// Read bytes while polling `stop` between short socket timeouts until `logical_read_timeout` elapses.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let started = Instant::now();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "hub stopped",
                ));
            }
            match self.inner.read(buf) {
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    if self.stop.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "hub stopped",
                        ));
                    }
                    if let Some(limit) = self.logical_read_timeout {
                        if started.elapsed() >= limit {
                            return Err(err);
                        }
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }
}

impl Write for StoppableStream<'_> {
    /// Abort with `ConnectionAborted` if the hub is stopping; otherwise write to the underlying socket.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "hub stopped",
            ));
        }
        self.inner.write(buf)
    }

    /// Flush buffered bytes on the underlying TCP stream.
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Stream for StoppableStream<'_> {
    /// The wrapped stream's answer: reads here are sliced under its logical timeout.
    fn can_time_out(&self) -> bool {
        self.inner.can_time_out()
    }

    /// Record the caller's logical read timeout while keeping the kernel read slice bounded by `STOP_POLL`.
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.logical_read_timeout = timeout;
        let slice = Self::poll_slice(timeout);
        self.inner.set_read_timeout(Some(slice))
    }

    /// Forward the write timeout directly to the underlying TCP stream.
    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.set_write_timeout(timeout)
    }

    /// Return the logical read timeout visible to protocol callers rather than the internal poll slice.
    fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.logical_read_timeout)
    }

    /// Return the write timeout configured on the underlying TCP stream.
    fn write_timeout(&self) -> io::Result<Option<Duration>> {
        self.inner.write_timeout()
    }

    /// Switch the stream to bulk-transfer socket timeouts while preserving `STOP_POLL` read slicing.
    fn configure_transfer(&mut self) -> io::Result<()> {
        self.inner.configure_transfer()?;
        self.set_read_timeout(Some(IO_TIMEOUT))
    }
}

/// Live worker TCP clones tracked so `shutdown` can unblock in-flight sockets immediately.
struct ActiveStreams {
    stopping: bool,
    next_id: u64,
    streams: HashMap<u64, (IpAddr, TcpStream)>,
}

/// State shared between `HubHost`, its accept loop, and per-connection worker threads.
struct Shared {
    stop: AtomicBool,
    active: AtomicUsize,
    address_limit: AtomicUsize,
    active_streams: Mutex<ActiveStreams>,
    wake: Condvar,
    status: Mutex<HostStatus>,
    pairing: Option<Mutex<PairingSession>>,
}

/// RAII guard removing a finished connection's socket clone and decrementing `active` on drop.
struct ConnectionGuard<'a> {
    shared: &'a Shared,
    conn_id: u64,
}

impl Drop for ConnectionGuard<'_> {
    /// Unregister this connection's socket handle and decrement the active worker count.
    fn drop(&mut self) {
        if let Ok(mut guard) = self.shared.active_streams.lock() {
            guard.streams.remove(&self.conn_id);
        }
        self.shared.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Per-connection dispatcher wiring `service::serve` requests to pairing and file-serving handlers.
struct HostRequestHandler<'a> {
    shared: &'a Shared,
    pair_wire: &'a PairWire,
    peers: &'a HubPeers<'a>,
    pairing: Option<&'a Mutex<PairingSession>>,
    targets: &'a [HostOs],
    files: Option<&'a FilesHandler>,
}

impl HostRequestHandler<'_> {
    /// [`RequestHandler::pair`] and [`RequestHandler::pair_v3`] under `wire`.
    fn pair_under(
        &self,
        wire: &PairWire,
        stream: &mut dyn Stream,
        device: &str,
        target: HostOs,
    ) -> Result<()> {
        if !self.shared.stop.load(Ordering::Acquire) {
            if let Some(pairing) = self.pairing {
                let mut session = pairing.lock().unwrap_or_else(|e| e.into_inner());
                if !session.is_open() {
                    *session = PairingSession::new();
                }
            }
        }
        let _peer = serve_pair(stream, wire, self.pairing, device, target, self.peers)?;
        Ok(())
    }
}

impl RequestHandler for HostRequestHandler<'_> {
    /// Re-open an expired pairing window when pairing is enabled and run the numeric-comparison
    /// pairing exchange, version 2.
    fn pair(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
        self.pair_under(self.pair_wire, stream, device, target)
    }

    /// The same under the wire's version 3 (#542). A wire that has none takes no such request,
    /// and the device falls back to version 2.
    fn pair_v3(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
        let Some(wire) = self.pair_wire.v3() else {
            return Err(Error::Hub("unsupported hub request".into()));
        };
        self.pair_under(&wire, stream, device, target)
    }

    /// Verify that file serving is enabled for `target` and delegate the stream to `FilesHandler`.
    fn files(&mut self, stream: &mut dyn Stream, peer: &Peer, target: HostOs) -> Result<()> {
        let Some(files) = self.files else {
            return Err(Error::Hub("this hub is not serving files".into()));
        };
        if !self.targets.contains(&target) {
            return Err(Error::Hub(format!(
                "this hub does not serve {}",
                target.token()
            )));
        }
        files(stream, peer, target)
    }

    /// Keep a paired device's fleet report (#530), whatever system this hub serves builds for.
    fn report(&mut self, stream: &mut dyn Stream, peer: &Peer, target: HostOs) -> Result<()> {
        let wire = FleetWire::for_app(self.peers.app);
        serve_report(stream, &wire, peer, self.peers.hub_dir, target)
    }
}

/// True when `name` is a valid display name without path separators, `..`, or NUL bytes.
fn hub_name_ok(name: &str) -> bool {
    name_ok(name)
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

/// Build safe DNS-SD instance and `.local.` hostname labels from `name` and `port` while leaving
/// the free-text `hub` TXT record untouched.
fn mdns_labels(name: &str, port: u16) -> (String, String) {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("hub");
    }
    let suffix = format!("-{port}");
    let max_slug = 63usize.saturating_sub(suffix.len());
    if slug.len() > max_slug {
        slug.truncate(max_slug);
        while slug.ends_with('-') {
            slug.pop();
        }
        if slug.is_empty() {
            slug.push_str("hub");
        }
    }
    let instance = format!("{slug}{suffix}");
    let hostname = format!("{instance}.local.");
    (instance, hostname)
}

/// A hub listening on one or more home-network addresses (#526). Dropping it stops the hub,
/// closes active sockets so worker threads exit promptly, and withdraws any mDNS announcement.
pub struct HubHost {
    shared: Arc<Shared>,
    address: SocketAddr,
    addresses: Vec<SocketAddr>,
    thread: Option<JoinHandle<()>>,
}

impl HubHost {
    /// Start serving on `listeners` using save-relay's default per-app wire values
    /// ([`RouteWire::for_app`], [`PairWire::for_app`]) and [`REQUEST_TIMEOUT`].
    ///
    /// Refuses empty `listeners`, port `0`, unspecified addresses (`0.0.0.0`, `::`), or any
    /// listener outside [`is_home_network`] with `Error::Hub` before starting mDNS or spawning a
    /// thread.
    pub fn start(listeners: Vec<TcpListener>, config: HostConfig) -> Result<HubHost> {
        let route_wire = RouteWire::for_app(&config.app_id);
        let pair_wire = PairWire::for_app(&config.app_id);
        Self::start_with_wires(listeners, config, route_wire, pair_wire, REQUEST_TIMEOUT)
    }

    /// Start serving on `listeners` with explicit `route_wire`, `pair_wire`, and
    /// `request_timeout`.
    pub fn start_with_wires(
        listeners: Vec<TcpListener>,
        config: HostConfig,
        route_wire: RouteWire,
        pair_wire: PairWire,
        request_timeout: Duration,
    ) -> Result<HubHost> {
        if listeners.is_empty() {
            return Err(Error::Hub("a hub needs at least one listener".into()));
        }
        check_app_id(&config.app_id)
            .map_err(|error| Error::Hub(format!("invalid app id: {error}")))?;
        if !hub_name_ok(&config.name) {
            return Err(Error::Hub("invalid hub name".into()));
        }
        if config.targets.contains(&HostOs::Threeds) {
            return Err(Error::Hub("invalid target".into()));
        }

        let mut addresses = Vec::with_capacity(listeners.len());
        for listener in &listeners {
            let address = listener
                .local_addr()
                .map_err(|error| Error::Hub(format!("cannot read listener address: {error}")))?;
            if address.port() == 0
                || address.ip().is_unspecified()
                || !is_home_network(address.ip())
            {
                return Err(Error::Hub(format!(
                    "listener address {address} is outside the home network"
                )));
            }
            listener
                .set_nonblocking(true)
                .map_err(|error| Error::Hub(format!("cannot configure listener: {error}")))?;
            addresses.push(address);
        }
        let address = addresses[0];

        let announcement = if config.announce {
            let (instance, hostname) = mdns_labels(&config.name, address.port());
            // mDNS multicast stays on the LAN; a tailnet listener is only named in the TXT.
            Some(announce(
                &config.app_id,
                &instance,
                &hostname,
                &config.name,
                &config.targets,
                &[address.ip()],
                address.port(),
                addresses.get(1).copied(),
            )?)
        } else {
            None
        };

        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            address_limit: AtomicUsize::new(MAX_CONNECTIONS_PER_ADDRESS),
            active_streams: Mutex::new(ActiveStreams {
                stopping: false,
                next_id: 1,
                streams: HashMap::new(),
            }),
            wake: Condvar::new(),
            status: Mutex::new(HostStatus::default()),
            pairing: config.pair.then(|| Mutex::new(PairingSession::new())),
        });

        let hook: RequestHook = {
            let shared_for_hook = Arc::clone(&shared);
            let user_hook = config.on_request.clone();
            Arc::new(move |record: &RequestRecord| {
                if let Ok(mut status) = shared_for_hook.status.lock() {
                    match &record.result {
                        Ok(()) => status.served = status.served.saturating_add(1),
                        Err(text) => {
                            let code = text.split(':').next().unwrap_or("hub");
                            status.last_error = Some(code.to_owned());
                        }
                    }
                }
                if let Some(on_request) = &user_hook {
                    on_request(record);
                }
            })
        };

        let peers_dir = config.peers_dir();
        let worker = Arc::clone(&shared);
        let thread = std::thread::spawn(move || {
            let _announcement = announcement;
            std::thread::scope(|scope| {
                while !worker.stop.load(Ordering::Acquire) {
                    if let Some(pairing) = &worker.pairing {
                        let mut session = pairing.lock().unwrap_or_else(|e| e.into_inner());
                        if !session.is_open() {
                            *session = PairingSession::new();
                        }
                    }
                    let mut idle = true;
                    for listener in &listeners {
                        for _ in 0..=MAX_CONNECTIONS {
                            if worker.stop.load(Ordering::Acquire) {
                                break;
                            }
                            let stream = match listener.accept() {
                                Ok((stream, _)) => stream,
                                Err(_) => break,
                            };
                            idle = false;
                            // When MAX_CONNECTIONS are already active, accept the 33rd connection
                            // and close it immediately without an answer or counting it in served.
                            if worker.active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                                worker.active.fetch_sub(1, Ordering::SeqCst);
                                let _ = stream.shutdown(Shutdown::Both);
                                drop(stream);
                                continue;
                            }
                            // A stream accepted from a non-blocking listener may start non-blocking.
                            if stream.set_nonblocking(false).is_err() {
                                worker.active.fetch_sub(1, Ordering::SeqCst);
                                let _ = stream.shutdown(Shutdown::Both);
                                drop(stream);
                                continue;
                            }
                            let (Ok(peer), Ok(cloned)) = (stream.peer_addr(), stream.try_clone())
                            else {
                                worker.active.fetch_sub(1, Ordering::SeqCst);
                                let _ = stream.shutdown(Shutdown::Both);
                                drop(stream);
                                continue;
                            };
                            let conn_id = {
                                let mut guard = worker
                                    .active_streams
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if guard.stopping {
                                    worker.active.fetch_sub(1, Ordering::SeqCst);
                                    let _ = stream.shutdown(Shutdown::Both);
                                    drop(cloned);
                                    drop(stream);
                                    break;
                                }
                                let ip = peer.ip();
                                let from_ip = guard.streams.values().filter(|(a, _)| *a == ip);
                                if from_ip.count() >= worker.address_limit.load(Ordering::SeqCst) {
                                    worker.active.fetch_sub(1, Ordering::SeqCst);
                                    let _ = stream.shutdown(Shutdown::Both);
                                    continue;
                                }
                                let id = guard.next_id;
                                guard.next_id += 1;
                                guard.streams.insert(id, (ip, cloned));
                                id
                            };

                            let (config, peers_dir, worker, hook, route_wire, pair_wire) =
                                (&config, &peers_dir, &worker, &hook, &route_wire, &pair_wire);
                            scope.spawn(move || {
                                let _guard = ConnectionGuard {
                                    shared: worker,
                                    conn_id,
                                };
                                let addr = stream.peer_addr().ok();
                                if let Ok(mut transport) = TcpHubStream::from_stream(stream)
                                    .and_then(|t| {
                                        StoppableStream::new(t, &worker.stop).map_err(Into::into)
                                    })
                                {
                                    let peers = HubPeers {
                                        hub_dir: peers_dir,
                                        store: &*config.store,
                                        app: &config.app_id,
                                    };
                                    let mut handler = HostRequestHandler {
                                        shared: worker,
                                        pair_wire,
                                        peers: &peers,
                                        pairing: worker.pairing.as_ref(),
                                        targets: &config.targets,
                                        files: config.files.as_ref(),
                                    };
                                    let _ = serve_request_hooked(
                                        &mut transport,
                                        route_wire,
                                        &peers,
                                        request_timeout,
                                        &mut handler,
                                        addr,
                                        Some(hook),
                                    );
                                }
                            });
                        }
                    }
                    if idle {
                        let guard = worker
                            .active_streams
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if guard.stopping || worker.stop.load(Ordering::Acquire) {
                            break;
                        }
                        let _ = worker.wake.wait_timeout(guard, Duration::from_millis(20));
                    }
                }
            });
        });

        Ok(HubHost {
            shared,
            address,
            addresses,
            thread: Some(thread),
        })
    }

    /// The first (LAN) address the hub listens on.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Every address the hub listens on, LAN first.
    pub fn addresses(&self) -> Vec<SocketAddr> {
        self.addresses.clone()
    }

    /// Number of currently active connection worker threads.
    pub fn active_connections(&self) -> usize {
        self.shared.active.load(Ordering::SeqCst)
    }

    /// Replace [`MAX_CONNECTIONS_PER_ADDRESS`] for connections accepted from now on, for a hub
    /// whose devices all reach it through one address (a forwarder).
    pub fn set_address_limit(&self, limit: usize) {
        self.shared.address_limit.store(limit, Ordering::SeqCst);
    }

    /// The waiting device and counts to show the owner.
    pub fn status(&self) -> HostStatus {
        let mut status = self
            .shared
            .status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_default();
        if let Some(pairing) = &self.shared.pairing {
            status.pairing = true;
            status.waiting = pairing.lock().unwrap_or_else(|e| e.into_inner()).waiting();
        }
        status
    }

    /// The owner's answer for the waiting device `id`: Codes match (`true`) or Not mine
    /// (`false`). False when that device no longer waits.
    pub fn answer_pairing(&self, id: u64, accept: bool) -> bool {
        self.shared.pairing.as_ref().is_some_and(|pairing| {
            pairing
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .answer(id, accept)
        })
    }

    /// Waits up to `timeout` for a device to wait for the owner's answer.
    pub fn wait_for_pairing(&self, timeout: Duration) -> Option<WaitingDevice> {
        let start = Instant::now();
        loop {
            if let Some(waiting) = self.status().waiting {
                return Some(waiting);
            }
            if start.elapsed() >= timeout {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stops the hub, shuts down active sockets so blocked reads wake promptly, withdraws any
    /// mDNS announcement, and joins every worker thread.
    pub fn stop(mut self) {
        self.shutdown();
    }

    /// Signal all hub threads to stop, decline any waiting pairing request, shut down active sockets, and join the accept thread.
    fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(pairing) = &self.shared.pairing {
            let mut session = pairing.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(waiting) = session.waiting() {
                session.answer(waiting.id, false);
            }
        }
        {
            let mut guard = self
                .shared
                .active_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.stopping = true;
            for (_, (_, stream)) in guard.streams.drain() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HubHost {
    /// Ensure the background accept loop, active connections, and mDNS announcement stop cleanly on drop.
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::creds::MemoryStore;

    /// Unique counter for scratch folders allocated by unit tests in this module.
    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

    /// RAII scratch folder under `std::env::temp_dir()` removed automatically on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        /// Create a fresh empty scratch folder with `label`.
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "save-relay-hub-host-{label}-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        /// Return the scratch folder path.
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        /// Remove the scratch folder and all its contents on normal exit or panic.
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Read `path` as UTF-8 text.
    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    /// Parse every line of `path` as a `usize`.
    fn numbered_lines(path: &Path) -> Vec<usize> {
        read(path)
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    }

    /// Verify `RequestRecord::Display` formats ok, failed, and unknown records on a single line.
    #[test]
    fn a_request_record_is_one_line_with_its_result() {
        let addr: SocketAddr = "100.87.92.92:51234".parse().unwrap();
        let ok = RequestRecord {
            addr: Some(addr),
            device: Some("amd-handheld".into()),
            op: Some("prepared"),
            bytes_sent: 10431 * 1024 * 1024,
            elapsed: Duration::from_secs(554),
            result: Ok(()),
        };
        assert_eq!(
            ok.to_string(),
            "hub: 100.87.92.92:51234 amd-handheld prepared sent 10937696256 bytes in 554 s: ok"
        );
        let failed = RequestRecord {
            addr: Some(addr),
            device: Some("amd-handheld".into()),
            op: Some("prepared"),
            bytes_sent: 741 * 1024 * 1024,
            elapsed: Duration::from_secs(907),
            result: Err("io-timeout: read timed out".into()),
        };
        assert_eq!(
            failed.to_string(),
            "hub: 100.87.92.92:51234 amd-handheld prepared sent 776994816 bytes in 907 s: \
             failed (io-timeout: read timed out)"
        );
        let unknown = RequestRecord {
            addr: None,
            device: None,
            op: None,
            bytes_sent: 0,
            elapsed: Duration::ZERO,
            result: Ok(()),
        };
        assert_eq!(
            unknown.to_string(),
            "hub: unknown unknown ? sent 0 bytes in 0 s: ok"
        );
    }

    /// Verify `mdns_labels` sanitizes and bounds DNS-SD instance and `.local.` hostnames.
    #[test]
    fn mdns_labels_produce_valid_bounded_dns_labels() {
        let (instance, hostname) = mdns_labels("Studio Mac.local", 8420);
        assert_eq!(instance, "studio-mac-local-8420");
        assert_eq!(hostname, "studio-mac-local-8420.local.");

        let (fallback, fallback_host) = mdns_labels("---", 9000);
        assert_eq!(fallback, "hub-9000");
        assert_eq!(fallback_host, "hub-9000.local.");

        let (long_inst, long_host) = mdns_labels(&"a".repeat(100), 65535);
        assert!(long_inst.len() <= 63, "{}", long_inst.len());
        assert!(long_host.ends_with(".local."));
    }

    /// Verify `StoppableStream` aborts a blocked read promptly when `stop` becomes true.
    #[test]
    fn stoppable_stream_wakes_blocked_read_on_stop_flag_without_socket_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _silent_peer = TcpStream::connect(addr).unwrap();
        let (accepted, _) = listener.accept().unwrap();

        let stop = AtomicBool::new(false);
        let started = Instant::now();
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut stream =
                    StoppableStream::new(TcpHubStream::from_stream(accepted).unwrap(), &stop)
                        .unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                assert_eq!(
                    stream.read_timeout().unwrap(),
                    Some(Duration::from_secs(10))
                );
                let mut buf = [0u8; 11];
                stream.read_exact(&mut buf).unwrap_err()
            });
            std::thread::sleep(Duration::from_millis(30));
            stop.store(true, Ordering::Release);
            let err = reader.join().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        });
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    /// Verify appending below `max_bytes` grows `hub.log` in place without rotating.
    #[test]
    fn appending_below_the_limit_grows_one_file() {
        let dir = TempDir::new("rot-below");
        let path = dir.path().join("hub.log");
        for line in ["one", "two", "three"] {
            append_line_rotating(&path, line, 1024, 5).unwrap();
        }
        assert_eq!(read(&path), "one\ntwo\nthree\n");
        assert!(!dir.path().join("hub.1.log").exists());
    }

    /// Verify rotating past `max_bytes` keeps at most five ordered log files (`hub.log` .. `hub.4.log`).
    #[test]
    fn filling_past_the_limit_keeps_the_newest_five_files() {
        let dir = TempDir::new("rot-five");
        let path = dir.path().join("hub.log");
        for line in 0..100 {
            append_line_rotating(&path, &format!("{line:04}"), 20, 5).unwrap();
        }
        let names = [
            "hub.log",
            "hub.1.log",
            "hub.2.log",
            "hub.3.log",
            "hub.4.log",
        ];
        for name in names {
            assert!(dir.path().join(name).exists(), "{name} is missing");
        }
        assert!(!dir.path().join("hub.5.log").exists());
        let files: Vec<Vec<usize>> = names
            .iter()
            .map(|name| numbered_lines(&dir.path().join(name)))
            .collect();
        for (index, file) in files.iter().enumerate() {
            assert!(
                file.windows(2).all(|pair| pair[0] < pair[1]),
                "file {index} is out of order"
            );
        }
        for pair in files.windows(2) {
            assert!(
                pair[0][0] > *pair[1].last().unwrap(),
                "the numbered files are out of order"
            );
        }
        assert_eq!(files[0].last().copied(), Some(99));
        assert!(
            !files.iter().flatten().any(|line| *line == 0),
            "the oldest lines are gone"
        );
    }

    /// Verify `keep == 1` resets `hub.log` without creating numbered backup files.
    #[test]
    fn keep_one_leaves_only_the_current_file() {
        let dir = TempDir::new("rot-one");
        let path = dir.path().join("hub.log");
        for line in 0..50 {
            append_line_rotating(&path, &format!("{line:04}"), 10, 1).unwrap();
        }
        assert!(path.exists());
        assert!(!dir.path().join("hub.1.log").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(numbered_lines(&path).last().copied(), Some(49));
    }

    /// Verify `append_line_rotating` creates missing parent directories automatically.
    #[test]
    fn appending_creates_the_parent_folder() {
        let dir = TempDir::new("rot-parent");
        let path = dir.path().join("nested").join("logs").join("hub.log");
        append_line_rotating(&path, "hello", 1024, 5).unwrap();
        assert_eq!(read(&path), "hello\n");
    }

    /// Verify `rotating_log_hook` serializes parallel request writers and keeps five intact files.
    #[test]
    fn rotating_log_hook_serializes_parallel_writers_and_keeps_five_files() {
        let dir = TempDir::new("rot-parallel");
        let log_path = dir.path().join("hub.log");
        let hook = rotating_log_hook(log_path.clone(), 180, HUB_LOG_KEEP, None);
        let addr: SocketAddr = "127.0.0.1:41234".parse().unwrap();

        std::thread::scope(|scope| {
            for worker in 0..6u64 {
                let hook = Arc::clone(&hook);
                scope.spawn(move || {
                    for seq in 0..25u64 {
                        hook(&RequestRecord {
                            addr: Some(addr),
                            device: Some(format!("dev-{worker}")),
                            op: Some("files"),
                            bytes_sent: worker * 100 + seq,
                            elapsed: Duration::from_secs(1),
                            result: Ok(()),
                        });
                    }
                });
            }
        });

        let names = [
            "hub.log",
            "hub.1.log",
            "hub.2.log",
            "hub.3.log",
            "hub.4.log",
        ];
        for name in names {
            let content = read(&dir.path().join(name));
            assert!(!content.is_empty(), "{name} should not be empty");
            for line in content.lines() {
                assert!(
                    line.starts_with("hub: 127.0.0.1:41234 dev-")
                        && line.contains(" files sent ")
                        && line.ends_with(" bytes in 1 s: ok"),
                    "corrupted parallel line in {name}: {line}"
                );
            }
        }
        assert!(!dir.path().join("hub.5.log").exists());
    }

    /// Verify `bind_listeners` treats an unbindable tailnet address as non-fatal and serves primary.
    #[test]
    fn bind_listeners_ignores_an_unbindable_tailnet_address_and_still_serves_primary() {
        let dir = TempDir::new("bind-fallback");
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let primary: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        // 100.64.255.254 is in CGNAT tailnet 100.64.0.0/10 (`pick_listen_addresses` accepts it),
        // and is unassigned on the host so `TcpListener::bind` fails with `AddrNotAvailable`.
        let unbindable_tailnet: IpAddr = "100.64.255.254".parse().unwrap();

        let listeners = bind_listeners(primary, Some(unbindable_tailnet)).unwrap();
        assert_eq!(listeners.len(), 1);
        let host = HubHost::start(
            listeners,
            HostConfig {
                app_id: "demo-game".into(),
                name: "hub".into(),
                targets: vec![HostOs::Linux],
                hub_dir: dir.path().join("hub"),
                store: Arc::new(MemoryStore::new()),
                files: None,
                pair: false,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        assert_eq!(host.addresses(), vec![primary]);
        host.stop();
    }
}
