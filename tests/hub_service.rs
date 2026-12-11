// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT), crates/core/src/hub/service.rs
// (request routing header, paired-device enforcement, unpaired logging, and request/transfer
// timeouts; see NOTICE). Drives `hub::service` directly with stub `RequestHandler`
// implementations over `MemoryHubStream` and loopback `TcpHubStream`.
#![cfg(feature = "hub")]

use save_relay::creds::MemoryStore;
use save_relay::gamefiles::HostOs;
use save_relay::hub::{
    connect, read_route, remember_peer, serve_request, serve_request_reported, write_route,
    HubPeers, MemoryHubStream, Operation, PairFailure, Peer, RequestHandler, RequestReport,
    RouteWire, Stream, TcpHubStream, IO_TIMEOUT, MAX_DEVICE_NAME_LEN, REQUEST_TIMEOUT,
    UNPAIRED_DEVICE,
};
use save_relay::{Error, Result};
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The app id the hub files its pairing keys under.
const APP: &str = "example-game";

/// A hub folder and the credential store that goes with it.
struct HubDir(PathBuf, Arc<MemoryStore>);

impl HubDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hub-service-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path, Arc::new(MemoryStore::new()))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn peers(&self) -> HubPeers<'_> {
        HubPeers {
            hub_dir: &self.0,
            store: &*self.1,
            app: APP,
        }
    }
}

impl Drop for HubDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wire() -> RouteWire {
    RouteWire::for_app("example-game")
}

/// ACNH-Universal's own route magic, as ACNH passes it: verifies exact wire compatibility.
fn acnh_wire() -> RouteWire {
    RouteWire::new(*b"ACNHREQ1")
}

fn key(seed: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = seed.wrapping_add((i as u8).wrapping_mul(5));
    }
    out
}

fn peer(device: &str, seed: u8) -> Peer {
    Peer::new(device, &key(seed))
}

/// Record `peer` in `hub_dir`, its key in `store`.
fn remember(hub_dir: &Path, store: &MemoryStore, peer: Peer) -> Result<()> {
    remember_peer(hub_dir, store, APP, &peer.device, &*peer.key()?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedCall {
    op: Operation,
    device: String,
    target: HostOs,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

type HandlerHook = Box<dyn FnMut(&mut dyn Stream, &str, HostOs) -> Result<()>>;

#[derive(Default)]
struct StubHandler {
    calls: Vec<RecordedCall>,
    on_pair: Option<HandlerHook>,
    on_files: Option<HandlerHook>,
}

impl StubHandler {
    fn new() -> Self {
        Self::default()
    }

    fn with_pair(
        mut self,
        hook: impl FnMut(&mut dyn Stream, &str, HostOs) -> Result<()> + 'static,
    ) -> Self {
        self.on_pair = Some(Box::new(hook));
        self
    }

    fn with_files(
        mut self,
        hook: impl FnMut(&mut dyn Stream, &str, HostOs) -> Result<()> + 'static,
    ) -> Self {
        self.on_files = Some(Box::new(hook));
        self
    }
}

impl RequestHandler for StubHandler {
    fn pair(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
        self.calls.push(RecordedCall {
            op: Operation::Pair,
            device: device.to_owned(),
            target,
            read_timeout: stream.read_timeout()?,
            write_timeout: stream.write_timeout()?,
        });
        if let Some(hook) = self.on_pair.as_mut() {
            hook(stream, device, target)
        } else {
            Ok(())
        }
    }

    fn files(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
        self.calls.push(RecordedCall {
            op: Operation::Files,
            device: device.to_owned(),
            target,
            read_timeout: stream.read_timeout()?,
            write_timeout: stream.write_timeout()?,
        });
        if let Some(hook) = self.on_files.as_mut() {
            hook(stream, device, target)
        } else {
            Ok(())
        }
    }
}

/// Wraps a real `TcpHubStream` and records the OS socket's `read_timeout` and `write_timeout` on
/// the very first `read` call (when reading the routing header, before dispatch).
struct ObserveFirstRead {
    inner: TcpHubStream,
    before_header_read_timeout: Option<Option<Duration>>,
    before_header_write_timeout: Option<Option<Duration>>,
}

impl ObserveFirstRead {
    fn new(inner: TcpHubStream) -> Self {
        Self {
            inner,
            before_header_read_timeout: None,
            before_header_write_timeout: None,
        }
    }
}

impl Read for ObserveFirstRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.before_header_read_timeout.is_none() {
            self.before_header_read_timeout = Some(self.inner.read_timeout()?);
            self.before_header_write_timeout = Some(self.inner.write_timeout()?);
        }
        self.inner.read(buf)
    }
}

impl Write for ObserveFirstRead {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Stream for ObserveFirstRead {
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

#[test]
fn header_routes_to_right_handler_with_device_name_and_target_for_both_operations() {
    let dir = HubDir::new();
    remember(dir.path(), &dir.1, peer("paired-phone", 1)).unwrap();
    let w = wire();

    // 1. Files routes to `files` handler for a paired device across all five targets.
    for target in [
        HostOs::Linux,
        HostOs::Windows,
        HostOs::Macos,
        HostOs::Ios,
        HostOs::Android,
    ] {
        let (mut server, mut client) = MemoryHubStream::pair();
        write_route(&mut client, &w, Operation::Files, "paired-phone", target).unwrap();
        drop(client);

        let mut handler = StubHandler::new();
        let (report, res) =
            serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
        res.unwrap();
        assert_eq!(
            report,
            Some(RequestReport {
                operation: Operation::Files,
                device: "paired-phone".into(),
            })
        );
        assert_eq!(handler.calls.len(), 1);
        assert_eq!(handler.calls[0].op, Operation::Files);
        assert_eq!(handler.calls[0].device, "paired-phone");
        assert_eq!(handler.calls[0].target, target);
        assert_eq!(handler.calls[0].read_timeout, Some(IO_TIMEOUT));
        assert_eq!(handler.calls[0].write_timeout, Some(IO_TIMEOUT));
    }

    // 2. Pair routes to `pair` handler even for an unpaired device; if the handler records the
    //    peer, the returned report names the newly paired device.
    let hub_path = dir.path().to_path_buf();
    let hub_store = Arc::clone(&dir.1);
    let (mut server, mut client) = MemoryHubStream::pair();
    write_route(&mut client, &w, Operation::Pair, "new-tablet", HostOs::Ios).unwrap();
    drop(client);
    let mut handler = StubHandler::new().with_pair(move |_stream, device, _target| {
        remember(&hub_path, &hub_store, peer(device, 2))
    });
    let (report, res) =
        serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
    res.unwrap();
    assert_eq!(
        report,
        Some(RequestReport {
            operation: Operation::Pair,
            device: "new-tablet".into(),
        })
    );
    assert_eq!(handler.calls.len(), 1);
    assert_eq!(handler.calls[0].op, Operation::Pair);
    assert_eq!(handler.calls[0].device, "new-tablet");
    assert_eq!(handler.calls[0].target, HostOs::Ios);
    assert_eq!(handler.calls[0].read_timeout, Some(REQUEST_TIMEOUT));
    assert_eq!(handler.calls[0].write_timeout, Some(REQUEST_TIMEOUT));

    // 3. `serve_request` wrapper routes cleanly too.
    let (mut server, mut client) = MemoryHubStream::pair();
    write_route(
        &mut client,
        &w,
        Operation::Files,
        "new-tablet",
        HostOs::Android,
    )
    .unwrap();
    drop(client);
    let mut handler = StubHandler::new();
    serve_request(&mut server, &w, &dir.peers(), &mut handler).unwrap();
    assert_eq!(handler.calls.len(), 1);
    assert_eq!(handler.calls[0].op, Operation::Files);
    assert_eq!(handler.calls[0].device, "new-tablet");
    assert_eq!(handler.calls[0].target, HostOs::Android);
}

#[test]
fn unknown_operation_and_bad_magic_are_refused_without_calling_any_handler() {
    let dir = HubDir::new();
    remember(dir.path(), &dir.1, peer("phone", 3)).unwrap();
    let w = wire();

    // Unknown operations, explicitly including 2 (Bundle) and 4 (Report).
    for op_byte in [0u8, 2, 4, 5, 255] {
        let (mut server, mut client) = MemoryHubStream::pair();
        let mut raw = Vec::new();
        raw.extend_from_slice(w.magic());
        raw.extend_from_slice(&[op_byte, 4, 5]);
        raw.extend_from_slice(b"phone");
        client.write_all(&raw).unwrap();
        drop(client);

        let mut handler = StubHandler::new();
        let (report, res) =
            serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
        assert_eq!(report, None, "op byte {op_byte}");
        assert_eq!(
            res.unwrap_err(),
            Error::Hub("unsupported hub request".into()),
            "op byte {op_byte}"
        );
        assert!(handler.calls.is_empty(), "op byte {op_byte}");
    }

    // Bad magics (flipped byte, zeroed, another protocol).
    let mut flipped_first = *w.magic();
    flipped_first[0] ^= 0xff;
    let mut flipped_last = *w.magic();
    flipped_last[7] ^= 0x01;
    for bad_magic in [[0u8; 8], *b"WRONGMAG", flipped_first, flipped_last] {
        let (mut server, mut client) = MemoryHubStream::pair();
        let mut raw = Vec::new();
        raw.extend_from_slice(&bad_magic);
        raw.extend_from_slice(&[Operation::Files.wire_byte(), 4, 5]);
        raw.extend_from_slice(b"phone");
        client.write_all(&raw).unwrap();
        drop(client);

        let mut handler = StubHandler::new();
        let (report, res) =
            serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
        assert_eq!(report, None);
        let err = res.unwrap_err();
        assert_eq!(err, Error::Hub("unsupported hub request".into()));
        assert!(!err.to_string().contains("WRONGMAG"));
        assert!(handler.calls.is_empty());
    }
}

#[test]
fn bad_device_name_is_refused_without_calling_any_handler() {
    let dir = HubDir::new();
    let w = wire();

    let send_raw_name = |name_len_byte: u8, name_bytes: &[u8]| {
        let (mut server, mut client) = MemoryHubStream::pair();
        let mut raw = Vec::new();
        raw.extend_from_slice(w.magic());
        raw.extend_from_slice(&[Operation::Pair.wire_byte(), 0, name_len_byte]);
        raw.extend_from_slice(name_bytes);
        client.write_all(&raw).unwrap();
        drop(client);

        let mut handler = StubHandler::new();
        let (report, res) =
            serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
        assert_eq!(report, None);
        let err = res.unwrap_err();
        assert_eq!(err, Error::Hub("invalid device name".into()));
        assert!(handler.calls.is_empty());
    };

    // Empty name.
    send_raw_name(0, b"");
    // Too long (129 bytes and 255 bytes).
    send_raw_name((MAX_DEVICE_NAME_LEN + 1) as u8, &[b'a'; 129]);
    send_raw_name(255, &[b'a'; 255]);
    // Control characters.
    for bad in [
        &b"dev\0ice"[..],
        b"dev\nice",
        b"dev\rice",
        b"dev\tice",
        b"dev\x1fice",
        b"dev\x7fice",
        "dev\u{0085}ice".as_bytes(),
    ] {
        send_raw_name(bad.len() as u8, bad);
    }
    // Invalid UTF-8.
    for invalid_utf8 in [
        &[0xffu8, 0xfe, 0x80][..],
        &[0xe2, 0x82][..],
        &[b'o', b'k', 0xc3, 0x28][..],
    ] {
        send_raw_name(invalid_utf8.len() as u8, invalid_utf8);
    }

    // `write_route` also refuses bad names before writing any bytes.
    for bad in [
        "".to_string(),
        "a".repeat(MAX_DEVICE_NAME_LEN + 1),
        "bad\nname".to_string(),
        "bad\0name".to_string(),
    ] {
        let (mut writer, mut reader) = MemoryHubStream::pair();
        assert_eq!(
            write_route(&mut writer, &w, Operation::Pair, &bad, HostOs::Linux).unwrap_err(),
            Error::Hub("invalid device name".into())
        );
        drop(writer);
        let mut written = Vec::new();
        reader.read_to_end(&mut written).unwrap();
        assert!(written.is_empty());
    }
}

#[test]
fn paired_device_asking_under_another_name_is_refused_for_files() {
    let dir = HubDir::new();
    remember(dir.path(), &dir.1, peer("device-a", 10)).unwrap();
    remember(dir.path(), &dir.1, peer("device-b", 11)).unwrap();
    let w = wire();

    // Asking under a name that is not in peers.json is refused even though other devices are paired.
    let (mut server, mut client) = MemoryHubStream::pair();
    write_route(&mut client, &w, Operation::Files, "device-c", HostOs::Linux).unwrap();

    let mut handler = StubHandler::new().with_files(|stream, _, _| {
        stream.write_all(b"should never be sent")?;
        Ok(())
    });
    let (report, res) =
        serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
    drop(server);

    assert_eq!(
        report,
        Some(RequestReport {
            operation: Operation::Files,
            device: UNPAIRED_DEVICE.into(),
        })
    );
    assert_eq!(
        res.unwrap_err(),
        Error::Hub("this device is not paired".into())
    );
    assert!(handler.calls.is_empty());

    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    assert!(reply.is_empty(), "refused caller must receive nothing");

    // Asking under its own paired name succeeds.
    let (mut server, mut client) = MemoryHubStream::pair();
    write_route(&mut client, &w, Operation::Files, "device-a", HostOs::Linux).unwrap();
    let mut handler = StubHandler::new().with_files(|stream, _, _| {
        stream.write_all(b"ok")?;
        stream.flush()?;
        Ok(())
    });
    let (report, res) =
        serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
    drop(server);
    res.unwrap();
    assert_eq!(
        report,
        Some(RequestReport {
            operation: Operation::Files,
            device: "device-a".into(),
        })
    );
    assert_eq!(handler.calls.len(), 1);
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"ok");
}

#[test]
fn unpaired_name_is_reported_as_unpaired_and_gets_nothing_for_files() {
    let empty_dir = HubDir::new();
    let populated_dir = HubDir::new();
    remember(
        populated_dir.path(),
        &populated_dir.1,
        peer("real-owner", 20),
    )
    .unwrap();
    let w = wire();

    for dir in [&empty_dir, &populated_dir] {
        // Files: refused, no handler called, zero bytes sent, reported as "unpaired".
        let (mut server, mut client) = MemoryHubStream::pair();
        write_route(
            &mut client,
            &w,
            Operation::Files,
            "spoofed-stranger",
            HostOs::Android,
        )
        .unwrap();

        let mut handler = StubHandler::new().with_files(|stream, _, _| {
            stream.write_all(b"secret")?;
            Ok(())
        });
        let (report, res) =
            serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
        drop(server);

        assert_eq!(
            report,
            Some(RequestReport {
                operation: Operation::Files,
                device: "unpaired".into(),
            })
        );
        assert_eq!(
            res.unwrap_err(),
            Error::Hub("this device is not paired".into())
        );
        assert!(handler.calls.is_empty());

        let mut received = Vec::new();
        client.read_to_end(&mut received).unwrap();
        assert!(received.is_empty());

        // Pair: handler IS called so an unpaired device can pair, and if pairing does not add
        // the device to peers.json, the report still says "unpaired".
        let (mut server, mut client) = MemoryHubStream::pair();
        write_route(
            &mut client,
            &w,
            Operation::Pair,
            "spoofed-stranger",
            HostOs::Android,
        )
        .unwrap();
        drop(client);

        let mut handler = StubHandler::new();
        let (report, res) =
            serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
        res.unwrap();
        assert_eq!(
            report,
            Some(RequestReport {
                operation: Operation::Pair,
                device: "unpaired".into(),
            })
        );
        assert_eq!(handler.calls.len(), 1);
        assert_eq!(handler.calls[0].op, Operation::Pair);
        assert_eq!(handler.calls[0].device, "spoofed-stranger");
    }
}

#[test]
fn loopback_tcp_silent_client_is_dropped_after_shortened_request_timeout() {
    let dir = HubDir::new();
    let w = wire();
    let short_timeout = Duration::from_millis(100);

    // 1. Client connects and sends nothing at all.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _silent_client = TcpHubStream::connect(addr).unwrap();
    let (accepted, _) = listener.accept().unwrap();
    let mut server = TcpHubStream::from_stream(accepted).unwrap();

    let mut handler = StubHandler::new();
    let started = Instant::now();
    let (report, res) =
        serve_request_reported(&mut server, &w, &dir.peers(), short_timeout, &mut handler);
    let elapsed = started.elapsed();

    assert_eq!(report, None);
    let err = res.unwrap_err();
    assert!(matches!(err, Error::Hub(_)), "{err:?}");
    assert_eq!(err.code(), "hub");
    assert!(handler.calls.is_empty());
    assert!(
        elapsed < Duration::from_secs(5),
        "silent client should drop near {short_timeout:?}, took {elapsed:?}"
    );

    // 2. Client sends only a partial prefix and stalls.
    let mut partial_client = TcpHubStream::connect(addr).unwrap();
    partial_client.write_all(&w.magic()[..4]).unwrap();
    partial_client.flush().unwrap();
    let (accepted, _) = listener.accept().unwrap();
    let mut server = TcpHubStream::from_stream(accepted).unwrap();

    let mut handler = StubHandler::new();
    let started = Instant::now();
    let (report, res) =
        serve_request_reported(&mut server, &w, &dir.peers(), short_timeout, &mut handler);
    let elapsed = started.elapsed();

    assert_eq!(report, None);
    assert!(matches!(res, Err(Error::Hub(_))), "{res:?}");
    assert!(handler.calls.is_empty());
    assert!(
        elapsed < Duration::from_secs(5),
        "partial silent client should drop near {short_timeout:?}, took {elapsed:?}"
    );
}

#[test]
fn loopback_tcp_read_timeout_is_request_timeout_before_header_and_io_timeout_after_for_files() {
    let dir = HubDir::new();
    remember(dir.path(), &dir.1, peer("deck", 30)).unwrap();
    let w = wire();
    // Whole seconds avoid OS SO_RCVTIMEO jiffy rounding across Linux, macOS and Windows.
    let request_timeout = Duration::from_secs(2);
    assert_ne!(request_timeout, REQUEST_TIMEOUT);
    assert_ne!(request_timeout, IO_TIMEOUT);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // 1. Files transfer over loopback TCP: observe the real socket's timeout both right before
    //    reading the header and inside the stub files handler after routing.
    let (before_read, before_write, report, calls, reply) = thread::scope(|scope| {
        let client = scope.spawn(move || {
            let mut stream = connect(addr, &w, Operation::Files, "deck", HostOs::Linux).unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).unwrap();
            buf
        });

        let (accepted, _) = listener.accept().unwrap();
        let mut observed = ObserveFirstRead::new(TcpHubStream::from_stream(accepted).unwrap());
        let mut handler = StubHandler::new().with_files(|stream, _, _| {
            stream.write_all(b"pong")?;
            stream.flush()?;
            Ok(())
        });
        let (report, res) = serve_request_reported(
            &mut observed,
            &w,
            &dir.peers(),
            request_timeout,
            &mut handler,
        );
        res.unwrap();
        let reply = client.join().unwrap();
        (
            observed.before_header_read_timeout,
            observed.before_header_write_timeout,
            report,
            handler.calls,
            reply,
        )
    });

    assert_eq!(before_read, Some(Some(request_timeout)));
    assert_eq!(before_write, Some(Some(request_timeout)));
    assert_eq!(
        report,
        Some(RequestReport {
            operation: Operation::Files,
            device: "deck".into(),
        })
    );
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].op, Operation::Files);
    assert_eq!(calls[0].device, "deck");
    assert_eq!(calls[0].target, HostOs::Linux);
    assert_eq!(calls[0].read_timeout, Some(IO_TIMEOUT));
    assert_eq!(calls[0].write_timeout, Some(IO_TIMEOUT));
    assert_eq!(&reply, b"pong");

    // 2. Direct `TcpHubStream` without any wrapper: Pair keeps `request_timeout` inside the stub
    //    pair handler, while Files switches to `IO_TIMEOUT` inside the stub files handler.
    let pair_calls = thread::scope(|scope| {
        let client = scope.spawn(move || {
            let _stream = connect(addr, &w, Operation::Pair, "deck", HostOs::Macos).unwrap();
        });
        let (accepted, _) = listener.accept().unwrap();
        let mut server = TcpHubStream::from_stream(accepted).unwrap();
        let mut handler = StubHandler::new();
        let (report, res) =
            serve_request_reported(&mut server, &w, &dir.peers(), request_timeout, &mut handler);
        res.unwrap();
        assert_eq!(
            report,
            Some(RequestReport {
                operation: Operation::Pair,
                device: "deck".into(),
            })
        );
        client.join().unwrap();
        handler.calls
    });
    assert_eq!(pair_calls.len(), 1);
    assert_eq!(pair_calls[0].op, Operation::Pair);
    assert_eq!(pair_calls[0].read_timeout, Some(request_timeout));
    assert_eq!(pair_calls[0].write_timeout, Some(request_timeout));

    let files_calls = thread::scope(|scope| {
        let client = scope.spawn(move || {
            let _stream = connect(addr, &w, Operation::Files, "deck", HostOs::Windows).unwrap();
        });
        let (accepted, _) = listener.accept().unwrap();
        let mut server = TcpHubStream::from_stream(accepted).unwrap();
        let mut handler = StubHandler::new();
        let (report, res) =
            serve_request_reported(&mut server, &w, &dir.peers(), request_timeout, &mut handler);
        res.unwrap();
        assert_eq!(
            report,
            Some(RequestReport {
                operation: Operation::Files,
                device: "deck".into(),
            })
        );
        client.join().unwrap();
        handler.calls
    });
    assert_eq!(files_calls.len(), 1);
    assert_eq!(files_calls[0].op, Operation::Files);
    assert_eq!(files_calls[0].read_timeout, Some(IO_TIMEOUT));
    assert_eq!(files_calls[0].write_timeout, Some(IO_TIMEOUT));
}

#[test]
fn acnh_magic_wire_writes_exact_header_bytes_and_two_apps_do_not_route_each_other() {
    let acnh = acnh_wire();
    let dir = HubDir::new();
    remember(dir.path(), &dir.1, peer("island-phone", 40)).unwrap();

    // 1. Exact ACNH header bytes for every operation and target.
    for (op, op_byte) in [(Operation::Pair, 1u8), (Operation::Files, 3)] {
        for (target, target_byte) in [
            (HostOs::Linux, 0u8),
            (HostOs::Windows, 1),
            (HostOs::Macos, 2),
            (HostOs::Ios, 3),
            (HostOs::Android, 4),
        ] {
            let (mut client, mut raw_server) = MemoryHubStream::pair();
            write_route(&mut client, &acnh, op, "island-phone", target).unwrap();
            drop(client);

            let mut wire_bytes = Vec::new();
            raw_server.read_to_end(&mut wire_bytes).unwrap();
            let mut expected = Vec::new();
            expected.extend_from_slice(b"ACNHREQ1");
            expected.push(op_byte);
            expected.push(target_byte);
            expected.push(b"island-phone".len() as u8);
            expected.extend_from_slice(b"island-phone");
            assert_eq!(wire_bytes, expected);

            // Server with ACNH wire accepts those exact bytes and routes them.
            let (mut feed, mut server) = MemoryHubStream::pair();
            feed.write_all(&expected).unwrap();
            drop(feed);
            assert_eq!(
                read_route(&mut server, &acnh).unwrap(),
                (op, "island-phone".into(), target)
            );
        }
    }

    // 2. Two apps under save-relay (and ACNH vs a save-relay app) never route each other.
    let app_a = RouteWire::for_app("app-a");
    let app_b = RouteWire::for_app("app-b");
    for (client_wire, server_wire) in [
        (&app_a, &app_b),
        (&app_b, &app_a),
        (&acnh, &app_a),
        (&app_a, &acnh),
    ] {
        let (mut server, mut client) = MemoryHubStream::pair();
        write_route(
            &mut client,
            client_wire,
            Operation::Files,
            "island-phone",
            HostOs::Android,
        )
        .unwrap();
        drop(client);

        let mut handler = StubHandler::new();
        let (report, res) = serve_request_reported(
            &mut server,
            server_wire,
            &dir.peers(),
            REQUEST_TIMEOUT,
            &mut handler,
        );
        assert_eq!(report, None);
        assert_eq!(
            res.unwrap_err(),
            Error::Hub("unsupported hub request".into())
        );
        assert!(handler.calls.is_empty());
    }
}

#[test]
fn handler_io_error_is_sanitized_while_pairing_failure_is_preserved() {
    let dir = HubDir::new();
    remember(dir.path(), &dir.1, peer("phone", 50)).unwrap();
    let w = wire();

    // An I/O error with a filesystem path from a files handler is stripped to a plain Error::Hub.
    let (mut server, mut client) = MemoryHubStream::pair();
    write_route(&mut client, &w, Operation::Files, "phone", HostOs::Linux).unwrap();
    drop(client);
    let mut handler = StubHandler::new().with_files(|_, _, _| {
        Err(Error::Io(
            "/secret/build/root/peers.json: permission denied".into(),
        ))
    });
    let (report, res) =
        serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
    assert_eq!(
        report,
        Some(RequestReport {
            operation: Operation::Files,
            device: "phone".into(),
        })
    );
    let err = res.unwrap_err();
    assert!(matches!(err, Error::Hub(_)), "{err:?}");
    assert!(!err.to_string().contains("/secret"));
    assert!(!err.to_string().contains("peers.json"));

    // A typed pairing failure from a pair handler passes through unchanged.
    let (mut server, mut client) = MemoryHubStream::pair();
    write_route(&mut client, &w, Operation::Pair, "stranger", HostOs::Ios).unwrap();
    drop(client);
    let mut handler =
        StubHandler::new().with_pair(|_, _, _| Err(Error::Pairing(PairFailure::Closed)));
    let (report, res) =
        serve_request_reported(&mut server, &w, &dir.peers(), REQUEST_TIMEOUT, &mut handler);
    assert_eq!(
        report,
        Some(RequestReport {
            operation: Operation::Pair,
            device: "unpaired".into(),
        })
    );
    assert_eq!(res.unwrap_err(), Error::Pairing(PairFailure::Closed));
}

#[test]
fn write_route_refuses_threeds_before_writing_any_wire_bytes() {
    let w = wire();
    let (mut server, mut client) = MemoryHubStream::pair();
    let err = write_route(
        &mut client,
        &w,
        Operation::Files,
        "console",
        HostOs::Threeds,
    )
    .expect_err("3DS is never sent on the hub wire in 1.0");
    assert!(matches!(err, Error::Hub(_)), "{err:?}");
    drop(client);
    let mut buf = [0u8; 8];
    assert_eq!(std::io::Read::read(&mut server, &mut buf).unwrap(), 0);
}
