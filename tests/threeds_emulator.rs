//! Desktop Azahar (#397): where its folders are on each platform, the running check, and the
//! staged collect and apply of `threeds::desktop`. Invented title ids and bytes only.
#[path = "support/threeds_fixtures.rs"]
mod threeds_fixtures;

use save_relay::local::LocalStore;
use save_relay::platform::{AppDirs, Platform};
use save_relay::threeds::desktop::{self, PENDING_EXTDATA};
use save_relay::threeds::emulator::{
    self, locate, proc_names, refuse_running, tasklist_names, Env,
};
use save_relay::Error;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use threeds_fixtures::*;

/// An environment under `root`: `HOME`, `APPDATA` and any extra variables.
fn vars(root: &Path, extra: &[(&str, PathBuf)]) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    vars.insert("HOME".to_string(), root.join("home"));
    vars.insert("APPDATA".to_string(), root.join("roaming"));
    vars.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
    vars.into_iter()
        .map(|(k, v)| (k, v.to_string_lossy().into_owned()))
        .collect()
}

fn found(
    platform: Platform,
    vars: &BTreeMap<String, String>,
    current: Option<&Path>,
    exe: Option<&Path>,
    user_dir: Option<&Path>,
) -> save_relay::Result<emulator::Azahar> {
    let var = |name: &str| vars.get(name).cloned();
    let env = Env {
        platform,
        var: &var,
        current_dir: current.map(Path::to_path_buf),
        exe_dir: exe.map(Path::to_path_buf),
    };
    locate(&env, user_dir)
}

fn user_of(result: save_relay::Result<emulator::Azahar>) -> PathBuf {
    let azahar = result.unwrap();
    assert_eq!(azahar.sdmc, azahar.user.join("sdmc"));
    azahar.user
}

fn mkdir(path: &Path) -> PathBuf {
    fs::create_dir_all(path).unwrap();
    path.to_path_buf()
}

#[test]
fn windows_takes_the_user_folder_beside_the_exe_else_appdata() {
    let root = scratch("windows");
    let env = vars(&root, &[]);
    let w = Platform::Windows;
    assert!(matches!(
        found(w, &env, None, None, None),
        Err(Error::Usage(_))
    ));
    let roaming = mkdir(&root.join("roaming/Azahar"));
    assert_eq!(user_of(found(w, &env, None, None, None)), roaming);
    let exe = root.join("emulator");
    assert_eq!(user_of(found(w, &env, None, Some(&exe), None)), roaming);
    let portable = mkdir(&exe.join("user"));
    assert_eq!(user_of(found(w, &env, None, Some(&exe), None)), portable);
}

#[test]
fn linux_takes_user_here_else_xdg_and_names_every_other_install() {
    let root = scratch("linux");
    let env = vars(&root, &[]);
    let l = Platform::Linux;
    let native = mkdir(&root.join("home/.local/share/azahar-emu"));
    let here = root.join("here");
    assert_eq!(user_of(found(l, &env, Some(&here), None, None)), native);
    let data = mkdir(&root.join("data/azahar-emu"));
    let moved = vars(&root, &[("XDG_DATA_HOME", root.join("data"))]);
    assert_eq!(user_of(found(l, &moved, None, None, None)), data);
    let portable = mkdir(&here.join("user"));
    assert_eq!(user_of(found(l, &env, Some(&here), None, None)), portable);

    let flatpak = mkdir(&root.join("home/.var/app/org.azahar_emu.Azahar/data/azahar-emu"));
    mkdir(&root.join("home/.var/app/net.retrodeck.retrodeck/data/azahar-emu"));
    match found(l, &env, None, None, None) {
        Err(Error::Usage(message)) => {
            for kind in ["(native)", "(flatpak)", "(retrodeck)"] {
                assert!(message.contains(kind), "{message}");
            }
            assert!(message.contains("azahar-emu"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(user_of(found(l, &env, None, None, Some(&flatpak))), flatpak);
    assert!(matches!(
        found(l, &env, None, None, Some(&root.join("nowhere"))),
        Err(Error::Usage(_))
    ));
}

#[test]
fn macos_keeps_xdg_folders_that_exist_else_application_support() {
    let root = scratch("mac");
    let env = vars(&root, &[]);
    let m = Platform::Mac;
    let support = mkdir(&root.join("home/Library/Application Support/Azahar"));
    assert_eq!(user_of(found(m, &env, None, None, None)), support);
    // The config folder alone is enough for Azahar to stay on XDG.
    mkdir(&root.join("home/.config/azahar-emu"));
    assert!(found(m, &env, None, None, None).is_err());
    let xdg = mkdir(&root.join("home/.local/share/azahar-emu"));
    assert_eq!(user_of(found(m, &env, None, None, None)), xdg);
}

/// Azahar's config with a custom SD card at `sdmc`, written as Qt writes it.
fn config(sdmc: &str, extra: &str) -> String {
    format!(
        "[Data%20Storage]\nuse_custom_storage\\default=false\nuse_custom_storage=true\n\
         sdmc_directory\\default=false\nsdmc_directory={sdmc}\n{extra}[Layout]\nuse_virtual_sd=false\n"
    )
}

#[test]
fn the_custom_sd_card_of_the_qt_config_is_honoured_or_refused() {
    let root = scratch("custom");
    let env = vars(&root, &[]);
    let l = Platform::Linux;
    let user = mkdir(&root.join("home/.local/share/azahar-emu"));
    // As EmuDeck and RetroDECK set it: the config sits in XDG_CONFIG_HOME.
    let ini = root.join("home/.config/azahar-emu/qt-config.ini");
    let card = mkdir(&root.join("storage \u{e9}/azahar/sdmc"));
    let escaped = format!("\"{}/\"", card.display().to_string().replace('\\', "\\\\"))
        .replace('\u{e9}', "\\xe9");
    write(&ini, config(&escaped, "").as_bytes());
    let got = found(l, &env, None, None, None).unwrap();
    assert_eq!(got.user, user);
    assert_eq!(got.sdmc.join("x"), card.join("x"));
    // `--user-dir` naming the same folder reads the same config.
    assert_eq!(
        found(l, &env, None, None, Some(&user))
            .unwrap()
            .sdmc
            .join("x"),
        card.join("x")
    );

    for (text, why) in [
        (config("/nowhere/at/all", ""), "not a folder"),
        (config("relative/sdmc", ""), "not a folder"),
        (config("\"a\\q\"", ""), "cannot be read"),
        (
            config(
                &escaped,
                "use_virtual_sd\\default=false\nuse_virtual_sd=false\n",
            ),
            "virtual SD card is off",
        ),
    ] {
        write(&ini, text.as_bytes());
        match found(l, &env, None, None, None) {
            Err(Error::StateInvalid(message)) => assert!(message.contains(why), "{message}"),
            other => panic!("{why}: {other:?}"),
        }
    }

    // Qt's switches: on unless empty, `0` or `false` in any case. Azahar reads them so, and a
    // setting it honours is never passed over here.
    let plain = card.display().to_string().replace('\\', "\\\\");
    let with = |custom: &str, more: &str| {
        format!("[Data%20Storage]\nuse_custom_storage={custom}\nsdmc_directory={plain}\n{more}")
    };
    for text in [
        with("1", ""),
        with("True", ""),
        with("\"true\"", ""),
        with("yes", "use_virtual_sd=1\n"),
        with(
            "true",
            "use_custom_storage\\default=0\nuse_virtual_sd\\default=True\nuse_virtual_sd=false\n",
        ),
        // A byte-order mark before the first section.
        format!("\u{feff}{}", with("true", "")),
    ] {
        write(&ini, text.as_bytes());
        let got = found(l, &env, None, None, None).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        assert_eq!(got.sdmc.join("x"), card.join("x"), "{text:?}");
    }
    for text in [
        with("0", ""),
        with("FALSE", ""),
        with("", ""),
        with("true", "use_custom_storage\\default=1\n"),
    ] {
        write(&ini, text.as_bytes());
        assert_eq!(user_of(found(l, &env, None, None, None)), user, "{text:?}");
    }
    for text in [
        with("true", "use_virtual_sd=0\n"),
        with("false", "use_virtual_sd=False\n"),
        with("false", "use_virtual_sd=\n"),
        format!("\u{feff}{}", with("false", "use_virtual_sd=false\n")),
    ] {
        write(&ini, text.as_bytes());
        match found(l, &env, None, None, None) {
            Err(Error::StateInvalid(message)) => {
                assert!(
                    message.contains("virtual SD card is off"),
                    "{text:?}: {message}"
                )
            }
            other => panic!("{text:?}: {other:?}"),
        }
    }

    // Left at its default, the folder is the user folder's own, whatever path is written.
    write(
        &ini,
        b"[Data%20Storage]\nuse_custom_storage\\default=true\nuse_custom_storage=true\n\
          sdmc_directory=/nowhere\n",
    );
    assert_eq!(user_of(found(l, &env, None, None, None)), user);
}

#[test]
fn a_running_azahar_is_recognised_by_its_program_name() {
    let running = |name: &str| {
        let names = vec!["init".to_string(), name.to_string()];
        refuse_running(&move || Ok(names.clone()))
    };
    for name in [
        "azahar",
        "/app/bin/azahar",
        "C:\\Program Files\\Azahar\\azahar.exe",
        "/Applications/Azahar.app/Contents/MacOS/azahar",
        "/home/x/Applications/azahar.AppImage",
        "Azahar-2121.2.AppImage",
    ] {
        assert!(matches!(running(name), Err(Error::Busy(_))), "{name}");
    }
    for name in ["azahar-room", "save-relay", "/tmp/azahar/bash", ""] {
        assert!(running(name).is_ok(), "{name}");
    }
    assert!(matches!(
        refuse_running(&|| Err(Error::Io("no list".into()))),
        Err(Error::Io(_))
    ));
    assert_eq!(
        tasklist_names("\"System\",\"4\",\"Services\"\r\n\"azahar.exe\",\"10\",\"Console\"\r\n"),
        ["System", "azahar.exe"]
    );
}

#[test]
fn the_linux_check_reads_proc_and_fails_when_it_cannot() {
    let root = scratch("proc");
    assert!(proc_names(&root.join("missing")).is_err());
    assert!(proc_names(&root).is_err(), "an empty list was not read");
    write(&root.join("12/comm"), b"AppRun\n");
    write(
        &root.join("12/cmdline"),
        b"/tmp/.mount_x/usr/bin/azahar\0game\0",
    );
    write(&root.join("self/comm"), b"azahar\n");
    assert_eq!(
        proc_names(&root).unwrap(),
        ["AppRun", "/tmp/.mount_x/usr/bin/azahar"]
    );
}

/// The real check of this machine runs and finds this test.
#[test]
fn the_system_process_check_runs_here() {
    let names = emulator::system_processes().unwrap();
    assert!(
        names.iter().any(|n| n.contains("threeds_emulator")),
        "{names:?}"
    );
}

fn state(root: &Path) -> (PathBuf, LocalStore) {
    let store = LocalStore::new(AppDirs {
        config: root.join("config"),
        data: root.join("data"),
    });
    (root.join("journal.json"), store)
}

#[test]
fn collect_stages_the_set_with_its_times_and_the_waiting_extdata() {
    let root = scratch("collect");
    let save = TitleSave::generate_with(21, Extdata::Default);
    let id = save.extdata_ids()[0];
    let user = root.join("user");
    let sdmc = user.join("sdmc");
    save.write_emulator(&user);
    let main = title_data_dir(&user, save.title).join("00000001/main");
    let then = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::options()
        .write(true)
        .open(&main)
        .unwrap()
        .set_modified(then)
        .unwrap();
    let staging = root.join("staging");
    write(&staging.join("savedata/left over"), b"old");

    desktop::collect(&sdmc, save.title, &[id], &staging).unwrap();
    assert_eq!(walk(&staging), save.set_paths());
    assert_eq!(
        fs::metadata(staging.join("savedata/main"))
            .unwrap()
            .modified()
            .unwrap(),
        then
    );
    assert_eq!(desktop::titles(&sdmc).unwrap(), [save.title]);

    // An extdata folder in lower case is the same folder.
    let upper = extdata_dir(&user, id);
    let lower = upper.with_file_name(id.to_string());
    fs::rename(&upper, &lower).unwrap();
    desktop::collect(&sdmc, save.title, &[id], &staging).unwrap();
    assert_eq!(walk(&staging), save.set_paths());

    // Without its folder, the copy still waiting stands for the extdata.
    let waiting = title_data_dir(&user, save.title)
        .join(PENDING_EXTDATA)
        .join(id.to_string());
    fs::create_dir_all(waiting.parent().unwrap()).unwrap();
    fs::rename(lower.join("user"), &waiting).unwrap();
    fs::remove_dir_all(&lower).unwrap();
    desktop::collect(&sdmc, save.title, &[id], &staging).unwrap();
    assert_eq!(walk(&staging), save.set_paths());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn apply_refuses_a_running_azahar_and_writes_nothing() {
    let root = scratch("running");
    let save = TitleSave::generate_with(22, Extdata::Default);
    let user = root.join("user");
    save.write_emulator(&user);
    let staging = root.join("staging");
    save.played(1).write_set(&staging);
    let before = walk(&user);
    let (journal, store) = state(&root);
    let result = desktop::apply(
        &staging,
        &user.join("sdmc"),
        save.title,
        &save.extdata_ids(),
        &journal,
        &store,
        &|| Ok(vec!["azahar".into()]),
    );
    assert!(matches!(result, Err(Error::Busy(_))), "{result:?}");
    assert_eq!(walk(&user), before);
    let (now, _) = TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
    assert_eq!(now, save);
    assert!(!journal.exists());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_on_the_card_is_never_followed() {
    use std::os::unix::fs::symlink;
    let root = scratch("links");
    let save = TitleSave::generate_with(23, Extdata::Default);
    let user = root.join("user");
    let sdmc = user.join("sdmc");
    let outside = mkdir(&root.join("outside"));
    write(&outside.join("secret"), b"not a save");
    save.write_emulator(&user);
    let (journal, store) = state(&root);
    let staging = root.join("staging");
    save.played(2).write_set(&root.join("pulled"));
    let data = title_data_dir(&user, save.title);

    for link in [
        data.join("00000001/link"),
        data.join("00000001/deeper"),
        extdata_dir(&user, save.extdata_ids()[0]).join("user/link"),
    ] {
        symlink(&outside, &link).unwrap();
        for result in [
            desktop::collect(&sdmc, save.title, &save.extdata_ids(), &staging),
            desktop::check_ready(&sdmc, save.title, &save.extdata_ids())
                .and_then(|()| desktop::collect(&sdmc, save.title, &save.extdata_ids(), &staging)),
        ] {
            match result {
                Err(Error::StateInvalid(message)) => {
                    assert!(message.contains("symbolic link"), "{message}")
                }
                other => panic!("{other:?}"),
            }
        }
        fs::remove_file(link).unwrap();
    }
    // The save folder itself as a link: nothing is read from or written through it.
    fs::remove_dir_all(data.join("00000001")).unwrap();
    symlink(&outside, data.join("00000001")).unwrap();
    assert!(desktop::collect(&sdmc, save.title, &save.extdata_ids(), &staging).is_err());
    assert!(desktop::apply(
        &root.join("pulled"),
        &sdmc,
        save.title,
        &save.extdata_ids(),
        &journal,
        &store,
        &no_processes,
    )
    .is_err());
    assert_eq!(walk(&outside), ["secret"]);
    fs::remove_dir_all(root).unwrap();
}
