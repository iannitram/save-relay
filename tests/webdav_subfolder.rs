//! A Nextcloud installed in a subfolder of its site (#898): its hrefs carry the whole path, so a
//! folder's own entry must be known by the whole path too. Invented bytes, no network.

#[path = "common/fake_dav.rs"]
mod fake_dav;

use fake_dav::FakeDav;
use save_relay::creds::Secret;
use save_relay::mirror::tree::{copy_tree, CopyOptions};
use save_relay::remote::{ensure_dir, MemoryRemote, Precondition, Remote};
use save_relay::webdav::{files_url, WebDav};

/// The WebDAV client on a server at `site`.
fn nextcloud(site: &str) -> WebDav {
    let files = files_url(site, "alex").unwrap();
    WebDav::new(&files, "alex", Secret::new("pw"), FakeDav::new())
}

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Scratch {
    let dir = std::env::temp_dir().join(format!("save-relay-subfolder-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

#[test]
fn a_folder_is_not_its_own_child_wherever_the_server_is_installed() {
    for site in [
        "https://cloud.test",
        "https://cloud.test/nextcloud",
        "https://cloud.test/my/cloud/",
    ] {
        let dav = nextcloud(site);
        ensure_dir(&dav, "save-relay/demo game/history").unwrap();
        dav.put("save-relay/demo game/a.sav", b"one", &Precondition::Absent)
            .unwrap();
        let names = |dir: &str| -> Vec<String> {
            let entries = dav.list(dir).unwrap();
            entries.into_iter().map(|entry| entry.name).collect()
        };
        assert_eq!(names(""), ["save-relay"], "{site}");
        assert_eq!(names("save-relay"), ["demo game"], "{site}");
        assert_eq!(
            names("save-relay/demo game"),
            ["a.sav", "history"],
            "{site}"
        );
        assert!(names("save-relay/demo game/history").is_empty(), "{site}");
    }
}

#[test]
fn a_game_with_a_save_named_like_its_folder_copies_to_the_other_cloud() {
    let from = nextcloud("https://cloud.test/nextcloud");
    let to = MemoryRemote::new();
    ensure_dir(&from, "save-relay/demo/slot").unwrap();
    from.put("save-relay/demo/slot/slot", b"saved", &Precondition::Absent)
        .unwrap();
    let work = scratch();
    let report = copy_tree(
        &from,
        &to,
        "save-relay/demo",
        &CopyOptions { dry_run: false },
        &work.0,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(report.copied, ["save-relay/demo/slot/slot"]);
    assert!(report.verified);
    assert_eq!(to.get("save-relay/demo/slot/slot").unwrap().0, b"saved");
}
