# The 3DS save set and layouts

save-relay's one contract for 3DS saves (#393). The console app (#341, `3ds/`), the Azahar-Universal fork (iannitram/Azahar-Universal #3, #16, #4, #6) and any later 3DS client read and write the same save set, so a save moves between any two of them through the service. The code is `src/threeds/layout.rs` (`threeds::layout`); its tests are `tests/threeds_layout.rs`, synthetic strings and invented title ids only.

**Status (2026-12-05).** The Azahar side is built and unit-tested in the fork (PRs #22 and #23 there, open). The console app is not built yet. One fact is shown on a device: on one title, a Checkpoint backup of the console's save maps file for file onto Azahar's `data/00000001/` on the Galaxy Tab S12+, and Azahar needs its own `00000001.metadata` beside it (#341, device test). Everything else is marked below as **from source** (read in a primary source, which is the emulator's, the packager's or this repo's own code, and not run on a device) or **unverified** (not read in a primary source, or worked out from one). **Verified** is kept for facts shown on a device, and **unknown** marks what could not be checked. The owner's gate is #399.

**No game data, ever.** No game files, saves from real games, `boot9.bin`, `movable.sed`, `seeddb.bin`, `aes_keys.txt`, seeds or other keys or dumps go into this repo, a PR, CI, a release, a log or an issue. Tests use invented ids and synthetic bytes (#394).

## The contract

Rulings of 2026-12-05 by the owner and the PM, recorded on #341, #393, Azahar-Universal #4, #6, #22 and #23.

1. **One relay game per title.** The game id is `3ds-<title id>`, the title id as 16 lowercase hex digits (`3ds-00040000e00abc00`). Only application titles (high half `00040000`) have one. Update (`0004000e`) and DLC (`0004008c`) title ids are refused: they carry no save. Any other high half is refused too, demos (`00040002`) included: they are after 1.0 (PM ruling 2026-12-05), because a demo's save rarely carries over to the full game and a demo has its own title id.
2. **Two kinds of file in the save set:**
   - `savedata/<path>`: the files of the title's save data archive. On Azahar they live in `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/title/00040000/<title id low>/data/00000001/`.
   - `extdata/<extdata id, 8 lowercase hex>/<path>`: the files of the title's extdata archive. On Azahar they are the files of `user/` in the title's extdata folder.

   `<path>` is the file's path inside its archive, `/`-separated (`a/b.bin`). Every name in it is printable ASCII (spaces and punctuation allowed, no control characters), because the console's FS takes ASCII names only (PM ruling 2026-12-05). A set with any other name is refused at push on every side, so the service never holds a set the console cannot write; the console app keeps its own ASCII check (`3ds/src/ctr_fs/path.rs`) as a second guard. Nothing else is ever in the set.
3. **Archive metadata is never in the set.** Each device keeps its own:
   - Azahar's `data/00000001.metadata` (16 bytes of archive format info);
   - the extdata folder's `metadata`, `icon` and `boss/` (SpotPass data, a separate archive).

   A pull into a device without the save's metadata is refused with "start the game once": the values are the ones the game passed when it formatted its save, and without the file Azahar's `Format` deletes `00000001/`, pulled files and all. When the device has no extdata folder at all for the title, the save is pulled and the extdata waits and is retried on every later sync. An extdata folder without its `metadata` is refused.
4. **The extdata id.** By default it is the title id's low half shifted right by 8 (the unique id), as Azahar's own "Open extra data" menu and console save managers use. A client that can read the title's exheader passes the exheader's id instead; a title with more than one gets one `extdata/<id>/` folder for each (Azahar-Universal #4). Refused: `0`, anything over 32 bits, and `0xF0000000` and up (shared and system extdata, never synced). When the set's extdata id is not the one this device expects for the title, the pull is refused and the message names both ids.
5. **First sync.** A title's first sync on a device (no last-synced record for that title there) prefers the service's copy whenever one exists; the local save goes to the backups. After that, the 3DS route's conflict rule applies: newest wins, the older copy is kept as a restorable backup (#300, Q9; SPEC M21). In the engine's words: on a `Conflict` with no last-synced record, the client passes `Resolve::KeepServer`, which uploads the local save as a history entry before it pulls. **A tie goes to the service's copy** too, so the local copy goes to the backups (PM ruling on #428). The rule is code: `threeds::tie` (`newest_wins(local, service)` on two times, `resolve_conflict(&report)` on the engine's `Conflict` report). The console app and the Azahar fork must call this one rule, never their own. The time a client hands the rule must be one it can stand behind: the console keeps none for a save, so its app dates a changed save to the last time it saw the old one, and to `0` when it has no such time (`3ds/src/seen.rs`).
6. **The manifest.** Format `"2"` (a string, as `Manifest` writes it), `saves_from: "launcher"` with `saves: {}`, `include: ["savedata/**", "extdata/**"]` (either order), `exclude: []`, `strict_scope: true`. `threeds::layout::manifest` builds it.
7. **Hashing and JSON exactly as `scan` does.** SHA-256 of the raw bytes as 64 lowercase hex digits, `size` in bytes, `mtime` in whole seconds, files sorted by the bytes of their UTF-8 path, any path segment starting `.save-relay-` skipped (`card::is_reserved`), and the save set's JSON is `{"files":[{"path","size","mtime","sha256"}]}`. `same_content` ignores `mtime`.

## Title ids

| Part | Value | Verified |
|---|---|---|
| Title id | 64 bits: high half (category) and low half (unique id and variation byte) | from source |
| Application | high `00040000`: the only titles synced | verified on device (one title) |
| Update | high `0004000e`: no save, refused | from source |
| DLC | high `0004008c`: no save, refused | from source |
| Demo | high `00040002`: refused; after 1.0 (a demo's save rarely carries over, and a demo has its own title id) | from source |
| Relay game id | `3ds-` and the 16 hex digits, lower case | from source (Azahar-Universal #22) |
| Emulator title folder | `title/<high, 8 lowercase hex>/<low, 8 lowercase hex>/` | verified on device (one title) |
| Console | the FS service takes the title id as a number; no folder names | from source (`3ds/src/ctr_fs.rs`) |

`TitleId::parse` takes either case; every id is printed in lower case.

## Layouts

A file maps between any two layouts through its archive (`threeds::layout::ArchiveFile`): the save set, the console and each emulator each name the same archive file their own way.

### The save set (on the service)

| What | Path | Verified |
|---|---|---|
| Save data file | `savedata/<path>` | from source (both sides' code) |
| Extdata file | `extdata/<id, 8 lowercase hex>/<path>` | from source |
| Anything else | refused before a file moves | tested (`tests/threeds_layout.rs`) |

### The console (New 3DS XL, the Wi-Fi app, #341)

The console holds each save inside an encrypted, signed archive (DISA for save data, DIFF for extdata, with a CMAC). The app never reads or writes those raw files. It opens the archives through the FS service, as Checkpoint does, so it never needs a metadata file.

| What | How the app reaches it | Maps to | Verified |
|---|---|---|---|
| Save data | `SaveArchive::open(ArchiveKind::SaveData { title_id })`, list, read, write, delete, `commit` (which also clears the secure value) | `savedata/<path>` | from source (`3ds/src/ctr_fs.rs`); never run on a console |
| Extdata | `SaveArchive::open(ArchiveKind::ExtData { extdata_id })`; no commit, and writes are not transactional | `extdata/<id>/<path>` | from source; that this archive's root is Azahar's `user/` is from Azahar's source (`ArchiveFactory_ExtSaveData::Open`) |
| Its `<id0>/<id1>` SD folders | named from `movable.sed`; never used: titles are matched by title id | none | from source |
| Shared or NAND extdata | never opened | refused | from source |
| Secure value, cartridge saves | out of v1 (owner ruling 2026-11-25, #330) | none | |

**A console snapshot** is Checkpoint-style: one folder per archive per backup, holding that archive's files at their archive paths, with no metadata. A save backup folder's `a/b.bin` is `savedata/a/b.bin`; an extdata backup folder's `c.dat` for extdata id `00e00abc` is `extdata/00e00abc/c.dat`. A Checkpoint backup taken by hand maps the same way (shown on one title for save data).

### Azahar on Android (Azahar-Universal, the 1.0 emulator)

Paths are relative to Azahar's user folder, the folder picked through the Storage Access Framework.

| What | Path | Maps to | Verified |
|---|---|---|---|
| Save data | `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/title/00040000/<low>/data/00000001/<path>` | `savedata/<path>` | verified on device (one title, Galaxy Tab S12+) |
| Save metadata | `.../data/00000001.metadata`, 16 bytes | never in the set | verified on device (one title) |
| Extdata | `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/extdata/00000000/<ID, 8 hex>/user/<path>` | `extdata/<id>/<path>` | from source. the extdata archive names the folder in upper case (`GetExtSaveDataPath`), while Azahar's menus write lower case (`GetExtDataPathFromId`): match without regard to case, write upper case |
| Extdata bookkeeping | `.../<ID>/metadata`, `icon`, `boss/` | never in the set | from source |
| Shared extdata | `nand/data/<32 zeros>/extdata/00048000/...` | never in the set | from source |
| User folder | the Storage Access Framework tree Azahar is given | none | from source (Azahar-Universal #22); device gate Azahar-Universal #9 |

### Azahar on the desktop (#397, after 1.0)

Same tree as Android under the user folder. Only the user folder differs. Read in the fork's `src/common/common_paths.h` and `src/common/file_util.cpp` (`SetUserPath`); upstream Azahar has the same folder names and function ([paths](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/src/common/common_paths.h), [SetUserPath](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/src/common/file_util.cpp)).

| Platform | User folder | Verified |
|---|---|---|
| Windows | `user\` beside the program when that folder exists (portable), else `%APPDATA%\Azahar\` | from source |
| macOS | `user/` in the current folder when it exists; else `~/.local/share/azahar-emu/` when it, the XDG config or the XDG cache folder already exists; else `~/Library/Application Support/Azahar/` | from source |
| Linux, native and AppImage | `user/` in the current folder when it exists, else `$XDG_DATA_HOME/azahar-emu/` (`~/.local/share/azahar-emu/`) | from source |
| Linux, Flatpak | `~/.var/app/org.azahar_emu.Azahar/data/azahar-emu/`, its config in `~/.var/app/org.azahar_emu.Azahar/config/azahar-emu/` | app id from source ([Flathub manifest](https://github.com/flathub/org.azahar_emu.Azahar/blob/adf96db47a0f256722ee4399eef7af8333681389/org.azahar_emu.Azahar.json)); the `~/.var/app` mapping is Flatpak's own, unverified |
| SteamOS, EmuDeck | the native Linux folders (an AppImage), with `sdmc` moved by custom storage | from source ([EmuDeck](https://github.com/dragoonDorise/EmuDeck/blob/ad84bdb803a4b02a1804da86aebae2b28a22bca3/functions/EmuScripts/emuDeckAzahar.sh)) |
| SteamOS, RetroDECK | `~/.var/app/net.retrodeck.retrodeck/{data,config}/azahar-emu/`, with `sdmc` moved by custom storage | from source ([RetroDECK's Azahar component](https://github.com/RetroDECK/components/tree/fcd0d72995d7aa2e741e2753ac6914025b2ff1ac/azahar)); the `~/.var/app` mapping is Flatpak's own, unverified |

The desktop app can move `sdmc` elsewhere: `use_custom_storage` and `sdmc_directory` in `qt-config.ini`, section `Data%20Storage` (from source: [config.cpp](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/src/citra_qt/configuration/config.cpp)). Read them before assuming `sdmc/` is under the user folder. The config folder is `config/` under the user folder, except on XDG installs, where it is `$XDG_CONFIG_HOME/azahar-emu/`.

save-relay's desktop client (`threeds::emulator`, #397; not run against a real Azahar) looks in these folders, and takes `--user-dir` before all of them. When more than one exists it stops and lists them. It honours the custom SD card folder, and refuses a config whose setting it cannot honour (a folder that is not there, or the virtual SD card off). It reads the switches as Qt does: on unless empty, `0` or `false` in any case. On Windows the portable `user\` folder is found only when the program's path is known, which is when `3ds wrap` starts it.

### Legacy Citra and Lime3DS (#395, after 1.0)

The same `sdmc/...` tree under the user folder (Azahar comes from both); only the user folder differs. Their desktop builds can move `sdmc` out of it, see "User folders" below.

| Emulator | User folder | Save data and extdata | Verified |
|---|---|---|---|
| Citra | `citra-emu` (Linux), `Citra` (Windows, macOS), in the same parent folders as Azahar's | as Azahar's | from source (Azahar's legacy names; [libretro/citra](https://github.com/libretro/citra/blob/ffd1281b76c0bc1ef3f71c711eed8f2a2b8d1ad3/src/common/common_paths.h)) |
| Lime3DS | `lime3ds-emu` (Linux), `Lime3DS` (Windows, macOS), in the same parent folders as Azahar's | as Azahar's | from source ([Lime3DS paths](https://github.com/Lime3DS/lime3ds-archive/blob/c9dbb5bb40d90dfa6a2b085d152ae6ecf915b2f9/src/common/common_paths.h)) |

### Azahar's libretro core (#395, after 1.0)

| What | Path | Verified |
|---|---|---|
| User folder | `Azahar/` in RetroArch's saves folder (the system folder when RetroArch gives no saves folder), unless the core option "Save Data Location" is "Azahar Default", which leaves the standalone folders above | from source (`src/citra_libretro/core_settings.cpp`, `ParseStorageOptions`; [upstream](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/src/citra_libretro/core_settings.cpp)) |
| Save data and extdata | the `sdmc/...` tree inside it, as Azahar's | from source |

The older Citra core does the same with `Citra/`, unless its option "Savegame location" is "Citra Default" (from source: [libretro/citra](https://github.com/libretro/citra/blob/ffd1281b76c0bc1ef3f71c711eed8f2a2b8d1ad3/src/citra_libretro/citra_libretro.cpp)).

## Forks

Research for #395, checked on 2026-12-23. Nothing here was run: a row is from source at the named commit, or says what is unknown. Release dates are those of the tagged commit. "Citra tree" means `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/title/.../data/00000001/` and `.../extdata/.../user/` as above. Each Citra fork with a "yes" builds these paths in its own `archive_source_sd_savedata.cpp` and `archive_extsavedata.cpp` (from source).

| Fork | Platforms | Maintained; last release | Citra tree | How to detect it | Source | Mark |
|---|---|---|---|---|---|---|
| Azahar | Windows, macOS, Linux (Flathub, AppImage), Android; iOS unknown for the standalone app | yes (last commit 2026-12-21); 2127.1.1, 2026-12-13 | yes | a user folder below with `sdmc/`; Flatpak id `org.azahar_emu.Azahar`; Android ids `org.azahar_emu.azahar` and `io.github.lime3ds.android` (Google Play) | [paths](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/src/common/common_paths.h), [Android build](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/src/android/app/build.gradle.kts), [fork](https://github.com/iannitram/azahar-universal/blob/9d3bb72af42ed0b0f7b2be4425fb056addc904e1/src/common/common_paths.h) | from source |
| AzaharPlus | Windows, macOS, Linux, Android; iOS unknown | yes (last commit 2026-12-04); AZAHAR_PLUS_2127_1_A, 2026-11-29 | yes | a user folder below; on Android one variant takes Azahar's Google Play id, so the id cannot tell them apart | [paths](https://github.com/AzaharPlus/AzaharPlus/blob/62dfaf010405446ed7b71a611646fcd3272d48f8/src/common/common_paths.h), [README](https://github.com/AzaharPlus/AzaharPlus/blob/62dfaf010405446ed7b71a611646fcd3272d48f8/README.md) | from source |
| Citra | Windows, macOS, Linux, Android | no: `github.com/citra-emu/citra` answers 404; last release unknown | yes | a user folder below; Flatpak id `org.citra_emu.citra` | Azahar's [legacy names](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/src/common/common_paths.h), [libretro mirror](https://github.com/libretro/citra/blob/ffd1281b76c0bc1ef3f71c711eed8f2a2b8d1ad3/src/common/common_paths.h), [EmuDeck](https://github.com/dragoonDorise/EmuDeck/blob/ad84bdb803a4b02a1804da86aebae2b28a22bca3/functions/EmuScripts/emuDeckAzahar.sh) | from source (Citra's own repository could not be read) |
| Lime3DS | Windows, macOS, Linux, Android; iOS unknown | no, discontinued in favour of Azahar (archive's last commit 2025-04-22); 2119.1, 2024-11-09 | yes | a user folder below; Android id `io.github.lime3ds.android`, which Azahar's Google Play build also uses | [paths](https://github.com/Lime3DS/lime3ds-archive/blob/c9dbb5bb40d90dfa6a2b085d152ae6ecf915b2f9/src/common/common_paths.h), [README](https://github.com/Lime3DS/lime3ds-archive/blob/c9dbb5bb40d90dfa6a2b085d152ae6ecf915b2f9/README.md) | from source |
| Mandarine | unknown | unknown: the `mandarine3ds` organisation on GitHub listed no emulator source | unknown | unknown | none readable | unverified |
| Citra MMJ | Android | unknown (last commit 2025-11-14); 20251112, 2025-11-12 | yes | a `citra-emu/` folder on shared storage; which app made it is unknown | [CitraDirectory](https://github.com/weihuoya/citra/blob/302b0c3bc4312bc96489c11584a97664894b343f/src/android/app/src/main/java/org/citra/emu/utils/CitraDirectory.java) | from source; that this repository is MMJ's is unverified (it does not say so) |
| Borked3DS | Windows, macOS, Linux, Android; iOS: a build job compiles it but uploads nothing and is not part of a release, so a usable iOS app is unknown | unclear: no commit since 2025-04-15; v2025.03.11, 2025-03-11 | yes | a user folder below; Android id `io.github.borked3ds.android` | [paths](https://github.com/Borked3DS/Borked3DS/blob/cb35de6947be7c514bc8d0b6388f78583e755097/src/common/common_paths.h), [build jobs](https://github.com/Borked3DS/Borked3DS/blob/cb35de6947be7c514bc8d0b6388f78583e755097/.github/workflows/build.yml) | from source |
| Azahar libretro core | RetroArch on Windows, macOS, Linux, Android, iOS, tvOS (build jobs) | yes, part of Azahar; own release unknown | yes | `Azahar/sdmc/` in RetroArch's saves folder | [options](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/src/citra_libretro/core_settings.cpp), [build jobs](https://github.com/azahar-emu/azahar/blob/47578f8e8a46557774abd4d3b50d8b60d27ba694/.github/workflows/libretro.yml) | from source |
| Panda3DS | Windows, macOS, Linux, Android, iOS; also a libretro core | yes (last commit 2026-12-11); v0.9, 2024-12-25 | **no**, own layout below | per-game folders with `SaveData/` in its data folder; `config.toml` there, or in the current folder | [emulator.cpp](https://github.com/wheremyfoodat/Panda3DS/blob/0e9550ec072e9236edb883349f97b96d60a24822/src/emulator.cpp), [save data](https://github.com/wheremyfoodat/Panda3DS/blob/0e9550ec072e9236edb883349f97b96d60a24822/src/core/fs/archive_save_data.cpp), [README](https://github.com/wheremyfoodat/Panda3DS/blob/0e9550ec072e9236edb883349f97b96d60a24822/readme.md) | from source |
| Folium (3DS core Cytrus) | iOS and iPadOS | yes (last commit 2026-12-19); no GitHub release | yes | a `Cytrus/` folder with `sdmc/` in the app's documents, shared with the Files app | [directories](https://github.com/folium-app/Folium/blob/ee49ecf9b489b1182ffce9e3dc941caf1451c558/Folium/Actors/DirectoryManager.swift), [Info.plist](https://github.com/folium-app/Folium/blob/ee49ecf9b489b1182ffce9e3dc941caf1451c558/Folium/Info.plist), [Cytrus paths](https://github.com/folium-app/Cytrus/blob/569537de159e75bfd006d3aaa7033d13bab6c646/System/include/common/common_paths.h) | from source |

Panda3DS keeps one folder per game, named after the ROM file without its extension, not after the title id: save data in `<data folder>/<name>/SaveData/<path>` and SD extdata in `<data folder>/<name>/SDMC/<path>`, with no extdata id in the path (from source: [extdata](https://github.com/wheremyfoodat/Panda3DS/blob/0e9550ec072e9236edb883349f97b96d60a24822/src/core/fs/archive_ext_save_data.cpp)).

### User folders

Under the user folder of a Citra fork, the tree is Azahar's. "as Azahar" means the same parent folders and the same order of checks as the desktop table above.

The desktop builds of AzaharPlus, Citra (libretro mirror), Lime3DS and Borked3DS have the same custom storage setting as Azahar's, so `sdmc` may be elsewhere and the one under the user folder old or empty. Read `use_custom_storage` and `sdmc_directory` in their `qt-config.ini` first (from source: [AzaharPlus](https://github.com/AzaharPlus/AzaharPlus/blob/62dfaf010405446ed7b71a611646fcd3272d48f8/src/citra_qt/configuration/config.cpp), [Citra](https://github.com/libretro/citra/blob/ffd1281b76c0bc1ef3f71c711eed8f2a2b8d1ad3/src/citra_qt/configuration/config.cpp), [Lime3DS](https://github.com/Lime3DS/lime3ds-archive/blob/c9dbb5bb40d90dfa6a2b085d152ae6ecf915b2f9/src/lime_qt/configuration/config.cpp), [Borked3DS](https://github.com/Borked3DS/Borked3DS/blob/cb35de6947be7c514bc8d0b6388f78583e755097/src/borked3ds_qt/configuration/config.cpp)).

| Fork | Windows | macOS | Linux and SteamOS | Android | iOS | Mark |
|---|---|---|---|---|---|---|
| Azahar | `%APPDATA%\Azahar\` or portable `user\` | `~/Library/Application Support/Azahar/` or XDG, see above | `azahar-emu`; Flatpak, EmuDeck and RetroDECK below | the folder picked in the app | `Documents/Azahar/` in the code | from source |
| AzaharPlus | `AzaharPlus`, as Azahar | `AzaharPlus`, as Azahar | `azaharplus-emu`; Flatpak unknown | the folder picked in the app | `Documents/AzaharPlus/` in the code | from source |
| Citra | `Citra` | `Citra` | `citra-emu`; Flatpak `~/.var/app/org.citra_emu.citra/data/citra-emu/` | the folder picked in the app | `Documents/Citra/` in the libretro mirror | from source (not Citra's own repository) |
| Lime3DS | `Lime3DS` | `Lime3DS` | `lime3ds-emu`; Flatpak unknown | the folder picked in the app | unknown | from source |
| Mandarine | unknown | unknown | unknown | unknown | unknown | unverified |
| Citra MMJ | none | none | none | `citra-emu/` on shared storage; on newer Android without legacy storage, in the app's own external files folder | none | from source |
| Borked3DS | `Borked3DS` | `Borked3DS` | `borked3ds-emu`; Flatpak unknown | the folder picked in the app | `Documents/Borked3DS/` in the code | from source |
| Azahar libretro core | RetroArch saves folder, `Azahar/` | same | same | same | same | from source |
| Panda3DS | SDL's preference folder for `Alber`, or `Emulator Files` beside a portable build; the libretro core uses `Emulator Files/` in RetroArch's saves folder | same | same | `/data/data/com.panda3ds.pandroid/files/`, private to the app | unknown | from source; SDL's preference folder path itself is unverified |
| Folium | none | none | none | none | `Documents/Cytrus/` of the app | from source |

SteamOS setups (from source):

- **EmuDeck** runs Azahar as an AppImage and points `nand` and `sdmc` at `~/Emulation/storage/azahar/` through `qt-config.ini` ([script](https://github.com/dragoonDorise/EmuDeck/blob/ad84bdb803a4b02a1804da86aebae2b28a22bca3/functions/EmuScripts/emuDeckAzahar.sh), [default storage path](https://github.com/dragoonDorise/EmuDeck/blob/ad84bdb803a4b02a1804da86aebae2b28a22bca3/settings.sh)). The storage path is a setting. Its script looks for an older Azahar Flatpak as `io.github.azahar.Azahar`, not the id Flathub uses now.
- **RetroDECK** (Flatpak `net.retrodeck.retrodeck`) points Azahar's `nand` and `sdmc` at `<saves folder>/n3ds/azahar/`, by default `retrodeck/saves/n3ds/azahar/` in the home folder ([component](https://github.com/RetroDECK/components/blob/fcd0d72995d7aa2e741e2753ac6914025b2ff1ac/azahar/component_prepare.sh), [default paths](https://github.com/RetroDECK/RetroDECK/blob/5f258d86b57a71ae8a026c5c8c62fbb7e3b10328/config/retrodeck/retrodeck.json)). The saves folder can be moved.

### Supported set

1.0 supports Azahar on Android only, through Azahar-Universal (owner ruling 2026-12-05, recorded on #395). No layout entries or round-trip tests are added for other forks, and this table is for after 1.0. Prior art for the console side, Checkpoint, 3DSync and Citrahold-3DS: learn from it, do not copy it.

## What each side does

### Push

- **Console:** list the save archive into `savedata/`. Open the title's extdata archive and list it into `extdata/<id>/`; when it does not exist, push the save alone. Stage the files in the folder handed to the engine as the saves folder.
- **Azahar:** list `data/00000001/` into `savedata/` and the extdata's `user/` into `extdata/<id>/`; never the metadata, `icon` or `boss/`. A title with no extdata folder pushes its save alone. A copy still waiting to be written (below) counts as this device's extdata, so a push in the meantime keeps it on the service.

### Pull

Both sides, before writing anything: check every path (`threeds::layout::from_set_path`), refuse a set with extdata but no `savedata/` file, and refuse an extdata id other than the one this device expects, naming both. Keep the local copy as a backup before it is replaced (the first-sync rule and the newest-wins loser).

- **Console:** the console's own files are staged first and handed to the engine, so the engine itself sees unsynced progress: it is uploaded, or settled by the conflict rule, before anything is replaced; an archive that cannot be read stops the pull. A console with no save data file stages nothing; the extdata files there that the pull replaces are kept in a safety copy first. When the save archive cannot be opened because the game never formatted it, refuse with "start the game once". Write each file, delete the files the set lacks, then commit the save archive. Extdata has no commit, so its local copy is backed up first. When the title has no extdata archive yet, write the save and keep the extdata waiting, as on Azahar. **To be built in #341.**
- **Azahar** (built in Azahar-Universal #22 and #23; on the desktop by `threeds::desktop`, #397, from the same rules):
  - Missing `00000001.metadata`: nothing is written (`SaveNotFormattedException`, "start the game once").
  - No extdata folder: the save is written; the extdata waits in `data/00000001.save-relay-extdata-pending/<id>/` and is retried on every sync until the game makes the folder with its `metadata`.
  - Extdata folder without `metadata`: nothing is written (`ExtdataNotCreatedException`).
  - Otherwise the files are staged, checked against their sizes and hashes, and swapped in whole under a commit mark; `recover()` finishes or undoes a cut-short pull.
  - A pull with no extdata leaves the local extdata as it is (PM ruling on Azahar-Universal #23).
  - The desktop client also asks for the save metadata before it pulls at all, keeps each file's time when it stages (newest wins reads it), matches an extdata folder's name in any case, follows no symbolic link below the SD card folder, and refuses while Azahar runs. A journal, which holds the hashes of the files the swap writes, undoes a cut-short swap and forgets that pull, so the next one fetches the save again. The undo first moves a swapped-in folder back to the name it had before the swap and deletes it there, after the folder from before is back, so an undo that is itself cut short never leaves part of a save in the live folder. It deletes only folders that still hold what the swap wrote: when the card was played on in between, the card stays as it is, the folders from before are set aside beside it as `<folder>.save-relay-kept` (never read or removed by save-relay), and the next sync settles the card against the service by the conflict rule. The undo waits, with the journal kept, while the SD card folder is away. It reads no exheader: it takes the default extdata id and any `--extdata-id` given (reading exheaders is a follow-up).

## What save-relay enforces

- **`threeds::layout`:** `TitleId`, `ExtdataId`, `ArchiveFile` with `set_path` and `emulator_path`, `from_set_path`, `from_emulator_path`, `manifest`, `check_manifest`, `check_set`. Pure, so the console app and #394's fixture generator use the same mapping.
- **`Manifest::validate`:** a game id of `3ds-` and 16 hex digits must pass `check_manifest`. Other ids that start `3ds-` are ordinary games.
- **The engine** (`sync`): beside the strict scope, every remote save set of a 3DS game (state, history entry, restore) and the local set before a pull or push must pass `check_set`. A refusal is `state_invalid`, and nothing is written.
- **`threeds::tie`:** the conflict rule (first sync and ties to the service's copy, else newest wins). The engine does not apply it on its own: each client calls it on a `Conflict` report and passes the answer back as `--resolve`.
- **Not in the engine:** the per-device extdata id, the metadata rules and the pending extdata. Those belong to each client, which knows its own device.

## Tests

The plan is `docs/3ds-testing.md` (#394). The contract's cases are in `tests/threeds_layout.rs`; the synthetic fixture generator (`tests/support/threeds_fixtures.rs`) builds whole Checkpoint-style, emulator and save-set trees with `ArchiveFile::path`, `emulator_path` and `set_path`, from invented title ids (unique ids `0xE00000` to `0xEFFFFF`) and random bytes, and `tests/threeds_fixtures.rs` runs the round trips, pull rules, first sync, newest wins, interruption and corruption cases. An extdata folder names no title, so `from_emulator_path` maps any own extdata id: a client reading its tree keeps only the ids it expects for the title.

## Open questions

- **Two titles sharing one extdata id** (a demo and its game, or two regions) each carry it in their own relay game (PM ruling on Azahar-Universal #23). Left as is.
