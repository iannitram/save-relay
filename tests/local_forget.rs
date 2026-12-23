use save_relay::local::{Config, LocalStore, FORMAT};
use save_relay::platform::AppDirs;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "save-relay-local-forget-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dirs(root: &TempRoot) -> AppDirs {
    AppDirs {
        config: root.0.join("config").join("save-relay"),
        data: root.0.join("data").join("save-relay"),
    }
}

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

/// Seed every per-game record kind for `game`, each with recognizable bytes.
fn seed_game(data: &Path, game: &str) {
    write(
        &data.join("last").join(format!("{game}.json")),
        format!("last-{game}").as_bytes(),
    );
    write(
        &data.join("games").join(format!("{game}.json")),
        format!("game-{game}").as_bytes(),
    );
    write(
        &data.join("session").join(format!("{game}.json")),
        format!("session-{game}").as_bytes(),
    );
    write(
        &data.join("pending").join(format!("{game}.json")),
        format!("pending-{game}").as_bytes(),
    );
    write(
        &data.join("waiting").join(game),
        format!("waiting-{game}").as_bytes(),
    );
    write(
        &data.join("push-waiting").join(format!("{game}.json")),
        format!("push-waiting-{game}").as_bytes(),
    );
    write(
        &data.join("mark-waiting").join(format!("{game}.json")),
        format!("mark-waiting-{game}").as_bytes(),
    );
    write(
        &data
            .join("drive-claim-evidence")
            .join(format!("{game}.json")),
        format!("drive-claim-{game}").as_bytes(),
    );
    write(
        &data.join("ffi").join(format!("{game}.manifest.json")),
        format!("manifest-{game}").as_bytes(),
    );
    write(
        &data
            .join("safety")
            .join(game)
            .join("20260101T000000Z-1")
            .join("nested")
            .join("save.bin"),
        format!("safety-{game}").as_bytes(),
    );
}

fn seed_bystanders(dirs: &AppDirs, root: &TempRoot, game: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let config = Config {
        format: FORMAT,
        server: "https://cloud.example.org".into(),
        user: "me".into(),
        root: "save-relay".into(),
        device: "device".into(),
    };
    let store = LocalStore::new(dirs.clone());
    store.save_config(&config).unwrap();

    let saves = root.0.join("saves").join(game);
    let mut files = vec![
        (dirs.config.join("config.json"), Vec::new()),
        (
            dirs.config.join("credentials.dat"),
            b"secret-bytes".to_vec(),
        ),
        (dirs.data.join("game-files.json"), b"game-files".to_vec()),
        (
            dirs.data.join("ludusavi").join("cache.json"),
            b"ludusavi-cache".to_vec(),
        ),
        (
            dirs.data.join("steam").join("cloud.json"),
            b"steam-cloud".to_vec(),
        ),
        (saves.join("slot1.sav"), b"player-save".to_vec()),
    ];
    if let Some((path, _)) = files.first() {
        files[0].1 = fs::read(path).unwrap();
    }
    for (path, bytes) in &files[1..] {
        write(path, bytes);
    }
    seed_game(&dirs.data, "other-game");
    seed_game(&dirs.data, "demo-game");
    for (path, bytes) in &files[1..] {
        assert_eq!(fs::read(path).unwrap(), *bytes);
    }
    files
}

#[test]
fn forget_game_removes_only_that_games_records_in_order_and_is_idempotent() {
    let root = TempRoot::new("all");
    let d = dirs(&root);
    let store = LocalStore::new(d.clone());
    let game = "demo-game-slot-2";
    seed_game(&d.data, game);
    let bystanders = seed_bystanders(&d, &root, game);

    let removed = store.forget_game(game).unwrap();
    assert_eq!(
        removed,
        vec![
            "last",
            "game",
            "session",
            "pending",
            "waiting",
            "push-waiting",
            "mark-waiting",
            "drive-claim-evidence",
            "manifest",
            "safety",
        ]
    );

    assert!(!d.data.join("last").join(format!("{game}.json")).exists());
    assert!(!d.data.join("games").join(format!("{game}.json")).exists());
    assert!(!d.data.join("session").join(format!("{game}.json")).exists());
    assert!(!d.data.join("pending").join(format!("{game}.json")).exists());
    assert!(!d.data.join("waiting").join(game).exists());
    assert!(!d
        .data
        .join("push-waiting")
        .join(format!("{game}.json"))
        .exists());
    assert!(!d
        .data
        .join("mark-waiting")
        .join(format!("{game}.json"))
        .exists());
    assert!(!d
        .data
        .join("drive-claim-evidence")
        .join(format!("{game}.json"))
        .exists());
    assert!(!d
        .data
        .join("ffi")
        .join(format!("{game}.manifest.json"))
        .exists());
    assert!(!d.data.join("safety").join(game).exists());

    for (path, bytes) in &bystanders {
        assert_eq!(
            &fs::read(path).unwrap(),
            bytes,
            "changed {}",
            path.display()
        );
    }
    for other in ["other-game", "demo-game"] {
        assert!(d.data.join("last").join(format!("{other}.json")).is_file());
        assert!(d.data.join("games").join(format!("{other}.json")).is_file());
        assert!(d
            .data
            .join("session")
            .join(format!("{other}.json"))
            .is_file());
        assert!(d
            .data
            .join("pending")
            .join(format!("{other}.json"))
            .is_file());
        assert!(d.data.join("waiting").join(other).is_file());
        assert!(d
            .data
            .join("push-waiting")
            .join(format!("{other}.json"))
            .is_file());
        assert!(d
            .data
            .join("mark-waiting")
            .join(format!("{other}.json"))
            .is_file());
        assert!(d
            .data
            .join("drive-claim-evidence")
            .join(format!("{other}.json"))
            .is_file());
        assert!(d
            .data
            .join("ffi")
            .join(format!("{other}.manifest.json"))
            .is_file());
        assert!(d.data.join("safety").join(other).is_dir());
    }

    assert_eq!(store.forget_game(game).unwrap(), Vec::<String>::new());
}

#[test]
fn forget_game_reports_only_present_records_in_the_fixed_order() {
    let root = TempRoot::new("partial");
    let d = dirs(&root);
    let store = LocalStore::new(d.clone());
    let game = "demo-game-slot-2";
    write(
        &d.data.join("safety").join(game).join("copy").join("a.bin"),
        b"old",
    );
    write(
        &d.data.join("ffi").join(format!("{game}.manifest.json")),
        b"manifest",
    );
    write(&d.data.join("waiting").join(game), b"wait");
    write(&d.data.join("last").join(format!("{game}.json")), b"last");

    assert_eq!(
        store.forget_game(game).unwrap(),
        vec!["last", "waiting", "manifest", "safety"]
    );
    assert_eq!(
        store.forget_game("never-seen").unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn forget_game_drops_its_mirror_pending_id_and_keeps_the_others() {
    let root = TempRoot::new("mirror-pending");
    let d = dirs(&root);
    let store = LocalStore::new(d.clone());
    let game = "demo-game-slot-2";
    store.mark_mirror_pending(game).unwrap();
    store.mark_mirror_pending("other-game").unwrap();

    assert_eq!(store.forget_game(game).unwrap(), vec!["mirror-pending"]);
    assert_eq!(store.mirror_pending().unwrap(), vec!["other-game"]);
}

/// The desktop 3DS commands file one last-synced record per SD card: `forget` removes each of
/// the game's, and leaves a card's journal and staged set, and other games' records.
#[test]
fn forget_game_removes_the_last_synced_record_of_each_sd_card() {
    let root = TempRoot::new("cards");
    let d = dirs(&root);
    let store = LocalStore::new(d.clone());
    let game = "3ds-00040000e0000000";
    let cards = d.data.join("3ds").join(game);
    let other = d.data.join("3ds").join("3ds-00040000e0000001");
    write(&cards.join("0123456789abcdef").join("last.json"), b"one");
    write(&cards.join("fedcba9876543210").join("last.json"), b"two");
    write(&cards.join("fedcba9876543210").join("journal.json"), b"cut");
    write(
        &cards.join("fedcba9876543210").join("staging").join("main"),
        b"staged",
    );
    write(&cards.join("0011223344556677").join("journal.json"), b"cut");
    write(&cards.join("stray"), b"not a card");
    write(&other.join("0123456789abcdef").join("last.json"), b"other");

    assert_eq!(store.forget_game(game).unwrap(), vec!["card-last"]);
    assert!(!cards.join("0123456789abcdef").join("last.json").exists());
    assert!(!cards.join("fedcba9876543210").join("last.json").exists());
    assert_eq!(
        fs::read(cards.join("fedcba9876543210").join("journal.json")).unwrap(),
        b"cut"
    );
    assert_eq!(
        fs::read(cards.join("fedcba9876543210").join("staging").join("main")).unwrap(),
        b"staged"
    );
    assert!(cards.join("0011223344556677").join("journal.json").exists());
    assert_eq!(
        fs::read(other.join("0123456789abcdef").join("last.json")).unwrap(),
        b"other"
    );
    assert_eq!(store.forget_game(game).unwrap(), Vec::<String>::new());
}
