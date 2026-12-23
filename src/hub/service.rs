// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): crates/core/src/hub/service.rs lines
// 1-87 (`ROUTE`, `REQUEST_TIMEOUT`, `Operation`, `name_ok`, `write_route`, `read_route`),
// 88-195 (`pair_context`, `serve_pair`, `DevicePairing`, `pair_hub`), and 196-287
// (`serve_request`, `serve_request_reported`, `connect`), plus the transcript-binding test at
// 522-558, leaving out the Bundle operation and game-specific logic (routing
// originally adapted there from iannitram/totk-universal at 80148e16). See NOTICE. Changes here:
// the 8-byte route magic comes
// from a per-app `RouteWire`, targets map to `gamefiles::HostOs`, dispatch goes through the
// `RequestHandler` trait, the request timeout is a parameter defaulting to `REQUEST_TIMEOUT`, and
// errors are plain `Error::Hub` (or `Error::Pairing`) values. The Report operation and its client
// (#530) are save-relay's own.
//! TCP hub request routing: one short header opens every hub connection and names the operation,
//! target platform and device name.
//!
//! Header layout on the wire:
//!
//! - 8-byte per-app route magic (`RouteWire`);
//! - 1-byte operation (`Pair = 1`, `Files = 3`, `Report = 4`, `PairV3 = 5`);
//! - 1-byte target platform (`Linux = 0`, `Windows = 1`, `Macos = 2`, `Ios = 3`, `Android = 4`);
//! - 1-byte UTF-8 device name length (`1..=128`);
//! - the UTF-8 device name (no control characters).
//!
//! Before reading the header, the server sets the socket's read and write timeouts to the request
//! timeout (default [`REQUEST_TIMEOUT`], 10 seconds). The whole header has that long, as do the
//! channel handshake and the pairing offer after it, so a silent or slow peer is dropped promptly.
//! [`Operation::Pair`] and [`Operation::PairV3`] are dispatched whether or not the device is
//! paired; [`Operation::Files`]
//! and [`Operation::Report`] check that the claimed name is in `peers.json` with its key in the
//! credential store and only then call their handler. The claimed name proves nothing: the long
//! [`IO_TIMEOUT`](super::stream::IO_TIMEOUT) starts once the handshake has checked the device's
//! key ([`handshake`](super::channel::handshake)).
//!
//! Wire values are per-app (`RouteWire`): an app that already shipped passes its own 8-byte magic
//! (`RouteWire::new`), while a new one takes `RouteWire::for_app(app_id)`.

use super::channel::{handshake_peer, transfer_error, ChannelWire, SAVE_RELAY_CHANNEL_TAG};
use super::files::refusal_reason;
use super::fleet::{save_record, DeviceRecord, MAX_LINE_BYTES};
use super::host::{RequestHook, RequestRecord};
use super::net::is_home_network;
use super::pair::{BeginError, DeviceAttempt, PairWire, PAIR_VERSION_3};
use super::peers::{find_peer, remember_hub, HubPeers, Peer};
use super::session::{Clock, PairingSession, SystemClock};
use super::stream::{Deadline, Stream, TcpHubStream};
use crate::error::{Error, PairFailure, Result};
use crate::gamefiles::HostOs;
use sha2_hub::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Default timeout for reading a connection's routing header before a transfer begins.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum UTF-8 byte length of a device name in the routing header.
pub const MAX_DEVICE_NAME_LEN: usize = 128;

/// The 4-byte prefix of every [`RouteWire::for_app`] magic, followed by four bytes derived from
/// `SHA-256("save-relay/<app-id>/hub/route/v1")`.
pub const SAVE_RELAY_ROUTE_PREFIX: [u8; 4] = *b"SRLY";

/// Device label reported in [`RequestReport`] whenever the claimed name is not paired.
pub const UNPAIRED_DEVICE: &str = "unpaired";

/// What makes one app's hub request routing its own: the 8-byte magic at the start of every
/// routing header.
///
/// An app that already shipped a hub passes its own 8-byte magic (`RouteWire::new`); a new app
/// takes `RouteWire::for_app(app_id)`, which scopes the magic under `save-relay` and `app_id` so
/// two apps never route each other's connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteWire {
    magic: [u8; 8],
}

impl RouteWire {
    /// An app's own 8-byte routing header magic.
    pub fn new(magic: [u8; 8]) -> RouteWire {
        RouteWire { magic }
    }

    /// save-relay's default magic for `app_id`: `SAVE_RELAY_ROUTE_PREFIX` (`"SRLY"`) followed by
    /// the first four bytes of `SHA-256("save-relay/<app-id>/hub/route/v1")`, so two apps never
    /// route each other.
    pub fn for_app(app_id: &str) -> RouteWire {
        let mut hash = Sha256::new();
        hash.update(format!("save-relay/{app_id}/hub/route/v1"));
        let digest = hash.finalize();
        let mut magic = [0u8; 8];
        magic[..4].copy_from_slice(&SAVE_RELAY_ROUTE_PREFIX);
        magic[4..].copy_from_slice(&digest[..4]);
        RouteWire { magic }
    }

    /// The 8-byte magic written at the start of every routing header.
    pub fn magic(&self) -> &[u8; 8] {
        &self.magic
    }
}

/// The operation requested in a hub routing header.
///
/// Wire byte values match the original protocol (`Pair = 1`, `Files = 3`, `Report = 4`; `2` is
/// its bundle operation, not used here), and `PairV3 = 5` is save-relay's own; any other value
/// is refused as an unknown operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Operation {
    /// Pair this device with the hub (wire byte `1`).
    Pair = 1,
    /// Pull prepared game files from the hub (wire byte `3`).
    Files = 3,
    /// Tell the hub about this device (wire byte `4`, #530).
    Report = 4,
    /// Pair with the hub answering first (wire byte `5`, #542).
    PairV3 = 5,
}

impl Operation {
    /// Short stable name for logs and reports (`"pair"`, `"files"` or `"report"`).
    pub fn name(self) -> &'static str {
        match self {
            Operation::Pair | Operation::PairV3 => "pair",
            Operation::Files => "files",
            Operation::Report => "report",
        }
    }

    /// The operation byte sent on the wire (`1` for `Pair`, `3` for `Files`, `4` for `Report`,
    /// `5` for `PairV3`).
    pub fn wire_byte(self) -> u8 {
        self as u8
    }
}

/// Handlers invoked by [`serve_request_reported`] once a connection's header has been routed.
///
/// Each method receives the stream right after the routing header, the validated device name, and
/// the target [`HostOs`].
pub trait RequestHandler {
    /// Handle an [`Operation::Pair`] request from `device` for `target`.
    ///
    /// Called whether or not `device` is already in `peers.json`, so an unpaired device can pair.
    fn pair(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()>;

    /// Handle an [`Operation::PairV3`] request (#542), under the same conditions as
    /// [`pair`](RequestHandler::pair). The default has no version 3, and the device then
    /// connects again for version 2.
    fn pair_v3(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
        let _ = (stream, device, target);
        Err(hub_error("unsupported hub request"))
    }

    /// Handle an [`Operation::Files`] request from paired `peer` for `target`.
    ///
    /// Only called after `peer` is found in `peers.json` with its key in the credential store. The
    /// stream still has the request timeout: the server side of
    /// [`handshake`](super::channel::handshake) switches it to
    /// [`IO_TIMEOUT`](super::stream::IO_TIMEOUT) once the device has proved that key. A handler
    /// with its own authentication calls [`Stream::configure_transfer`] after it.
    fn files(&mut self, stream: &mut dyn Stream, peer: &Peer, target: HostOs) -> Result<()>;

    /// Handle an [`Operation::Report`] request from paired `peer` for `target` (#530), under the
    /// same conditions as [`files`](RequestHandler::files). The default takes no reports.
    fn report(&mut self, stream: &mut dyn Stream, peer: &Peer, target: HostOs) -> Result<()> {
        let _ = (stream, peer, target);
        Err(hub_error("unsupported hub request"))
    }
}

/// What a served connection asked for, returned by [`serve_request_reported`] once a valid routing
/// header was read.
///
/// `device` holds the claimed name only if that device is paired in `peers.json` when the request
/// finishes; otherwise `device` is `"unpaired"` (`UNPAIRED_DEVICE`), whatever name was claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestReport {
    /// The routed operation.
    pub operation: Operation,
    /// The paired device's name, or `"unpaired"` if the claimed name is not paired.
    pub device: String,
}

fn hub_error(message: &str) -> Error {
    Error::Hub(message.into())
}

/// Keep plain hub errors (`Error::Hub` and `Error::Pairing`) and collapse any other error (such as
/// `Error::Io` with OS paths or details) into a plain `Error::Hub`.
fn route_error(error: Error) -> Error {
    match error {
        Error::Hub(_) | Error::Pairing(_) => error,
        other => transfer_error(other),
    }
}

fn read_io_error(error: io::Error) -> Error {
    if matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) {
        hub_error("hub request timed out")
    } else {
        transfer_error(error.into())
    }
}

fn target_to_byte(target: HostOs) -> Result<u8> {
    // `3ds` is never sent on the hub wire in 1.0: refuse it before writing any header bytes.
    let byte = match target {
        HostOs::Linux => 0,
        HostOs::Windows => 1,
        HostOs::Macos => 2,
        HostOs::Ios => 3,
        HostOs::Android => 4,
        HostOs::Threeds => return Err(hub_error("invalid target")),
    };
    Ok(byte)
}

fn byte_to_target(byte: u8) -> Result<HostOs> {
    match byte {
        0 => Ok(HostOs::Linux),
        1 => Ok(HostOs::Windows),
        2 => Ok(HostOs::Macos),
        3 => Ok(HostOs::Ios),
        4 => Ok(HostOs::Android),
        _ => Err(hub_error("invalid target")),
    }
}

/// Whether `name` is allowed in a routing header: non-empty, at most [`MAX_DEVICE_NAME_LEN`]
/// (128) UTF-8 bytes, and containing no control characters (`char::is_control`).
pub fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_DEVICE_NAME_LEN && !name.chars().any(char::is_control)
}

/// Write a routing header for `op`, `name`, and `target` under `wire` to `stream` and flush.
///
/// Refuses an invalid device name (or an unsupported `HostOs`) with `Error::Hub` before writing
/// any byte.
pub fn write_route(
    stream: &mut dyn Stream,
    wire: &RouteWire,
    op: Operation,
    name: &str,
    target: HostOs,
) -> Result<()> {
    if !name_ok(name) {
        return Err(hub_error("invalid device name"));
    }
    let target_byte = target_to_byte(target)?;
    let name_len = u8::try_from(name.len()).map_err(|_| hub_error("invalid device name"))?;
    let mut header = Vec::with_capacity(11 + name.len());
    header.extend_from_slice(&wire.magic);
    header.push(op.wire_byte());
    header.push(target_byte);
    header.push(name_len);
    header.extend_from_slice(name.as_bytes());
    stream
        .write_all(&header)
        .and_then(|()| stream.flush())
        .map_err(|error| transfer_error(error.into()))
}

/// Read and validate a routing header under `wire` from `stream`.
///
/// Refuses a mismatched magic, any operation other than `Pair` (`1`), `Files` (`3`), `Report`
/// (`4`) or `PairV3` (`5`), an unknown
/// target byte, or an invalid device name (empty, longer than 128 bytes, invalid UTF-8, or
/// containing control characters) with a plain `Error::Hub`.
pub fn read_route(
    stream: &mut dyn Stream,
    wire: &RouteWire,
) -> Result<(Operation, String, HostOs)> {
    let deadline = Deadline::start(stream).map_err(read_io_error)?;
    let mut prefix = [0u8; 11];
    deadline
        .read_exact(stream, &mut prefix)
        .map_err(read_io_error)?;
    if prefix[..8] != wire.magic {
        return Err(hub_error("unsupported hub request"));
    }
    let op = match prefix[8] {
        1 => Operation::Pair,
        3 => Operation::Files,
        4 => Operation::Report,
        5 => Operation::PairV3,
        _ => return Err(hub_error("unsupported hub request")),
    };
    let target = byte_to_target(prefix[9])?;
    let len = prefix[10] as usize;
    if len == 0 || len > MAX_DEVICE_NAME_LEN {
        return Err(hub_error("invalid device name"));
    }
    let mut bytes = vec![0u8; len];
    deadline
        .read_exact(stream, &mut bytes)
        .map_err(read_io_error)?;
    deadline.end(stream).map_err(read_io_error)?;
    let name = String::from_utf8(bytes).map_err(|_| hub_error("invalid device name"))?;
    if !name_ok(&name) {
        return Err(hub_error("invalid device name"));
    }
    Ok((op, name, target))
}

/// Handle one already-accepted home-network connection using [`REQUEST_TIMEOUT`] for the header.
///
/// Wraps [`serve_request_reported`] and returns only the outcome.
pub fn serve_request(
    stream: &mut dyn Stream,
    wire: &RouteWire,
    peers: &HubPeers<'_>,
    handler: &mut dyn RequestHandler,
) -> Result<()> {
    serve_request_reported(stream, wire, peers, REQUEST_TIMEOUT, handler).1
}

/// Handle one already-accepted home-network connection, returning a [`RequestReport`] alongside
/// the result once a valid routing header has been read.
///
/// Before reading the header, sets `stream`'s read and write timeouts to `request_timeout`. A
/// silent client is dropped with a plain `Error::Hub` once `request_timeout` expires.
///
/// - [`Operation::Pair`]: dispatched to [`RequestHandler::pair`] whether or not the device is
///   paired, keeping `request_timeout` on the stream until the handler adjusts it.
/// - [`Operation::PairV3`]: the same, to [`RequestHandler::pair_v3`].
/// - [`Operation::Files`] and [`Operation::Report`]: looks the exact claimed device name up in
///   `peers` (its name and its key); an unpaired name is refused with `Error::Hub` without
///   calling the handler. For a paired device, calls [`RequestHandler::files`] or
///   [`RequestHandler::report`], still under `request_timeout`.
///
/// The returned [`RequestReport`] names the device only when it is paired in `peers`
/// after the request; otherwise it reports [`UNPAIRED_DEVICE`] (`"unpaired"`).
pub fn serve_request_reported(
    stream: &mut dyn Stream,
    wire: &RouteWire,
    peers: &HubPeers<'_>,
    request_timeout: Duration,
    handler: &mut dyn RequestHandler,
) -> (Option<RequestReport>, Result<()>) {
    let mut learned: Option<(Operation, String)> = None;
    let result = (|| {
        stream.set_read_timeout(Some(request_timeout))?;
        stream.set_write_timeout(Some(request_timeout))?;
        let (op, device, target) = read_route(stream, wire)?;
        learned = Some((op, device.clone()));
        match op {
            Operation::Pair => {
                handler.pair(stream, &device, target)?;
            }
            Operation::PairV3 => {
                handler.pair_v3(stream, &device, target)?;
            }
            Operation::Files | Operation::Report => {
                let Some(peer) = find_peer(peers.hub_dir, peers.store, peers.app, &device)? else {
                    return Err(hub_error("this device is not paired"));
                };
                if op == Operation::Files {
                    handler.files(stream, &peer, target)?;
                } else {
                    handler.report(stream, &peer, target)?;
                }
            }
        }
        Ok(())
    })()
    .map_err(route_error);

    let report = learned.map(|(operation, device)| {
        let paired = find_peer(peers.hub_dir, peers.store, peers.app, &device)
            .ok()
            .flatten()
            .is_some();
        RequestReport {
            operation,
            device: if paired {
                device
            } else {
                UNPAIRED_DEVICE.to_owned()
            },
        }
    });
    (report, result)
}

/// A stream that adds up how many bytes were written through it, for the request record.
struct CountingStream<'a> {
    inner: &'a mut dyn Stream,
    written: u64,
}

impl Read for CountingStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for CountingStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Stream for CountingStream<'_> {
    fn can_time_out(&self) -> bool {
        self.inner.can_time_out()
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.set_write_timeout(timeout)
    }

    fn read_timeout(&self) -> io::Result<Option<Duration>> {
        self.inner.read_timeout()
    }

    fn write_timeout(&self) -> io::Result<Option<Duration>> {
        self.inner.write_timeout()
    }

    fn configure_transfer(&mut self) -> io::Result<()> {
        self.inner.configure_transfer()
    }
}

/// Handle one already-accepted home-network connection and report it to `hook`, if any.
///
/// Behaves exactly like [`serve_request_reported`] and returns only the outcome, but it also
/// times the request and counts the bytes the hub wrote back, then calls `hook` exactly once with
/// the finished [`RequestRecord`]. A request that fails before a valid routing header was read is
/// still reported once, with `device` and `op` both `None`.
pub fn serve_request_hooked(
    stream: &mut dyn Stream,
    wire: &RouteWire,
    peers: &HubPeers<'_>,
    request_timeout: Duration,
    handler: &mut dyn RequestHandler,
    addr: Option<SocketAddr>,
    hook: Option<&RequestHook>,
) -> Result<()> {
    let started = Instant::now();
    let mut counting = CountingStream {
        inner: stream,
        written: 0,
    };
    let (report, result) =
        serve_request_reported(&mut counting, wire, peers, request_timeout, handler);
    let bytes_sent = counting.written;
    let elapsed = started.elapsed();
    if let Some(hook) = hook {
        let record = RequestRecord {
            addr,
            device: report.as_ref().map(|report| report.device.clone()),
            op: report.as_ref().map(|report| report.operation.name()),
            bytes_sent,
            elapsed,
            result: match &result {
                Ok(()) => Ok(()),
                Err(error) => Err(format!("{}: {error}", error.code())),
            },
        };
        hook(&record);
    }
    result
}

/// Connect to a hub on the home network at `addr` and write the routing header.
///
/// Refuses port `0`, an invalid device name, an unsupported target, or a non-home-network address
/// before opening a socket. Any failure is returned as a plain `Error::Hub`.
pub fn connect(
    addr: SocketAddr,
    wire: &RouteWire,
    op: Operation,
    name: &str,
    target: HostOs,
) -> Result<TcpHubStream> {
    if addr.port() == 0 {
        return Err(hub_error("invalid hub port"));
    }
    if !name_ok(name) {
        return Err(hub_error("invalid device name"));
    }
    let _ = target_to_byte(target)?;
    let mut stream = TcpHubStream::connect(addr).map_err(route_error)?;
    write_route(&mut stream, wire, op, name, target)?;
    Ok(stream)
}

/// The hub's answer to a report it kept.
const REPORT_OK: &[u8] = b"ok";

/// The largest answer a device reads to its report.
const MAX_REPORT_REPLY: usize = 256;

/// What makes one app's fleet report its own (#530): the sealed channel and the labels of the
/// record frame and the answer frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetWire {
    channel: ChannelWire,
    report_aad: Vec<u8>,
    reply_aad: Vec<u8>,
}

impl FleetWire {
    /// Labels scoped under `save-relay/<app-id>/hub/fleet/v1`.
    pub fn for_app(app_id: &str) -> FleetWire {
        let prefix = format!("save-relay/{app_id}/hub/fleet/v1");
        FleetWire {
            channel: ChannelWire::new(SAVE_RELAY_CHANNEL_TAG, format!("{prefix}/")),
            report_aad: format!("{prefix}/report").into_bytes(),
            reply_aad: format!("{prefix}/reply").into_bytes(),
        }
    }
}

/// The hub's side of an already-routed [`Operation::Report`] request from paired `peer` for
/// `target`: open the sealed channel, take one record line, keep it in `hub_dir`'s fleet file
/// and answer `ok` or a short refusal. A record that names another device than `peer`, or
/// another system than the request, is refused.
pub fn serve_report(
    stream: &mut dyn Stream,
    wire: &FleetWire,
    peer: &Peer,
    hub_dir: &Path,
    target: HostOs,
) -> Result<()> {
    let mut channel = handshake_peer(stream, &wire.channel, peer, target.token(), true)?;
    // One small message each way: not the long transfer timeout the handshake switched to.
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    let line = channel.receive(stream, &wire.report_aad, MAX_LINE_BYTES)?;
    let kept = keep_report(&line, peer, hub_dir, target);
    let reply = match &kept {
        Ok(()) => REPORT_OK.to_vec(),
        Err(error) => {
            let reason = match error {
                Error::Hub(message) => message.as_str(),
                _ => "the hub could not keep the report",
            };
            serde_json::json!({ "refused": reason })
                .to_string()
                .into_bytes()
        }
    };
    channel.send(stream, &wire.reply_aad, reply)?;
    kept
}

fn keep_report(line: &[u8], peer: &Peer, hub_dir: &Path, target: HostOs) -> Result<()> {
    let line = std::str::from_utf8(line).map_err(|_| hub_error("invalid device record"))?;
    let record = DeviceRecord::from_line(line)?;
    if record.device != peer.device {
        return Err(hub_error("the report names another device"));
    }
    if record.os != target {
        return Err(hub_error("the report names another system"));
    }
    save_record(hub_dir, &record)
}

/// The device's side of a report on an already-routed stream: `hub` is the peer this device
/// paired with, holding their key.
pub fn send_report(
    stream: &mut dyn Stream,
    wire: &FleetWire,
    hub: &Peer,
    record: &DeviceRecord,
) -> Result<()> {
    let line = record.to_line()?;
    // A hub that does not take reports (an older one) or does not know this device just closes.
    let not_taken = || {
        hub_error(
            "the hub did not take the report: if it runs an older save-relay, update it; \
             otherwise check that this device is still paired with it",
        )
    };
    let key = hub.key()?;
    let mut channel =
        super::channel::handshake(stream, &wire.channel, &key, record.os.token(), false)
            .map_err(|_| not_taken())?;
    channel.send(stream, &wire.report_aad, line.into_bytes())?;
    let reply = channel
        .receive(stream, &wire.reply_aad, MAX_REPORT_REPLY)
        .map_err(|_| not_taken())?;
    if reply == REPORT_OK {
        return Ok(());
    }
    match refusal_reason(&reply) {
        Some(reason) => Err(hub_error(&format!("the hub refused the report: {reason}"))),
        None => Err(not_taken()),
    }
}

/// Report `record` to the hub at `addr`: connect (a home-network address only), route under
/// the record's device name and system, and [`send_report`].
pub fn report_hub(
    addr: SocketAddr,
    route_wire: &RouteWire,
    wire: &FleetWire,
    hub: &Peer,
    record: &DeviceRecord,
) -> Result<()> {
    if !is_home_network(addr.ip()) {
        return Err(hub_error("hub address is outside the home network"));
    }
    record.to_line()?;
    let mut stream = connect(
        addr,
        route_wire,
        Operation::Report,
        &record.device,
        record.os,
    )?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    send_report(&mut stream, wire, hub, record)
}

fn peer_record_name_ok(name: &str) -> bool {
    name_ok(name)
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

/// Build the pairing transcript context binding `wire`, the claimed `device` name, and `target`.
///
/// Both sides pass this byte slice into the pairing exchange so an attacker who alters the
/// unauthenticated routing header (`device` or `target`) causes the two screens to show different
/// digits and the confirmation MACs to reject without recording a peer on either side (#520).
pub fn pair_context(wire: &PairWire, device: &str, target: HostOs) -> Vec<u8> {
    let label = wire.context();
    let target_bytes = target.token().as_bytes();
    let device_bytes = device.as_bytes();
    let mut out = Vec::with_capacity(12 + label.len() + target_bytes.len() + device_bytes.len());
    out.extend_from_slice(&(label.len() as u32).to_be_bytes());
    out.extend_from_slice(label);
    out.extend_from_slice(&(target_bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(target_bytes);
    out.extend_from_slice(&(device_bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(device_bytes);
    out
}

/// Run the hub's side of an already-routed [`Operation::Pair`] request from `device` for `target`,
/// binding the pairing transcript to [`pair_context`]. It speaks the version of `wire`: for an
/// [`Operation::PairV3`] request pass [`PairWire::v3`].
///
/// When `pairing` is `None`, answers with the closed-window status and returns
/// `Error::Pairing(PairFailure::Closed)` without recording anything.
pub fn serve_pair<C: Clock>(
    stream: &mut dyn Stream,
    wire: &PairWire,
    pairing: Option<&Mutex<PairingSession<C>>>,
    device: &str,
    target: HostOs,
    peers: &HubPeers<'_>,
) -> Result<Peer> {
    if !name_ok(device) {
        return Err(hub_error("invalid device name"));
    }
    let _ = target_to_byte(target)?;
    let context = pair_context(wire, device, target);
    super::pair::hub_side(stream, wire, pairing, device, peers, &context).map_err(route_error)
}

/// The device side of an in-progress hub pairing over a routed stream (#520).
///
/// Holds the connected stream and [`DeviceAttempt`] after key exchange so the caller can show
/// [`DevicePairing::digits`] and then call [`DevicePairing::finish`] with the person's answer.
pub struct DevicePairing<S: Stream = TcpHubStream, C: Clock = SystemClock> {
    stream: S,
    attempt: DeviceAttempt<C>,
    addr: Option<SocketAddr>,
}

impl<S: Stream, C: Clock> std::fmt::Debug for DevicePairing<S, C> {
    /// Names nothing of the exchange: no key, digits or transcript.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevicePairing")
            .field("addr", &self.addr)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

impl DevicePairing<TcpHubStream, SystemClock> {
    /// Connect to `addr` on the home network, write the routing header for `(device, target)`
    /// under `route_wire`, and run the pairing key exchange under `pair_wire` bound to
    /// [`pair_context`].
    ///
    /// When `pair_wire` offers version 3, it asks for [`Operation::PairV3`] first. A connection
    /// that ends before the hub sends any byte (a hub without version 3) is followed by one
    /// more, for [`Operation::Pair`] and version 2. Nothing else falls back.
    pub fn connect(
        addr: SocketAddr,
        route_wire: &RouteWire,
        pair_wire: &PairWire,
        device: &str,
        target: HostOs,
    ) -> Result<Self> {
        if let Some(v3) = pair_wire.v3() {
            let mut stream = connect(addr, route_wire, Operation::PairV3, device, target)?;
            let context = pair_context(&v3, device, target);
            match DeviceAttempt::try_begin(&mut stream, &v3, &context, SystemClock) {
                Ok(attempt) => {
                    return Ok(DevicePairing {
                        stream,
                        attempt,
                        addr: Some(addr),
                    });
                }
                Err(BeginError::NoHubByte) => {}
                Err(BeginError::Failed(error)) => return Err(route_error(error)),
            }
        }
        let mut stream = connect(addr, route_wire, Operation::Pair, device, target)?;
        let context = pair_context(pair_wire, device, target);
        let attempt = DeviceAttempt::begin_with(&mut stream, pair_wire, &context, SystemClock)
            .map_err(route_error)?;
        Ok(DevicePairing {
            stream,
            attempt,
            addr: Some(addr),
        })
    }
}

impl<S: Stream> DevicePairing<S, SystemClock> {
    /// Write the [`Operation::Pair`] routing header for `(device, target)` under `route_wire` to
    /// `stream` and run the pairing key exchange under `pair_wire` bound to [`pair_context`].
    /// One stream cannot be connected again, so this is always version 2.
    pub fn begin_in(
        mut stream: S,
        route_wire: &RouteWire,
        pair_wire: &PairWire,
        device: &str,
        target: HostOs,
    ) -> Result<Self> {
        write_route(&mut stream, route_wire, Operation::Pair, device, target)?;
        let context = pair_context(pair_wire, device, target);
        let attempt = DeviceAttempt::begin_with(&mut stream, pair_wire, &context, SystemClock)
            .map_err(route_error)?;
        Ok(DevicePairing {
            stream,
            attempt,
            addr: None,
        })
    }
}

impl<S: Stream, C: Clock> DevicePairing<S, C> {
    /// The six digits to show on this device for comparison against the hub's screen.
    pub fn digits(&self) -> &str {
        self.attempt.digits()
    }

    /// Finish the pairing exchange with the person's `accepted` answer.
    ///
    /// When `accepted` is `false` or the exchange fails, sends the refusal on the stream, writes
    /// nothing to `peers.json`, the credential store, or `hub.json`, and returns an error. When
    /// both sides accept, records `hub_name` and its pairing key in `peers` and, if connected over
    /// TCP via [`DevicePairing::connect`], remembers `(hub_name, addr)` in `hub.json`.
    pub fn finish(self, accepted: bool, hub_name: &str, peers: &HubPeers<'_>) -> Result<()> {
        self.finish_with_cancel(accepted, hub_name, peers, &|| false)
    }

    /// [`finish`](DevicePairing::finish) that `cancel` (Back) can end while it waits for the
    /// hub. In version 3 a Back after the owner accepted records nothing on either side.
    pub fn finish_with_cancel(
        mut self,
        accepted: bool,
        hub_name: &str,
        peers: &HubPeers<'_>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<()> {
        if accepted && !peer_record_name_ok(hub_name) {
            let _ = self
                .attempt
                .finish(&mut self.stream, false, hub_name, peers, &|| false);
            if self.addr.is_some() {
                await_hub_refusal_ack(&mut self.stream);
            }
            return Err(hub_error("invalid hub name"));
        }
        let version = self.attempt.version();
        let outcome = self
            .attempt
            .finish(&mut self.stream, accepted, hub_name, peers, cancel);
        let left = !accepted || matches!(outcome, Err(Error::Pairing(PairFailure::Cancelled)));
        if left && self.addr.is_some() {
            await_hub_refusal_ack(&mut self.stream);
        }
        let _peer = outcome.map_err(route_error)?;
        if let Some(addr) = self.addr {
            if version == PAIR_VERSION_3 {
                await_hub_close(&mut self.stream);
            }
            remember_hub(peers.hub_dir, hub_name, &addr.to_string()).map_err(route_error)?;
        }
        Ok(())
    }
}

/// Drain the hub's 33-byte refusal reply (or EOF) on a live TCP pairing stream after declining so
/// the hub's `PairingSession` slot is already released when `DevicePairing::finish` returns.
fn await_hub_refusal_ack<S: Stream>(stream: &mut S) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    // The refusal, and before it a version 3 hub-accept the device did not wait for.
    let mut sink = [0u8; 66];
    let mut read_total = 0usize;
    while read_total < sink.len() {
        match stream.read(&mut sink[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// In version 3 the hub records on reading the device's last message and only then closes the
/// connection: wait for that, so a pull right after pairing finds the record. No new byte on the
/// wire, and nothing changes on this device whatever happens here.
fn await_hub_close<S: Stream>(stream: &mut S) {
    let _ = stream.set_read_timeout(Some(HUB_CLOSE_WAIT));
    let mut sink = [0u8; 1];
    while matches!(stream.read(&mut sink), Err(error) if error.kind() == io::ErrorKind::Interrupted)
    {
    }
}

/// How long [`await_hub_close`] waits for a hub that keeps the connection open.
const HUB_CLOSE_WAIT: Duration = Duration::from_secs(10);

/// Connect to a hub at `addr`, run [`DevicePairing`], ask `confirm` with the six digits, and
/// complete the exchange (#520).
///
/// Validates `hub_name`, `device`, `target`, non-zero port, and the home-network IP rule before
/// opening any socket. Writes both the paired peer key/record and `hub.json` when pairing
/// succeeds, and writes neither when refused or failed.
#[allow(clippy::too_many_arguments)]
pub fn pair_hub(
    addr: SocketAddr,
    route_wire: &RouteWire,
    pair_wire: &PairWire,
    device: &str,
    target: HostOs,
    hub_name: &str,
    peers: &HubPeers<'_>,
    confirm: impl FnOnce(&str) -> Result<bool>,
) -> Result<()> {
    if !peer_record_name_ok(hub_name) {
        return Err(hub_error("invalid hub name"));
    }
    let pairing = DevicePairing::connect(addr, route_wire, pair_wire, device, target)?;
    let accepted = match confirm(pairing.digits()) {
        Ok(accepted) => accepted,
        Err(error) => {
            let _ = pairing.finish(false, hub_name, peers);
            return Err(error);
        }
    };
    pairing.finish(accepted, hub_name, peers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::creds::MemoryStore;
    use crate::error::PairFailure;
    use crate::hub::host::RequestHook;
    use crate::hub::pair::{pair_device_in, pair_hub_in, PairWire};
    use crate::hub::peers::{remember_peer, HubPeers};
    use crate::hub::session::PairingSession;
    use crate::hub::stream::MemoryHubStream;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn route_wire_for_app_is_scoped_deterministic_and_distinct() {
        let a = RouteWire::for_app("game-a");
        let a_again = RouteWire::for_app("game-a");
        let b = RouteWire::for_app("game-b");
        assert_eq!(a, a_again);
        assert_ne!(a, b);
        assert_eq!(&a.magic()[..4], &SAVE_RELAY_ROUTE_PREFIX);
        assert_eq!(&b.magic()[..4], &SAVE_RELAY_ROUTE_PREFIX);

        let custom = RouteWire::new(*b"CUSTREQ1");
        assert_eq!(custom.magic(), b"CUSTREQ1");
        assert_ne!(custom, a);
    }

    #[test]
    fn name_ok_enforces_length_and_control_character_rules() {
        assert!(name_ok("a"));
        assert!(name_ok("steam-deck"));
        assert!(name_ok("handheld 01"));
        assert!(name_ok("携帯機"));
        assert!(name_ok(&"x".repeat(MAX_DEVICE_NAME_LEN)));

        assert!(!name_ok(""));
        assert!(!name_ok(&"x".repeat(MAX_DEVICE_NAME_LEN + 1)));
        // 43 three-byte UTF-8 chars = 129 bytes (> 128 byte limit).
        assert!(!name_ok(&"漢".repeat(43)));
        // 42 three-byte UTF-8 chars = 126 bytes (<= 128 byte limit).
        assert!(name_ok(&"漢".repeat(42)));
        for bad in [
            "a\0b",
            "a\nb",
            "a\rb",
            "a\tb",
            "a\x1fb",
            "a\x7fb",
            "a\u{0085}b",
        ] {
            assert!(!name_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn write_and_read_route_round_trip_every_operation_and_target() {
        let wire = RouteWire::for_app("example-game");
        let targets = [
            (HostOs::Linux, 0u8),
            (HostOs::Windows, 1),
            (HostOs::Macos, 2),
            (HostOs::Ios, 3),
            (HostOs::Android, 4),
        ];
        let ops = [
            (Operation::Pair, 1u8, "pair"),
            (Operation::Files, 3, "files"),
            (Operation::Report, 4, "report"),
            (Operation::PairV3, 5, "pair"),
        ];
        for (op, op_byte, op_name) in ops {
            assert_eq!(op.wire_byte(), op_byte);
            assert_eq!(op.name(), op_name);
            for (target, target_byte) in targets {
                let (mut writer, mut reader) = MemoryHubStream::pair();
                write_route(&mut writer, &wire, op, "handheld", target).unwrap();
                drop(writer);

                let mut raw = Vec::new();
                reader.read_to_end(&mut raw).unwrap();
                let mut expected = Vec::new();
                expected.extend_from_slice(wire.magic());
                expected.extend_from_slice(&[op_byte, target_byte, 8]);
                expected.extend_from_slice(b"handheld");
                assert_eq!(raw, expected);

                let (mut feed, mut read_end) = MemoryHubStream::pair();
                feed.write_all(&raw).unwrap();
                drop(feed);
                let parsed = read_route(&mut read_end, &wire).unwrap();
                assert_eq!(parsed, (op, "handheld".to_string(), target));
            }
        }
    }

    #[test]
    fn read_route_refuses_invalid_target_bytes() {
        let wire = RouteWire::for_app("example-game");
        for bad_target in [5u8, 6, 42, 255] {
            let (mut writer, mut reader) = MemoryHubStream::pair();
            let mut header = Vec::new();
            header.extend_from_slice(wire.magic());
            header.extend_from_slice(&[Operation::Pair.wire_byte(), bad_target, 5]);
            header.extend_from_slice(b"phone");
            writer.write_all(&header).unwrap();
            drop(writer);
            assert_eq!(
                read_route(&mut reader, &wire).unwrap_err(),
                Error::Hub("invalid target".into())
            );
        }
    }

    #[test]
    fn route_error_preserves_hub_and_pairing_and_sanitizes_other_errors() {
        let hub = Error::Hub("this device is not paired".into());
        assert_eq!(route_error(hub.clone()), hub);

        let pairing = Error::Pairing(PairFailure::Closed);
        assert_eq!(route_error(pairing.clone()), pairing);

        let leaked = Error::Io("/private/secret/peers.json: permission denied".into());
        let sanitized = route_error(leaked);
        assert_eq!(
            sanitized,
            Error::Hub("transfer interrupted or a build file is unavailable".into())
        );
        assert!(!sanitized.to_string().contains("peers.json"));
        assert!(!sanitized.to_string().contains("/private"));
    }

    #[test]
    fn connect_refuses_invalid_name_and_public_address_before_connecting() {
        let wire = RouteWire::for_app("example-game");
        let loopback: SocketAddr = "127.0.0.1:9".parse().unwrap();
        for bad in ["", "bad\nname", &"a".repeat(MAX_DEVICE_NAME_LEN + 1)] {
            assert_eq!(
                connect(loopback, &wire, Operation::Files, bad, HostOs::Linux).unwrap_err(),
                Error::Hub("invalid device name".into())
            );
        }
        // 192.0.2.1 is TEST-NET-1: never routed, outside home network.
        let public: SocketAddr = "192.0.2.1:9".parse().unwrap();
        let err = connect(public, &wire, Operation::Pair, "phone", HostOs::Android).unwrap_err();
        assert!(matches!(err, Error::Hub(_)), "{err:?}");
        assert_eq!(err.code(), "hub");
    }

    const APP: &str = "example-game";

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

    /// A hub folder and the credential store that goes with it.
    struct TempDir(PathBuf, MemoryStore);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "save-relay-service-{label}-{}-{}",
                std::process::id(),
                NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path, MemoryStore::new())
        }

        fn peers(&self) -> HubPeers<'_> {
            HubPeers {
                hub_dir: &self.0,
                store: &self.1,
                app: APP,
            }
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

    struct WritingHandler {
        chunks: Vec<Vec<u8>>,
    }

    impl RequestHandler for WritingHandler {
        fn pair(&mut self, stream: &mut dyn Stream, _device: &str, _target: HostOs) -> Result<()> {
            for chunk in &self.chunks {
                stream.write_all(chunk)?;
            }
            Ok(())
        }

        fn files(&mut self, stream: &mut dyn Stream, _peer: &Peer, _target: HostOs) -> Result<()> {
            for chunk in &self.chunks {
                stream.write_all(chunk)?;
            }
            Ok(())
        }
    }

    struct RealPairHandler {
        wire: PairWire,
        session: Arc<Mutex<PairingSession>>,
        hub_dir: PathBuf,
        store: Arc<MemoryStore>,
    }

    impl RequestHandler for RealPairHandler {
        fn pair(&mut self, stream: &mut dyn Stream, device: &str, _target: HostOs) -> Result<()> {
            let peers = HubPeers {
                hub_dir: &self.hub_dir,
                store: &*self.store,
                app: APP,
            };
            pair_hub_in(stream, &self.wire, &self.session, device, &peers)?;
            Ok(())
        }

        fn files(&mut self, _stream: &mut dyn Stream, _peer: &Peer, _target: HostOs) -> Result<()> {
            unreachable!("this test only pairs")
        }
    }

    fn record_hook(seen: Arc<Mutex<Vec<RequestRecord>>>) -> RequestHook {
        Arc::new(move |record: &RequestRecord| seen.lock().unwrap().push(record.clone()))
    }

    #[test]
    fn the_hook_is_called_once_per_routed_request_with_the_bytes_written() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listener_addr = listener.local_addr().unwrap();
        let wire = RouteWire::for_app("example-game");
        let hub_dir = TempDir::new("hook-loopback");
        remember_peer(hub_dir.path(), &hub_dir.1, APP, "paired-deck", &[7u8; 32]).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let hook = record_hook(Arc::clone(&seen));

        // 1. Pair (unpaired) over loopback: one write of 7 bytes.
        let hook_1 = Arc::clone(&hook);
        let (peer_1, written_1) = thread::scope(|scope| {
            let client = scope.spawn(move || {
                let mut stream = connect(
                    listener_addr,
                    &wire,
                    Operation::Pair,
                    "handheld",
                    HostOs::Android,
                )
                .unwrap();
                let mut got = [0u8; 7];
                stream.read_exact(&mut got).unwrap();
                assert_eq!(&got, b"paired!");
            });

            let (accepted, peer) = listener.accept().unwrap();
            let mut stream = TcpHubStream::from_stream(accepted).unwrap();
            let mut handler = WritingHandler {
                chunks: vec![b"paired!".to_vec()],
            };
            serve_request_hooked(
                &mut stream,
                &wire,
                &hub_dir.peers(),
                REQUEST_TIMEOUT,
                &mut handler,
                Some(peer),
                Some(&hook_1),
            )
            .unwrap();
            client.join().unwrap();
            (peer, stream.bytes_written())
        });
        assert_eq!(written_1, 7);

        // 2. Files (paired) over loopback: multiple writes totalling 13 bytes.
        let hook_2 = Arc::clone(&hook);
        let (peer_2, written_2) = thread::scope(|scope| {
            let client = scope.spawn(move || {
                let mut stream = connect(
                    listener_addr,
                    &wire,
                    Operation::Files,
                    "paired-deck",
                    HostOs::Linux,
                )
                .unwrap();
                let mut got = [0u8; 13];
                stream.read_exact(&mut got).unwrap();
                assert_eq!(&got, b"chunk1chunk2!");
            });

            let (accepted, peer) = listener.accept().unwrap();
            let mut stream = TcpHubStream::from_stream(accepted).unwrap();
            let mut handler = WritingHandler {
                chunks: vec![b"chunk1".to_vec(), b"chunk2!".to_vec()],
            };
            serve_request_hooked(
                &mut stream,
                &wire,
                &hub_dir.peers(),
                REQUEST_TIMEOUT,
                &mut handler,
                Some(peer),
                Some(&hook_2),
            )
            .unwrap();
            client.join().unwrap();
            (peer, stream.bytes_written())
        });
        assert_eq!(written_2, 13);

        // 3. Files (unpaired) over loopback: refused with 0 bytes written, hook still fires once.
        let hook_3 = Arc::clone(&hook);
        let peer_3 = thread::scope(|scope| {
            let client = scope.spawn(move || {
                let mut stream = connect(
                    listener_addr,
                    &wire,
                    Operation::Files,
                    "stranger",
                    HostOs::Android,
                )
                .unwrap();
                let mut got = Vec::new();
                stream.read_to_end(&mut got).unwrap();
                assert!(got.is_empty());
            });

            let (accepted, peer) = listener.accept().unwrap();
            let mut stream = TcpHubStream::from_stream(accepted).unwrap();
            let mut handler = WritingHandler {
                chunks: vec![b"secret".to_vec()],
            };
            let err = serve_request_hooked(
                &mut stream,
                &wire,
                &hub_dir.peers(),
                REQUEST_TIMEOUT,
                &mut handler,
                Some(peer),
                Some(&hook_3),
            )
            .unwrap_err();
            assert_eq!(err, Error::Hub("this device is not paired".into()));
            drop(stream);
            client.join().unwrap();
            peer
        });

        let records = seen.lock().unwrap();
        assert_eq!(records.len(), 3);

        assert_eq!(records[0].addr, Some(peer_1));
        assert_eq!(records[0].device.as_deref(), Some(UNPAIRED_DEVICE));
        assert_eq!(records[0].op, Some("pair"));
        assert_eq!(records[0].bytes_sent, 7);
        assert_eq!(records[0].result, Ok(()));
        assert_eq!(
            records[0].to_string(),
            format!(
                "hub: {peer_1} unpaired pair sent 7 bytes in {} s: ok",
                records[0].elapsed.as_secs()
            )
        );

        assert_eq!(records[1].addr, Some(peer_2));
        assert_eq!(records[1].device.as_deref(), Some("paired-deck"));
        assert_eq!(records[1].op, Some("files"));
        assert_eq!(records[1].bytes_sent, 13);
        assert_eq!(records[1].result, Ok(()));
        assert_eq!(
            records[1].to_string(),
            format!(
                "hub: {peer_2} paired-deck files sent 13 bytes in {} s: ok",
                records[1].elapsed.as_secs()
            )
        );

        assert_eq!(records[2].addr, Some(peer_3));
        assert_eq!(records[2].device.as_deref(), Some(UNPAIRED_DEVICE));
        assert_eq!(records[2].op, Some("files"));
        assert_eq!(records[2].bytes_sent, 0);
        assert_eq!(
            records[2].result,
            Err("hub: this device is not paired".to_string())
        );
        assert_eq!(
            records[2].to_string(),
            format!(
                "hub: {peer_3} unpaired files sent 0 bytes in {} s: failed (hub: this device is not paired)",
                records[2].elapsed.as_secs()
            )
        );
    }

    #[test]
    fn a_request_that_fails_before_its_header_is_reported_with_no_device_or_op() {
        let wire = RouteWire::for_app("example-game");
        let (mut client, mut server) = MemoryHubStream::pair();
        client.write_all(b"not a hub request").unwrap();
        client.flush().unwrap();

        let hub_dir = TempDir::new("pre-header-fail");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hook = record_hook(Arc::clone(&seen));
        let mut handler = WritingHandler { chunks: Vec::new() };
        let result = serve_request_hooked(
            &mut server,
            &wire,
            &hub_dir.peers(),
            REQUEST_TIMEOUT,
            &mut handler,
            None,
            Some(&hook),
        );
        assert!(result.is_err());

        let records = seen.lock().unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.addr, None);
        assert_eq!(record.device, None);
        assert_eq!(record.op, None);
        assert_eq!(record.bytes_sent, 0);
        assert_eq!(
            record.result,
            Err("hub: unsupported hub request".to_string())
        );
        assert_eq!(
            record.to_string(),
            format!(
                "hub: unknown unknown ? sent 0 bytes in {} s: failed (hub: unsupported hub request)",
                record.elapsed.as_secs()
            )
        );
    }

    #[test]
    fn a_pairing_request_record_never_carries_the_pairing_digits() {
        let route_wire = RouteWire::for_app("example-game");
        let pair_wire = PairWire::for_app("example-game");

        for owner_accepts in [false, true] {
            let hub_dir = TempDir::new("pair-digits-hub");
            let device_dir = TempDir::new("pair-digits-device");
            let session = Arc::new(Mutex::new(PairingSession::new()));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let hook = record_hook(Arc::clone(&seen));
            let (mut client, mut server) = MemoryHubStream::pair();

            let pair_wire_client = pair_wire.clone();
            let session_client = Arc::clone(&session);
            let device_path = device_dir.path().to_path_buf();
            let observed_digits = Arc::new(Mutex::new(None::<String>));
            let observed_digits_client = Arc::clone(&observed_digits);

            let server_result = thread::scope(|scope| {
                let device = scope.spawn(move || {
                    write_route(
                        &mut client,
                        &route_wire,
                        Operation::Pair,
                        "phone",
                        HostOs::Android,
                    )
                    .unwrap();
                    pair_device_in(
                        &mut client,
                        &pair_wire_client,
                        "home-hub",
                        &HubPeers {
                            hub_dir: &device_path,
                            store: &MemoryStore::new(),
                            app: APP,
                        },
                        &mut |digits| {
                            assert_eq!(digits.len(), 6);
                            *observed_digits_client.lock().unwrap() = Some(digits.to_owned());
                            let waiting = loop {
                                if let Some(waiting) = session_client.lock().unwrap().waiting() {
                                    break waiting;
                                }
                                thread::sleep(Duration::from_millis(5));
                            };
                            assert_eq!(waiting.digits, digits);
                            assert!(session_client
                                .lock()
                                .unwrap()
                                .answer(waiting.id, owner_accepts));
                            true
                        },
                    )
                });

                let handler_store = Arc::new(MemoryStore::new());
                let mut handler = RealPairHandler {
                    wire: pair_wire.clone(),
                    session: Arc::clone(&session),
                    hub_dir: hub_dir.path().to_path_buf(),
                    store: Arc::clone(&handler_store),
                };
                let res = serve_request_hooked(
                    &mut server,
                    &route_wire,
                    &HubPeers {
                        store: &*handler_store,
                        ..hub_dir.peers()
                    },
                    REQUEST_TIMEOUT,
                    &mut handler,
                    None,
                    Some(&hook),
                );
                let device_res = device.join().unwrap();
                if owner_accepts {
                    device_res.unwrap();
                } else {
                    assert_eq!(
                        device_res.unwrap_err(),
                        Error::Pairing(PairFailure::Mismatch)
                    );
                }
                res
            });

            let digits = observed_digits.lock().unwrap().clone().unwrap();
            let records = seen.lock().unwrap();
            assert_eq!(records.len(), 1);
            let record = &records[0];
            assert_eq!(record.op, Some("pair"));
            assert!(record.bytes_sent > 0);
            let text = record.to_string();
            assert!(
                !text.contains(&digits),
                "request record must never carry pairing digits {digits}: {text}"
            );

            if owner_accepts {
                server_result.unwrap();
                assert_eq!(record.device.as_deref(), Some("phone"));
                assert_eq!(record.result, Ok(()));
                assert!(text.ends_with(": ok"), "{text}");
            } else {
                assert_eq!(
                    server_result.unwrap_err(),
                    Error::Pairing(PairFailure::Mismatch)
                );
                assert_eq!(record.device.as_deref(), Some(UNPAIRED_DEVICE));
                assert!(
                    text.contains(
                        "failed (hub: the codes did not match, or pairing was turned down)"
                    ),
                    "{text}"
                );
            }
        }
    }
}
