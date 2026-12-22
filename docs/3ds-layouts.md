# The 3DS save set and layouts

save-relay's one contract for 3DS saves (#393). The console app (#341, `3ds/`), the Azahar-Universal fork (iannitram/Azahar-Universal #3, #16, #4, #6) and any later 3DS client read and write the same save set, so a save moves between any two of them through the service. The code is `src/threeds/layout.rs` (`threeds::layout`); its tests are `tests/threeds_layout.rs`, synthetic strings and invented title ids only.

**Status (2026-12-05).** The Azahar side is built and unit-tested in the fork (PRs #22 and #23 there, open). The console app is not built yet. One fact is shown on a device: on one title, a Checkpoint backup of the console's save maps file for file onto Azahar's `data/00000001/` on the Galaxy Tab S12+, and Azahar needs its own `00000001.metadata` beside it (#341, device test). Everything else is marked below as **from source** (read in Azahar's or this repo's code, not run on a device) or **unverified**. The owner's gate is #399.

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

Same tree as Android under the user folder. Only the user folder differs.

| Platform | User folder | Verified |
|---|---|---|
| Windows | `%APPDATA%\Azahar\`, or `user\` beside the program in a portable install | unverified |
| macOS | `~/Library/Application Support/Azahar/` | unverified |
| Linux, native and AppImage | `~/.local/share/azahar-emu/` (`$XDG_DATA_HOME`) | unverified |
| Linux, Flatpak | `~/.var/app/<Flatpak app id>/data/azahar-emu/` | unverified |

### Legacy Citra and Lime3DS (#395, after 1.0)

The same `sdmc/...` tree under the user folder (Azahar comes from both); only the user folder differs, in the same parent folders as Azahar's.

| Emulator | User folder | Save data and extdata | Verified |
|---|---|---|---|
| Citra | `citra-emu` (Linux), `Citra` (Windows, macOS) | as Azahar's | unverified |
| Lime3DS | `lime3ds-emu` (Linux), `Lime3DS` (Windows, macOS) | as Azahar's | unverified |

### Azahar's libretro core (#395, after 1.0)

| What | Path | Verified |
|---|---|---|
| User folder | its own folder under RetroArch's saves folder, unless the core's "Azahar Default" option is chosen | unverified |
| Save data and extdata | the `sdmc/...` tree inside it, as Azahar's | unverified |

Other forks (AzaharPlus, Mandarine, Borked3DS, Panda3DS, Folium) are #395's research.

## What each side does

### Push

- **Console:** list the save archive into `savedata/`. Open the title's extdata archive and list it into `extdata/<id>/`; when it does not exist, push the save alone. Stage the files in the folder handed to the engine as the saves folder.
- **Azahar:** list `data/00000001/` into `savedata/` and the extdata's `user/` into `extdata/<id>/`; never the metadata, `icon` or `boss/`. A title with no extdata folder pushes its save alone. A copy still waiting to be written (below) counts as this device's extdata, so a push in the meantime keeps it on the service.

### Pull

Both sides, before writing anything: check every path (`threeds::layout::from_set_path`), refuse a set with extdata but no `savedata/` file, and refuse an extdata id other than the one this device expects, naming both. Keep the local copy as a backup before it is replaced (the first-sync rule and the newest-wins loser).

- **Console:** the console's own files are staged first and handed to the engine, so the engine itself sees unsynced progress: it is uploaded, or settled by the conflict rule, before anything is replaced; an archive that cannot be read stops the pull. A console with no save data file stages nothing; the extdata files there that the pull replaces are kept in a safety copy first. When the save archive cannot be opened because the game never formatted it, refuse with "start the game once". Write each file, delete the files the set lacks, then commit the save archive. Extdata has no commit, so its local copy is backed up first. When the title has no extdata archive yet, write the save and keep the extdata waiting, as on Azahar. **To be built in #341.**
- **Azahar** (built in Azahar-Universal #22 and #23):
  - Missing `00000001.metadata`: nothing is written (`SaveNotFormattedException`, "start the game once").
  - No extdata folder: the save is written; the extdata waits in `data/00000001.save-relay-extdata-pending/<id>/` and is retried on every sync until the game makes the folder with its `metadata`.
  - Extdata folder without `metadata`: nothing is written (`ExtdataNotCreatedException`).
  - Otherwise the files are staged, checked against their sizes and hashes, and swapped in whole under a commit mark; `recover()` finishes or undoes a cut-short pull.
  - A pull with no extdata leaves the local extdata as it is (PM ruling on Azahar-Universal #23).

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
