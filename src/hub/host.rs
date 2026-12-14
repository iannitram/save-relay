// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): crates/core/src/hub/host.rs lines
// 1-92 and 134-331 (`HostConfig`, `RequestHook`, `RequestRecord`, `HostStatus`, `MAX_CONNECTIONS`,
// `HubHost`), and the display test at lines 395-435. See NOTICE. Changes here: per-app
// `RouteWire` and `PairWire`, keys in `CredentialStore` with `peers.json` under
// `<hub_dir>/<app_id>/`, pluggable `FilesHandler` (optional for pairing-only hubs), immediate
// accept-and-close on the 33rd concurrent connection, and short-polled active-socket shutdown so
// `stop()` wakes blocked reads promptly across Linux, macOS, and Windows.
//! A running home-network hub (#526): announces itself over mDNS when asked, routes incoming
//! pairing and file-transfer connections under a per-app wire header, reports each finished
//! request without pairing digits, and shows the owner any device waiting to pair.

use super::discover::announce;
use super::files::{serve_files, FilesWire};
use super::net::is_home_network;
use super::pair::PairWire;
use super::peers::{HubPeers, Peer};
use super::service::{
    name_ok, serve_pair, serve_request_hooked, RequestHandler, RouteWire, REQUEST_TIMEOUT,
};
use super::session::{PairingSession, WaitingDevice};
use super::stream::{Stream, TcpHubStream, IO_TIMEOUT};
use crate::creds::CredentialStore;
use crate::error::{Error, Result};
use crate::gamefiles::manifest::check_app_id;
use crate::gamefiles::HostOs;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Maximum concurrent connections served by a [`HubHost`]; a 33rd connection is accepted and
/// immediately closed without an answer.
pub const MAX_CONNECTIONS: usize = 32;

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
    /// The routed operation's stable name (`"pair"` or `"files"`); `None` without a header.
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
    streams: HashMap<u64, TcpStream>,
}

/// State shared between `HubHost`, its accept loop, and per-connection worker threads.
struct Shared {
    stop: AtomicBool,
    active: AtomicUsize,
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

impl RequestHandler for HostRequestHandler<'_> {
    /// Re-open an expired pairing window when pairing is enabled and run the SPAKE2 pairing handshake.
    fn pair(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
        if !self.shared.stop.load(Ordering::Acquire) {
            if let Some(pairing) = self.pairing {
                let mut session = pairing.lock().unwrap_or_else(|e| e.into_inner());
                if !session.is_open() {
                    *session = PairingSession::new();
                }
            }
        }
        let _peer = serve_pair(
            stream,
            self.pair_wire,
            self.pairing,
            device,
            target,
            self.peers,
        )?;
        Ok(())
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
                            let Ok(cloned) = stream.try_clone() else {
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
                                let id = guard.next_id;
                                guard.next_id += 1;
                                guard.streams.insert(id, cloned);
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
            for (_, stream) in guard.streams.drain() {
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
}
