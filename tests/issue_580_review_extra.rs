//! Tests added in review of PR #589 (R28), for behaviour #580's brief states and the locked
//! file does not pin down:
//! - a source that is read part way and rewound to zero (a retried or chunked upload) is hashed
//!   from the start, so the publish still succeeds;
//! - a same-size in-place edit fails with `Error::Io` and the "changed during publish (sha256
//!   mismatch)" message;
//! - the failed file is not written to `.publishing.json` (a later publish must not trust it).

use save_relay::gamefiles::manifest::Manifest;
use save_relay::gamefiles::publish::publish;
use save_relay::gamefiles::{HostOs, Layout};
use save_relay::remote::{MemoryRemote, Precondition, ReadSeek, Remote, RemoteEntry};
use save_relay::{Error, Result};
use std::fs;
use std::io::{SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const APP: &str = "pub-game";
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = save_relay::gamefiles::readonly::remove_tree_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(label: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "sr-580x-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn write_prepared(folder: &Path, files: &[(&str, &[u8])]) {
    for (path, bytes) in files {
        let full = folder.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, bytes).unwrap();
    }
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            (i as u8)
                .wrapping_mul(31)
                .wrapping_add(seed)
                .wrapping_add((i >> 8) as u8)
        })
        .collect()
}

/// A remote that reads some bytes of each uploaded source and rewinds to zero before storing it,
/// as a chunked upload does when it retries.
struct RewindingRemote {
    inner: MemoryRemote,
}

impl Remote for RewindingRemote {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        self.inner.put(path, bytes, pre)
    }
    fn get_to(&self, path: &str, out: &mut dyn Write, max: u64) -> Result<String> {
        self.inner.get_to(path, out, max)
    }
    fn put_file(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        len: u64,
        pre: &Precondition,
    ) -> Result<String> {
        let mut some = vec![0u8; (len as usize / 2).max(1)];
        let _ = source
            .read(&mut some)
            .map_err(|e| Error::Io(e.to_string()))?;
        source
            .seek(SeekFrom::Start(0))
            .map_err(|e| Error::Io(e.to_string()))?;
        self.inner.put_file(path, source, len, pre)
    }
    fn mkcol(&self, dir: &str) -> Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> Result<()> {
        self.inner.delete(path)
    }
}

#[test]
fn a_source_read_part_way_and_rewound_to_zero_is_hashed_from_the_start() {
    let dir = temp_dir("rewind");
    let prepared = dir.join("prepared");
    write_prepared(
        &prepared,
        &[("data/a.bin", &body(1, 4096)), ("b.bin", &body(2, 512))],
    );
    let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();

    let remote = RewindingRemote {
        inner: MemoryRemote::new(),
    };
    let done = publish(
        &remote,
        &prepared,
        &manifest,
        &Layout::Standard,
        HostOs::Linux,
        &mut |_| {},
    )
    .expect("a rewind to zero must reset the hash, not fail the publish");
    assert_eq!(done.files_uploaded, 2);
    assert!(remote
        .get(&format!("game-files/{APP}/linux/manifest.json"))
        .is_ok());
}

#[test]
fn a_same_size_edit_is_an_io_error_naming_the_file_and_the_mismatch() {
    let dir = temp_dir("io-error");
    let prepared = dir.join("prepared");
    let mut a_bytes = body(1, 4096);
    write_prepared(
        &prepared,
        &[("data/a.bin", &a_bytes), ("b.bin", &body(2, 512))],
    );
    let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();
    a_bytes[0] ^= 0xff;
    fs::write(prepared.join("data/a.bin"), &a_bytes).unwrap();

    let remote = MemoryRemote::new();
    let err = publish(
        &remote,
        &prepared,
        &manifest,
        &Layout::Standard,
        HostOs::Linux,
        &mut |_| {},
    )
    .expect_err("same-size in-place edit must fail publish");
    match err {
        Error::Io(message) => assert!(
            message.contains("data/a.bin changed during publish (sha256 mismatch)"),
            "unexpected message: {message}"
        ),
        other => panic!("expected Error::Io, got {other:?}"),
    }
}

#[test]
fn the_failed_file_is_not_in_the_publishing_record() {
    let dir = temp_dir("record");
    let prepared = dir.join("prepared");
    let mut a_bytes = body(1, 4096);
    write_prepared(
        &prepared,
        &[("data/a.bin", &a_bytes), ("b.bin", &body(2, 512))],
    );
    let manifest = Manifest::scan(&prepared, APP, None, None).unwrap();
    a_bytes[0] ^= 0xff;
    fs::write(prepared.join("data/a.bin"), &a_bytes).unwrap();

    let remote = MemoryRemote::new();
    let _ = publish(
        &remote,
        &prepared,
        &manifest,
        &Layout::Standard,
        HostOs::Linux,
        &mut |_| {},
    )
    .expect_err("same-size in-place edit must fail publish");

    let (record, _) = remote
        .get(&format!("game-files/{APP}/linux/.publishing.json"))
        .expect("the files uploaded before the failure stay in the resume record");
    let record = String::from_utf8(record).unwrap();
    assert!(
        record.contains("b.bin"),
        "b.bin was verified and should be recorded: {record}"
    );
    assert!(
        !record.contains("data/a.bin"),
        "the file that failed verification must not be recorded: {record}"
    );
}
