#![cfg(feature = "hub")]

use save_relay::creds::MemoryStore;
use save_relay::hub::{
    pair_device_in, pair_hub_in, read_peers, HubPeers, MemoryHubStream, PairFailure, PairWire,
    PairingSession, Stream,
};
use save_relay::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::Duration;

const DEVICE_ANSWER_END: usize = 72 + 33;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Folders(PathBuf);

impl Folders {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hub-pair-followups-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn side(&self, name: &str) -> Side {
        Side {
            dir: self.0.join(name),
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
}

impl std::ops::Deref for Side {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Folders {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct PauseAfterAccept {
    inner: MemoryHubStream,
    read: usize,
    paused: Option<mpsc::Sender<()>>,
    resume: mpsc::Receiver<()>,
}

impl Read for PauseAfterAccept {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        if let Ok(n) = &result {
            self.read += n;
        }
        let at_accept = result.as_ref().is_ok_and(|n| *n != 0);
        if self.read == DEVICE_ANSWER_END && at_accept {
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

fn pair_module_doc() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/hub/pair.rs");
    let src = fs::read_to_string(path).expect("src/hub/pair.rs exists");
    src.lines()
        .skip_while(|line| !line.starts_with("//!"))
        .take_while(|line| line.starts_with("//!"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn code_map_hub_pairing_section() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/code-map.md");
    let doc = fs::read_to_string(path).expect("docs/code-map.md exists");
    let after_heading = doc
        .split("### Hub pairing")
        .nth(1)
        .expect("docs/code-map.md has ### Hub pairing");
    after_heading
        .split("\n## ")
        .next()
        .unwrap_or(after_heading)
        .to_string()
}

#[test]
fn pair_rs_module_doc_notes_remove_peer_and_516_for_hub_forget() {
    let doc = pair_module_doc();
    assert!(
        !doc.contains("the owner's `hub forget` (`remove_peer`)"),
        "src/hub/pair.rs must not present `hub forget` as an existing command"
    );
    assert!(
        doc.contains("remove_peer"),
        "src/hub/pair.rs must name `remove_peer`"
    );
    if doc.contains("hub forget") {
        assert!(
            doc.contains("#516"),
            "src/hub/pair.rs mentions `hub forget` without pointing at #516"
        );
    }
}

#[test]
fn code_map_hub_pairing_notes_remove_peer_and_516_for_hub_forget() {
    let section = code_map_hub_pairing_section();
    assert!(
        !section.contains("the owner's `hub forget` (`remove_peer`)"),
        "docs/code-map.md must not present `hub forget` as an existing command"
    );
    assert!(
        section.contains("remove_peer"),
        "docs/code-map.md Hub pairing must name `remove_peer`"
    );
    if section.contains("hub forget") {
        assert!(
            section.contains("#516"),
            "docs/code-map.md Hub pairing mentions `hub forget` without pointing at #516"
        );
    }
}

#[test]
fn code_map_hub_pairing_does_not_claim_never_stalls() {
    let section = code_map_hub_pairing_section();
    assert!(
        !section.contains("never stalls"),
        "docs/code-map.md Hub pairing must not claim pairing \"never stalls\""
    );
    assert!(
        section.contains("block"),
        "docs/code-map.md Hub pairing must note that the hub still blocks waiting for the device's Accept"
    );
    assert!(
        section.contains("Accept"),
        "docs/code-map.md Hub pairing must mention the device's Accept"
    );
}

#[test]
fn pair_rs_and_code_map_document_back_or_device_expiry_limit() {
    let pair_doc = pair_module_doc();
    let code_map = code_map_hub_pairing_section();
    assert!(
        pair_doc.contains("Back or the device's own expiry"),
        "src/hub/pair.rs module doc must say \"Back or the device's own expiry\""
    );
    assert!(
        code_map.contains("Back or the device's own expiry"),
        "docs/code-map.md Hub pairing must say \"Back or the device's own expiry\""
    );
}

#[test]
fn not_mine_after_device_accept_refuses_and_records_nothing() {
    let folders = Folders::new();
    let (device, hub) = (folders.side("device"), folders.side("hub"));
    let wire = PairWire::for_app("test-app");
    let session = Mutex::new(PairingSession::new());
    let (mut left, right) = MemoryHubStream::pair();
    let (mut right, paused, resume) = pause_after_accept(right);
    thread::scope(|scope| {
        let hub_side =
            scope.spawn(|| pair_hub_in(&mut right, &wire, &session, "client", &hub.peers()));
        let device_side =
            scope.spawn(|| pair_device_in(&mut left, &wire, "hub", &device.peers(), &mut |_| true));
        paused.recv_timeout(Duration::from_secs(5)).unwrap();
        let waiting = session.lock().unwrap().waiting().unwrap();
        assert!(session.lock().unwrap().answer(waiting.id, false));
        resume.send(()).unwrap();
        assert_eq!(
            hub_side.join().unwrap().unwrap_err(),
            Error::Pairing(PairFailure::Mismatch)
        );
        assert_eq!(
            device_side.join().unwrap().unwrap_err(),
            Error::Pairing(PairFailure::Mismatch)
        );
    });
    assert!(!device.join("peers.json").exists());
    assert!(!hub.join("peers.json").exists());
    assert!(device.names().is_empty());
    assert!(hub.names().is_empty());
}
