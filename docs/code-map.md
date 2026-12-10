# Code map

One Rust crate (`save-relay`: a library and a command-line tool), a C interface over it for Android and iOS apps, thin Kotlin, JNI and Swift wrappers, the panel's front end (`panel/`) and its Game Mode shell (`decky/`). It does two jobs: save sync through one of three services (Nextcloud over WebDAV, Google Drive, Dropbox), and resumable downloads of prepared game files for thin apps. The plan and the order of work: `ROADMAP.md`.

**Re-checked on 2026-12-09 against `main` at `b31389d`, where the second train, PR #643, has landed: it holds the first 2026-12-09 train (PR #609, twelve reviewed PRs, and the maps audit #612), #608 (the macOS jobs on the self-hosted Mac mini) and the second train's nine reviewed PRs (#626, #628, #629, #630, #644, #645, #646, #647, #648) with the PM's fixes.** Released tags: `v1.0.0-rc.1`, `v1.0.0-rc.2` (`961513c`), `v1.0.0-rc.3` (2026-11-26). `main` is 436 commits past rc.3 and versioned `1.0.0-rc.3`. Status words are the ones defined in `ROADMAP.md` § Status terms: implemented, tested, released, device-verified, in review (#PR), planned (#issue). In the Modules table the Status column is the pipeline's `present` (implemented on `main`) or `planned`. What open PRs add is listed in § In review on 2026-12-09. **Nothing here is device-verified by the owner yet.** Three agent device checks ran: install-wrap through Proton on the AMD handheld (2026-12-07, #72), 3DS save sync through the Azahar-Universal fork on the Android tablet (2026-12-07, Azahar-Universal #4), and the Android debug harness on the Galaxy Tab S12+ (2026-12-09, #484); `ROADMAP.md` § Where it stands has them.

## Capabilities

| Capability | implemented | tested | released | device-verified |
|---|---|---|---|---|
| Save sync engine and CLI | `src/sync.rs`, `src/plan.rs`, `src/transfer.rs`, `src/cli.rs` | `tests/sync_*.rs`, `tests/plan*.rs`, `tests/cli_run.rs`, `tests/remote_contract.rs`; CI `rust` | rc.3 | none (#26) |
| Nextcloud | `src/webdav.rs` | `tests/webdav_*.rs`; CI `integration` (`tests/cli_webdav.rs`): real Nextcloud on Linux, rclone on Windows and macOS | rc.2, rc.3 | none (#26, #287) |
| Dropbox | `src/dropbox.rs` | `tests/dropbox_*.rs`, `tests/sync_services.rs` over `FakeDropbox`; `tests/live_services.rs` ignored, no recorded run | rc.2, rc.3 | none (#47) |
| Google Drive | `src/gdrive.rs`, `src/gdrive/guard.rs` | `tests/drive_backend.rs`, `tests/gdrive_*.rs`, `tests/sync_services.rs` over `FakeDrive` | rc.2, rc.3; a source build has no Google client secrets and cannot sign in | none (#47) |
| Mark, wrap, cards | `src/presence.rs`, `src/wrap.rs`, `src/card.rs`, `src/steam/` | `tests/baton.rs`, `tests/wrap*.rs`, `tests/sync_cards.rs`, `tests/steam_*.rs` | rc.2, rc.3 | none (#72) |
| Panel, Decky, Add games | `src/panel.rs`, `panel/`, `decky/`; a Dropbox or Drive sign-in finishes in the panel with the code on standard input (#440), a disabled button looks unavailable (#477) | `tests/panel*.rs`, vitest suites and `decky/test_main.py` (CI `frontend`), `tests/steam_games_flow.rs` | rc.2, rc.3 | none (#72, #73, #212) |
| Launcher contract: global `status`, `sign-out`, positional `setup` (#302) | `src/cli.rs` | `tests/cli_services.rs` | no | none |
| Shared saves folders: manifest format 2, `strict_scope` (#303) | `src/manifest.rs`, `src/sync.rs` | `tests/shared_save_layout.rs` | no; rc.2 and older reject format 2 | none |
| Compatibility rule (#377) | `docs/adr/0007-compatibility-rule.md`; `save_relay_interface_version()` in `src/ffi.rs`, the header and both wrappers | `tests/rc2_tree.rs`, `tests/ffi_interface_version.rs` | no | none |
| Save slots | `--slot` in `src/cli.rs`; slot-suffixed manifest ids for the C interface (#313) | `tests/cli_run.rs`, `tests/ffi.rs` | `--slot`: rc.1, rc.2. C-interface ids: no | none |
| C interface for save sync | `src/ffi.rs`, `include/save_relay.h` | `tests/ffi.rs`, `tests/ffi_header.rs`, `tests/ffi_bindings.rs` on desktop hosts; CI `bindings` cross-builds only | rc.2 (iOS arm64 static library zip); Android arm64 `.aar` from the next tag (#375) | none (#289) |
| Wrappers | `bindings/android/` (and its debug harness `bindings/android/example/`, #484), `bindings/ios/` | CI `bindings` compiles and type-checks, and builds the harness APK; no run | Swift file and header inside the iOS zip (rc.2); Kotlin `classes.jar`, JNI `.so` and sources inside the Android `.aar` (#375) | none |
| Game files, interim (#324), now compatibility wrappers | `src/game_files.rs`: `save_relay_download_game_files` and `save_relay_game_files_status`, deprecated wrappers over the new engine (`Layout::Inline`); Kotlin and Swift wrap both; no CLI. Owner ruling 2026-11-25: they stay until after 1.0, then are removed | `tests/gamefiles_layouts.rs` (no inline unit test remains) | no | none |
| Game files, three services (#309, #310, #371, #483, #485, #486, #487, #501, #502) | `src/gamefiles/` (`mod`, `engine`, `manifest`, `fsx`); `save-relay game-files plan\|download\|installed\|cleanup\|manifest\|publish` (`src/cli/game_files.rs`); `save_relay_game_files_*` in `src/ffi.rs` and `include/save_relay.h` (interface version 3 since #502: the offline installed check; 2 since #371: the `<os>` layout, the `_legacy` calls, `storage_full`); Kotlin and Swift calls; the four `_expecting` calls that refuse another build or ABI (#486, #501; new functions, no version change); `gamefiles::engine::external` for files another transport fetched (#483, Rust only); `GameSource` for Dropbox, Nextcloud (WebDAV) and Drive, each with bounded range reads | `tests/gamefiles_*.rs`, `tests/cli_game_files.rs`, `tests/ffi_game_files.rs`, `tests/ffi_game_files_expecting.rs` over fakes and local servers; `tests/gamefiles_nextcloud_live.rs` is ignored and is a Linux `integration` step in CI (green on `f9363ed`). No real Dropbox or Drive run | no | none |
| Save-sync hardening: bounded reads (K5), rotated token stored (K8), symlinks the same both ways (K4), one lock per game (K7), a safety copy before a pull or restore replaces saves (K6, #453, #459) | `src/transfer.rs`, `src/remote.rs` and the backends (K5); `src/creds.rs`, `src/oauth.rs` (K8); `src/scan.rs`, `src/transfer.rs` (K4); `src/lock.rs`, `src/sync.rs`, `src/ffi.rs` (K7); `src/transfer.rs`, `src/sync.rs`, `src/local.rs` (K6) | per-item tests in `tests/` (`tests/sync_safety_copy.rs`); CI `rust` x3. A file the game creates or rewrites during a pull is set aside once, published without replacing and rolled back without overwriting (#458, #572) | no (after rc.3) | none |
| Turn off save sync, keep game-file installs (#493, #506, #569) | `save-relay sync-off`, `src/cli.rs`, `src/local.rs`, `src/creds/file.rs`, `src/service.rs`; `save_relay_sync_off()` with Kotlin and Swift | `tests/sync_off.rs`, `tests/sync_off_followup.rs`, `tests/ffi.rs` | no | none |
| Publisher (#328, #349, #384, #385, #386, #446, #485, #580) | `src/dropbox/upload.rs`, `src/gdrive.rs` `upload_large`, `src/webdav/upload.rs`, `src/gamefiles/publish.rs`, `save-relay game-files manifest` and `publish` | `tests/dropbox_upload.rs`, `tests/gdrive_upload.rs`, `tests/webdav_chunked*.rs` (`webdav_chunked_live` ignored, a Linux `integration` step), `tests/cli_game_files_publish.rs`, `tests/issue_580_*.rs`, over fakes; no real Dropbox or Drive run | no | none (#391) |
| Home-network hub (#433, feature `hub`): pieces 1 to 6, the host record and `hub publish` (#500, merged 2026-12-09 in train PR #609) | `src/hub.rs`, `src/hub/`, `src/cli/hub.rs` | `tests/hub_*.rs`, `tests/cli_hub.rs` and inline tests; CI runs the hub's inline tests and every `tests/hub_*.rs` and `tests/cli_hub*.rs` file, and `scripts/check-hub-tests.sh` fails on an unlisted one (#613, PR #630, merged 2026-12-09 in train PR #643); the desktop release binary and the Android `.aar` build with `hub`, and `verify` runs `hub --help` on Linux. `hub publish`'s prune counts only valid builds and never takes the last one (#601, PR #645, merged 2026-12-09 in train PR #643); the serving hub, `hub pull`, `hub find`, `pair`, `peers`, `serve` and the C interface are planned | no | none (#533, #536) |
| 3DS save-set contract and conflict rule (#393, #394, merged 2026-12-09 in train PR #609) | `src/threeds.rs`, `src/threeds/layout.rs`, `src/threeds/tie.rs`, `docs/3ds-layouts.md`, `docs/3ds-testing.md`; the console's platform layer in `3ds/` (#406); #425 (PR #647, merged 2026-12-09 in train PR #643; `src/cli.rs`, tested in `tests/cli_game_id.rs`): a 3DS game id refuses `--slot` and a remembered 3DS game's manifest is checked on load | `tests/threeds_layout.rs`, `tests/threeds_tie.rs`, `tests/threeds_fixtures.rs`, `tests/no_game_data.rs`, `tests/cli_game_id.rs`; CI `no-game-data`; CI `threeds-host` (#614, PR #628, merged 2026-12-09 in train PR #643) runs `3ds/`'s own tests on the host (the console target is never built) | no | none (#399); agent run 2026-12-07 through the fork (Azahar-Universal #4) |
| 3DS console sign-in core (#619, PR #629, merged 2026-12-09 in train PR #643) | `3ds/src/signin.rs` (Dropbox no-redirect PKCE, pure QR payload and short link, atomic SD-card `TokenStore`), `docs/3ds.md`, ADR 0005 addendum | host tests over `FakeDropbox` (`3ds/src/signin.rs`), run by `threeds-host` | no | none; not built for the console, never run against live Dropbox (#623, #341) |
| Two clouds: saves and game files on a primary and a second cloud (planned, owner ruling 2026-12-09; ADR 0012, #709) | planned: `src/mirror.rs` and `src/mirror/{copy,reconcile,run,tree}.rs`, `src/gamefiles/mirror.rs`, `src/cli/mirror.rs`; the 3DS console's install and Drive sign-in in `3ds/src/{install,ctr_am,drive_signin}.rs`; `docs/adr/0012-saves-and-installs-on-two-clouds.md` | none yet: the locked tests are written in each step's issue (#711-#736) | no | none |
| Verified safety copy for game-file updates (#496, after 1.0; #597 merged 2026-12-09 in train PR #609) | `src/safety.rs`: nothing calls it yet | `tests/issue_safety_copy.rs` | no | none |
| Dependency audit (#376; #439 merged 2026-12-09 in train PR #609; #538 closed; #457 and #662 follow) | `.github/workflows/check.yml` `audit`, `deny.toml` (no accepted advisories since #662; a yanked crate fails the audit); the WebDAV parser and the 3ds crate's own lock on quick-xml 0.42, the 3ds workspace audited too; `.github/dependabot.yml` skips major updates until after 1.0 (#604) | CI `audit` | no | none |
| Release gates and the Android asset (#374, #375) | `.github/workflows/release.yml`; the `.aar` with the C interface and Kotlin wrapper | release dry runs on pull requests and pushes to `main` (#615) | the `.aar` ships from rc.4 | none |
| macOS signing | `scripts/macos-sign.sh`, `release.yml` | never run with a certificate: no Apple secret is set | rc.1 and rc.2 Mac binaries are unsigned | none (#287) |

## In review on 2026-12-09

Files the open PRs add or change. Each row moves into the tables above, in the same PR, when it merges. The first train (#609) and the second train (#643, with its nine children) landed on `main` on 2026-12-09 and are in the tables above; so are #572 (the K6 late-write guard), #608 (the macOS jobs on the self-hosted Mac mini) and the maps audit #612.

| PR (issue) | Adds or changes |
|---|---|
| #625 (#491) | the before-Play session controller, `src/session.rs`, awaiting a review |
| #330 (#319) | `docs/3ds.md`: the bridge protocol specification (design only; the bridge is the fallback if the console's TLS test fails) |
| #552, #641, #642 | 3 Dependabot minor-update PRs (cargo, actions, pnpm); major updates are skipped until after 1.0 (#604) |

## Platforms (R04)

| Platform | CPU in releases | CI | Credential store | Notes |
|---|---|---|---|---|
| Linux (SteamOS handhelds) | x86_64, static musl | `ubuntu-latest`: `rust`, `integration`, `frontend`, `keyring`, `threeds-host`, `memcheck` | Secret Service (`secret-service`) | XDG folders. Game Mode may have no unlocked Secret Service and may show no browser, so Drive and Dropbox setup there defaults to the code flows. `wrap` finds Steam native or Flatpak and maps Windows games into their Proton prefix. The Decky plugin is Linux only. The musl binary is built only by `release.yml`. No aarch64 build |
| Windows (desktop) | x86_64, unsigned by owner decision for 1.0 | `windows-latest`: `rust`, `integration`, `keyring` | Credential Manager (`windows-credential-manager`; Windows caps an entry at 2560 bytes, `CRED_MAX_CREDENTIAL_BLOB_SIZE`) | `%APPDATA%`, `%LOCALAPPDATA%`; Documents from `SHGetKnownFolderPath`. Save-set paths use `/` and are converted at the file-system edge. Steam in its default install folder (Program Files (x86)) unless `SAVE_RELAY_STEAM_DIR` says otherwise. No arm64 build |
| macOS | arm64 CLI only (owner decision), unsigned until #287; no library asset, no Intel build for 1.0 | `macos-latest` legs on the self-hosted Mac mini runner (tag builds on hosted macOS): `rust`, `integration`, `threeds-host`; `keyring` on hosted macOS | Keychain (`macos-keychain`) | a Must (M17, amended to the CLI on Apple Silicon). `wrap`, `install-wrap` and the Steam-running check build and test here but are untried on a Mac. The release build sets `MACOSX_DEPLOYMENT_TARGET` 11.0 (`release.yml`) |
| iOS | arm64 device static library (rc.2) | `bindings` (cross-build, Swift type-check, including `bindings/ios/example/`) | the app's, through callbacks (`host-app`); `SaveRelayKeychain` in the Swift wrapper is a ready-made one | a Must (M18). No simulator slice or XCFramework, so nothing runs in CI. The release build sets `IPHONEOS_DEPLOYMENT_TARGET` 15.0 (`release.yml`), as the harness README's iOS 15 or later |
| Android | `save-relay-<version>-aarch64-linux-android.aar` (`scripts/android-aar.sh`, #375), from the next tag | `bindings` (cross-build, `kotlinc`, NDK clang) | the app's, through callbacks (`host-app`); a reference host and file store in `HttpUrlConnectionHost.kt` (#347) | a Must (owner ruling 2026-11-25). The release `.aar`'s minimum API level is 29 (`docs/android.md`); CI's check builds still link for 24. `docs/android.md` holds the foreground rule for finishing a sign-in |

Rules that keep it portable: no system library at build or run time (rustls, not OpenSSL; `getrandom` for PKCE); the one non-Rust piece is `ring`, which needs a C compiler; OS-specific code is gated in `platform` (folders), `creds` (stores), `scan` and `transfer` (file-system edge) and `wrap` (signals, console events); save paths are `/`-separated strings until joined onto the saves folder. Mobile builds use `--no-default-features --features ffi`: no `ureq`, `ring` or `keyring`; the app supplies `http::Transport`, `CredentialStore` and folders through `SaveRelayHost`. `KeyringStore` is exercised against each OS's real credential store by the `keyring` job (#617).

## How it fits together

```mermaid
flowchart TD
    Launcher["port launcher"] -->|"save-relay pull/push --json"| CLI
    SteamOpt["Steam launch option: save-relay wrap -- %command%"] --> CLI
    Decky["decky/: main.py runs save-relay --json"] --> CLI
    Front["panel/: React views, Bridge"] --> Decky
    Front -->|"POST /api/command + token"| Panel
    App["Android / iOS app"] --> Bind["bindings/: Kotlin + JNI, Swift"]
    Bind --> FFI
    subgraph crate["save-relay crate"]
      FFI["ffi: C interface, HostCreds, HostTransport"] --> CLI
      FFI --> GameFiles["gamefiles: engine; game_files: #324 wrappers"]
      FFI --> Service
      FFI --> OAuth
      CLI["cli: parse, run"] --> API["api: envelope, data shapes, exit codes"]
      CLI --> Local["local: config, last-synced, records"]
      CLI --> Creds["creds: CredentialStore"]
      CLI --> Sync["sync: pull, push, status, history, restore, repair, where, picture"]
      CLI --> Wrap["wrap: pull, child, push"]
      CLI --> Launch["steam::launch: install-wrap"]
      CLI --> Cloud["steam::cloud: Steam Cloud answers"]
      CLI --> Panel["panel: 127.0.0.1 server, token"]
      CLI --> Service["service: open the chosen backend"]
      Panel --> CLI
      Panel --> OAuth
      Wrap --> Sync
      Wrap --> Pending["pending: choices, answer"]
      Wrap --> Lud["ludusavi: data cache, translate"]
      Lud --> Steam["steam: folders, libraries"]
      Launch --> Vdf["steam::vdf"]
      Steam --> Vdf
      Sync --> Plan["plan (pure)"]
      Plan --> Presence["presence (pure): playing.json"]
      Sync --> Transfer["transfer: staged upload and download"]
      Sync --> Scan["scan: local set + SHA-256"]
      Sync --> State["state, layout, retention, stamp, card (pure)"]
      Sync --> Remote["remote: Remote trait, MemoryRemote"]
      Transfer --> Remote
      Remote --> Local
      Scan --> Manifest["manifest, glob"]
      Manifest --> Platform["platform: OS, folders"]
      Service --> WebDav["webdav"]
      Service --> Dropbox["dropbox"]
      Service --> Drive["gdrive + guard"]
      WebDav -.implements.-> Remote
      Dropbox -.implements.-> Remote
      Drive -.implements.-> Remote
      GameFiles --> Dropbox
      Dropbox --> OAuth["oauth: PKCE, sign-in, TokenSource"]
      Drive --> OAuth
      OAuth --> Clients["clients: app registrations"]
      WebDav --> Http["http: Transport"]
      Dropbox --> Http
      Drive --> Http
      OAuth --> Http
      Cloud --> Http
      Lud --> Http
      Fake["fake: FakeDropbox, FakeDrive"] -.implements.-> Http
    end
    Http -.feature http.-> Ureq["UreqTransport: ureq + rustls"]
    Creds -.feature keyring.-> OS[("OS credential store")]
    FFI -.callbacks.-> App
```

Edges the picture leaves out for room: `sync` reads `steam` and `platform` for the card's screenshot; nearly every module uses `error`.

### Data flow: save sync

1. Entry: `cli::run` (process arguments) or a C function, which builds the same arguments and calls `cli::run_with_net` with the app's store and transport. One code path, one envelope shape.
2. `cli` loads the manifest (`manifest`, expanded by `platform`), the machine's config and last-synced record (`local`), the credential (`creds`), and opens the backend (`service::open` -> `webdav` | `dropbox` | `gdrive`, the latter two with an `oauth::TokenSource`).
3. `sync::pull` or `push`: `scan` hashes the local save set; `Remote::get` reads `state.json` and `playing.json`; `plan::decide_with_mark` (pure) returns Noop, Adopt, Pull, Push, Conflict, Offline or Held.
4. Pull: `transfer::stage_entry` checks for links below the saves folder, downloads changed files to part files, checks every hash, then `commit_staged_guarded` checks again, copies replaced saves into the safety folder, sets old files aside and renames the parts in, rolling back on failure. Push: `scan` reports links it skipped in the `message`; `transfer::upload_entry` writes to `incoming/`, moves it into `history/`, then `state.json` is written with a precondition (the backend's guard: `rev/<n>` claim on WebDAV, `rev` on Dropbox, claim files on Drive). `retention` prunes to 10.
5. `local` records the new last-synced set; `api` prints one envelope line; the exit code comes from the action or the error.

### Data flow: game-file install

**Before #331 (interim, #324; one unit test, not released):** `ffi::save_relay_download_game_files(manifest_json, dest_dir)` -> `game_files::GameFilesManifest::parse` and `validate` -> `service::open_dropbox` -> `GameFileRemote::get_range` per 4 MiB chunk -> part file -> SHA-256 -> `fs::rename` into `dest_dir`. Dropbox only. It replaced existing files, had no symlink or containment guard, accepted a 200 answer to a range request and read an unbounded body (`ROADMAP.md` Known risks K1). All of that is gone: the two #324 functions now run the engine below (`game_files` turns their inline manifest into `Layout::Inline`).

**Now (#331; implemented, tested, not released, not device-verified):** host calls plan, then download (or `save-relay game-files plan` and `download`) -> `service::open_game_source` (`WebDav` for Nextcloud, `Dropbox` or `Drive`, each a `GameSource` with bounded range reads) -> the engine reads `game-files/<app_id>/<os>/manifest.json` (at most 4 MiB; `<os>` is the host's, `HostOs::current()`; when it is not there, the flat `game-files/<app_id>/manifest.json` of rc.3 is read in place, #371), validates paths (`caseless`, `unicode-normalization`), plans against `dest_dir` and the checkpoint in `state_dir` -> a free-space check before the first byte and before each file (`storage_full`, #371) -> ranged chunks (default 4 MiB, at most 32 MiB) into part files -> SHA-256 per file -> publication by a no-replace step, never replacing a player file. Every file is reached through `gamefiles::fsx` (handle-relative no-follow opens on Unix; reparse-point refusal and a no-replace move on Windows). A service that ignores `Range` answers `range_unsupported`; a file changed on the server is `remote_changed`. `Layout` is chosen by the host (Standard, Flat, a legacy root given as `--legacy-root` or to the `_legacy` C calls, or Inline), never by a manifest. Cancel keeps the checkpoint (it is the pause); one download per process; progress is polled. On the command line Ctrl-C after a durable checkpoint exits 7.

### Hub pairing

`hub::pair` (#511) pairs a device with the hub by numeric comparison, in the source app's message order, version 2: the hub commits to its key, the two sides swap keys, both screens show six digits, the device sends its MAC'd Accept (or the all-zero refusal), and the hub answers with its own MAC'd Accept only after its owner's Accept, inside the two-minute wait. Each side records the other only after both Accepts. A successful exchange is 105 bytes from the device and 138 from the hub.

Known limit, kept for 1.0: after the device's Accept neither side sends or reads anything until the hub's answer, so a stream that cannot time out does not stall there; the hub still blocks waiting for the device's Accept on a stream with no timeout. If the owner accepts on the hub and the device's Back or the device's own expiry comes after its Accept, the hub may record a device that did not record the hub. That is harmless: the device holds no key for the hub, so it cannot open a channel without pairing again, and `remove_peer` removes the stray record today; `hub forget` is planned in #516. Sending the device's Accept last would close this; that wire change is a later pairing version, after 1.0.

## Server layout

The same tree on every service, under one folder (`root`, default `save-relay`): in the user's Nextcloud files; in Dropbox under the app folder; in Google Drive as a folder the app created (`drive.file`).

```text
<root>/<game>/state.json                      ServerState: revision, device, time, entry, files
<root>/<game>/playing.json                    the open-elsewhere mark: device, since, revision_read
<root>/<game>/history/<stamp>-<device>/...    one dated copy per push or conflict backup, with
                                              .save-relay-files.json, .save-relay-card.json and
                                              .save-relay-picture.jpg|png
<root>/<game>/incoming/<stamp>-<device>/...   an upload in progress
<root>/<game>/rev/<n>                         WebDAV only: the create-once claim on revision n (#149)
<root>/<game>/set-aside/rev<n>-<entry>        WebDAV only: an entry `repair` moved aside (#159)
game-files/<app_id>/<os>/manifest.json, files/...
                                              prepared game files, outside <root>; <os> is android, ios,
                                              linux, macos, windows or 3ds, the host's. The flat
                                              game-files/<app_id>/manifest.json, files/... of rc.3 is read
                                              in place when the <os> folder has no manifest (#371);
                                              `--legacy-root`, a `_legacy` C call or a wrapper
                                              `remote_root` names another folder
```

`<game>` is the manifest id, or `<id>-slot-<n>` (n 1-10) for a slot. The current saves are the history entry `state.json` names (`docs/adr/0001-current-is-a-history-entry.md`). A push becomes current only when the guarded `state.json` write succeeds; the loser of two racing pushes gets `changed_on_server` (`docs/adr/0002-storage-backends.md`). Google Drive also keeps `.claim-<id>` files beside `state.json` for a day.

On each machine, with no password or token in any of them:

| File | Holds |
|---|---|
| `<config>/save-relay/config.json` | server (an address, or `gdrive` / `dropbox`), user, root, device |
| `<config>/save-relay/settings.json` | device-local session preferences (`SessionSettings`: `ask_off` for first-start "Not now" and sync-off, #491) |
| `<config>/save-relay/mirror.json` | planned (#711): the second cloud (service key and user; no secret) |
| `<data>/save-relay/last/<game>.json` | revision and file list last synced |
| `<data>/save-relay/mirror-pending.json` | planned (#716): games whose second cloud is behind, caught up by the next run or `mirror sync` |
| `<data>/save-relay/games/<game>.json` | manifest and saves folder last used |
| `<data>/save-relay/session/<game>.json` | when the last pull ran (card playtime) |
| `<data>/save-relay/pending/<game>.json` | a pending choice a wrapped game waits on |
| `<data>/save-relay/waiting/<game>` | the "wait" answer to a held choice |
| `<data>/save-relay/drive-claim-evidence/<game>.json` | evidence for Drive claim recovery in `repair` |
| `<data>/save-relay/locks/<game>.lock` | per-game OS file lock held across `pull`, `push`, `checkpoint`, `remark` and `restore` |
| `<data>/save-relay/safety/<game>/<stamp>-<n>/` | the safety copies a pull or restore keeps of the files it replaces (K6) |
| `<data>/save-relay/push-waiting/<game>.json`, `mark-waiting/<game>.json` | a checkpoint's push or mark write that did not finish (#365, #490) |
| `<data>/save-relay/game-files.json` | the game-files sign-in kept by `sync-off` (#493) |
| `<data>/save-relay/hub/<app-id>/<os>/<build>/` | a build `save-relay hub publish` copied onto this build computer's hub: payload files, `hub-build.json`, `manifest.json` last (#500, feature `hub`); a paired device's `peers.json` lives in the app's hub folder |
| `<data>/save-relay/ludusavi/` | cached ludusavi data, its ETag, `steam-index.json` |
| `<data>/save-relay/steam/cloud.json`, `cloud.lock` | cached Steam Cloud answers |
| `<data>/save-relay/ffi/<id>.manifest.json` | the manifest a C call passed as text |

The JSON records `LocalStore` writes, and `steam/cloud.json` through the same writer, go through `craft_atomic::atomic_write` (`local::write_json`). Three do not: `ffi/<id>.manifest.json` is a plain `std::fs::write` (`src/ffi.rs`), `waiting/<game>` is a plain write of a process id, and the ludusavi cache uses its own temp-file-and-rename (`src/ludusavi.rs`). The JSON records carry `format: 1` and anything else is refused; the exceptions are `waiting/<game>` (no format field), the cached ludusavi data file (upstream's own file) and the stored manifest text, which is format 1, or 2 with `strict_scope`. The compatibility rule is written: `docs/adr/0007-compatibility-rule.md` (what a 1.x build reads, how a format may change, what an older build does with a newer one), locked by `tests/rc2_tree.rs` over a tree written by rc.2. In a saves folder every name starting `.save-relay-` is reserved: the port's sidecar `.save-relay-meta.json` and download part files.

## Modules

| Path | Status | Owns | Interlinks |
|---|---|---|---|
| `src/error.rs` | present | `Error`, one stable `code()` per variant (31 codes, § Error codes); `TooLarge` (K5) shares `server_error` | all |
| `src/platform.rs` | present | `Platform`, `PathVars` (home, data, config, documents), `AppDirs` | `manifest`, `local`, `cli` |
| `src/manifest.rs` | present | `Manifest` JSON: format 1, or 2 with `strict_scope` (#303); id, name, per-platform saves template, `saves_from: "launcher"`, include, exclude; placeholder expansion | `platform`; read by `scan`, `sync`, `cli` |
| `src/mirror.rs` | present (X4) | the two-cloud mirror: `Which`, `Side`, `Verdict`, `compare` | `state`, `stamp` |
| `src/mirror/tree.rs` | present (X11) | `verify_tree` (`VerifyReport`: same bytes under a folder on two clouds, each file hashed as it streams through `get_to`) and `copy_tree` (`CopyOptions`, `CopyTreeReport`: plan, copy only missing files with `Precondition::Absent`, read back and verify; never delete or overwrite a different file) | `remote`, `scan`, `error` |
| `src/mirror/copy.rs` | present (X5) | `copy_entry` (`CopyReport`: copy one whole history entry of one game from one cloud to another, walking the entry folder, checking each file the list names, staging in `incoming/mirror-<entry>/` and moving it into place; skipped when the destination already lists the entry; never writes `state.json`) | `remote`, `scan`, `transfer`, `error`, `layout` |
| `src/mirror/reconcile.rs` | present (X6) | `reconcile_game` (`MirrorReport`: read both clouds for one game, ask `compare` (X4) and act with `copy_entry` (X5); seed or fast-forward copies the ahead cloud's current entry to the other and writes its `state.json` bytes unchanged; a divergence copies each side's current entry to the other and writes one merged state (the newer side's, `revision = max + 1`) to both; an unreachable cloud writes nothing, a refused precondition is `changed_on_server`) | `mirror` (`compare`), `mirror::copy`, `remote`, `state`, `error`, `layout` |
| `src/mirror/run.rs` | present (X7) | `push_mirrored` / `checkpoint_mirrored` (`Mirrored`: the engine runs on the primary, or the secondary when the primary cannot be reached, then the two clouds are reconciled (X6) around it; a reconcile error records the game in `mirror-pending` and reports the cloud that was behind, and a real push clears this device's stale open-elsewhere mark from the other cloud), `pull_mirrored` (reconcile first, best effort, then the engine on the primary or, when offline, the secondary, and the served cloud's `playing.json` copied to the other), `retry_pending` (`reconcile_game` per pending game, clearing the record when it worked); `LocalStore::{mirror_pending, mark_mirror_pending, clear_mirror_pending}` | `sync`, `mirror/reconcile`, `local`, `presence`, `remote` |
| `src/glob.rs` | present | `matches`, `selected` | `scan` |
| `src/scan.rs` | present | `FileEntry`, `SaveSet`, `scan`; skips reserved names; skips symlinks silently | `glob`, `card` |
| `src/stamp.rs` | present | UTC text both ways | `layout`, `state`, `sync` |
| `src/state.rs` | present | `ServerState`, `LastSynced` with checks | `scan`; `plan`, `local`, `sync` |
| `src/layout.rs` | present | every server path, entry names, `device_slug` | `stamp` |
| `src/plan.rs` | present | pure decision table: `decide`, `decide_for_folder`, `decide_with_mark` | `scan`, `state`, `presence` |
| `src/retention.rs` | present | pure `to_drop`, `markers_to_drop`; `KEEP = 10` | `layout` |
| `src/safety.rs` | present (#597, part of #496, after 1.0; merged 2026-12-09 in train PR #609) | `copy_verified` (a staged, read-back-checked copy of a folder under `root/<stamp>`), `prune` (keep the newest N, drop staging), `count_files`, `GAMEFILES_SAFETY_KEEP = 10`; nothing calls it yet | `stamp` |
| `src/presence.rs` | present | pure `Mark`, `check` -> Free, Mine, Elsewhere. The mark never expires | `plan`, `sync` |
| `src/card.rs` | present | pure `Card`, `Sidecar`, picture check (512 KiB), `is_reserved` | `stamp` |
| `src/remote.rs` | present | the `Remote` trait (list, get, put with `Precondition`, mkcol, copy, move_to, delete, plus two backend-specific repair hooks; K5: `get_to` streams a file to a writer under a size bound, `put_file` uploads from a reader, with in-memory defaults), `MemoryRemote`; bounds `MAX_GET_BYTES` (64 MiB, a whole-file `get`), `MAX_IN_MEMORY_PUT` (256 MiB), `STREAM_THRESHOLD` (8 MiB) | implemented by the three backends; depends on `local` for Drive claim evidence |
| `src/http.rs` | present | `Request` (hides `Authorization`; `bearer` pre-sizes that header and every header value is wiped when the `Request` drops, K8; optional `max_response_bytes`: every backend request sets one, `MAX_ANSWER_BYTES` 16 MiB unless its own), `Response`, `Transport` (`send`; K5: `send_streaming` for a body read from a reader, `send_to` for a 2xx body streamed to a writer under a bound, both with in-memory defaults for a transport that cannot stream, such as an app's through the C interface); `UreqTransport` behind feature `http` (connect 5 s, idle 60 s, `MAX_REQUEST_BODY` 256 MiB for an in-memory body, streams both ways, bundled webpki roots only); answer bodies are read with `creds::read_wiping`, K8; `too_large` turns an over-bound refusal into `Error::TooLarge` | all backends, `oauth`, `ludusavi`, `steam::cloud` |
| `src/service.rs` | present | `Service` (`ALL`, keys, labels), credential account names (`token_account`, `game_files_account`, `google_client_account`), `open` / `open_with`, `open_game_source` (the `GameSource` of the configured service, Nextcloud, Dropbox or Drive, with its token source), `open_game_files_source` (that source, or the game-files record "turn off save sync" kept), `storing_rotation` / `storing_game_rotation` (runs a command with a rotated refresh token stored when it is issued; used by the CLI, the game-file commands and the C interface) | `webdav`, `dropbox`, `gdrive`, `oauth`, `creds` |
| `src/webdav.rs` | present | URL and path encoding, `parse_propfind`, `WebDav` (`If-Match`, `rev/` claims), `http_warning` for plain `http://`, `GameSource` (Range reads, strong ETag as identity, `If-Match` on resume). A save over its stream threshold goes up as one streamed PUT (`Transport::send_streaming`). No retry | `Remote`, `http` |
| `src/webdav/upload.rs` | present (#385, #446) | the publisher's Nextcloud part (#328): `upload_large` through Nextcloud chunked upload v2 (`MKCOL` an upload folder under `remote.php/dav/uploads/<user>/`, `PUT` numbered chunks of `MIN_CHUNK` (5 MiB) to `MAX_CHUNK`, `MOVE .file`; `Destination` and `OC-Total-Length` go on the `MKCOL` too, and a destination that already holds the exact bytes (a retry after a completed `MOVE`) finishes with nothing sent, #446); the folder name binds path, size, chunk size and SHA-256, so a later call resumes by listing it and sending only missing or wrong-size chunks; a server without chunking (rclone) gets one streamed PUT up to `PLAIN_PUT_MAX` (4 GiB), refused above it; every result is size-checked and read back against its SHA-256 | `webdav`, `http` |
| `src/hub.rs`, `src/hub/{net,stream,discover,peers,session,pair,channel,service,host}.rs` | present: pieces 1, 2, 3, 4, 5 and 6 of #433 and the host record (#522) (feature `hub`) | the home-network hub, ported from ACNH-Universal in pieces: `net` (`is_home_network`: loopback, 10/8, 172.16/12, 192.168/16, 169.254/16, the tailnet's 100.64/10, fc00::/7, fe80::/10; `local_home_address`, `local_tailnet_address`, `pick_listen_addresses`), `stream` (`Stream`, `IO_TIMEOUT` 5 min, `TcpHubStream` that refuses a peer outside the home network before connecting or using it, `MemoryHubStream` for tests), `discover` (piece 2, #498): `announce` and `discover` over mDNS (`mdns-sd` 0.21.7) under one service for every app, `_save-relay._tcp.local.`, with `app=<app id>`, `hub=<name>`, `targets=<HostOs tokens>` (the older `mac` read as macos) and an optional `tailnet` in TXT; `discover(app_id, wait_ms)` keeps only that app's records; only home-network addresses are announced or returned; Android needs a Wi-Fi `MulticastLock` held by the app while it browses (the Kotlin piece), `peers` (`Peer`, `read_peers`, `find_peer`, `add_peer`, `remove_peer`: `peers.json` in the app's hub folder, written `0600` in one atomic step, keys wiped from memory; `Peer::key`), `session` (`PairingSession` over a `Clock`: open `CODE_LIFETIME` 5 min, one attempt at a time, `PAIR_WAIT` 2 min, closed by a success or `MAX_FAILED_ATTEMPTS` 3; `Refused::{Busy, Closed}`; the owner's answer by attempt id), `pair` (the exchange by numeric comparison: the hub commits first, X25519, HKDF-SHA256 keys and six digits from the transcript, MAC'd Accepts both ways, each side records the other only after both Accepts; the hub checks the two-minute deadline before acting on the owner's answer; once it has the device's Accept it reads nothing more and waits only for the owner; the limits are in "Hub pairing" above; Back before the device's Accept sends the all-zero refusal, Back after it sends nothing and may leave a hub-only record (see "Hub pairing" above); HKDF extract/expand outputs, HMAC pads and inner digests use wiping buffers, and SHA-256 keyed state wipes on drop (K8); `PairWire` holds the app's magic and label: an app that shipped pairing passes its own (ACNH-Universal passes `ACNHPAR` and `acnh-universal/hub/pair/v2`, so its devices keep pairing), a new one takes `PairWire::for_app(app_id)` (`SRLYPAR`, `save-relay/<app-id>/hub/pair/v2`); `DeviceAttempt`, `pair_device_in`, `pair_hub_in`, `pair_failure`), `channel` (the sealed transfer channel: mutual HMAC-SHA256 handshake over the app's 8-byte wire tag, fresh 256-bit salts and target, then length-prefixed ChaCha20-Poly1305 frames with directional keys and monotonic 64-bit counter nonces; reuses the wiping HMAC helper and constant-time comparison, and enables Poly1305's zeroize alongside ChaCha20-Poly1305 so keys and authenticator state wipe on drop (K8); `ChannelWire` holds the app's tag and HMAC label, `ChannelWire::for_app(app_id)` uses `SRLYHUB1` and `save-relay/<app-id>/hub/transfer/v1/`; `CHUNK_SIZE`, `Channel`, `handshake`, `handshake_peer`, `handshake_hub_in`, `handshake_device_in`, `transfer_error`), `service` (request routing: one header carrying the per-app 8-byte `RouteWire` magic — `RouteWire::for_app(app_id)` derives `SRLY` + 4 bytes of `SHA-256("save-relay/<app-id>/hub/route/v1")`, `RouteWire::new(magic)` takes an existing app's magic — plus `Operation::{Pair = 1, Files = 3}`, target `HostOs` byte 0..4 and validated device name up to 128 UTF-8 bytes; `REQUEST_TIMEOUT` 10 s before the header, switching to `IO_TIMEOUT` for `Files`; `Files` refuses any unpaired name before calling `RequestHandler::files`, `Pair` routes unpaired callers too; `RequestReport` names paired devices only and `"unpaired"` otherwise; `write_route`, `read_route`, `serve_request`, `serve_request_reported`, `connect`; `serve_request_hooked` wraps `serve_request_reported` in a byte-counting `Stream`, times the request and calls a `RequestHook` once with the finished record, reporting a request that failed before its header with no device and no operation). Failures are `Error::Hub`, or `Error::Pairing(PairFailure)` (Mismatch, TimedOut, Busy (class `retryable`), Closed, Update, Cancelled) (code `hub`). `publish` is `src/hub/publish.rs` below; the pull through `gamefiles::engine`, `hub serve`, `hub find`, `hub pair`, the rest of the `hub` command line and the C interface and Kotlin calls follow (#433) | `error` |
| `src/hub/host.rs` | present (#522, part of #433; feature `hub`) | what a running hub reports: `RequestRecord` (address, device, operation, bytes sent, seconds, result) and its one-line display `hub: <addr> <device> <op> sent <n> bytes in <s> s: ok\|failed (...)`, which never carries the pairing digits; `HostStatus` (pairing armed, waiting device, served count, last error code); `RequestHook`, the `Fn(&RequestRecord)` each finished request is reported to once | `session` (`WaitingDevice`), re-exported by `hub` |
| `src/hub/publish.rs` | present (#500, merged 2026-12-09 in train PR #609; feature `hub`; ported from ACNH-Universal; open follow-up #600) | a build computer offers a prepared game: `publish(hub_dir, app_id, os, from, build_id)` copies `from` into `<hub>/<app_id>/<os>/<build>/`, writes the gamefiles v1 `manifest.json` last (a folder-supplied manifest is verified by size and SHA-256 while streaming), skips the hub's own logs (`logs/`, top-level `*.log`/`*.log.prev`), keeps the newest two valid builds per app and OS in `hub-build.json`'s `published-at` (a broken build folder is not counted and is left alone), and never takes a build id as a folder name (the folder is the manifest digest's first 16 lowercase hex digits); `newest(hub_dir, app_id, os)` serves the newest valid build and skips a broken manifest; `is_build_name`, `Published`. A failed publish leaves nothing behind (a staging folder renamed into place) | `gamefiles::manifest` (`check_app_id`, `scan_with`, `to_json`, `parse`, `sha256_file`, `is_skipped_entry`), `HostOs` |
| `src/cli/hub.rs` | present (#500, merged 2026-12-09 in train PR #609; feature `hub`, which the release builds turn on since #613, PR #630, merged 2026-12-09 in train PR #643) | `save-relay hub publish --app <id> --os <os> --from <dir> [--build-id <id>] [--json]`; the `HubCommand` enum (`parse`, `name`, `guess_name`, `execute`) so #509 can add `find` beside it; envelope `hub-publish` (`PublishData`: `app_id`, `os`, `build`, `files_total`, `bytes_total`, `pruned`, `store` relative to the hub folder, never an absolute path); unknown sub-command says to use `publish` | `hub::publish`, `platform` (`AppDirs`) |
| `src/dropbox.rs` | present | API v2 request builders and answer table, `Dropbox` with rev-checked uploads, range reads (`GameSource`, the file revision as identity); a save over its stream threshold goes up through the upload session in `SYNC_UPLOAD_CHUNK` (8 MiB) requests (`with_streaming` sets both) | `Remote`, `http`, `oauth` |
| `src/dropbox/upload.rs` | present (#349) | the publisher's Dropbox part (#328): `content_hash`, `matching_file`, `upload_large` through an upload session with resume from a cursor and a size and hash check on the commit; also save sync's large-file path (K5) | `dropbox`, `http` |
| `src/gdrive.rs`, `src/gdrive/guard.rs` | present | Drive v3 queries and parsers, oldest-wins path resolution, the claim guard (`LEASE_SECS` 120, `SLOW_SECS` 60, `MAX_HOPS` 3), `GameSource` (Range reads of `drive.file` files, file id and version as identity); a save over its stream threshold goes up as a resumable upload in `UPLOAD_CHUNK` (8 MiB) requests, resuming from Drive's 308 `Range` (`with_streaming` sets both) | `Remote`, `http`, `oauth` |
| `src/gdrive.rs` `upload_large` | present (#384) | the publisher's Drive part (#328): `upload_large` over a resumable session, `DriveUploadCursor` resume from a saved session and offset (including after a restart), a lost session (404/410) restarts, a landed chunk is recovered from Drive's `Range`, and the commit is checked against size, `md5Checksum` and SHA-256 (`DriveUploaded`) | `gdrive`, `http`, `md-5` |
| `src/oauth.rs` | present | PKCE, authorize URL, redirect parsing, `TokenSource` (inside `storing_rotation_in`, a rotated refresh token is written to the credential store before its access token is handed out; a refusal is `token_not_stored`, K8), token-endpoint forms and answers wiped once read, browser / code / device sign-in (Dropbox's desktop loopback tries `53710`, then the fixed backup `28710` when it is busy, #489, from ACNH), `open_browser` | `http`, `clients`; used by `panel` for random bytes and the browser |
| `src/clients.rs` | present | the app registrations; Google secrets come only from build-time environment (Actions secrets); `registered` refuses an empty id or secret | `oauth` |
| `src/fake.rs`, `src/fake/` | present | `FakeDropbox`, `FakeDrive` (with resumable uploads) as `Transport`s; compiled into every build, mobile included | tests |
| `src/transfer.rs` | present | `upload_entry`, `stage_entry`, `commit_staged`, `commit_staged_guarded`, `download_entry_guarded`, and `preflight` / `commit_staged_prepared` (K6: a guarded commit's safety copy into `Safety::root` and the check that no save it moves changed since the scan, before and after the copy and after the move aside, rolled back on a change; a pull does both in one step, a restore runs the checks first so a refusal leaves the server unchanged; #458: kept saves and absent targets checked in the same preflight, no-replace publication (native no-replace move, then a hard link, then on volumes with neither, such as exFAT/FAT32 SD cards or FUSE storage, a check-then-rename with a documented narrow window so a pull still works there), each scanned path set aside once including case twins, missing/unreadable kept and replaced saves rejected, every aside and download rechecked and deletion targets still absent after placement, collision-safe rollback retaining unrestored asides and the safety copy, and K4 link refusals checked before K6 answers after the move aside), cards with entries; refuses symlinks below the saves folder on download. K5: a save is uploaded from a reader (`Remote::put_file`) and downloaded straight into its part file (`Remote::get_to`, bounded by the recorded size), each hashed as it streams | `Remote`, `scan`, `card` |
| `src/creds.rs` | present | `Secret` (prints `***`; wiped on drop with the `zeroize` crate, K8; `FileStore` wipes the logins it read), `CredentialStore`, `MemoryStore`, `KeyringStore` (feature `keyring`), `EnvPasswordStore`; `FileStore` (one private `0600` login file, plus `retain` and whole-file `remove` for "turn off save sync", #493) and `MigratingStore` (a one-time move out of an older store) in `creds/file.rs`, for a host whose builds change code identity (#342); the CLI never picks them; `creds/wipe.rs`: crate-internal helpers that keep secrets out of freed memory (JSON written into one exact buffer, JSON strings unescaped without serde_json's scratch buffer, a lossy text and a line in one allocation, a reader whose outgrown buffers are wiped; K8) | `cli`, `service`, `ffi`, `oauth`, `http` |
| `src/local.rs` | present | `LocalStore`: `Config`, `SessionSettings` (`settings.json`: `ask_off`, `set_ask_off`, `remember_not_now`, #491), `LastSynced`, `GameRecord`, `Session`, pending choices, `DriveClaimEvidence`, `GameFilesSetup` (`game-files.json`, kept by "turn off save sync", #493), `clear_config`, `list_games`, `list_pending`, `set_waiting` / `is_waiting`, `PushWaiting` with `mark_push_waiting` / `push_waiting` / `clear_push_waiting` (#365) and `clear_all_push_waiting` / `clear_all_sessions` / `clear_all_pending` for sync-off, `MarkWaiting` with `mark_mark_waiting` / `mark_waiting` / `clear_mark_waiting` / `clear_all_mark_waiting` (#490), `safety_root` / `safety_copies` / `prune_safety` (`<data>/save-relay/safety/<game>/`, K6), `mirror_pending` / `mark_mirror_pending` / `clear_mirror_pending` (`<data>/save-relay/mirror-pending.json`, a JSON list of game ids, no duplicates, X7) | `platform`, `state`, `manifest` |
| `src/lock.rs` | present | `GameLock`, `acquire` / `acquire_with_wait`, `DEFAULT_WAIT` (10 s): OS file lock (`File::try_lock`) on `<data>/locks/<game>.lock`, returning `Error::Busy` past the wait | `error` |
| `src/threeds/tie.rs` | present (#394) | the 3DS conflict rule, pure: `Winner`, `newest_wins(local, service)` (a tie goes to the service), `resolve_conflict(&SyncData)` (first sync to the service, else newest wins); every 3DS client calls it | `api`, `stamp`, `sync::Resolve` |
| `src/threeds.rs`, `src/threeds/layout.rs` | present (#393) | the 3DS save-set contract, pure: `TitleId` (application titles only; `3ds-<16 hex>` game ids), `ExtdataId` (own ids only, never shared), `ArchiveFile` with save-set and emulator paths, `from_set_path`, `from_emulator_path`, `manifest`, `check_manifest`, `check_set`; in words `docs/3ds-layouts.md` | `manifest`, `scan`, `card`; read by `manifest::validate` and `sync` |
| `src/threeds/pack.rs` | planned (#724) | `pack(cia, out_dir, opts)`: cut a CIA into `title.cia.NNN` pieces under the FAT32 limit and write `install.json`; `save-relay 3ds pack` | `gamefiles` (published after), `3ds/src/install.rs` (reads it) |
| `src/mirror.rs` | planned (#712) | the two-cloud mirror's pure part: `Which`, `Side`, `Verdict`, `compare` | `state`, `stamp`; used by `mirror/*` |
| `src/mirror/copy.rs` | planned (#714) | `copy_entry`: one whole history entry from one cloud to another through `incoming/` and one MOVE | `remote`, `transfer::RECORD`, `layout` |
| `src/mirror/reconcile.rs` | planned (#715) | `reconcile_game`, `MirrorReport`: seed, fast-forward, or settle a divergence (newer wins, the other kept in history on both) | `mirror`, `mirror/copy`, `remote`, `state` |
| `src/mirror/run.rs` | planned (#716) | `push_mirrored`, `pull_mirrored`, `checkpoint_mirrored`, `retry_pending`; `LocalStore::{mirror_pending, mark_mirror_pending, clear_mirror_pending}` | `sync`, `mirror/reconcile`, `local` |
| `src/mirror/tree.rs` | planned (#713) | `verify_tree` (byte for byte) and `copy_tree` (dry run, no deletes, never overwrites, read-back check) | `remote` |
| `src/cli/mirror.rs` | present (#717); #720 adds `verify`, `copy` | `save-relay mirror status` and `mirror sync` (X8); `pull`, `push` and `checkpoint` run through `mirror::run` when `mirror.json` exists, and their `data.mirror` says what the mirror did | `cli`, `mirror`, `service` |
| `src/gamefiles/mirror.rs` | planned (#722) | `MirrorSource`: one `GameSource` over two clouds, per-request fallback, identity `mirror:<total>` | `gamefiles`, `service` |
| `src/sync.rs` | present | the engine: `pull` (keeps `SAFETY_KEEP` (3) safety copies per game and names the new one in `SyncReport::safety_copy`, K6), `push`, `checkpoint` (a push that keeps the mark and the session, #364), `remark` (a delayed write of the mark a checkpoint could not make, #490), `status`, `history`, `restore` (keeps a safety copy and refuses while the game writes, K6/#459), `repair`, `where_open`, `picture`; `carry_left_out`; `check_strict_scope` (with `threeds::layout::check_set` for a 3DS game, remote and local). Per-game lock via `lock` | everything above |
| `src/session.rs` | present (#491) | the before-Play session controller (ported from ACNH-Universal): `Prompt`, `Action`, `decide` (maps `SyncReport`/`api::Action` and errors including `busy` as error with Retry, never offline), `SignInForm`, `SignInAnswer`, `Blocked`, `BlockedAnswer`, `HeldAnswer`, `Conflict`, `Connector`, `TransportConnector`, `Controller::before_play` (reads `status`'s `push_waiting`, pulls, handles conflict/held/offline/reauth/errors/panics, first-start "Not now", and Turn off save sync via `turn_off_sync`), `ready_without_prompt`, `sign_in_again_message` | `sync`, `api`, `local`, `service`, `creds`, `error` |
| `src/api.rs` | present | the envelope, the typed `data` shapes, exit codes. Global `status` and `sign-out` data are built in `cli.rs`, not here | `cli`, `ffi`, `panel` |
| `src/pending.rs` | present | `PendingChoice`, `answer`, `wait_for_answer` (120 s) | `local`, `wrap` |
| `src/steam.rs` | present | Steam root per OS, libraries, app names, Proton prefix, users, screenshots, `game_id` | `steam::vdf`, `platform` |
| `src/steam/vdf.rs` | present | pure KeyValues: `parse`, `to_text`, `set_path`, `replace_string` (byte-preserving, #293); public, builds without default features | `steam`, `steam::launch` |
| `src/steam/launch.rs` | present | `install-wrap`: launch-option text, `localconfig.vdf` edit with dated backup, `uninstall` (#383: every wrapped option restored, own backups pruned to the newest 3 per user), `steam_running` (a debug build honours `SAVE_RELAY_TEST_STEAM_RUNNING`, #329) | `steam::vdf` |
| `src/steam/cloud.rs` | present | Steam store answer parser and week-long cache (100 requests per run) | `http` |
| `src/ludusavi.rs` | present | the ludusavi data: parse, index, weekly refresh, pure `translate` | `http`, `steam`, `manifest` |
| `src/wrap.rs` | present | `play`: pull, child, push; signals and console events; pending choices | `sync`, `pending`, `ludusavi` |
| `src/panel.rs` | present | loopback server, token, embedded front end (feature `panel-dist`), `API_COMMANDS` (10: status, history, restore, pull, answer, where, setup, steam-games, install-wrap, launch-option); `setup` with `finish` takes a Dropbox code as one line of standard input, never an argument (#440), and `decky/main.py` mirrors that | `cli`, `oauth` |
| `src/cli.rs`, `src/main.rs` | present | `parse` (no clap), `Command` (including `GlobalStatus`, `SignOut`, `SyncOff`), `usage`, `run`, `run_with`, `run_with_net`; `sync-off` keeps a game-files sign-in and `sign-out` ends both (#493); `GameArg::load` accepts `<id>-slot-<n>` manifests; `refuse_terminal_password` (#311) | everything |
| `src/ffi.rs`, `include/save_relay.h` | present (feature `ffi`; `staticlib` and `cdylib`) | the C interface, § C interface; game-file calls fall back to the game-files record after sync-off (#493) | `cli`, `service`, `oauth`, `game_files`, `gamefiles` |
| `src/game_files.rs` | present | the two #324 C functions as deprecated compatibility wrappers: `GameFilesManifest`, `download_game_files`, `status_game_files`, over `gamefiles::engine` with `Layout::Inline`; checkpoints in `<dest_dir>/.save-relay-game-files/`; removed after 1.0 | `gamefiles` |
| `src/gamefiles/engine/update.rs` | present (#353, #462) | the recoverable update over an earlier install, and the offline `engine::installed` check over its record (#487): a per-file swap under a durable journal (`update.json`, the replaced files in `state/old/`), the ownership record `installed.json`, case-aware renames on case-insensitive volumes (a runtime volume probe that writes nothing). Every run recovers an interrupted update first, under the state lock, then reads the manifest once and applies the build and ABI refusal (#486) before any download; a refused run writes no journal and touches nothing in `state/old/` | `tests/gamefiles_update.rs`, `tests/cli_game_files.rs` (`an_interrupted_update_is_recovered_before_a_wrong_abi_is_refused`), `tests/gamefiles_fs_safety.rs` |
| `src/gamefiles/engine/external.rs` | present (#483, PR #571) | files another transport fetched: `External` (`begin`, `part`, `verify`, `publish`) and `PartInfo`, over the engine's state lock, `session.json` writer, parts folder, SHA-256 verify, per-file no-overwrite publication, `installed.json` and update journal/commit step. A caller writes each part itself under `state_dir/parts`; the engine reports the part path and its length for resume, verifies size and SHA-256 (a wrong part is removed and `integrity_failed`), then publishes as a `run` (adopts unchanged files, a player's file is `destination_conflict`). Dropping the value keeps the parts and session for the next `begin` or `run`. Rust only; the C, Swift and iOS parts are #370 | `tests/gamefiles_external.rs`, `src/gamefiles/engine.rs` |
| `src/gamefiles/{mod,engine,manifest,fsx}.rs` | present | the provider-neutral engine: `GameSource` (`read_bounded`, `fetch`, `fetch_matching`, `content_host`, `api_reachable`), `Layout` (Standard, Flat, Legacy, Inline; `Layout::legacy_universal` and `HostOs` (Android, Ios, Linux, Macos, Windows, Threeds)), `remote_manifest_path` and `remote_file_path` (the `<os>` layout), `flat_manifest_path` and `flat_file_path`, `Plan`, `Progress`, `Report`, `saves_folders`; `manifest` (`src/gamefiles/manifest.rs`: strict v1 parser and writer are present — `Manifest::scan`, `scan_with_digests`, `write_to`, `to_json`, `exec` by magic bytes, `build_id`, `nx_game_abi`, path rules, atomic write); `engine` (plan, run with `.part` files and checkpoints, `installed` (#487), the free-space check, cancel, cleanup; `Options::os`, `Options::free_space`; `HostWatch` counts consecutive content-host failures for `download_host_blocked`, #420); `fsx` (handle-relative no-follow file operations, no-replace publication, free bytes of a volume) | `service`, `dropbox`, `webdav`, `gdrive`, `caseless`, `unicode-normalization`, `rustix` (Unix) |
| `src/gamefiles/publish.rs` | present (#328, #386, #580) | the owner-side publisher `publish(remote, folder, manifest, layout, os, progress)`: puts each payload of a scanned, validated `Manifest` through `Remote::put_file` in path order, skipping a file whose size and SHA-256 match the `.publishing.json` resume record for this manifest digest or a published `manifest.json` of the same digest, then writes `manifest.json` last and removes the record; writes the standard `<os>` layout or an allowlisted legacy root; validates the layout first and fails if a file changed size or bytes while it uploaded (#580) | `gamefiles`, `remote` |
| `src/gamefiles/readonly.rs` | present (#497 step 1) | `lock_file`, `unlock_file`, `lock_files`, `unlock_tree`, `remove_tree_writable`: read-only for installed game files, links refused; nothing calls it yet | none |
| `src/gamefiles/swap.rs` | present (#508 step 1) | `is_sync_clutter`, `remove_tree_retrying` (and `_with` a remover closure), `swap_into_place`: the retrying removal and the `<os>.new` to `<os>` swap for publishing into a synced folder; nothing calls it yet | none |
| `src/cli/game_files.rs` | present | `save-relay game-files plan <app-id> --dest <dir> --state <dir> [--legacy-root <root>]`, `download` (adds `--chunk`, `--retries`), `installed <app-id> --dest <dir> --state <dir>` (offline, #487), `cleanup --state <dir>`, `manifest <app-id> --folder <dir> [--build-id <label>] [--abi <label>] [--legacy-root <root>]` and `publish <app-id> <os> --folder <dir> [--build-id <label>] [--abi <label>] [--legacy-root <root>]`; envelopes `game-files-plan`, `game-files-download`, `game-files-installed`, `game-files-cleanup`, `game-files-manifest` and `game-files-publish` (`PublishData`) with `error.class`; `EXIT_CANCELLED` (7); `storage_full` is exit 1; refuses a `--dest` or `--state` that holds or sits in a saves folder this machine syncs | `gamefiles`, `service`, `local` |
| `src/lib.rs` | present | the module list | |
| `bindings/android/` | present | `SaveRelay.kt`, `SaveRelayLibrary.kt` (`useLibrary` override, default `save_relay`, tested on JVM by `bindings/android/src/test/kotlin/org/saverelay/SaveRelayLibraryTest.kt`), `SaveRelayHost.kt`, `save_relay_jni.c`, `LoopbackSignIn.kt` (the loopback browser sign-in with the foreground wait of `docs/android.md`, #346; no Android SDK class), and `HttpUrlConnectionHost.kt` (a ready `SaveRelayHost`: `HttpURLConnection` transport and `FileCredentialStore`, #347; no Android SDK class): init, pull, pullAnyway, push, checkpoint, pushBounded, remark, status, history, restore, whereOpen, signOut, syncOff, accountStatus, setup, signInStart, signInFinish, close, plus static `useLibrary`, interfaceVersion and `INTERFACE_VERSION` (1), gameFilesVersion, gameFilesPlan, gameFilesDownload, gameFilesInstalled, gameFilesPlanLegacy, gameFilesDownloadLegacy, the four `gameFiles...Expecting` calls, gameFilesProgress, gameFilesCancel, gameFilesCleanup, gameFilesStatus, downloadGameFiles (the #324 wrapper) and `GAME_FILES_VERSION` (3). `SaveRelayLibraryTest`, `GameFilesWorkerTest`, `GameFilesNetworkTest` and `CleartextTestHostTest` run on the JVM in CI; the Android wrapper itself is compiled in CI, never run | `include/save_relay.h` |
| `bindings/android/src/main/kotlin/org/saverelay/GameFilesWorker.kt` | present (#503) | `GameFilesWorker`, its `GameFilesWorkerHost` (notification title, text, icon, tap screen, pause message, `sink()`), `GameFilesProgressSink`, `GameFilesEngine` with `SaveRelayGameFilesEngine` over `gameFilesDownload`/`gameFilesProgress`/`gameFilesCancel`, and `Clock`: one download per process, start/stop/restart in place, the 60 s stuck rule, and a generation check so a stale run neither reports to nor ends a newer one; a restart cancels, waits for the old call to return, then relaunches, so it never gets `busy`. No Android class, no user-facing wording | `SaveRelay` game-file calls; `docs/android.md` |
| `bindings/android/src/test/kotlin/org/saverelay/GameFilesWorkerTest.kt` | present (#503) | `fun main()` JVM test with a fake engine and clock: start, stop, a stuck restart that leaves one run, the generation check, and a restart during a slow cancel that leaves one download and never answers `busy` | `GameFilesWorker.kt`; CI `bindings` |
| `bindings/android/src/main/kotlin/org/saverelay/GameFilesNetwork.kt` | present (#513) | pure Kotlin, no Android class: the `NetworkState`/`NetworkWait` interfaces, `GameFilesNetwork` with ACNH's unmetered rule (active internet, VPN-aware Wi-Fi or Ethernet), `GameFilesNetworkRun` (a metered change cancels then relaunches after the unmetered wait) and `GameFilesNetworkEngine` (waits before every download call and answers `cancel` in the wait) | `GameFilesWorker.kt`; `docs/android.md` |
| `bindings/android/src/main/kotlin/org/saverelay/GameFilesDownloadJob.kt` | present (#513) | Android 14+ reference shell: `GameFilesDownload` (`install(context, engine, host)`, the one `GameFilesWorker`, `start` picking job or service), the `ConnectivityManager` `NetworkState` adapter, the host-string notification builder, and `GameFilesDownloadJob` (user-initiated, unmetered, persisted, `onStopJob` cancel/reschedule, `STOP_REASON_TIMEOUT` pause message). No wording of its own | `GameFilesNetwork.kt`, `GameFilesWorker.kt`, `GameFilesDownloadService.kt`; `docs/android.md` |
| `bindings/android/src/main/kotlin/org/saverelay/GameFilesDownloadService.kt` | present (#513) | Android 13 and earlier reference shell: a `dataSync` foreground `Service` with a partial wake lock, the host's progress notification, a `NetworkCallback` driving `GameFilesNetworkRun`, and one `endService` that releases the wake lock, unregisters the callback and stops the foreground service exactly once | `GameFilesNetwork.kt`, `GameFilesWorker.kt`, `GameFilesDownloadJob.kt` |
| `bindings/android/src/test/kotlin/org/saverelay/GameFilesNetworkTest.kt` | present (#513) | `fun main()` JVM test with a fake network state and latch wait: the unmetered VPN-aware rule, a start that waits for unmetered, and the pre-14 path cancelling on a metered network and relaunching after the unmetered wait without sleeps | `GameFilesNetwork.kt`; CI `bindings` |
| `bindings/ios/` | present | `SaveRelay.swift`, `module.modulemap`: init, pull, pullAnyway, push, checkpoint, pushBounded, remark, status, history, restore, whereOpen, signOut, syncOff, accountStatus, setup, signInStart, signInFinish; `SaveRelayKeychain`, a ready-made `SaveRelayCredentials` on the Keychain (after first unlock, this device only; #343); `deinit` instead of close, plus static `SaveRelay.interfaceVersion()` and `SaveRelay.expectedInterfaceVersion` (1), nativeGameFilesVersion, gameFilesPlan, gameFilesDownload, gameFilesInstalled, gameFilesPlanLegacy, gameFilesDownloadLegacy, the four `gameFiles...Expecting` calls, gameFilesProgress, gameFilesCancel, gameFilesCleanup, gameFilesStatus, downloadGameFiles (the #324 wrapper) and `SaveRelay.gameFilesVersion` (3). Compiled and type-checked in CI, never run | `include/save_relay.h` |
| `bindings/ios/example/` | present | `RelayCheck.swift` and README: the device-only harness for #289 (Nextcloud); type-checked in CI, never run | `bindings/ios/` |
| `bindings/android/example/` | present | `AndroidManifest.xml`, `CheckActivity.kt`, `CleartextTestHost.kt`, `build.sh`: the debug-only Android harness for device checks over adb (#484): the checks `interfaceVersion`, `status`, `where`, `syncOff`, `setup`, `pull`, `push` and `list`, built Gradle-free from the Kotlin binding and the `.aar`; `CleartextTestHost.kt` is an http-only socket client for a throwaway local Nextcloud (#594, merged 2026-12-09 in train PR #609), never in the library or its manifest, with a JVM test `src/test/kotlin/org/saverelay/example/CleartextTestHostTest.kt`; CI `bindings` builds the APK; run once on the Galaxy Tab S12+ by an agent on 2026-12-09 (#484) | `bindings/android/`, `scripts/android-aar.sh` |
| `panel/` | present | React 18, Vite, vitest: `src/api.ts` (envelope types), `src/bridge.ts`, `src/App.tsx`, views, `src/theme.ts`, `tokens.css`, `app.css`, fixtures read by `tests/api_contract.rs`. No slot handling | `src/panel.rs`, `decky/` |
| `decky/` | present | `plugin.json`, `main.py` (runs `save-relay --json` for the commands and flags `src/panel.rs` `fields_of` allows, and nothing else; stall and ceiling timeouts), `src/` including `launch-options.ts` (the Steam client launch-option calls), `test_main.py` | `panel/` |
| `scripts/macos-sign.sh` | present | sign and notarize; leaves the binary unsigned with a warning when no certificate is set (a final tag then fails at `release-mac-check.sh`) | `release.yml` |
| `scripts/release-*.sh` | present (#374) | release gates: `release-version-check.sh` (tag equals the three version files), `release-github-check.sh` (commit on `main`, green `check`, `release` environment tag-only; `gh api`), `release-mac-check.sh` (thin arm64 Mach-O; a final version needs Developer ID, hardened runtime, timestamp), `release-assets-check.sh` (every asset there, the Android `.aar` included, with LICENSE and NOTICE; the Mac zip), `release-secret-guard.sh`, `release-notes.sh`; tests in `scripts/test-release-gates.sh` | `release.yml`, `check.yml` |
| `scripts/android-aar.sh` | present | `build`: the Android `.aar` (libsave_relay.so for arm64-v8a, minSdk 29, Kotlin classes.jar, LICENSE, NOTICE, sources); `check`: its entries, the .so's architecture and JNI exports, a caller compiled against it (#375). Runs locally with the NDK, an SDK platform and kotlinc | `release.yml` |
| `scripts/no_game_data.rs` | present (#394) | the no-game-data check: one std-only file, built with `rustc` by CI's `no-game-data` job; fails on console key and dump names, 3DS and Switch extensions and magic bytes, oversized binaries and title ids outside the invented range (one file allowlisted, `3ds/src/skip.rs`) (`docs/3ds-testing.md`) | `check.yml`; included by `tests/no_game_data.rs` |
| `scripts/check-hub-tests.sh` | present (#613) | lists `tests/hub_*.rs` and `tests/cli_hub*.rs` and fails, naming the file, when its `--test <name>` is not in `check.yml`; `CHECK_YML` and `TESTS_DIR` override the workflow and folder for its test | `check.yml`, `scripts/test-release-gates.sh` |
| `examples/slot-contract-v1.0.0-rc.2.json` | present | the slot contract a launcher codes against (#301) | `tests/cli_run.rs` |
| `.github/workflows/check.yml` | present | § Tests and CI | |
| `.github/workflows/release.yml` | present | on a `v*` tag (also as a dry run on every pull request, every push to `main`, and by hand): Linux musl, Windows and macOS arm64 binaries with `panel-dist,hub`, Decky zip, panel zip, iOS arm64 library zip, Android arm64 `.aar` (with `hub`), `SHA256SUMS`; the Mac binary is packed as `save-relay-<version>-aarch64-apple-darwin.zip`. No Mac library. Gates (#374): secrets only on a tag push, in the `release` environment (the owner creates it, tag-only), read by `build`, `ios` and `android`, each after the gates; a `gates` job (version equality, on `main` with a green check); the Mac signature check; a `verify` job runs each desktop asset; the asset check and release notes in `publish`. `workflow_dispatch` takes `dry_tag` to run the tag gates with no secret and no release. Every job has a timeout; the toolchain is the one `check.yml` pins; a newer push cancels only a pull request's own dry run | `scripts/macos-sign.sh`, `scripts/release-*.sh`, `scripts/android-aar.sh` |
| `docs/manifest.md` | present | the manifest format for port maintainers, format 2 included | |
| `docs/wrap.md` | present | wrap, which, install-wrap, Proton, Steam Cloud guidance | |
| `docs/panel.md` | present | the panel in Game Mode and the browser; the Add games flow | |
| `docs/services.md` | present | choosing and setting up a service; launcher `status` and `sign-out`; its game-file section is stale | |
| `docs/assets.md` | present | the game-file installer contract (#305). Its status line says the Dropbox, Nextcloud and Drive sources are implemented for the C interface and tested over fakes and local servers; there is no real Dropbox or Drive check, and handle-based sessions are not built. It holds the one wording of pause (pause is cancel), the `<os>` layout, the legacy root and the free-space check of #371, locked by `tests/installer_contract_doc.rs` | |
| `docs/android.md` | present | Android sign-in rules, `pushBounded` and `push_waiting` (#365); when a phone pulls and pushes (Q11), its folders and the background download (#348); its "verified on Android 15" line has no recorded run | |
| `docs/mac.md` | present | a Mac port linking save-relay: pinned commit and features, folders, code identity and the keychain, one store for every program, the exit push on the close button (#355); no device run recorded | |
| `docs/3ds.md` | present | 3DS bridge design (the fallback, superseded for the main route by ADR 0005; nothing of the bridge is implemented, #300, #319) and "Signing in on the console" for the direct Dropbox PKCE core (#619) | |
| `docs/3ds-layouts.md` | present (#393) | the 3DS save-set contract: game id, `savedata/` and `extdata/<id>/`, metadata never in the set, first sync, manifest; one layout table per emulator and the console, each row verified, from source or unverified | `src/threeds/layout.rs` |
| `docs/3ds-testing.md` | present (#394) | the 3DS test plan: the order, the fixture generator, the automated host cases, what needs a console and Azahar (owner steps for #399 and Azahar-Universal #9), the no-game-data check and its allowlists | `tests/threeds_fixtures.rs`, `scripts/no_game_data.rs` |
| `docs/ios.md` | present | the iOS integration guide: linking `libsave_relay.a`, the Swift wrapper, the Keychain store; iOS is after 1.0 and no device run is recorded; checked by `tests/docs_dev.rs` | |
| `GLOSSARY.md`, `SECURITY.md` | present | the terms (app id, game id, slot, save manager) and the security policy and threat model; `GLOSSARY.md` is checked by `tests/docs_dev.rs` | |
| `3ds/` | present (#405, #406, #619) | `save-relay-3ds`, its own crate and workspace: the console app's platform layer (#341): `http::CurlTransport` (save-relay's `Transport` over libcurl and mbedTLS, checks always on), `signin` (`3ds/src/signin.rs`: host-testable Dropbox no-redirect PKCE sign-in core built on `save_relay::oauth`, pure `qr_payload`/`short_link` helpers, and atomic SD-card `TokenStore`; #619), `ctr_fs::SaveArchive` (console only: list, read, write, delete, commit), `skip`; platform pieces adapted from Cloudpoint (MIT, `NOTICE`); a pinned `ctru-sys` copy under `patches/` (Zlib) redirects the floating-branch requests of `ctru-rs`'s dependencies; host tests; built for the console by CI's `threeds-console` job as an artifact only, never run on a real console (`3ds/README.md`) | depends on this crate with `--no-default-features` (`http`, `error`, `oauth`, `clients`, `creds`, `fake` in tests); planned for the two-cloud work: `src/drive_signin.rs` (#727), `src/install.rs` (#728), `src/ctr_am.rs` (#729, console only) |
| `docs/PRIVACY.md` | present | the OAuth apps' privacy policy; does not yet cover mobile or game files | |
| `docs/adr/0001`-`0011` | present | current-is-a-history-entry; storage backends; mark, wrap, cards, panel; Steam games without Steam Cloud; 3DS straight to Dropbox; the Azahar fork; the compatibility rule and the C interface version; the game-file installer; slot-suffixed ids; strict manifest scope; the launcher contract; index in `docs/adr/README.md` | `tests/docs_dev.rs` |
| `docs/audit-2026-11-11.md`, `docs/design/` | present | the audit behind B1-B6 and F79-F87; design-pass material | |

## C interface

`include/save_relay.h`, implemented in `src/ffi.rs`. Every function that returns `char *` returns one envelope line (§ Envelope) to free with `save_relay_free`. `save_relay_interface_version()` (1, no envelope, works before `save_relay_init`) is the one version for the whole header; the game-file part keeps its own `save_relay_game_files_version` (3 since #502: the offline installed check; 2 since #371: the `<os>` layout, the `_legacy` calls, `storage_full`; 1 shipped in rc.3). There is no struct-size field (`docs/adr/0007-compatibility-rule.md`). The interface version is not released yet.

| Function | Envelope `command` | Status |
|---|---|---|
| `save_relay_interface_version()` (returns 1, no envelope) | none | implemented, tested (`tests/ffi_interface_version.rs`, `tests/ffi_header.rs`), not released; #377 |
| `save_relay_init(const SaveRelayHost *)` | `init` | implemented, tested (`tests/ffi.rs`), released rc.2 |
| `save_relay_pull(manifest_json, saves_dir, resolve)` | `pull` | same |
| `save_relay_push(manifest_json, saves_dir, resolve)` | `push` | same |
| `save_relay_checkpoint(manifest_json, saves_dir, resolve)` | `push` | `push --checkpoint`; implemented, tested (`tests/ffi.rs`), not released (#364) |
| `save_relay_remark(game)` | `remark` | `remark <game>`; a delayed write of the open-elsewhere mark a checkpoint could not write back, `data.outcome` `nothing_to_do`·`kept`·`elsewhere`·`moved_on`; implemented, tested (`tests/ffi.rs`), not released (#504) |
| `save_relay_push_bounded(manifest_json, saves_dir, resolve, timeout_ms)` | `push` on a worker, waited for at most `timeout_ms`; `data.state` is `done` (with `SyncReport`), `late` or `taken` | not released (#365) |
| `save_relay_status(manifest_json, saves_dir)` | `status` | same |
| `save_relay_setup(server, user, password, device, root)` | `setup` | same |
| `save_relay_pull_anyway(manifest_json, saves_dir, resolve)` | `pull` | `pull --anyway`; implemented, tested (`tests/ffi.rs`), not released (#373) |
| `save_relay_history(game)` | `history` | same |
| `save_relay_restore(manifest_json, saves_dir, entry)` | `restore` | same |
| `save_relay_where_open()` | `where` | same (`where` is a Swift keyword, hence the name) |
| `save_relay_sign_out()` | `sign-out` | same; credentials go through `cred_delete` |
| `save_relay_sync_off()` | `sync-off` | same; keeps a game-files setup record and account, so game-file installs keep working through `cred_get`; saves and remembered games stay |
| `save_relay_account_status()` | `status` | global `status` (no game); same |
| `save_relay_sign_in_start(service, redirect_uri, device, root)` | `setup` | same; Android foreground retry (#306) not released |
| `save_relay_sign_in_finish(redirect_url)` | `setup` | same |
| `save_relay_http_respond(sink, status, headers, body, body_len)` | returns `int` | same |
| `save_relay_free(pointer)` | - | same |
| `save_relay_download_game_files(manifest_json, dest_dir)` | `game-files` | deprecated compatibility wrapper over the new engine (the #324 signature is kept); implemented, tested (`tests/gamefiles_layouts.rs`), not released |
| `save_relay_game_files_status(manifest_json, dest_dir)` | `game-files-status` | same; Kotlin and Swift wrap both (`downloadGameFiles`, `gameFilesStatus`) |
| `save_relay_game_files_plan`, `_download`, `_installed`, `_progress`, `_cancel`, `_cleanup`, and `save_relay_game_files_version()` (returns 3, no envelope) | `game-files-plan`, `game-files-download`, `game-files-installed`, `game-files-progress`, `game-files-cancel`, `game-files-cleanup` | implemented, tested (`tests/ffi_game_files.rs`, `tests/ffi_header.rs`); version 1 released in rc.3, versions 2 (#371) and 3 (#502) not released; arguments `app_id`, `dest_dir`, `state_dir`; `_installed` is offline and reads only the two folders; a versioned contract (within one version no signature, command or error code in the header changes; versions 2 and 3 only add). The two #324 functions stay as deprecated wrappers, removed after 1.0 (owner ruling 2026-11-25) |
| `save_relay_game_files_plan_legacy`, `save_relay_game_files_download_legacy` (#371) | `game-files-plan`, `game-files-download` | implemented, tested (`tests/ffi_game_files.rs`), not released; arguments `app_id`, `dest_dir`, `state_dir`, `legacy_root` (the host's legacy folder, `acnh-universal-game/android`, read in place; never from a manifest); Kotlin and Swift `gameFilesPlanLegacy`, `gameFilesDownloadLegacy`. |
| `save_relay_game_files_plan_expecting`, `save_relay_game_files_download_expecting`, `save_relay_game_files_plan_legacy_expecting`, `save_relay_game_files_download_legacy_expecting` (#501) | `game-files-plan`, `game-files-download` | implemented, tested (`tests/ffi_game_files_expecting.rs`, `tests/ffi_header.rs`), not released; the plain call's arguments plus `expect_build_ids` (a JSON array) and `expect_abi`; a manifest for another build or ABI is `incompatible_game_files` before any payload byte (#486); new functions, so the game-files version stays 3; Kotlin and Swift `gameFilesPlanExpecting`, `gameFilesDownloadExpecting`, `gameFilesPlanLegacyExpecting`, `gameFilesDownloadLegacyExpecting` |

`SaveRelayHost`: `user_data`; folders `home`, `data`, `config`, `documents`; `cred_get`, `cred_set`, `cred_delete` (`cred_set` is also called mid-call when Google Drive or Dropbox rotates the refresh token, and a failure there is error code `token_not_stored`; the secret buffers on the library's side are wiped after each callback, K8); one `http` callback that receives a `SaveRelayHttpRequest` (method, url, headers, body, `max_response_bytes`) and answers through `save_relay_http_respond`.

What the C interface does not reach today: `answer`, `repair`, `picture` and the Steam and `wrap` commands of the desktop. Each #373 call answers byte for byte what the CLI answers with `--json` for the same state (`tests/ffi.rs`, `each_new_call_answers_the_clis_json_envelope`). A slot is chosen by passing a manifest whose id is `<id>-slot-<n>` (#313; implemented, tested by `slot_suffixed_manifests_keep_ffi_slots_separate`, not released). `setup` data reports `credential_store: "host-app"`. Header drift is guarded for every exported signature (`tests/ffi_header.rs`, `every_exported_signature_matches_the_header`: return type, name, argument types and names) and for both `repr(C)` structs (`every_repr_c_struct_matches_its_header_typedef_field_for_field`: field order, names, types and callback signatures; plus `repr_c_struct_sizes_and_offsets_match_the_header_layout` under `--features ffi`: size, alignment and field offsets). Wrapper drift is guarded by `tests/ffi_bindings.rs`: every function has a JNI native that calls it, a Kotlin external and method that calls it, and a Swift method that calls it; the Swift, Kotlin and JNI `SaveRelayHost` initializers, the fields each shim reads from `SaveRelayHttpRequest`, and the Kotlin `SaveRelayHost` callbacks match the header. These run on every OS and in CI `bindings`; wrapper parameter types are left to the compilers in `bindings`.

## API shape

The contract launchers code against (`src/api.rs`). Add fields freely; never rename or remove one, and never change an error code.

### Invocation

```text
save-relay pull    <game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>] [--resolve keep-server|keep-local] [--anyway]
save-relay push    <game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>] [--resolve keep-server|keep-local] [--checkpoint]
save-relay status  [<game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>]]
save-relay remark  <game> [--slot <n>]
save-relay sign-out
save-relay sync-off
save-relay history <game> [--slot <n>]
save-relay repair  <game> [--slot <n>] [--yes]
save-relay restore <game> <entry> [--manifest <file>] [--saves-dir <dir>] [--slot <n>]
save-relay wrap    [--game <id>] [--manifest <file>] [--saves-dir <dir>] [--slot <n>] -- <command>...
save-relay which   <appid>
save-relay steam-games [--no-steam-cloud] [--refresh]
save-relay install-wrap (<appid>... | --all-known) [--remove] [--dry-run]
save-relay install-wrap --no-steam-cloud [--dry-run]
save-relay uninstall [--forget] [--yes] [--dry-run]
save-relay game-files plan|download|installed|cleanup|manifest|publish <app-id> ...  (§ Modules, `src/cli/game_files.rs`)
save-relay hub publish --app <id> --os <os> --from <dir> [--build-id <id>]  (feature `hub`, off in release builds)
save-relay launch-option <appid> [--remove] [--current=<text>]
save-relay answer  <game> keep-server|keep-local|play-anyway|wait [--slot <n>]
save-relay where
save-relay picture <game> <entry> --out <file> [--slot <n>]
save-relay panel   [--port <n>] [--no-open]
save-relay mirror  status
save-relay mirror  sync [<game>]
save-relay setup   [nextcloud] (--server|--url) <url> --user <name> [--password-stdin] [--device <name>] [--root <folder>]
save-relay setup   (gdrive|dropbox | --service gdrive|dropbox) [--no-browser | --finish] [--device <name>] [--root <folder>]
save-relay help | --help | -h
save-relay version | --version | -V
```

Every command takes `--json`. `<game>` is the manifest id; `--slot <n>` (1-10) scopes a command to `<game>-slot-<n>`; `wrap --slot` requires `--game`. `status` with no game, `sign-out` and `sync-off` are implemented and tested (`tests/cli_services.rs`, `tests/sync_off.rs`) but not released. `sync-off` turns save sync off but keeps a game-files sign-in so installs still work; `sign-out` ends both. The Nextcloud password is the first line of standard input; `--password` is refused, and so is a password typed at a terminal (#311). A positional service with `--json` returns a sign-in challenge. `wrap` prints nothing of its own and exits with the game's exit code.

### Envelope

Exactly one line on stdout with `--json`, and the return value of every C function:

```json
{"ok":true,"command":"pull","data":{ ... }}
{"ok":false,"command":"pull","error":{"code":"auth_failed","message":"the server refused the user name or app password"}}
```

`error` also carries `class` (`Error::class` in `src/error.rs`): `retryable`, `not_yet_uploaded`, `reauth_needed` or `fatal`; the game-file commands (C interface and `game-files` CLI) set it, and a host that retries keys on the class, not the code.

### `data` per command

| Command | Shape | Fields |
|---|---|---|
| `pull`, `push` | `SyncReport` | `game`, `action`, `revision`, `server`, `local` (`Side`: device, time, revision), `backup`, `counts` (uploaded, downloaded, deleted), `message`, `held`, `server_card`, `local_card`, `safety_copy` (K6: the folder of the replaced local files), `mirror` (X8: only when a second cloud is set up; `served_by` (primary · secondary), `verdict` (empty · in_sync · seed · fast_forward · diverged) and `pending`) |
| `status <game>` | `StatusData` | `game`, `service`, `reachable`, `would`, `server`, `local`, `last_synced_revision`, `local_changed`, `message`, `held`, `pending`, `push_waiting` (#365), `mark_waiting` (#490), `mirror` (X3: `null`, or the second cloud's `service`, `user`, `signed_in`) |
| `remark` | `RemarkData` | `outcome` (#504) |
| `status` (no game) | built in `cli.rs` | `configured`, `service`, `account`, `mirror` (X3: `null`, or the second cloud's `service`, `user`, `signed_in`); no network |
| `mirror status` | built in `cli/mirror.rs` | `primary`, `secondary` (service keys), `games[]` (game, verdict), `pending[]` (the game ids whose second cloud is behind); a read-only look at both clouds (X8) |
| `mirror sync [<game>]` | built in `cli/mirror.rs` | `synced[]` (the game ids whose reconcile ran and left the clouds level), `pending[]` (the ids still behind); with no game, every game this machine knows (X8) |
| `sign-out` | built in `cli.rs` | `{}` |
| `sync-off` | built in `cli.rs` | `{}` |
| `history` | `HistoryData` | `game`, `current`, `entries[]` (entry, device, time, current, card) |
| `repair` | `RepairData` | `game`, `revision`, `markers[]` (revision, entry, status, set_aside), `claim_recovery`, `message`; previews unless `--yes` |
| `restore` | `RestoreData` | `game`, `entry`, `revision`, `new_entry`, `backup`, `counts`, `message`, `safety_copy` (K6: the folder of the replaced local files) |
| `setup` | `SetupData` | `service`, `server`, `user`, `device`, `root`, `credential_store` (`secret-service`, `windows-credential-manager`, `macos-keychain`, `host-app`); never a password or token |
| `setup --no-browser`, positional service | `SignInPrompt` | `service`, `url`, `code`, `expires_at`, `message` |
| `where` | `WhereData` | `games[]` (game, held, server, safety_copies: this machine's safety copies of replaced saves, newest first, K6) |
| `which` | `WhichData` | `app_id`, `game`, `name`, `saves_dir`, `include`, `source`, `message` |
| `steam-games` | `SteamGamesData` | `games[]` (app_id, name, steam_cloud, saves, wrapped), `unknown` |
| `install-wrap` | `InstallWrapData` | `dry_run`, `changed[]` (app_id, user_id, before, after), `skipped[]` (app_id, name, reason), `backups`, `message` |
| `uninstall` | `UninstallData` | `dry_run`, `steam_found`, `changed[]` (as `install-wrap`), `skipped[]`, `backups_written`, `backups_deleted`, `backups_kept`, `forgot`, `removed[]`, `kept[]`, `decky`, `message` |
| `launch-option` | `LaunchOptionData` | `app_id`, `before`, `after` |
| `answer` | `AnswerData` | `game`, `kind`, `answer`, `message` |
| `picture` | `PictureData` | `path`, `bytes` |
| `panel` | `PanelData` | `url`, `port` |
| `game-files` (C only; the #324 wrapper) | `GameFilesReport` | `game_id`, `total_files`, `downloaded_files`, `skipped_files`, `bytes_downloaded`, `total_bytes`, `complete` |
| `game-files-status` (C only; the #324 wrapper) | `GameFilesStatus` | `game_id`, `total_files`, `completed_files`, `partial_files`, `bytes_on_disk`, `total_bytes`, `complete` |
| `game-files-plan` (C and CLI) | `Plan` | `app_id`, `remote_root` (the folder read: `game-files/<app>/<os>`, the flat `game-files/<app>` or the legacy root), `bytes_free` (the device's, or `null`), `files_total`, `bytes_total`, `files_present`, `bytes_present`, `files_partial`, `bytes_partial`, `files_missing`, `bytes_to_fetch`, `conflicts`, `conflict_count` |
| `game-files-installed` (C and CLI) | `engine::Installed` | `app_id`, `ready`, `busy`, `missing` (the first recorded file missing or the wrong size, when one is), `hint` (when there is one; a missing record points at one complete run to adopt the files) |
| `game-files-progress` (C only) | `Progress` | `app_id`, `state` (`ready`, `running`, `cancelled`, `complete`, `error`), `files_done`, `files_total`, `bytes_done`, `bytes_total`, `current` |
| `game-files-manifest` (CLI) | `ManifestData` | `app_id`, `path`, `files_total`, `bytes_total`, `digest`, `build_id`, `nx_game_abi` |

`action`: `held` · `noop` · `adopted` · `pulled` · `pushed` · `offline` (pull, unreachable: start the game) · `deferred` (push, unreachable) · `conflict`. A `Card`: `format`, `device`, `time`, `playtime_secs`, `place`, `picture`. `Held`: `device`, `since`. `PendingChoice`: `format`, `game`, `kind`, `server`, `local`, `server_card`, `local_card`, `held`, `time`, `answer`. Field names are locked by `tests/api.rs`, `tests/api_contract.rs` and `tests/cli_run.rs`.

Values:

| Field | Values |
|---|---|
| `status.would` | `noop` · `adopt` · `pull` · `push` · `conflict` · `offline` · `held` |
| `mirror.served_by` | `primary` · `secondary` |
| `mirror.verdict`, `mirror status.games[].verdict` | `empty` · `in_sync` · `seed` · `fast_forward` · `diverged` |
| `remark.outcome` | `nothing_to_do` · `kept` · `elsewhere` · `moved_on` (#504) |
| `repair.markers[].status` | `releasable` · `releasable_set_aside` · `released` · `set_aside` · `kept_later` · `unreadable` · `skipped_state_moved` |
| `setup.service` | `nextcloud` · `gdrive` · `dropbox` |
| `steam-games.games[].steam_cloud` | `yes` · `no` · `unknown` |
| `steam-games.games[].saves` | `manifest` · `ludusavi` · `none` |
| `which.source` | `manifest` · `ludusavi` |
| `install-wrap.skipped[].reason` | `steam_cloud_unknown` · `no_saves_entry` · `no_local_config` |
| `answer.kind`, `PendingChoice.kind` | `conflict` · `held` |
| `answer.answer`, `PendingChoice.answer` | `keep_server` · `keep_local` · `play_anyway` · `wait`: underscores in JSON, hyphens on the command line (`keep-server`) |

Nullable: in `pull` and `push`, `revision`, `server`, `local`, `backup`, `held`, `server_card`, `local_card`, `safety_copy` (`held` is set only with `action: held`); in `status`, `server`, `local`, `last_synced_revision`, `held`, `pending`, `mirror` (the per-game and global forms); `Side.revision`; `Card.playtime_secs`, `place`, `picture`; `history.entries[].card`; `repair.markers[].entry` and `set_aside`, `repair.claim_recovery`; `restore.backup`, `restore.safety_copy`; `SignInPrompt.code` (Dropbox shows its code on the sign-in page); `where.games[].held` and `server`; `install-wrap.changed[].before` and `after`; `launch-option.before` and `after`; `PendingChoice.server`, `local`, both cards, `held`, `answer`.

A `pull` answer:

```json
{"game":"uncharted-1","action":"pulled","revision":7,
 "server":{"device":"strix-halo-tablet","time":"2026-10-31T19:51:00Z","revision":7},
 "local":{"device":"amd-handheld","time":"2026-10-30T21:02:11Z","revision":null},
 "backup":null,"counts":{"uploaded":0,"downloaded":3,"deleted":0},
 "message":"Pulled revision 7 from strix-halo-tablet (2026-10-31T19:51:00Z).",
 "held":null,
 "server_card":{"format":1,"device":"strix-halo-tablet","time":"2026-10-31T19:51:00Z","playtime_secs":3120,"place":"Chapter 7: The Fortress","picture":".save-relay-picture.jpg"},
 "local_card":null,
 "safety_copy":"/var/lib/save-relay/safety/uncharted-1/20261031T195200Z"}
```

### Exit codes

| Code | Meaning |
|---|---|
| 0 | done, including `offline` and `deferred` |
| 1 | `io`, `integrity_failed`, `destination_conflict`, `storage_full`, `incompatible_game_files`, `busy`, `hub` |
| 2 | `usage`, `manifest_invalid`, `game_unknown`, `no_such_entry`, `save_location_unclear`, `steam_not_found`, `steam_running`, `no_pending_choice` |
| 3 | `conflict`: a choice is needed, nothing changed |
| 4 | `not_set_up`, `auth_failed`, `credentials`, `reauth_needed`, `sign_in_failed`, `token_not_stored` |
| 5 | `server_unreachable` (only from commands with no offline answer, such as history, restore, setup and where: `pull` answers `offline`, `push` `deferred`, `status` `reachable: false`, all exit 0), `server_error`, `state_invalid`, `changed_on_server`, `not_found`, `range_unsupported`, `remote_changed`, `not_yet_uploaded`, `download_host_blocked`, `account_full` |
| 6 | `held`: another machine has the game open, nothing changed |
| 7 | `game-files download` only (`EXIT_CANCELLED`): stopped by Ctrl-C after a durable checkpoint; nothing is wrong, run it again to continue |

### Error codes

On `main` before #331 (19, `Error::code` in `src/error.rs`): `usage` · `manifest_invalid` · `game_unknown` · `not_set_up` · `auth_failed` · `server_unreachable` · `server_error` · `state_invalid` · `changed_on_server` · `no_such_entry` · `not_found` · `credentials` · `reauth_needed` · `sign_in_failed` · `save_location_unclear` · `steam_not_found` · `steam_running` · `no_pending_choice` · `io`. There is no storage-full code and no structured HTTP status (retry decisions parse message prefixes; `Error::class` reads the `Server` message prefix).

Added by #331 (25 in all): `range_unsupported` · `remote_changed` (also a replaced revision, `RemoteRevised`) · `integrity_failed` · `destination_conflict` · `busy` · `not_yet_uploaded`. Added by K8 (#380, 26 in all): `token_not_stored` (the service rotated the refresh token and the credential store refused it; exit 4, class `fatal`). Added by #420 (27 in all): `download_host_blocked` (class `fatal`; carries the content host's name; raised by `gamefiles::engine`'s `HostWatch` after 3 content-host failures in a row while `GameSource::api_reachable` answers; Dropbox only, `GameSource::content_host` is `None` for Nextcloud and Drive). Classes (`error.class`): `retryable` (unreachable, rate limited, busy, a replaced revision, a retryable server status), `not_yet_uploaded`, `reauth_needed` (not set up, auth failed, reauth needed) and `fatal` (everything else).

Added by #371 (29 in all): `storage_full` (game files: the device has too little free space for what is still to fetch, checked before a file is fetched, or a write hit a full volume; class `fatal` until space is freed) · `account_full` (any upload: the service said the account is full, which is Dropbox `insufficient_space`, a WebDAV 507 or Drive `storageQuotaExceeded`; class `fatal`). A full account a service reports another way is still `server_error`. The WebDAV client's value for a 507 stays `Error::Server("PUT <path>: 507")` (the locked `tests/webdav_write.rs` pins it); `Error::code` and its text read that shape as `account_full` (`error::webdav_full`).

Added by #433 (30 in all): `hub` (the home-network hub, feature `hub`: a peer outside the home network, a hub protocol failure, or a pairing that ended without a peer, `Error::Pairing(PairFailure)`, class `retryable` only when the hub was busy; exit 1, class `fatal`; the message never carries a key or a file's bytes). Added by #486 (31 in all): `incompatible_game_files` (game files: the manifest's `build_id` or `nx_game_abi` is not one the host accepts, checked right after the manifest is read and before any range request; the message names the expected values and the manifest's own; class `fatal`, exit 1).

### The launcher's flow

1. Play pressed: `pull <game> --manifest <m> --saves-dir <d> --json`.
   - exit 0: start the game; on `offline` say saves will upload next time.
   - exit 6 (`held`): show who has it open from `data.held`, offer Wait (poll `status` until `held` is null, then pull) or Play anyway (`pull --anyway`).
   - exit 3 (`conflict`): show both sides and their cards, then `pull --resolve keep-server|keep-local`.
   - exit 4: offer setup (for `reauth_needed`, the same `setup <service>`), and "Play with local saves". Anything else: show `error.message` and offer "Play with local saves".
2. Game quit: `push <game> ... --json`; a `conflict` gets the same prompt and `push --resolve`.
3. First run, `not_set_up`: ask which service. Nextcloud: `setup nextcloud --url <url> --user <name> --json` with the password on stdin. Drive or Dropbox: `setup <service> --json`, show the challenge, then `--finish`.
4. Account screen: `status --json` (no game) and `sign-out --json`.

A wrapped game has no launcher: at `conflict` or `held`, `wrap` writes a pending choice and waits 120 seconds for `save-relay answer`; with no answer the game starts on local saves and nothing on the server is overwritten. A phone app has no play-anyway or `answer` through the C interface yet.

## Tests and CI

The integration test files in `tests/` are one per area, plus inline test modules in `src/hub/channel.rs`, `src/hub/discover.rs`, `src/hub/host.rs`, `src/hub/net.rs`, `src/hub/pair.rs`, `src/hub/peers.rs`, `src/hub/service.rs`, `src/hub/session.rs`, `src/hub/stream.rs`, `src/sync.rs`, `src/transfer.rs`, `src/lock.rs`, `src/scan.rs`, `src/http.rs`, `src/oauth.rs`, `src/webdav.rs`, `src/webdav/upload.rs`, `src/dropbox/upload.rs`, `src/cli/game_files.rs`, `src/gamefiles/engine.rs`, `src/gamefiles/fsx.rs`, `src/error.rs`, `src/ffi.rs`, `src/clients.rs`, `src/gdrive.rs`, `src/platform.rs`, `src/creds.rs` and `src/creds/wipe.rs` (the wipe tests always, the keyring tests only with feature `keyring`) and `src/wrap.rs` (only on Windows).

| Area | Test files |
|---|---|
| Pure core | `glob`, `stamp`, `layout`, `platform`, `manifest`, `manifest_saves_from`, `manifest_drift`, `state`, `plan`, `plan_held`, `retention`, `presence`, `card`, `scan`, `api`, `api_contract` |
| Storage interface | `remote`, `remote_contract`, `memory_remote_move_into_self`, `transfer`, `http_transport`, `bounded_reads` (K5: bounds and streamed uploads on all three services), `symlinks` (K4; Unix) |
| WebDAV | `webdav_urls`, `webdav_propfind`, `webdav_read`, `webdav_write`, `webdav_move`, `webdav_http_warning`; `webdav_live` (ignored); `webdav_chunked`, `webdav_chunked_live` (ignored); `webdav_chunked_446` (#446 and the code map rows); `cli_webdav` (CI `integration`) |
| Hub | `hub_home_network`, `hub_discover`, `hub_pair`, `hub_pair_followups` (#547: the pairing limits in `src/hub/pair.rs` and § Hub pairing), `hub_channel`, `hub_service`, `hub_publish`, `cli_hub` (all feature `hub`; CI runs every file and the inline tests, and `scripts/check-hub-tests.sh` fails on an unlisted one (#630, merged 2026-12-09 in train PR #643); ported from ACNH-Universal, plus cross-app wire cases; `hub_discover` sends real multicast on loopback, Linux only); inline in `src/hub/channel.rs`, `src/hub/discover.rs`, `src/hub/host.rs`, `src/hub/net.rs`, `src/hub/pair.rs`, `src/hub/peers.rs`, `src/hub/service.rs`, `src/hub/session.rs` and `src/hub/stream.rs` |
| Dropbox, Drive | `dropbox_requests`, `dropbox_answers`, `dropbox_backend`, `dropbox_upload` (the upload session, #349), `fake_dropbox`, `gdrive_answers`, `gdrive_guard`, `gdrive_upload` (the resumable session, #384), `drive_backend`, `fake_drive`, `account_full` (a full account on all three, #371); `live_services` (ignored, owner sign-in) |
| OAuth, credentials | `oauth_pkce`, `oauth_urls`, `oauth_tokens`, `oauth_token_source`, `oauth_flows`, `oauth_platform`, `oauth_stray_request`, `oauth_loopback_head`, `creds`, `creds_file`, `service` |
| Engine | `sync_pull_push`, `sync_history`, `sync_restore_validates`, `sync_mark`, `sync_where`, `sync_cards`, `sync_rev_marker`, `sync_same_second`, `sync_safety_copy`, `sync_services`, `game_lock`, `repair`, `shared_save_layout`, `local`, `pending`, `baton`, `sync_off`, `sync_off_followup` (#493, #569) |
| Session controller (#491) | `tests/session.rs` (`session`: before-Play loop over `MemoryRemote` and a scripted `Prompt` — offline retry with `push_waiting`, conflict resolution, held Play anyway / Check again, refused sign-in, first-start "Not now", turn off on error/cancel/panic, and `busy` behind a running checkpoint shown as error with Retry, never offline) |
| CLI | `cli_parse`, `cli_parse_baton`, `cli_parse_service`, `cli_run`, `cli_services`, `cli_game_id`, `cli_password_eq`, `cli_terminal_password`, `cli_finish_transient`, `cli_uninstall` (#383), `non_utf8_args` |
| Steam, wrap | `steam`, `steam_vdf`, `steam_launch`, `steam_cloud`, `steam_cloud_cache`, `steam_games_flow`, `cli_steam_games`, `cli_install_wrap_bulk`, `cli_launch_option`, `ludusavi_translate`, `ludusavi_cache`, `ludusavi_fresh_machine`, `wrap`, `wrap_flow`, `wrap_signal` |
| Panel | `panel`, `panel_panic`; vitest in `panel/` and `decky/`; `decky/test_main.py` (unittest, Linux; CI `frontend`) |
| C interface | `ffi` (needs `--features ffi`), `ffi_header` (signatures, struct fields, and with `--features ffi` struct sizes, alignments and offsets against the header), `ffi_bindings` (header, JNI shim, Kotlin and Swift: functions, wrapper calls, host and request struct mirrors, game-files version; also run by CI `bindings`), `ffi_interface_version`, `ffi_game_files`, `ffi_game_files_expecting` (#501: header, JNI, Kotlin and Swift for the build and ABI calls) |
| Review locks (R28) | `issue_safety_copy` (`src/safety.rs`, #597), `issue_gamefiles_readonly` (`src/gamefiles/readonly.rs`, #598), `issue_gamefiles_swap` (`src/gamefiles/swap.rs`, #599), `issue_ffi_expecting_safety_doc` (the `# Safety` docs of the two `_plan_*expecting` calls in `src/ffi.rs`, #596) |
| Compatibility (#377) | `rc2_tree` (a server tree written by rc.2, `tests/fixtures/rc2_tree/`) |
| Docs (locked) | `docs_wrap_panel`, `docs_user` (user-facing facts against the code, #381 part A), `docs_dev` (slot ids, glossary, ADR index, iOS guide, #381 part B), `manifest_doc`, `services_doc`, `installer_contract_doc` (the pause wording and the #371 items in `SPEC.md`, `docs/assets.md`, the header and the wrappers), `code_map_deployment_targets` (the Apple deployment targets in this file against `release.yml`), `changelog_unreleased` (a line for every PR merged since rc.3). `android_example` checks `docs/android.md`'s debug-harness checks |
| Android wrapper JVM (`bindings/android/src/test/kotlin/org/saverelay/`) | `SaveRelayLibraryTest` (the `useLibrary` override), `JsonStringArrayTest` (the `expect_build_ids` JSON escaping, #582), `GameFilesWorkerTest` (#503) and `GameFilesNetworkTest` (#513, PR #646, merged 2026-12-09 in train PR #643); the harness has its own, `CleartextTestHostTest` (`bindings/android/example/src/test/kotlin/`, #594); each a `main` with `check`, run by CI `bindings` |
| Android debug harness (#484) | `android_example` (the manifest's INTERNET, minSdk 29, exported `.CheckActivity` and no launcher category; the activity's checks against `docs/android.md`; `build.sh`'s inputs) |
| Game files (#309, #310, #353, #483, #580) | `gamefiles_engine`, `gamefiles_external`, `gamefiles_update`, `gamefiles_exec`, `gamefiles_fs_safety`, `gamefiles_host_blocked`, `gamefiles_http`, `gamefiles_layouts`, `gamefiles_manifest`, `gamefiles_providers` (one contract through Dropbox, Nextcloud and Drive), `gamefiles_nextcloud_live` (ignored, real Nextcloud), `cli_game_files`, `cli_game_files_publish`, `cli_game_files_webdav` (ignored; the built binary's `game-files manifest`, `publish` and `download` against a real WebDAV server: a full install, a download killed mid-file and resumed, a stand-in save file left untouched), `issue_580_publish_gaps` and `issue_580_review_extra` (publish: layout validated first, a same-size edit during upload caught, #580), `ffi_game_files`; helpers in `tests/support_gamefiles/` |
| 3DS (#393, #394) | `threeds_layout` (the contract), `threeds_tie` (the conflict rule), `threeds_fixtures` (generator round trips, pull rules, trips through the engine: first sync, newest wins, interruption, corruption), `no_game_data` (the check on the tree, the generator's output and planted files); the generator in `tests/support/threeds_fixtures.rs`; plan in `docs/3ds-testing.md` |
| 3DS console layer (`3ds/`, #405, #619) | inline tests in `3ds/src/http.rs`, `3ds/src/signin.rs` (PKCE verifier/challenge, Dropbox URL, pure QR payload/short link, `FakeDropbox` exchange, refused/expired/half-written/log-redaction checks), `3ds/src/skip.rs`, and `3ds/src/ctr_fs/path.rs`; run with `cargo test --manifest-path 3ds/Cargo.toml` (separate workspace; host-tested only) |

Fixtures: `tests/fixtures/` (`games/`, `saves/`, `sidecar/`, `steam/`, `steam-games/`, `steam-store/`, `ludusavi/`), all made up; `tests/common/` builds the backends. One fixture was written by a released build's own code: `rc2_tree/` (synthetic saves, run at tag `v1.0.0-rc.2`, #377); none was captured from a real player's data.

`check.yml` runs 11 jobs (19 with the OS matrices; `threeds-host`, #614, runs on Linux and macOS; `threeds-console` is the 3DS app's console build, #341; the `keyring` job, #617, runs on Linux, Windows and hosted macOS) on each push to `main` and by hand (#376), and 12 (20 with the OS matrices) on each pull request and each scheduled run: the twelfth, `memcheck` (K13), runs on pull requests and on schedules only, never on a push to `main`. A newer push cancels only the same pull request's run; a push to `main` is never cancelled and never queued behind another, so every `main` commit ends with a completed check. Every job has a timeout. Every Rust job but `msrv` and `memcheck` uses one pinned toolchain (`RUST_TOOLCHAIN` at the top of `check.yml` and `release.yml`, raised by hand in both); `memcheck` pins its own nightly (`MEMCHECK_NIGHTLY`), which Miri and AddressSanitizer need; `rust-version` in `Cargo.toml` is the oldest supported one. Actions are pinned to a commit. The Kotlin compiler and the rclone zips are checked against a pinned SHA-256 before use.

| Job | Runners | Does |
|---|---|---|
| `no-game-data` | Linux | `rustc` builds `scripts/no_game_data.rs` alone; it checks every tracked file, then must fail on a planted `movable.sed` (#394) |
| `rust` | Linux, Windows, macOS | fmt; clippy with default, no, `ffi` and `hub` features; build; test with default features, with `--features ffi`, and with `--no-default-features --features ffi` (the phone configuration, whole suite), and the hub's tests with `--features hub` (`--lib hub::`, then every `tests/hub_*.rs` and `tests/cli_hub*.rs` file named as `--test` in the step; the Linux leg runs `scripts/check-hub-tests.sh`, which fails on an unlisted one) |
| `memcheck` (K13) | Linux | on a pinned nightly (`MEMCHECK_NIGHTLY`; Miri and AddressSanitizer need one), pull requests and scheduled runs only: Miri over the library tests of `src/ffi.rs` and `src/gamefiles/fsx.rs` (the phone configuration, `--no-default-features --features ffi`; one test is `#[cfg_attr(miri, ignore)]` with its reason, Miri having no statfs syscall), then AddressSanitizer (`RUSTFLAGS=-Zsanitizer=address`, leak detection off: the tests leak their app state on purpose) over `tests/ffi.rs` and `tests/ffi_game_files.rs` |
| `msrv` | Linux | `cargo check --locked --all-targets` with the toolchain `Cargo.toml`'s `rust-version` names, with `--features ffi` and with `--no-default-features --features ffi` |
| `bindings` | Linux (Android), macOS (iOS) | first `cargo test --no-default-features --features ffi --test ffi_header --test ffi_bindings` (header, struct layout and wrapper parity), then on Android five JVM Kotlin tests (the library name, `GameFilesWorkerTest`, `GameFilesNetworkTest`, `CleartextTestHostTest`, the JSON build-id test), then `cargo build --lib --no-default-features --features ffi,hub` for `aarch64-linux-android` and `--features ffi` for `aarch64-apple-ios` (`check.yml`'s only cross-builds for the phone targets; build only), then `kotlinc` and the NDK clang for the JNI shim and the debug harness APK (`bindings/android/example/build.sh`, #484), or `swiftc` type-check of `SaveRelay.swift` and `bindings/ios/example/` |
| `threeds-host` | Linux, macOS | `3ds/`'s own workspace: `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`, all with `--manifest-path 3ds/Cargo.toml`; host tests only, the console target is not built |
| `threeds-console` | Linux | builds the 3DS app for the console (`armv6k-nintendo-3ds`) in the pinned `devkitpro/devkitarm:20260610` container with a pinned nightly and `cargo-3ds` 0.1.5; checks `romfs/cacert.pem`'s Mozilla date with `3ds/check_cacert.py`, applies the `libz-sys` stand-in on the command line (only here), and uploads the `.3dsx` as the CI artifact `save-relay-3ds` (14 days); console build only, never a release asset in 1.0 and never run on a real console |
| `release-gates` | Linux | `shellcheck scripts/*.sh` and `scripts/test-release-gates.sh` (stub `gh`, codesign output in `tests/fixtures/release/`) |
| `audit` | Linux | `cargo deny check advisories` (cargo-deny pinned by the action's commit) on the root `Cargo.lock` and on the 3ds workspace's `Cargo.lock` (#457); `deny.toml` lists the accepted advisories with their reasons |
| `frontend` | Linux | panel and decky typecheck, test, build; `python3 decky/test_main.py`; `cargo clippy` and `cargo test --test panel` with `panel-dist` |
| `integration` | Linux (Nextcloud container), Windows and macOS (rclone) | `tests/cli_webdav.rs` against a real WebDAV server; Linux also checks Nextcloud's write preconditions and runs `tests/gamefiles_nextcloud_live` (game files); all three legs run `tests/cli_game_files_webdav`, the installer's `game-files` command line against the real server (manifest, publish, download, a killed download resumed); the chunked upload leg `tests/webdav_chunked_live` (Nextcloud on Linux, rclone on Windows and macOS) |
| `keyring` | Linux, Windows, macOS (hosted, never the Mac mini) | the ignored `keyring_round_trip` (`cargo test --locked --features keyring --lib -- --ignored keyring_round_trip`) against each OS's real credential store: a temporary Secret Service in a `dbus-run-session` on Linux, Credential Manager on Windows, and a throwaway keychain on hosted macOS (this job swaps the default keychain, so it never runs on the owner's Mac mini), whose real default keychain and search list are restored and the throwaway deleted afterwards (#617) |

The release configuration (musl, `--release`, `panel-dist,hub` on Linux, Windows and macOS, the Decky, panel and iOS zips, the Android `.aar`) is built on every pull request and every push to `main` by `release.yml`'s dry run: jobs `prepare`, `gates`, `build` (3), `decky`, `ios`, `android`, `verify` (3), `publish`. `.github/dependabot.yml` opens weekly update pull requests for cargo (the crate and `3ds/`), the pnpm workspace and the actions.

Gaps: protecting `main` (required checks, no direct or force pushes) is a repository setting only the owner can make; on 2026-12-09 `main` is not protected, so a red or missing check does not stop a merge, and the repository has no `release` environment, so a tag build cannot yet read any secret. `3ds/` is built and tested on the host (`threeds-host`, #614) and its lock file is audited (`audit`, #457). Artifact retention follows R42. `memcheck` (K13) covers `src/ffi.rs`, `src/gamefiles/fsx.rs` and the two `tests/ffi*.rs` files; the other modules `git grep -n "unsafe" -- src` lists (signals, sockets, Windows-only code) are follow-up.
