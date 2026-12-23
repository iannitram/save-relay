# Roadmap

From `SPEC.md` to `v1.0.0`. Save Relay does two jobs for the owner's game ports: it syncs saves between machines through the service chosen at setup (Nextcloud, Google Drive or Dropbox), and it supplies resumable private game-file chunks that thin apps pull, verify and install. It is not an app store. How the code is laid out: `docs/code-map.md`.

Updated: 2026-12-22 (T4, X24, X25 and the 3DS fork notes follow the Azahar-Universal fork's ROADMAP at `9d3bb72`, where the sync hooks, Dropbox and Nextcloud sign-in, the design pass, the fork's Android CI and the second upstream sync (PR #84, merged as `9f8a31f`) are recorded, and X24 (fork PR #68) and X25 (fork PR #67) are merged on its `master`; previously, 2026-12-18 at `4d83688`: recorded owner's 2026-12-18 Q4 ruling on #710 — existing Dropbox App folder save trees and game files (ACNH, Uncharted), no craft-app builds for now — closing X2 #710; previously at `1d32423`: recorded merged Azahar-Universal PRs #62-#66 in T4 and M21/M22 tracking rows and noted X24 #732 and X25 #733 as pending fork PRs and X27 Galaxy Tab S12+ device check)

features:
- sync-engine: The sync engine, WebDAV client, CLI and launcher contract (F01-F23, F25, F69, #302, #311) (release: 1.0)
- services: Google Drive and Dropbox beside Nextcloud, with their sign-in flows (F27-F47) (release: 1.0)
- wrap: The open-elsewhere mark, wrap, install-wrap, save cards, the ludusavi data and the reusable Steam modules (F48-F61, F65, F66, #293) (release: 1.0)
- panel: The panel, its Game Mode shell and the Add games view (F62-F64, F68, F72-F78) (release: 1.0)
- hardening: The audit's blockers and should-fix items, and the shore-up steps of this roadmap (B1-B6, F79-F87, F90, #329; CI and housekeeping steps #457, #616, #617, #618) (release: 1.0)
- release: Release candidates, device checks and the 1.0 acceptance (F24, F26, F67, F71; #387, #392, #615) (release: 1.0)
- mac-build: The supported macOS build, the CLI on Apple Silicon only, and Apple signing (F88, F91) (release: 1.0)
- mobile-bindings: The iOS library, the Android bindings with a release asset, and the iOS verify-and-publish entry point (F70, F89, F92, F93, #306) (release: 1.0; iOS is after 1.0 by the owner ruling of 2026-12-05)
- save-slots: Follow the selected save slot (#240, #301, #313) (release: 1.0)
- thin-app-install: Shared resumable game-file installation through Dropbox, Nextcloud and Google Drive, with the desktop `save-relay game-files` command, and the home-network hub that sends a prepared game from the build computer (#305, #309, #310, #325; hub #433 and its children, listed on #433, with #613 and #621; engine entry #483) (release: 1.0)
- publisher: Chunked resumable uploads of prepared game files, so Google Drive installs work with `drive.file` (#328, #349, #384, #385, #386) (release: 1.0)
- threeds-bridge: 3DS saves between a New 3DS XL (Wi-Fi app, Dropbox) and Azahar on Android through the Azahar-Universal fork (#300, #341, #393, #394, #396, #399; the console app's steps #614, #619, #620, #622, #623, #624; follow-ups #425, #430 (#649-#652); bridge fallback #319; after 1.0: #395, #397, #398) (release: 1.0)
- launcher-reuse: craft-launcher starts the Decky plugin from this repo's `decky/` (#292) (release: after-1.0)
- cloud-mirror: Saves and prepared game files on two clouds, a private Dropbox folder and a private Google Drive folder: push to both, pull and install from either, reconcile, a status display, the one-time library copy; the 3DS console app installs games; the Android fork pulls games and saves from either (X1-X28, #709-#736) (release: 1.0)

One line per feature, in the pipeline's block format: `- <id>: <title> (release: 1.0|after-1.0)`. `publisher` moved into 1.0 by the owner rulings of 2026-11-25; `threeds-bridge` moved into 1.0 by the owner ruling of 2026-12-05; `cloud-mirror` is in 1.0 by the owner rulings of 2026-12-09. Every feature id except `sync-engine` and `launcher-reuse` has a `feature:<id>` label since 2026-12-05 (H1); `feature:cloud-mirror` was created on 2026-12-09.

## Status terms

Every status in this file and in `docs/code-map.md` uses these terms and no others:

| Term | Means | Evidence it needs |
|---|---|---|
| implemented | the code is on `main` | a path |
| tested | automated tests on `main` exercise it | the test file or CI job |
| released | it is in a tagged release | the tag |
| device-verified | the owner ran it on a real device or account | the issue holding the owner's output |
| in review (#PR) | on a branch with an open PR, not on `main` | the PR |
| planned (#issue) | not started, or design only | the issue |

A green fake-backed test, a published archive, a source inspection or a sentence in a doc is not device verification. **No capability in this repo is device-verified today:** no issue holds owner-run output from a handheld, a Mac, an iPhone, an Android phone or a live Dropbox or Google Drive account.

## Decisions

Owner rulings that shape this roadmap, newest first. The eleven rulings of 2026-11-25 answer the roadmap's former owner questions Q1-Q11 (#308); the Q number is kept so earlier references still resolve.

- **Owner rulings 2026-12-15 and 2026-12-18 (#710, newest; all six questions answered):**
  - **Q1 (M22 approval):** M22 approved as drafted (`SPEC.md` approval line updated).
  - **Q2 (two-cloud disagreement):** Newest save wins; older copy is kept in history on both clouds, restorable.
  - **Q3 (3DS 1.0 titles):** Bravely Default, Zelda A Link Between Worlds, Super Mario 3D Land and Super Mario Bros 2 Gold Edition, currently stored in a folder named `3ds` on the owner's Google Drive (verify files before X18 copies). Console SD card is ~1 TB (size no constraint). Format: CIAs built from the dumps (default; FAT32 4 GiB single-file limit requires splitting or console install path check).
  - **Q4 (libraries to copy in X18, 2026-12-18):** Existing Dropbox App folder save trees and game files (ACNH, Uncharted) for this X18 run (no craft-app builds for now; the four 3DS titles were already answered under Q3).
  - **Q5 ("Private Google Drive folder"):** Means the folder Save Relay creates itself (`drive.file`); files already in the owner's Drive stay out of reach.
  - **Q6 (Google consent screen):** Owner stated "In production" (unverified — needs Google Cloud console check alongside X17/X28).
- **Owner rulings 2026-12-09:**
  - **Builds and the 3DS library install as part of 1.0.** "I want builds of the craft apps + ACNH + my 3ds library (on android) installable as part of 1.0". The install frontend is Hangar's; this repo's part is the backend and the 3DS app's own installer (steps X13 to X16, X20 to X25).
  - **Saves and installs on two clouds.** The 3DS games' source: "Private dropbox and private google drive folder. I want the save relay and install libraries mirrored across both with the app able to push and pull saves or install from either. ... Greenlight to copy folders around as necessary. But this also means the save relay on the 3ds should have the ability to install." This amends the one-service-per-machine rule of M6 and ADR 0002 for 1.0: a primary and a second cloud, push to both, pull and install from either (ADR 0012, step X1; SPEC Must M22 approved 2026-12-15 on #710, X2). Copying the existing libraries into both folders is an agent step the owner greenlit (X18). The console app gains Google Drive (X19, which moves the Drive half of #398 into 1.0; Nextcloud on the console stays after 1.0) and the ability to install a game (X20 to X23).
- **Owner rulings 2026-12-07:**
  - **The home-network hub is in 1.0.** Asked whether the hub (find the build computer, pair once, send the prepared game over the home network) should be part of save-relay's 1.0, the owner answered "Make it part of 1.0". It was After 1.0 earlier the same day. #433 moved to milestone 1.0 and became a parent; its children are run order N below.
  - **Who owns what:** "Save relay is the save sync and install backend. Hangar is the install frontend. Universal-libs is everything else." Install screens, launcher UI and app-store flows are Hangar's (craft-launcher); game-specific code never moves here.
  - **Port ACNH's working code:** "In general we want to pull as much working code for the bits that are relevant from ACNH into the save-relay hub, given ACNH is working." The ports filed that day are run order N below.
- **Owner rulings 2026-12-05, grilling session with the Project Manager** (they refine the lines below):
  - **"Install" means both:** save-relay installs easily everywhere (games bundle it; plain downloads for Windows, Mac and Linux; the Game Mode/Decky plugin; no app stores, no one-click installers) and it installs game files. #374 (plain downloads in the release), #381 (install and remove per platform), #383 (uninstall).
  - **3DS console:** "Wi-Fi app only". The homebrew app goes straight to Dropbox (#341); there is no SD-card route; #319's paired bridge stays a fallback.
  - **3DS emulators for 1.0:** "Azahar on Android only", through our own Azahar fork: "Fork Azahar 1.0" (`iannitram/Azahar-Universal`, GPL-3.0; ADR 0006). Desktop Azahar (#397), other forks (#395) and Nextcloud or Drive on the console (#398) are after 1.0. Service rule: all three services through phone and computer, Dropbox only on the console.
  - **iOS:** "Move iOS to after 1.0" for save-relay. M18 is after 1.0; P2a (#370), G3 (#289) and the iPhone halves of G4 and G6 (#401, #402) are after 1.0; P2 no longer waits on P2a.
  - **3DS conflicts:** newest wins, and the older copy is kept as a restorable backup (confirmed).
  - **The save manager app** (save-relay's own small standalone app for games without built-in sync; Android first, later part of Hangar) is after 1.0: #403. `GLOSSARY.md` names it.
  - **M21 wording** approved: 3DS saves sync between a real New 3DS XL (the Wi-Fi homebrew app, Dropbox) and Azahar on Android (the Azahar-Universal fork, any of the three services).
- **Owner ruling 2026-12-05: the 3DS work is in 1.0.** Asked whether it should be part of save-relay's 1.0, the owner answered "Make it part of 1.0". This supersedes Q9's After 1.0 placement for the 3DS bridge and the emulator sync; `threeds-bridge` is a 1.0 feature, `SPEC.md` gains Must M21, and gate G12 (#399) is device proof with Azahar on the Galaxy Tab S12+. Q9's conflict rule for the 3DS route stays.
- **Owner direction 2026-12-05:** "Lets consider both ACNH and Save Relay building (along with all of it's issues) on the table. Save relay should support Dropbox, Google Drive, and Nextcloud. Should install. Should work on all the platforms. Also needs a 3DS version for 3ds saves to and from different emulators (starting with Azahar on the S12.) Make sure the issues cover all of that." Platforms: Windows, macOS (Apple Silicon), Linux/SteamOS (handhelds and Game Mode), Android, iOS/iPadOS, and the 3DS (homebrew and emulators). Every step below that said "needs issue" now has one; the service and platform coverage is the table under G.
- **Owner decision 2026-12-05 (3DS route):** the console goes direct to Dropbox, with no bridge (#341; ADR in PR #369); the paired bridge (#319) is the fallback if the console's TLS cannot reach the service with verification on. Nextcloud and Google Drive on the console are after 1.0 (#398).
- **Owner ruling 2026-12-05 (the mark on phones):** "Keep the lock until quit". A background push is a checkpoint that keeps the open-elsewhere mark (#364); only a quit clears it; a bounded final push (#365). This replaces the background half of Q11.
- **Owner ruling 2026-11-25 (Q1): the installer is a 1.0 Must, new M19.** A thin app downloads, resumes and verifies prepared files from Dropbox, Nextcloud and Google Drive. Device proof on all three services gates 1.0. `SPEC.md` is amended in step P12.
- **Owner ruling 2026-11-25 (Q2): Android becomes a 1.0 Must, with a release asset** (`.aar` or `.so`). Android is the installer's 1.0 reference consumer.
- **Owner ruling 2026-11-25 (Q3): the publisher (#328) is in 1.0,** so Google Drive installs work with `drive.file`.
- **Owner ruling 2026-11-25 (Q4): the desktop `save-relay game-files` command is in 1.0.**
- **Owner ruling 2026-11-25 (Q5): M17 is amended to the CLI on Apple Silicon only.** No Mac library asset and no Intel build for 1.0.
- **Owner ruling 2026-11-25 (Q6): Windows is unsigned by decision for 1.0.** The README covers SmartScreen; signing comes after 1.0.
- **Owner ruling 2026-11-25 (Q7): the two #324 C functions stay** as deprecated compatibility wrappers on the new engine, removed after 1.0.
- **Owner ruling 2026-11-25 (Q8): iOS** gets, before the installer C interface freezes, an entry point that verifies and publishes an externally downloaded file (background `URLSession`).
- **Owner ruling 2026-11-25 (Q9): 3DS.** An automatic newest-wins pick, with the loser kept and uploaded, satisfies M3 ("not silent"). The 3DS bridge was an After 1.0 feature; superseded by the ruling of 2026-12-05 (in 1.0).
- **Owner ruling 2026-11-25 (Q10): payload selection.** `game-files/<app>/<os>/` is the standard layout. ACNH's existing `acnh-universal-game/android` is read in place as a legacy layout, with no migration.
- **Owner ruling 2026-11-25 (Q11): phones write the open-elsewhere mark** at launch and clear it on a successful push when the app pauses or goes to the background. A failed push leaves the mark up as a warning. **Changed by owner ruling 2026-12-05: "Keep the lock until quit (Recommended)"**: the background push is a checkpoint (`save_relay_checkpoint`) that keeps the mark; only the quit's push clears it (#364).
- **Owner direction 2026-11-24:** Save Relay is the shared hub for Android/iOS chunks that thin apps pull, install and resume, alongside the save relay itself. Support Dropbox, Nextcloud and Google Drive. This is not an app store; the launcher repo is a separate component and is out of this implementation scope. Use ACNH's current downloader as the consumer reference. #305 defines the contract, #309 implements the core, #310 exposes CLI/mobile calls. For #300, use devkitPro/libctru and design the relay transport first.
- **Owner ruling 2026-11-17:** "The ipad os and mac versions are obviously going to need to support an external controller. Make sure that's in the road map"; confirmed: "Yes, 1.0, Mac and iPad (Recommended)". Save Relay has no Mac or iPad app of its own, so it adds no step here; each port's roadmap carries it.
- **Owner ruling 2026-11-17:** "The save relay Mac and iOS functions need to be brought into 1.0" and "Revise the roadmap"; confirmed: "Yes, all into 1.0 (Recommended)". macOS and iOS are Musts M17 and M18 in `SPEC.md`; `v1.0.0` waits on gates G1-G4 below (R43).
- **Owner ruling 2026-11-17:** "Fold the save relay into the Mac app via a step in the roadmap. Should be a 1.0 that exists in every universal app with and ios and Mac component. Revise all roadmaps if you need to."
- **Owner ruling 2026-11-16:** the audit's Minor list was split into four issues (#269-#272).
- **Owner ruling 2026-11-12:** Android bindings are a Should for 1.0 ("Bindings into 1.0 too"). Superseded by the ruling of 2026-11-25 (Q2): Android is a Must.

`SPEC.md` was approved on 2026-11-17 and edited on 2026-11-24 (installer scope, a changed Won't) without a new approval line. The rulings above (Q1, Q2, Q5) change it again. Step P12 made that amendment under #308: `SPEC.md` now carries M19, Must M20 (Android) and the narrowed M17, and the owner approved the amended Musts on 2026-11-25 ("Approve all three", [#308](https://github.com/iannitram/save-relay/issues/308#issuecomment-7184308040)).

## Where it stands (2026-12-09)

**Main: `d1d60e7` (2026-12-09, read when this branch was cut). After the second train (PR #643, `b31389d`) three more trains landed on 2026-12-09: 2026-12-09c (PR #706: #653, #655, #681, #682, #684 to #689, #691 to #693, #702, #703 and the maps audit #654), 2026-12-09d (PR #745: #705, #707, #737, #739, #743 and #740's commits) and 2026-12-09e (PR #757: #741, #742, #744, #746, #747, #749, #750, #752). Stage: Dev Loop.** The newest published release is `v1.0.0-rc.3` (2026-11-26, a pre-release). `main` is versioned `1.0.0-rc.4` (PR #752, #387) and the tag `v1.0.0-rc.4` points at `d1d60e7`; no GitHub release for that tag was published when this was read, and #387 is open. Train PR #760 (2026-12-09f: #755, #625, #748, #754, #751, #758) was open. Other open PRs: #759 (X7), #761 (X8), #756 (X21), #330 (the 3DS bridge design, idle) and three Dependabot minor updates (#552, #641, #642; major updates are skipped until after 1.0, #604). Issues in milestone 1.0: 126 closed, 100 open; After 1.0: 15 closed, 22 open; 2 open issues have no milestone. The owner's 1.0 rule (2026-12-06): 1.0 is reached when only the owner's own beta testing is left. Any open bug, or any test an agent could run, means it isn't 1.0 yet.

| Capability | implemented | tested | released | device checks |
|---|---|---|---|---|
| Save sync core: pull, push, conflict, offline, history, restore, repair (M1-M5, M7, M8) | yes | `tests/sync_*.rs`, `tests/remote_contract.rs`, `tests/cli_run.rs`; CI `rust` x3 | rc.3 | none by the owner (#26) |
| Save-sync hardening: bounded reads and streamed saves (K5), a rotated refresh token stored when issued (K8), symlinks treated the same both ways (K4), one lock per game (K7) | yes (#419, #418, #456, #463) | `tests/` per item; CI `rust` x3 | K4, K5, K7, K8 after rc.3: not released | none |
| Safety copy before a pull or a restore replaces saves (K6); a read-only save leaves no blocking leftover (#464) | yes (#453, #566 for restore, #473); files the game creates or rewrites during a pull (#458, #572: set aside once each, published without replacing, rolled back without overwriting) | `tests/sync_safety_copy.rs`; CI `rust` x3 | after rc.3: not released | none |
| Nextcloud (M6, M9) | yes | CI `integration`: real Nextcloud on Linux, `rclone serve webdav` on Windows and macOS | rc.3 | none by the owner (#26, #287) |
| Dropbox, Google Drive (M9, M10) | yes | fakes only; `tests/live_services.rs` ignored, no recorded run | rc.3 | none (#47) |
| Open-elsewhere mark, wrap, install-wrap, save cards (M11-M14) | yes (including #825/PR #826 multi-account Steam userdata resolution and #827/PR #835 Steam64 folder names + `--saves-dir` ahead of ludusavi lookup) | `tests/baton.rs`, `tests/wrap*.rs`, `tests/steam_launch.rs`, `tests/sync_cards.rs` | rc.3 (post-rc.3 fixes on `main`) | agent run on the AMD handheld 2026-12-07: install-wrap and `--remove` through Proton on a live Steam install passed (#72); found #460 and #461 |
| Panel and Decky plugin (M15) | yes; panel hardening (token page, anti-framing headers) #412; a Dropbox or Drive sign-in finishes in the panel (#440, PR #447) | panel and decky vitest suites and `decky/test_main.py` (CI `frontend`, #431) | rc.3 | agent run in desktop Big Picture on the AMD handheld 2026-12-07 (#73): the D-pad and A did not reach the panel (#475, fixed by #541); design findings #476, #477 and #478 fixed (#492, #515, #481) |
| Add games (M16) | yes | `tests/steam_games_flow.rs`, `tests/cli_steam_games.rs`, panel tests | rc.3 | not yet: #212's Steam launch-option call in Game Mode is still owed |
| macOS build (M17) | yes; signing wired | CI `rust` on macOS, unsigned | rc.3, unsigned arm64 CLI | none (#287, #238: the owner's Apple secrets) |
| C interface (M18 calls #424, checkpoint #367, bounded final push #368, interface version #410; `sync_off` #506, `remark` #504, game-files `installed` #502, the `_expecting` build and ABI calls #501, the phone session controller `save_relay_session_*` and `SaveRelayAskFn` #514, the phone hub calls `save_relay_hub_*` and `SAVE_RELAY_HUB_VERSION` #532, #534) | yes | `tests/ffi*.rs`, `tests/ffi_session.rs`, `tests/ffi_hub.rs`, `tests/ffi_bindings.rs` (wrapper parity, #407) | partly rc.3; the rest after rc.3 | none |
| Android bindings and release asset (Must since 2026-11-25) | yes: `.aar` release asset (#413), ready host and credential store (#351), loopback sign-in (#350), `SaveRelay.useLibrary` for an app's own library (#488), a Gradle-free debug harness app for agent device checks (#484, PR #584) with `setup`, `pull` and `push` checks and a debug-only cleartext test host (#594, merged 2026-12-09 in train PR #609); the pure-Kotlin game-files download worker `GameFilesWorker` (#503, merged 2026-12-09, train PR #609); #513 (PR #646, merged 2026-12-09 in train PR #643): the reference job and service around it, `GameFilesDownloadJob`, `GameFilesDownloadService` and `GameFilesNetwork`; the pure-Kotlin play-session wrapper `SaveRelaySession` and JNI ask bridge (#519); the phone hub JNI/Kotlin calls `SaveRelay.hub*`, `HubMulticastLock` (`WifiManager.MulticastLock`) and `CHANGE_WIFI_MULTICAST_STATE` in the `.aar` (#535) | as above; seven JVM tests in CI (`SaveRelayLibraryTest`, `GameFilesWorkerTest`, `GameFilesNetworkTest`, `CleartextTestHostTest`, `JsonStringArrayTest`, `SaveRelaySessionTest`, `HubMulticastLockTest`); CI builds the harness APK; no emulator run | the `.aar` ships from the next tag | agent runs on the Galaxy Tab S12+: through the Azahar-Universal fork 2026-12-07 (below), and the harness's own run 2026-12-09, recorded on #484 (SM-X840, Android 17, test data only; #484 closed) |
| Game-file installer, three services (#309, #310, #371, #420) | yes: `src/gamefiles/`, `save-relay game-files`, C calls, wrappers; standard `<os>` layout, legacy root, free-space check, `download_host_blocked`; `game-files manifest` (#485, #544); a manifest for another build or ABI refused before the first payload byte (#486, #545), with the `_expecting` calls (#501); the offline installed check (#487, #502); an entry for files another transport fetched (#483); public sources (`PublicShare`, `LinkSource`) and release notes (#810, PR #838) | through fakes of all three providers | no | none (G6, #391) |
| Recoverable update over an earlier install (#353) | yes (#462): journaled per-file swap, ownership record, recovery first on every run, then the build and ABI refusal, then the download | `tests/gamefiles_update.rs`, `tests/cli_game_files.rs`; Windows and Linux, case-only renames on both kinds of volume | no | none |
| Publisher (#328) | all three uploads on main: Dropbox upload session (#366), Nextcloud chunked upload (#445, follow-ups #446), Google Drive resumable session (#452); the manifest writer (#544); `save-relay game-files publish` (#386, PR #577; follow-up #580). The parent #328 stays open until the device checks (G6) | fakes | no | none |
| Turn off save sync, keep game-file installs (#493, #506, #569) | yes: `save-relay sync-off`, `save_relay_sync_off`, `sign-out` ends both, the wiped `FileStore::retain` | `tests/sync_off.rs`, `tests/sync_off_followup.rs`, `tests/ffi.rs` | no | none |
| The checkpoint's mark write-back and retry (#490, #504) | yes: conditional write, `mark_waiting`, `sync::remark`, `save_relay_remark` | `tests/sync_mark.rs`, `tests/ffi.rs` | no | none |
| 3DS (M21) | 3DS-direct-to-Dropbox ADR 0005 (#369) and the console's platform layer (#406) on main; the shared save-set contract (`src/threeds.rs`, `src/threeds/layout.rs`, `docs/3ds-layouts.md`, #393), the one conflict rule (`src/threeds/tie.rs`) and the test plan, synthetic fixture generator and no-game-data check (#394), merged 2026-12-09 (train PR #609); and, merged 2026-12-09 in train PR #643: the host CI job `threeds-host` (#614, PR #628), the no-browser Dropbox sign-in core `3ds/src/signin.rs` (#619, PR #629) and the `--slot` refusal on a 3DS game id (#425, PR #647). Merged 2026-12-09 after `b31389d`: the console build in CI, `threeds-console` (#622, PR #707, train PR #745), with the engine building for the console (#738, #740's commits); the console's Google Drive sign-in `3ds/src/drive_signin.rs` (X19, #727, PR #743); the `3ds` game-files folder token (X15, #723, PR #746); #430's parts A to C (#649, #650, #651; PRs #689, #685, #687) and the Azahar-Universal link guide (#658, PR #693). Also merged through 2026-12-12: #430 part D (#652), `save-relay 3ds pack` (X16, #724, #778), the install core and target (X20, #728; X21, #729), the single-title console sync core (#620: #677, #671, #666) and two-cloud console save sync (X22, #730, with `sdmc:/3ds/save-relay/clouds.json`). Also implemented: the console app state machine, screens and `ctru-rs` shell (`3ds/src/app.rs`, `3ds/src/ui.rs`, `3ds/src/main.rs`, #624, X23 #731), `save-relay-tls-proof` (`3ds/src/tls_proof.rs`, `3ds/src/bin/tls_proof.rs`, #623; awaiting the owner's console run on #341), and the release asset `save-relay-3ds-<version>.zip` (`release.yml` `threeds`, `3ds/README.md`, #667). Azahar-Universal fork PRs merged: PR #62 (fixes #61 extdata pending overwrite), PR #63 (#28 Google Drive sign-in/sign-out merged + #29 Nextcloud sign-in/sign-out implemented, live container check owed), PR #64 (#57 Android SDK 37.0 local workaround doc), PR #65 (#55 checkpoint-failed flag durability and tests), and PR #66 (#17 per-game switch merged + #36 Sign in again re-auth flow, tablet check owed) | host tests (`tests/threeds_*.rs`, `3ds/tests/sync_*.rs`, `3ds/tests/pull_staging.rs`, `3ds/tests/app.rs`, `3ds/tests/tls_proof.rs`, `tests/no_game_data.rs`, `tests/cli_game_id.rs`); CI `no-game-data`; `threeds-host` runs `3ds/`'s tests, clippy and fmt on Linux and macOS | no | agent run 2026-12-07 on the Android tablet: four 3DS games pushed, pulled before boot and kept the mark until quit through the Azahar-Universal fork against a throwaway WebDAV server (Azahar-Universal #4); no run on a console |
| Two clouds (cloud-mirror, X1-X28, in 1.0 since 2026-12-09) | partly: the second cloud's setup, `sign-out --mirror` and `status` (X3, #711, PR #747); `mirror::compare` (X4, PR #739), `mirror::tree` (X11, PR #741), `mirror::copy::copy_entry` (X5, PR #742) and `mirror::reconcile::reconcile_game` (X6, PR #744), which no command calls yet; `game-files publish --mirror` (X13, PR #750); install from either cloud, `MirrorSource` (X14, PR #749); the `3ds` folder token (X15, PR #746); the console's Drive sign-in (X19, PR #743). Also built: `mirror::run` (X7, #716, #776), CLI `mirror` (`status`, `sync`, `verify`, `copy`) (X8, #717; X12, #720), panel/Decky mirror row (X9, #718), C interface/wrappers (X10, #719), `3ds pack` and console install (X16, #724; X20, #728; X21, #729), two-cloud console save sync (X22, #730), the console library/install/second-cloud screens (X23, #731) host acceptance checks A1-A3 (X26, #734), and ADR 0012 + `SPEC.md` Must `M22` (approved 2026-12-15, #710) + `docs/services.md` § Using two clouds (X1, #709). Open: X17 (#725, owner), X18 (#726), X24 (#732) and X25 (#733) (merged on the fork's `master`, X24 in fork PR #68 and X25 in fork PR #67; the Galaxy Tab S12+ check of both is owed under X27), X27 (#735), X28 (#736) | `tests/mirror_*.rs`, `tests/mirror_acceptance.rs`, `tests/cli_mirror_*.rs`, `tests/ffi_mirror.rs`, `tests/gamefiles_publish_mirrored.rs`, `tests/gamefiles_mirror_source.rs`, `tests/gamefiles_os_3ds.rs`, `3ds/tests/drive_signin.rs`, `3ds/tests/sync_push.rs`, `3ds/tests/pull_staging.rs`, `3ds/tests/app.rs`; CI `rust` x3, `threeds-host` | no | none |
| Home-network hub (#433, in 1.0 since 2026-12-07) | pieces 1 to 6 on main behind the `hub` feature (#472, discovery #498 (PR #527 closed, its commits landed on main), #474, #537, #540, #543), the host's request records (#522, PR #587) and `save-relay hub publish` (#500, PR #593, merged 2026-12-09 in train PR #609); #601 (PR #645, merged 2026-12-09 in train PR #643): the prune counts only valid builds and never takes the last one; #600 done (#766); `hub find` (#509), `hub peers` and `hub forget` (#516), `hub pair` with `DevicePairing` and `hub.json` (#520), serving and pulling published game-files trees with installed-file reuse (`hub::files`, #521, #523, #525), the running `HubHost` server (#526), paired-hub discovery/fallback (`hub paired`, #529) `save-relay hub pull` (#524), `save-relay hub serve` (#528), the phone hub C interface and Android JNI/Kotlin bindings (#532, #534, #535) and `docs/hub.md` + ADR 0013 (#621) done; device checks (#533, #536) and owner approval of drafted `SPEC.md` hub Must M23 (N13) remain | hub tests per piece; CI runs every hub test file (#613, PR #630, merged 2026-12-09 in train PR #643), `scripts/check-hub-tests.sh` fails on an unlisted one, the desktop binary and the `.aar` build with `hub`, and `verify` runs `hub --help` on Linux | no | none yet (#533, #536) |
| Dependency advisories | `cargo deny check advisories` job (K16); the WebDAV parser is on quick-xml 0.42 (#439, PR #455, merged 2026-12-09, train PR #609) and the advisories on other crates are closed (#538); `check.yml` runs `cargo deny --all-features check advisories` on both workspaces and `curve25519-dalek` is on 5.1.0 so `deny.toml` keeps no accepted advisories (#690), a yanked crate fails the audit, and the serde crates moved off the yanked 1.0.229 (#662); the `3ds/` lock is on quick-xml 0.42 and the 3ds workspace is audited too (#457) | CI `audit` | no | none |
| Verified safety copy for game-file updates (#496, after 1.0) | `src/safety.rs` (#597, PR #605, merged 2026-12-09, train PR #609): `copy_verified`, `prune`, `count_files`; nothing calls it yet. Also merged then, with nothing calling them yet: `gamefiles::readonly` (#598) and `gamefiles::swap` (#599) | `tests/issue_safety_copy.rs`, `tests/issue_gamefiles_readonly.rs`, `tests/issue_gamefiles_swap.rs` | no | none |

**Device checks.** No capability has the owner's own device run yet. On 2026-12-07 agents ran the two checks named above, on the AMD handheld and the Android tablet, under the owner's screen-control approval. On 2026-12-09 an agent ran the Android debug harness on the Galaxy Tab S12+ (SM-X840, Android 17) with test data only; the run is recorded on #484. These count as the agent-runnable part of the gates, not as the owner's gate.

### Merged since rc.3

| PR | What |
|---|---|
| #339 | release prep for rc.3 (#338) |
| #404 batch a (2026-12-05) | from ACNH: Dropbox upload session (#366, #349); host callbacks must not throw through the library (#363, #360); machine name without `.local` (#362, #356); the sign-in loopback reads the whole request head (#361, #357); the Mac port guide (#359, #355); a private login file store for Mac ports (#358, #342); Windows retries a briefly held rename (#354, #345); `docs/android.md` pull and push timing (#352, #348); Android `HttpUrlConnectionHost` and `FileCredentialStore` (#351, #347); Android `LoopbackSignIn` (#350, #346); iOS `SaveRelayKeychain` (#344, #343) |
| #416 batch b (2026-12-06) | Android `.aar` release asset (#413, #375); CHANGELOG by version (#409, #382); this roadmap with an issue per step (#400); `save-relay uninstall` (#408, #383); wrapper parity tests (#407, #372); the 3DS console's curl transport and save archive, from Cloudpoint (#406, #405); the checkpoint push keeps the mark (#367, #364) |
| #422 batch c (2026-12-06) | `download_host_blocked` (#421, #420); K5 bounded reads (#419); release gates (#417, #374); Android `AttachCurrentThread` fix (#415, #414); panel token page and anti-framing (#412, #378); the compatibility rule, ADR 0007 (#410, #377); bounded final push (#368, #365) |
| #427 batch d (2026-12-06) | the held-game test flake (#426, #334); K8 token rotation (#418); the installer contract: `<os>` layout, legacy root, free-space check (#411, #371); ADR 0005, 3DS straight to Dropbox (#369, #341) |
| 2026-12-07 | C interface covers M18 (#424, #373); K4 symlinks (#456, #436); K7 one lock per game (#463, #438); docs sync part A: privacy, install and remove, services, assets, android, SECURITY.md (#465, #381) |
| 2026-12-08 and 2026-12-09 (UTC) | Turn off save sync (#565, #493), its C interface (#575, #506) and the wipe follow-up (#573, #569); restore through the K6 guard (#566, #459); Nextcloud chunked upload follow-ups (#567, #446); hub pairing follow-ups (#568, #547); the offline installed check (#570, #487) and its C interface (#591, #502); files another transport fetched (#571, #483); `game-files publish` (#577, #386) and its validation follow-up (#589, #580); the build and ABI calls in the C interface (#581, #501); the Kotlin wrapper loads an app's own library (#583, #488); the Android debug harness (#584, #484, device run owed); the checkpoint's mark write-back (#586, #490) and `save_relay_remark` (#588, #504); the hub's request records (#587, #522); mDNS discovery (#527 closed, landed as #498); the panel finishes sign-in (#447, #440) and disabled buttons (#515, #477); docs sync part B (#466, #381); CHANGELOG union merges (#574, #578); the code map's file count dropped (#579, #576); the flaky ludusavi test (#590, #585) |
| 2026-12-09 (UTC), after the maps refresh | the K6 guard for files the game creates or rewrites during a pull (#572, #458); the maps refresh (#592) |
| 2026-12-09 (UTC), the first train (PR #609, landed 18:01 UTC; #608 and #612 with it) | `save-relay hub publish` (#593, #500); the `# Safety` docs of the `_expecting` plan calls (#602, #596); Android harness `setup`, `pull` and `push` checks (#603, #594); Dependabot skips major updates (#604); the verified safety copy, `src/safety.rs` (#605, #597); the Android game-files download worker (#606, #503); quick-xml 0.42 (#455, #439); the 3DS save-set contract (#423, #393); the 3DS test plan, fixtures and no-game-data check (#428, #394); read-only game files (#610, #598); the swap into place (#627, #599); the build-id JSON escaping (#611, #582); macOS jobs on the self-hosted Mac mini (#608); the maps audit (#612) |
| 2026-12-09 (UTC), the second train (PR #643, `b31389d`) | #626, #628, #629, #630, #644, #645, #646, #647, #648 (see the open-PR table of the last audit) |
| 2026-12-09 (UTC), train 2026-12-09c (PR #706) | `SaveSet::changed_since` (#655, #631); PEERS.md and CHANGELOG catch-up (#681, #616); `sign-out` revokes the provider token (#653, #638); the 3ds workspace's quick-xml and its audit (#684, #457); yanked serde refreshed (#686, #662); the release dry run on every push to `main` (#682, #615); a repair set-aside name parser (#688, #632); #430 parts A to C (#689, #685, #687); a Windows registry value parser (#691, #633); `error::http_status` (#692, #634); the Azahar-Universal link guide (#693, #658); a Content-Range parser (#702, #635); `FakeDropbox` folds path case (#703, #701); the maps audit (#654) |
| 2026-12-09 (UTC), train 2026-12-09d (PR #745) | the macOS rclone port per job (#705, #704); the two-cloud roadmap X1-X28 (#737); the console build in CI (#707, #622); the engine builds for the console (#740's commits, #738); `mirror::compare` (#739, X4); the console's Drive sign-in (#743, X19) |
| 2026-12-09 (UTC), train 2026-12-09e (PR #757, `d1d60e7`) | `mirror::tree` (#741, X11); `mirror::copy` (#742, X5); `mirror::reconcile` (#744, X6); the `3ds` folder token (#746, X15); the second cloud (#747, X3); `MirrorSource` (#749, X14); `game-files publish --mirror` (#750, X13); version `1.0.0-rc.4` (#752, #387) |
| 2026-12-07 evening (past the macOS and iOS jobs, owner ruling that day, for PRs with no Mac work) | K6 safety copy (#453, #437); the read-only leftover (#473, #464); CI on main, coverage and the `cargo deny` audit (#431, #376), with RUSTSEC-2026-0620 accepted in `deny.toml` (AVX-512 backend only, not in our stable build); Decky allow-list (#432, #379); publisher: Nextcloud chunked upload (#445, #385), Google Drive resumable session (#452, #384), the manifest writer (#544, #485); refuse another build or ABI (#545, #486); Dropbox port fallback (#546, #489); install-wrap keeps `localconfig.vdf`'s mode (#468, #460); `which` for a Proton game outside Steam (#469, #461); panel and Decky: D-pad and A in Big Picture (#541, #475), Keep buttons (#454, #443), no entry id in restore (#450, #441), disabled Add games rows (#451, #442), slow first load explained (#481, #478), plugin icon size (#492, #476); hub pieces 1, 3, 4, 5, 6 (#472, #474, #537, #540, #543; #482, #499, #511, #512, #517); the recoverable update over an earlier install (#462, #353), merged with main by gpt-6.1-sol and checked by a fresh gpt-6.1-sol session: recovery first, then the manifest read and the build and ABI refusal, then the download; docs and CHANGELOG (#448, #429; #449, #434; #470, #467); tests (#444, #435; #479, #471; #539, #480) |
| 2026-12-15 to 2026-12-17 (through `30912f3`) | multi-account Steam userdata resolution (#826, #825); Steam64 folder names and `--saves-dir` before ludusavi lookup (#835, #827); public sources docs and release notes (#838, #810) |

### Open pull requests (2026-12-11)

None open at `92c5ba0`: train 2026-12-09f (#755, #625, #748, #754, #751, #758), train 2026-12-09g (PR #771: #759/X7, #761/X8, #763/X9, #767/X10, #762, #766/#600, Dependabot #552/#641/#642), #756 (X21), #769 (T12 slice 1, #677), #770 (#510), #330 (#319) and #509 (`hub find`) have all merged onto `main`.

## Owner questions

All six answers recorded from the owner's 2026-12-15 and 2026-12-18 rulings on #710 (X2, closed); O6 ("In production") remains noted for Google Cloud console verification alongside X17/X28. Q1-Q11 were ruled on 2026-11-25 and are written into Decisions above.

| Q | Question | Status / Answer (2026-12-15 / 2026-12-18, #710) | Who it blocks |
|---|---|---|---|
| O1 | Approve SPEC M22 (saves and prepared game files on two clouds) | **Answered:** approved as drafted (`SPEC.md` M22 updated) | cleared |
| O2 | When the two clouds disagree: newest wins with the older kept in history on both, or ask each time | **Answered:** newest save wins; older copy kept in history on both clouds, restorable | cleared (confirms ADR 0012) |
| O3 | Which 3DS titles, and in what form for the console; the console's card size | **Answered:** Bravely Default, Zelda A Link Between Worlds, Super Mario 3D Land and Super Mario Bros 2 Gold Edition, currently in a folder named `3ds` on the owner's Google Drive (verify files before X18 copies); console SD card ~1 TB (size no constraint); CIAs built from the dumps (default; FAT32 4 GiB single-file limit requires splitting or console install path check) | cleared (verify files before X18) |
| O4 | Which libraries to copy into both clouds (the Dropbox App folder's ACNH and Uncharted trees, the craft-app builds, the 3DS titles) and where the craft-app builds live | **Answered (2026-12-18):** existing Dropbox App folder save trees and game files (ACNH, Uncharted) for this X18 run (no craft-app builds for now; 3DS titles answered under O3) | cleared |
| O5 | "Private Google Drive folder" means the folder Save Relay creates in the owner's Drive (`drive.file`), not a hand-made folder; files already in the Drive stay out of the app's reach | **Answered:** confirmed (`drive.file`; files already in the owner's Drive stay out of reach) | cleared |
| O6 | Is the Google consent screen "In production"? In "Testing" every Drive sign-in ends after 7 days | **Stated "In production" (unverified):** needs Google Cloud console check | X17, X28 (until verified) |

## Run order to 1.0

Order: agent work (P, the 3DS steps T, the hub and phone steps N, and the two-cloud steps X) lands, then the gate release candidate (R1, #387; rc.3 was cut early, #338), then the owner gates G1-G7 and G10-G12 run against that tag, then the design pass (D), then the 1.0 acceptance (G8 and G9, which depend on D1) and the final tag. **rc.3 was not to be cut while the interim #324 downloader was exported as it was:** #331 (merged 2026-11-25) replaced its engine, and the two C functions remain only as deprecated compatibility wrappers on the new engine (Q7). P rows are independent unless a row says otherwise; an owner gate blocks only its dependents. A defect found at a gate gets its own issue, a fix and a new RC before the gate is repeated.

"needs issue" marks a step with no issue yet, with the title to file.

### Status of each step (2026-12-09)

| Step | Status |
|---|---|
| P0, P1, P12 | done (2026-11-25) |
| P2 | done (#411, #462) |
| P2a | after 1.0 (#370) |
| P3 | done (#407) |
| P4 | done (#424, #367, #368) |
| P5 | done (#417, #413); the Android asset ships from rc.4 |
| P6 | done (#431); `main` protected by owner (#657, closed 2026-12-15) |
| P7 | done (#410) |
| P8 | done (#412, #432) |
| P9 | K4, K5, K6, K7, K8 done (#456, #419, #453, #463, #418); follow-ups #464 (#473), #459 (#566) and #458 (#572) done; #380 closed 2026-12-09; #595 (the rollback comment) done (#644, merged 2026-12-09 in train PR #643) |
| P10 | part A done (#465); part B done (#466); #381 closed 2026-12-09 |
| P11 | done (#409); catch-up done (#449) |
| P13 | done: all three uploads (#366, #445, #452), the manifest writer (#544) and the publish command (#577, #386); follow-ups #446 (#567) and #580 (#589); #328 stays open for the device checks |
| T1, T2 | done (#423, #428 merged 2026-12-09 in train PR #609; #393, #394 closed); follow-ups: #425 done (#647, merged 2026-12-09 in train PR #643), #430 split into #649-#652: #649, #650, #651, #652 all done (#689, #685, #687, #748) |
| T4 | the Azahar-Universal fork is at Dev Loop (its `master` at `9d3bb72`; the second upstream sync, PR #84, is merged as `9f8a31f`, so the fork's own "#84 merge remaining" line is stale). Merged in the fork: the save-relay link, save map and sync hooks: #19, #20, #22 and #24 merged on 2026-12-07; the sync hooks' issue #4 is closed, and the fork's ROADMAP records PR #25 among them (someone with fork access confirms that PR #25 reads MERGED before the owner closes save-relay #660); the background checkpoint (fork #12, closed); the conflict rule and backups (fork #6, closed); the Nextcloud WebDAV host (#30, save-relay #668) and sync-hook follow-ups (#26, #31, #32, save-relay #678); the save map (#23/#16, save-relay #663 closed 2026-12-15); Wave 3 PRs #62 to #66 (#28 Google Drive and #29 Nextcloud sign-in and sign-out, #36 sign in again, #17 per-game switch); the Save sync screen with Dropbox sign-in and sign-out, present on the fork's `master` (fork #27, closed, run on the Galaxy Tab S12+; the fork's ROADMAP row M1 records the sign-in screens' PRs as #35, #40, #51, #52, #63 and #66 and later hardening PRs, and does not say which one closed #27); the Nextcloud sign-in against a live Nextcloud container on 2026-12-18 (#29 and parent #5 closed); the design pass (fork #10, closed 2026-12-18: run at 2800x1752 and 1080x2400 widths, fixes in fork PRs #75, #76 and #78); the fork's Android CI (`android-fork.yml`, jobs `android` and `android-linked`, 3-day debug APK artifact) and its upstream-sync guide (`docs/upstream-sync.md`); the second cloud (X24, merged in fork PR #68, follow-ups in #73, #75, #76, #77, #78, #81) and the Game Library install (X25, merged in fork PR #67, follow-ups in #73, #76, #77, #78, #81), both to be checked on the Galaxy Tab S12+ (X27). Still open, as gaps in the fork: the published `.aar` pin (fork #2 and #8; save-relay #683; `v1.0.0-rc.4` has no GitHub release); the device gate (fork #9); the Game Library catalogue (save-relay #733); the fork's own copy of the conflict rule (save-relay #673); the `remark` call on resume and the test of the checkpoint bound (save-relay #676: written, not merged, awaiting the fork's CI); Google Drive sign-in on a build with the baked OAuth secrets (fork device gate); X27, the Galaxy Tab S12+ device check of the fork's second cloud and Game Library. |
| T6 | ADR done (#369) and the console's platform layer on main (#406); the console app builds in CI (#622) and packs `save-relay-3ds-<version>.zip` in `release.yml` (#667), and `save-relay-tls-proof.3dsx` + `3ds/tests/tls_proof.rs` + `docs/3ds.md` § TLS proof are built (#623), awaiting the owner's hardware run on #341 (`needs-owner-device`). Host CI #614, Dropbox sign-in #619, console build #622, sync core #620 (#677, #671, #666), two-cloud console sync X22 (#730) and console app screens #624 and X23 (#731) are all done |
| R1 | prepared, not released: version `1.0.0-rc.4` (PR #752) and the tag `v1.0.0-rc.4` at `d1d60e7`, with no GitHub release published when read; #387 is open. The hardening items #457, #615 and #616 named here before are done (#684, #682, #681, train PR #706) |
| G7 | owed: #212's Steam launch-option call in Game Mode |
| G8 | partly run by an agent on the AMD handheld: install-wrap through Proton passed (#72) |
| D1 | an agent ran the Big Picture pass (#73): found #475 (fixed, #541), #476 and #478 (fixed, #492, #481), #477 (fixed, #515); #440, sign-in finished with a controller, fixed (#447); the Game Mode and on-screen keyboard checks are owner beta testing |
| N1 | done: pieces 1 to 6 (#472, #498 (as PR #527), #474, #537, #540, #543), #500 (train PR #609), #509, #510 (#770), #516 (`hub peers` and `hub forget`) and #520 (`hub pair` and remembered `hub.json`) |
| N2-N14 | N2 done (#500, #600, #601, #521, #523, #524, #525); N3 done (#522, #526, #528, #529); N4 done (#532, #534, #535); N6 done (#485, #483); N7 done (#486, #487, #501, #502); N8's #488, #503 and #513 done (#518 device check open); N9 done (#489; #656 closed 2026-12-15); N10 done (#490, #504, #491, #665, #672, #505, #514, #519); N11 done (#493, #506); N12 done (#613); N13's #601 done (SPEC hub Must M23 approved by the owner 2026-12-22); N14 done (#600, #621); open device checks: N5 (#533, #536) and N8's #518 |
| X1-X28 | filed 2026-12-09 (#709-#736). Done on `d1d60e7`: X3 (#711, PR #747), X4 (#712, PR #739), X5 (#714, PR #742), X6 (#715, PR #744), X11 (#713, PR #741), X13 (#721, PR #750), X14 (#722, PR #749), X15 (#723, PR #746), X19 (#727, PR #743). Also merged by `92c5ba0`: X7 (#716, PR #759/#771), X8 (#717, PR #761/#771), X9 (#718, PR #763/#771), X10 (#719, PR #767/#771), X16 (#724, PR #754), X20 (#728, PR #751), X21 (#729, PR #756). Also done: X1 (#709: ADR 0012, `SPEC.md` M22 approved 2026-12-15 on #710, `docs/services.md` § Using two clouds), X2 (#710: all six owner questions answered 2026-12-15 / 2026-12-18; Q6 console verification noted alongside X17/X28), X12 (#720: `mirror verify` and `mirror copy`), X22 (#730: two-cloud console save sync), X23 (#731: console library, source choice, install progress and second-cloud settings) and X26 (#734: `tests/mirror_acceptance.rs`). Open: X17 (#725, owner), X18 (#726), X24 (#732) and X25 (#733) (merged on the fork's `master`, X24 in fork PR #68 and X25 in fork PR #67; the Galaxy Tab S12+ check of both is owed under X27), X27 (#735) and X28 (#736). Order as planned: X1, X4, X11, X5, X6, X3, X7, X8, then X9, X10, X12, X13, X14; the console chain X15, X16, X19, X20, X21, X22, X23 runs beside it; the library copy X18 waits on the owner's sign-in X17; the fork steps X24 and X25 on X10, X13 and X14; the acceptance X26 to X28 last |

### P: agent work before rc.3

| Step | Issue | What | Blocker | Done when |
|---|---|---|---|---|
| P0 | #308 | this roadmap and the code map rewritten against `b0ce9dc` | agent | merged; `PIPELINE.md` Notes updated (H5) |
| P1 | #309, #310 / PR #331 | one installer engine for the three services with the CLI lane included; replaces `src/game_files.rs`; closes #323 and #326 | agent | merged 2026-11-25 as `bc3a7b1` after R25 review and 11 green checks on the PR head; fake-tested, not released, not device-verified. Criteria: on `main`; `docs/assets.md` holds without exception (no overwrite of a player file, containment and no-follow on every path, bounded range answers, SHA-256 before publication); tests on all three providers through fakes; the desktop `save-relay game-files` command is in (Q4); the interim downloader's behaviour is gone and the two #324 C functions are deprecated wrappers on the new engine, removed after 1.0 (Q7); #331 is rebased on P0 and moves the code map rows from "in review (#331)" to present in the same PR (it also edits `CHANGELOG.md` and `docs/code-map.md`) |
| P2 | #371; the changed-manifest update path is #353 | the standard layout `game-files/<app>/<os>/` and a host-chosen layout argument so a legacy root (ACNH's `acnh-universal-game/android`) is read in place, with no migration (Q10) and a test over its partial folder; the changed-manifest update path (today it ends in `destination_conflict`); a free-space check and a storage-full error; the wording of pause (cancel keeps the checkpoint; one download per process) made the same in `SPEC.md`, `docs/assets.md` and the header | agent | decided in #331 or split; the header documents each |
| P2a | #370 (after 1.0 since 2026-12-05: "Move iOS to after 1.0") | a C entry point that verifies and publishes a file the app downloaded outside the library (background `URLSession`), with the Swift wrapper; written and documented before the installer C interface is frozen or versioned | after 1.0 | in the header, `src/ffi.rs` and the Swift wrapper, with a test through `tests/ffi.rs`; the header documents it |
| P3 | #372 | Kotlin, JNI and Swift wrap every exported C function (`tests/ffi_bindings.rs` checks names, parameter counts and the game-files version since #331; struct layouts are what is left); a test fails when the header, `src/ffi.rs`, a `repr(C)` layout or a wrapper drifts | agent; after P1 | CI `bindings` fails on a missing wrapper |
| P4 | #373 (the mark rules on phones: #364, #365, #348, ruling of 2026-12-05) | play-anyway, history, restore, where, sign-out and account status through the C interface; `held` through `tests/ffi.rs`; the phone rules for the mark (Q11: write it at launch; clear it on a successful push when the app pauses or goes to the background; a failed push leaves it up as a warning) written into `docs/android.md` and an iOS guide | agent | a phone app can answer every envelope the desktop launcher can |
| P5 | #374; the Android release asset is #375 | secret-bearing steps in a protected environment, tag-only, before any Apple secret is added; a final (non-rc) tag fails when the Mac binary is unsigned; the tagged commit must be on `main` with a successful check; deployment targets set for macOS and iOS; version equality across the three version files checked; release notes name the tag Mac ports pin; NOTICE and licences in every asset; an Android release asset (`.aar` or `.so`, Q2); the Mac asset is the arm64 CLI only, with no library asset and no Intel build (Q5); Windows stays unsigned by decision, so the unsigned check applies to the Mac binary only (Q6) | agent | a pull-request run of `release.yml` sees no secret; a dry tag run fails unsigned |
| P6 | #376 | the stale comment at `check.yml:18-19` corrected (it calls Linux and Windows "the 1.0 platforms" and macOS a matter for "the game ports' 2026 2.0"; macOS is a Must, M17); no cancel-in-progress on `main`; `main` protected with required checks and no direct pushes; `decky/test_main.py` run; the release configuration (musl, `--release`, `panel-dist` on Windows and macOS, Decky and iOS zips) built on pull requests; tests in the `--no-default-features --features ffi` configuration; job timeouts; pinned toolchain or MSRV; checksummed Kotlin and rclone downloads; dependency audit and an update bot; the duplicate `mobile` builds removed | agent | every `main` commit has a completed check |
| P7 | #377 | what a 1.x build promises to read (server tree, `state.json`, `playing.json`, cards, local files, manifest formats 1 and 2, installer checkpoints); a locked test reading a tree written by rc.2; what an older build does with format 2; one version call for the whole C interface | agent | rule in `SPEC.md` or an ADR; the test on `main` |
| P8 | #378 (K9), #379 (K10) | (a) the panel serves its token on an unauthenticated page and sends no anti-framing headers; (b) the Decky backend accepts commands and flags the panel audit removed | agent | two issues filed and fixed; then #249 closes (H2) |
| P9 | #380 (K5 #419, K8 #418, K4 #436, K6 #437, K7 #438 merged; #458, the last K6 follow-up, merged 2026-12-09, #572) | symlinks treated the same on upload and download; bounded response sizes on every backend read; a local safety copy before a pull replaces saves; one lock per game across CLI, panel, wrap and the C interface; a rotated refresh token stored when it is issued, and its failure reported | agent | each has a test; see Known risks K4-K8 |
| P10 | #381 | `docs/PRIVACY.md` (what is uploaded, mobile apps, game-file downloads, the shared Dropbox app folder); `README.md`; `docs/services.md` "Planned game-file downloads"; `docs/assets.md` contradictions; `docs/android.md` "verified on Android 15" without a recorded run; slot-suffixed ids in the header and `docs/manifest.md`; `GLOSSARY.md` (app id and game id, new terms); ADRs for the installer, slot ids, strict scope, the launcher contract; an iOS integration guide; supported OS versions and CPU types; `SECURITY.md` (new) and a threat model; the README's SmartScreen note for the unsigned Windows binary (Q6); how to remove Save Relay from a machine; doc tests for `docs/assets.md`, `docs/android.md` and the header | agent; after P1 | each doc matches `main`; doc tests in CI |
| P11 | #382 | entries for everything since the #308 audit; a released / unreleased split; the misplaced top line fixed | agent | rc.3 notes can be cut from it |
| P12 | #308 (`SPEC.md` amended in #335; approved by the owner 2026-11-25) | amend `SPEC.md` for the rulings of 2026-11-25: add M19 (a thin app downloads, resumes and verifies prepared files from Dropbox, Nextcloud and Google Drive; device proof on all three), make Android a Must, amend M17 to the CLI on Apple Silicon only; cite the owner ruling and add the approval line | agent, with the owner's approval line | `SPEC.md` carries M19, the Android Must and the amended M17; before the G6 and G2 rows are used |
| P13 | #328: #349 (Dropbox, PR #366), #384 (Google Drive), #385 (Nextcloud), #386 (the publish command), all done; #328 open | the publisher: chunked resumable uploads of prepared game files to the three services, so Drive installs work with `drive.file` (Q3) | agent; after P1 | on `main` with tests on all three providers through fakes; label and milestone 1.0 set (H1) |

### T: 3DS (threeds-bridge, in 1.0 since 2026-12-05)

Owner direction 2026-12-05: 3DS saves to and from different emulators, starting with Azahar on the Galaxy Tab S12+, on Dropbox, Google Drive and Nextcloud. Every row uses synthetic fixtures only: no game files, saves from real games, keys or dumps in this repo, a PR, CI, a release or an issue. The owner's own 3DS dump is for local device testing only.

| Step | Issue | What | Blocker | Done when |
|---|---|---|---|---|
| T1 | #393 | layout map between emulators and the console: title ids, save data vs extdata, the console's save archive vs extracted files, per-emulator roots; `threeds::layout` | agent | doc and pure module with synthetic tests; merged 2026-12-09 in train PR #609 (#423) |
| T2 | #394 | test plan, synthetic fixture generator, a no-game-data check in CI | agent; after T1 | generator and checks in CI; merged 2026-12-09 in train PR #609 (#428); follow-ups #425, #430 |
| T3 | #395 | other emulator forks: done, a research table in `docs/3ds-layouts.md` (the owner's answer for 1.0 is "Azahar on Android only", so no layout entries for other forks) | after 1.0 | - |
| T4 | #396 | Azahar on Android (Galaxy Tab S12+) through save-relay built into the Azahar-Universal fork, on any of the three services (ADR 0006) | agent and the fork; after T1, T2, #375 | synthetic round trips on fakes of all three services; the fork builds against the Android asset |
| T5 | #397 | Azahar on the desktop: Windows, macOS, Linux and SteamOS (after 1.0) | after 1.0 | - |
| T6 | #341 | the New 3DS XL's Wi-Fi homebrew app straight to Dropbox (ADR 0005, PR #369); TLS proof first; no SD-card route | agent, then owner TLS proof | one title round-trips 3DS → Dropbox → Azahar on Android and back |
| T7 | #398 | the console app on Nextcloud and Google Drive. The Google Drive half is in 1.0 since the owner ruling of 2026-12-09 (X19, #727); Nextcloud on the console stays after 1.0 | Drive: X19; Nextcloud: after 1.0 | - |
| T8 | #319 | the paired bridge, only if the console TLS proof fails (design: `docs/3ds.md`, draft #330) | fallback | - |
| T9 | #399 | owner gate G12 | owner device | see G12 |
| T10 | #614 | build and test the `3ds/` crate on the host in CI (`threeds-host`: tests, clippy, fmt; Linux and macOS) | agent | done (#628, merged 2026-12-09 in train PR #643) |
| T11 | #619 | the console's Dropbox sign-in with no browser: PKCE, QR payload, atomic token file; host-testable core in `3ds/src/signin.rs` | agent | done (#629, merged 2026-12-09 in train PR #643); never run against live Dropbox (see T14) |
| T12 | #620 (#677, #671, #666) | the console's sync core for one title: newest wins, loser kept, no partial save, over a `SaveArchive` trait and the fake Dropbox | agent; after T1, T2, T16 | done (#677, #671, #666): `3ds/tests/sync_core.rs`, `3ds/tests/sync_push.rs` and `3ds/tests/pull_staging.rs` pass with the byte-offset failure-injection loop |
| T13 | #622 | build the console app in CI: devkitPro container, `.3dsx` artifact, CA bundle | agent; after T10 | CI uploads the `.3dsx`; the run URL and SHA-256 are in the PR |
| T14 | #623 | a TLS proof app and the owner's run steps (T6's first step); it probes both Dropbox hosts and both Google hosts (each report line's label shows which service failed); the owner's pasted output closes #341's TLS item and decides whether #319 (T8) is needed | owner (`needs-owner-device`; agent part done: `3ds/src/tls_proof.rs`, `3ds/tests/tls_proof.rs`, `docs/3ds.md` § TLS proof, CI artifact `save-relay-tls-proof`) | the owner's output on #341 |
| T15 | #624 | the console app's screens and state machine: title list, push, pull, both-changed notice, backups, settings | agent; after T11, T12, T13 | done: `3ds/src/app.rs`, `3ds/src/ui.rs`, `3ds/tests/app.rs`; built in `threeds-console`, not run on a console |
| T16 | #425 (#647), #430 (parts #649-#652) | the CLI's `--slot` refusal on a 3DS game id; the review follow-ups of the test plan: the CI wording, an `--all` mode for the no-game-data script, a stale waiting extdata copy, one source for the emulator folder paths | agent | #647 merged; each part merged |
| T17 | X19-X23 (#727-#731) | the console app on both clouds and installing games: Google Drive sign-in (X19, done), the install core (X20, done), the install service target (X21, done), the sync core on two clouds (X22, #730, done), the screens (X23, #731, done); see section X | agent; X23 after #624 | X19-X23 host tests pass (`3ds/tests/app.rs`); the owner's run G13 (X28) remains |

### R: the release candidate

| Step | Issue | What | Blocker | Done when |
|---|---|---|---|---|
| R1 | #387 (rc.3 itself was cut early on 2026-11-26 by #338 for the launcher's game-less CLI forms; the gate RC is the next one, rc.4) | version bump in the three files; tag after P1, P2, P5 and P13 (P3, P4 and P7 if they change the C interface); every asset downloaded and checked against `SHA256SUMS`; the run URL, checksums and `version` output copied into the issue, because rc.2's run evidence can no longer be retrieved | agent; after P1, P2, P5, P13 | the release exists; consumers (Uncharted-Universal, ACNH-Universal) pin the tag, not a git commit |
| R2 | - | each later fix that a gate turns up ships in a further RC (rc.4, ...) under the same checklist | agent | - |
| R3 | #615 | the release dry run also runs on every push to `main`, so a broken release workflow shows before a tag | agent | a `main` push runs `release.yml`'s dry run with no secret |

### G: owner gates

Each needs the owner's device, account or signing identity. An agent prepares; only the owner's recorded output closes it. G1-G7 and G10-G12 run before the design pass; G8 and G9 depend on D1 and are the 1.0 acceptance after it.

| Step | Issue | What the owner does | Depends on | Done when |
|---|---|---|---|---|
| G1 | #287 | sets the six Apple secrets the release workflow reads (`MACOS_CERTIFICATE_P12_BASE64`, `MACOS_CERTIFICATE_PASSWORD`, `MACOS_SIGNING_IDENTITY`, `APPLE_ID`, `APPLE_TEAM_ID`, `APPLE_APP_PASSWORD`; on 2026-12-09 only the two Google secrets are set, and the repository has no `release` environment yet, which the owner creates, tag-only, before a tag build can read any secret); runs a pull and push on a Mac against Nextcloud | P5 first; then an RC | a signed, notarized arm64 Mac CLI asset in an RC, and the round-trip output on #287. Longest chain to 1.0: start first |
| G2 | #238 | - (agent closes) | G1; P12 | README names the Apple Silicon Mac CLI as supported and the tag ports pin; M17 (as amended) device-verified by #287 |
| G3 | #289 (after 1.0 since 2026-12-05) | runs `bindings/ios/example/` on an iPhone: a save pushed from the Mac pulls on the phone and back, matching hashes | G1, R1 | output on #289 |
| G4 | #388 | Dropbox and Google Drive sign-in, and one save round trip, on one Android device (the iPhone half is #401, after 1.0); records how each OS receives the redirect and whether Google accepts the desktop client from a phone. A new client type or redirect is an owner console step beside #36 | R1 | output on the issue; never run so far |
| G5 | #47 | real Dropbox and Drive round trips (`tests/live_services.rs`), Drive's 409 on a reused id, Game Mode code flows on a handheld | R1 | output on #47 |
| G6 | #391 | downloads, interrupts, resumes and verifies prepared files on each of Dropbox, Nextcloud and Google Drive (Drive through the publisher), on Android (the reference consumer), on iOS after 1.0 (#402) and with the desktop `save-relay game-files` command | P1, P13, R1; P12 | output on the issue for all three services; gates 1.0 |
| G7 | #212 | on a handheld: Add games sets a launch option through the Steam client | R1 | pass: close #212. Fail: ship the list-only and Desktop Mode fallback the issue documents (needs issue), new RC, repeat. #212 needs milestone 1.0 (H1) |
| G8 | #72 | suspend hand-off; wrap and install-wrap on a PC and a handheld, one Proton game; the panel in Game Mode; whether Game Mode has an unlocked Secret Service; the musl binary on SteamOS | D1 | output on #72 |
| G9 | #26 | Uncharted on the three PCs through Play; the launcher's bundled Save Relay version recorded | G5, G8, D1 | output on #26. Uncharted-Universal #163 (launcher integration) is closed; its open consumers of an RC are tracked there |
| G10 | #389 | M20: an Android app linking the Android release asset pulls a save a PC pushed, and back, against Nextcloud, with matching hashes | P5 (#375), R1, #347 | output on #389 |
| G11 | #390 | the Mac with Dropbox and Google Drive: sign-in in the browser, the token in the Keychain, a save round trip with the signed CLI | G1 | output on #390 |
| G12 | #399 | 3DS (M21): a title's save made on the New 3DS XL (Wi-Fi app, Dropbox) loads in Azahar-Universal on the Galaxy Tab S12+, and back; Azahar on the tablet also round-trips on Google Drive and Nextcloud; a both-changed save keeps the older copy, restored once | T4, T6, R1 | output on #399; then #300 closes |
| G13 | #736 (X28) | 3DS install and two clouds on the New 3DS XL: signs in to Dropbox and Google Drive, installs one game from each, resumes an interrupted install, pushes a save to both clouds, and a game too big for the card is refused before downloading | X21, X23, #623, #667, #399 | output on #736; M22 and M21 rows cite it |

#### Service and platform coverage (owner direction 2026-12-05)

Which gate proves each service on each platform, for save sync and for the installer. Each cell is an issue that holds, or will hold, the owner's output.

| Platform | Nextcloud sync | Dropbox sync | Google Drive sync | Installer, all three services |
|---|---|---|---|---|
| Windows | #26, #72 | #47 | #47 | #391 (desktop `game-files`) |
| Linux / SteamOS, Desktop and Game Mode | #26, #72 | #47 (incl. Game Mode sign-in) | #47 (incl. Game Mode sign-in) | #391 |
| macOS, Apple Silicon | #287 | #390 | #390 | #391 |
| Android | #389 | #388 | #388 | #391 (reference consumer) |
| iOS / iPadOS (after 1.0) | #289 | #401 | #401 | #402 (through #370) |
| 3DS: Azahar-Universal on Android, and the New 3DS XL | #399 (Android), #735 | #399 (both), #736 | #399 (Android), #736 (the console, from X19) | #735 (the fork installs, agent-run), #736 (the console installs) |

Installing Save Relay itself and removing it on each desktop: #381 (README) and #383 (uninstall).

### D: design pass (last stage before 1.0, R04)

| Step | Issue | What | Blocker | Done when |
|---|---|---|---|---|
| D1 | #73 | A first pass ran on 2026-11-06 in desktop Big Picture with fixture output; its findings are implemented and released in rc.1 and rc.2. What remains: the re-check on a SteamOS handheld at 1280x800 with a controller only, covering Add games, B and D-pad pass-through (#267) and the QR sign-in with a phone. The installer adds no Save Relay screen; its prompts belong to each thin app's design pass | owner device; after G7 | findings filed as `design-pass` issues and built; #73 closed |

### Final

| Step | Issue | What | Done when |
|---|---|---|---|
| F1 | #392 | one list of blocking evidence, below | every row links owner output or a named test |
| F2 | same | tag `v1.0.0` from a commit whose check passed; signed Mac asset; `PIPELINE.md` stage moved; `CHANGELOG.md` entry | release published |

| Must | Automated evidence | Gate that closes it |
|---|---|---|
| M1-M5, M7, M8 | sync, contract and CLI suites | G9 |
| M6, M9, M10 | service suites over fakes; Nextcloud in CI | G5, G4 (phones), G11 (Mac) |
| M11-M14 | `tests/baton.rs`, `tests/wrap*.rs` | G8 |
| M15 | panel and decky suites | G8, D1 |
| M16 | `tests/steam_games_flow.rs` | G7 |
| M17 (CLI on Apple Silicon, ruling Q5) | CI macOS | G1, G2 |
| M18 (after 1.0, ruling 2026-12-05) | `tests/ffi*.rs` | G3, #401, #402, P2a (all after 1.0) |
| M19 installer (ruling Q1; `SPEC.md` M19) | P1's and P13's tests | G6 |
| Android (a Must, ruling Q2; `SPEC.md` M20) | CI `bindings`; the Android asset check (#375) | G4, G6, G10 |
| M21 3DS (ruling 2026-12-05) | synthetic fixture tests (#394) | G12 |
| M22 two clouds (ruling 2026-12-09; `SPEC.md` M22 approved 2026-12-15, #710) | `tests/mirror_acceptance.rs` (X26, #734) | X27 (#735, agent-run on the tablet), G13 (X28, #736) |
| M23 home-network hub (ruling 2026-12-07; `SPEC.md` approved 2026-12-22, N13) | `tests/hub_*.rs`, `tests/cli_hub*.rs`, `tests/ffi_hub.rs` (#613) | N5 (#533, #536) |

### N: ACNH ports and the home-network hub (in 1.0 since 2026-12-07)

Ported from ACNH-Universal at `d088071a` (MIT, like save-relay), adapted, backend only. Each issue names its ACNH sources, and each ported file keeps an "Adapted from" header (NOTICE carries the ACNH and totk-universal blocks).

| Step | Issue | What | Blocker |
|---|---|---|---|
| N1 | #433: #482 done (PR #472), #498 done (PR #527, landed), #509 done, #499 done (PR #474), #510 done, #516 done, #511 done, #512 done, #517 done, #520 done | the hub: home-network check and streams, mDNS discovery under `_save-relay._tcp.local.`, `hub find`, peer records (keys in the credential store), the numeric-comparison pairing exchange, the sealed channel, request routing, `hub pair` | agent; in order |
| N2 | #433: #500 done (PR #593; follow-ups #600 done, #601 done), #521 done, #523 done, #524 done, #525 done | `hub publish`, the hub serving a published game-files tree, the pull into the engine's stage, `hub pull`, reuse of installed files | #485, #483, #353 |
| N3 | #433: #522 done, #526 done, #528 done, #529 done | the running hub (`HubHost`), `hub serve`, picking the paired hub (`find_paired`, `hub paired`) | N1, N2 |
| N4 | #433: #532 done, #534 done, #535 done | the hub in the C interface and the Kotlin binding (no Swift hub calls: ACNH has no iOS hub client) | N3, #488 |
| N5 | #533, #536 (with the harness #484: built and run on the tablet 2026-12-09, closed) | agent-run device checks: hubs on the RTX 3090 Ti desktop and the Strix Halo tablet, the AMD handheld and the Galaxy Tab S12+ as devices | N3, N4 |
| N6 | #485 done, #483 done | the manifest writer (`game-files manifest`, also used by #386); the engine's external publish (also the core of #370) | #353 for #483 |
| N7 | #486 done, #501 done; #487 done, #502 done | refuse a manifest for another build or ABI before any payload byte; an offline "installed?" check after recovery; each with its C interface and wrappers | #353 for #487 |
| N8 | #488 done, #503 done (PR #606, merged 2026-12-09 in train PR #609), #513, #518 | Android: the wrapper loads an app's own library; a download worker, job and service from ACNH's runner, with a device check recorded on #391 | #484 for #518 |
| N9 | #489 done; #656 closed 2026-12-15 | Dropbox sign-in falls back to port 28710 (root cause of #435; owner registered fallback redirect URI in #656) | - |
| N10 | #490 done, #504 done, #491 done, #505 done (replaced by 505a #665 and 505b #672), #514 done, #519 done | the checkpoint's conditional mark write-back and retry; the play-session controller for phones, its C interface and Kotlin `SaveRelaySession` | #438 |
| N11 | #493 done, #506 done | turn save sync off but keep the sign-in for game-file installs | - |
| N12 | #613 (PR #630, merged 2026-12-09 in train PR #643) | `check.yml` runs every `tests/hub_*.rs` and `tests/cli_hub*.rs` file, `scripts/check-hub-tests.sh` fails on an unlisted one, `release.yml` builds the desktop CLI with `--features panel-dist,hub` and the `.aar` with `--features ffi,hub`, and `verify` runs `hub --help` on Linux (a warning until the `hub` subcommand answers it, which #509 adds) | N1 |
| N13 | #601 (PR #645, merged 2026-12-09 in train PR #643); `SPEC.md` M23 approved by the owner 2026-12-22 | `hub publish`'s prune counts only valid builds and never deletes the last valid one (#601); hub Must M23 in `SPEC.md` (from owner ruling 2026-12-07, #433, ADR 0013) was approved by the owner as written on 2026-12-22, as M19 was in P12 | N2 |
| N14 | #600 done, #621 done | `hub publish`'s leftover folders, shared staging name and copy TOCTOU (#600); the hub guide, its ADR 0013, README, PRIVACY and a SECURITY threat model (#621) | N2, N3, N4 |

### X: saves and installs on two clouds (feature cloud-mirror, in 1.0 since 2026-12-09)

Owner rulings 2026-12-09 (Decisions above): the craft apps, ACNH and the 3DS library are installable as part of 1.0; saves and install libraries live in a private Dropbox folder and a private Google Drive folder, mirrored, with every app able to push and pull saves and to install from either; copying folders around is greenlit; the 3DS console app installs too. Hangar owns the install catalog and Hangar's own install from Dropbox or Google Drive; this repo owns the backend and the 3DS app. The design is ADR 0012 (X1). Every row uses synthetic data only: no game files, keys, seeds, saves from real games or tokens in this repo, a PR, CI, a release or an issue.

What the code did when this section was written (checked 2026-12-09 against `b31389d`): a machine held **one** service, chosen at setup (`config.json`'s `server`); the engine, the panel, the C interface and the installer opened that one. Nothing held two, mirrored, or reconciled. The console app (`3ds/`) had a Dropbox sign-in core (#619), a curl transport and save-archive access; it had no screens, no sync loop yet (#677, #671, #666, #624), no Google Drive, and no install: the installer (`src/gamefiles/`) needed Unix file calls the console lacks, and `HostOs::current()` had no value there. **Status on `d1d60e7`:** a second cloud can be recorded (`mirror.json`, `setup --mirror`, `sign-out --mirror`, `status` names it; X3); `game-files` installs from either cloud when one is recorded (X14) and `game-files publish --mirror` publishes to both (X13); `mirror::compare`, `tree`, `copy` and `reconcile` (X4, X11, X5, X6) are library code no command calls yet, so `pull` and `push` still use one cloud (X7, X8 in review); the `3ds` folder token exists (X15); the console has a Drive sign-in core (X19) and builds in CI (#622), but still has no install (X20, X21 in review) and no screens. The Azahar-Universal fork syncs saves through the `.aar` on whichever single service is chosen, and gets its games by hand.

Order and numbers: the table. Built on existing issues: the console's sync core (#620 and its slices #677, #671, #666), its screens (#624), its build (#622, held by #708), its TLS proof (#623), its release asset (#667), the fork's sign-in screens (#664, #670, #669) and the `.aar` link (#683). Not duplicated: #398 (Nextcloud and Drive on the console) keeps Nextcloud, after 1.0; its Drive half is X19.

| Step | Issue | Kind | What | Blocked by | Platform | Size | Done when |
|---|---|---|---|---|---|---|---|
| X1 | #709 | docs | ADR 0012 and the SPEC M22 draft: how saves and prepared game files live on two clouds (primary and secondary, reconcile rules, marks, pending, install fallback, the private-folder meaning); services guide, glossary, privacy, security | none | any | Medium | done (`docs/adr/0012-saves-and-installs-on-two-clouds.md`, `SPEC.md` M22 draft with no approval line, `docs/services.md`, `GLOSSARY.md`, `docs/PRIVACY.md`, `SECURITY.md`) |
| X2 | #710 | owner | approve M22 and answer O1 to O6 (Owner questions above) | #709 | any | Easy | done (O1-O3, O5-O6 answered 2026-12-15, M22 approved in `SPEC.md`; O4 answered 2026-12-18; O6 "In production" console check noted alongside X17/X28) |
| X3 | #711 | data-shape | the second cloud: `<config>/mirror.json`, `service::open_mirror`, `setup --mirror`, `sign-out --mirror`, `status` names it | #709 | any | Medium | `tests/mirror_config.rs`, `tests/cli_mirror_setup.rs` |
| X4 | #712 | pure-fn | `mirror::compare`: what to do with one game's two clouds (empty, in sync, seed, fast-forward, diverged) | #709 | any | Easy | `tests/mirror_compare.rs` |
| X11 | #713 | state | `mirror::tree`: `verify_tree` (byte for byte) and `copy_tree` (dry run, no deletes, never overwrites a different file, read-back verify) | #712 | any | Medium | `tests/mirror_tree.rs` |
| X5 | #714 | state | `mirror::copy::copy_entry`: copy one whole history entry between clouds, all or nothing; adds the `Machine` test helper | #712, #713 | any | Medium | `tests/mirror_copy.rs` |
| X6 | #715 | state | `mirror::reconcile::reconcile_game`: seed, fast-forward, or settle a divergence (newer wins, the other kept in history on both) | #714, #713 | any | Medium | `tests/mirror_reconcile.rs` |
| X7 | #716 | state | `mirror::run`: push to both, pull from either, the open-elsewhere mark on both, a cloud that was down remembered and caught up | #711, #715 | any | Medium | `tests/mirror_run.rs` |
| X8 | #717 | wiring | command line: `pull`, `push`, `checkpoint` use both clouds; `mirror status` and `mirror sync` (the status display) | #716 | any | Medium | `tests/cli_mirror_run.rs` |
| X9 | #718 | ui | panel and Decky: a row "Dropbox and Google Drive are in sync" or "... is behind" with Sync now | #717 | any | Medium | `tests/panel_mirror.rs`, `panel/src/mirror-row.dom.test.tsx`, `decky/test_main.py` |
| X10 | #719 | wiring | C interface and wrappers: `mirror_status`, `_sync`, `_off`, `_sign_in_start`, `_sign_in_finish` for phone apps | #717 | android | Medium | `tests/ffi_mirror.rs`, wrapper parity tests |
| X12 | #720 | wiring | `save-relay mirror verify` and `mirror copy` (dry run, no deletes, verified) | #717, #713 | any | Medium | `tests/cli_mirror_tree.rs` |
| X13 | #721 | wiring | `game-files publish --mirror`: a prepared game to both clouds, manifest last on each | #711, #713 | any | Medium | `tests/gamefiles_publish_mirrored.rs` |
| X14 | #722 | state | install from either: `gamefiles::mirror::MirrorSource` (per-request fallback, identity `mirror:<total>`), used when a second cloud is set up | #711 | any | Medium | `tests/gamefiles_mirror_source.rs` |
| X15 | #723 | data-shape | the `3ds` folder token (`HostOs::Threeds`) for `game-files/<app>/3ds/` | none | any | Easy | `tests/gamefiles_os_3ds.rs` |
| X16 | #724 | data-shape | `save-relay 3ds pack`: cut a CIA into pieces under the FAT32 limit and write `install.json` | #723 | any | Medium | `tests/threeds_pack.rs` |
| X17 | #725 | owner | sign in to Dropbox and Google Drive on the build desktop with a release build; name the folders to copy | #710, #711 | windows | Easy | `save-relay status` shows both |
| X18 | #726 | agent | the one-time copy of the existing save and game libraries into both private folders: dry run, copy, `mirror verify` byte for byte, no deletes | #720, #721, #725 | windows | Medium | the run's comment: `mirror verify` exit 0 |
| X19 | #727 | state | 3DS: Google Drive sign-in on the console (device code, `drive.file`, its own token file) | none | 3ds | Medium | `3ds/tests/drive_signin.rs` |
| X20 | #728 | state | 3DS: the install core: plan, free-space check, resumable verified pieces, install through a trait | #723 | 3ds | Medium | `3ds/tests/install.rs` |
| X21 | #729 | wiring | 3DS: the install target over the AM service and the SD free-space call (console only) | #728, #622, #708 | 3ds console | Medium | console CI build; owner's G13 |
| X22 | #730 | state | 3DS: the console's save sync on both clouds (push to both, pull from either) | #716, #727, #671, #666 | 3ds | Medium | done: `3ds/tests/sync_push.rs`, `3ds/tests/pull_staging.rs` and `clouds.json` unit tests |
| X23 | #731 | ui | 3DS: library list, source choice, install progress and resume, the second cloud in settings | #728, #730, #624 | 3ds | Medium | done (`3ds/tests/app.rs`, built in `threeds-console`, not run on a console) |
| X24 | #732 | fork | the Android fork: add the second cloud and show the mirror status on the Save sync screen | #719, #664, #670, #683 | android | Medium | merged on the fork's `master` (fork PR #68; follow-up PRs under T4); the fork's CI; the Galaxy Tab S12+ check owed under X27 |
| X25 | #733 | fork | the Android fork: install the 3DS library from either cloud into its games folder | #719, #721, #722, #683 | android | Medium | merged on the fork's `master` (fork PR #67; follow-up PRs under T4); the fork's CI; the Galaxy Tab S12+ check owed under X27 |
| X26 | #734 | wiring | acceptance tests A1 to A3 over two in-memory clouds | #716, #713, #721, #722, #723 | any | Medium | done (`tests/mirror_acceptance.rs`) |
| X27 | #735 | agent | agent-run device check on the Galaxy Tab S12+: saves and a game install from either cloud, one cloud blocked, resume, space, divergence | #732, #733, #734 | android | Medium | PASS or FAIL per check on the issue |
| X28 | #736 | owner | G13: the New 3DS XL installs a game from each cloud, resumes, pushes a save to both | #729, #731, #623, #667, #399 | 3ds | Medium | output on the issue |

**Cross-repo dependencies on Hangar** (Hangar installs from Dropbox or Google Drive on its own side, not built here): Hangar reads the same `game-files/<app-id>/<os>/manifest.json` layout this repo's installer reads, so a game published with X13 (`--mirror`) is installable by Hangar from either cloud; Hangar's catalog names the app ids and `<os>` folders (including `3ds` for the console and `android` for the fork) and must use the `3ds` token of X15; Hangar's two-cloud install should use `gamefiles::mirror::MirrorSource` (X14) through the C interface (X10) rather than its own fallback, so resume across clouds behaves the same everywhere. Nothing in this table edits Hangar.

#### Mirror acceptance checks (X26 to X28)

| Check | What must hold | Run by |
|---|---|---|
| A1 | saves survive either cloud going down and end byte for byte identical (`mirror verify`) | `tests/mirror_acceptance.rs` (X26, #734, done) |
| A2 | a library published to both installs from either alone, including a mid-download switch | `tests/mirror_acceptance.rs` (X26, #734, done) |
| A3 | the one-time copy is a dry run first, verified, and never deletes or overwrites | `tests/mirror_acceptance.rs` (X26, #734, done) |
| A4 | the real copy of the owner's libraries: `mirror verify` exit 0, a second copy copies nothing | agent, X18 |
| A5 | the Android fork pushes, pulls and installs with one cloud blocked, and resumes on the other | agent-run on the Galaxy Tab S12+, X27 |
| A6 | both clouds diverged while apart: the newer save wins, the older is in history on both and restorable | X7's test (host) and X27 (tablet) |
| A7 | the console installs a game from Dropbox and from Google Drive, resumes an interrupted install, refuses a game that does not fit | owner, G13 (X28) |
| A8 | a console save pushed to both clouds reaches Azahar on the tablet | owner, G12 and G13 |

### H: housekeeping for the Project Manager

| Step | What |
|---|---|
| H1 | done (#661, 2026-12-14): #26 (`feature:release`), #47 (`feature:services`), #72 (`feature:wrap`), #73 (`feature:panel`) and #238 (`feature:mac-build`) carry their `feature:` labels, #305 carries no `feature:mobile-bindings`, every open issue has a milestone, and open parents (#328, #433, #300, #341, #396) carry current child-status comments |
| H2 | done: #249 closed 2026-12-05 (its split issues #266-#268 are closed) |
| H3 | done: #325 is closed (part (a) is #309/#310, part (b) is #328, part (c) is outside this repo) |
| H4 | done (#661, 2026-12-14): #26's body drops `Uncharted-Universal #163` as open work and lists the full 1.0 blockers (`R1 #387`, `G1/G2 #287/#238`, `G5 #47`, `G6 #391`, `G8 #72`, `D1 #73`; iOS moved after 1.0) |
| H5 | `PIPELINE.md` Notes are current (audited 2026-12-09). `PEERS.md` "Imported code" now lists the ACNH-Universal hub ports too (#616, PR #681, train PR #706) |
| H6 | Changes go through a merged PR with a completed check; #327, #322 and #332 did not |
| H8 | Owner steps: register Dropbox port 28710 fallback redirect (#656, N9 — closed 2026-12-15), protect `main` (#657, K14 — closed 2026-12-15), create the `release` environment and the `v*` tag ruleset (#659, K2 — open), approve the drafted hub Must M23 in `SPEC.md` (N13 — approved 2026-12-22), and verify Google consent screen "In production" (#710 X2 closed 2026-12-18; Q6 console check noted alongside X17/X28) |
| H7 | R42: artifact retention is in place and written in `docs/code-map.md` § Tests and CI; watch cache growth |

## F-number index

F numbers are historical ids in issue titles. All are closed and released in rc.2 except the open gates in the last column. B1-B6 = #223-#228 (the audit's blockers, closed).

| Ids | Issues | What | Modules | Musts | Open |
|---|---|---|---|---|---|
| F01-F10 | #1-#10 | pure core | `glob`, `stamp`, `layout`, `platform`, `manifest`, `state`, `plan`, `retention`, `api`, `cli` (parse) | M1-M8 | - |
| F11-F15 | #11-#15 | local I/O and the in-memory server | `scan`, `remote`, `creds`, `local`, `webdav` (pure part) | M1-M6 | - |
| F16-F19 | #16-#19 | PROPFIND, the WebDAV client, the system credential store, safe transfers | `webdav`, `creds`, `transfer` | M1-M6 | - |
| F20, F21 | #20, #21 | pull, push, status, history, restore | `sync` | M1-M5 | - |
| F22-F26 | #22-#26 | the CLI end to end, integration tests, release binaries, the manifest guide, the 1.0 acceptance | `cli`, `tests/`, `release.yml`, `docs/manifest.md` | M1-M8 | #26 (G9) |
| F27-F35 | #27-#35 | service names, PKCE, sign-in URLs, tokens, Dropbox and Drive request and answer tables, the Drive guard, setup parsing | `service`, `oauth`, `dropbox`, `gdrive`, `gdrive::guard`, `cli` | M6, M9, M10 | - |
| F36-F46 | #37-#47 | the HTTP transport, `TokenSource`, the two fakes, the two backends, sign-in flows, the same suite on every service, the services guide, live round trips | `http`, `oauth`, `fake`, `dropbox`, `gdrive`, `service`, `docs/services.md`, `tests/live_services.rs` | M6, M9, M10 | #47 (G5) |
| F47 | #36 | the app registrations with Google and Dropbox | `clients` | M6, M10 | - |
| F48-F52 | #53-#57 | the open-elsewhere mark, `Held`, `--anyway`, `where`, parsing of the new commands | `presence`, `plan`, `api`, `layout`, `sync`, `cli` | M11 | - |
| F53-F59 | #58-#64 | VDF, Steam facts, the ludusavi data, pending choices, `wrap`, `install-wrap` | `steam::vdf`, `steam`, `ludusavi`, `pending`, `wrap`, `steam::launch` | M12, M13 | - |
| F60, F61 | #65, #66 | save cards, and cards travelling with entries | `card`, `transfer`, `scan`, `sync` | M14 | - |
| F62-F64 | #67-#69 | the panel front end, `save-relay panel`, the Decky plugin | `panel/`, `panel`, `decky/` | M15 | - |
| F65-F68 | #70-#73 | M11-M14 integration tests, docs, device checks, the panel's design pass | `tests/`, `docs/wrap.md`, `docs/panel.md` | M11-M15 | #72 (G8), #73 (D1) |
| F69 | #48 | manifest `saves_from: "launcher"` | `manifest`, `cli` | M7 | - |
| F70 | #49 | Android and iOS library builds with the C interface | `ffi`, `include/save_relay.h` | M18; Android (Must) | - |
| F71 | #205 | the first release candidate | `Cargo.toml`, `release.yml` | M8 | - |
| F72-F78 | #207-#213 | Steam Cloud answers and their cache, `steam-games`, `install-wrap --no-steam-cloud`, `launch-option`, the Add games view, its tests and docs | `steam::cloud`, `cli`, `api`, `steam::launch`, `panel`, `panel/`, `decky/` | M16 | #212 (G7) |
| F79-F85 | #242-#248 | the audit's should-fix items S1-S13 | `sync`, `wrap`, `ludusavi`, `cli`, `decky/`, `http`, `dropbox`, `gdrive`, `transfer`, `plan`, workflows | M1-M3, M5, M7-M9, M11-M13, M15 | - |
| F86 | #249 (split into #266, #267, #268) | panel token and API surface, in-flight restore state, Game Mode B and D-pad, `install-wrap` edge cases (S14-S17) | `panel`, `panel/`, `decky/`, `steam::launch` | M13, M15 | #249 (P8, H2) |
| F87 | #250 (split into #269-#272) | the audit's Minor list | various | various | - |
| F88 | #238 | the supported macOS build | `release.yml`, `README.md` | M17 | #238 (G2) |
| F89 | #254 | Android and iOS bindings with platform browser sign-in | `bindings/`, `ffi`, `oauth` | M18; Android (Must) | - |
| F90 | #280 | the slow-upload test flake on macOS, closed by #284 | `tests/` | - | - |
| F91 | #287 | Apple signing secrets and a Mac round trip | - | M17 | #287 (G1) |
| F92 | #288 | the iOS library as a release asset | `release.yml` | M18 | - |
| F93 | #289 | the iOS device round trip | `bindings/ios/example/` | M18 | #289 (G3) |

## Mac, PC and Linux (R04)

| Platform | Save sync | Installer | Release asset | Open risk |
|---|---|---|---|---|
| Linux x86_64 (SteamOS handhelds) | implemented, tested (CI `rust`, `integration` with real Nextcloud), released rc.2 | implemented and fake-tested on `main` (#331): C interface, engine and the desktop `save-relay game-files` command (Q4, P1); not released | static musl binary; Decky zip | Game Mode may have no unlocked Secret Service and may show no browser (code flows are the default there); the musl binary and the Decky plugin have build-only automation; Proton saves kept in the registry are not covered; no aarch64 build |
| Windows x86_64 (desktop) | implemented, tested (CI `rust`, `integration` with rclone), released rc.2 | as Linux | unsigned `.exe`, unsigned by owner decision for 1.0; the README covers SmartScreen (Q6) | names that cannot exist on Windows are an `io` error, not a skip; no arm64 build |
| macOS arm64 | implemented, tested (CI `rust`, `integration` with rclone), released rc.2 unsigned | as Linux | arm64 CLI only by owner decision (Q5); no library asset and no Intel build for 1.0 | signing has not started (G1); `install-wrap` and the Steam-running check are untried on a Mac; the release build sets `MACOSX_DEPLOYMENT_TARGET` 11.0 |
| iOS arm64 (after 1.0 since 2026-12-05) | implemented; tested on desktop hosts only | Swift wrapper on `main` (#331), tested on desktop hosts only; blocking download does not fit background transfers; the verify-and-publish entry point is P2a (Q8) | device static library zip in rc.2; no simulator slice or XCFramework | no device run (G3, G4); the release build sets `IPHONEOS_DEPLOYMENT_TARGET` 15.0 |
| Android arm64 | implemented; desktop-host tests, JVM tests and a harness APK build in CI; one agent run of the harness on the tablet (#484) | the Kotlin calls and `GameFilesWorker` on `main`, the job and service (#513, PR #646, merged 2026-12-09 in train PR #643); the installer's 1.0 reference consumer (Q2); the legacy ACNH layout is read in place (Q10) | a release asset (`.aar` or `.so`) is required for 1.0 (P5); none today | no owner device gate; the release `.aar` declares minimum API 29 (`docs/android.md`) while CI's check builds still link for 24; a reference host and file credential store ship in the wrapper (#347) |

What differs per OS lives in `platform` (folders), `creds::KeyringStore` (Secret Service, Credential Manager, Keychain; never exercised in CI), the file-system edge of `scan` and `transfer`, signal handling in `wrap`. The browser is opened with `xdg-open`, `rundll32 url.dll,FileProtocolHandler` or `open`, with no shell. `install-wrap` edits `localconfig.vdf`, which Steam rewrites while it runs, so it refuses then and keeps a dated backup. The Decky plugin is Linux Game Mode only; `save-relay panel` runs on all three desktops. Mobile builds leave out the `http` and `keyring` features: the app supplies transport, credential store and browser session through callbacks.

## Known risks

Verified security and correctness findings with no issue of their own. Each is a step above or needs one.

| K | Risk | Where | Step |
|---|---|---|---|
| K1 | Before #331, the interim downloader on `main` was exported over the C ABI and broke `docs/assets.md`: it renamed over existing files, had no symlink or containment guard, accepted a 200 answer to a range request, read an unbounded body, and used 4 MiB chunks against a 1 MiB contract. #331 (merged 2026-11-25) routes both functions through the new engine, which refuses to overwrite a mismatching file (`destination_conflict`); not device-verified. It was never released. The two C functions stay only as deprecated compatibility wrappers on the new engine, removed after 1.0 (Q7) | `src/game_files.rs`, `include/save_relay.h` | P1 before R1 |
| K2 | `release.yml` passes the OAuth and signing secrets to pull-request and manual runs with no environment gate; a branch that edits the workflow can read them. Today that exposes the two Google secrets; it gets worse the moment G1 adds Apple's (owner `release` environment and `v*` tag ruleset tracked in #659, open) | `.github/workflows/release.yml` | P5 before G1; H8 (#659) |
| K3 | A tag ships an unsigned Mac binary with only a warning; nothing stops `v1.0.0` doing the same | `scripts/macos-sign.sh` | P5 |
| K4 | Symlinks were skipped silently on upload and followed on download. Fixed by PR #456 (#436, merged 2026-12-07): both ways treat them the same | `src/scan.rs`, `src/transfer.rs` | P9 |
| K5 | Backend reads were unbounded in memory, and whole files were held in memory, so a save over 256 MiB could not upload. Fixed by PR #419 (#380 K5, merged 2026-12-06): every backend read is bounded and saves stream both ways; over the C interface a Nextcloud save is still capped at 256 MiB (the app's transport cannot stream) | `src/http.rs`, backends | P9 |
| K6 | A pull replaced local saves with no local safety copy and no guard against the game writing during the pull. Fixed by PR #453 (#437) for a pull and PR #566 (#459) for a restore: a safety copy first, and a refusal while the game writes. Also fixed: a file the game creates or rewrites during the pull (#458, PR #572, merged 2026-12-09) | `src/transfer.rs` | P9 |
| K7 | No local lock: CLI, panel, wrap and the C interface could sync one game at once. Fixed by PR #463 (#438): one OS file lock per game | `src/sync.rs`, `src/ffi.rs` | P9 |
| K8 | Secrets were not zeroed; a rotated refresh token was stored only at command end and a failed store was ignored through the C interface. Fixed by PR #418 (#380 K8, merged 2026-12-06): a rotated token is stored when it is issued, a failed store is `token_not_stored`, and secrets are wiped | `src/creds.rs`, `src/oauth.rs`, `src/ffi.rs` | P9 |
| K9 | The panel serves its token on an unauthenticated page and sends no anti-framing headers | `src/panel.rs` | P8 |
| K10 | The Decky backend accepts commands and flags the panel audit removed | `decky/main.py` | P8 |
| K11 | Every stored format is "equals 1 or fail"; nothing tests that a newer build reads what rc.2 wrote; manifest format 2 is already rejected by rc.2 | `src/state.rs`, `src/manifest.rs` | P7 |
| K12 | A pull through the C interface writes a mark that never expires; a phone has no play-anyway and may be ended before it pushes | `src/presence.rs`, `src/ffi.rs` | P4 (rule: Q11) |
| K13 | The save-sync C interface has no version or struct-size negotiation (the interface version call and the compatibility rule exist, #377); struct layouts and wrapper mirrors are tested on the desktop (`tests/ffi_header.rs`, `tests/ffi_bindings.rs`); no run on a mobile target; Miri and AddressSanitizer over `src/ffi.rs`, `src/gamefiles/fsx.rs` and two ffi test files are run by `memcheck` (#618, PR #648, merged 2026-12-09 in train PR #643); the other `unsafe` modules are not covered | `src/ffi.rs`, `bindings/` | P3, P7 |
| K14 | Cancelled `main` checks are fixed (#376: a push to `main` is never cancelled); `main` protected by the owner on 2026-12-15 (#657, closed; H8); the tag workflow checks that the tagged commit has a green check; the release dry run also runs on pushes to `main` (R3, #615) | `.github/workflows/check.yml` | P6, P5, H8 |
| K15 | WebDAV over plain `http://` sends the app password with only a text warning; a self-hosted server with a private CA cannot connect over HTTPS (bundled roots only); undocumented | `src/webdav.rs`, `src/http.rs` | P10 documents; After 1.0 A6 |
| K16 | No dependency audit, no update bot, floating toolchain, unverified CI downloads | workflows | P6 |
| K17 | Releases carry only `SHA256SUMS`: no signature or provenance; no licences inside the assets | `release.yml` | P5; After 1.0 A7 |
| K18 | A full cloud account had no error code and the installer no free-space check; multi-GB game files sit in each player's own account. Since #371: `storage_full` before a file is fetched on a device without room, and `account_full` on an upload where the service says so (Dropbox `insufficient_space`, WebDAV 507, Drive `storageQuotaExceeded`). Left: no service is asked for its free space before an upload | backends, installer | P2 (#371) |
| K19 | Removing the binary or the Decky plugin leaves Steam launch options pointing at a missing program; `localconfig.vdf` backups are never pruned | `src/steam/launch.rs` | P10 documents; #383 (uninstall and backup pruning, done) |
| K20 | `sign-out` deletes local tokens but does not revoke them at the provider | `src/cli.rs` | After 1.0 A8 |
| K21 | Mobile sign-in uses the desktop Google client and a loopback redirect; how an iPhone receives the redirect is undocumented and unrun; Android has a reference host and file credential store (#347) but no keystore-backed one | `src/clients.rs`, `bindings/` | G4, P10 |
| K23 | The Windows binary is unsigned by owner decision for 1.0: SmartScreen warns on first run | `release.yml`, `README.md` | P10 (README note); signing After 1.0, A7 |
| K22 | A source build needs a second repository (`craft-libs`, pinned by commit) and, for Drive, build-time Google secrets it does not have | `Cargo.toml`, `src/clients.rs` | R1 (consumers pin release assets) |

Statements removed from the earlier roadmap because no evidence backs them: "Dropbox works according to the owner" (#47 has no owner run) and the Android 15 device verification in `docs/android.md` (P10).

## After 1.0

| A | Item | Issue |
|---|---|---|
| A1 | Remove the two deprecated #324 C functions kept as compatibility wrappers in 1.0 (Q7) | no issue yet |
| A2 | 3DS after 1.0 (owner rulings 2026-12-05): desktop Azahar, other forks, Nextcloud on the console (Drive on the console is in 1.0, X19), an SD-card route if ever wanted, cartridge saves and the secure value, background sync on the console | #397, #395, #398 |
| A3 | craft-launcher reuses `decky/` | #292 |
| A4 | Linux cloud-build hosting outside this repo | #325 part (c) (closed) |
| A5 | iOS simulator slice and XCFramework; Intel Mac, Linux aarch64 and Windows arm64 binaries; a Mac library asset | no issue yet |
| A6 | A private CA or the system trust store for self-hosted Nextcloud | no issue yet |
| A7 | Signed checksums and build provenance; Windows signing (unsigned for 1.0 by owner decision, Q6) | no issue yet |
| A8 | Revoke tokens at the provider on sign-out | #638 |
| A9 | One sign-in shared by several thin apps on a phone (account, device name, root) | no issue yet |
| A10 | Observability: a persistent log, a log hook in the C interface, installer progress by callback | no issue yet |
| A11 | Slots in the panel | #636 |
| A12 | Installer: small-file parallelism, network-policy guidance (metered, Wi-Fi only) | no issue yet |
| A13 | Refactors with no behaviour change: a structured HTTP status in `Error` instead of message prefixes (first piece: #634, reading a status after a known prefix); one shared retry and refresh layer for the three providers, with `Retry-After` on WebDAV (#640; #635 parses a `Content-Range`); `Remote` without Drive- and WebDAV-specific hooks; `cli.rs` split (#639: `src/cli/parse.rs`); the mobile library without wrap, panel, Steam, ludusavi and the fakes; `Transport` and `Remote` with cancel, progress and `Send` for uploads and parallel chunks; the injected environment used everywhere instead of `std::env` | #634, #635, #639, #640; the rest no issue yet |
| A14 | The panel's views on Android and iOS; moving saves between services; more services (OneDrive, S3); upload only changed files (#631: `SaveSet::changed_since`); Nextcloud chunked upload (done, #445); `save-relay forget <game>` (#637); a parser for a repair set-aside name (#632); pruning old conflict backups; registry saves for wrapped games (#633 parses one Windows registry value line); launchers other than Steam | #631, #632, #633, #637; the rest no issue yet |
| A15 | iOS (owner ruling 2026-12-05, "Move iOS to after 1.0"): the iOS verify-and-publish entry point, the iPhone round trip, iPhone sign-in, iOS installer acceptance, the Keychain store | #370, #289, #401, #402, #343 |
| A16 | The save manager app: save-relay's own small Android app for games without built-in sync, later part of Hangar | #403 |
| A17 | ACNH ports kept for after 1.0 (2026-12-07): hub fleet reports (#530; built, host-tested) and a size and mtime index (#531); the iOS lifecycle helper (#494); a public callback transport (#495; built, `http::CallbackTransport`); a Java twin of the Kotlin wrapper (#507); a safety copy before a game-file update (#496; its first piece, `src/safety.rs`, #597, merged 2026-12-09 in train PR #609); an optional read-only install (#497; its first piece, `gamefiles::readonly`, #598, merged 2026-12-09, nothing calls it yet); publishing into a locally synced folder (#508; its first piece, `gamefiles::swap`, #599, merged 2026-12-09, nothing calls it yet); hub pairing v3 where the hub answers first (#542; built, host-tested) | #530, #531, #494, #495, #507, #496, #497, #508, #542, #597, #598, #599 |

Closed and not pending: #240 (save slots, released in rc.1) and #295 (local writes use `craft-atomic`).

## Open-source pieces

| Project | License | Use |
|---|---|---|
| mtkennerly/ludusavi | MIT | learn its wrap flow, conflict check and retention; small imported pieces are recorded in `NOTICE` |
| mtkennerly/ludusavi-manifest | MIT | its data file for wrapped Steam games, downloaded with its ETag and cached, never bundled |
| saphyr-rs/serde-saphyr | MIT / Apache-2.0 | YAML reader for that data |
| craft-libs (`craft-atomic`) | `Cargo.toml` and `NOTICE` say MIT OR Apache-2.0; the repository's detected licence is Apache-2.0 only | atomic local writes; a git dependency pinned by commit, so a source build fetches a second repository |
| windows-sys | MIT / Apache-2.0 | the Windows Documents folder (`src/platform.rs`) |
| algesten/ureq + rustls (`ring`) | MIT / Apache-2.0, ISC | the HTTP client behind feature `http`; a build machine needs a C compiler |
| open-source-cooperative/keyring-rs | MIT / Apache-2.0 | the credential store behind feature `keyring` |
| rust-random/getrandom; RustCrypto `sha2`; `serde`, `serde_json`; `quick-xml` | MIT / Apache-2.0; MIT | PKCE randomness, hashes, JSON, PROPFIND |
| `caseless`, `unicode-normalization` (added by #331) | MIT / Apache-2.0 | installer path comparison |
| `zeroize`, `md-5`, `rustix` (Unix) | MIT / Apache-2.0 | wiping secrets (K8); Drive's `md5Checksum` on the publisher's upload; handle-relative no-follow file operations in the installer |
| `mdns-sd`; `chacha20poly1305`, `hkdf`, `hmac`, `poly1305`, `sha2` 0.11 (RustCrypto); `curve25519-dalek` | Apache-2.0 OR MIT; MIT / Apache-2.0; BSD-3-Clause | the home-network hub (feature `hub`): mDNS discovery, the sealed channel and the pairing exchange; ported from ACNH-Universal (`NOTICE`) |
| SteamDeckHomebrew decky-loader | GPL-2.0, host, used not linked | runs the Game Mode panel |
| @decky/ui, @decky/api; @decky/rollup | LGPL-2.1; BSD-3-Clause | the Decky plugin and its build |
| React 18, Vite, vitest, TypeScript, `qrcode` | MIT; Apache-2.0 (TypeScript) | the panel |
| rclone | MIT | learn its WebDAV, Drive and Dropbox behaviour; `rclone serve webdav` is the CI test server on Windows and macOS |
| nextcloud/docker | AGPL-3.0, server, used not linked | the CI test server on Linux |
| starship (signing script) | ISC | `scripts/macos-sign.sh` is adapted from it |
| Dropbox API v2, Google Drive v3, their OAuth | the services' terms | called over HTTPS with our own request builders, no SDK |
| libretro/RetroArch | GPL-3.0 | ideas only |
| zdyloves/game-save-sync-webdav, sparksquidremain/game-save-cloud-sync | MIT | learn; reviewed weekly (`PEERS.md`) |

## Development stages

1. Pure core (F01-F10). Done.
2. Local I/O and fakes (F11-F15). Done.
3. The server: PROPFIND, WebDAV client, credential store, safe transfers (F16-F19). Done.
4. The engine: pull, push, conflict, offline, status, history, restore (F20, F21). Done.
5. The tool: CLI, integration tests on three OSes, release binaries, manifest guide (F22-F25). Done.
6. The other two services (F27-F47). Done, except the live acceptance (G5).
7. Mark, wrap, cards, panel, Add games, audit hardening, Mac and mobile builds (F48-F93). Done, except the owner gates G1-G8 and the design pass D1.
8. The installer, the publisher, the steps P1-P13, the 1.0 3DS steps (T1-T17), the hub and phone steps (N) and the two-cloud steps (X), then the gate release candidate (R1, #387; rc.3 was cut early by #338). In progress: all in-repo `save-relay` implementation and docs issues for P, T, N and X are done; remaining open items are owner approvals/settings, device checks, library copy X18 and Azahar-Universal fork steps (T4, X24, X25).
9. Owner gates G1-G7 and G10-G12 against the release candidate.
10. **Design pass** (R04; D1, #73): the last stage before 1.0. Save Relay has a screen, the panel, in Game Mode and in the browser, so the pass is not skipped.
11. 1.0 acceptance (G8, #72; G9, #26) and the `v1.0.0` tag (F1, F2).
