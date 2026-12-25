// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT), crates/core/src/hub/service.rs
// (request routing header, paired-device enforcement, unpaired logging, request/transfer
// timeouts, and routed client pairing `pair_context` / `DevicePairing` / `pair_hub` / `serve_pair`;
// see NOTICE). Drives `hub::service` directly with stub `RequestHandler`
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

type PairHandlerHook = Box<dyn FnMut(&mut dyn Stream, &str, HostOs) -> Result<()>>;
type FilesHandlerHook = Box<dyn FnMut(&mut dyn Stream, &Peer, HostOs) -> Result<()>>;

#[derive(Default)]
struct StubHandler {
    calls: Vec<RecordedCall>,
    on_pair: Option<PairHandlerHook>,
    on_files: Option<FilesHandlerHook>,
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
        hook: impl FnMut(&mut dyn Stream, &Peer, HostOs) -> Result<()> + 'static,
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

    fn files(&mut self, stream: &mut dyn Stream, peer: &Peer, target: HostOs) -> Result<()> {
        self.calls.push(RecordedCall {
            op: Operation::Files,
            device: peer.device.clone(),
            target,
            read_timeout: stream.read_timeout()?,
            write_timeout: stream.write_timeout()?,
        });
        if let Some(hook) = self.on_files.as_mut() {
            hook(stream, peer, target)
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
        // The claimed name proves nothing yet: the long timeout waits for the handshake.
        assert_eq!(handler.calls[0].read_timeout, Some(REQUEST_TIMEOUT));
        assert_eq!(handler.calls[0].write_timeout, Some(REQUEST_TIMEOUT));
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

    // Unknown operations, explicitly including 2 (Bundle).
    for op_byte in [0u8, 2, 6, 255] {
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
fn loopback_tcp_read_timeout_is_request_timeout_before_and_after_the_header_until_a_handshake() {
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

    // The header has one deadline (#867), so its first read gets the time left: just under
    // `request_timeout`. macOS reports that exactly; Linux and Windows round it back up.
    let before_read = before_read
        .flatten()
        .expect("the header read has a timeout");
    assert!(
        before_read <= request_timeout && before_read > request_timeout - Duration::from_secs(1),
        "header read timeout {before_read:?}, expected just under {request_timeout:?}"
    );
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
    assert_eq!(calls[0].read_timeout, Some(request_timeout));
    assert_eq!(calls[0].write_timeout, Some(request_timeout));
    assert_eq!(&reply, b"pong");

    // 2. Direct `TcpHubStream` without any wrapper: Pair keeps `request_timeout` inside the stub
    //    pair handler and inside the stub files handler, which authenticates nothing.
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
    assert_eq!(files_calls[0].read_timeout, Some(request_timeout));
    assert_eq!(files_calls[0].write_timeout, Some(request_timeout));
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

mod pair_client {
    // SPDX-License-Identifier: MIT
    // Adapted from iannitram/ACNH-Universal at d088071a (MIT), crates/core/src/hub/service.rs lines
    // 88-195 and 522-558 (see NOTICE): routed client pairing (`pair_context`, `DevicePairing`,
    // `pair_hub`, `serve_pair`), remembering `hub.json` only on mutual acceptance, and refusing a
    // changed device name or target in the routing header without recording a peer on either side.

    use save_relay::creds::{hub_account, CredentialStore, FileStore, MemoryStore};
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::{
        pair_context, pair_hub, pairing_key, peers_path, read_peers, read_route, serve_pair,
        serve_request, write_route, DevicePairing, HubPeers, Operation, PairFailure, PairWire,
        PairingSession, RequestHandler, RouteWire, Stream, TcpHubStream, HUB_FILE,
    };
    use save_relay::{Error, Result};
    use std::fs;
    use std::io;
    use std::net::{Shutdown, SocketAddr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    const APP: &str = "demo-game";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "save-relay-hub-pair-client-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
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

    struct RoutedPairHandler<'a> {
        pair_wire: PairWire,
        session: Option<&'a Mutex<PairingSession>>,
        peers: HubPeers<'a>,
    }

    impl RequestHandler for RoutedPairHandler<'_> {
        fn pair(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
            serve_pair(
                stream,
                &self.pair_wire,
                self.session,
                device,
                target,
                &self.peers,
            )?;
            Ok(())
        }

        fn pair_v3(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
            serve_pair(
                stream,
                &self.pair_wire.v3().unwrap(),
                self.session,
                device,
                target,
                &self.peers,
            )?;
            Ok(())
        }

        fn files(
            &mut self,
            _stream: &mut dyn Stream,
            _peer: &save_relay::hub::Peer,
            _target: HostOs,
        ) -> Result<()> {
            unreachable!("pairing tests do not serve files")
        }
    }

    fn wait_and_answer(
        session: &Mutex<PairingSession>,
        done: &AtomicBool,
        owner_answer: Option<bool>,
    ) -> Option<String> {
        let started = Instant::now();
        while !done.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(5) {
            let mut guard = session.lock().unwrap();
            if let Some(waiting) = guard.waiting() {
                let digits = waiting.digits;
                if let Some(answer) = owner_answer {
                    assert!(guard.answer(waiting.id, answer));
                }
                return Some(digits);
            }
            drop(guard);
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn assert_nothing_recorded(hub_dir: &Path, store: &dyn CredentialStore, names: &[&str]) {
        assert!(!peers_path(hub_dir).exists());
        assert!(!hub_dir.join(HUB_FILE).exists());
        assert!(read_peers(hub_dir, store, APP).unwrap().is_empty());
        for name in names {
            assert!(store.get(&hub_account(APP, name)).unwrap().is_none());
        }
    }

    #[test]
    fn pair_context_binds_wire_device_and_target_injectively() {
        let wire_a = PairWire::for_app("game-a");
        let wire_b = PairWire::for_app("game-b");

        let base = pair_context(&wire_a, "handheld", HostOs::Linux);
        assert_eq!(base, pair_context(&wire_a, "handheld", HostOs::Linux));
        assert_ne!(base, pair_context(&wire_b, "handheld", HostOs::Linux));
        assert_ne!(base, pair_context(&wire_a, "tablet", HostOs::Linux));
        assert_ne!(base, pair_context(&wire_a, "handheld", HostOs::Android));
        assert_ne!(base, pair_context(&wire_a, "handheld", HostOs::Windows));
        assert_ne!(
            pair_context(&wire_a, "linux/handheld", HostOs::Android),
            pair_context(&wire_a, "handheld", HostOs::Linux)
        );
    }

    #[test]
    fn public_address_and_zero_port_are_refused_before_connecting() {
        let dir = TempDir::new("refused-addrs");
        let device_dir = dir.path().join("device");
        let store = MemoryStore::new();
        let peers = HubPeers {
            hub_dir: &device_dir,
            store: &store,
            app: APP,
        };
        let route_wire = RouteWire::for_app(APP);
        let pair_wire = PairWire::for_app(APP);

        for bad_addr in [
            "8.8.8.8:4123",
            "1.1.1.1:9000",
            "192.0.2.1:9",
            "[2001:4860:4860::8888]:4123",
            "[::ffff:192.168.1.10]:4123",
            "127.0.0.1:0",
            "192.168.1.10:0",
        ] {
            let addr: SocketAddr = bad_addr.parse().unwrap();
            let err =
                DevicePairing::connect(addr, &route_wire, &pair_wire, "handheld", HostOs::Linux)
                    .unwrap_err();
            assert!(matches!(err, Error::Hub(_)), "{bad_addr}: {err:?}");
            assert_eq!(err.code(), "hub");

            let mut asked = false;
            let err = pair_hub(
                addr,
                &route_wire,
                &pair_wire,
                "handheld",
                HostOs::Linux,
                "studio-hub",
                &peers,
                |_| {
                    asked = true;
                    Ok(true)
                },
            )
            .unwrap_err();
            assert!(matches!(err, Error::Hub(_)), "{bad_addr}: {err:?}");
            assert!(
                !asked,
                "confirm must not run for refused address {bad_addr}"
            );
        }
        assert_nothing_recorded(&device_dir, &store, &["studio-hub"]);
    }

    #[test]
    fn device_pairing_and_pair_hub_succeed_over_loopback_and_remember_peer_key_and_hub_json() {
        let dir = TempDir::new("loopback-ok");
        let device_dir = dir.path().join("device");
        let hub_dir = dir.path().join("hub");
        let device_store = FileStore::new(dir.path().join("device-creds.json"));
        let hub_store = FileStore::new(dir.path().join("hub-creds.json"));
        let route_wire = RouteWire::for_app(APP);
        let pair_wire = PairWire::for_app(APP);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let session = Mutex::new(PairingSession::new());
        let done = AtomicBool::new(false);

        let (client_digits, hub_digits) = thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (accepted, _) = listener.accept().unwrap();
                let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                let peers = HubPeers {
                    hub_dir: &hub_dir,
                    store: &hub_store,
                    app: APP,
                };
                let mut handler = RoutedPairHandler {
                    pair_wire: pair_wire.clone(),
                    session: Some(&session),
                    peers,
                };
                serve_request(&mut stream, &route_wire, &peers, &mut handler)
            });
            let owner = scope.spawn(|| wait_and_answer(&session, &done, Some(true)));

            let device_peers = HubPeers {
                hub_dir: &device_dir,
                store: &device_store,
                app: APP,
            };
            let pairing =
                DevicePairing::connect(addr, &route_wire, &pair_wire, "handheld", HostOs::Linux)
                    .unwrap();
            let shown = pairing.digits().to_string();
            assert_eq!(shown.len(), 6);
            assert!(shown.bytes().all(|b| b.is_ascii_digit()));

            // Debug representation must never leak digits.
            let dbg = format!("{pairing:?}");
            assert!(
                !dbg.contains(&shown),
                "DevicePairing Debug leaked digits: {dbg}"
            );

            pairing.finish(true, "studio-hub", &device_peers).unwrap();
            done.store(true, Ordering::SeqCst);
            server.join().unwrap().unwrap();
            let owner_digits = owner.join().unwrap().expect("hub displayed digits");
            (shown, owner_digits)
        });

        assert_eq!(client_digits, hub_digits);
        assert_eq!(
            read_peers(&device_dir, &device_store, APP).unwrap(),
            ["studio-hub"]
        );
        assert_eq!(read_peers(&hub_dir, &hub_store, APP).unwrap(), ["handheld"]);

        let device_key = *pairing_key(&device_dir, &device_store, APP, "studio-hub").unwrap();
        let hub_key = *pairing_key(&hub_dir, &hub_store, APP, "handheld").unwrap();
        assert_eq!(device_key, hub_key);

        let hub_json_text = fs::read_to_string(device_dir.join(HUB_FILE)).unwrap();
        let remembered: serde_json::Value = serde_json::from_str(&hub_json_text).unwrap();
        assert_eq!(remembered["name"], "studio-hub");
        assert_eq!(remembered["address"], addr.to_string());

        // Re-pairing via `pair_hub` against a new address updates both the key and `hub.json`.
        let second_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let second_addr = second_listener.local_addr().unwrap();
        let second_session = Mutex::new(PairingSession::new());
        let second_done = AtomicBool::new(false);

        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (accepted, _) = second_listener.accept().unwrap();
                let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                let peers = HubPeers {
                    hub_dir: &hub_dir,
                    store: &hub_store,
                    app: APP,
                };
                let mut handler = RoutedPairHandler {
                    pair_wire: pair_wire.clone(),
                    session: Some(&second_session),
                    peers,
                };
                serve_request(&mut stream, &route_wire, &peers, &mut handler)
            });
            let owner = scope.spawn(|| wait_and_answer(&second_session, &second_done, Some(true)));

            let device_peers = HubPeers {
                hub_dir: &device_dir,
                store: &device_store,
                app: APP,
            };
            pair_hub(
                second_addr,
                &route_wire,
                &pair_wire,
                "handheld",
                HostOs::Linux,
                "studio-hub",
                &device_peers,
                |digits| {
                    assert_eq!(digits.len(), 6);
                    Ok(true)
                },
            )
            .unwrap();
            second_done.store(true, Ordering::SeqCst);
            server.join().unwrap().unwrap();
            owner.join().unwrap().expect("hub displayed second digits");
        });

        let updated_key = *pairing_key(&device_dir, &device_store, APP, "studio-hub").unwrap();
        assert_ne!(updated_key, device_key);
        assert_eq!(
            updated_key,
            *pairing_key(&hub_dir, &hub_store, APP, "handheld").unwrap()
        );
        let updated_hub_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(device_dir.join(HUB_FILE)).unwrap()).unwrap();
        assert_eq!(updated_hub_json["name"], "studio-hub");
        assert_eq!(updated_hub_json["address"], second_addr.to_string());
    }

    #[test]
    fn refused_or_rejected_or_closed_pairing_writes_neither_peer_nor_hub_json() {
        let route_wire = RouteWire::for_app(APP);
        let pair_wire = PairWire::for_app(APP);

        // 1. Device refuses (`confirm` returns `Ok(false)`).
        {
            let dir = TempDir::new("device-refuses");
            let (device_dir, hub_dir) = (dir.path().join("device"), dir.path().join("hub"));
            let (device_store, hub_store) = (MemoryStore::new(), MemoryStore::new());
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let session = Mutex::new(PairingSession::new());

            thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let (accepted, _) = listener.accept().unwrap();
                    let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                    let peers = HubPeers {
                        hub_dir: &hub_dir,
                        store: &hub_store,
                        app: APP,
                    };
                    let mut handler = RoutedPairHandler {
                        pair_wire: pair_wire.clone(),
                        session: Some(&session),
                        peers,
                    };
                    serve_request(&mut stream, &route_wire, &peers, &mut handler)
                });

                let device_peers = HubPeers {
                    hub_dir: &device_dir,
                    store: &device_store,
                    app: APP,
                };
                let err = pair_hub(
                    addr,
                    &route_wire,
                    &pair_wire,
                    "handheld",
                    HostOs::Linux,
                    "studio-hub",
                    &device_peers,
                    |_| Ok(false),
                )
                .unwrap_err();
                assert_eq!(err, Error::Pairing(PairFailure::Cancelled));
                assert_eq!(
                    server.join().unwrap().unwrap_err(),
                    Error::Pairing(PairFailure::Mismatch)
                );
            });

            assert_nothing_recorded(&device_dir, &device_store, &["studio-hub"]);
            assert_nothing_recorded(&hub_dir, &hub_store, &["handheld"]);
        }

        // 2. Confirm callback errors (`Err(Error::Io(...))`): refusal is still sent to the hub.
        {
            let dir = TempDir::new("confirm-error");
            let (device_dir, hub_dir) = (dir.path().join("device"), dir.path().join("hub"));
            let (device_store, hub_store) = (MemoryStore::new(), MemoryStore::new());
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let session = Mutex::new(PairingSession::new());

            thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let (accepted, _) = listener.accept().unwrap();
                    let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                    let peers = HubPeers {
                        hub_dir: &hub_dir,
                        store: &hub_store,
                        app: APP,
                    };
                    let mut handler = RoutedPairHandler {
                        pair_wire: pair_wire.clone(),
                        session: Some(&session),
                        peers,
                    };
                    serve_request(&mut stream, &route_wire, &peers, &mut handler)
                });

                let device_peers = HubPeers {
                    hub_dir: &device_dir,
                    store: &device_store,
                    app: APP,
                };
                let err = pair_hub(
                    addr,
                    &route_wire,
                    &pair_wire,
                    "handheld",
                    HostOs::Linux,
                    "studio-hub",
                    &device_peers,
                    |_| Err(Error::Io("stdin failed".into())),
                )
                .unwrap_err();
                assert_eq!(err, Error::Io("stdin failed".into()));
                assert_eq!(
                    server.join().unwrap().unwrap_err(),
                    Error::Pairing(PairFailure::Mismatch)
                );
            });

            assert_nothing_recorded(&device_dir, &device_store, &["studio-hub"]);
            assert_nothing_recorded(&hub_dir, &hub_store, &["handheld"]);
        }

        // 3. Hub owner rejects (`answer(..., false)`).
        {
            let dir = TempDir::new("owner-rejects");
            let (device_dir, hub_dir) = (dir.path().join("device"), dir.path().join("hub"));
            let (device_store, hub_store) = (MemoryStore::new(), MemoryStore::new());
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let session = Mutex::new(PairingSession::new());
            let done = AtomicBool::new(false);

            thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let (accepted, _) = listener.accept().unwrap();
                    let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                    let peers = HubPeers {
                        hub_dir: &hub_dir,
                        store: &hub_store,
                        app: APP,
                    };
                    let mut handler = RoutedPairHandler {
                        pair_wire: pair_wire.clone(),
                        session: Some(&session),
                        peers,
                    };
                    serve_request(&mut stream, &route_wire, &peers, &mut handler)
                });
                let owner = scope.spawn(|| wait_and_answer(&session, &done, Some(false)));

                let device_peers = HubPeers {
                    hub_dir: &device_dir,
                    store: &device_store,
                    app: APP,
                };
                let err = pair_hub(
                    addr,
                    &route_wire,
                    &pair_wire,
                    "handheld",
                    HostOs::Linux,
                    "studio-hub",
                    &device_peers,
                    |_| Ok(true),
                )
                .unwrap_err();
                done.store(true, Ordering::SeqCst);
                assert_eq!(err, Error::Pairing(PairFailure::Mismatch));
                assert_eq!(
                    server.join().unwrap().unwrap_err(),
                    Error::Pairing(PairFailure::Mismatch)
                );
                owner.join().unwrap().expect("hub displayed digits");
            });

            assert_nothing_recorded(&device_dir, &device_store, &["studio-hub"]);
            assert_nothing_recorded(&hub_dir, &hub_store, &["handheld"]);
        }

        // 4. Hub pairing window is closed (`None`).
        {
            let dir = TempDir::new("closed-window");
            let (device_dir, hub_dir) = (dir.path().join("device"), dir.path().join("hub"));
            let (device_store, hub_store) = (MemoryStore::new(), MemoryStore::new());
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let (accepted, _) = listener.accept().unwrap();
                    let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                    let peers = HubPeers {
                        hub_dir: &hub_dir,
                        store: &hub_store,
                        app: APP,
                    };
                    let mut handler = RoutedPairHandler {
                        pair_wire: pair_wire.clone(),
                        session: None,
                        peers,
                    };
                    serve_request(&mut stream, &route_wire, &peers, &mut handler)
                });

                let device_peers = HubPeers {
                    hub_dir: &device_dir,
                    store: &device_store,
                    app: APP,
                };
                let err = pair_hub(
                    addr,
                    &route_wire,
                    &pair_wire,
                    "handheld",
                    HostOs::Linux,
                    "studio-hub",
                    &device_peers,
                    |_| panic!("confirm must not run when hub window is closed"),
                )
                .unwrap_err();
                assert_eq!(err, Error::Pairing(PairFailure::Closed));
                assert_eq!(
                    server.join().unwrap().unwrap_err(),
                    Error::Pairing(PairFailure::Closed)
                );
            });

            assert_nothing_recorded(&device_dir, &device_store, &["studio-hub"]);
            assert_nothing_recorded(&hub_dir, &hub_store, &["handheld"]);
        }
    }

    #[test]
    fn changed_device_name_or_target_between_client_and_hub_pairs_nothing_on_either_side() {
        // Ported from ACNH-Universal crates/core/src/hub/service.rs lines 522-558:
        // A man-in-the-middle proxy rewrites the unauthenticated routing header's device name or
        // target OS while forwarding every pairing exchange byte unchanged. Because both sides bind
        // the pairing transcript to `pair_context(wire, device, target)`, their derived six digits
        // differ and their confirmation MACs disagree, so neither side writes a peer record,
        // credential key, or `hub.json`, even when both people press Accept.
        let route_wire = RouteWire::for_app(APP);
        let pair_wire = PairWire::for_app(APP);

        for (client_device, client_target, tampered_device, tampered_target) in [
            ("handheld-a", HostOs::Linux, "handheld-b", HostOs::Linux),
            ("handheld-a", HostOs::Linux, "handheld-a", HostOs::Android),
        ] {
            let dir = TempDir::new("mitm-header");
            let (device_dir, hub_dir) = (dir.path().join("device"), dir.path().join("hub"));
            let (device_store, hub_store) = (MemoryStore::new(), MemoryStore::new());
            let session = Mutex::new(PairingSession::new());
            let done = AtomicBool::new(false);

            let hub_listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let hub_addr = hub_listener.local_addr().unwrap();
            let mitm_listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mitm_addr = mitm_listener.local_addr().unwrap();

            let (client_res, server_res) = thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let (accepted, _) = hub_listener.accept().unwrap();
                    let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                    let peers = HubPeers {
                        hub_dir: &hub_dir,
                        store: &hub_store,
                        app: APP,
                    };
                    let mut handler = RoutedPairHandler {
                        pair_wire: pair_wire.clone(),
                        session: Some(&session),
                        peers,
                    };
                    serve_request(&mut stream, &route_wire, &peers, &mut handler)
                });

                let mitm = scope.spawn(|| {
                    let (client_raw, _) = mitm_listener.accept().unwrap();
                    let mut from_client =
                        TcpHubStream::from_stream(client_raw.try_clone().unwrap()).unwrap();
                    let (op, orig_device, orig_target) =
                        read_route(&mut from_client, &route_wire).unwrap();
                    assert_eq!(op, Operation::PairV3);
                    assert_eq!(orig_device, client_device);
                    assert_eq!(orig_target, client_target);

                    let upstream_raw = std::net::TcpStream::connect(hub_addr).unwrap();
                    let mut to_hub =
                        TcpHubStream::from_stream(upstream_raw.try_clone().unwrap()).unwrap();
                    write_route(
                        &mut to_hub,
                        &route_wire,
                        op,
                        tampered_device,
                        tampered_target,
                    )
                    .unwrap();
                    drop(from_client);
                    drop(to_hub);

                    let mut c_read = client_raw.try_clone().unwrap();
                    let mut u_write = upstream_raw.try_clone().unwrap();
                    let mut u_read = upstream_raw;
                    let mut c_write = client_raw;

                    thread::scope(|forward| {
                        forward.spawn(move || {
                            let _ = io::copy(&mut c_read, &mut u_write);
                            let _ = u_write.shutdown(Shutdown::Write);
                        });
                        forward.spawn(move || {
                            let _ = io::copy(&mut u_read, &mut c_write);
                            let _ = c_write.shutdown(Shutdown::Write);
                        });
                    });
                });

                let device_peers = HubPeers {
                    hub_dir: &device_dir,
                    store: &device_store,
                    app: APP,
                };
                let client_res = pair_hub(
                    mitm_addr,
                    &route_wire,
                    &pair_wire,
                    client_device,
                    client_target,
                    "studio-hub",
                    &device_peers,
                    |client_digits| {
                        assert_eq!(client_digits.len(), 6);
                        let hub_digits = wait_and_answer(&session, &done, Some(true))
                            .expect("hub displayed digits while waiting for client accept");
                        assert_ne!(
                            client_digits, hub_digits,
                            "tampered routing header must change derived digits"
                        );
                        Ok(true)
                    },
                );
                done.store(true, Ordering::SeqCst);
                let server_res = server.join().unwrap();
                mitm.join().unwrap();
                (client_res, server_res)
            });

            assert_eq!(
                client_res.unwrap_err(),
                Error::Pairing(PairFailure::Mismatch)
            );
            assert_eq!(
                server_res.unwrap_err(),
                Error::Pairing(PairFailure::Mismatch)
            );
            assert_nothing_recorded(&device_dir, &device_store, &["studio-hub"]);
            assert_nothing_recorded(&hub_dir, &hub_store, &[client_device, tampered_device]);
        }
    }
}

mod files_serve {
    // SPDX-License-Identifier: MIT
    // Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT),
    // crates/core/tests/hub_prepared.rs: paired serving over MemoryHubStream, refusal reasons,
    // have-list bounds, mid-serve link/size swaps, Windows reparse points, and zero leakage to
    // unpaired or miskeyed callers (#521).

    use save_relay::creds::MemoryStore;
    use save_relay::gamefiles::manifest;
    use save_relay::gamefiles::{HostOs, MANIFEST_MAX_BYTES};
    use save_relay::hub::publish::publish;
    use save_relay::hub::{
        chunk_aad, handshake_peer, refusal_reason, remember_peer, serve_files, serve_files_in,
        serve_request_reported, write_route, FilesWire, HubPeers, MemoryHubStream, Operation, Peer,
        RequestHandler, RequestReport, RouteWire, Stream, CHUNK_SIZE, REQUEST_TIMEOUT,
        SAVE_RELAY_FILES_TAG,
    };
    use save_relay::{Error, Result};
    use std::fs;
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    const APP: &str = "demo-game";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "save-relay-hub-files-serve-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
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

    struct CountingStream<S> {
        inner: S,
        written: usize,
    }

    impl<S> CountingStream<S> {
        fn new(inner: S) -> Self {
            Self { inner, written: 0 }
        }
    }

    impl<S: Read> Read for CountingStream<S> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl<S: Write> Write for CountingStream<S> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = self.inner.write(buf)?;
            self.written += n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl<S: Stream> Stream for CountingStream<S> {}

    fn test_key(seed: u8) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = seed.wrapping_add((i as u8).wrapping_mul(13));
        }
        out
    }

    struct FilesOnlyHandler {
        files_wire: FilesWire,
        builds_root: PathBuf,
        app_id: String,
    }

    impl RequestHandler for FilesOnlyHandler {
        fn pair(&mut self, _stream: &mut dyn Stream, _device: &str, _target: HostOs) -> Result<()> {
            unreachable!("files tests do not pair")
        }

        fn files(&mut self, stream: &mut dyn Stream, peer: &Peer, target: HostOs) -> Result<()> {
            serve_files(
                stream,
                &self.files_wire,
                peer,
                &self.builds_root,
                &self.app_id,
                target,
            )
        }
    }

    fn publish_sample(root: &Path, os: HostOs, files: &[(&str, &[u8])]) -> PathBuf {
        let src = root.join("prepared-src");
        let _ = fs::remove_dir_all(&src);
        fs::create_dir_all(&src).unwrap();
        for (rel, body) in files {
            let dst = src.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(dst, body).unwrap();
        }
        let builds_root = root.join("hub-store");
        let published = publish(&builds_root, APP, os, &src, Some("build-1")).unwrap();
        published.build_dir
    }

    #[test]
    fn scope_521_peer_device_a_claiming_paired_device_b_fails_handshake_before_any_file_data() {
        let temp = TempDir::new("spoof-peer-b");
        let peers_dir = temp.path().join("peers");
        let hub_store = MemoryStore::new();
        let key_a = test_key(0x11);
        let key_b = test_key(0x22);
        remember_peer(&peers_dir, &hub_store, APP, "device-a", &key_a).unwrap();
        remember_peer(&peers_dir, &hub_store, APP, "device-b", &key_b).unwrap();

        let _build_dir = publish_sample(
            temp.path(),
            HostOs::Linux,
            &[("secret/data.pak", b"top-secret-game-payload")],
        );
        let builds_root = temp.path().join("hub-store");
        let route_wire = RouteWire::for_app(APP);
        let files_wire = FilesWire::for_app(APP);

        let (server_raw, mut client) = MemoryHubStream::pair();
        let (server_report, server_res, bytes_sent_by_hub, client_res) = thread::scope(|scope| {
            let server = scope.spawn(|| {
                let mut counted = CountingStream::new(server_raw);
                let peers = HubPeers {
                    hub_dir: &peers_dir,
                    store: &hub_store,
                    app: APP,
                };
                let mut handler = FilesOnlyHandler {
                    files_wire: files_wire.clone(),
                    builds_root: builds_root.clone(),
                    app_id: APP.into(),
                };
                let (report, res) = serve_request_reported(
                    &mut counted,
                    &route_wire,
                    &peers,
                    REQUEST_TIMEOUT,
                    &mut handler,
                );
                (report, res, counted.written)
            });

            // Device A claims paired device B's name in the routing header, then authenticates
            // with device A's own pairing key.
            write_route(
                &mut client,
                &route_wire,
                Operation::Files,
                "device-b",
                HostOs::Linux,
            )
            .unwrap();
            let device_a_view_of_hub = Peer::new("hub", &key_a);
            let client_res = handshake_peer(
                &mut client,
                files_wire.channel(),
                &device_a_view_of_hub,
                "linux",
                false,
            );
            drop(client);
            let (report, res, written) = server.join().unwrap();
            (report, res, written, client_res)
        });

        assert_eq!(
            server_report,
            Some(RequestReport {
                operation: Operation::Files,
                device: "device-b".into(),
            })
        );
        assert_eq!(
            server_res.unwrap_err(),
            Error::Hub("this device is not paired for this target".into())
        );
        assert!(client_res.is_err());
        // Only the 8-byte wire tag + 32-byte server challenge (40 bytes) ever left the hub:
        // no server proof, no manifest, no refusal frame, and zero file bytes.
        assert_eq!(bytes_sent_by_hub, 40);
    }

    #[test]
    fn unremembered_peer_gets_nothing_and_unknown_key_gets_only_challenge() {
        let temp = TempDir::new("unpaired-and-unknown");
        let peers_dir = temp.path().join("peers");
        let hub_store = MemoryStore::new();
        let real_key = test_key(0x31);
        let wrong_key = test_key(0x99);
        remember_peer(&peers_dir, &hub_store, APP, "paired-deck", &real_key).unwrap();

        let _build_dir = publish_sample(
            temp.path(),
            HostOs::Linux,
            &[("romfs.pak", b"payload-never-leaked")],
        );
        let builds_root = temp.path().join("hub-store");
        let wire = FilesWire::for_app(APP);
        let make_peers = || HubPeers {
            hub_dir: &peers_dir,
            store: &hub_store,
            app: APP,
        };

        // 1. Unremembered peer (and unsupported 3DS target): 0 bytes written.
        for (device, target) in [
            ("unknown-phone", HostOs::Linux),
            ("paired-deck", HostOs::Threeds),
        ] {
            let (mut server, mut client) = MemoryHubStream::pair();
            let err = serve_files_in(
                &mut server,
                &wire,
                &make_peers(),
                device,
                &builds_root,
                target,
            )
            .unwrap_err();
            assert!(matches!(err, Error::Hub(_)), "{err:?}");
            drop(server);
            let mut got = Vec::new();
            client.read_to_end(&mut got).unwrap();
            assert!(got.is_empty(), "{device}/{target:?} leaked bytes");
        }

        // 2. Known peer name with unknown key: receives only 40-byte challenge (8-byte tag + 32-byte salt).
        let (server_raw, mut client) = MemoryHubStream::pair();
        let written = thread::scope(|scope| {
            let server = scope.spawn(|| {
                let mut counted = CountingStream::new(server_raw);
                let err = serve_files_in(
                    &mut counted,
                    &wire,
                    &make_peers(),
                    "paired-deck",
                    &builds_root,
                    HostOs::Linux,
                )
                .unwrap_err();
                assert_eq!(
                    err,
                    Error::Hub("this device is not paired for this target".into())
                );
                counted.written
            });

            let attacker_peer = Peer::new("hub", &wrong_key);
            assert!(
                handshake_peer(&mut client, wire.channel(), &attacker_peer, "linux", false)
                    .is_err()
            );
            drop(client);
            server.join().unwrap()
        });
        assert_eq!(written, SAVE_RELAY_FILES_TAG.len() + 32);
    }

    #[test]
    fn refusal_reason_reaches_device_under_120_chars_without_leaking_paths() {
        let temp = TempDir::new("refusal-reason");
        let peers_dir = temp.path().join("peers");
        let hub_store = MemoryStore::new();
        let shared = test_key(0x44);
        remember_peer(&peers_dir, &hub_store, APP, "handheld", &shared).unwrap();

        let builds_root = temp.path().join("hub-store");
        fs::create_dir_all(&builds_root).unwrap();
        let wire = FilesWire::for_app(APP);
        let make_peers = || HubPeers {
            hub_dir: &peers_dir,
            store: &hub_store,
            app: APP,
        };

        // No published build for Linux: hub sends a short refusal frame instead of a manifest.
        let (server, mut client) = MemoryHubStream::pair();
        let reason = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files_in(
                    &mut server,
                    &wire,
                    &make_peers(),
                    "handheld",
                    &builds_root,
                    HostOs::Linux,
                )
            });

            let hub_peer = Peer::new("hub", &shared);
            let mut channel =
                handshake_peer(&mut client, wire.channel(), &hub_peer, "linux", false).unwrap();
            let frame = channel
                .receive(&mut client, wire.manifest_aad(), MANIFEST_MAX_BYTES)
                .unwrap();
            let reason = refusal_reason(&frame).expect("expected a refusal frame");
            drop(client);
            assert!(worker.join().unwrap().is_err());
            reason
        });

        assert!(reason.chars().count() < 120, "too long: {reason}");
        assert!(
            reason.contains("no published build"),
            "unexpected refusal reason: {reason}"
        );
        assert!(
            !reason.contains(&temp.path().display().to_string()),
            "local path leaked: {reason}"
        );
    }

    #[test]
    fn only_published_tree_files_are_served_and_out_of_range_have_list_is_refused() {
        let temp = TempDir::new("tree-and-have");
        let peers_dir = temp.path().join("peers");
        let hub_store = MemoryStore::new();
        let shared = test_key(0x52);
        remember_peer(&peers_dir, &hub_store, APP, "deck", &shared).unwrap();

        let big: Vec<u8> = (0..(CHUNK_SIZE * 2 + 37))
            .map(|i| (i % 251) as u8)
            .collect();
        let small = b"small-asset-bytes".to_vec();
        let build_dir = publish_sample(
            temp.path(),
            HostOs::Linux,
            &[("assets/big.pak", &big), ("boot/small.bin", &small)],
        );
        let builds_root = temp.path().join("hub-store");

        // Place sibling secret files outside and beside the published tree, plus an unlisted file
        // inside the build directory itself. None of these may ever be read or sent.
        fs::write(temp.path().join("outside-secret.key"), b"OUTSIDE_SECRET").unwrap();
        fs::write(builds_root.join("hub-secret.key"), b"HUB_ROOT_SECRET").unwrap();
        fs::write(
            builds_root.join(APP).join("app-secret.key"),
            b"APP_DIR_SECRET",
        )
        .unwrap();
        fs::write(
            builds_root.join(APP).join("linux").join("os-secret.key"),
            b"OS_DIR_SECRET",
        )
        .unwrap();
        fs::write(build_dir.join("unlisted.secret"), b"UNLISTED_BUILD_SECRET").unwrap();

        let wire = FilesWire::for_app(APP);
        let make_peers = || HubPeers {
            hub_dir: &peers_dir,
            store: &hub_store,
            app: APP,
        };

        // 1. Out-of-range have-list index (2 for a 2-file manifest) is refused before any chunk.
        for bad_have in [&b"[2]"[..], b"[99]", b"[0,0]", b"[0,1,2]", b"\"bad\""] {
            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files_in(
                        &mut server,
                        &wire,
                        &make_peers(),
                        "deck",
                        &builds_root,
                        HostOs::Linux,
                    )
                });
                let hub_peer = Peer::new("hub", &shared);
                let mut channel =
                    handshake_peer(&mut client, wire.channel(), &hub_peer, "linux", false).unwrap();
                let manifest_bytes = channel
                    .receive(&mut client, wire.manifest_aad(), MANIFEST_MAX_BYTES)
                    .unwrap();
                let parsed = manifest::parse(&manifest_bytes, APP).unwrap();
                assert_eq!(parsed.files.len(), 2);
                channel
                    .send(&mut client, wire.have_aad(), bad_have.to_vec())
                    .unwrap();
                let next =
                    channel.receive(&mut client, &chunk_aad(&parsed.digest, 0, 0), CHUNK_SIZE);
                assert!(
                    next.is_err(),
                    "bad have-list {bad_have:?} must send no chunks"
                );
                drop(client);
                let server_err = worker.join().unwrap().unwrap_err();
                assert_eq!(server_err, Error::Hub("invalid file have-list".into()));
            });
        }

        // 2. Valid have-list `[1]` skips `boot/small.bin` and sends only `assets/big.pak` in 3
        //    CHUNK_SIZE-bounded frames, with no secret bytes anywhere on the wire.
        let (server, mut client) = MemoryHubStream::pair();
        let assembled = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files_in(
                    &mut server,
                    &wire,
                    &make_peers(),
                    "deck",
                    &builds_root,
                    HostOs::Linux,
                )
            });

            let hub_peer = Peer::new("hub", &shared);
            let mut channel =
                handshake_peer(&mut client, wire.channel(), &hub_peer, "linux", false).unwrap();
            let manifest_bytes = channel
                .receive(&mut client, wire.manifest_aad(), MANIFEST_MAX_BYTES)
                .unwrap();
            let parsed = manifest::parse(&manifest_bytes, APP).unwrap();
            assert_eq!(parsed.files.len(), 2);
            assert_eq!(parsed.files[0].path, "assets/big.pak");
            assert_eq!(parsed.files[1].path, "boot/small.bin");

            let raw_manifest_str = String::from_utf8_lossy(&manifest_bytes);
            for secret in [
                "OUTSIDE_SECRET",
                "HUB_ROOT_SECRET",
                "APP_DIR_SECRET",
                "OS_DIR_SECRET",
                "UNLISTED_BUILD_SECRET",
                "unlisted.secret",
            ] {
                assert!(!raw_manifest_str.contains(secret), "{secret}");
            }

            channel
                .send(&mut client, wire.have_aad(), b"[1]".to_vec())
                .unwrap();

            let mut out = Vec::new();
            for (idx, expected_len) in [(0u64, CHUNK_SIZE), (1, CHUNK_SIZE), (2, 37)] {
                let chunk = channel
                    .receive(
                        &mut client,
                        &chunk_aad(&parsed.digest, 0, idx),
                        expected_len,
                    )
                    .unwrap();
                assert_eq!(chunk.len(), expected_len);
                out.extend_from_slice(&chunk);
            }
            channel
                .send(&mut client, parsed.digest.as_bytes(), vec![1])
                .unwrap();
            assert_eq!(
                channel
                    .receive(&mut client, parsed.digest.as_bytes(), 1)
                    .unwrap(),
                [1]
            );
            worker.join().unwrap().unwrap();
            out
        });
        assert_eq!(assembled, big);
    }

    #[test]
    fn file_replaced_by_link_dir_or_different_size_after_manifest_is_refused_mid_serve() {
        #[derive(Clone, Copy)]
        enum Tamper {
            SmallerSize,
            LargerSize,
            Directory,
            #[cfg(unix)]
            FileSymlink,
            #[cfg(unix)]
            ParentDirSymlink,
        }

        let cases = [
            Tamper::SmallerSize,
            Tamper::LargerSize,
            Tamper::Directory,
            #[cfg(unix)]
            Tamper::FileSymlink,
            #[cfg(unix)]
            Tamper::ParentDirSymlink,
        ];

        for (n, tamper) in cases.into_iter().enumerate() {
            let temp = TempDir::new(&format!("mid-serve-{n}"));
            let peers_dir = temp.path().join("peers");
            let hub_store = MemoryStore::new();
            let shared = test_key(0x60 + n as u8);
            remember_peer(&peers_dir, &hub_store, APP, "deck", &shared).unwrap();

            let secret = temp.path().join("sibling-secret.bin");
            // Same 16-byte length as the original payload so size alone wouldn't catch a link swap!
            fs::write(&secret, b"16_SECRET_BYTES!").unwrap();
            let build_dir = publish_sample(
                temp.path(),
                HostOs::Linux,
                &[("sub/payload.bin", b"16_HONEST_BYTES!")],
            );
            let builds_root = temp.path().join("hub-store");
            let wire = FilesWire::for_app(APP);
            let make_peers = || HubPeers {
                hub_dir: &peers_dir,
                store: &hub_store,
                app: APP,
            };

            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files_in(
                        &mut server,
                        &wire,
                        &make_peers(),
                        "deck",
                        &builds_root,
                        HostOs::Linux,
                    )
                });

                let hub_peer = Peer::new("hub", &shared);
                let mut channel =
                    handshake_peer(&mut client, wire.channel(), &hub_peer, "linux", false).unwrap();
                // Wait until the hub has already validated and sent the manifest.
                let manifest_bytes = channel
                    .receive(&mut client, wire.manifest_aad(), MANIFEST_MAX_BYTES)
                    .unwrap();
                let parsed = manifest::parse(&manifest_bytes, APP).unwrap();

                // Mutate the file inside the published build folder while the hub is waiting for
                // the device's have-list.
                let target_file = build_dir.join("sub/payload.bin");
                match tamper {
                    Tamper::SmallerSize => {
                        fs::write(&target_file, b"short").unwrap();
                    }
                    Tamper::LargerSize => {
                        fs::write(&target_file, b"16_HONEST_BYTES!_EXTRA").unwrap();
                    }
                    Tamper::Directory => {
                        fs::remove_file(&target_file).unwrap();
                        fs::create_dir(&target_file).unwrap();
                    }
                    #[cfg(unix)]
                    Tamper::FileSymlink => {
                        fs::remove_file(&target_file).unwrap();
                        std::os::unix::fs::symlink(&secret, &target_file).unwrap();
                    }
                    #[cfg(unix)]
                    Tamper::ParentDirSymlink => {
                        let fake_sub = temp.path().join("fake-sub");
                        fs::create_dir_all(&fake_sub).unwrap();
                        fs::write(fake_sub.join("payload.bin"), b"16_SECRET_BYTES!").unwrap();
                        fs::remove_dir_all(build_dir.join("sub")).unwrap();
                        std::os::unix::fs::symlink(&fake_sub, build_dir.join("sub")).unwrap();
                    }
                }

                // Now send an empty have-list asking for file 0.
                channel
                    .send(&mut client, wire.have_aad(), b"[]".to_vec())
                    .unwrap();
                let chunk_res =
                    channel.receive(&mut client, &chunk_aad(&parsed.digest, 0, 0), CHUNK_SIZE);
                assert!(
                    chunk_res.is_err(),
                    "tampered build file must never be sent as a chunk"
                );
                drop(client);

                let server_err = worker.join().unwrap().unwrap_err();
                assert_eq!(
                    server_err,
                    Error::Hub("a build file changed while serving".into())
                );
            });
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_reparse_points_and_symlinks_are_refused_before_and_during_serve() {
        let temp = TempDir::new("win-reparse");
        let peers_dir = temp.path().join("peers");
        let hub_store = MemoryStore::new();
        let shared = test_key(0x77);
        remember_peer(&peers_dir, &hub_store, APP, "deck", &shared).unwrap();

        let outside = temp.path().join("outside-dir");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("payload.bin"), b"16_SECRET_BYTES!").unwrap();

        let build_dir = publish_sample(
            temp.path(),
            HostOs::Windows,
            &[("sub/payload.bin", b"16_HONEST_BYTES!")],
        );
        let builds_root = temp.path().join("hub-store");
        let wire = FilesWire::for_app(APP);
        let make_peers = || HubPeers {
            hub_dir: &peers_dir,
            store: &hub_store,
            app: APP,
        };

        // 1. Mid-serve swap of `sub` to a Windows directory junction (`mklink /J`, no elevation
        //    needed) after the manifest was sent is refused before any chunk leaves the hub.
        let (server, mut client) = MemoryHubStream::pair();
        let junction_created = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files_in(
                    &mut server,
                    &wire,
                    &make_peers(),
                    "deck",
                    &builds_root,
                    HostOs::Windows,
                )
            });

            let hub_peer = Peer::new("hub", &shared);
            let mut channel =
                handshake_peer(&mut client, wire.channel(), &hub_peer, "windows", false).unwrap();
            let manifest_bytes = channel
                .receive(&mut client, wire.manifest_aad(), MANIFEST_MAX_BYTES)
                .unwrap();
            let parsed = manifest::parse(&manifest_bytes, APP).unwrap();

            fs::remove_dir_all(build_dir.join("sub")).unwrap();
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(build_dir.join("sub"))
                .arg(&outside)
                .output()
                .unwrap();
            if !made.status.success() {
                drop(client);
                let _ = worker.join();
                return false;
            }

            channel
                .send(&mut client, wire.have_aad(), b"[]".to_vec())
                .unwrap();
            assert!(channel
                .receive(&mut client, &chunk_aad(&parsed.digest, 0, 0), CHUNK_SIZE)
                .is_err());
            drop(client);
            assert!(worker.join().unwrap().is_err());
            true
        });

        if !junction_created {
            return;
        }

        // 2. Subsequent request while the junction is already in place sends a short refusal frame
        //    (`< 120` chars) instead of the manifest.
        let (server, mut client) = MemoryHubStream::pair();
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files_in(
                    &mut server,
                    &wire,
                    &make_peers(),
                    "deck",
                    &builds_root,
                    HostOs::Windows,
                )
            });
            let hub_peer = Peer::new("hub", &shared);
            let mut channel =
                handshake_peer(&mut client, wire.channel(), &hub_peer, "windows", false).unwrap();
            let frame = channel
                .receive(&mut client, wire.manifest_aad(), MANIFEST_MAX_BYTES)
                .unwrap();
            let reason = refusal_reason(&frame).expect("expected refusal for Windows junction");
            assert!(reason.chars().count() < 120);
            drop(client);
            assert!(worker.join().unwrap().is_err());
        });

        // 3. Also exercise file symlink refusal when Developer Mode / privileges permit creating one.
        let _ = fs::remove_dir(build_dir.join("sub"));
        fs::create_dir_all(build_dir.join("sub")).unwrap();
        let secret_file = outside.join("payload.bin");
        let link_file = build_dir.join("sub/payload.bin");
        if std::os::windows::fs::symlink_file(&secret_file, &link_file).is_ok() {
            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files_in(
                        &mut server,
                        &wire,
                        &make_peers(),
                        "deck",
                        &builds_root,
                        HostOs::Windows,
                    )
                });
                let hub_peer = Peer::new("hub", &shared);
                let mut channel =
                    handshake_peer(&mut client, wire.channel(), &hub_peer, "windows", false)
                        .unwrap();
                let frame = channel
                    .receive(&mut client, wire.manifest_aad(), MANIFEST_MAX_BYTES)
                    .unwrap();
                let reason =
                    refusal_reason(&frame).expect("expected refusal for Windows file symlink");
                assert!(reason.chars().count() < 120);
                drop(client);
                assert!(worker.join().unwrap().is_err());
            });
        }
    }
}

mod files_pull {
    // SPDX-License-Identifier: MIT
    // Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT),
    // crates/core/tests/hub_prepared.rs: paired device pulls into gamefiles::engine::external
    // (#483), resume from staged .part files, wrong-hash re-fetch, cancellation, free-space guard,
    // monotonic progress, unowned destination conflict refusal, and symlink-safe .hub-stage sweep
    // (#523).

    use save_relay::creds::{FileStore, MemoryStore};
    use save_relay::gamefiles::engine::external::External;
    use save_relay::gamefiles::engine::Options;
    use save_relay::gamefiles::{manifest, HostOs, State};
    use save_relay::hub::publish::publish;
    use save_relay::hub::{
        pull_files, pull_files_in, pull_from_stream, pull_hub, remember_hub, remember_peer,
        serve_files, serve_files_in, serve_request, sweep_hub_stage, FilesWire, HubPeers,
        MemoryHubStream, Peer, PullOptions, RequestHandler, RouteWire, Stream, TcpHubStream,
        CHUNK_SIZE, HUB_STAGE_DIR,
    };
    use save_relay::{Error, Result};
    use std::fs;
    use std::io::{self, Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    const APP: &str = "demo-game";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "save-relay-hub-files-pull-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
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

    struct CountingStream<S> {
        inner: S,
        written: usize,
    }

    impl<S> CountingStream<S> {
        fn new(inner: S) -> Self {
            Self { inner, written: 0 }
        }
    }

    impl<S: Read> Read for CountingStream<S> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl<S: Write> Write for CountingStream<S> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = self.inner.write(buf)?;
            self.written += n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl<S: Stream> Stream for CountingStream<S> {}

    struct LimitedWriteStream<S> {
        inner: S,
        remaining: usize,
    }

    impl<S> LimitedWriteStream<S> {
        fn new(inner: S, limit: usize) -> Self {
            Self {
                inner,
                remaining: limit,
            }
        }
    }

    impl<S: Read> Read for LimitedWriteStream<S> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl<S: Write> Write for LimitedWriteStream<S> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "simulated mid-transfer drop",
                ));
            }
            let allowed = buf.len().min(self.remaining);
            let n = self.inner.write(&buf[..allowed])?;
            self.remaining -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl<S: Stream> Stream for LimitedWriteStream<S> {}

    fn test_key(seed: u8) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = seed.wrapping_add((i as u8).wrapping_mul(17));
        }
        out
    }

    struct FilesOnlyHandler {
        files_wire: FilesWire,
        builds_root: PathBuf,
        app_id: String,
    }

    impl RequestHandler for FilesOnlyHandler {
        fn pair(&mut self, _stream: &mut dyn Stream, _device: &str, _target: HostOs) -> Result<()> {
            unreachable!("pull tests do not pair")
        }

        fn files(&mut self, stream: &mut dyn Stream, peer: &Peer, target: HostOs) -> Result<()> {
            serve_files(
                stream,
                &self.files_wire,
                peer,
                &self.builds_root,
                &self.app_id,
                target,
            )
        }
    }

    fn target_os() -> HostOs {
        HostOs::current().unwrap_or(HostOs::Linux)
    }

    fn publish_tree(
        root: &Path,
        os: HostOs,
        build_id: Option<&str>,
        files: &[(&str, &[u8])],
    ) -> (PathBuf, PathBuf) {
        let src = root.join("prepared-src");
        let _ = fs::remove_dir_all(&src);
        fs::create_dir_all(&src).unwrap();
        for (rel, body) in files {
            let dst = src.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&dst, body).unwrap();
        }
        let builds_root = root.join("hub-store");
        let published = publish(&builds_root, APP, os, &src, build_id).unwrap();
        (builds_root, published.build_dir)
    }

    #[test]
    fn full_pull_over_loopback_tcp_publishes_through_external_and_matches_manifest() {
        let temp = TempDir::new("full-loopback");
        let os = target_os();
        let hub_peers_dir = temp.path().join("hub-peers");
        let device_peers_dir = temp.path().join("device-peers");
        let hub_store = FileStore::new(temp.path().join("hub-creds.json"));
        let device_store = FileStore::new(temp.path().join("device-creds.json"));
        let shared = test_key(0x12);

        remember_peer(&hub_peers_dir, &hub_store, APP, "steam-deck", &shared).unwrap();
        // Record two peers on the device and point `hub.json` at `studio-hub` so `pull_hub`
        // resolves `hub.json` cleanly when `hub_name` is `None`.
        remember_peer(
            &device_peers_dir,
            &device_store,
            APP,
            "old-hub",
            &test_key(0x99),
        )
        .unwrap();
        remember_peer(&device_peers_dir, &device_store, APP, "studio-hub", &shared).unwrap();

        let big: Vec<u8> = (0..(CHUNK_SIZE * 2 + 513))
            .map(|i| (i % 253) as u8)
            .collect();
        let boot = b"boot-table-v1".to_vec();
        let src = temp.path().join("src-with-exec");
        fs::create_dir_all(src.join("assets/packs")).unwrap();
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("assets/packs/world.pak"), &big).unwrap();
        fs::write(src.join("boot.cfg"), &boot).unwrap();
        let launcher_bytes = b"#!/bin/sh\necho launch\n".to_vec();
        let launcher_src = src.join("bin/launcher");
        fs::write(&launcher_src, &launcher_bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&launcher_src, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let builds_root = temp.path().join("hub-store");
        let published = publish(&builds_root, APP, os, &src, Some("build-523")).unwrap();
        let expected_manifest = manifest::parse(
            &fs::read(published.build_dir.join("manifest.json")).unwrap(),
            APP,
        )
        .unwrap();

        let route_wire = RouteWire::for_app(APP);
        let files_wire = FilesWire::for_app(APP);
        let dest = temp.path().join("install");
        let state = temp.path().join("state");

        // Refuses non-home-network addresses and port 0 before opening any connection.
        let device_peers = HubPeers {
            hub_dir: &device_peers_dir,
            store: &device_store,
            app: APP,
        };
        for bad in ["8.8.8.8:41234", "127.0.0.1:0"] {
            let addr: SocketAddr = bad.parse().unwrap();
            let cancel = AtomicBool::new(false);
            let mut progress_noop = |_, _| {};
            let mut opts = PullOptions::new(&cancel, &mut progress_noop);
            let err = pull_hub(
                addr,
                &route_wire,
                &files_wire,
                "steam-deck",
                os,
                None,
                &device_peers,
                &dest,
                &state,
                &mut opts,
            )
            .unwrap_err();
            assert!(matches!(err, Error::Hub(_)), "{bad}: {err:?}");
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        remember_hub(&device_peers_dir, "studio-hub", &addr.to_string()).unwrap();

        let cancel = AtomicBool::new(false);
        let mut ticks = Vec::new();
        let (hub_name, outcome) = thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (accepted, _) = listener.accept().unwrap();
                let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                let peers = HubPeers {
                    hub_dir: &hub_peers_dir,
                    store: &hub_store,
                    app: APP,
                };
                let mut handler = FilesOnlyHandler {
                    files_wire: files_wire.clone(),
                    builds_root: builds_root.clone(),
                    app_id: APP.into(),
                };
                serve_request(&mut stream, &route_wire, &peers, &mut handler)
            });

            let peers = HubPeers {
                hub_dir: &device_peers_dir,
                store: &device_store,
                app: APP,
            };
            let mut record = |done, total| ticks.push((done, total));
            let mut opts = PullOptions::new(&cancel, &mut record);
            let res = pull_hub(
                addr,
                &route_wire,
                &files_wire,
                "steam-deck",
                os,
                None,
                &peers,
                &dest,
                &state,
                &mut opts,
            )
            .unwrap();
            server.join().unwrap().unwrap();
            res
        });

        assert_eq!(hub_name, "studio-hub");
        assert!(outcome.is_complete());
        let report = outcome.into_report();
        assert_eq!(report.progress.state, State::Complete);
        assert_eq!(report.build_id.as_deref(), Some("build-523"));
        assert_eq!(report.downloaded_files, 3);
        assert_eq!(report.skipped_files, 0);
        assert_eq!(report.bytes_fetched, expected_manifest.total_bytes);
        assert_eq!(report.progress.bytes_done, expected_manifest.total_bytes);
        assert_eq!(report.progress.files_done, 3);

        assert_eq!(fs::read(dest.join("assets/packs/world.pak")).unwrap(), big);
        assert_eq!(fs::read(dest.join("boot.cfg")).unwrap(), boot);
        assert_eq!(fs::read(dest.join("bin/launcher")).unwrap(), launcher_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dest.join("bin/launcher"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o111, 0, "exec file must be executable: {mode:#o}");
        }
        assert!(
            state.join("installed.json").is_file(),
            "External::publish must record installed.json"
        );
        let session: serde_json::Value =
            serde_json::from_slice(&fs::read(state.join("session.json")).unwrap()).unwrap();
        assert_eq!(session["service"], "external");
        assert_eq!(session["ready"], true);
    }

    #[test]
    fn pull_cut_halfway_resumes_and_requests_only_incomplete_files() {
        let temp = TempDir::new("resume-halfway");
        let os = target_os();
        let hub_peers_dir = temp.path().join("hub-peers");
        let device_peers_dir = temp.path().join("device-peers");
        let hub_store = MemoryStore::new();
        let device_store = MemoryStore::new();
        let shared = test_key(0x23);
        remember_peer(&hub_peers_dir, &hub_store, APP, "deck", &shared).unwrap();
        remember_peer(&device_peers_dir, &device_store, APP, "hub", &shared).unwrap();

        let file_a: Vec<u8> = (0..(CHUNK_SIZE + 700)).map(|i| (i % 199) as u8).collect();
        let file_b: Vec<u8> = (0..(CHUNK_SIZE * 2 + 300))
            .map(|i| ((i + 7) % 211) as u8)
            .collect();
        let file_c = b"tail-config-file".to_vec();
        let (builds_root, _) = publish_tree(
            temp.path(),
            os,
            Some("build-resume"),
            &[
                ("a_first.pak", &file_a),
                ("b_second.pak", &file_b),
                ("c_third.cfg", &file_c),
            ],
        );

        let wire = FilesWire::for_app(APP);
        let dest = temp.path().join("dest");
        let state = temp.path().join("state");

        // Cut the first transfer after `a_first.pak` (2 chunks) and the first chunk of
        // `b_second.pak` have been sent, before `b_second.pak`'s second chunk completes.
        let byte_limit = CHUNK_SIZE + 700 + CHUNK_SIZE + 1024;
        let (server, mut client) = MemoryHubStream::pair();
        let first_err = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut limited = LimitedWriteStream::new(server, byte_limit);
                let peers = HubPeers {
                    hub_dir: &hub_peers_dir,
                    store: &hub_store,
                    app: APP,
                };
                serve_files_in(&mut limited, &wire, &peers, "deck", &builds_root, os)
            });

            let peers = HubPeers {
                hub_dir: &device_peers_dir,
                store: &device_store,
                app: APP,
            };
            let cancel = AtomicBool::new(false);
            let mut noop = |_, _| {};
            let mut opts = PullOptions::new(&cancel, &mut noop);
            let res = pull_files_in(
                &mut client,
                &wire,
                &peers,
                "hub",
                os,
                &dest,
                &state,
                &mut opts,
            );
            drop(client);
            assert!(worker.join().unwrap().is_err());
            res.unwrap_err()
        });
        assert!(matches!(first_err, Error::Hub(_)), "{first_err:?}");
        assert!(!dest.join("a_first.pak").exists());

        // Second run must keep `a_first.pak` from `state/parts`, discard the half-written
        // `b_second.pak` part, and ask the hub ONLY for `b_second.pak` and `c_third.cfg`.
        let (server_raw, mut client) = MemoryHubStream::pair();
        let (outcome, second_hub_written) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut counted = CountingStream::new(server_raw);
                let peers = HubPeers {
                    hub_dir: &hub_peers_dir,
                    store: &hub_store,
                    app: APP,
                };
                serve_files_in(&mut counted, &wire, &peers, "deck", &builds_root, os).unwrap();
                counted.written
            });

            let hub_peer = Peer::new("hub", &shared);
            let cancel = AtomicBool::new(false);
            let mut noop = |_, _| {};
            let mut opts = PullOptions::new(&cancel, &mut noop);
            let out = pull_from_stream(
                &mut client,
                &wire,
                &hub_peer,
                APP,
                os,
                &dest,
                &state,
                &mut opts,
            )
            .unwrap();
            let written = worker.join().unwrap();
            (out, written)
        });

        let report = outcome.into_report();
        assert_eq!(report.progress.state, State::Complete);
        assert_eq!(
            report.skipped_files, 1,
            "a_first.pak must resume from stage"
        );
        assert_eq!(report.downloaded_files, 2);
        let remaining_payload = (file_b.len() + file_c.len()) as u64;
        assert_eq!(report.bytes_fetched, remaining_payload);
        // Wire overhead (handshake + manifest + AEAD tags) is < 4 KiB, well below `file_a.len()`
        // (> 64 KiB), proving `a_first.pak` was not sent again.
        assert!(
            (second_hub_written as u64) < remaining_payload + 4096,
            "hub sent {second_hub_written} bytes, expected < {}",
            remaining_payload + 4096
        );
        assert_eq!(fs::read(dest.join("a_first.pak")).unwrap(), file_a);
        assert_eq!(fs::read(dest.join("b_second.pak")).unwrap(), file_b);
        assert_eq!(fs::read(dest.join("c_third.cfg")).unwrap(), file_c);
    }

    #[test]
    fn staged_file_with_wrong_hash_is_fetched_again_and_succeeds() {
        let temp = TempDir::new("bad-staged-hash");
        let os = target_os();
        let shared = test_key(0x34);
        let peer = Peer::new("paired", &shared);

        let honest = b"honest-payload-exact-32-bytes!!!".to_vec();
        let corrupt = b"CORRUPT-PAYLOAD-EXACT-32-BYTES!!".to_vec();
        assert_eq!(honest.len(), corrupt.len());

        let (builds_root, build_dir) =
            publish_tree(temp.path(), os, None, &[("data/core.bin", &honest)]);
        let parsed =
            manifest::parse(&fs::read(build_dir.join("manifest.json")).unwrap(), APP).unwrap();

        let dest = temp.path().join("dest");
        let state = temp.path().join("state");

        // Seed a full-length `.part` file with the wrong SHA-256 in the engine's stage.
        {
            let opts = Options {
                os: Some(os),
                ..Options::default()
            };
            let ext = External::begin(&parsed, &dest, &state, &opts).unwrap();
            let part = ext.part(&parsed.files[0]).unwrap();
            fs::write(&part.path, &corrupt).unwrap();
        }

        let wire = FilesWire::for_app(APP);
        let (server, mut client) = MemoryHubStream::pair();
        let outcome = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
            });
            let cancel = AtomicBool::new(false);
            let mut noop = |_, _| {};
            let mut opts = PullOptions::new(&cancel, &mut noop);
            let res =
                pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts).unwrap();
            worker.join().unwrap().unwrap();
            res
        });

        let report = outcome.into_report();
        assert_eq!(report.progress.state, State::Complete);
        assert_eq!(report.skipped_files, 0);
        assert_eq!(report.downloaded_files, 1);
        assert_eq!(report.bytes_fetched, honest.len() as u64);
        assert_eq!(fs::read(dest.join("data/core.bin")).unwrap(), honest);
    }

    /// #497: a hub pull installs read-only when `PullOptions.engine` says so, and only then.
    #[test]
    fn a_pull_whose_engine_options_ask_for_read_only_ends_locked() {
        /// Dropped before the scratch folder: a locked folder cannot be emptied otherwise.
        struct Unlock(PathBuf);
        impl Drop for Unlock {
            fn drop(&mut self) {
                let _ = save_relay::gamefiles::readonly::unlock_tree(&self.0);
            }
        }
        let locked = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().readonly();
        let os = target_os();
        let shared = test_key(0x35);
        let peer = Peer::new("paired", &shared);
        for read_only in [true, false] {
            let temp = TempDir::new(&format!("read-only-{read_only}"));
            let (builds_root, _) =
                publish_tree(temp.path(), os, None, &[("data/core.bin", b"core")]);
            let dest = temp.path().join("dest");
            let state = temp.path().join("state");
            let _unlock = Unlock(dest.clone());
            let wire = FilesWire::for_app(APP);
            let (server, mut client) = MemoryHubStream::pair();
            let outcome = thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                opts.engine.read_only = read_only;
                let res = pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts)
                    .unwrap();
                worker.join().unwrap().unwrap();
                res
            });
            assert!(outcome.is_complete());
            assert_eq!(fs::read(dest.join("data/core.bin")).unwrap(), b"core");
            assert_eq!(locked(&dest.join("data/core.bin")), read_only);
            assert_eq!(locked(&dest.join("data")), read_only);
            assert!(!locked(&dest));
        }
    }

    #[test]
    fn cancel_mid_pull_returns_cancelled_and_keeps_old_install_and_staged_files() {
        let temp = TempDir::new("cancel-mid-pull");
        let os = target_os();
        let shared = test_key(0x45);
        let peer = Peer::new("paired", &shared);
        let wire = FilesWire::for_app(APP);
        let dest = temp.path().join("dest");
        let state = temp.path().join("state");

        // 1. Install v1 first so `dest` has an active installation to preserve on cancel.
        let (builds_v1, _) = publish_tree(
            &temp.path().join("v1"),
            os,
            Some("v1"),
            &[("old.txt", b"keep-v1-old"), ("shared.bin", b"v1-shared")],
        );
        {
            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_v1, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                let out = pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts)
                    .unwrap();
                assert!(out.is_complete());
                worker.join().unwrap().unwrap();
            });
        }

        // 2. Publish v2 with two multi-chunk files and trigger `cancel` after file 0 finishes and
        //    chunk 0 of file 1 is written to stage.
        let v2_first = vec![0xA1u8; CHUNK_SIZE + 200];
        let v2_second = vec![0xB2u8; CHUNK_SIZE * 2 + 200];
        let (builds_v2, _) = publish_tree(
            &temp.path().join("v2"),
            os,
            Some("v2"),
            &[("a_stage.pak", &v2_first), ("b_stage.pak", &v2_second)],
        );

        let cancel = AtomicBool::new(false);
        let (server, mut client) = MemoryHubStream::pair();
        let cancelled = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files(&mut server, &wire, &peer, &builds_v2, APP, os)
            });
            let threshold = (v2_first.len() + CHUNK_SIZE) as u64;
            let mut on_progress = |done: u64, _total: u64| {
                if done >= threshold {
                    cancel.store(true, Ordering::SeqCst);
                }
            };
            let mut opts = PullOptions::new(&cancel, &mut on_progress);
            let out =
                pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts).unwrap();
            drop(client);
            let _ = worker.join().unwrap();
            out
        });

        assert!(cancelled.is_cancelled());
        let report = cancelled.into_report();
        assert_eq!(report.progress.state, State::Cancelled);
        assert_eq!(report.downloaded_files, 1);

        // Old v1 install is untouched.
        assert_eq!(fs::read(dest.join("old.txt")).unwrap(), b"keep-v1-old");
        assert_eq!(fs::read(dest.join("shared.bin")).unwrap(), b"v1-shared");
        assert!(!dest.join("a_stage.pak").exists());
        assert!(!dest.join("b_stage.pak").exists());

        // Staged `.part` files remain in `state/parts` for resume.
        let part_files: Vec<_> = fs::read_dir(state.join("parts"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("part"))
            .collect();
        assert!(
            !part_files.is_empty(),
            "expected staged .part files to be kept on cancel"
        );

        // 3. Clearing `cancel` and pulling again resumes `a_stage.pak` from stage and finishes v2.
        cancel.store(false, Ordering::SeqCst);
        let (server, mut client) = MemoryHubStream::pair();
        let resumed = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files(&mut server, &wire, &peer, &builds_v2, APP, os)
            });
            let mut noop = |_, _| {};
            let mut opts = PullOptions::new(&cancel, &mut noop);
            let out =
                pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts).unwrap();
            worker.join().unwrap().unwrap();
            out
        });
        let resumed_report = resumed.into_report();
        assert_eq!(resumed_report.progress.state, State::Complete);
        assert_eq!(resumed_report.skipped_files, 1);
        assert_eq!(resumed_report.downloaded_files, 1);
        assert_eq!(resumed_report.bytes_fetched, v2_second.len() as u64);
        assert!(!dest.join("old.txt").exists());
        assert_eq!(fs::read(dest.join("a_stage.pak")).unwrap(), v2_first);
        assert_eq!(fs::read(dest.join("b_stage.pak")).unwrap(), v2_second);
    }

    #[test]
    fn insufficient_free_space_stops_before_first_payload_byte_with_storage_full() {
        let temp = TempDir::new("low-space");
        let os = target_os();
        let shared = test_key(0x56);
        let peer = Peer::new("paired", &shared);
        let wire = FilesWire::for_app(APP);

        let payload = vec![0x7Cu8; CHUNK_SIZE + 512];
        let (builds_root, _) = publish_tree(temp.path(), os, None, &[("big/world.pak", &payload)]);

        let dest = temp.path().join("dest");
        let state = temp.path().join("state");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("keep.sav"), b"player-save").unwrap();

        let (server_raw, mut client) = MemoryHubStream::pair();
        let (err, hub_written) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut counted = CountingStream::new(server_raw);
                let _ = serve_files(&mut counted, &wire, &peer, &builds_root, APP, os);
                counted.written
            });
            let cancel = AtomicBool::new(false);
            let mut ticks = Vec::new();
            let mut record = |done, total| ticks.push((done, total));
            let mut opts = PullOptions::new(&cancel, &mut record);
            opts.engine.free_space = Some(Arc::new(|| Some(64)));
            let err = pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts)
                .unwrap_err();
            drop(client);
            assert!(
                ticks.is_empty(),
                "must fail before starting payload progress"
            );
            let written = worker.join().unwrap();
            (err, written)
        });

        assert!(matches!(err, Error::StorageFull(_)), "{err:?}");
        assert_eq!(err.code(), "storage_full");
        // Hub wrote only handshake + manifest (< 2 KiB), zero payload chunks.
        assert!(
            hub_written < 2048,
            "hub wrote {hub_written} bytes despite storage_full before have-list"
        );
        assert!(!dest.join("big/world.pak").exists());
        assert_eq!(fs::read(dest.join("keep.sav")).unwrap(), b"player-save");
        if let Ok(entries) = fs::read_dir(state.join("parts")) {
            assert_eq!(
                entries.count(),
                0,
                "no .part files may be created when free space fails up front"
            );
        }
    }

    #[test]
    fn progress_rises_to_total_and_unowned_player_file_is_never_overwritten() {
        let temp = TempDir::new("progress-and-conflict");
        let os = target_os();
        let shared = test_key(0x67);
        let peer = Peer::new("paired", &shared);
        let wire = FilesWire::for_app(APP);

        let f1 = vec![0x33u8; CHUNK_SIZE * 2 + 19];
        let f2 = vec![0x44u8; CHUNK_SIZE + 9];
        let (builds_root, build_dir) = publish_tree(
            temp.path(),
            os,
            None,
            &[("packs/one.pak", &f1), ("packs/two.pak", &f2)],
        );
        let parsed =
            manifest::parse(&fs::read(build_dir.join("manifest.json")).unwrap(), APP).unwrap();

        // 1. Clean pull: progress callback sees `bytes_done` rise monotonically to `total_bytes`.
        let dest_ok = temp.path().join("dest-ok");
        let state_ok = temp.path().join("state-ok");
        let mut seen = Vec::new();
        {
            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut on_progress = |done, total| seen.push((done, total));
                let mut opts = PullOptions::new(&cancel, &mut on_progress);
                let out = pull_files(
                    &mut client,
                    &wire,
                    &peer,
                    APP,
                    os,
                    &dest_ok,
                    &state_ok,
                    &mut opts,
                )
                .unwrap();
                assert!(out.is_complete());
                worker.join().unwrap().unwrap();
            });
        }
        assert!(seen.len() >= 5, "expected per-chunk progress: {seen:?}");
        assert_eq!(seen.first().copied(), Some((0, parsed.total_bytes)));
        assert_eq!(
            seen.last().copied(),
            Some((parsed.total_bytes, parsed.total_bytes))
        );
        for pair in seen.windows(2) {
            assert_eq!(pair[0].1, parsed.total_bytes);
            assert_eq!(pair[1].1, parsed.total_bytes);
            assert!(pair[0].0 <= pair[1].0, "progress went backwards: {pair:?}");
        }

        // 2. Unowned player file standing at a manifest path fails with `destination_conflict` and
        //    leaves the player's bytes intact.
        let dest_conflict = temp.path().join("dest-conflict");
        let state_conflict = temp.path().join("state-conflict");
        fs::create_dir_all(dest_conflict.join("packs")).unwrap();
        let player_bytes = b"unowned-player-mod-never-overwrite";
        fs::write(dest_conflict.join("packs/two.pak"), player_bytes).unwrap();

        let (server, mut client) = MemoryHubStream::pair();
        let err = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
            });
            let cancel = AtomicBool::new(false);
            let mut noop = |_, _| {};
            let mut opts = PullOptions::new(&cancel, &mut noop);
            let err = pull_files(
                &mut client,
                &wire,
                &peer,
                APP,
                os,
                &dest_conflict,
                &state_conflict,
                &mut opts,
            )
            .unwrap_err();
            worker.join().unwrap().unwrap();
            err
        });

        assert!(matches!(err, Error::DestinationConflict(_)), "{err:?}");
        assert_eq!(err.code(), "destination_conflict");
        assert_eq!(
            fs::read(dest_conflict.join("packs/two.pak")).unwrap(),
            player_bytes
        );
        assert!(!state_conflict.join("installed.json").exists());
    }

    #[test]
    fn leftover_stage_sweep_removes_only_own_stage_and_never_follows_links() {
        let temp = TempDir::new("sweep-stage");
        let state = temp.path().join("state");
        let outside = temp.path().join("outside-target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), b"never-delete-me").unwrap();

        // 1. `.hub-stage` containing nested files and a link to `outside` is removed cleanly while
        //    sibling files/folders and `outside/precious.txt` remain untouched.
        let stage = state.join(HUB_STAGE_DIR);
        fs::create_dir_all(stage.join("nested")).unwrap();
        fs::write(stage.join("nested/stale.part"), b"stale").unwrap();
        fs::create_dir_all(state.join("parts")).unwrap();
        fs::write(state.join("parts/keep.part"), b"keep-part").unwrap();
        fs::create_dir_all(state.join(".other-stage")).unwrap();
        fs::write(state.join(".other-stage/keep.txt"), b"keep-other").unwrap();
        fs::write(state.join("keep-root.json"), b"{}").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, stage.join("escape-dir")).unwrap();
            std::os::unix::fs::symlink(outside.join("precious.txt"), stage.join("escape-file"))
                .unwrap();
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(stage.join("escape-dir"))
                .arg(&outside)
                .output();
        }

        assert!(sweep_hub_stage(&state).unwrap());
        assert!(!stage.exists());
        assert!(!sweep_hub_stage(&state).unwrap());
        assert_eq!(
            fs::read(outside.join("precious.txt")).unwrap(),
            b"never-delete-me"
        );
        assert_eq!(
            fs::read(state.join("parts/keep.part")).unwrap(),
            b"keep-part"
        );
        assert_eq!(
            fs::read(state.join(".other-stage/keep.txt")).unwrap(),
            b"keep-other"
        );
        assert_eq!(fs::read(state.join("keep-root.json")).unwrap(), b"{}");

        // 2. When `.hub-stage` itself is a symlink / Windows junction pointing at `outside`,
        //    `sweep_hub_stage` refuses to follow it and leaves `outside` untouched.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &stage).unwrap();
            assert!(!sweep_hub_stage(&state).unwrap());
            assert_eq!(
                fs::read(outside.join("precious.txt")).unwrap(),
                b"never-delete-me"
            );
        }
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&stage)
                .arg(&outside)
                .output()
                .unwrap();
            if made.status.success() {
                assert!(!sweep_hub_stage(&state).unwrap());
                assert_eq!(
                    fs::read(outside.join("precious.txt")).unwrap(),
                    b"never-delete-me"
                );
            }
        }
    }
}

mod files_installed_have {
    // SPDX-License-Identifier: MIT
    // Integration tests for #525: a pull inspects `dest` read-only via `fsx::Dir` and includes
    // already-installed matching manifest entries in the have-list sent to the hub, so unchanged
    // trees transfer zero file bytes, updates transfer only changed files, same-size wrong-hash
    // files are never skipped, and cancelling after the have-list leaves `dest` completely
    // untouched.

    use save_relay::gamefiles::{HostOs, State};
    use save_relay::hub::publish::publish;
    use save_relay::hub::{
        pull_files, serve_files, FilesWire, MemoryHubStream, Peer, PullOptions, Stream, CHUNK_SIZE,
    };
    use save_relay::Error;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    const APP: &str = "demo-game";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "save-relay-hub-files-have-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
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

    struct CountingStream<S> {
        inner: S,
        written: usize,
    }

    impl<S> CountingStream<S> {
        fn new(inner: S) -> Self {
            Self { inner, written: 0 }
        }
    }

    impl<S: Read> Read for CountingStream<S> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl<S: Write> Write for CountingStream<S> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = self.inner.write(buf)?;
            self.written += n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl<S: Stream> Stream for CountingStream<S> {}

    fn target_os() -> HostOs {
        HostOs::current().unwrap_or(HostOs::Linux)
    }

    fn test_key(seed: u8) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = seed.wrapping_add((i as u8).wrapping_mul(19));
        }
        out
    }

    fn publish_build(
        builds_root: &Path,
        src_root: &Path,
        os: HostOs,
        build_id: Option<&str>,
        files: &[(&str, &[u8])],
    ) {
        let _ = fs::remove_dir_all(src_root);
        fs::create_dir_all(src_root).unwrap();
        for (rel, body) in files {
            let dst = src_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(dst, body).unwrap();
        }
        publish(builds_root, APP, os, src_root, build_id).unwrap();
    }

    fn snapshot_tree(root: &Path) -> BTreeMap<String, (Vec<u8>, u64)> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, (Vec<u8>, u64)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if meta.is_dir() {
                    walk(base, &path, out);
                } else {
                    #[cfg(unix)]
                    let id = {
                        use std::os::unix::fs::MetadataExt;
                        meta.ino()
                    };
                    #[cfg(not(unix))]
                    let id = meta.len();
                    out.insert(rel, (fs::read(&path).unwrap(), id));
                }
            }
        }
        let mut out = BTreeMap::new();
        if root.exists() {
            walk(root, root, &mut out);
        }
        out
    }

    #[test]
    fn second_pull_of_unchanged_tree_sends_zero_file_bytes() {
        let temp = TempDir::new("unchanged-zero");
        let os = target_os();
        let peer = Peer::new("paired", &test_key(0x81));
        let wire = FilesWire::for_app(APP);
        let builds_root = temp.path().join("hub-store");
        let src_dir = temp.path().join("src");

        let big: Vec<u8> = (0..(CHUNK_SIZE * 2 + 411))
            .map(|i| (i % 241) as u8)
            .collect();
        publish_build(
            &builds_root,
            &src_dir,
            os,
            Some("v1"),
            &[
                ("assets/world.pak", &big),
                ("boot/init.cfg", b"boot=1\n"),
                ("shaders/main.spv", &[0x55; 4096]),
            ],
        );

        let dest = temp.path().join("dest");
        let state = temp.path().join("state");

        // First pull downloads all three files.
        {
            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                let out = pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts)
                    .unwrap()
                    .into_report();
                assert_eq!(out.downloaded_files, 3);
                assert_eq!(out.skipped_files, 0);
                worker.join().unwrap().unwrap();
            });
        }

        let before = snapshot_tree(&dest);

        // Second pull of the unchanged tree sends 0 file bytes (< 4096 wire bytes total) and needs
        // 0 bytes of free space.
        let (server_raw, mut client) = MemoryHubStream::pair();
        let (report, hub_written) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut counted = CountingStream::new(server_raw);
                serve_files(&mut counted, &wire, &peer, &builds_root, APP, os).unwrap();
                counted.written
            });
            let cancel = AtomicBool::new(false);
            let mut ticks = Vec::new();
            let mut record = |done, total| ticks.push((done, total));
            let mut opts = PullOptions::new(&cancel, &mut record);
            opts.engine.free_space = Some(Arc::new(|| Some(0)));
            let out = pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts)
                .unwrap()
                .into_report();
            assert_eq!(ticks.len(), 1);
            assert_eq!(ticks[0].0, ticks[0].1);
            let written = worker.join().unwrap();
            (out, written)
        });

        assert_eq!(report.progress.state, State::Complete);
        assert_eq!(report.downloaded_files, 0);
        assert_eq!(report.skipped_files, 3);
        assert_eq!(report.bytes_fetched, 0);
        assert!(
            hub_written < 4096,
            "unchanged second pull sent {hub_written} bytes, expected < 4096"
        );
        assert_eq!(snapshot_tree(&dest), before);
    }

    #[test]
    fn when_one_file_changes_on_hub_only_changed_file_is_sent_and_updated_via_353() {
        let temp = TempDir::new("one-changed");
        let os = target_os();
        let peer = Peer::new("paired", &test_key(0x82));
        let wire = FilesWire::for_app(APP);
        let builds_root = temp.path().join("hub-store");
        let src_dir = temp.path().join("src");

        let keep_big: Vec<u8> = (0..(CHUNK_SIZE * 2 + 900))
            .map(|i| (i % 239) as u8)
            .collect();
        let keep_small = b"unchanged-table".to_vec();
        let old_patch = vec![0x10u8; 1500];
        let new_patch = vec![0x20u8; 2400];

        publish_build(
            &builds_root,
            &src_dir,
            os,
            Some("v1"),
            &[
                ("assets/huge.pak", &keep_big),
                ("cfg/table.bin", &keep_small),
                ("packs/patch.pak", &old_patch),
                ("packs/obsolete.old", b"retire-in-v2"),
            ],
        );

        let dest = temp.path().join("dest");
        let state = temp.path().join("state");

        {
            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts).unwrap();
                worker.join().unwrap().unwrap();
            });
        }

        let before_v2 = snapshot_tree(&dest);

        // Publish v2: `assets/huge.pak` and `cfg/table.bin` are unchanged, `packs/patch.pak`
        // changed, and `packs/obsolete.old` is retired.
        publish_build(
            &builds_root,
            &src_dir,
            os,
            Some("v2"),
            &[
                ("assets/huge.pak", &keep_big),
                ("cfg/table.bin", &keep_small),
                ("packs/patch.pak", &new_patch),
            ],
        );

        let (server_raw, mut client) = MemoryHubStream::pair();
        let (report, hub_written) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut counted = CountingStream::new(server_raw);
                serve_files(&mut counted, &wire, &peer, &builds_root, APP, os).unwrap();
                counted.written
            });
            let cancel = AtomicBool::new(false);
            let mut noop = |_, _| {};
            let mut opts = PullOptions::new(&cancel, &mut noop);
            let out = pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts)
                .unwrap()
                .into_report();
            let written = worker.join().unwrap();
            (out, written)
        });

        assert_eq!(report.progress.state, State::Complete);
        assert_eq!(report.build_id.as_deref(), Some("v2"));
        assert_eq!(report.skipped_files, 2);
        assert_eq!(report.downloaded_files, 1);
        assert_eq!(report.bytes_fetched, new_patch.len() as u64);
        assert!(
            hub_written < new_patch.len() + 4096,
            "hub sent {hub_written} bytes, expected only changed file (< {})",
            new_patch.len() + 4096
        );

        let after_v2 = snapshot_tree(&dest);
        assert_eq!(after_v2["assets/huge.pak"], before_v2["assets/huge.pak"]);
        assert_eq!(after_v2["cfg/table.bin"], before_v2["cfg/table.bin"]);
        assert_eq!(after_v2["packs/patch.pak"].0, new_patch);
        assert!(!dest.join("packs/obsolete.old").exists());
    }

    #[test]
    fn same_size_installed_file_with_wrong_sha256_is_never_marked_have() {
        let temp = TempDir::new("same-size-wrong-sha");
        let os = target_os();
        let peer = Peer::new("paired", &test_key(0x83));
        let wire = FilesWire::for_app(APP);

        let v1_bytes = b"SAME_LEN_32_BYTES_VERSION_ONE!!!";
        let v2_bytes = b"SAME_LEN_32_BYTES_VERSION_TWO!!!";
        let player_bytes = b"SAME_LEN_32_BYTES_PLAYER_EDIT!!!";
        assert_eq!(v1_bytes.len(), v2_bytes.len());
        assert_eq!(v1_bytes.len(), player_bytes.len());

        // 1. Recorded unmodified v1 file at the same size as v2: NOT in have-list, fetched and
        //    cleanly replaced via #353.
        let builds_root = temp.path().join("hub-store");
        let src_dir = temp.path().join("src");
        publish_build(
            &builds_root,
            &src_dir,
            os,
            Some("v1"),
            &[("core/data.bin", v1_bytes)],
        );

        let dest = temp.path().join("dest");
        let state = temp.path().join("state");
        {
            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts).unwrap();
                worker.join().unwrap().unwrap();
            });
        }

        publish_build(
            &builds_root,
            &src_dir,
            os,
            Some("v2"),
            &[("core/data.bin", v2_bytes)],
        );
        {
            let (server, mut client) = MemoryHubStream::pair();
            let report = thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                let out = pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts)
                    .unwrap()
                    .into_report();
                worker.join().unwrap().unwrap();
                out
            });
            assert_eq!(report.skipped_files, 0);
            assert_eq!(report.downloaded_files, 1);
            assert_eq!(report.bytes_fetched, v2_bytes.len() as u64);
            assert_eq!(fs::read(dest.join("core/data.bin")).unwrap(), v2_bytes);
        }

        // 2. Player edits the installed file in place to another 32-byte payload and hub publishes
        //    v3 (or re-serves v2): NOT in have-list, fails with `destination_conflict`, and leaves
        //    the player's edited bytes untouched!
        fs::write(dest.join("core/data.bin"), player_bytes).unwrap();
        let v3_bytes = b"SAME_LEN_32_BYTES_VERSION_THREE!";
        publish_build(
            &builds_root,
            &src_dir,
            os,
            Some("v3"),
            &[("core/data.bin", v3_bytes)],
        );
        {
            let (server, mut client) = MemoryHubStream::pair();
            let err = thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                let err = pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts)
                    .unwrap_err();
                worker.join().unwrap().unwrap();
                err
            });
            assert!(matches!(err, Error::DestinationConflict(_)), "{err:?}");
            assert_eq!(err.code(), "destination_conflict");
            assert_eq!(fs::read(dest.join("core/data.bin")).unwrap(), player_bytes);
        }

        // 3. Fresh unowned destination holding a same-size wrong-SHA-256 file (and no
        //    `installed.json`) also never marks it have and fails with `destination_conflict`.
        let unowned_dest = temp.path().join("unowned-dest");
        let unowned_state = temp.path().join("unowned-state");
        fs::create_dir_all(unowned_dest.join("core")).unwrap();
        fs::write(unowned_dest.join("core/data.bin"), player_bytes).unwrap();
        {
            let (server, mut client) = MemoryHubStream::pair();
            let err = thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                let err = pull_files(
                    &mut client,
                    &wire,
                    &peer,
                    APP,
                    os,
                    &unowned_dest,
                    &unowned_state,
                    &mut opts,
                )
                .unwrap_err();
                worker.join().unwrap().unwrap();
                err
            });
            assert!(matches!(err, Error::DestinationConflict(_)), "{err:?}");
            assert_eq!(err.code(), "destination_conflict");
            assert_eq!(
                fs::read(unowned_dest.join("core/data.bin")).unwrap(),
                player_bytes
            );
        }
    }

    #[test]
    fn cancel_right_after_have_list_leaves_dest_untouched() {
        let temp = TempDir::new("cancel-after-have");
        let os = target_os();
        let peer = Peer::new("paired", &test_key(0x84));
        let wire = FilesWire::for_app(APP);
        let builds_root = temp.path().join("hub-store");
        let src_dir = temp.path().join("src");

        publish_build(
            &builds_root,
            &src_dir,
            os,
            Some("v1"),
            &[
                ("keep/same.pak", &[0xAA; 2048]),
                ("change/mod.pak", b"old-v1-bytes"),
            ],
        );

        let dest = temp.path().join("dest");
        let state = temp.path().join("state");
        {
            let (server, mut client) = MemoryHubStream::pair();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let mut server = server;
                    serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
                });
                let cancel = AtomicBool::new(false);
                let mut noop = |_, _| {};
                let mut opts = PullOptions::new(&cancel, &mut noop);
                pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts).unwrap();
                worker.join().unwrap().unwrap();
            });
        }

        publish_build(
            &builds_root,
            &src_dir,
            os,
            Some("v2"),
            &[
                ("keep/same.pak", &[0xAA; 2048]),
                ("change/mod.pak", &[0xBB; CHUNK_SIZE + 100]),
                ("added/new.pak", b"brand-new"),
            ],
        );

        let snapshot_before = snapshot_tree(&dest);
        let cancel = AtomicBool::new(false);
        let (server, mut client) = MemoryHubStream::pair();
        let outcome = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut server = server;
                serve_files(&mut server, &wire, &peer, &builds_root, APP, os)
            });
            // The initial progress callback runs immediately after `have_aad` is sent to the hub
            // and before any missing file `.part` is opened or any chunk is read.
            let mut on_progress = |_done: u64, _total: u64| {
                cancel.store(true, Ordering::SeqCst);
            };
            let mut opts = PullOptions::new(&cancel, &mut on_progress);
            let out =
                pull_files(&mut client, &wire, &peer, APP, os, &dest, &state, &mut opts).unwrap();
            drop(client);
            let _ = worker.join().unwrap();
            out
        });

        assert!(outcome.is_cancelled());
        let report = outcome.into_report();
        assert_eq!(report.progress.state, State::Cancelled);
        assert_eq!(report.skipped_files, 1);
        assert_eq!(report.downloaded_files, 0);
        assert_eq!(report.bytes_fetched, 0);
        assert_eq!(snapshot_tree(&dest), snapshot_before);
    }
}
