//! The `3ds` folder token (X17): `game-files/<app-id>/3ds/` holds what the New 3DS XL app
//! installs, beside android, ios, linux, macos and windows. Invented bytes only.
mod support_gamefiles;
use save_relay::gamefiles::manifest::Manifest;
use save_relay::gamefiles::publish::publish;
use save_relay::gamefiles::{HostOs, Layout};
use save_relay::remote::MemoryRemote;
use std::fs;
use support_gamefiles::{body, folder};

#[test]
fn the_token_is_exactly_3ds_and_round_trips() {
    assert_eq!(HostOs::Threeds.token(), "3ds");
    assert_eq!(HostOs::from_token("3ds"), Some(HostOs::Threeds));
}

#[test]
fn near_misses_are_refused() {
    for text in ["3DS", "3ds ", " 3ds", "horizon", "nintendo-3ds", "ds", ""] {
        assert_eq!(HostOs::from_token(text), None, "{text:?}");
    }
}

#[test]
fn the_other_five_tokens_are_unchanged() {
    for token in ["android", "ios", "linux", "macos", "windows"] {
        assert_eq!(HostOs::from_token(token).unwrap().token(), token);
    }
}

#[test]
fn a_publish_for_3ds_lands_in_the_3ds_folder() {
    let dir = folder("os-3ds").join("prepared");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("title.cia.000"), body(1, 700)).unwrap();
    let manifest = Manifest::scan(&dir, "the-game", None, None).unwrap();
    let remote = MemoryRemote::new();
    let done = publish(
        &remote,
        &dir,
        &manifest,
        &Layout::Standard,
        HostOs::Threeds,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(done.remote_root, "game-files/the-game/3ds");
    assert!(remote
        .read("game-files/the-game/3ds/manifest.json")
        .is_some());
    assert!(remote
        .read("game-files/the-game/3ds/files/title.cia.000")
        .is_some());
}
