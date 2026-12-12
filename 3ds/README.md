# save-relay-3ds

The 3DS console app's platform layer (#341): what the New 3DS XL's Wi-Fi homebrew app needs below save-relay's engine. It is not the app yet. It has no screens and no sync loop yet. Design: `docs/adr/0005-3ds-direct-to-dropbox.md` (PR #369) and `docs/3ds.md`.

| Part | What it does | Builds on |
|---|---|---|
| `src/http.rs` | `CurlTransport`: save-relay's `http::Transport` over libcurl and mbedTLS, so the Dropbox and Google Drive backends run on the console unchanged. Certificate and host-name checks are always on, with nothing to turn them off. The CA bundle comes from the app's romfs first, then `sdmc:/config/ssl/cacert.pem`. No redirects are followed. A transfer that stalls for 60 s ends as unreachable, `max_response_bytes` is enforced, buffered response bodies wipe outgrown and failed buffers (`WipingBuf`, K8, #780), and `send_to` streams 2xx chunks straight to a writer (#780). | host and console |
| `src/signin.rs` | Dropbox OAuth 2.0 (PKCE) sign-in with no browser (#619): `start` / `start_with_client` / `start_from_bytes` built on `save_relay::oauth` (`DROPBOX`, no `redirect_uri`, `token_access_type=offline`), pure `qr_payload` and `short_link` helpers (no QR rendering crate and no URL shortener), `finish` over any `Transport`, and `TokenStore` for atomic refresh-token storage on the SD card (`0600` on Unix hosts; FAT32 has no modes). Never logs codes, verifiers, or tokens. | host and console |
| `src/drive_signin.rs` | Google Drive device-code sign-in with no browser (X19, the Drive half of #398): `start` over `save_relay::oauth::start_code` (`GOOGLE`, the `GOOGLE_DEVICE` client, `drive.file` scope only) shows the short code and the page for a phone, `finish` polls with `finish_code_with_sleep` until the person approved and stores the refresh token alone through `signin::TokenStore` at `sdmc:/3ds/save-relay/gdrive.token`, beside, never inside, the Dropbox file. An expired session, a refusal, or a reply without a refresh token writes no file. Never logs a code or token. | host and console |
| `src/ctr_fs.rs`, `src/ctr_fs/ffi.rs` | `CtrArchive`: a title's SD save data or an extdata archive through the FS service, implementing `sync::SaveArchive`; `CtrConsole` opens a title's archives. It can list, read, write (creating folders as needed), delete and commit. Commit also clears the title's secure value so the game accepts the save. | console only |
| `src/sync.rs` | The console's sync core (#677, #671, T12): `SaveArchive`, `Console`, `MemConsole` (in-memory, for host tests), `collect_title_set` (one title's save data and extdata as the shared 3DS save set `threeds::layout` defines, sorted by set path), and `TitleArchives`, `pull_title` and `push_title` (staging archive files dated `saved_at`, settling push conflicts through `threeds::tie::resolve_conflict` with the loser kept, preserving local extdata when a pulled save set omits it, and refusing skip-listed titles or paths outside the contract before any read or request). | host and console |
| `src/skip.rs` | Titles never synced, each with the reason the app can show | host and console |
| `src/install.rs` | The console's install core (X20, X21, #728): `plan` reads a published game's `install.json` (X16) and checks the installed version and the SD card's room (`download_bytes + install_bytes + FREE_MARGIN`); `install` downloads each piece resumably from a `GameSource` (either cloud, or a `MirrorSource`), checks its SHA-256, then streams the pieces in order into an `InstallTarget` (the console's install service) and deletes them. A dropped connection keeps the `.part`, a wrong hash is refused, and a failed install cancels once and keeps the verified pieces. Host-tested with an in-memory source and target; no console run claimed. | host and console |
| `src/ctr_am.rs`, `src/ctr_am/cia.rs` | The console's install target (X21, #729), console only like `ctr_fs`: `CtrTarget` implements `InstallTarget` over libctru's AM service (SD installs only) and `FSUSER_GetSdmcArchiveResource` for free space. `cia.rs` (host-tested, re-exporting `save_relay::threeds::cia`, #778) reads a CIA's own title id from its start so a CIA that is not the named title is refused before anything is installed. Built in the console CI job, never run on a console. |

Most of it is adapted from [dwalker109/cloudpoint](https://github.com/dwalker109/cloudpoint) (MIT) at commit `51a71d61b107fa92ed014f0b05f8a7c006f7f851`. Each file's header says what came from where and what changed. The licence is in the root `NOTICE`. Cloudpoint's private `chunktree` dependency is not used.

## Build

**Host** (Linux or macOS, no devkitPro): this tests the transport against a local server, the no-browser Dropbox and Google Drive sign-ins against the fakes, the install core, the sync slice, and the skip list.

```
cargo test --manifest-path 3ds/Cargo.toml
cargo clippy --manifest-path 3ds/Cargo.toml --all-targets -- -D warnings
```

Host TLS linkage (#780):
- **Linux:** `curl-sys` links the system `libcurl` when `pkg-config` and `libcurl4-openssl-dev` are installed; otherwise it compiles its bundled `libcurl` with TLS enabled (`curl-sys/ssl`, gated on `target_os = "linux"`) against OpenSSL (`libssl-dev`).
- **macOS:** `curl-sys` links the system `libcurl` (`/usr/lib/libcurl.dylib`), with no OpenSSL headers needed.

This crate is its own workspace, so the root crate's `cargo build`, `cargo test` and clippy never build it. CI's `threeds-host` job runs these commands, plus `cargo fmt --check`, on Linux and macOS on every pull request and push to `main` (#614).

**Console** (`armv6k-nintendo-3ds`): built in CI only, by the `threeds-console` job of `.github/workflows/check.yml`, in the `devkitpro/devkitarm:20260610` container with the `3ds-curl`, `3ds-mbedtls` and `3ds-zlib` portlibs. Rust is `nightly-2026-10-19` with `rust-src` (job env `NIGHTLY`) and `cargo-3ds` is pinned to 0.1.5 (job env `CARGO_3DS_VERSION`); `.cargo/config.toml` holds devkitPro's linker and pkg-config settings. Cloudpoint's `libz-sys` stand-in, which links devkitPro's zlib and breaks host builds, lives in `patches/libz-sys/` and is applied only by the CI command line, run from `3ds/` so `.cargo/config.toml` is read from there too:

```
cargo 3ds build --release --config 'patch.crates-io.libz-sys.path="patches/libz-sys"'
```

The image tag, the nightly and the `cargo-3ds` version are raised by hand, in `check.yml` and here; Dependabot does not track them. `ctru-rs`'s own dependencies (`pthread-3ds`, `shim-3ds`) ask for `ctru-sys` from the upstream default branch, which moves past the pin, and two packages with `links = "ctru"` cannot coexist, so every request for it from rust3ds/ctru-rs is redirected to the pinned copy in `patches/ctru-sys/` (rust3ds/ctru-rs at the same commit, Zlib licence); see the comment in `Cargo.toml`. The build uploads its `target/armv6k-nintendo-3ds/release/save-relay-3ds.3dsx` as the CI artifact `save-relay-3ds` (kept 14 days), never a release asset in 1.0. **It has not been run on a real console.** The first TLS proof on a real New 3DS XL is #341's first step.

## Not here

`romfs/cacert.pem` is curl's published Mozilla bundle from https://curl.se/ca/cacert.pem, dated Thu Dec 3 04:12:02 2026 GMT, SHA-256 `e356a5219f234da64b8589947e3a6f1ed9fc0906358c8d354d804bf3c0ff2f12`; `check_cacert.py` fails CI when it is older than a year.

- **DaeMoon** ([mirusu400/DaeMoon](https://github.com/mirusu400/DaeMoon), MIT, C11) is a reference only. Its QR and device-code pairing screens (`qr_scan.c` and the code-entry UI) and its console notes (a 256 KiB stack for a curl + mbedTLS handshake, and streaming because the heap is small) shape the sign-in screen, which has no peer to copy: no project does Dropbox PKCE on a 3DS. Its code comes in only if the console app is written in C. The peer search recommends Rust on rust3ds, with Cloudpoint as the template.
- **GPL code** (Checkpoint, JKSM, Citrahold, 3DavSync, GameSync) is learn-only here: save-relay is MIT.

No game data, ever: no game files, saves from real games, keys or dumps in this folder, its tests or its logs.
