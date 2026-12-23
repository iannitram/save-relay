# 3DS test plan

How every 3DS route is tested (#394): the console ↔ service app (#341, #624, #731), Azahar on Android through the Azahar-Universal fork (#396), Azahar on the desktop (#397) and the other forks (#395, both after 1.0), and the bridge fallback (#319). It builds on the save-set contract in `docs/3ds-layouts.md` (#393) and its code, `threeds::layout`.

**No game data, ever.** No game files, ROMs, decrypted titles, saves from real games, `boot9.bin`, `movable.sed`, `seeddb.bin`, `aes_keys.txt`, seeds or any other keys or dumps go into this repo, a PR, CI, a release, a log or an issue. Every automated test runs on synthetic fixtures: invented title ids and random bytes. Real saves are used only in the owner's local device steps (below), and nothing from them is committed, pasted or uploaded to CI.

**Status:** Every automated check below is host-tested and CI-compiled (`threeds-console`) only; **the console app has not been run on a real 3DS console.**

## The order

1. **The contract** (#393, `tests/threeds_layout.rs`): title and extdata ids, path mapping, refusals, the manifest, the engine's `check_set`. Host, synthetic strings.
2. **The fixture generator and the host cases** (#394, this plan): whole synthetic trees in every layout, round trips, the pull rules, and trips through the engine. Host, in CI.
3. **The no-game-data check** (#394): in CI on every pull request, as a job of its own that builds one file with rustc and answers in seconds; the other jobs do not wait for it.
4. **Each client's own tests**, on the same shapes: the fork's unit tests for its save map and pull (Azahar-Universal #22, #23; its own synthetic fixtures, under its own no-game-data rule), and the console app's host tests (`cargo test --manifest-path 3ds/Cargo.toml`, #341, #405, #624, #731).
5. **Owner, console only:** the TLS proof on the New 3DS XL (#341, Done when 1), which covers both Dropbox hosts and both Google hosts (#736).
6. **Owner, the device gate:** #399 here and Azahar-Universal #9: the New 3DS XL and Azahar on the Galaxy Tab S12+ round-trip one title through Dropbox and Google Drive, settle two changed copies, install a published game from each cloud, and resume an interrupted install.

A later step starts only when the earlier ones pass. Steps 1 to 4 need no device and no game data.

## On the host, with synthetic data

### The fixture generator

`tests/support/threeds_fixtures.rs`, included by the tests that use it (`#[path = "support/threeds_fixtures.rs"] mod threeds_fixtures;`). Std only, no new dependency.

- **`Rng`** (SplitMix64): the same seed gives the same bytes on every machine. `bytes(len)` never starts a file like a 3DS or Switch format (the magics of the check below, at 0, 0x10 and 0x100).
- **`invented_title(&mut Rng)`**: high `00040000`, a unique id from `0xE00000` to `0xEFFFFF`, variation `00`. Retail titles use unique ids up to `0xF7FFF` and homebrew `0xF8000` to `0xFFFFF` (3dbrew's title list, not checked against a database here), so no real title is in that range, and the no-game-data check accepts only that range in text files, with no exceptions for single ids.
- **`TitleSave`** (`title`, a made-up `name`, `files: ArchiveFile -> bytes`): one title's save by archive, what every layout holds.
  - `generate(seed)`: `main` plus up to three more save files of 0 to 4 KiB, names in printable ASCII with spaces and punctuation, some in folders; the default extdata on even seeds. `generate_with(seed, Extdata::None | Default | Ids(..))` picks the extdata.
  - `played(seed)`: a later play's copy (`main` rewritten, sometimes a file added).
  - `write_set` / `read_set`: the staged save set (`savedata/`, `extdata/<id>/`) through `ArchiveFile::set_path` and `from_set_path`.
  - `write_checkpoint` / `read_checkpoint`: a Checkpoint-style console backup, `saves/0x<unique> <name>/<backup>/` and `extdata/0x<unique> <name>/<backup>/`, one folder per archive, no metadata. Only the default extdata id fits; another id is refused.
  - `write_emulator` / `read_emulator`: an emulator's user folder through `ArchiveFile::emulator_path`, with the device's own archive metadata beside the files: a synthetic 16-byte `data/00000001.metadata` (the shape of Azahar's archive format info: total size, folder and file counts of the synthetic files) and each extdata folder's `metadata`, `icon` and `boss/` (random bytes). `read_emulator` takes the extdata ids this device expects and returns what it left out, with why.
- **`azahar_pull`, `azahar_retry_pending`**: the desktop client's apply (`threeds::desktop`, #397) with no Azahar running, so a whole trip can run on the host. For Azahar on Android the fork's code and its own tests stay the authority.
- Helpers: `title_data_dir`, `extdata_dir`, `checkpoint_folder`, `synthetic_format_info`, `walk`, `write`, `scratch`.

The same tree is written under each user folder the layouts doc lists (`azahar-emu`, `citra-emu`, `lime3ds-emu`, a libretro core's folder under RetroArch's saves): inside it, the layout is the same.

### The automated cases

`tests/threeds_fixtures.rs` (generator cases) and `tests/threeds_layout.rs` (#393's contract cases). All run in CI's `rust` job on Linux, Windows and macOS.

Three of the engine cases (the round trip, the two changed copies and the interrupted pull) run on the in-memory server and on each service's fake: `FakeDropbox`, `FakeDrive`, and the real WebDAV client over the local server in `tests/common/fake_dav.rs` for Nextcloud. Each is a test per backend (`<scenario>::memory`, `::dropbox`, `::drive`, `::nextcloud`). No real service is called. The other cases through the engine run on the in-memory server only.

| Case | Test | What it shows |
|---|---|---|
| The generator | `the_generator_is_deterministic_invented_and_inside_the_contract` | same seed, same save; invented ids only; every path maps through the contract; no file starts like a game format |
| Console → set → emulator → set → console | `console_backup_to_set_to_emulator_to_set_to_console_is_the_same_save` | 48 seeds, four emulator roots: the final Checkpoint-style backup equals the first, byte for byte; only the device's metadata is left out |
| Several extdata ids | `several_extdata_ids_map_through_the_emulator_but_not_a_checkpoint_backup` | an exheader's two ids round-trip through the emulator; a Checkpoint-style backup refuses the second |
| Metadata kept, never in the set | `archive_metadata_never_enters_the_set_and_stays_on_the_device` | `00000001.metadata`, `metadata`, `icon` and `boss/` are left out of the set; a pull keeps the device's metadata byte for byte |
| Metadata missing | `a_pull_without_the_save_metadata_writes_nothing` | refused with "start the game once"; the device's tree is unchanged |
| Pending extdata | `extdata_waits_without_its_folder_and_lands_once_the_game_makes_it` | the save is written and the extdata waits in `00000001.save-relay-extdata-pending/<id>/` until the game makes the folder with its `metadata`, then lands |
| Refusals | `an_extdata_folder_without_metadata_another_titles_extdata_and_stray_paths_are_refused` | an extdata folder without `metadata`; another title's extdata id (both ids named); another title's files on the same SD card; a stray file, shared extdata, an upper-case extdata key, extdata without a save. Nothing is written |
| Wrong title, path escape, shared extdata, non-ASCII names | `tests/threeds_layout.rs` | refused by the contract, and by the engine (`state_invalid`, nothing uploaded) |
| A trip through the engine | `a_console_save_reaches_the_emulator_through_the_engine_and_comes_back` | on every backend: console backup → staged → `push` → `pull` on the tablet → emulator tree → played → `push` → `pull` on the console → a new backup equal to the played save; no metadata, `icon` or `boss/` file ever reaches the service. Saves with and without extdata |
| Mis-mapped staging | `the_engine_uploads_nothing_from_a_mis_mapped_or_stray_staged_set` | an emulator tree staged as is is out of scope (nothing uploaded); an upper-case extdata key is refused |
| First sync | `a_first_sync_prefers_the_service_copy_and_keeps_the_local_one` | no record on the tablet: `Conflict`, then `Resolve::KeepServer`; the service's copy lands and the tablet's own save is a history entry |
| Two changed copies, clocks | `two_changed_copies_newest_wins_and_the_loser_is_kept_whatever_the_clocks_say` | newest wins by each device's own time; a tie goes to the service's copy (`threeds::tie`, PM ruling); a clock a day fast or slow picks the "newer" side wrongly, and the loser is still kept whole and restores. All five cases on the in-memory server; on each service fake, the tablet winning (with extdata) and the console winning (without) |
| Interruption | `an_interrupted_pull_leaves_no_partial_save_and_the_next_one_completes` | on every backend: the connection is cut after every possible number of file reads (`Remote::get`, not inside one response): each cut leaves the staged save as it was; the next pull completes |
| Corrupted data | `corrupted_data_on_the_service_is_refused_and_nothing_is_replaced` | a file changed on the service fails its hash; nothing local is replaced |
| Desktop Azahar (#397) | `tests/threeds_emulator.rs` and the unit tests of `src/threeds/desktop.rs` | the folder table of each platform from an injected environment; the custom SD card folder; the running check; staging with file times; refusals while Azahar runs (before staging and again before the swap) and on symbolic links; a swap cut short after each step is undone; a card played on after the cut is kept, with the old folders set aside; the undo waits for an SD card that is away |
| Desktop Azahar commands (#397) | `tests/cli_threeds_sync.rs` | `3ds list`, `pull`, `push` on each platform's folder, round trips on the Dropbox, Drive and Nextcloud fakes; first sync with the older copy restorable; newest wins and the tie; a running Azahar and a game never started refused; a refused pull not recorded; waiting extdata moved in once the game made its folder; a sync that starts on a cut-short apply, with and without play in between; two SD cards on one machine; a second cloud; `3ds wrap` around a stand-in emulator, which starts even when no sync can happen, and whose push waits for an AppImage's helper process. Its ignored test runs the binary against CI's Nextcloud |
| No game data | `tests/no_game_data.rs` | the tracked tree and the generator's output pass the check; planted names, formats, sizes and title ids fail |

### The console app's host tests

`3ds/tests/sync_core.rs` (#677, one title's save set over `MemConsole`), `3ds/tests/sync_push.rs` (#671, #730, pushing and pulling one title through the engine and across both clouds over `MemArchive`, `FakeDropbox` and `FakeDrive`), `3ds/tests/pull_staging.rs` (#666, #620, #730, staged pull on one or two clouds with one commit per modified archive and full archive rollback on failure), `3ds/tests/install.rs` (#728, resumable piece download, SHA-256 verification and `InstallTarget` streaming), `3ds/tests/drive_signin.rs` (#727, Google Drive device-code sign-in), `3ds/tests/nextcloud.rs` (#398, sign-in, push and pull through the app against a fake WebDAV server, a switch to another server that starts fresh, an unreadable account file deleted with `X`, and the account file stored, replaced, put back after a power loss and deleted with every copy under the card's rules (#880); the wrong-host certificate case is in `3ds/tests/tls_proof.rs`), and `3ds/tests/app.rs` (#624, #731, the full console state machine and `50x30` / `40x30` screen renderer). Run by `cargo test --manifest-path 3ds/Cargo.toml` (step 4), in CI's `threeds-host` job.

| Case | Test | What it shows |
|---|---|---|
| The set | `a_title_becomes_the_shared_set_with_extdata_and_an_empty_file` | the save data and extdata files become the shared set, sorted by set path, an empty file kept as an empty file |
| No extdata ids | `a_title_with_no_extdata_ids_reads_only_its_save` | only the save archive is opened and read |
| Refused before any read | `skip_listed_titles_and_ids_outside_the_contract_are_refused_before_any_read` | a skip-listed title, an update title, shared extdata, id 0 and an id over 32 bits are refused; nothing is opened |
| A bad path, extdata without a save | `a_bad_path_or_extdata_without_a_save_is_refused` | a path outside the contract and a set with extdata but no `savedata/` file are refused |
| No files | `a_title_with_no_files_gives_an_empty_set` | a title with no files gives an empty set |
| First push | `a_first_push_then_a_pull_on_a_second_console_round_trips_the_title` | `push_title` stages a title's save data and extdata dated `saved_at`, pushes it through the engine as the current revision and removes the staging folder |
| Newest wins, tie, clock skew, loser kept | `two_changed_copies_newest_wins_and_a_tie_goes_to_the_service_with_the_loser_kept` | two changed copies settle `Conflict` through `threeds::tie::resolve_conflict` (newest wins, a tie goes to the service's copy, a clock a day fast or slow picks by each device's own time), the losing copy is uploaded as a backup entry, and when the service's copy wins it is written back into the console's save and extdata archives |
| Open-elsewhere mark | `the_open_elsewhere_mark_is_written_on_pull_and_cleared_on_push` | `pull_title` writes this console's `playing.json` mark and `push_title` clears it |
| Skip-listed title refused | `a_skip_listed_title_is_refused_with_its_reason_before_anything_is_read_or_sent` | a skip-listed title returns `Error::Usage` with its reason before any archive is read, any staging folder is created or any remote request is sent |
| Pull without extdata | `a_pull_without_extdata_leaves_local_extdata_untouched` | pulling a save set that carries `savedata/` only updates and commits the save archive while leaving open local extdata archives untouched and uncommitted (`docs/3ds-layouts.md`) |
| Staged pull, one commit per archive | `a_pull_writes_the_saved_files_commits_each_archive_once_and_stages_nothing_behind` | `pull_title` stages first, writes save data and extdata into the open archives, commits each modified archive once, and leaves no staged or `.part` files behind |
| Pull write byte-offset sweep | `a_write_that_fails_at_any_byte_leaves_every_archive_as_it_was` | injecting an archive write error at every byte offset `0..total` restores every archive to its pre-pull state, leaves nothing staged or changed on the service/store, and lets a clean pull succeed afterwards |
| Pull commit failure | `a_commit_that_fails_leaves_every_archive_as_it_was` | a failing `commit` restores every archive to its pre-pull snapshot with no further commit and removes staging |
| Pull offline | `an_unreachable_service_touches_nothing` | an unreachable service returns `Action::Offline`, touches no archive, and leaves nothing staged |
| Pull skip-list refusal | `a_skip_listed_title_is_refused_before_any_archive_is_read_or_any_request_made` | `pull_title` refuses a skip-listed title with `Error::Usage` before reading any archive, creating staging or making any remote request |
| Pre-existing archive rollback | `preexisting_archive_files_are_restored_byte_for_byte_when_write_or_commit_fails` | pre-existing save and extdata files (both overwritten and deleted by the incoming save set) are restored byte for byte on any mid-write or commit failure |
| Two-cloud push & `clouds.json` | `mirrored_push_lands_the_same_save_on_fake_dropbox_and_fake_drive` | `push_title_mirrored` lands the same save byte for byte (`verify_tree`) on `FakeDropbox` and `FakeDrive`, and `CloudsSettings` (`sdmc:/3ds/save-relay/clouds.json`) round-trips without storing tokens |
| Secondary down & pending catch-up | `secondary_down_on_push_succeeds_via_primary_leaves_pending_and_retry_catches_up` | a push while the second cloud is unreachable succeeds via the primary, records the title in `LocalStore::mirror_pending`, and `retry_title_pending` brings both clouds byte for byte identical once the second cloud returns |
| One bad pending title | `one_unreadable_pending_title_is_named_and_the_other_is_fully_caught_up` | with two titles pending and one `state.json` that does not parse, `retry_title_pending` catches the good title up (its older history entry included), clears it from `LocalStore::mirror_pending`, and returns the bad title with its error, still pending (#861) |
| Two-cloud conflict loser on both | `loser_backup_exists_on_both_clouds_after_a_both_changed_mirrored_push` | on a both-changed mirrored push (console newer, service newer, and tie), the winning save and the timestamped conflict-loser backup entry both exist on `FakeDropbox` and `FakeDrive` (`verify_tree`) |
| Primary down on two-cloud pull | `primary_down_on_mirrored_pull_is_served_by_secondary` | `pull_title_mirrored` serves the title from `FakeDrive` (`Mirrored::served_by == Which::Secondary`) when `FakeDropbox` is down, committing each archive once |
| Two-cloud pull byte sweep & commit failure | `mirrored_pull_write_byte_sweep_and_commit_failure_leave_no_partial_save` | injecting a failure at every archive write byte offset `0..total` (even during secondary fallback) or at commit leaves no partial save, nothing staged, and lets a clean mirrored pull succeed |
| Console screens: Dropbox, titles, conflicts & cancel (#624) | `app_dropbox_signin_signout_title_list_skip_push_pull_conflict_cancel_and_offline` | `50x30` top and `40x30` bottom bounds on every frame, `*`-masked Dropbox PKCE code entry and sign-out, skip-listed title reason, per-title `last pushed` / `last pulled` / `device` / state, `"kept the other copy, restore it from <backup>"` notice on both push and pull conflicts, mid-pull `B` cancel leaving zero partial save, and offline notice |
| Console screens: Drive, mirror status, library, source choice & resume (#731) | `app_two_clouds_drive_signin_mirror_status_library_source_choice_cancel_resume_and_errors` | Google Drive device-code sign-in and sign-out, `clouds.json` updates, `Dropbox + Google Drive: in sync` and `<cloud> behind (n)`, two-cloud game library (even when one cloud is down), `needs <n> MB free`, `either` / `Dropbox` / `Google Drive` source choice, piece progress, `B` cancel + `Resume (<bytes> on card)`, and every `InstallError` message |
| Pull from a cloud that is behind (#852) | `a_pull_takes_a_newer_save_from_a_cloud_whose_revision_number_is_behind`, `a_pull_keeps_the_console_save_when_the_cloud_that_is_behind_holds_an_older_one` | the console pushed revisions 2 and 3 to `FakeDrive` with `FakeDropbox` down; then only `FakeDropbox` answers, holding a tablet's save as its revision 2. `Y` settles it by newest wins: the tablet's newer save lands in the console's archive, or the console's newer save stays and is published; the notice names the kept backup entry, the row reads in sync, and a later pull with both clouds back keeps the winner |
| Zero secrets or payload bytes on screen or logs (#624, #731) | `app_secrets_verifiers_codes_and_payload_bytes_never_appear_on_screen_logs_or_notices` | planted markers in refresh/access tokens, PKCE codes/verifiers, Drive device codes, HTTP error bodies, save files, and CIA game pieces never appear on any rendered screen, notice, or log line |
| The SD card's rules, simulated on the host (#880) | `sign_in_push_pull_and_sign_out_work_under_the_cards_rules`, `a_sign_in_cut_short_on_the_card_can_be_signed_out`, `no_state_file_is_replaced_with_a_plain_rename` | a sign-in is stored, two pushes and two pulls succeed, and sign-out leaves no copy, also after a token replace cut short or with an unreadable token file, with rename onto a file refused and file locks and times unsupported. A model from reading libctru and the standard library, not a run on a console |

### What the host cases do not cover

- **Running on real hardware.** `3ds/src/ui.rs`, `3ds/src/ctr_fs.rs`, and `3ds/src/ctr_am.rs` are compiled in CI's `threeds-console` job (`armv6k-nintendo-3ds`), and **have not been run on a real 3DS console.**
- **The real clients.** The pull rules above are checked against a reference model. The fork's Kotlin code (Azahar-Universal #22, #23) and the console app's FS and AM code (#341, #729, `3ds/`) each need the owner's local hardware steps below.
- **Emulator running.** Whether a title is running (`azahar_running`) is the fork's concern: it syncs at title start and stop (ADR 0006). Tested in the fork.
- **Calling the conflict rule is client code.** The engine reports a `Conflict` with both sides' times; each client calls `threeds::tie::resolve_conflict` (first sync and ties to the service's copy, else newest wins; PM ruling on #428) and passes the answer back.
- **The console's FS and commit**, the secure value, AM CIA installs, cartridge saves (out of v1, #330), and the bridge fallback (#319).
- **A real console snapshot's file shapes.** One title was mapped Checkpoint ↔ Azahar by hand on a device (#341). The generator's shapes follow that and the doc; other titles may differ.

## Needs a real console and Azahar (owner steps)

The owner runs these locally (none have been run on a real 3DS console yet). Record versions, steps and outcomes only: never save contents, file listings with real names, real title ids, keys or credentials. Nothing from the dump or the devices goes into a repo, PR, CI run, release or issue.

**Before any step:** copy the owner's own 3DS dump (current saves, a copy of what is on the console) to a working folder, and run every test against the copy. Keep the original untouched and read-only.

### A. The console app's TLS proof and two-cloud sign-in (#341, #624, #731)

First run the TLS proof app by the steps in [`docs/3ds.md` § TLS proof](3ds.md#tls-proof). It must end with `RESULT: PASS`; a `FAIL` line's label (`dropbox-api`, `dropbox-content`, `google-oauth`, `google-drive`, `wrong-host` or `expired-cert`) shows which check failed.

1. Copy CI's `save-relay-3ds.3dsx` artifact to `sdmc:/3ds/save-relay-3ds/save-relay-3ds.3dsx` on the New 3DS XL and launch it from the Homebrew Launcher over Wi-Fi.
2. Open **Settings** (`L` / `R`), select **Dropbox**, press `A`, open the link on a phone, press `Y` to enter the authorization code on the console keyboard (confirming characters are masked with `*`), and press `A` to finish. Check that `sdmc:/3ds/save-relay/dropbox.token` exists and Settings shows `Dropbox: Signed in`. On a failure, stop and record the error text (#319 is the fallback if TLS cannot connect).
3. Select **Google Drive** in **Settings**, press `A`, open `https://www.google.com/device` on a phone, enter the shown short code, approve `drive.file` access, and press `A` on the console. Check that `sdmc:/3ds/save-relay/gdrive.token` and `sdmc:/3ds/save-relay/clouds.json` exist (with no tokens inside `clouds.json`) and Settings shows `Dropbox + Google Drive: in sync`.

4. **Nextcloud (after 1.0, #398; not part of the 1.0 gate).** Sign out of the other two clouds, then on the **Nextcloud** row enter your server's `https://` address, user name and a new app password, and press `A`. A certificate refusal here is the TLS proof failing for your host: record it on #398 and stop. Then push one title, pull it on another device, and sign out; revoke the app password in Nextcloud. The console starts fresh on Nextcloud: do this with titles whose saves Nextcloud does not hold yet, or expect the first sync to take Nextcloud's copy and keep the console's save in history.

### B. The device gate: save sync and game library install (#399, #624, #731; Azahar-Universal #9)

With the gate release candidate (#387), `save-relay-3ds.3dsx` on the New 3DS XL, and Azahar-Universal on the Galaxy Tab S12+:

1. **Console → tablet → console (`Titles`).** Pick one title that has a save on both devices' working copies. On the New 3DS XL in **Titles**, select it and press `A` to **Push**; check that both Dropbox and Google Drive hold the new revision. On the tablet, start the title through Azahar-Universal so it pulls first and loads the save. Play briefly, quit (the fork pushes), then press `Y` on the New 3DS XL to **Pull** and launch the game on the console to confirm it loads the updated save.
2. **Tablet ↔ another device, three services.** Round-trip the same title's save between the tablet and another device through Dropbox, then Google Drive, then Nextcloud.
3. **Two changed copies.** Change the save on both the New 3DS XL and the tablet without syncing: push from the tablet, open the app on the console (or press `SELECT`), then play on the console and push or pull there. Confirm the console's newer copy wins, the screen shows `Both sides changed: kept the other copy, restore it from <backup entry>`, and the other copy remains restorable in history on both clouds. Repeat with the console played first and the tablet pushing later, without opening the app in between: the tablet's copy must win.
4. **First sync and missing-metadata checks.** Check a first sync on a device that already had a save (takes the service's copy and keeps the local one in history), and a pull for a title the tablet never started (refused with "start the game once").
5. **Install a published game from each cloud (`Library`).** Pack and publish an owner-prepared homebrew or synthetic test CIA (`save-relay 3ds pack ...` and `save-relay game-files publish the-game 3ds --folder prepared --mirror`). Open **Library** (`L` / `R`) on the New 3DS XL, check SD free space and status, press `X` to select `Source: Dropbox` and press `A` to install; then test `Source: Google Drive` and `Source: either` (including with one cloud temporarily disconnected).
6. **Cancel and resume an interrupted install.** Start an install of a multi-piece published game in **Library**, press `B` during `Downloading` to cancel at a piece boundary, confirm the **Library** screen shows `Resume (<bytes> on card)`, and press `A` to finish downloading only the remaining pieces and complete the install.

Record in `docs/device-gate.md` of the fork and on #399: app and fork versions, console system version, the services, each step's outcome, and any error text.

### C. Desktop Azahar (#397, after 1.0)

On Windows, on a Mac and on Linux (SteamOS), one title each: start the game once, `save-relay 3ds list` shows it; `3ds pull` brings a save from another device and the game loads it; play, `3ds push`, pull it elsewhere. Once with `3ds wrap` as the Steam launch option, and once with Azahar open (refused). Record pass or fail on the 3DS gate (#399): no title, file or path from the dump.

## The no-game-data check

`scripts/no_game_data.rs`: one standalone file, standard library only. CI's `no-game-data` job builds it with `rustc` and runs it over the files git tracks. It needs no cargo build, so it answers in seconds; the other jobs do not wait for it. `tests/no_game_data.rs` runs the same rules under `cargo test`, on the tree, on the generator's output and on planted files.

```sh
rustc --edition 2021 -O scripts/no_game_data.rs -o no-game-data
./no-game-data              # the tracked files, from the repo root
./no-game-data --all        # tracked and untracked files (not ignored ones), from the repo root: run it before you stage
./no-game-data --dir PATH   # every file under PATH
```

It fails on:

- **Names** (any folder, any case): `boot9.bin`, `boot9_prot.bin`, `boot11.bin`, `movable.sed`, `seeddb.bin`, `aes_keys.txt`, `otp.bin`, `secret_sector.bin`, `sector0x96.bin`, `nand.bin`, `nand_minsize.bin`, `essential.exefs`, `encTitleKeys.bin`, `decTitleKeys.bin`, `ticket.db`, `title.db`, `import.db`, `prod.keys`, `dev.keys`, `title.keys`.
- **Extensions:** `.3ds`, `.cci`, `.cia`, `.cxi`, `.cfa`, `.app`, `.tmd`, `.tik`, `.cetk`, `.3dsx`, `.smdh`, `.firm`, `.ncch`, `.nsp`, `.nsz`, `.xci`, `.xcz`, `.nca`, `.ncz`, `.nro`, `.nso`, `.keys`.
- **Magic bytes,** in binary files (a NUL in the first 8 KiB, or not UTF-8): `SMDH`, `3DSX`, `FIRM`, `PFS0`, `NSO0` at 0; `NRO0` at 0x10; `NCSD`, `NCCH`, `DISA`, `DIFF` (encrypted console saves and extdata) and `HEAD` (XCI) at 0x100; a CIA header (header size 0x2020, certificate chain 0xA00).
- **Size:** any file over 1 MiB; a binary over 64 KiB outside the allowed folders; a binary over 4 KiB under `tests/`.
- **Title ids** in text files, of applications, demos, updates and DLC (high `00040000`, `00040002`, `0004000e`, `0004008c`), spelled as 16 hex digits, as an emulator folder pair (`00040000/<low>`) or as a Rust literal (`0004_0000_xxxx_xxxx`), unless the unique id is in the invented range (`0xE00000` to `0xEFFFFF`) or the file is allowlisted. There is no exception for a single id: every id made up for a test or a doc, #393's included, is drawn from the invented range (PM ruling on #428). The one test that needs a unique id of 0 builds it from its parts.

The allowlists, each with why (in the script):

| Allowed | Why |
|---|---|
| `docs/design/`, `panel/src/fonts/`: binaries over 64 KiB | design mock-ups (PNG) and the panel's bundled fonts. The name, extension and magic rules still apply |
| any title id in `3ds/src/skip.rs` | the console app's list of titles never synced, from Cloudpoint (MIT, #405): ids and reasons, no game data |

Both allowlists stay by PM ruling on #428. Add to one only with a reason, and never for a file taken from a console, a dump or a title database. Planted samples in `tests/no_game_data.rs` are built at run time, so the test's own text passes.
