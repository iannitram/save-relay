// SPDX-License-Identifier: MIT
// Ported from iannitram/ACNH-Universal at 5d403cb8, crates/core/tests/hub_pair.rs (MIT; see
// NOTICE), whose peers-file cases were adapted from iannitram/totk-universal at 80148e16. Changes
// here: the peers file is in a per-app folder (a plain path), the exchange takes the app's
// `PairWire` (ACNH's here), a failure is a typed `Error::Pairing(PairFailure)`, and the stream is
// `MemoryHubStream`.
#![cfg(feature = "hub")]

use save_relay::creds::{CredentialStore, MemoryStore};
use save_relay::hub::{
    find_peer, pair_device_in, pair_hub_in, pairing_key, read_peers, remove_peer, Clock,
    DeviceAttempt, HubPeers, MemoryHubStream, PairFailure, PairWire, PairingSession, Peer, Stream,
    CODE_LIFETIME, MAX_FAILED_ATTEMPTS, PAIR_WAIT,
};
use save_relay::{Error, Result};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// ACNH-Universal's own values, as ACNH passes them: these cases are its tests, and they check
/// that an app keeping its values keeps its byte layout (the offsets below) and its devices.
static WIRE: std::sync::LazyLock<PairWire> =
    std::sync::LazyLock::new(|| PairWire::new(*b"ACNHPAR", "acnh-universal/hub/pair/v2"));

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Folders(PathBuf);

impl Folders {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hub-pair-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    /// The hub folder and credential store of one side.
    fn dirs(&self, side: &str) -> Side {
        Side {
            dir: self.0.join(side),
            store: MemoryStore::new(),
        }
    }
}

/// The app id the pairing keys are filed under.
const APP: &str = "test-app";

/// One side's hub folder and its own credential store, as two devices have. It reads as its
/// folder where only the path matters.
struct Side {
    dir: PathBuf,
    store: MemoryStore,
}

impl Side {
    fn peers(&self) -> HubPeers<'_> {
        HubPeers {
            hub_dir: &self.dir,
            store: &self.store,
            app: APP,
        }
    }

    /// The names this side remembers.
    fn names(&self) -> Vec<String> {
        read_peers(&self.dir, &self.store, APP).unwrap()
    }

    /// The key this side's store holds for `name`.
    fn key(&self, name: &str) -> [u8; 32] {
        *pairing_key(&self.dir, &self.store, APP, name).unwrap()
    }

    fn find(&self, name: &str) -> Option<Peer> {
        find_peer(&self.dir, &self.store, APP, name).unwrap()
    }

    /// Forget `name`; whether it was remembered.
    fn remove(&self, name: &str) -> bool {
        remove_peer(&self.dir, &self.store, APP, name).unwrap()
    }
}

impl AsRef<Path> for Side {
    fn as_ref(&self) -> &Path {
        &self.dir
    }
}

impl std::ops::Deref for Side {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Folders {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn failed(failure: PairFailure) -> Error {
    Error::Pairing(failure)
}

/// A clock the test moves by hand; the session holds a clone of it.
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

/// A transport that changes the bytes it writes: `edit(offset, byte)` sees each byte with its
/// offset in this side's outgoing stream, and records what went out.
struct Rewrite<T> {
    inner: T,
    written: usize,
    edit: Box<dyn FnMut(usize, u8) -> u8 + Send>,
    sent: Arc<Mutex<Vec<u8>>>,
}

impl<T: Stream> Rewrite<T> {
    fn new(inner: T, edit: impl FnMut(usize, u8) -> u8 + Send + 'static) -> Self {
        Self {
            inner,
            written: 0,
            edit: Box::new(edit),
            sent: Arc::default(),
        }
    }
}

impl<T: Stream> Read for Rewrite<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<T: Stream> Write for Rewrite<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut bytes = buf.to_vec();
        for byte in &mut bytes {
            *byte = (self.edit)(self.written, *byte);
            self.written += 1;
        }
        self.sent.lock().unwrap().extend_from_slice(&bytes);
        self.inner.write_all(&bytes)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Stream> Stream for Rewrite<T> {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }
}

fn unchanged(_: usize, byte: u8) -> u8 {
    byte
}

// Offsets in the hub's stream: version 0..8, status 8, commitment 9..41, key 41..73, nonce
// 73..105, answer 105..138. In the device's: version 0..8, key 8..40, nonce 40..72, answer
// 72..105.
const HUB_COMMIT: usize = 9;
const HUB_KEY: usize = 41;
const HUB_NONCE: usize = 73;
const DEVICE_KEY: usize = 8;
const DEVICE_NONCE: usize = 40;
const DEVICE_ANSWER: usize = 72;

/// Pause the hub just after it receives the MAC'd Accept, before it acts on the owner.
/// Tests can queue Back or a late owner answer without depending on thread scheduling.
struct PauseAfterAccept {
    inner: MemoryHubStream,
    read: usize,
    paused: Option<mpsc::Sender<()>>,
    resume: mpsc::Receiver<()>,
}

impl Read for PauseAfterAccept {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        if let Ok(read) = &result {
            self.read += read;
        }
        let at_accept = result.as_ref().is_ok_and(|read| *read != 0);
        if self.read == DEVICE_ANSWER + 33 && at_accept {
            if let Some(paused) = self.paused.take() {
                paused.send(()).unwrap();
                self.resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
        result
    }
}

impl Write for PauseAfterAccept {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Stream for PauseAfterAccept {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }
}

fn pause_after_accept(
    inner: MemoryHubStream,
) -> (PauseAfterAccept, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (paused, wait) = mpsc::channel();
    let (resume, continued) = mpsc::channel();
    (
        PauseAfterAccept {
            inner,
            read: 0,
            paused: Some(paused),
            resume: continued,
        },
        wait,
        resume,
    )
}

/// A stream that cannot time out: its `set_read_timeout` is the trait's default, which does
/// nothing, so every read blocks until bytes arrive or the other side closes.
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

fn flip(at: usize) -> impl FnMut(usize, u8) -> u8 + Send + 'static {
    move |offset, byte| if offset == at { byte ^ 1 } else { byte }
}

/// What one attempt ended with on both sides, and the digits each side showed.
struct Outcome {
    device: Result<Peer>,
    hub: Result<Peer>,
    device_digits: Option<String>,
    hub_digits: Option<String>,
}

/// One attempt: the device answers `device_accepts` when shown its digits, the hub's owner
/// answers `owner_accepts` (or never, with `None`) when the device waits on the hub.
fn attempt<C: Clock>(
    session: &Mutex<PairingSession<C>>,
    device_dirs: &Side,
    hub_dirs: &Side,
    device_t: &mut (dyn Stream + Send),
    hub_t: &mut (dyn Stream + Send),
    device_accepts: bool,
    owner_accepts: Option<bool>,
) -> Outcome {
    let done = AtomicBool::new(false);
    let seen = Mutex::new(None);
    thread::scope(|scope| {
        let device = scope.spawn(|| {
            let mut shown = None;
            let result = pair_device_in(
                device_t,
                &WIRE,
                "hub",
                &device_dirs.peers(),
                &mut |digits| {
                    shown = Some(digits.to_owned());
                    // Like a person, answer once the hub shows its digits too (or gave up).
                    let start = Instant::now();
                    while seen.lock().unwrap().is_none()
                        && !done.load(Ordering::SeqCst)
                        && start.elapsed() < Duration::from_secs(5)
                    {
                        thread::sleep(Duration::from_millis(2));
                    }
                    device_accepts
                },
            );
            (result, shown)
        });
        let owner = scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                let waiting = session.lock().unwrap().waiting();
                if let Some(waiting) = waiting {
                    *seen.lock().unwrap() = Some(waiting.digits.clone());
                    if let Some(answer) = owner_accepts {
                        session.lock().unwrap().answer(waiting.id, answer);
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(2));
            }
        });
        let hub = pair_hub_in(hub_t, &WIRE, session, "client", &hub_dirs.peers());
        done.store(true, Ordering::SeqCst);
        let (device, device_digits) = device.join().unwrap();
        owner.join().unwrap();
        Outcome {
            device,
            hub,
            device_digits,
            hub_digits: seen.lock().unwrap().take(),
        }
    })
}

fn both_accept(session: &Mutex<PairingSession>, device: &Side, hub: &Side) -> Outcome {
    let (mut left, mut right) = MemoryHubStream::pair();
    attempt(
        session,
        device,
        hub,
        &mut left,
        &mut right,
        true,
        Some(true),
    )
}

fn nothing_written(a: &Path, b: &Path) {
    assert!(!a.join("peers.json").exists());
    assert!(!b.join("peers.json").exists());
}

#[test]
fn both_screens_show_the_same_six_digits_and_both_record_the_same_key() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::new());
    let outcome = both_accept(&session, &device, &hub);
    let digits = outcome.device_digits.unwrap();
    assert_eq!(digits.len(), 6, "leading zeros are kept: {digits}");
    assert!(digits.bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(Some(digits), outcome.hub_digits);
    let (on_device, on_hub) = (outcome.device.unwrap(), outcome.hub.unwrap());
    assert_eq!(on_device.key_hex.len(), 64);
    assert!(device.key("hub") == hub.key("client"), "paired keys differ");
    assert!(device.key("hub") == *on_device.key().unwrap());
    assert!(hub.key("client") == *on_hub.key().unwrap());
    assert_eq!(on_device.device, "hub");
    assert_eq!(on_hub.device, "client");
    assert_eq!(device.names(), ["hub"]);
    assert_eq!(hub.names(), ["client"]);
    assert_eq!(device.find("hub"), Some(on_device));
    assert_eq!(hub.find("client"), Some(on_hub));
    assert!(device.remove("hub"));
    assert!(device.names().is_empty());
    assert!(device.store.get("hub/test-app/hub").unwrap().is_none());
    assert!(!device.remove("hub"));
    assert_eq!(hub.names().len(), 1);
    // A success spends the window; a hub arms a new one.
    assert!(!session.lock().unwrap().is_open());
}

#[test]
fn successful_pairing_keeps_the_existing_message_layout() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::new());
    let (left, right) = MemoryHubStream::pair();
    let mut left = Rewrite::new(left, unchanged);
    let mut right = Rewrite::new(right, unchanged);
    let outcome = attempt(
        &session,
        &device,
        &hub,
        &mut left,
        &mut right,
        true,
        Some(true),
    );
    outcome.device.unwrap();
    outcome.hub.unwrap();
    assert_eq!(left.sent.lock().unwrap().len(), DEVICE_ANSWER + 33);
    assert_eq!(right.sent.lock().unwrap().len(), HUB_NONCE + 32 + 33);
}

#[test]
fn a_stream_that_cannot_time_out_still_completes_a_successful_pairing() {
    // The exchange runs on a thread the test does not join, so a stall fails the test instead
    // of hanging it.
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let folders = Folders::new();
        let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
        let session = Mutex::new(PairingSession::new());
        let (left, right) = MemoryHubStream::pair();
        let mut left = Rewrite::new(NoTimeout(left), unchanged);
        let mut right = Rewrite::new(NoTimeout(right), unchanged);
        let outcome = attempt(
            &session,
            &device,
            &hub,
            &mut left,
            &mut right,
            true,
            Some(true),
        );
        // Each side's key as its store holds it, if it recorded the other.
        let keys = (
            outcome.device.ok().map(|_| device.key("hub")),
            outcome.hub.ok().map(|_| hub.key("client")),
        );
        let sent = (
            left.sent.lock().unwrap().len(),
            right.sent.lock().unwrap().len(),
        );
        let recorded = (device.names(), hub.names());
        let _ = done.send((keys, sent, recorded.0.len(), recorded.1.len()));
    });
    let ((on_device, on_hub), sent, device_peers, hub_peers) = finished
        .recv_timeout(Duration::from_secs(20))
        .expect("pairing stalled on a stream whose read timeout does nothing");
    let on_device = on_device.expect("the device recorded the hub");
    assert!(Some(on_device) == on_hub, "paired keys differ");
    assert_eq!((device_peers, hub_peers), (1, 1));
    // The same bytes as on a stream that times out.
    assert_eq!(sent, (DEVICE_ANSWER + 33, HUB_NONCE + 32 + 33));
}

#[test]
fn pairing_again_replaces_the_remembered_key_with_fresh_digits() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let first = both_accept(&Mutex::new(PairingSession::new()), &device, &hub);
    let second = both_accept(&Mutex::new(PairingSession::new()), &device, &hub);
    let (old, new) = (first.device.unwrap(), second.device.unwrap());
    assert!(
        *old.key().unwrap() != device.key("hub"),
        "pairing reused the old key"
    );
    assert_eq!(device.names(), ["hub"]);
    assert!(hub.key("client") == *new.key().unwrap());
    assert_eq!(device.find("hub"), Some(new));
}

#[test]
fn neither_side_records_before_both_accepts() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let device_side =
            scope.spawn(|| pair_device_in(&mut left, &WIRE, "hub", &device.peers(), &mut |_| true));
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()));
        let waiting = loop {
            if let Some(waiting) = session.lock().unwrap().waiting() {
                break waiting;
            }
            thread::sleep(Duration::from_millis(2));
        };
        // The device has pressed Codes match; the owner has not answered yet.
        thread::sleep(Duration::from_millis(300));
        nothing_written(&device, &hub);
        assert!(!device_side.is_finished() && !hub_side.is_finished());
        assert!(session.lock().unwrap().answer(waiting.id, true));
        device_side.join().unwrap().unwrap();
        hub_side.join().unwrap().unwrap();
    });
    assert_eq!(device.names().len(), 1);
    assert_eq!(hub.names().len(), 1);
}

#[test]
fn the_owner_accepting_first_still_waits_for_the_device() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()));
        let attempt = DeviceAttempt::begin(&mut left, &WIRE).unwrap();
        let waiting = loop {
            if let Some(waiting) = session.lock().unwrap().waiting() {
                break waiting;
            }
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(waiting.digits, attempt.digits());
        assert!(session.lock().unwrap().answer(waiting.id, true));
        thread::sleep(Duration::from_millis(300));
        nothing_written(&device, &hub);
        assert!(!hub_side.is_finished());
        attempt
            .finish(&mut left, true, "hub", &device.peers(), &|| false)
            .unwrap();
        hub_side.join().unwrap().unwrap();
    });
}

#[test]
fn back_on_the_device_ends_the_attempt_on_both_sides_without_writing() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    let outcome = attempt(&session, &device, &hub, &mut left, &mut right, false, None);
    assert_eq!(outcome.device.unwrap_err(), failed(PairFailure::Cancelled));
    assert_eq!(outcome.hub.unwrap_err(), failed(PairFailure::Mismatch));
    nothing_written(&device, &hub);
    // The slot is free again for the next device.
    assert!(session.lock().unwrap().waiting().is_none());
    assert!(both_accept(&session, &device, &hub).hub.is_ok());
}

#[test]
fn back_after_the_device_accepts_and_the_owner_accepts_leaves_only_the_hub_record() {
    // The documented limit of this message order: the owner accepts, then the device's Back
    // arrives after its Accept. The hub reads nothing more after that Accept, so it keeps its
    // record; the device holds no key for the hub, and removing the record clears it. Both with
    // the device's connection still open (the hub's answer is sent) and closed (it is not).
    for keep_connection in [true, false] {
        let folders = Folders::new();
        let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
        let session = Mutex::new(PairingSession::new());
        let (mut left, right) = MemoryHubStream::pair();
        let (mut right, paused, resume) = pause_after_accept(right);
        let cancel = AtomicBool::new(false);
        let (device_dir, cancelled) = (&device, &cancel);
        thread::scope(|scope| {
            let hub_side =
                scope.spawn(|| pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()));
            let attempt = DeviceAttempt::begin(&mut left, &WIRE).unwrap();
            let device_side = scope.spawn(move || {
                let result = attempt.finish(&mut left, true, "hub", &device_dir.peers(), &|| {
                    cancelled.load(Ordering::SeqCst)
                });
                (result, left)
            });
            // The hub holds the device's Accept and has not acted on the owner yet.
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
            let waiting = session.lock().unwrap().waiting().unwrap();
            assert!(session.lock().unwrap().answer(waiting.id, true));
            nothing_written(&device, &hub);
            // Then Back on the device, after its Accept and the owner's.
            cancel.store(true, Ordering::SeqCst);
            let (result, left) = device_side.join().unwrap();
            assert_eq!(result.unwrap_err(), failed(PairFailure::Cancelled));
            let kept = keep_connection.then_some(left);
            resume.send(()).unwrap();
            let on_hub = hub_side.join().unwrap();
            if kept.is_some() {
                assert_eq!(on_hub.unwrap().device, "client");
            } else {
                // Recorded first, then the answer could not be sent.
                assert!(on_hub.is_err());
            }
            drop(kept);
        });
        assert!(!device.join("peers.json").exists());
        assert_eq!(hub.names()[0], "client");
        assert!(hub.remove("client"));
        assert!(hub.names().is_empty());
    }
}

#[test]
fn not_mine_on_the_hub_ends_the_attempt_on_both_sides_without_writing() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    let outcome = attempt(
        &session,
        &device,
        &hub,
        &mut left,
        &mut right,
        true,
        Some(false),
    );
    assert_eq!(outcome.device.unwrap_err(), failed(PairFailure::Mismatch));
    assert_eq!(outcome.hub.unwrap_err(), failed(PairFailure::Mismatch));
    nothing_written(&device, &hub);
}

#[test]
fn an_attempt_without_both_accepts_times_out_after_two_minutes() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let clock = FakeClock::new();
    let session = Mutex::new(PairingSession::with_clock(clock.clone()));
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let device_side =
            scope.spawn(|| pair_device_in(&mut left, &WIRE, "hub", &device.peers(), &mut |_| true));
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()));
        while session.lock().unwrap().waiting().is_none() {
            thread::sleep(Duration::from_millis(2));
        }
        clock.advance(PAIR_WAIT - Duration::from_secs(1));
        thread::sleep(Duration::from_millis(200));
        assert!(!hub_side.is_finished(), "gave up before two minutes");
        clock.advance(Duration::from_secs(1));
        assert_eq!(
            hub_side.join().unwrap().unwrap_err(),
            failed(PairFailure::TimedOut)
        );
        assert_eq!(
            device_side.join().unwrap().unwrap_err(),
            failed(PairFailure::Mismatch)
        );
    });
    nothing_written(&device, &hub);
}

#[test]
fn an_owner_accept_after_the_deadline_cannot_record_an_expired_attempt() {
    // Both exactly at the deadline and after it, Accept arrives between hub polls.
    for late in [Duration::ZERO, Duration::from_secs(1)] {
        let folders = Folders::new();
        let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
        let clock = FakeClock::new();
        let session = Mutex::new(PairingSession::with_clock(clock.clone()));
        let (mut left, right) = MemoryHubStream::pair();
        let (mut right, paused, resume) = pause_after_accept(right);
        thread::scope(|scope| {
            let hub_side =
                scope.spawn(|| pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()));
            let device_side = scope
                .spawn(|| pair_device_in(&mut left, &WIRE, "hub", &device.peers(), &mut |_| true));
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
            let waiting = session.lock().unwrap().waiting().unwrap();
            clock.advance(PAIR_WAIT + late);
            assert!(session.lock().unwrap().answer(waiting.id, true));
            resume.send(()).unwrap();
            assert_eq!(
                hub_side.join().unwrap().unwrap_err(),
                failed(PairFailure::TimedOut)
            );
            assert_eq!(
                device_side.join().unwrap().unwrap_err(),
                failed(PairFailure::Mismatch)
            );
        });
        nothing_written(&device, &hub);
    }
}

#[test]
fn a_device_that_answers_after_two_minutes_is_refused_and_says_so() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    let device_clock = FakeClock::new();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()));
        let attempt =
            DeviceAttempt::begin_with(&mut left, &WIRE, WIRE.context(), device_clock.clone())
                .unwrap();
        device_clock.advance(PAIR_WAIT);
        let result = attempt.finish(&mut left, true, "hub", &device.peers(), &|| false);
        assert_eq!(result.unwrap_err(), failed(PairFailure::TimedOut));
        assert_eq!(
            hub_side.join().unwrap().unwrap_err(),
            failed(PairFailure::Mismatch)
        );
    });
    nothing_written(&device, &hub);
}

#[test]
fn a_second_device_is_refused_while_one_waits() {
    let folders = Folders::new();
    let (device, hub, other) = (
        folders.dirs("device"),
        folders.dirs("hub"),
        folders.dirs("other"),
    );
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    let (mut second_left, mut second_right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let device_side =
            scope.spawn(|| pair_device_in(&mut left, &WIRE, "hub", &device.peers(), &mut |_| true));
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()));
        let waiting = loop {
            if let Some(waiting) = session.lock().unwrap().waiting() {
                break waiting;
            }
            thread::sleep(Duration::from_millis(2));
        };
        let second_hub = scope
            .spawn(|| pair_hub_in(&mut second_right, &WIRE, &session, "intruder", &hub.peers()));
        let refused = pair_device_in(&mut second_left, &WIRE, "hub", &other.peers(), &mut |_| {
            true
        });
        assert_eq!(refused.unwrap_err(), failed(PairFailure::Busy));
        assert_eq!(
            second_hub.join().unwrap().unwrap_err(),
            failed(PairFailure::Busy)
        );
        // The waiting device is untouched by the refusal and still pairs.
        assert_eq!(session.lock().unwrap().waiting(), Some(waiting.clone()));
        session.lock().unwrap().answer(waiting.id, true);
        device_side.join().unwrap().unwrap();
        hub_side.join().unwrap().unwrap();
    });
    assert!(!other.join("peers.json").exists());
    assert_eq!(hub.names()[0], "client");
}

#[test]
fn a_tampered_key_or_nonce_on_either_leg_changes_the_digits_or_fails_the_opening() {
    for (hub_edit, device_edit, digits_differ) in [
        (Some(HUB_COMMIT), None, false),
        (Some(HUB_KEY), None, false),
        (Some(HUB_NONCE + 31), None, false),
        (None, Some(DEVICE_KEY), true),
        (None, Some(DEVICE_NONCE + 5), true),
    ] {
        let folders = Folders::new();
        let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
        let session = Mutex::new(PairingSession::new());
        let (left, right) = MemoryHubStream::pair();
        let mut left = Rewrite::new(left, flip(device_edit.unwrap_or(usize::MAX)));
        let mut right = Rewrite::new(right, flip(hub_edit.unwrap_or(usize::MAX)));
        // Both people press Codes match: only the protocol can catch the change.
        let outcome = attempt(
            &session,
            &device,
            &hub,
            &mut left,
            &mut right,
            true,
            Some(true),
        );
        if digits_differ {
            let (on_device, on_hub) = (outcome.device_digits.unwrap(), outcome.hub_digits.unwrap());
            assert_ne!(on_device, on_hub, "a changed device key kept the digits");
        } else {
            // The device checks the opening against the commitment before showing anything.
            assert_eq!(outcome.device_digits, None);
        }
        assert!(outcome.device.is_err());
        assert!(outcome.hub.is_err());
        nothing_written(&device, &hub);
    }
}

#[test]
fn a_replayed_answer_from_an_earlier_attempt_is_refused_both_ways() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    // Record both answers of a good attempt.
    let (left, right) = MemoryHubStream::pair();
    let mut left = Rewrite::new(left, unchanged);
    let mut right = Rewrite::new(right, unchanged);
    let (device_sent, hub_sent) = (Arc::clone(&left.sent), Arc::clone(&right.sent));
    let first = attempt(
        &Mutex::new(PairingSession::new()),
        &device,
        &hub,
        &mut left,
        &mut right,
        true,
        Some(true),
    );
    let key = *first.device.unwrap().key().unwrap();
    assert!(device.key("hub") == key);
    let device_answer = device_sent.lock().unwrap()[DEVICE_ANSWER..DEVICE_ANSWER + 33].to_vec();
    let hub_answer = hub_sent.lock().unwrap()[HUB_NONCE + 32..HUB_NONCE + 65].to_vec();

    // The device's old Accept, replayed into a new attempt, is refused by the hub.
    let (left, mut right) = MemoryHubStream::pair();
    let mut left = Rewrite::new(left, move |offset, byte| {
        if (DEVICE_ANSWER..DEVICE_ANSWER + 33).contains(&offset) {
            device_answer[offset - DEVICE_ANSWER]
        } else {
            byte
        }
    });
    let replayed = attempt(
        &Mutex::new(PairingSession::new()),
        &device,
        &hub,
        &mut left,
        &mut right,
        true,
        Some(true),
    );
    assert_eq!(replayed.hub.unwrap_err(), failed(PairFailure::Mismatch));
    assert_eq!(replayed.device.unwrap_err(), failed(PairFailure::Mismatch));

    // The hub's old answer, replayed into a new attempt, is refused by the device.
    let (mut left, right) = MemoryHubStream::pair();
    let at = HUB_NONCE + 32;
    let mut right = Rewrite::new(right, move |offset, byte| {
        if (at..at + 33).contains(&offset) {
            hub_answer[offset - at]
        } else {
            byte
        }
    });
    let replayed = attempt(
        &Mutex::new(PairingSession::new()),
        &device,
        &hub,
        &mut left,
        &mut right,
        true,
        Some(true),
    );
    assert_eq!(replayed.device.unwrap_err(), failed(PairFailure::Mismatch));
    // Nothing the replays touched replaced the first pairing on the device.
    assert!(device.key("hub") == key);
}

#[test]
fn an_old_version_on_either_side_gets_the_update_error_instead_of_a_hang() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    // The old exchange opened with a 33-byte SPAKE2 message from each side.
    let old_message = [0x42_u8; 33];

    // An old device: the hub reads its message where the version should be.
    let (mut left, mut right) = MemoryHubStream::pair();
    left.write_all(&old_message).unwrap();
    let session = Mutex::new(PairingSession::new());
    let result = pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers());
    assert_eq!(result.unwrap_err(), failed(PairFailure::Update));
    assert!(session.lock().unwrap().waiting().is_none());

    // An old hub: the device reads its message where the version should be.
    let (mut left, mut right) = MemoryHubStream::pair();
    right.write_all(&old_message).unwrap();
    let result = pair_device_in(&mut left, &WIRE, "hub", &device.peers(), &mut |_| true);
    assert_eq!(result.unwrap_err(), failed(PairFailure::Update));

    // A newer version is named the same way.
    let (mut left, mut right) = MemoryHubStream::pair();
    right.write_all(b"ACNHPAR\x03").unwrap();
    let result = pair_device_in(&mut left, &WIRE, "hub", &device.peers(), &mut |_| true);
    assert_eq!(result.unwrap_err(), failed(PairFailure::Update));
    nothing_written(&device, &hub);
}

#[test]
fn failed_attempts_close_the_window_after_the_limit() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::with_clock(FakeClock::new()));
    for _ in 0..MAX_FAILED_ATTEMPTS {
        let (mut left, mut right) = MemoryHubStream::pair();
        let outcome = attempt(
            &session,
            &device,
            &hub,
            &mut left,
            &mut right,
            true,
            Some(false),
        );
        assert_eq!(outcome.hub.unwrap_err(), failed(PairFailure::Mismatch));
    }
    assert!(!session.lock().unwrap().is_open());
    let (mut left, mut right) = MemoryHubStream::pair();
    let outcome = attempt(
        &session,
        &device,
        &hub,
        &mut left,
        &mut right,
        true,
        Some(true),
    );
    assert_eq!(outcome.device.unwrap_err(), failed(PairFailure::Closed));
    assert_eq!(outcome.hub.unwrap_err(), failed(PairFailure::Closed));
    nothing_written(&device, &hub);
}

#[test]
fn two_failed_attempts_leave_the_window_open() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let session = Mutex::new(PairingSession::with_clock(FakeClock::new()));
    for _ in 1..MAX_FAILED_ATTEMPTS {
        let (mut left, mut right) = MemoryHubStream::pair();
        attempt(&session, &device, &hub, &mut left, &mut right, false, None);
    }
    let (mut left, mut right) = MemoryHubStream::pair();
    let outcome = attempt(
        &session,
        &device,
        &hub,
        &mut left,
        &mut right,
        true,
        Some(true),
    );
    assert!(outcome.hub.is_ok());
}

#[test]
fn the_window_closes_five_minutes_after_it_is_armed() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let clock = FakeClock::new();
    let session = Mutex::new(PairingSession::with_clock(clock.clone()));
    clock.advance(CODE_LIFETIME);
    assert!(!session.lock().unwrap().is_open());
    let (mut left, mut right) = MemoryHubStream::pair();
    let outcome = attempt(
        &session,
        &device,
        &hub,
        &mut left,
        &mut right,
        true,
        Some(true),
    );
    assert_eq!(outcome.device.unwrap_err(), failed(PairFailure::Closed));
    nothing_written(&device, &hub);
}

#[test]
fn a_dropped_device_counts_as_a_failed_attempt() {
    let folders = Folders::new();
    let hub = folders.dirs("hub");
    let session = Mutex::new(PairingSession::with_clock(FakeClock::new()));
    for _ in 0..MAX_FAILED_ATTEMPTS {
        let (left, mut right) = MemoryHubStream::pair();
        drop(left);
        assert!(pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()).is_err());
    }
    assert!(!session.lock().unwrap().is_open());
}

#[test]
fn an_answer_for_another_attempt_is_ignored() {
    let mut session = PairingSession::new();
    assert!(!session.answer(1, true));
    assert!(session.waiting().is_none());
}

#[test]
fn peer_debug_redacts_the_key() {
    let peer = Peer {
        device: "handheld".into(),
        key_hex: "0123456789abcdef".repeat(4),
    };
    for formatted in [format!("{peer:?}"), format!("{peer:#?}")] {
        assert!(!formatted.contains(&peer.key_hex));
        assert!(formatted.contains("[redacted]"));
        assert!(formatted.contains("handheld"));
    }
}

#[test]
fn malformed_peers_file_error_does_not_echo_secrets() {
    let folders = Folders::new();
    let dirs = folders.dirs("a");
    fs::create_dir_all(&dirs).unwrap();
    let secret = "ab".repeat(32);
    fs::write(
        dirs.join("peers.json"),
        format!(r#"[{{"device":"client","key_hex":{{"{secret}":0}}}}]"#),
    )
    .unwrap();
    let error = read_peers(&dirs, &dirs.store, APP).unwrap_err();
    assert!(!format!("{error:?} {error}").contains(&secret));
}

#[test]
fn devices_of_another_app_get_the_update_error_and_record_nothing() {
    // Two apps' wires: the magic differs, so neither side gets past the first message.
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let other = PairWire::for_app("another-app");
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &WIRE, &session, "client", &hub.peers()));
        let result = pair_device_in(&mut left, &other, "hub", &device.peers(), &mut |_| true);
        assert_eq!(result.unwrap_err(), failed(PairFailure::Update));
        drop(left);
        assert!(hub_side.join().unwrap().is_err());
    });
    nothing_written(&device, &hub);
}

#[test]
fn two_sides_of_one_app_pair_with_its_own_wire() {
    let folders = Folders::new();
    let (device, hub) = (folders.dirs("device"), folders.dirs("hub"));
    let app = PairWire::for_app("uncharted");
    let session = Mutex::new(PairingSession::new());
    let (mut left, mut right) = MemoryHubStream::pair();
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &app, &session, "client", &hub.peers()));
        let owner = scope.spawn(|| loop {
            // Take the waiting device first: the guard must be gone before `answer` locks again.
            let waiting = session.lock().unwrap().waiting();
            if let Some(waiting) = waiting {
                session.lock().unwrap().answer(waiting.id, true);
                return;
            }
            thread::sleep(Duration::from_millis(2));
        });
        let on_device =
            pair_device_in(&mut left, &app, "hub", &device.peers(), &mut |_| true).unwrap();
        let on_hub = hub_side.join().unwrap().unwrap();
        owner.join().unwrap();
        assert!(device.key("hub") == hub.key("client"));
        assert!(device.key("hub") == *on_device.key().unwrap());
        assert!(hub.key("client") == *on_hub.key().unwrap());
    });
}
