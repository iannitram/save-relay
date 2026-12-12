//! Cutting a CIA into pieces a cloud and the console can handle (X18): `save-relay` splits the
//! file, hashes each piece and writes `install.json`, which the console's install core reads.
//! Synthetic bytes only: a minimal CIA header + TMD prefix and a counting pattern, never a real
//! title.
use save_relay::gamefiles::manifest::Manifest;
use save_relay::threeds::pack::{pack, pack_reader, PackOptions, MAX_PIECE_BYTES};
use save_relay::Error;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Deref;
use std::path::{Path, PathBuf};

const TITLE: u64 = 0x0004_0000_e012_3400;
const OTHER_TITLE: u64 = 0x0004_0000_e099_8800;

/// Offsets inside [`synthetic_cia_bytes`]: 64-byte aligned header (`0x20`), cert chain (`0x40`),
/// ticket (`0x40`), then a TMD at `0xC0` with RSA-2048 SHA-256 signature type `0x0001_0004`
/// (`0x13C` signature block) and big-endian title id at `0xC0 + 4 + 0x13C + 0x4C = 0x24C`.
const TMD_START: usize = 0xC0;
const TMD_TITLE_ID_AT: usize = 0x24C;
const MIN_SYNTHETIC_CIA_LEN: usize = TMD_TITLE_ID_AT + 8;

struct TempDir(PathBuf);

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn dir(name: &str) -> TempDir {
    let d = std::env::temp_dir().join(format!("save-relay-pack-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

fn synthetic_cia_bytes(title_id: u64, len: usize) -> Vec<u8> {
    assert!(
        len >= MIN_SYNTHETIC_CIA_LEN,
        "synthetic CIA needs at least {MIN_SYNTHETIC_CIA_LEN} bytes, got {len}"
    );
    let mut bytes: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
    bytes[..MIN_SYNTHETIC_CIA_LEN].fill(0);
    bytes[0..4].copy_from_slice(&0x20u32.to_le_bytes());
    bytes[8..12].copy_from_slice(&0x40u32.to_le_bytes());
    bytes[12..16].copy_from_slice(&0x40u32.to_le_bytes());
    bytes[TMD_START..TMD_START + 4].copy_from_slice(&0x0001_0004u32.to_be_bytes());
    bytes[TMD_TITLE_ID_AT..TMD_TITLE_ID_AT + 8].copy_from_slice(&title_id.to_be_bytes());
    bytes
}

/// A synthetic CIA embedding [`TITLE`] in its TMD, followed by a deterministic counting pattern.
fn fake_cia(d: &Path, len: usize) -> (PathBuf, Vec<u8>) {
    let bytes = synthetic_cia_bytes(TITLE, len);
    let path = d.join("input.cia");
    fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

fn opts(piece: u64) -> PackOptions {
    PackOptions {
        title_id: TITLE,
        version: 3,
        piece_bytes: piece,
        install_bytes: None,
    }
}

#[test]
fn pieces_are_in_order_hashed_and_join_back_to_the_input() {
    let d = dir("split");
    let (cia, bytes) = fake_cia(&d, 2500);
    let out = d.join("out");
    let packed = pack(&cia, &out, &opts(1000)).unwrap();
    let sizes: Vec<u64> = packed.pieces.iter().map(|p| p.size).collect();
    assert_eq!(sizes, vec![1000, 1000, 500]);
    assert_eq!(packed.total_bytes, 2500);
    let joined: Vec<u8> = packed
        .pieces
        .iter()
        .flat_map(|p| fs::read(out.join(&p.name)).unwrap())
        .collect();
    assert_eq!(joined, bytes);
    for (k, piece) in packed.pieces.iter().enumerate() {
        assert_eq!(piece.name, format!("title.cia.{k:03}"));
        assert_eq!(piece.sha256, sha(&fs::read(out.join(&piece.name)).unwrap()));
    }
}

#[test]
fn install_json_has_exactly_what_the_console_reads() {
    let d = dir("json");
    let (cia, bytes) = fake_cia(&d, 2000);
    let out = d.join("out");
    let packed = pack(
        &cia,
        &out,
        &PackOptions {
            install_bytes: Some(1900),
            ..opts(1000)
        },
    )
    .unwrap();
    let json: Value = serde_json::from_slice(&fs::read(&packed.install_json).unwrap()).unwrap();
    assert_eq!(packed.install_json, out.join("install.json"));
    assert_eq!(
        json,
        json!({
            "format": 1, "title_id": "00040000e0123400", "version": 3, "install_bytes": 1900,
            "pieces": [
                {"name": "title.cia.000", "size": 1000, "sha256": sha(&bytes[..1000])},
                {"name": "title.cia.001", "size": 1000, "sha256": sha(&bytes[1000..])},
            ],
        })
    );
    let default = pack(&cia, &d.join("out2"), &opts(1000)).unwrap();
    let json: Value = serde_json::from_slice(&fs::read(default.install_json).unwrap()).unwrap();
    assert_eq!(
        json["install_bytes"], 2000,
        "without a figure, the installed size is taken as the CIA's size"
    );
}

#[test]
fn an_exact_multiple_has_no_empty_last_piece() {
    let d = dir("exact");
    let (cia, _) = fake_cia(&d, 3000);
    assert_eq!(
        pack(&cia, &d.join("out"), &opts(1000))
            .unwrap()
            .pieces
            .len(),
        3
    );
}

#[test]
fn a_refused_input_writes_nothing() {
    let d = dir("refuse");
    let (cia, _) = fake_cia(&d, 2000);
    let not_cia = d.join("plain.bin");
    fs::write(&not_cia, vec![7u8; 2000]).unwrap();
    let empty = d.join("empty.cia");
    fs::write(&empty, b"").unwrap();
    for (input, options, why) in [
        (&not_cia, opts(1000), "not a CIA"),
        (&empty, opts(1000), "empty"),
        (&cia, opts(0), "piece size 0"),
        (
            &cia,
            opts(MAX_PIECE_BYTES + 1),
            "piece over the FAT32-safe limit",
        ),
        (&d.join("missing.cia"), opts(1000), "missing"),
    ] {
        let out = d.join(format!("out-{}", why.replace(' ', "-")));
        let error = pack(input, &out, &options).unwrap_err();
        assert!(
            matches!(error, Error::Usage(_) | Error::NotFound(_) | Error::Io(_)),
            "{why}: {error:?}"
        );
        assert!(
            !out.exists() || fs::read_dir(&out).unwrap().next().is_none(),
            "{why}: wrote something"
        );
    }
}

#[test]
fn a_mismatched_title_id_is_refused_and_writes_nothing() {
    let d = dir("mismatch");
    let (cia, _) = fake_cia(&d, 2000);
    let out = d.join("out");
    let wrong = PackOptions {
        title_id: OTHER_TITLE,
        ..opts(1000)
    };
    let err = pack(&cia, &out, &wrong).unwrap_err();
    let Error::Usage(msg) = err else {
        panic!("expected Error::Usage, got {err:?}");
    };
    assert!(
        msg.contains(&format!("{TITLE:016x}")) && msg.contains(&format!("{OTHER_TITLE:016x}")),
        "message must name both embedded and expected title ids: {msg}"
    );
    assert!(!out.exists(), "must write nothing on mismatched title id");
}

#[test]
fn a_truncated_or_corrupt_tmd_is_refused_and_writes_nothing() {
    let d = dir("bad-tmd");
    let valid = synthetic_cia_bytes(TITLE, 2000);

    let truncated = d.join("truncated.cia");
    fs::write(&truncated, &valid[..TMD_TITLE_ID_AT + 4]).unwrap();

    let short = d.join("short.cia");
    fs::write(&short, &valid[..0x80]).unwrap();

    let mut corrupt_bytes = valid;
    corrupt_bytes[TMD_START..TMD_START + 4].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
    let corrupt = d.join("corrupt.cia");
    fs::write(&corrupt, &corrupt_bytes).unwrap();

    for (path, label) in [
        (&truncated, "truncated-tmd"),
        (&short, "short-before-tmd"),
        (&corrupt, "corrupt-sig-type"),
    ] {
        let out = d.join(format!("out-{label}"));
        let err = pack(path, &out, &opts(1000)).unwrap_err();
        assert!(
            matches!(err, Error::Usage(_)),
            "{label}: expected Error::Usage, got {err:?}"
        );
        assert!(!out.exists(), "{label}: must not create output folder");
    }
}

/// Serves a valid synthetic CIA during the prefix check, then after `SeekFrom::Start(0)` serves
/// `fail_at` bytes (enough to finish `title.cia.000` and start `title.cia.001`) before failing
/// either with a read `io::Error` or an unexpected premature EOF.
struct MidPackFailure {
    bytes: Vec<u8>,
    pos: usize,
    rewound: bool,
    fail_at: usize,
    eof_instead_of_err: bool,
    watch_piece_0: PathBuf,
    saw_piece_0_on_disk: bool,
}

impl Read for MidPackFailure {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.rewound && self.pos >= self.fail_at {
            self.saw_piece_0_on_disk = self.watch_piece_0.is_file();
            if self.eof_instead_of_err {
                return Ok(0);
            }
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated mid-pack read error",
            ));
        }
        let cap = if self.rewound {
            (self.fail_at - self.pos).min(buf.len())
        } else {
            (self.bytes.len() - self.pos).min(buf.len())
        };
        if cap == 0 {
            return Ok(0);
        }
        buf[..cap].copy_from_slice(&self.bytes[self.pos..self.pos + cap]);
        self.pos += cap;
        Ok(cap)
    }
}

impl Seek for MidPackFailure {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            SeekFrom::Start(0) => {
                self.pos = 0;
                self.rewound = true;
                Ok(0)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unexpected seek",
            )),
        }
    }
}

#[test]
fn mid_pack_io_error_cleans_up_partial_pieces_and_writes_no_install_json() {
    let d = dir("cleanup");
    let bytes = synthetic_cia_bytes(TITLE, 2500);
    let total = bytes.len() as u64;
    let label = d.join("stream.cia");

    // Case 1: fresh output folder created by `pack` is removed completely along with `title.cia.000`.
    let fresh_out = d.join("fresh").join("nested-out");
    let mut reader = MidPackFailure {
        bytes: bytes.clone(),
        pos: 0,
        rewound: false,
        fail_at: 1200,
        eof_instead_of_err: false,
        watch_piece_0: fresh_out.join("title.cia.000"),
        saw_piece_0_on_disk: false,
    };
    let err = pack_reader(&mut reader, total, &label, &fresh_out, &opts(1000)).unwrap_err();
    assert!(
        matches!(err, Error::Io(_)),
        "expected Error::Io, got {err:?}"
    );
    assert!(
        reader.saw_piece_0_on_disk,
        "title.cia.000 must have existed before the mid-pack error triggered cleanup"
    );
    assert!(!fresh_out.join("title.cia.000").exists());
    assert!(!fresh_out.join("title.cia.001").exists());
    assert!(!fresh_out.join("install.json").exists());
    assert!(
        !d.join("fresh").exists(),
        "newly created output directories must be removed on failure"
    );

    // Case 2: pre-existing empty output folder stays existing and empty after cleanup.
    let existing_out = d.join("existing-out");
    fs::create_dir_all(&existing_out).unwrap();
    let mut reader = MidPackFailure {
        bytes: bytes.clone(),
        pos: 0,
        rewound: false,
        fail_at: 1200,
        eof_instead_of_err: false,
        watch_piece_0: existing_out.join("title.cia.000"),
        saw_piece_0_on_disk: false,
    };
    let err = pack_reader(&mut reader, total, &label, &existing_out, &opts(1000)).unwrap_err();
    assert!(
        matches!(err, Error::Io(_)),
        "expected Error::Io, got {err:?}"
    );
    assert!(reader.saw_piece_0_on_disk);
    assert!(existing_out.is_dir(), "pre-existing folder must remain");
    assert!(
        fs::read_dir(&existing_out).unwrap().next().is_none(),
        "pre-existing folder must be left completely empty"
    );

    // Case 3: unexpected premature EOF mid-stream is also an I/O error and cleans up partial pieces.
    let eof_out = d.join("eof-out");
    let mut eof_reader = MidPackFailure {
        bytes,
        pos: 0,
        rewound: false,
        fail_at: 1200,
        eof_instead_of_err: true,
        watch_piece_0: eof_out.join("title.cia.000"),
        saw_piece_0_on_disk: false,
    };
    let err = pack_reader(&mut eof_reader, total, &label, &eof_out, &opts(1000)).unwrap_err();
    assert!(
        matches!(err, Error::Io(_)),
        "premature EOF must return Error::Io, got {err:?}"
    );
    assert!(eof_reader.saw_piece_0_on_disk);
    assert!(!eof_out.exists());
}

#[test]
fn it_will_not_mix_into_a_folder_that_already_has_files() {
    let d = dir("mix");
    let (cia, _) = fake_cia(&d, 2000);
    let out = d.join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("other.txt"), b"x").unwrap();
    assert!(matches!(
        pack(&cia, &out, &opts(1000)),
        Err(Error::Usage(_))
    ));
    assert_eq!(fs::read(out.join("other.txt")).unwrap(), b"x");
}

#[test]
fn the_output_folder_is_a_plain_folder_the_publisher_accepts() {
    let d = dir("publisher");
    let (cia, _) = fake_cia(&d, 2500);
    let out = d.join("out");
    pack(&cia, &out, &opts(1000)).unwrap();
    let manifest = Manifest::scan(&out, "the-game", None, None).unwrap();
    assert_eq!(manifest.files.len(), 4, "three pieces and install.json");
}
