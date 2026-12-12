//! `save-relay uninstall` (#383): takes save-relay out of every Steam launch option, prunes its own
//! `localconfig.vdf` backups, says how to remove the Decky plugin, and with `--forget` removes the
//! stored sign-in and the state folders. Steam's side runs the built binary against a made-up
//! Steam folder; `--forget` runs in this process against a fake credential store, once per
//! platform family's folder layout (Windows, Mac, Linux).

#[path = "common/steam_games.rs"]
#[allow(dead_code)]
mod steam_games_fixture;

use save_relay::cli::run_with;
use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::local::{Config, LocalStore};
use save_relay::platform::{AppDirs, PathVars, Platform};
use save_relay::remote::MemoryRemote;
use save_relay::steam::launch;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const T0: u64 = 1_793_476_260;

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
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_root(label: &str) -> TempDir {
    let root = std::env::temp_dir().join(format!(
        "save-relay-uninstall-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    TempDir(root)
}

/// A made-up Steam folder with two users, each with wrapped games, and a machine around it.
struct Machine {
    root: TempDir,
    steam: PathBuf,
}

impl Machine {
    fn new() -> Machine {
        let root = temp_root("steam");
        let steam = root.join("steam");
        fs::create_dir_all(steam.join("steamapps")).unwrap();
        fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            "\"libraryfolders\"\n{\n}\n",
        )
        .unwrap();
        let wrap = |current: Option<&str>| launch::wrapped(current, "save-relay", Platform::Linux);
        let apps = [
            // Wrapped with nothing before it.
            (100, wrap(None)),
            // Wrapped around a command line.
            (200, wrap(Some("gamemoderun %command% -fps"))),
            // Not wrapped: must stay as it is.
            (300, "-novid".to_string()),
            // Wrapped around game arguments only.
            (400, wrap(Some("-novid"))),
        ];
        for user in ["123", "456"] {
            let config = steam.join("userdata").join(user).join("config");
            fs::create_dir_all(&config).unwrap();
            let mut body = String::new();
            for (id, option) in &apps {
                body.push_str(&format!(
                    "\"{id}\" {{ \"LaunchOptions\" \"{}\" }} ",
                    option.replace('\\', "\\\\").replace('"', "\\\"")
                ));
            }
            fs::write(
                config.join("localconfig.vdf"),
                format!(
                    "\"UserLocalConfigStore\"\n{{\n\"Software\" {{ \"Valve\" {{ \"Steam\" {{ \"apps\" {{ {body} }} }} }} }}\n}}\n"
                ),
            )
            .unwrap();
        }
        Machine { root, steam }
    }

    fn config_dir(&self, user: &str) -> PathBuf {
        self.steam.join("userdata").join(user).join("config")
    }

    fn option(&self, user: &str, app_id: u32) -> Option<String> {
        let text = fs::read_to_string(self.config_dir(user).join("localconfig.vdf")).unwrap();
        let parsed = save_relay::steam::vdf::parse(&text).unwrap();
        launch::launch_options(&parsed, app_id).filter(|text| !text.is_empty())
    }

    /// The built binary on this machine's folders; Steam counts as not running unless `running`.
    fn run(&self, args: &[&str], running: bool) -> Output {
        let home = self.root.join("home");
        fs::create_dir_all(&home).unwrap();
        Command::new(env!("CARGO_BIN_EXE_save-relay"))
            .args(args)
            .env("SAVE_RELAY_STEAM_DIR", &self.steam)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("LOCALAPPDATA", self.root.join("xdg-data"))
            .env("APPDATA", self.root.join("xdg-config"))
            .env(
                launch::TEST_STEAM_RUNNING_VAR,
                if running { "1" } else { "0" },
            )
            .output()
            .unwrap()
    }

    /// The names of the files in one user's config folder, sorted.
    fn files(&self, user: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.config_dir(user))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "not JSON ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// A save-relay backup name of the Nth day of a made-up run of days.
fn old_backup(day: u64) -> String {
    launch::backup_name("localconfig.vdf", 1_600_000_000 + day * 86_400)
}

#[test]
fn restores_every_previous_launch_option_for_every_user() {
    let machine = Machine::new();
    let output = machine.run(&["uninstall", "--json"], false);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope = json_of(&output);
    let data = &envelope["data"];
    assert_eq!(envelope["command"], "uninstall");
    assert_eq!(data["steam_found"], true);
    assert_eq!(data["changed"].as_array().unwrap().len(), 6);
    for user in ["123", "456"] {
        assert_eq!(machine.option(user, 100), None);
        assert_eq!(
            machine.option(user, 200).as_deref(),
            Some("gamemoderun %command% -fps")
        );
        assert_eq!(machine.option(user, 300).as_deref(), Some("-novid"));
        assert_eq!(machine.option(user, 400).as_deref(), Some("-novid"));
        // A backup of the wrapped file was written first, and it still holds the wrapped text.
        let backups: Vec<String> = machine
            .files(user)
            .into_iter()
            .filter(|name| name.ends_with(".bak"))
            .collect();
        assert_eq!(backups.len(), 1, "{user}");
        let backed_up = fs::read_to_string(machine.config_dir(user).join(&backups[0])).unwrap();
        assert!(backed_up.contains("wrap -- %command%"));
    }
    assert_eq!(data["backups_written"].as_array().unwrap().len(), 2);
    assert!(data["decky"].as_str().unwrap().contains("Decky"));
    let kept = data["kept"].as_array().unwrap();
    assert!(kept
        .iter()
        .any(|line| line.as_str().unwrap().contains("saves")));
    assert!(!machine
        .steam
        .join("userdata/.save-relay-install-wrap.lock")
        .exists());
    // A second run finds nothing to restore.
    let again = json_of(&machine.run(&["uninstall", "--json"], false));
    assert!(again["data"]["changed"].as_array().unwrap().is_empty());
}

#[test]
fn keeps_the_newest_backups_and_deletes_only_older_ones_it_made() {
    let machine = Machine::new();
    let config = machine.config_dir("123");
    for day in 0..5 {
        fs::write(config.join(old_backup(day)), format!("old {day}")).unwrap();
    }
    // Files that are not save-relay's own backups stay, however old and however named.
    let others = [
        "localconfig.vdf.bak",
        "localconfig.vdf.save-relay-notes.bak",
        "localconfig.vdf.save-relay-20200101T000000Z.bak.txt",
        "sharedconfig.vdf.save-relay-20200101T000000Z.bak",
    ];
    for name in others {
        fs::write(config.join(name), "not ours").unwrap();
    }
    let data = json_of(&machine.run(&["uninstall", "--json"], false))["data"].clone();
    let deleted: Vec<&str> = data["backups_deleted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap())
        .collect();
    // Five old plus this run's own: the newest three stay, the three oldest go.
    assert_eq!(deleted.len(), 3, "{deleted:?}");
    for day in 0..3 {
        assert!(!config.join(old_backup(day)).exists(), "day {day}");
        assert!(deleted.iter().any(|path| path.ends_with(&old_backup(day))));
    }
    for day in 3..5 {
        assert!(config.join(old_backup(day)).exists(), "day {day}");
    }
    for name in others {
        assert!(config.join(name).exists(), "{name}");
    }
    assert_eq!(data["backups_kept"].as_array().unwrap().len(), 3 + 1);
    // The other user had only this run's own backup: it stays.
    assert_eq!(
        machine
            .files("456")
            .iter()
            .filter(|name| name.ends_with(".bak"))
            .count(),
        1
    );
}

#[test]
fn dry_run_changes_and_deletes_nothing() {
    let machine = Machine::new();
    let config = machine.config_dir("123");
    for day in 0..5 {
        fs::write(config.join(old_backup(day)), "old").unwrap();
    }
    let before = fs::read(config.join("localconfig.vdf")).unwrap();
    let names = machine.files("123");
    let output = machine.run(&["uninstall", "--dry-run", "--json"], false);
    assert!(output.status.success());
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["dry_run"], true);
    assert_eq!(data["changed"].as_array().unwrap().len(), 6);
    assert_eq!(data["backups_deleted"].as_array().unwrap().len(), 2);
    assert!(data["backups_written"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(config.join("localconfig.vdf")).unwrap(), before);
    assert_eq!(machine.files("123"), names);
}

/// Steam forced running (the test seam of #329): refused before anything is read or written.
#[cfg(debug_assertions)]
#[test]
fn refuses_while_steam_runs_and_writes_nothing() {
    let machine = Machine::new();
    let config = machine.config_dir("123");
    for day in 0..5 {
        fs::write(config.join(old_backup(day)), "old").unwrap();
    }
    let before = fs::read(config.join("localconfig.vdf")).unwrap();
    let names = machine.files("123");
    for args in [
        &["uninstall", "--json"][..],
        &["uninstall", "--forget", "--yes", "--json"][..],
    ] {
        let output = machine.run(args, true);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(json_of(&output)["error"]["code"], "steam_running");
    }
    assert_eq!(fs::read(config.join("localconfig.vdf")).unwrap(), before);
    assert_eq!(machine.files("123"), names);
}

#[test]
fn leaves_saves_and_this_machines_state_alone_without_forget() {
    let machine = Machine::new();
    let saves = machine.root.join("home/Documents/Game/slot1.sav");
    let state = machine.root.join("xdg-data/save-relay/last/demo.json");
    let config = machine.root.join("xdg-config/save-relay/config.json");
    let mac_state = machine
        .root
        .join("home/Library/Application Support/save-relay/last/demo.json");
    let mac_config = machine
        .root
        .join("home/Library/Application Support/save-relay/config.json");
    for file in [&saves, &state, &config, &mac_state, &mac_config] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "keep me").unwrap();
    }
    let output = machine.run(&["uninstall", "--json"], false);
    assert!(output.status.success());
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["forgot"], false);
    assert!(data["removed"].as_array().unwrap().is_empty());
    for file in [&saves, &state, &config, &mac_state, &mac_config] {
        assert_eq!(fs::read_to_string(file).unwrap(), "keep me");
    }
}

#[test]
fn text_answer_names_what_was_restored_removed_and_kept() {
    let machine = Machine::new();
    let output = machine.run(&["uninstall"], false);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(text.contains("Restored 200"), "{text}");
    assert!(text.contains("Left in place: your saves"), "{text}");
    assert!(text.contains("Decky"), "{text}");
}

#[test]
fn without_a_steam_folder_it_still_succeeds() {
    let root = temp_root("nosteam");
    let missing = root.join("no-steam");
    let output = Command::new(env!("CARGO_BIN_EXE_save-relay"))
        .args(["uninstall", "--json"])
        .env("SAVE_RELAY_STEAM_DIR", &missing)
        .env("ProgramFiles(x86)", &missing)
        .env("HOME", root.join("home"))
        .env("USERPROFILE", root.join("home"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("LOCALAPPDATA", root.join("xdg-data"))
        .env("APPDATA", root.join("xdg-config"))
        .env(launch::TEST_STEAM_RUNNING_VAR, "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["steam_found"], false);
    assert!(data["changed"].as_array().unwrap().is_empty());
}

#[test]
fn prune_backups_is_exact_about_names() {
    let root = temp_root("prune");
    let config = root.join("userdata/7/config");
    fs::create_dir_all(&config).unwrap();
    for day in 0..4 {
        fs::write(config.join(old_backup(day)), "x").unwrap();
    }
    fs::write(config.join("localconfig.vdf"), "x").unwrap();
    let (deleted, kept) = launch::prune_backups(&root, 2, false).unwrap();
    assert_eq!(deleted.len(), 2);
    assert_eq!(kept.len(), 2);
    assert!(config.join("localconfig.vdf").exists());
    assert!(config.join(old_backup(3)).exists());
    assert!(config.join(old_backup(2)).exists());
    assert!(!config.join(old_backup(1)).exists());
    let (deleted, _) = launch::prune_backups(&root, 0, true).unwrap();
    assert_eq!(deleted.len(), 2);
    assert!(config.join(old_backup(3)).exists());
}

// ---- `--forget`, in process, against a fake credential store -------------------------------

/// Where one platform family keeps its folders under `root`.
struct Family {
    name: &'static str,
    home: &'static str,
    config: &'static str,
    data: &'static str,
}

const FAMILIES: [Family; 3] = [
    Family {
        name: "windows",
        home: "Users/Player",
        config: "Users/Player/AppData/Roaming",
        data: "Users/Player/AppData/Local",
    },
    // The Mac keeps config and data in one folder, so the state folder is one.
    Family {
        name: "mac",
        home: "Users/player",
        config: "Users/player/Library/Application Support",
        data: "Users/player/Library/Application Support",
    },
    Family {
        name: "linux",
        home: "home/player",
        config: "home/player/.config",
        data: "home/player/.local/share",
    },
];

const SERVER: &str = "https://cloud.example.org";
const USER: &str = "player";

struct Forgettable {
    root: TempDir,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
    saves: PathBuf,
    state_files: Vec<PathBuf>,
}

fn forgettable(family: &Family) -> Forgettable {
    let root = temp_root(family.name);
    let vars = PathVars {
        home: root.join(family.home),
        data: root.join(family.data),
        config: root.join(family.config),
        documents: None,
    };
    let dirs = AppDirs::from_vars(&vars);
    let store = LocalStore::new(dirs.clone());
    store
        .save_config(&Config {
            format: 1,
            server: SERVER.into(),
            user: USER.into(),
            root: "Save Relay".into(),
            device: "test".into(),
        })
        .unwrap();
    let state_files = vec![
        dirs.data.join("last/demo.json"),
        dirs.data.join("steam/cloud.json"),
        dirs.config.join("config.json"),
    ];
    for file in &state_files {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        if !file.exists() {
            fs::write(file, "{}").unwrap();
        }
    }
    // A save file in the game's own folder, which is never one of save-relay's.
    let saves = root.join(family.home).join("Documents/Game/slot1.sav");
    fs::create_dir_all(saves.parent().unwrap()).unwrap();
    fs::write(&saves, "progress").unwrap();
    let creds = MemoryStore::new();
    creds
        .set(
            &save_relay::creds::account(SERVER, USER).unwrap(),
            &Secret::new("app-password"),
        )
        .unwrap();
    Forgettable {
        root,
        store,
        vars,
        creds,
        saves,
        state_files,
    }
}

impl Forgettable {
    fn account(&self) -> String {
        save_relay::creds::account(SERVER, USER).unwrap()
    }

    /// `save-relay <args>` in this process with `stdin`; no Steam folder exists, Steam is not
    /// running. Returns the exit code and the output.
    fn run(&self, args: &[&str], stdin: &str) -> (i32, String) {
        let _env = NoSteam::new(&self.root);
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let mut out = Vec::new();
        let code = run_with(
            &args,
            &mut stdin.as_bytes(),
            &mut out,
            &MemoryRemote::new(),
            &self.creds,
            &self.store,
            &self.vars,
            T0,
        );
        (code, String::from_utf8(out).unwrap())
    }

    fn state_exists(&self) -> bool {
        self.state_files.iter().any(|file| file.exists())
    }

    fn signed_in(&self) -> bool {
        self.creds.get(&self.account()).unwrap().is_some()
    }
}

/// Holds the process-wide Steam variables for one in-process run: no Steam folder, no Steam
/// process.
struct NoSteam {
    _root: steam_games_fixture::SteamRootGuard,
}

impl NoSteam {
    fn new(root: &Path) -> NoSteam {
        let guard = steam_games_fixture::set_root(&root.join("no-steam"));
        std::env::set_var(launch::TEST_STEAM_RUNNING_VAR, "0");
        NoSteam { _root: guard }
    }
}

impl Drop for NoSteam {
    fn drop(&mut self) {
        std::env::remove_var(launch::TEST_STEAM_RUNNING_VAR);
    }
}

fn forget_removes_sign_in_and_state_but_not_saves(family: &Family) {
    let machine = forgettable(family);
    assert!(machine.signed_in() && machine.state_exists());
    let (code, out) = machine.run(&["uninstall", "--forget", "--yes", "--json"], "");
    assert_eq!(code, 0, "{} {out}", family.name);
    let envelope: Value = serde_json::from_str(out.trim()).unwrap();
    let data = &envelope["data"];
    assert_eq!(data["forgot"], true, "{}", family.name);
    assert!(!machine.signed_in(), "{}", family.name);
    assert!(!machine.state_exists(), "{}", family.name);
    assert!(
        !AppDirs::from_vars(&machine.vars).data.exists(),
        "{}",
        family.name
    );
    assert_eq!(
        fs::read_to_string(&machine.saves).unwrap(),
        "progress",
        "{}",
        family.name
    );
    // What was removed and what was kept are both listed.
    let removed: Vec<&str> = data["removed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert!(
        removed.iter().any(|line| line.contains("stored sign-in")),
        "{removed:?}"
    );
    assert!(
        removed.iter().any(|line| line.contains("state folder")),
        "{removed:?}"
    );
    let kept: Vec<&str> = data["kept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert!(kept.iter().any(|line| line.contains("your saves")));
    assert!(!kept.iter().any(|line| line.contains("stored sign-in")));
}

#[test]
fn forget_on_the_windows_layout() {
    forget_removes_sign_in_and_state_but_not_saves(&FAMILIES[0]);
}

#[test]
fn forget_on_the_mac_layout() {
    forget_removes_sign_in_and_state_but_not_saves(&FAMILIES[1]);
}

#[test]
fn forget_on_the_linux_layout() {
    forget_removes_sign_in_and_state_but_not_saves(&FAMILIES[2]);
}

#[test]
fn forget_is_asked_first_and_declined_by_default() {
    let machine = forgettable(&FAMILIES[2]);
    // JSON without --yes cannot ask: nothing is forgotten.
    let (code, out) = machine.run(&["uninstall", "--forget", "--json"], "y\n");
    assert_eq!(code, 0);
    assert_eq!(
        serde_json::from_str::<Value>(out.trim()).unwrap()["data"]["forgot"],
        false
    );
    assert!(machine.signed_in() && machine.state_exists());
    // Text mode, answer "n": nothing is forgotten, and the answer says so.
    let (code, out) = machine.run(&["uninstall", "--forget"], "n\n");
    assert_eq!(code, 0);
    assert!(out.contains("not confirmed"), "{out}");
    assert!(machine.signed_in() && machine.state_exists());
    // Text mode, answer "y": forgotten.
    let (code, _) = machine.run(&["uninstall", "--forget"], "y\n");
    assert_eq!(code, 0);
    assert!(!machine.signed_in() && !machine.state_exists());
    assert!(machine.saves.exists());
}

#[test]
fn forget_dry_run_lists_but_removes_nothing() {
    let machine = forgettable(&FAMILIES[0]);
    let (code, out) = machine.run(&["uninstall", "--forget", "--dry-run", "--json"], "");
    assert_eq!(code, 0);
    let data = serde_json::from_str::<Value>(out.trim()).unwrap()["data"].clone();
    assert_eq!(data["forgot"], false);
    assert!(!data["removed"].as_array().unwrap().is_empty());
    assert!(machine.signed_in() && machine.state_exists());
}

#[test]
fn uninstall_takes_no_positional_argument() {
    let machine = forgettable(&FAMILIES[2]);
    let (code, out) = machine.run(&["uninstall", "everything", "--json"], "");
    assert_ne!(code, 0);
    assert!(out.contains("usage"), "{out}");
    let envelope: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(envelope["command"], "uninstall");
}

#[test]
fn uninstall_works_from_a_renamed_binary_and_leaves_tokens_alone_without_forget() {
    let steam_machine = Machine::new();
    let config = steam_machine.config_dir("123");
    for day in 0..4 {
        fs::write(config.join(old_backup(day)), "old").unwrap();
    }
    // A directory whose name looks like a backup is skipped rather than failing prune.
    let dir_lookalike = config.join(old_backup(10));
    fs::create_dir_all(&dir_lookalike).unwrap();

    let done = launch::uninstall(
        &steam_machine.steam,
        Path::new("/downloads/save-relay-1.0.0-x86_64-unknown-linux-musl"),
        false,
        Platform::Linux,
        T0,
    )
    .unwrap();
    assert_eq!(done.removed.changed.len(), 6);
    assert_eq!(steam_machine.option("123", 100), None);
    assert_eq!(
        steam_machine.option("123", 200).as_deref(),
        Some("gamemoderun %command% -fps")
    );
    assert!(dir_lookalike.is_dir());

    // Without --forget, stored credentials and state survive.
    let machine = forgettable(&FAMILIES[2]);
    let (code, out) = machine.run(&["uninstall", "--json"], "");
    assert_eq!(code, 0, "{out}");
    assert!(machine.signed_in() && machine.state_exists());
}
