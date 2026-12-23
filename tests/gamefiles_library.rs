//! `gamefiles::library::published` (#733): the sorted union of what two clouds publish for one
//! operating system. Invented app ids and bytes only.

use save_relay::creds::Secret;
use save_relay::error::Class;
use save_relay::gamefiles::library::{published, Published, PublishedGame};
use save_relay::gamefiles::HostOs;
use save_relay::http::{Request, Response, Transport};
use save_relay::remote::{ensure_dir, MemoryRemote, Precondition, Remote};
use save_relay::webdav::WebDav;
use std::sync::Arc;

/// A cloud holding one file at each of `files`.
fn cloud(files: &[&str]) -> MemoryRemote {
    let remote = MemoryRemote::new();
    for path in files {
        let (dir, _) = path.rsplit_once('/').unwrap();
        ensure_dir(&remote, dir).unwrap();
        remote.put(path, b"{}", &Precondition::Any).unwrap();
    }
    remote
}

fn game(app_id: &str, clouds: &[&str]) -> PublishedGame {
    PublishedGame {
        app_id: app_id.into(),
        clouds: clouds.iter().map(|c| c.to_string()).collect(),
    }
}

fn list(one: &MemoryRemote, two: &MemoryRemote) -> save_relay::Result<Published> {
    published(&[("one", one), ("two", two)], HostOs::Android)
}

#[test]
fn the_union_of_two_clouds_is_sorted_and_names_where_each_app_is() {
    let one = cloud(&[
        "game-files/zebra/android/manifest.json",
        "game-files/both/android/manifest.json",
    ]);
    let two = cloud(&[
        "game-files/both/android/manifest.json",
        "game-files/apple/android/manifest.json",
    ]);
    let found = list(&one, &two).unwrap();
    assert_eq!(
        found.games,
        [
            game("apple", &["two"]),
            game("both", &["one", "two"]),
            game("zebra", &["one"]),
        ]
    );
    assert!(found.unreachable.is_empty() && found.reauth_needed.is_empty());
}

#[test]
fn only_an_app_with_this_systems_manifest_and_a_valid_name_is_listed() {
    let one = cloud(&[
        "game-files/listed/android/manifest.json",
        "game-files/console-only/3ds/manifest.json",
        "game-files/desktop-only/linux/manifest.json",
        "game-files/half-published/android/files/a.bin",
        "game-files/flat-rc3/manifest.json",
        "game-files/flat-rc3/files/a.bin",
        "game-files/Bad Name/android/manifest.json",
        "game-files/.hidden/android/manifest.json",
        "game-files/a-file",
    ]);
    ensure_dir(&one, "game-files/folder-manifest/android/manifest.json").unwrap();
    let found = published(&[("one", &one)], HostOs::Android).unwrap();
    assert_eq!(found.games, [game("listed", &["one"])]);
}

#[test]
fn an_empty_service_publishes_nothing() {
    let found = list(&MemoryRemote::new(), &cloud(&["save-relay/x"])).unwrap();
    assert!(found.games.is_empty() && found.unreachable.is_empty());
}

#[test]
fn a_cloud_that_is_down_is_named_and_the_other_still_answers() {
    let one = cloud(&["game-files/first/android/manifest.json"]);
    let two = cloud(&["game-files/second/android/manifest.json"]);
    one.set_reachable(false);
    let found = list(&one, &two).unwrap();
    assert_eq!(found.games, [game("second", &["two"])]);
    assert_eq!(found.unreachable, ["one"]);
}

#[test]
fn every_cloud_down_is_the_offline_error() {
    let (one, two) = (MemoryRemote::new(), MemoryRemote::new());
    one.set_reachable(false);
    two.set_reachable(false);
    assert_eq!(list(&one, &two).unwrap_err().code(), "server_unreachable");
}

/// A Nextcloud that answers every request with one status.
struct Always(u16);
impl Transport for Always {
    fn send(&self, _: &Request) -> save_relay::Result<Response> {
        Ok(Response::new(self.0, ""))
    }
}

fn nextcloud(status: u16) -> WebDav {
    WebDav::new(
        "https://cloud.example/remote.php/dav/files/player",
        "player",
        Secret::new("invented"),
        Arc::new(Always(status)),
    )
}

#[test]
fn a_busy_or_broken_nextcloud_counts_as_down_for_now() {
    let healthy = cloud(&["game-files/second/android/manifest.json"]);
    for status in [429, 500, 502, 503] {
        let dav = nextcloud(status);
        let both: [(&str, &dyn Remote); 2] = [("nextcloud", &dav), ("dropbox", &healthy)];
        let found = published(&both, HostOs::Android).unwrap();
        assert_eq!(found.games, [game("second", &["dropbox"])], "{status}");
        assert_eq!(found.unreachable, ["nextcloud"], "{status}");
        let alone = published(&both[..1], HostOs::Android).unwrap_err();
        assert_eq!(alone.class(), Class::Retryable, "{status}");
    }
}

#[test]
fn a_rejected_sign_in_is_named_and_is_the_error_only_when_no_cloud_answers() {
    let dav = nextcloud(401);
    let other = cloud(&["game-files/second/android/manifest.json"]);
    let both: [(&str, &dyn Remote); 2] = [("other", &other), ("nextcloud", &dav)];
    let found = published(&both, HostOs::Android).unwrap();
    assert_eq!(found.games, [game("second", &["other"])]);
    assert_eq!(found.reauth_needed, ["nextcloud"]);
    assert!(found.unreachable.is_empty());
    other.set_reachable(false);
    let none = published(&both, HostOs::Android).unwrap_err();
    assert_eq!(none.code(), "auth_failed");
}

#[test]
fn a_failure_that_is_neither_down_nor_a_sign_in_is_returned() {
    let dav = nextcloud(400);
    let healthy = cloud(&["game-files/second/android/manifest.json"]);
    let both: [(&str, &dyn Remote); 2] = [("other", &healthy), ("nextcloud", &dav)];
    let error = published(&both, HostOs::Android).unwrap_err();
    assert_eq!(error.class(), Class::Fatal);
}
