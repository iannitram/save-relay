// SPDX-License-Identifier: MIT
//! The prepared-file index of a hub pull (#531): `<state_dir>/prepared-index.json` says which
//! installed files need not be read again for the have-list, and is never trusted beyond that.
#![cfg(feature = "hub")]

use save_relay::gamefiles::engine::matching_in_dest_with_index;
use save_relay::gamefiles::engine::prepared::PreparedIndex;
use save_relay::gamefiles::manifest::{self, Manifest};
use save_relay::gamefiles::HostOs;
use save_relay::hub::publish::publish;
use save_relay::hub::{
    pull_files, serve_files, FilesWire, MemoryHubStream, Peer, PullOptions, PullOutcome,
};
use save_relay::Result;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

const APP: &str = "demo-game";
const INDEX: &str = "prepared-index.json";
const FILES: [(&str, &[u8]); 3] = [
    ("assets/world.pak", b"world-data-0123456789"),
    ("boot.cfg", b"boot=1\n"),
    ("shaders/main.spv", &[0x55; 4096]),
];
/// The file the tests change, and its size.
const CHANGED: &str = "boot.cfg";
const CHANGED_SIZE: u64 = 7;
const TOTAL: u64 = 21 + 7 + 4096;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Setup {
    root: PathBuf,
    builds: PathBuf,
    dest: PathBuf,
    state: PathBuf,
    manifest: Manifest,
    os: HostOs,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// What one pull did: how much it said it already had, and how it ended.
struct Pulled {
    had: u64,
    outcome: Result<PullOutcome>,
}

impl Pulled {
    fn fetched(self) -> u64 {
        let report = self.outcome.unwrap().into_report();
        report.bytes_fetched
    }
}

impl Setup {
    /// A published build and an installed, settled copy of it with its index.
    fn installed(label: &str) -> Setup {
        let root = std::env::temp_dir().join(format!(
            "save-relay-hub-index-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("source");
        for (rel, body) in FILES {
            let path = source.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let os = HostOs::current().unwrap_or(HostOs::Linux);
        let builds = root.join("hub-store");
        let published = publish(&builds, APP, os, &source, Some("build-1")).unwrap();
        let manifest = manifest::parse(
            &fs::read(published.build_dir.join("manifest.json")).unwrap(),
            APP,
        )
        .unwrap();
        let setup = Setup {
            dest: root.join("dest"),
            state: root.join("state"),
            root,
            builds,
            manifest,
            os,
        };
        assert_eq!(setup.pull().fetched(), TOTAL);
        // Freshly written files are not indexed; make them old, and pull once more.
        for (rel, _) in FILES {
            setup.set_mtime(rel, hours_ago(2));
        }
        assert_eq!(setup.pull().fetched(), 0);
        setup
    }

    fn pull(&self) -> Pulled {
        let peer = Peer::new("paired", &[0x31; 32]);
        let wire = FilesWire::for_app(APP);
        let (mut server, mut client) = MemoryHubStream::pair();
        thread::scope(|scope| {
            let worker =
                scope.spawn(|| serve_files(&mut server, &wire, &peer, &self.builds, APP, self.os));
            let cancel = AtomicBool::new(false);
            let mut had = None;
            let mut record = |done, _| {
                had.get_or_insert(done);
            };
            let mut options = PullOptions::new(&cancel, &mut record);
            let outcome = pull_files(
                &mut client,
                &wire,
                &peer,
                APP,
                self.os,
                &self.dest,
                &self.state,
                &mut options,
            );
            worker.join().unwrap().unwrap();
            Pulled {
                had: had.expect("the have-list was sent"),
                outcome,
            }
        })
    }

    fn set_mtime(&self, rel: &str, to: SystemTime) {
        fs::File::options()
            .write(true)
            .open(self.dest.join(rel))
            .unwrap()
            .set_modified(to)
            .unwrap();
    }

    /// Other bytes of the same length in `CHANGED`, with the modification time `to`, or the one
    /// it had.
    fn change(&self, to: Option<SystemTime>) -> Vec<u8> {
        let path = self.dest.join(CHANGED);
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        let other = b"boot=9\n".to_vec();
        assert_eq!(other.len() as u64, CHANGED_SIZE);
        fs::write(&path, &other).unwrap();
        self.set_mtime(CHANGED, to.unwrap_or(before));
        other
    }

    /// How many files match, and how many of them were read, with the index as it is.
    fn matching(&self) -> (usize, usize) {
        let index = PreparedIndex::read(&self.state);
        let (matched, hashed) =
            matching_in_dest_with_index(&self.manifest, &self.dest, &self.state, index.as_ref())
                .unwrap();
        (matched.len(), hashed)
    }

    fn index(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.state.join(INDEX)).unwrap()).unwrap()
    }

    fn indexed(&self) -> Vec<String> {
        let index = self.index();
        let files = index["files"].as_array().unwrap();
        let mut paths: Vec<String> = files
            .iter()
            .map(|f| f["path"].as_str().unwrap().to_string())
            .collect();
        paths.sort();
        paths
    }
}

fn hours_ago(hours: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(hours * 3600)
}

fn assert_conflict(pulled: Pulled) {
    assert_eq!(pulled.outcome.unwrap_err().code(), "destination_conflict");
}

fn under(folder: &Path, name: &str) -> bool {
    fs::read_dir(folder).unwrap().any(|entry| {
        let entry = entry.unwrap();
        entry.file_name().to_string_lossy().starts_with(name)
            || (entry.file_type().unwrap().is_dir() && under(&entry.path(), name))
    })
}

#[test]
fn a_second_pull_of_an_unchanged_tree_reads_no_installed_file() {
    let setup = Setup::installed("unchanged");
    assert_eq!(setup.indexed().len(), 3);
    assert_eq!(setup.index()["app_id"], APP);
    assert!(!under(&setup.dest, "prepared-index"));

    assert_eq!(setup.matching(), (3, 0));
    let again = setup.pull();
    assert_eq!(again.had, TOTAL);
    assert_eq!(again.fetched(), 0);
    assert_eq!(setup.matching(), (3, 0));
}

#[test]
fn a_file_too_new_to_settle_is_left_out_of_the_index() {
    let setup = Setup::installed("unsettled");
    setup.set_mtime(CHANGED, SystemTime::now() + Duration::from_secs(60));
    assert_eq!(setup.pull().fetched(), 0);
    assert_eq!(setup.indexed(), ["assets/world.pak", "shaders/main.spv"]);
    assert_eq!(setup.matching(), (3, 1));
}

#[test]
fn a_same_size_change_with_a_new_time_is_read_again_and_sent() {
    let setup = Setup::installed("stale");
    let other = setup.change(Some(hours_ago(1)));
    assert_eq!(setup.matching(), (2, 1));

    let pulled = setup.pull();
    assert_eq!(pulled.had, TOTAL - CHANGED_SIZE);
    // The hub sends it; the player's file is still not overwritten.
    assert_conflict(pulled);
    assert_eq!(fs::read(setup.dest.join(CHANGED)).unwrap(), other);
}

#[test]
fn a_lying_entry_publishes_nothing_and_the_next_pull_reads_the_file() {
    let setup = Setup::installed("lying");
    let other = setup.change(None);
    // Size and time are as indexed, so the have-list takes the index's word.
    assert_eq!(setup.matching(), (3, 0));

    let pulled = setup.pull();
    assert_eq!(pulled.had, TOTAL);
    assert_conflict(pulled);
    assert_eq!(fs::read(setup.dest.join(CHANGED)).unwrap(), other);
    assert!(!setup.state.join(INDEX).exists());

    assert_eq!(setup.matching(), (2, 3));
    let next = setup.pull();
    assert_eq!(next.had, TOTAL - CHANGED_SIZE);
    assert_conflict(next);
}

#[test]
fn an_index_that_is_damaged_oversize_or_of_another_game_or_folder_is_ignored() {
    let setup = Setup::installed("ignored");
    let good = setup.index();
    let with = |key: &str, value: serde_json::Value| {
        let mut index = good.clone();
        index[key] = value;
        serde_json::to_vec(&index).unwrap()
    };
    let mut oversize = serde_json::to_vec(&good).unwrap();
    oversize.resize(9 * 1024 * 1024, b' ');
    for bytes in [
        b"not json".to_vec(),
        with("version", 2.into()),
        with("app_id", "another-game".into()),
        with("dest", "elsewhere".into()),
        oversize,
    ] {
        fs::write(setup.state.join(INDEX), bytes).unwrap();
        assert_eq!(setup.matching(), (3, 3));
    }
    // The next complete pull puts a good one back.
    assert_eq!(setup.pull().fetched(), 0);
    assert_eq!(setup.index(), good);
}

#[test]
fn an_entry_with_another_hash_than_the_manifest_is_read_again() {
    let setup = Setup::installed("other-hash");
    let mut index = setup.index();
    let entry = index["files"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|f| f["path"] == CHANGED)
        .unwrap();
    let other = "0".repeat(64);
    assert_ne!(entry["sha256"], other.as_str());
    // Size and time stay as indexed: only the hash differs from the manifest's.
    entry["sha256"] = other.into();
    fs::write(setup.state.join(INDEX), serde_json::to_vec(&index).unwrap()).unwrap();
    assert_eq!(setup.index(), index);
    assert_eq!(setup.matching(), (3, 1));
}

#[test]
fn cleanup_removes_the_index() {
    let setup = Setup::installed("cleanup");
    fs::write(setup.state.join("prepared-index.json.tmp"), b"cut off").unwrap();
    assert!(save_relay::gamefiles::engine::cleanup(&setup.state).unwrap());
    assert!(!setup.state.join(INDEX).exists());
    assert!(!setup.state.join("prepared-index.json.tmp").exists());
}
