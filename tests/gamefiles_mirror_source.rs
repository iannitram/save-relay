//! Installing from either cloud (X12): `MirrorSource` reads the primary and falls back to the
//! secondary for the manifest and for every range, so a download survives the primary going down
//! mid-file, and the engine's SHA-256 check still decides what is published. In-memory sources,
//! invented bytes only.
mod support_gamefiles;

use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::gamefiles::engine::{self, Options};
use save_relay::gamefiles::mirror::MirrorSource;
use save_relay::gamefiles::GameSource;
use save_relay::http::{Request, Response, Transport};
use save_relay::local::{Config, MirrorConfig};
use save_relay::service::{self, token_account, Service};
use save_relay::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use support_gamefiles::*;

const APP: &str = "game-one";
const BIG: &str = "big.bin";

struct RotatingFallback;

impl Transport for RotatingFallback {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        match request.url.as_str() {
            "https://oauth2.googleapis.com/token" => {
                Err(Error::Unreachable("primary unavailable".into()))
            }
            "https://api.dropboxapi.com/oauth2/token" => Ok(Response::new(
                200,
                br#"{"access_token":"secondary-access","expires_in":3600,"refresh_token":"secondary-rotated"}"#.to_vec(),
            )),
            "https://content.dropboxapi.com/2/files/download" => {
                Ok(Response::new(200, b"secondary manifest".to_vec()))
            }
            _ => Err(Error::Unreachable("unexpected request".into())),
        }
    }
}

#[test]
fn secondary_refresh_rotation_is_saved_when_primary_is_unreachable() {
    let store = MemoryStore::new();
    let primary_account = token_account(Service::Gdrive, "primary-user").unwrap();
    let secondary_account = token_account(Service::Dropbox, "secondary-user").unwrap();
    store
        .set(&primary_account, &Secret::new("primary-refresh"))
        .unwrap();
    store
        .set(&secondary_account, &Secret::new("secondary-refresh"))
        .unwrap();
    let config = Config {
        format: 1,
        server: "gdrive".into(),
        user: "primary-user".into(),
        root: "save-relay".into(),
        device: "device".into(),
    };
    let mirror = MirrorConfig {
        format: 1,
        server: "dropbox".into(),
        user: "secondary-user".into(),
    };
    let clients = save_relay::clients::ClientSet::shipped();
    let transport: Arc<dyn Transport> = Arc::new(RotatingFallback);
    let opened = service::open_game_source_with_mirror(
        &config,
        Some(&mirror),
        &store,
        transport,
        save_relay::stamp::now,
        &clients,
    )
    .unwrap();
    let result = service::storing_game_rotation(&opened, &store, || {
        opened
            .source
            .read_bounded("game-files/example-game/linux/manifest.json", 1024)
    });
    assert_eq!(result.unwrap(), b"secondary manifest");
    assert_eq!(
        store.get(&secondary_account).unwrap().unwrap().expose(),
        "secondary-rotated"
    );
}

fn options() -> Options {
    Options {
        chunk: 1000,
        retries: 0,
        sleep: Arc::new(|_| {}),
        ..Options::default()
    }
}

fn two(big: &[u8]) -> (Arc<MemorySource>, Arc<MemorySource>) {
    let small = body(2, 300);
    let files: [(&str, &[u8]); 2] = [(BIG, big), ("dir/small.bin", &small)];
    (
        MemorySource::new(APP, &files),
        MemorySource::new(APP, &files),
    )
}

fn path(file: &str) -> String {
    format!("game-files/{APP}/{OS}/files/{file}")
}

fn manifest_path() -> String {
    format!("game-files/{APP}/{OS}/manifest.json")
}

fn down(source: &MemorySource) {
    *source.fail_reads.lock().unwrap() = 1000;
    *source.fail_next.lock().unwrap() = 1000;
}

fn run(
    a: &MemorySource,
    b: &MemorySource,
    name: &str,
) -> (save_relay::Result<save_relay::gamefiles::Progress>, PathBuf) {
    let root = folder(name);
    let mirror = MirrorSource::new(a, b);
    let result = engine::run(
        &mirror,
        APP,
        &root.join("game"),
        &root.join("state"),
        &options(),
        &AtomicBool::new(false),
        &mut |_| {},
    );
    (result, root.join("game"))
}

#[test]
fn it_names_itself_so_a_resume_is_never_mixed_up_with_one_cloud() {
    let (a, b) = two(&body(1, 10));
    assert_eq!(MirrorSource::new(&*a, &*b).service(), "mirror");
}

#[test]
fn a_primary_that_is_down_installs_everything_from_the_secondary() {
    let big = body(1, 4500);
    let (a, b) = two(&big);
    down(&a);
    let (result, game) = run(&a, &b, "mirror-down");
    result.unwrap();
    assert_eq!(fs::read(game.join(BIG)).unwrap(), big);
    assert!(b.bytes_fetched() > 0);
}

#[test]
fn the_primary_dying_mid_file_hands_the_rest_to_the_secondary_despite_another_identity() {
    let big = body(1, 4500);
    let (a, b) = two(&big);
    a.revs
        .lock()
        .unwrap()
        .insert(path(BIG), "dropbox-rev-7".into());
    b.revs
        .lock()
        .unwrap()
        .insert(path(BIG), "drive-file:version-3".into());
    a.set_hook(|_, start, _, answer| {
        if start >= 2000 {
            Err(Error::Unreachable("down".into()))
        } else {
            Ok(answer)
        }
    });
    let (result, game) = run(&a, &b, "mirror-mid");
    result.unwrap();
    assert_eq!(fs::read(game.join(BIG)).unwrap(), big);
    let from_b: Vec<u64> = b
        .fetches()
        .into_iter()
        .filter(|(p, _, _)| *p == path(BIG))
        .map(|(_, start, _)| start)
        .collect();
    assert!(
        !from_b.is_empty() && from_b.iter().all(|s| *s >= 2000),
        "the secondary is asked only for what is left: {from_b:?}"
    );
}

#[test]
fn a_manifest_only_the_secondary_has_is_installed_from_the_secondary() {
    let big = body(1, 2500);
    let (a, b) = two(&big);
    a.files.lock().unwrap().remove(&manifest_path());
    let (result, game) = run(&a, &b, "mirror-manifest");
    result.unwrap();
    assert_eq!(fs::read(game.join(BIG)).unwrap(), big);
}

#[test]
fn no_manifest_on_either_cloud_is_not_yet_uploaded_and_installs_nothing() {
    let (a, b) = two(&body(1, 100));
    a.files.lock().unwrap().remove(&manifest_path());
    b.files.lock().unwrap().remove(&manifest_path());
    let (result, game) = run(&a, &b, "mirror-none");
    assert!(
        matches!(result, Err(Error::NotYetUploaded(_))),
        "{result:?}"
    );
    assert!(!game.join(BIG).exists());
}

#[test]
fn a_stale_secondary_never_publishes_a_wrong_file_and_a_good_one_installs_afterwards() {
    let big = body(1, 4500);
    let (a, b) = two(&big);
    let mut stale = big.clone();
    stale[3000] ^= 0xff; // same length, one bad byte beyond where the primary stops
    b.files.lock().unwrap().insert(path(BIG), stale);
    a.set_hook(|_, start, _, answer| {
        if start >= 2000 {
            Err(Error::Unreachable("down".into()))
        } else {
            Ok(answer)
        }
    });
    let (result, game) = run(&a, &b, "mirror-stale");
    assert!(result.is_err(), "the SHA-256 check refuses the mixed file");
    assert!(!game.join(BIG).exists());
    b.files.lock().unwrap().insert(path(BIG), big.clone());
    let (again, game) = run(&a, &b, "mirror-stale");
    again.unwrap();
    assert_eq!(fs::read(game.join(BIG)).unwrap(), big);
}
