//! Pairing version 3 (#542): the hub answers first, so a Back on the device after the owner
//! accepted records nothing on either side, and every mix with version 2 still pairs.
#![cfg(feature = "hub")]

use save_relay::creds::{hub_account, CredentialStore, MemoryStore};
use save_relay::gamefiles::HostOs;
use save_relay::hub::{
    pair_device_in, pair_hub_in, pairing_key, serve_pair, serve_request, Clock, DeviceAttempt,
    DevicePairing, HostConfig, HubHost, HubPeers, MemoryHubStream, PairFailure, PairWire,
    PairingSession, Peer, RequestHandler, RouteWire, Stream, TcpHubStream, HUB_FILE, PAIR_WAIT,
    REQUEST_TIMEOUT, SAVE_RELAY_MAGIC,
};
use save_relay::{Error, Result};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const APP: &str = "example-game";

/// Offsets in the hub's stream: version 0..8, status 8, commitment 9..41, key and nonce
/// 41..105, hub-accept 105..138. In the device's: version and offer 0..72, device-accept
/// 72..105.
const HUB_ANSWER: usize = 105;
const DEVICE_ANSWER: usize = 72;
const ANSWER: usize = 33;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Folders(PathBuf);

impl Folders {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hub-pair-v3-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn side(&self, name: &str) -> Side {
        Side {
            dir: self.0.join(name),
            store: Arc::new(MemoryStore::new()),
        }
    }
}

impl Drop for Folders {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Side {
    dir: PathBuf,
    store: Arc<MemoryStore>,
}

impl Side {
    fn peers(&self) -> HubPeers<'_> {
        HubPeers {
            hub_dir: &self.dir,
            store: &*self.store,
            app: APP,
        }
    }

    fn key(&self, name: &str) -> [u8; 32] {
        *pairing_key(&self.dir, &*self.store, APP, name).unwrap()
    }

    /// No name, no key, no remembered hub.
    fn assert_nothing(&self, name: &str) {
        assert!(!self.dir.join("peers.json").exists());
        assert!(!self.dir.join(HUB_FILE).exists());
        assert!(pairing_key(&self.dir, &*self.store, APP, name).is_err());
    }
}

fn v2() -> PairWire {
    PairWire::new(SAVE_RELAY_MAGIC, format!("save-relay/{APP}/hub/pair/v2"))
}

fn v3() -> PairWire {
    PairWire::for_app(APP).v3().unwrap()
}

fn failed(failure: PairFailure) -> Error {
    Error::Pairing(failure)
}

#[derive(Clone)]
struct FakeClock(Arc<Mutex<Instant>>);

impl FakeClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

/// Watches one side's bytes: what it wrote and read, with an edit of what it writes and a call
/// once each count is reached.
struct Tap<T> {
    inner: T,
    read: usize,
    written: usize,
    edit: Box<dyn FnMut(usize, u8) -> u8 + Send>,
    on_read: Box<dyn FnMut(usize) + Send>,
    on_flush: Box<dyn FnMut(usize) + Send>,
    sent: Arc<Mutex<Vec<u8>>>,
}

impl<T> Tap<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            read: 0,
            written: 0,
            edit: Box::new(|_, byte| byte),
            on_read: Box::new(|_| {}),
            on_flush: Box::new(|_| {}),
            sent: Arc::default(),
        }
    }
}

impl<T: Read> Read for Tap<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.read += read;
        (self.on_read)(self.read);
        Ok(read)
    }
}

impl<T: Write> Write for Tap<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let out: Vec<u8> = buf
            .iter()
            .enumerate()
            .map(|(i, &byte)| (self.edit)(self.written + i, byte))
            .collect();
        self.inner.write_all(&out)?;
        self.written += out.len();
        self.sent.lock().unwrap().extend_from_slice(&out);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()?;
        (self.on_flush)(self.written);
        Ok(())
    }
}

impl<T: Stream> Stream for Tap<T> {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }

    fn read_timeout(&self) -> io::Result<Option<Duration>> {
        self.inner.read_timeout()
    }

    fn can_time_out(&self) -> bool {
        self.inner.can_time_out()
    }
}

/// A stream that cannot time out: the trait's defaults.
struct NoTimeout(MemoryHubStream);

impl Read for NoTimeout {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for NoTimeout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Stream for NoTimeout {}

/// Wait until the hub shows digits.
fn waiting<C: Clock>(session: &Mutex<PairingSession<C>>) -> (u64, String) {
    let start = Instant::now();
    loop {
        if let Some(waiting) = session.lock().unwrap().waiting() {
            return (waiting.id, waiting.digits);
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no digits");
        thread::sleep(Duration::from_millis(2));
    }
}

fn answer<C: Clock>(session: &Mutex<PairingSession<C>>, accept: bool) {
    let (id, _) = waiting(session);
    assert!(session.lock().unwrap().answer(id, accept));
}

#[test]
fn version_3_has_its_own_label_and_an_apps_own_wire_has_none() {
    let wire = PairWire::for_app(APP);
    assert_eq!(wire.label(), "save-relay/example-game/hub/pair/v2");
    assert_eq!(v3().label(), "save-relay/example-game/hub/pair/v3");
    assert!(v3().v3().is_none());
    assert!(PairWire::new(*b"ACNHPAR", "acnh-universal/hub/pair/v2")
        .v3()
        .is_none());
    assert_eq!(
        PairWire::new(*b"ACNHPAR", "a/v2")
            .with_v3("a/v3")
            .v3()
            .unwrap()
            .label(),
        "a/v3"
    );
}

#[test]
fn both_screens_agree_and_the_hub_answers_before_the_device() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let session = Mutex::new(PairingSession::new());
    let order = Arc::new(Mutex::new(Vec::new()));
    let (left, right) = MemoryHubStream::pair();
    let (mut left, mut right) = (Tap::new(left), Tap::new(right));
    // Noted as each first byte goes out, before the other side can have read it.
    let seen = Arc::clone(&order);
    left.edit = Box::new(move |at, byte| {
        if at == DEVICE_ANSWER {
            seen.lock().unwrap().push("device-accept");
        }
        byte
    });
    let seen = Arc::clone(&order);
    right.edit = Box::new(move |at, byte| {
        if at == HUB_ANSWER {
            seen.lock().unwrap().push("hub-accept");
        }
        byte
    });
    let digits = thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let owner = scope.spawn(|| {
            let (id, digits) = waiting(&session);
            assert!(session.lock().unwrap().answer(id, true));
            digits
        });
        let mut shown = String::new();
        pair_device_in(&mut left, &v3(), "hub", &device.peers(), &mut |digits| {
            shown = digits.into();
            true
        })
        .unwrap();
        hub_side.join().unwrap().unwrap();
        assert_eq!(owner.join().unwrap(), shown);
        shown
    });
    assert_eq!(digits.len(), 6);
    assert_eq!(device.key("hub"), hub.key("client"));
    assert_eq!(*order.lock().unwrap(), ["hub-accept", "device-accept"]);
}

#[test]
fn back_after_the_hub_accepted_records_nothing_on_either_side() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let session = Mutex::new(PairingSession::new());
    let cancel = Arc::new(AtomicBool::new(false));
    let (left, mut right) = MemoryHubStream::pair();
    let mut left = Tap::new(left);
    // Back arrives exactly when the whole hub-accept has been read, so it has been sent.
    let back = Arc::clone(&cancel);
    left.on_read = Box::new(move |read| {
        if read == HUB_ANSWER + ANSWER {
            back.store(true, Ordering::SeqCst);
        }
    });
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
        answer(&session, true);
        let result = attempt.finish(&mut left, true, "hub", &device.peers(), &|| {
            cancel.load(Ordering::SeqCst)
        });
        assert_eq!(result.unwrap_err(), failed(PairFailure::Cancelled));
        assert_eq!(
            hub_side.join().unwrap().unwrap_err(),
            failed(PairFailure::Mismatch)
        );
    });
    device.assert_nothing("hub");
    hub.assert_nothing("client");
}

#[test]
fn back_over_tcp_through_the_routed_pairing_leaves_no_record_and_no_remembered_hub() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let session = Mutex::new(PairingSession::new());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, hub_accept_sent) = mpsc::channel();
    let route = RouteWire::for_app(APP);
    thread::scope(|scope| {
        let hub_side = scope.spawn(|| {
            let (accepted, _) = listener.accept().unwrap();
            let mut stream = Tap::new(TcpHubStream::from_stream(accepted).unwrap());
            stream.on_flush = Box::new(move |written| {
                if written == HUB_ANSWER + ANSWER {
                    sent.send(()).unwrap();
                }
            });
            let mut handler = Hub {
                wire: PairWire::for_app(APP),
                session: &session,
                peers: hub.peers(),
            };
            serve_request(&mut stream, &route, &hub.peers(), &mut handler)
        });
        let pairing = DevicePairing::connect(
            address,
            &route,
            &PairWire::for_app(APP),
            "client",
            HostOs::Linux,
        )
        .unwrap();
        let asked = AtomicBool::new(false);
        let result = pairing.finish_with_cancel(true, "hub", &device.peers(), &|| {
            if !asked.swap(true, Ordering::SeqCst) {
                // The first look, before anything: the owner accepts now.
                answer(&session, true);
                return false;
            }
            // Every later look comes after the hub-accept was sent.
            hub_accept_sent
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            true
        });
        assert_eq!(result.unwrap_err(), failed(PairFailure::Cancelled));
        assert_eq!(
            hub_side.join().unwrap().unwrap_err(),
            failed(PairFailure::Mismatch)
        );
    });
    device.assert_nothing("hub");
    hub.assert_nothing("client");
}

#[test]
fn a_device_that_closes_after_the_owner_accepted_leaves_no_hub_record() {
    let folders = Folders::new();
    let hub = folders.side("hub");
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
        answer(&session, true);
        let mut hub_accept = [0u8; ANSWER];
        left.read_exact(&mut hub_accept).unwrap();
        drop(attempt);
        drop(left);
        assert!(hub_side.join().unwrap().is_err());
    });
    hub.assert_nothing("client");
}

#[test]
fn an_answer_before_the_hub_accept_is_refused() {
    for byte in [0u8, 1] {
        let folders = Folders::new();
        let hub = folders.side("hub");
        let session = Mutex::new(PairingSession::new());
        let (mut left, mut right) = MemoryHubStream::pair();
        thread::scope(|scope| {
            let hub_side =
                scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
            let _attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
            // The owner has not answered: the hub ends the attempt by itself.
            left.write_all(&[byte; ANSWER]).unwrap();
            assert_eq!(
                hub_side.join().unwrap().unwrap_err(),
                failed(PairFailure::Mismatch)
            );
            let mut refusal = [9u8; ANSWER];
            left.read_exact(&mut refusal).unwrap();
            assert_eq!(refusal, [0; ANSWER]);
        });
        hub.assert_nothing("client");
    }
}

#[test]
fn the_owner_refusing_records_nothing_on_either_side() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
        answer(&session, false);
        let result = attempt.finish(&mut left, true, "hub", &device.peers(), &|| false);
        assert_eq!(result.unwrap_err(), failed(PairFailure::Mismatch));
        assert_eq!(
            hub_side.join().unwrap().unwrap_err(),
            failed(PairFailure::Mismatch)
        );
    });
    device.assert_nothing("hub");
    hub.assert_nothing("client");
}

#[test]
fn expiry_on_either_side_records_nothing() {
    let past = PAIR_WAIT + Duration::from_secs(1);
    // The hub's owner never answers.
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let clock = FakeClock::new();
    let session = Mutex::new(PairingSession::with_clock(clock.clone()));
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
        waiting(&session);
        clock.advance(past);
        assert_eq!(
            hub_side.join().unwrap().unwrap_err(),
            failed(PairFailure::TimedOut)
        );
        let result = attempt.finish(&mut left, true, "hub", &device.peers(), &|| false);
        assert_eq!(result.unwrap_err(), failed(PairFailure::Mismatch));
    });
    device.assert_nothing("hub");
    hub.assert_nothing("client");

    // The device's own wait runs out while it waits for the hub-accept.
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let session = Mutex::new(PairingSession::new());
    let clock = FakeClock::new();
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let attempt =
            DeviceAttempt::begin_with(&mut left, &v3(), v3().context(), clock.clone()).unwrap();
        waiting(&session);
        let looks = AtomicUsize::new(0);
        let result = attempt.finish(&mut left, true, "hub", &device.peers(), &|| {
            // Not before the first look: that one is made before the wait.
            if looks.fetch_add(1, Ordering::SeqCst) == 1 {
                clock.advance(past);
            }
            false
        });
        assert_eq!(result.unwrap_err(), failed(PairFailure::TimedOut));
        assert_eq!(
            hub_side.join().unwrap().unwrap_err(),
            failed(PairFailure::Mismatch)
        );
    });
    device.assert_nothing("hub");
    hub.assert_nothing("client");
}

#[test]
fn a_device_that_accepts_at_its_deadline_is_still_recorded_within_the_grace() {
    for (late, recorded) in [(1, true), (60, false)] {
        let folders = Folders::new();
        let (device, hub) = (folders.side("device"), folders.side("hub"));
        let clock = FakeClock::new();
        let session = Mutex::new(PairingSession::with_clock(clock.clone()));
        let (left, right) = MemoryHubStream::pair();
        let (mut left, mut right) = (Tap::new(left), Tap::new(right));
        let (refused, hub_refused) = mpsc::channel();
        right.on_flush = Box::new(move |written| {
            if written == HUB_ANSWER + 2 * ANSWER {
                let _ = refused.send(());
            }
        });
        // The hub's clock passes its deadline once the device has the hub-accept, before it
        // sends its own Accept. The hub's wait must still be running for that Accept.
        let hub_clock = clock.clone();
        left.on_read = Box::new(move |read| {
            if read == HUB_ANSWER + ANSWER {
                hub_clock.advance(PAIR_WAIT + Duration::from_secs(late));
                if late > 1 {
                    // Long past: the hub gives up, and says so, before the device goes on.
                    hub_refused.recv_timeout(Duration::from_secs(10)).unwrap();
                }
            }
        });
        thread::scope(|scope| {
            let hub_side =
                scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
            let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
            answer(&session, true);
            let _ = attempt.finish(&mut left, true, "hub", &device.peers(), &|| false);
            let on_hub = hub_side.join().unwrap();
            if recorded {
                on_hub.unwrap();
            } else {
                assert_eq!(on_hub.unwrap_err(), failed(PairFailure::TimedOut));
            }
        });
        assert_eq!(hub.dir.join("peers.json").exists(), recorded);
        // The documented limit: the device had already sent its Accept, so it records either way.
        assert!(device.dir.join("peers.json").exists());
    }
}

#[test]
fn a_hub_that_cannot_store_leaves_a_record_on_the_device_only() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    // A file where the hub's folder should be.
    fs::write(&hub.dir, b"").unwrap();
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
        answer(&session, true);
        attempt
            .finish(&mut left, true, "hub", &device.peers(), &|| false)
            .unwrap();
        assert!(hub_side.join().unwrap().is_err());
    });
    device.key("hub");
    assert!(pairing_key(&hub.dir, &*hub.store, APP, "client").is_err());
}

#[test]
fn forged_and_replayed_answers_are_refused() {
    // Run one good pairing and keep both answers.
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let session = Mutex::new(PairingSession::new());
    let (left, right) = MemoryHubStream::pair();
    let (mut left, mut right) = (Tap::new(left), Tap::new(right));
    let (from_device, from_hub) = (Arc::clone(&left.sent), Arc::clone(&right.sent));
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
        answer(&session, true);
        attempt
            .finish(&mut left, true, "hub", &device.peers(), &|| false)
            .unwrap();
        hub_side.join().unwrap().unwrap();
    });
    let old_device = from_device.lock().unwrap()[DEVICE_ANSWER..].to_vec();
    let old_hub = from_hub.lock().unwrap()[HUB_ANSWER..].to_vec();
    assert_eq!((old_device.len(), old_hub.len()), (ANSWER, ANSWER));

    // A forged or replayed hub-accept: the device records nothing, and so neither does the hub.
    for replay in [None, Some(old_hub)] {
        let folders = Folders::new();
        let (device, hub) = (folders.side("device"), folders.side("hub"));
        let session = Mutex::new(PairingSession::new());
        let (mut left, right) = MemoryHubStream::pair();
        let mut right = Tap::new(right);
        right.edit = Box::new(move |at, byte| match &replay {
            _ if !(HUB_ANSWER..HUB_ANSWER + ANSWER).contains(&at) => byte,
            Some(old) => old[at - HUB_ANSWER],
            None if at == HUB_ANSWER + 7 => byte ^ 1,
            None => byte,
        });
        thread::scope(|scope| {
            let hub_side =
                scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
            let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
            answer(&session, true);
            let result = attempt.finish(&mut left, true, "hub", &device.peers(), &|| false);
            assert_eq!(result.unwrap_err(), failed(PairFailure::Mismatch));
            assert!(hub_side.join().unwrap().is_err());
        });
        device.assert_nothing("hub");
        hub.assert_nothing("client");
    }

    // A forged or replayed device-accept: the hub records nothing. The device had sent its own
    // and recorded: the documented limit of a last message that does not arrive.
    for replay in [None, Some(old_device)] {
        let folders = Folders::new();
        let (device, hub) = (folders.side("device"), folders.side("hub"));
        let session = Mutex::new(PairingSession::new());
        let (left, mut right) = MemoryHubStream::pair();
        let mut left = Tap::new(left);
        left.edit = Box::new(move |at, byte| match &replay {
            _ if at < DEVICE_ANSWER => byte,
            Some(old) => old[at - DEVICE_ANSWER],
            None if at == DEVICE_ANSWER + 7 => byte ^ 1,
            None => byte,
        });
        thread::scope(|scope| {
            let hub_side =
                scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
            let attempt = DeviceAttempt::begin(&mut left, &v3()).unwrap();
            answer(&session, true);
            attempt
                .finish(&mut left, true, "hub", &device.peers(), &|| false)
                .unwrap();
            assert_eq!(
                hub_side.join().unwrap().unwrap_err(),
                failed(PairFailure::Mismatch)
            );
        });
        hub.assert_nothing("client");
    }
}

#[test]
fn streams_that_cannot_time_out_still_pair() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let session = Mutex::new(PairingSession::new());
    let (left, right) = MemoryHubStream::pair();
    let (mut left, mut right) = (NoTimeout(left), NoTimeout(right));
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &v3(), &session, "client", &hub.peers()));
        let owner = scope.spawn(|| answer(&session, true));
        pair_device_in(&mut left, &v3(), "hub", &device.peers(), &mut |_| true).unwrap();
        hub_side.join().unwrap().unwrap();
        owner.join().unwrap();
    });
    assert_eq!(device.key("hub"), hub.key("client"));
}

#[test]
fn without_routing_another_version_is_the_update_error_at_once() {
    for (device_wire, hub_wire) in [(v3(), v2()), (v2(), v3())] {
        let folders = Folders::new();
        let (device, hub) = (folders.side("device"), folders.side("hub"));
        let session = Mutex::new(PairingSession::new());
        let (mut left, mut right) = MemoryHubStream::pair();
        thread::scope(|scope| {
            let hub_side = scope
                .spawn(|| pair_hub_in(&mut right, &hub_wire, &session, "client", &hub.peers()));
            let result =
                pair_device_in(&mut left, &device_wire, "hub", &device.peers(), &mut |_| {
                    true
                });
            assert_eq!(result.unwrap_err(), failed(PairFailure::Update));
            drop(left);
            assert!(hub_side.join().unwrap().is_err());
        });
        device.assert_nothing("hub");
        hub.assert_nothing("client");
    }
}

/// A routed pairing hub with both operations.
struct Hub<'a> {
    wire: PairWire,
    session: &'a Mutex<PairingSession>,
    peers: HubPeers<'a>,
}

impl RequestHandler for Hub<'_> {
    fn pair(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
        serve_pair(
            stream,
            &self.wire,
            Some(self.session),
            device,
            target,
            &self.peers,
        )?;
        Ok(())
    }

    fn pair_v3(&mut self, stream: &mut dyn Stream, device: &str, target: HostOs) -> Result<()> {
        let wire = self.wire.v3().unwrap();
        serve_pair(
            stream,
            &wire,
            Some(self.session),
            device,
            target,
            &self.peers,
        )?;
        Ok(())
    }

    fn files(&mut self, _: &mut dyn Stream, _: &Peer, _: HostOs) -> Result<()> {
        unreachable!("this test only pairs")
    }
}

fn host(hub: &Side, wire: PairWire) -> HubHost {
    HubHost::start_with_wires(
        vec![TcpListener::bind("127.0.0.1:0").unwrap()],
        HostConfig {
            app_id: APP.into(),
            name: "hub".into(),
            targets: vec![HostOs::Linux],
            hub_dir: hub.dir.clone(),
            store: Arc::clone(&hub.store) as _,
            files: None,
            pair: true,
            announce: false,
            on_request: None,
        },
        RouteWire::for_app(APP),
        wire,
        REQUEST_TIMEOUT,
    )
    .unwrap()
}

/// One routed attempt against `host`; the owner answers `accept`. The digits both showed.
fn routed(
    host: &HubHost,
    address: SocketAddr,
    device: &Side,
    wire: &PairWire,
    accept: bool,
) -> (Result<()>, String) {
    let pairing = DevicePairing::connect(
        address,
        &RouteWire::for_app(APP),
        wire,
        "client",
        HostOs::Linux,
    )
    .unwrap();
    let digits = pairing.digits().to_string();
    let waiting = host
        .wait_for_pairing(Duration::from_secs(10))
        .expect("the hub shows digits");
    assert_eq!(waiting.digits, digits);
    assert!(host.answer_pairing(waiting.id, accept));
    (pairing.finish(true, "hub", &device.peers()), digits)
}

/// Through `HubHost`, so both of its stream wrappers must say that they can time out.
#[test]
fn a_device_that_leaves_before_the_owner_answers_ends_the_hosts_attempt() {
    for refuses in [true, false] {
        let folders = Folders::new();
        let (device, hub) = (folders.side("device"), folders.side("hub"));
        let host = host(&hub, PairWire::for_app(APP));
        let pairing = DevicePairing::connect(
            host.address(),
            &RouteWire::for_app(APP),
            &PairWire::for_app(APP),
            "client",
            HostOs::Linux,
        )
        .unwrap();
        host.wait_for_pairing(Duration::from_secs(10))
            .expect("the hub shows digits");
        if refuses {
            assert!(pairing.finish(false, "hub", &device.peers()).is_err());
        } else {
            drop(pairing);
        }
        // Far below the two minutes the hub would otherwise wait for its owner.
        let left = Instant::now();
        while host.wait_for_pairing(Duration::ZERO).is_some() {
            assert!(
                left.elapsed() < Duration::from_secs(5),
                "the hub still waits (device refused: {refuses})"
            );
            thread::sleep(Duration::from_millis(5));
        }
        device.assert_nothing("hub");
        assert!(!hub.dir.join(APP).join("peers.json").exists());
        assert!(pairing_key(&hub.dir.join(APP), &*hub.store, APP, "client").is_err());
    }
}

fn hub_key(hub: &Side) -> [u8; 32] {
    *pairing_key(&hub.dir.join(APP), &*hub.store, APP, "client").expect("the hub has recorded")
}

#[test]
fn a_pairing_that_returned_is_already_recorded_on_the_hub() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let session = Mutex::new(PairingSession::new());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let route = RouteWire::for_app(APP);
    thread::scope(|scope| {
        scope.spawn(|| {
            let (accepted, _) = listener.accept().unwrap();
            let mut stream = Tap::new(TcpHubStream::from_stream(accepted).unwrap());
            // A hub slow to act on the device's last message. 17 bytes of routing header come
            // first. The delay only widens the window; nothing is ordered by it.
            stream.on_read = Box::new(|read| {
                if read == 17 + DEVICE_ANSWER + ANSWER {
                    thread::sleep(Duration::from_millis(300));
                }
            });
            let mut handler = Hub {
                wire: PairWire::for_app(APP),
                session: &session,
                peers: hub.peers(),
            };
            serve_request(&mut stream, &route, &hub.peers(), &mut handler).unwrap();
        });
        let pairing = DevicePairing::connect(
            address,
            &route,
            &PairWire::for_app(APP),
            "client",
            HostOs::Linux,
        )
        .unwrap();
        answer(&session, true);
        pairing.finish(true, "hub", &device.peers()).unwrap();
        let stored = hub.store.get(&hub_account(APP, "client")).unwrap();
        assert!(stored.is_some(), "the hub has not stored the key yet");
    });
}

#[test]
fn every_mix_of_versions_pairs_over_loopback() {
    let both = PairWire::for_app(APP);
    for (device_wire, hub_wire) in [
        (both.clone(), both.clone()),
        (both.clone(), v2()),
        (v2(), both.clone()),
    ] {
        let folders = Folders::new();
        let (device, hub) = (folders.side("device"), folders.side("hub"));
        let host = host(&hub, hub_wire);
        let started = Instant::now();
        let (result, _) = routed(&host, host.address(), &device, &device_wire, true);
        result.unwrap();
        assert_eq!(device.key("hub"), hub_key(&hub));
        assert!(started.elapsed() < Duration::from_secs(8));
        host.stop();
    }
}

#[test]
fn a_hub_that_only_knows_version_2_counts_no_failed_attempt() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let host = host(&hub, v2());
    // Two refusals leave the window open; a counted version 3 try would have closed it.
    for _ in 0..2 {
        let (result, _) = routed(
            &host,
            host.address(),
            &device,
            &PairWire::for_app(APP),
            false,
        );
        assert_eq!(result.unwrap_err(), failed(PairFailure::Mismatch));
    }
    routed(
        &host,
        host.address(),
        &device,
        &PairWire::for_app(APP),
        true,
    )
    .0
    .unwrap();
    host.stop();
}

/// Accept one connection, run `serve` on it, and report whether another connection arrived.
fn one_connection(serve: impl FnOnce(std::net::TcpStream) + Send) -> (Result<()>, bool) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(|| serve(listener.accept().unwrap().0));
        let result = DevicePairing::connect(
            address,
            &RouteWire::for_app(APP),
            &PairWire::for_app(APP),
            "client",
            HostOs::Linux,
        )
        .map(drop);
        server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        (result, listener.accept().is_ok())
    })
}

#[test]
fn busy_and_closed_do_not_fall_back_to_version_2() {
    for (status, failure) in [(1u8, PairFailure::Busy), (2, PairFailure::Closed)] {
        let (result, again) = one_connection(|mut stream| {
            // The whole routing header: 11 bytes and "client".
            let mut header = [0u8; 17];
            stream.read_exact(&mut header).unwrap();
            assert_eq!(header[8], 5);
            stream.write_all(&SAVE_RELAY_MAGIC).unwrap();
            stream.write_all(&[3, status]).unwrap();
        });
        assert_eq!(result.unwrap_err(), failed(failure));
        assert!(!again, "no second connection");
    }
}
