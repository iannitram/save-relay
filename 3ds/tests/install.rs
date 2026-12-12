//! The console's install core (X21), host-run: plan with a size and free-space check, download
//! the pieces resumably from a cloud, verify each, then stream them into the install service and
//! clean up. `MemSource` stands in for either cloud and `MemTarget` for the console's install
//! service. Invented bytes only.
use save_relay::gamefiles::{GameSource, RangeAnswer};
use save_relay::Error;
use save_relay_3ds::install::{
    install, install_with_chunk, plan, InstallError, InstallTarget, Phase, DEFAULT_CHUNK,
    FREE_MARGIN,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

const APP: &str = "the-game";
const TITLE: u64 = 0x0004_0000_e012_3400;

fn root() -> String {
    format!("game-files/{APP}/3ds")
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn cia() -> Vec<u8> {
    (0..2500u32).map(|i| (i % 251) as u8).collect()
}

struct MemSource {
    files: Mutex<HashMap<String, Vec<u8>>>,
    fetches: Mutex<Vec<(String, u64)>>,
    fail_after: Mutex<Option<(String, u64)>>, // a fetch of this file at or past this offset is unreachable
}

impl MemSource {
    /// The game published as three pieces of at most 1000 bytes.
    fn new() -> MemSource {
        let data = cia();
        let mut files = HashMap::new();
        let mut pieces = Vec::new();
        for (k, chunk) in data.chunks(1000).enumerate() {
            let name = format!("title.cia.{k:03}");
            pieces.push(format!(
                r#"{{"name":"{name}","size":{},"sha256":"{}"}}"#,
                chunk.len(),
                sha(chunk)
            ));
            files.insert(format!("{}/files/{name}", root()), chunk.to_vec());
        }
        let install_json = format!(
            r#"{{"format":1,"title_id":"{TITLE:016x}","version":3,"install_bytes":2400,"pieces":[{}]}}"#,
            pieces.join(",")
        );
        files.insert(
            format!("{}/files/install.json", root()),
            install_json.into_bytes(),
        );
        files.insert(format!("{}/manifest.json", root()), b"{}".to_vec());
        MemSource {
            files: Mutex::new(files),
            fetches: Mutex::new(vec![]),
            fail_after: Mutex::new(None),
        }
    }
    fn fetched_bytes(&self) -> usize {
        self.fetches.lock().unwrap().len()
    }
}

impl GameSource for MemSource {
    fn service(&self) -> &'static str {
        "memory"
    }
    fn read_bounded(&self, path: &str, _max: usize) -> save_relay::Result<Vec<u8>> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| Error::NotFound(path.into()))
    }
    fn fetch(&self, path: &str, start: u64, len: u64) -> save_relay::Result<RangeAnswer> {
        self.fetches.lock().unwrap().push((path.into(), start));
        if let Some((file, from)) = &*self.fail_after.lock().unwrap() {
            if path.ends_with(file.as_str()) && start >= *from {
                return Err(Error::Unreachable("down".into()));
            }
        }
        let bytes = self.read_bounded(path, usize::MAX)?;
        let end = (start + len).min(bytes.len() as u64);
        Ok(RangeAnswer {
            status: 206,
            content_range: Some(format!("bytes {start}-{}/{}", end - 1, bytes.len())),
            content_encoding: None,
            content_type: None,
            identity: Some("v1".into()),
            body: bytes[start as usize..end as usize].to_vec(),
        })
    }
}

#[derive(Default)]
struct MemTarget {
    free: u64,
    installed: Option<u16>,
    written: Vec<u8>,
    begun: Vec<u64>,
    finished: u32,
    cancelled: u32,
    fail_write_at: Option<usize>,
}

impl InstallTarget for MemTarget {
    fn free_bytes(&self) -> io::Result<u64> {
        Ok(self.free)
    }
    fn installed_version(&self, _: u64) -> io::Result<Option<u16>> {
        Ok(self.installed)
    }
    fn begin(&mut self, title_id: u64) -> io::Result<()> {
        self.begun.push(title_id);
        self.written.clear();
        Ok(())
    }
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if let Some(limit) = self.fail_write_at {
            if self.written.len() + bytes.len() > limit {
                return Err(io::Error::other("card error"));
            }
        }
        self.written.extend_from_slice(bytes);
        Ok(())
    }
    fn finish(&mut self) -> io::Result<()> {
        self.finished += 1;
        Ok(())
    }
    fn cancel(&mut self) {
        self.cancelled += 1;
    }
}

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for TempDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn staging(name: &str) -> TempDir {
    let d = std::env::temp_dir().join(format!(
        "save-relay-3ds-install-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

fn rich() -> MemTarget {
    MemTarget {
        free: 1 << 30,
        ..MemTarget::default()
    }
}

fn files_in(dir: &std::path::Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn plan_adds_the_pieces_and_the_installed_size_and_the_margin() {
    let p = plan(&MemSource::new(), APP, &rich()).unwrap();
    assert_eq!((p.title_id, p.version, p.pieces), (TITLE, 3, 3));
    assert_eq!((p.download_bytes, p.install_bytes), (2500, 2400));
    assert_eq!(p.need_bytes, 2500 + 2400 + FREE_MARGIN);
}

#[test]
fn not_enough_room_is_refused_before_a_single_byte_is_fetched() {
    let source = MemSource::new();
    let target = MemTarget {
        free: 2500 + 2400 + FREE_MARGIN - 1,
        ..MemTarget::default()
    };
    let error = install(
        &source,
        APP,
        &staging("space"),
        &mut { target },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(
        error,
        InstallError::NoSpace {
            need: 2500 + 2400 + FREE_MARGIN,
            have: 2500 + 2400 + FREE_MARGIN - 1
        }
    );
    assert_eq!(source.fetched_bytes(), 0);
}

#[test]
fn a_game_that_is_not_published_says_so() {
    let source = MemSource::new();
    source
        .files
        .lock()
        .unwrap()
        .remove(&format!("{}/manifest.json", root()));
    assert_eq!(
        plan(&source, APP, &rich()).unwrap_err(),
        InstallError::NotPublished
    );
}

#[test]
fn install_streams_the_pieces_in_order_into_one_install_and_leaves_no_staging_files() {
    let source = MemSource::new();
    let (dir, mut target) = (staging("ok"), rich());
    let mut phases = vec![];
    install(
        &source,
        APP,
        &dir,
        &mut target,
        &AtomicBool::new(false),
        &mut |p| phases.push(p.phase),
    )
    .unwrap();
    assert_eq!(target.written, cia());
    assert_eq!(
        (target.begun.clone(), target.finished, target.cancelled),
        (vec![TITLE], 1, 0)
    );
    assert!(files_in(&dir).is_empty(), "{:?}", files_in(&dir));
    assert!(phases.contains(&Phase::Downloading) && phases.contains(&Phase::Installing));
    assert_eq!(DEFAULT_CHUNK, 256 * 1024);
    assert_eq!(source.fetched_bytes(), 3);
}

#[test]
fn install_creates_a_missing_staging_directory() {
    let source = MemSource::new();
    let dir = TempDir(std::env::temp_dir().join(format!(
        "save-relay-3ds-missing-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )));
    let _ = fs::remove_dir_all(&*dir);
    let mut target = rich();
    install(
        &source,
        APP,
        &dir,
        &mut target,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert!(dir.is_dir());
    assert!(files_in(&dir).is_empty());
}

#[test]
fn a_dropped_connection_keeps_the_part_and_the_next_run_fetches_only_the_rest() {
    let source = MemSource::new();
    *source.fail_after.lock().unwrap() = Some(("title.cia.001".into(), 400));
    let (dir, mut target) = (staging("resume"), rich());
    let error = install_with_chunk(
        &source,
        APP,
        &dir,
        256,
        &mut target,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(error, InstallError::Source(_)), "{error:?}");
    assert!(
        target.begun.is_empty(),
        "nothing is installed until every piece is verified"
    );
    *source.fail_after.lock().unwrap() = None;
    source.fetches.lock().unwrap().clear();
    install_with_chunk(
        &source,
        APP,
        &dir,
        256,
        &mut target,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    let first_of_second_run = source
        .fetches
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _)| p.ends_with("title.cia.001"))
        .cloned()
        .unwrap();
    assert!(
        first_of_second_run.1 > 0,
        "resumed inside the piece, not from byte 0: {first_of_second_run:?}"
    );
    assert!(
        !source
            .fetches
            .lock()
            .unwrap()
            .iter()
            .any(|(p, _)| p.ends_with("title.cia.000")),
        "a verified piece is not fetched again"
    );
    assert_eq!(target.written, cia());
}

#[test]
fn a_piece_with_a_wrong_hash_is_refused_removed_and_never_installed() {
    let source = MemSource::new();
    source
        .files
        .lock()
        .unwrap()
        .get_mut(&format!("{}/files/title.cia.002", root()))
        .unwrap()[0] ^= 0xff;
    let (dir, mut target) = (staging("corrupt"), rich());
    let error = install(
        &source,
        APP,
        &dir,
        &mut target,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(
        error,
        InstallError::Corrupt {
            piece: "title.cia.002".into()
        }
    );
    assert!(target.begun.is_empty());
    assert!(!files_in(&dir).iter().any(|f| f.contains("title.cia.002")));
}

#[test]
fn a_failed_install_cancels_it_once_and_keeps_the_verified_pieces_for_the_next_try() {
    let source = MemSource::new();
    let (dir, mut target) = (
        staging("write"),
        MemTarget {
            fail_write_at: Some(1500),
            ..rich()
        },
    );
    let error = install(
        &source,
        APP,
        &dir,
        &mut target,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap_err();
    assert!(matches!(error, InstallError::Target(_)), "{error:?}");
    assert_eq!((target.cancelled, target.finished), (1, 0));
    target.fail_write_at = None;
    source.fetches.lock().unwrap().clear();
    install(
        &source,
        APP,
        &dir,
        &mut target,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        source.fetched_bytes(),
        0,
        "every piece was still on the card"
    );
    assert_eq!(target.written, cia());
}

#[test]
fn the_same_or_a_newer_version_already_installed_downloads_nothing() {
    let source = MemSource::new();
    for installed in [3u16, 4] {
        let target = MemTarget {
            installed: Some(installed),
            ..rich()
        };
        let error = install(
            &source,
            APP,
            &staging("have"),
            &mut { target },
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(error, InstallError::AlreadyInstalled { version: installed });
    }
    assert_eq!(source.fetched_bytes(), 0);
    let older = MemTarget {
        installed: Some(2),
        ..rich()
    };
    install(
        &source,
        APP,
        &staging("older"),
        &mut { older },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
}

#[test]
fn stop_ends_the_run_cancelled_with_the_pieces_kept() {
    let source = MemSource::new();
    let (dir, mut target) = (staging("stop"), rich());
    let error = install(
        &source,
        APP,
        &dir,
        &mut target,
        &AtomicBool::new(true),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(error, InstallError::Cancelled);
    assert!(target.begun.is_empty());
}
