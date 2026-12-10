# save-relay-3ds

The 3DS console app's platform layer (#341): what the New 3DS XL's Wi-Fi homebrew app needs below save-relay's engine. It is not the app yet. It has no screens and no sync loop yet. Design: `docs/adr/0005-3ds-direct-to-dropbox.md` (PR #369) and `docs/3ds.md`.

| Part | What it does | Builds on |
|---|---|---|
| `src/http.rs` | `CurlTransport`: save-relay's `http::Transport` over libcurl and mbedTLS, so the Dropbox backend runs on the console unchanged. Certificate and host-name checks are always on, with nothing to turn them off. The CA bundle comes from the app's romfs first, then `sdmc:/config/ssl/cacert.pem`. No redirects are followed. A transfer that stalls for 60 s ends as unreachable, and `max_response_bytes` is enforced. | host and console |
| `src/signin.rs` | Dropbox OAuth 2.0 (PKCE) sign-in with no browser (#619): `start` / `start_with_client` / `start_from_bytes` built on `save_relay::oauth` (`DROPBOX`, no `redirect_uri`, `token_access_type=offline`), pure `qr_payload` and `short_link` helpers (no QR rendering crate and no URL shortener), `finish` over any `Transport`, and `TokenStore` for atomic refresh-token storage on the SD card (`0600` on Unix hosts; FAT32 has no modes). Never logs codes, verifiers, or tokens. | host and console |
| `src/drive_signin.rs` | Google Drive device-code sign-in with no browser (X19, the Drive half of #398): `start` over `save_relay::oauth::start_code` (`GOOGLE`, the `GOOGLE_DEVICE` client, `drive.file` scope only) shows the short code and the page for a phone, `finish` polls with `finish_code_with_sleep` until the person approved and stores the refresh token alone through `signin::TokenStore` at `sdmc:/3ds/save-relay/gdrive.token`, beside, never inside, the Dropbox file. An expired session, a refusal, or a reply without a refresh token writes no file. Never logs a code or token. | host and console |
| `src/ctr_fs.rs`, `src/ctr_fs/ffi.rs` | `SaveArchive`: a title's SD save data or an extdata archive through the FS service. It can list, read, write (creating folders as needed), delete and commit. Commit also clears the title's secure value so the game accepts the save. | console only |
| `src/skip.rs` | Titles never synced, each with the reason the app can show | host and console |

Most of it is adapted from [dwalker109/cloudpoint](https://github.com/dwalker109/cloudpoint) (MIT) at commit `51a71d61b107fa92ed014f0b05f8a7c006f7f851`. Each file's header says what came from where and what changed. The licence is in the root `NOTICE`. Cloudpoint's private `chunktree` dependency is not used.

## Build

**Host** (any OS, no devkitPro): this tests the transport against a local server, the no-browser Dropbox sign-in against `FakeDropbox`, and the skip list.

```
cargo test --manifest-path 3ds/Cargo.toml
cargo clippy --manifest-path 3ds/Cargo.toml --all-targets -- -D warnings
```

This crate is its own workspace, so the root crate's `cargo build`, `cargo test` and clippy never build it. CI's `threeds-host` job runs these commands, plus `cargo fmt --check`, on Linux and macOS on every pull request and push to `main` (#614).

**Console** (`armv6k-nintendo-3ds`): needs devkitPro at `/opt/devkitpro` with the `3ds-curl`, `3ds-mbedtls` and `3ds-zlib` portlibs, a nightly Rust with `rust-src`, and [`cargo-3ds`](https://github.com/rust3ds/cargo-3ds). Cloudpoint pins `nightly-2026-10-19`. `.cargo/config.toml` holds devkitPro's linker and pkg-config settings. The console build also needs Cloudpoint's `libz-sys` stand-in, which links devkitPro's zlib. It is in `patches/libz-sys/` but not wired in, because it breaks host builds. For a console build, add this to `3ds/Cargo.toml`:

```
[patch.crates-io]
libz-sys = { path = "patches/libz-sys" }
```

Then run `cargo 3ds build --release` from `3ds/`. **Not yet built for the console by anyone on this repo.** The first console build and the TLS proof on a real New 3DS XL are #341's first step.

## Not here

- **The CA bundle** (`romfs/cacert.pem`): add curl's published Mozilla bundle when the app is built, and record its date. It is not committed yet.
- **DaeMoon** ([mirusu400/DaeMoon](https://github.com/mirusu400/DaeMoon), MIT, C11) is a reference only. Its QR and device-code pairing screens (`qr_scan.c` and the code-entry UI) and its console notes (a 256 KiB stack for a curl + mbedTLS handshake, and streaming because the heap is small) shape the sign-in screen, which has no peer to copy: no project does Dropbox PKCE on a 3DS. Its code comes in only if the console app is written in C. The peer search recommends Rust on rust3ds, with Cloudpoint as the template.
- **GPL code** (Checkpoint, JKSM, Citrahold, 3DavSync, GameSync) is learn-only here: save-relay is MIT.

No game data, ever: no game files, saves from real games, keys or dumps in this folder, its tests or its logs.
