# save-relay-3ds

The Nintendo 3DS console app (`save-relay-3ds`, #341, #624, #667, #731): save-relay's Wi-Fi homebrew app for the New 3DS XL, talking directly to Dropbox and Google Drive over libcurl + mbedTLS with a two-screen text UI (`50x30` top, `40x30` bottom). Design: `docs/adr/0005-3ds-direct-to-dropbox.md` (PR #369) and `docs/3ds.md`.

**Status:** Host-tested (`cargo test --manifest-path 3ds/Cargo.toml`), CI-compiled for `armv6k-nintendo-3ds` (`threeds-console` job), and shipped in releases as `save-relay-3ds-<version>.zip` (#667). **It has not been run on a real 3DS console.**

## Install on the console

1. Your console must already run homebrew (the Homebrew Launcher). This project does not explain how to hack a console; see [https://3ds.hacks.guide/](https://3ds.hacks.guide/).
2. Download `save-relay-3ds-<version>.zip` from the GitHub release, check its hash against `SHA256SUMS`, and unzip it.
3. Power the console off, take out the SD card, and copy `save-relay.3dsx` from the unzipped `save-relay-3ds` folder to `3ds/save-relay/save-relay.3dsx` on the SD card (create the `3ds` and `save-relay` folders if they are missing). Put the SD card back into the console.
4. Power the console on with Wi-Fi connected, open the Homebrew Launcher, and start `save-relay`. Press `L` or `R` to open **Settings**, pick **Dropbox** or **Google Drive**, and press `A` to start sign-in:
   - **Dropbox:** scan the QR code or open the shown link on your phone, approve access to the save-relay App folder, press `Y` on the console to type the authorization code (masked with `*`), and press `A` to finish.
   - **Google Drive:** open `https://www.google.com/device` on your phone, enter the short user code shown on the top screen, approve `drive.file` access, and press `A` on the console to finish.
5. **Where things live and how to sign out:** the app stores each cloud's refresh token as a plain file on the FAT32 SD card at `sdmc:/3ds/save-relay/dropbox.token` and `sdmc:/3ds/save-relay/gdrive.token`, cloud selection in `sdmc:/3ds/save-relay/clouds.json` (which never holds tokens), and local sync state under `sdmc:/3ds/save-relay/config` and `sdmc:/3ds/save-relay/data` (`src/app.rs`). Anyone with the SD card can read those token files. To sign out, open **Settings**, select the cloud, and press `X` — or delete `sdmc:/3ds/save-relay/dropbox.token` and `sdmc:/3ds/save-relay/gdrive.token` on the SD card — and remove save-relay from Dropbox's connected apps page (`https://www.dropbox.com/account/connected_apps`) and Google's third-party access page (`https://myaccount.google.com/`).

**What this app does not do:** there is no SD-card transfer route to move saves to other devices by copying files, no Nextcloud on the console (Dropbox and Google Drive only), and no physical cartridge saves (digital SD-installed titles only).

## Parts

| Part | What it does | Builds on |
|---|---|---|
| `src/seen.rs` | When each title's save last changed, from the hash the app last saw and when (`data/3ds-save-seen.json`): the console's time in the conflict rule (#850). | host and console |
| `src/app.rs` | Host-testable state machine and pure screen renderer (`50x30` top screen, `40x30` bottom screen, zero `ctru` calls) for the **Titles** list (skip-listed titles greyed with reason, per-title `last pushed` / `last pulled` / `device` / comparison state, single-title Push and Pull, `"kept the other copy, restore it from <backup>"` conflict notice, cancel leaving zero partial save), the **Library** game installer (#731, X23: published games across one or two clouds even when one cloud is down, SD free space, `needs <n> MB free`, source picker `either` / `Dropbox` / `Google Drive`, piece progress, `B` cancel, and `Resume` showing bytes already on card), and **Settings** (Dropbox PKCE sign-in with `*`-masked code entry, Google Drive device-code sign-in, sign-out, `clouds.json`, and `Dropbox + Google Drive: in sync` / `<cloud> behind (<n>)` mirror status). Never shows or logs tokens, codes, verifiers, or save/game bytes. | host and console |
| `src/ui.rs`, `src/main.rs` | Console-only input and dual-screen `ctru-rs` (`Console`, `Gfx`, `Hid`, `Apt`, `Soc`, `RomFS`, `SoftwareKeyboard`) shell driving `app::App` over `CurlTransport`, `CtrConsole`, and `CtrTarget` (#624, #731). Compiled in CI's `threeds-console` job and release workflow; not run on a real 3DS console. | console only |
| `src/http.rs` | `CurlTransport`: save-relay's `http::Transport` over libcurl and mbedTLS, so the Dropbox and Google Drive backends run on the console unchanged. Certificate and host-name checks are always on, with nothing to turn them off. The CA bundle comes from the app's romfs first, then `sdmc:/config/ssl/cacert.pem`. No redirects are followed. A transfer that stalls for 60 s ends as unreachable, `max_response_bytes` is enforced, buffered response bodies wipe outgrown and failed buffers (`WipingBuf`, K8, #780), `send_to` streams 2xx chunks straight to a writer (#780), and `probe_tls` inspects a fresh verified TLS 1.2+ handshake's protocol version and leaf certificate subject without capturing headers or bodies (#623). | host and console |
| `src/tls_proof.rs`, `src/bin/tls_proof.rs` | Standalone console TLS proof (`save-relay-tls-proof.3dsx`, #623): verifies an unauthenticated TLS 1.2+ handshake to `api.dropboxapi.com`, `content.dropboxapi.com`, `oauth2.googleapis.com` and `www.googleapis.com` (each report line's label shows which one failed) and confirms `https://wrong.host.badssl.com/` and `https://expired.badssl.com/` are refused by TLS verification, displaying the report and writing `sdmc:/save-relay-tls-proof.txt` with zero tokens or secrets. See `docs/3ds.md` ("TLS proof") for the owner's run steps. | host and console |
| `src/signin.rs` | Dropbox OAuth 2.0 (PKCE) sign-in with no browser (#619): `start` / `start_with_client` / `start_from_bytes` built on `save_relay::oauth` (`DROPBOX`, no `redirect_uri`, `token_access_type=offline`), pure `qr_payload` and `short_link` helpers (no QR rendering crate and no URL shortener), `finish` over any `Transport`, and `TokenStore` for atomic refresh-token storage on the SD card (`0600` on Unix hosts; FAT32 has no modes). Never logs codes, verifiers, or tokens. | host and console |
| `src/drive_signin.rs` | Google Drive device-code sign-in with no browser (X19, the Drive half of #398): `start` over `save_relay::oauth::start_code` (`GOOGLE`, the `GOOGLE_DEVICE` client, `drive.file` scope only) shows the short code and the page for a phone, `finish` polls with `finish_code_with_sleep` until the person approved and stores the refresh token alone through `signin::TokenStore` at `sdmc:/3ds/save-relay/gdrive.token`, beside, never inside, the Dropbox file. An expired session, a refusal, or a reply without a refresh token writes no file. Never logs a code or token. | host and console |
| `src/ctr_fs.rs`, `src/ctr_fs/ffi.rs` | `CtrArchive`: a title's SD save data or an extdata archive through the FS service, implementing `sync::SaveArchive`; `CtrConsole` opens a title's archives. It can list, read, write (creating folders as needed), delete and commit. Commit also clears the title's secure value so the game accepts the save. | console only |
| `src/sync.rs` | The console's sync core (#677, #671, #620, #730, T12 & X22): `SaveArchive`, `Console`, `MemConsole`, `collect_title_set`, `TitleArchives`, `pull_title`, `push_title`, `pull_title_mirrored`, `push_title_mirrored`, `retry_title_pending`, and `CloudsSettings` (`sdmc:/3ds/save-relay/clouds.json`, never holding tokens). Settles conflicts through `threeds::tie::resolve_conflict` with the loser kept, commits modified archives once with full rollback on failure, and refuses skip-listed titles first. | host and console |
| `src/skip.rs` | Titles never synced, each with the reason the app shows. | host and console |
| `src/install.rs` | The console's install core (X20, X21, #728): `plan` reads a published game's `install.json` (X16) and checks the installed version and the SD card's room (`download_bytes + install_bytes + FREE_MARGIN`); `install` downloads each piece resumably from a `GameSource` (either cloud, or a `MirrorSource`), checks its SHA-256, then streams the pieces in order into an `InstallTarget` and deletes them. Host-tested; not run on a real console. | host and console |
| `src/ctr_am.rs`, `src/ctr_am/cia.rs` | The console's install target (X21, #729), console only like `ctr_fs`: `CtrTarget` implements `InstallTarget` over libctru's AM service (SD installs only) and `FSUSER_GetSdmcArchiveResource` for free space. `cia.rs` (host-tested, re-exporting `save_relay::threeds::cia`, #778) reads a CIA's own title id from its start so a CIA that is not the named title is refused before anything is installed. Compiled in CI; not run on a real console. | console only |

Most of the platform layer is adapted from [dwalker109/cloudpoint](https://github.com/dwalker109/cloudpoint) (MIT) at commit `51a71d61b107fa92ed014f0b05f8a7c006f7f851`. Each file's header says what came from where and what changed. The licence is in the root `NOTICE`. Cloudpoint's private `chunktree` dependency is not used.

## Screens and controls

Top screen (`400x240`, `50x30` characters) shows lists, status details, sign-in links/codes, and sync/install progress; bottom screen (`320x240`, `40x30` characters) shows context actions and notices. Wi-Fi only; no background sync.

- **Global:** `L` / `R` switches between **Titles**, **Library**, and **Settings**; `START` exits.
- **Titles (#624):** `Up` / `Down` selects a title (skip-listed titles appear as `[skip] <name> (unavailable)` with their reason); `A` or `X` pushes the selected title; `Y` pulls the selected title; `SELECT` refreshes cloud status; `B` during transfer cancels cleanly before commit so no partial save is ever left behind. When both sides changed, `threeds::tie` keeps the newer copy and shows `Both sides changed: kept the other copy, restore it from <backup entry>`. The console keeps no time for a save, so the console's copy counts as newer only when the app saw the old save after the other push (`src/seen.rs`, `docs/3ds.md`); open the app before playing for that.
- **Library (#731, X23):** Lists published games (`game-files/<app>/3ds/manifest.json` + `files/install.json`) across connected clouds (still loading from the reachable cloud if the other is down), showing size, SD free space, and `installed` / `update available` / `not installed` / `[disabled] needs <n> MB free`. `X` (or `Left` / `Right`) picks `Source: either` (default `MirrorSource` fallback), `Dropbox`, or `Google Drive`; `A` installs or resumes (`Resume (<bytes> on card)` when partial or verified pieces exist in SD staging); `B` cancels at a piece boundary while keeping verified pieces on the card.
- **Settings (#624, #731):** `Up` / `Down` picks **Dropbox** or **Google Drive**; `A` starts no-browser sign-in (`Y` opens the software keyboard for Dropbox's PKCE code, masked with `*` on screen; `A` polls Google's device-code endpoint after phone approval); `X` signs out (deleting `dropbox.token` or `gdrive.token` and updating `sdmc:/3ds/save-relay/clouds.json`); `Y` switches the primary cloud when both are signed in; `SELECT` catches up a behind cloud (`Dropbox + Google Drive: in sync` or `<cloud> behind (<n>)`).

## Build

**Host** (Linux or macOS, no devkitPro): tests the state machine and dual-screen renderer (`tests/app.rs`), the transport against local HTTP and TLS servers (`tests/tls_proof.rs`), the no-browser Dropbox and Google Drive sign-ins against the fakes, the install core, the sync core, and the skip list.

```
cargo test --manifest-path 3ds/Cargo.toml
cargo clippy --manifest-path 3ds/Cargo.toml --all-targets -- -D warnings
```

Host TLS linkage (#780):
- **Linux:** `curl-sys` links the system `libcurl` when `pkg-config` and `libcurl4-openssl-dev` are installed; otherwise it compiles its bundled `libcurl` with TLS enabled (`curl-sys/ssl`, gated on `target_os = "linux"`) against OpenSSL (`libssl-dev`).
- **macOS:** `curl-sys` links the system `libcurl` (`/usr/lib/libcurl.dylib`), with no OpenSSL headers needed.

This crate is its own workspace, so the root crate's `cargo build`, `cargo test` and clippy never build it. CI's `threeds-host` job runs these commands, plus `cargo fmt --check`, on Linux and macOS on every pull request and push to `main` (#614).

**Console** (`armv6k-nintendo-3ds`): built in CI by `.github/workflows/check.yml` (`threeds-console`) and `.github/workflows/release.yml` (`threeds`, #667), in the `devkitpro/devkitarm:20260610` container with the `3ds-curl`, `3ds-mbedtls` and `3ds-zlib` portlibs. Rust is `nightly-2026-10-19` with `rust-src` (job env `NIGHTLY`) and `cargo-3ds` is pinned to 0.1.5 (job env `CARGO_3DS_VERSION`); `.cargo/config.toml` holds devkitPro's linker and pkg-config settings. Cloudpoint's `libz-sys` stand-in, which links devkitPro's zlib and breaks host builds, lives in `patches/libz-sys/` and is applied only by the CI command line, run from `3ds/` so `.cargo/config.toml` is read from there too:

```
cargo 3ds build --release --config 'patch.crates-io.libz-sys.path="patches/libz-sys"'
```

The image tag, the nightly and the `cargo-3ds` version are raised by hand, in `check.yml`, `release.yml` and here; Dependabot does not track them. `ctru-rs`'s own dependencies (`pthread-3ds`, `shim-3ds`) ask for `ctru-sys` from the upstream default branch, which moves past the pin, and two packages with `links = "ctru"` cannot coexist, so every request for it from rust3ds/ctru-rs is redirected to the pinned copy in `patches/ctru-sys/` (rust3ds/ctru-rs at the same commit, Zlib licence); see the comment in `Cargo.toml`. `check.yml` uploads `save-relay-3ds.3dsx` and `save-relay-tls-proof.3dsx` (#623) as CI artifacts (kept 14 days), and `release.yml` packages `save-relay-3ds/save-relay.3dsx` alongside `LICENSE` and `NOTICE` in `save-relay-3ds-<version>.zip` (#667). **Neither `.3dsx` has been run on a real console yet.** Running `save-relay-tls-proof.3dsx` on a real New 3DS XL (`docs/3ds.md`, "TLS proof") is #341's first hardware check.

## Not here

`romfs/cacert.pem` is curl's published Mozilla bundle from https://curl.se/ca/cacert.pem, dated Thu Dec 3 04:12:02 2026 GMT, SHA-256 `e356a5219f234da64b8589947e3a6f1ed9fc0906358c8d354d804bf3c0ff2f12`; `check_cacert.py` fails CI when it is older than a year.

- **DaeMoon** ([mirusu400/DaeMoon](https://github.com/mirusu400/DaeMoon), MIT, C11) is a reference only. Its QR and device-code pairing screens (`qr_scan.c` and the code-entry UI) and its console notes (a 256 KiB stack for a curl + mbedTLS handshake, and streaming because the heap is small) shape the sign-in screen, which has no peer to copy: no project does Dropbox PKCE on a 3DS. Its code comes in only if the console app is written in C. The peer search recommends Rust on rust3ds, with Cloudpoint as the template.
- **GPL code** (Checkpoint, JKSM, Citrahold, 3DavSync, GameSync) is learn-only here: save-relay is MIT.

No game data, ever: no game files, saves from real games, keys or dumps in this folder, its tests or its logs.
