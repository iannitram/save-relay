# 3DS and Azahar: proposed transport design

> **Superseded for the 3DS ↔ Azahar on Android route** by [ADR 0005](adr/0005-3ds-direct-to-dropbox.md) (2026-12-05): the console talks to Dropbox directly, with no bridge. The bridge design below stays as the fallback if the console's TLS proof fails (#341).

The save-set contract both sides use (game id, `savedata/` and `extdata/<id>/`, metadata, first sync) is `docs/3ds-layouts.md` (#393).

This is a design for [#300](https://github.com/iannitram/save-relay/issues/300), not a shipped feature. Implementation is tracked by [#319](https://github.com/iannitram/save-relay/issues/319). No real 3DS, emulator, TLS, or account validation has been performed for this proposal. The Android route is the Azahar-Universal link guide below; the rest of this page is the bridge fallback.

## Linking save-relay into Azahar-Universal

The Android app in [Azahar-Universal](https://github.com/iannitram/Azahar-Universal) links save-relay from its release asset; no source copy of save-relay is made in the fork. [ADR 0006](adr/0006-fork-azahar-for-3ds-sync.md) is the decision, and [The 3DS save set and layouts](3ds-layouts.md) is the contract both sides follow.

**The release asset.** Pin the first release tag that carries the `.aar`, **`v1.0.0-rc.4`**, and take **`save-relay-1.0.0-rc.4-aarch64-linux-android.aar`** (the asset name is `save-relay-<version>-aarch64-linux-android.aar` for later tags too). `v1.0.0-rc.3` and earlier have no `.aar`. Check the file against the release's `SHA256SUMS` before use. The asset is arm64-v8a only, and its manifest sets **minimum API level 29 (Android 10)**, so the fork keeps `minSdk = 29` or higher and includes `arm64-v8a` in its ABI filter. In the fork, `src/android/app/save-relay.properties` holds `version`, `url` and `sha256`; release mode downloads the `.aar`, verifies the SHA-256, and uses its `classes.jar` and `jni/arm64-v8a/libsave_relay.so` as they are. The `-PsaveRelayDir=...` path is the fork's local-source development mode, not this release link.

**Calls, in the order the fork uses them.** The `.aar` carries every call the fork needs; the build check found none missing, so no code in this repo changed for the fork. The calls are:

| Call | When the fork uses it |
|---|---|
| `SaveRelay.setup(server, user, password, device, root)` | One-time password setup for the chosen service (Nextcloud's WebDAV, or an app password). |
| `SaveRelay.signInStart(service, redirectUri, device, root)` / `SaveRelay.signInFinish(redirectUrl)` | Dropbox or Google Drive browser sign-in: start it, then finish with the redirect the app received. On Android 15+, return the app to the foreground before `signInFinish`. |
| `SaveRelay.pull(manifestJson, savesDir, resolve)` | Before a title starts. Start the game only on `ok` (or when save sync is not set up). `conflict`: ask and pull again with `keep-server` or `keep-local`. `held`: show the other device and offer `pullAnyway`. Offline: retry rather than start on old saves. |
| `SaveRelay.push(manifestJson, savesDir, resolve)` | After the title stops. A successful push clears this device's open-elsewhere mark. Use `pushBounded` when an activity is being destroyed. |
| `SaveRelay.checkpoint(manifestJson, savesDir, resolve)` | When the app goes to the background while the game keeps running: the saves go up, but this device keeps its mark and play session. |
| `SaveRelay.remark(game)` | On resume, before a pull, when `status` reports `data.mark_waiting`: retry the open-elsewhere mark a checkpoint could not write. |
| `SaveRelay.status(manifestJson, savesDir)` | Next start, before a pull: read `data.push_waiting` (a pull then uploads local saves first) and `data.mark_waiting`. |
| `SaveRelay.history(game)` | List the server's history of the relay game, newest first. |
| `SaveRelay.restore(manifestJson, savesDir, entry)` | Bring a history entry back as the newest revision; unsynced local changes are kept first as an entry. |

**Game id and folders.** Every synced title is one relay game, `3ds-<title id>`, with the title id as 16 lowercase hex digits (`3ds-00040000e00abc00`); only application titles (high half `00040000`) get one. Save data is `savedata/<path>` and extdata is `extdata/<extdata id, 8 lowercase hex>/<path>` in the set. On Azahar under the Storage Access Framework user folder:

- save data: `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/title/00040000/<title id low>/data/00000001/<path>`;
- extdata: `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/extdata/00000000/<ID, 8 hex>/user/<path>` (match the folder without regard to case, write upper case).

Archive metadata (`data/00000001.metadata`, and the extdata folder's `metadata`, `icon` and `boss/`) never goes in the set. A pull into a title that lacks the save's metadata is refused with "start the game once". The extdata id rule, the pending extdata retry and the full mapping are in [The 3DS save set and layouts](3ds-layouts.md).

**Conflicts: newest wins, the older copy is kept.** The 3DS route has one rule, `threeds::tie`: the newest copy wins, the older copy remains a restorable backup, and a tie goes to the service's copy. On a first sync with no last-synced record the service's copy is preferred and the local copy goes to the backups. When `pull` or `push` reports `conflict`, the fork resolves it with this rule and passes `keep-server` or `keep-local` back as `resolve`; it must not invent its own policy. The losing copy stays in history and can be brought back with `restore`. See [ADR 0006](adr/0006-fork-azahar-for-3ds-sync.md) and [The 3DS save set and layouts](3ds-layouts.md).

**No game data.** No game files, saves from real games, `boot9.bin`, `movable.sed`, `seeddb.bin`, `aes_keys.txt`, seeds or other keys or dumps go into the fork, this repo, a PR, CI, a release, a log or an issue. Tests and build checks use invented title ids (unique ids `0xE00000` to `0xEFFFFF`) and synthetic bytes only. The owner's own dumps stay on the owner's storage for the device gate.

**Fork state and open issues.** The fork's open issues carry the remaining work: the sync hooks and save map ([#25](https://github.com/iannitram/Azahar-Universal/issues/25), [#23](https://github.com/iannitram/Azahar-Universal/issues/23)), the sign-in screens ([#27 Dropbox](https://github.com/iannitram/Azahar-Universal/issues/27), [#28 Drive](https://github.com/iannitram/Azahar-Universal/issues/28), [#29 Nextcloud](https://github.com/iannitram/Azahar-Universal/issues/29)), the Nextcloud WebDAV host ([#30](https://github.com/iannitram/Azahar-Universal/issues/30)), the conflict rule ([#6](https://github.com/iannitram/Azahar-Universal/issues/6)), the background checkpoint ([#12](https://github.com/iannitram/Azahar-Universal/issues/12)), the per-game switch ([#17](https://github.com/iannitram/Azahar-Universal/issues/17)), the follow-ups ([#26](https://github.com/iannitram/Azahar-Universal/issues/26), [#31](https://github.com/iannitram/Azahar-Universal/issues/31), [#32](https://github.com/iannitram/Azahar-Universal/issues/32)) and the device gate ([#9](https://github.com/iannitram/Azahar-Universal/issues/9)). The fork's hooks, sign-in screens and device gate stay in the fork; this repo ships only the `.aar` and this guide.

## Route and trust boundary

The proposed route uses a small homebrew client built with devkitPro/libctru on a custom-firmware 3DS and a companion bridge on a trusted computer. The console connects to the bridge over Wi-Fi; the bridge uses the configured save-relay service to exchange data with the selected Azahar save folder. This avoids putting the provider's refresh token or account password on the console. The bridge is a new component, not an existing save-relay server; this document does not specify an implementation or claim it exists.

The device and bridge must authenticate each other before any save transfer. Pairing must bind the expected bridge identity and a revocable, narrowly scoped device credential; it must be explicit, resistant to an unauthenticated network peer substituting a bridge, and never log secrets. The connection must verify the bridge certificate and hostname or a securely paired public-key identity, with encryption and integrity. It must fail closed on authentication, certificate, or TLS errors: no plain HTTP, disabled certificate checks, or silent fallback. The bridge must restrict filesystem access to explicitly configured roots and title mappings. Revocation, re-pairing and loss of a device must be supported without exposing provider credentials.

The [libctru HTTP interface](https://github.com/devkitPro/libctru/blob/master/libctru/include/3ds/services/httpc.h) exposes HTTP, timeout and certificate APIs. Their presence does not establish usable TLS versions, certificate validation behavior, pairing security, transfer limits or target-device compatibility. A feasibility prototype must verify these on a real device and the selected firmware before this protocol is considered implementable. If it cannot meet the trust requirements, stop and revise the design; do not weaken verification. The exact wire protocol, secure enrollment mechanism, credential storage and supported TLS stack remain design decisions for that work.

## Mapping and transfer

The person selects a title and explicitly configures one reviewed mapping among the 3DS save archive, the Azahar save location and a distinct relay game identity. Do not infer paths or titles from untrusted input, mix title data, or include unrelated archives. The [libctru filesystem interface](https://github.com/devkitPro/libctru/blob/master/libctru/include/3ds/services/fs.h) identifies several archive types and a save commit operation; access to a particular title's archive, commit semantics, permissions and Azahar's actual layout require validation for the chosen title. No game or save files are shipped or committed.

Transfer a bounded manifest and complete snapshot, with validated relative paths, sizes and hashes. Stage and verify the whole incoming snapshot before replacing a save. Retain a recoverable copy before replacement, commit the target using its platform's supported mechanism, and verify the outcome. An interruption, bad hash, wrong mapping, authentication failure or unavailable provider must not publish a partial save. Resume and recovery behavior must be tested for both the bridge filesystem and console archive; do not assume desktop rename semantics apply to a 3DS save archive.

## Conflict policy for this route

When both copies changed, the owner's rule for this 3DS route is newest timestamp wins, with the losing copy durably retained as a timestamped backup before replacement. This rule does not change ordinary save-relay conflict behavior. The implementation must define the timestamp source, granularity, skew tolerance, backup identity and a durable ordering that survives a crash. Equal or untrustworthy timestamps require an explicit choice rather than silently selecting a winner. A clock comparison cannot establish recency until the clocks and timestamp provenance have been verified.

## Acceptance and open gates

1. Pin the toolchain and prototype pairing, certificate validation, TLS interoperability, bounded requests, credential storage and safe save-archive access on the target. Document results and choose a concrete protocol only after these checks.
2. Exercise synthetic snapshots and failure cases: both directions, interruption and recovery, path escape, wrong title, corrupted data, invalid credentials, TLS failure, clock ties and skew, and two changed copies with a preserved loser. Do not include proprietary files.
3. With privately held real saves for at least one explicitly mapped title, the owner verifies a 3DS → Azahar round trip and the reverse, launches both sides to confirm the saves load, and verifies both-changed resolution and backup recovery. Record versions, steps and outcomes without publishing save contents or credentials.

Neither source review nor synthetic tests satisfy the real-device gate. Keep #300 open until its complete acceptance criteria, including this owner-run check, are met.

## Signing in on the console

Under [ADR 0005](adr/0005-3ds-direct-to-dropbox.md), the 3DS console app talks to Dropbox directly without a bridge. Because the console has no usable browser for OAuth, `3ds/src/signin.rs` (#619) implements a host-testable Dropbox OAuth 2.0 + PKCE (`S256`) sign-in core built on save-relay's existing `src/oauth.rs` helpers (`DROPBOX`, `authorize_url`, `finish_code`):

1. **Start (`signin::start`):** generates 32 random bytes for the PKCE verifier (43 unreserved base64url characters), its `S256` challenge, a random `state`, and the Dropbox authorization URL for save-relay's App folder scope (`account_info.read files.metadata.read files.metadata.write files.content.read files.content.write`) with `token_access_type=offline`, no `redirect_uri`, and no verifier or client secret in the URL.
2. **QR payload and link (`signin::qr_payload`, `signin::short_link`):** `qr_payload` returns the exact UTF-8 URL bytes for the console screen layer (a separate issue) to encode as a QR code, without pulling a QR rendering dependency into `3ds/`. `short_link` returns the same URL unchanged because save-relay does not use a third-party URL shortener in the sign-in flow.
3. **Approve and enter the code:** the person scans the QR code (or opens the link) on a phone, approves access to the save-relay App folder on Dropbox, and types or pastes the resulting authorization code on the console.
4. **Exchange and atomic token storage (`signin::finish`, `signin::TokenStore`):** `finish` exchanges the code and PKCE verifier through `save_relay::oauth::finish_code` over the caller's `Transport` (`CurlTransport` on the console). Only the refresh token is persisted on disk, written atomically to a sibling temp file in the same folder, flushed/synced, and renamed into place (`0600` on Unix hosts, `0700` for newly created folders; on the console's FAT32 SD card there are no Unix permission bits, so protection relies on Dropbox's App folder scope and revocation from Dropbox or sign-out). A refused, empty, or expired code writes no token file; a half-written temp file or truncated target file is never read back; nothing logs the code, verifier, or any token.

### Google Drive: the device-code flow (X19)

The console signs in to Google Drive with no browser too, through the device-code flow save-relay already uses for Steam's Game Mode: `3ds/src/drive_signin.rs` (X19, superseding the Drive half of #398, which stays for Nextcloud, after 1.0) is built on save-relay's `src/oauth.rs` helpers (`GOOGLE`, `start_code`, `finish_code_with_sleep`) with the "TVs and Limited Input devices" client `save_relay::clients::GOOGLE_DEVICE` and the `drive.file` scope only:

1. **Start (`drive_signin::start`):** asks Google's device endpoint for a device code and returns the `DriveSession`: the short user code to show on the console screen, the page (`https://www.google.com/device`) and its exact bytes as a QR payload (`qr_payload`, the same rule as Dropbox; the console screen layer renders it, and this crate pulls in no QR dependency), and when the sign-in expires.
2. **Approve on a phone:** the owner opens the page on a phone, types the code, and approves the narrow `drive.file` access (only the files this app created, never the rest of the Drive).
3. **Poll and store (`drive_signin::finish`):** polls the token endpoint every interval seconds through the caller's sleep until the person approved, was refused, or the code expired, then stores only the refresh token, alone, through the same `signin::TokenStore` (the same atomic write and framing) in its own file `sdmc:/3ds/save-relay/gdrive.token` (`drive_signin::DRIVE_TOKEN_PATH`), beside, never inside, the Dropbox token file. An expired session, a refusal, or a reply without a refresh token is `Error::SignInFailed` and writes no file; nothing logs the device code or any token.

To revoke: remove save-relay's access at [myaccount.google.com](https://myaccount.google.com/) under Third-party access, or delete the token file on the SD card.

### What was not run on a real console

- Only host unit tests have been run (`cargo test --manifest-path 3ds/Cargo.toml signin`), using `save_relay::fake::FakeDropbox` and local temporary folders.
- Not built for `armv6k-nintendo-3ds` and not run on a real Nintendo 3DS or New 3DS XL.
- Not exercised over `CurlTransport` with a real TLS handshake to `api.dropboxapi.com`, nor against a live Dropbox account or the live Dropbox app registration's no-redirect code flow.
- Not connected to a console QR rendering screen or on-screen keyboard UI (those are separate issues).
- The Google Drive device-code flow (`3ds/src/drive_signin.rs`, X19) has only been host unit tested (`cargo test --manifest-path 3ds/Cargo.toml drive_signin`), against `save_relay::fake::FakeDrive` with invented tokens: not built for the console, not exercised over `CurlTransport` with a real TLS handshake to `oauth2.googleapis.com`, nor run against a live Google account or the live device flow.

## Publishing a game for the console

The console app installs games from the cloud (roadmap X16; the installer itself is X20). A 3DS card is FAT32, which holds no single file over 4 GiB, and the console's installer wants resumable, individually verified pieces, so a game's CIA is cut into pieces before it is published. `save-relay 3ds pack` splits one CIA into `title.cia.000`, `title.cia.001`, ... of `--piece-mib` each (default 256; a piece is at most 2 GiB, so it always fits), hashes each piece with SHA-256 and writes `install.json` beside them. The tool does no cryptography and reads no keys: it does not build a CIA from a cartridge dump — that conversion needs keys and is made outside this repo.

The steps, on the owner's computer:

1. Cut the CIA into pieces and write `install.json` into a fresh (or empty) folder:

   ```sh
   save-relay 3ds pack game.cia --title-id 00040000e00abc00 --version 0 --out prepared
   ```

   `--title-id` is the title's 16 hex digits, `--version` the title version to record, and `--install-bytes` may name the size the console checks its free space against (the CIA's own size when left out, the conservative figure).

2. Publish the folder to both clouds (the `3ds` folder token is #723; `--mirror` is X13):

   ```sh
   save-relay game-files publish the-game 3ds --folder prepared --mirror
   ```

The published layout is the game-files one under the `3ds` folder:

```text
game-files/<app>/3ds/manifest.json
game-files/<app>/3ds/files/install.json
game-files/<app>/3ds/files/title.cia.NNN
```

`manifest.json` lists every piece with its size and SHA-256, so the console's installer fetches each piece in a resumable way and verifies it before installing.

## Installing a game

Under the same direct-to-service route (ADR 0005), the console app installs a published game from the owner's own service with a small installer of its own, `3ds/src/install.rs` (X20, X21, #728). The 3DS cannot use `gamefiles::engine` (it needs Unix file calls the console does not have), so this core sits over the same `GameSource` the three clouds already implement — including the `MirrorSource` that reads "either cloud" (X14) — and over an `InstallTarget`, the console's install service behind a trait (X21). It does not touch the console's real title install here; that is a separate issue.

1. **Plan (`install::plan`).** The game must be published: `game-files/<app-id>/3ds/manifest.json` must exist (X16 writes it last, so it is the "complete" marker), and the document is `game-files/<app-id>/3ds/files/install.json` (the format X16 writes: title id, version, installed size and a piece list of name, size and SHA-256). Pieces are `game-files/<app-id>/3ds/files/<name>`. From the documents alone it computes `need_bytes = sum(piece sizes) + install_bytes + FREE_MARGIN` (8 MiB), then refuses, before a byte is fetched: an installed version `>=` the document's version (`AlreadyInstalled`; an older installed version proceeds as an update), then a card without `need_bytes` free (`NoSpace`).
2. **Resumable, verified download.** Each piece is fetched in small ranges from the length already on the card into `staging/<name>.part` (a dropped connection resumes inside the piece), hashed as it arrives, and renamed to `staging/<name>` only when its SHA-256 matches the document. A mismatch removes the `.part` (`Corrupt`), a source error keeps it (`Source`), a piece already named `staging/<name>` is not fetched again, and `stop` ends the run `Cancelled` at the next piece boundary with the pieces kept.
3. **One install, then cleanup.** Only once every piece is verified on the card is the install begun (`begin`), and the pieces are read in order in small buffers and streamed into `write`. A `write` or `finish` error calls `cancel` exactly once, returns `Target`, and keeps the verified pieces for the next try. On success the pieces are deleted.

### What was not run on a real console

- Only host unit tests have been run (`cargo test --manifest-path 3ds/Cargo.toml install`), with an in-memory `GameSource` and `InstallTarget` over invented bytes.
- The console's real install target is written (`3ds/src/ctr_am.rs`, X21, #729: `CtrTarget` over libctru's AM service, `amInit`, `AM_GetTitleCount`/`AM_GetTitleList`/`AM_GetTitleInfo`, `AM_StartCiaInstall`, `FSFILE_Write`, `AM_FinishCiaInstall`, `AM_CancelCIAInstall`, and `FSUSER_GetSdmcArchiveResource` for free space). It is only built in the console CI job, never run on a real console: no game has been installed by it. SD-card installs only, never NAND. Before any byte reaches the install service the CIA's own title id is read from its start (`ctr_am/cia.rs`, host-tested) and a CIA that is not the title `install.json` named is refused.
- Not built for `armv6k-nintendo-3ds` and not run on a real Nintendo 3DS or New 3DS XL.

## When devkitPro is down

The `threeds-console` job takes the 3ds-curl, 3ds-mbedtls and 3ds-zlib portlibs from the Actions cache (key `dkp-portlibs-<image tag>-3ds-curl-3ds-mbedtls-3ds-zlib-v1`) and only syncs from `pkg.devkitpro.org` on a cache miss (#764; the server has answered 403 to GitHub's runners). A miss logs a warning, makes four attempts at the sync and then fails the job with an error naming this section: a missing cache never skips the build or builds without the portlibs. A successful sync saves the cache for the next run. Caches made on `main` are readable from pull requests, so the first run of the job on `main` after a key change seeds it. If a miss meets an outage: wait and re-run the job (the PM's train re-runs it), or, to bypass the server for good, copy `/opt/devkitpro/portlibs` from a good run into a release asset and restore from it. The image tag (`container.image` and `DEVKITARM_IMAGE`), the package list (`PORTLIBS`) and the cache key (`PORTLIBS_KEY`) are in `check.yml`; a step fails the job if the container image, `DEVKITARM_IMAGE` and the key's image part or package part disagree, so change them together. Bump the number in the key's `-v<n>` suffix to force a rebuild of the cache. The cache is saved only after the presence check, so an install that left files missing is never cached.
