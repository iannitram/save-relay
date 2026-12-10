//! Cutting a CIA into pieces a cloud and the console can handle (X18): `save-relay` splits the
//! file, hashes each piece and writes `install.json`, which the console's install core reads.
//! Synthetic bytes only: a header-sized prefix and a counting pattern, never a real title.
use save_relay::gamefiles::manifest::Manifest;
use save_relay::threeds::pack::{pack, PackOptions, MAX_PIECE_BYTES};
use save_relay::Error;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;

const TITLE: u64 = 0x0004_0000_0012_3400;

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("save-relay-pack-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// A CIA-shaped file: the header size field (0x2020, little endian) then a counting pattern.
fn fake_cia(d: &std::path::Path, len: usize) -> (PathBuf, Vec<u8>) {
    let mut bytes: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
    bytes[..4].copy_from_slice(&0x2020u32.to_le_bytes());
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
            "format": 1, "title_id": "0004000000123400", "version": 3, "install_bytes": 1900,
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
