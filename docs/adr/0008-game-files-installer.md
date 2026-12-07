# 0008: Game-file installer: layout, resumable range downloads, and integrity

**Decided:** 2026-11-25 and 2026-12-05 (owner rulings Q1, Q3, Q4, Q7, Q10; M19). Implemented across issues #305 (PR #312 design, PR #324 interim), #308, #309 and #310 (PR #331 unified engine), #371 (PR #411, interface version 2), and #420 (`download_host_blocked`).

## What was decided

- **One provider-neutral engine (`src/gamefiles/`).** Game-file downloads reuse the service and credential store already configured for save sync through the `GameSource` trait implemented by `Dropbox` (`src/dropbox.rs`), `WebDav` (`src/webdav.rs`) and `Drive` (`src/gdrive.rs`). The save-sync `Remote` trait is unchanged, and game files never share revisions, retention or locks with saves.
- **Host-chosen layouts (`gamefiles::Layout`).** The remote root is always chosen by host code, never read from a remote manifest:
  - `Standard`: `game-files/<app-id>/<os>/manifest.json` and `game-files/<app-id>/<os>/files/...`, where `<os>` is `gamefiles::HostOs::current()` — `android`, `ios`, `linux`, `macos` or `windows` (Q10, #371). When the `<os>` folder has no manifest, `Standard` reads the 1.0.0-rc.3 flat folder (`game-files/<app-id>/manifest.json` and `files/...`) in place with no server-side migration, resuming its existing checkpoints.
  - `Flat`: pins the rc.3 flat layout directly.
  - `Legacy { root }` (and `Layout::legacy_universal(app, HostOs)`): reads a host-supplied relative root outside `game-files/` in place (`<legacy_root>/manifest.json` and payload directly beside it, such as `acnh-universal-game/android`), reachable via `--legacy-root` on the CLI and `save_relay_game_files_plan_legacy` / `_download_legacy` in the C interface and wrappers (#371). A partial legacy folder installs available files and ends in `not_yet_uploaded` so a later run continues.
  - `Inline { manifest, prefix }`: backs the deprecated #324 C wrappers (`save_relay_download_game_files`, `save_relay_game_files_status`) over the same engine until their removal after 1.0 (Q7).
- **Strict Manifest v1 (`src/gamefiles/manifest.rs`).** UTF-8 JSON bounded to 4 MiB, `deny_unknown_fields`, no duplicate keys, `version: 1`, `app_id` (`[a-z0-9][a-z0-9._-]*`, 1-128 ASCII bytes; required except in `Legacy`), optional `build_id` and `nx_game_abi` labels (1-128 printable ASCII), 1 to 100,000 file entries with `path`, `size` (overflow-checked total), 64-character lowercase hex `sha256`, and optional `exec` (mode `0755` on Unix before publication and on adoption; ignored on Windows). Paths are relative `/`-separated, checked for NFD/NFKD + Unicode case-fold collisions and prefix collisions, Windows reserved device names, and reserved `.save-relay*` names. Device-owned paths (`user/`, `config.ini`, `root/user/`, `root/config.ini`) are refused in every layout, plus `logs` and `manifest.json` in legacy mode.
- **Bounded range reads and provider identity.** Every payload transfer uses HTTP `Range: bytes=start-end` in bounded chunks (4 MiB default, 32 MiB maximum) with `Accept-Encoding: identity` and `max_response_bytes` enforced at the transport and C sink boundary. Only a single-part, identity-encoded 206 whose `Content-Range` matches the offset, length and manifest total is accepted; 200, 416 or malformed ranges fail with `range_unsupported` without appending. Provider identity is bound across chunks and restarts (Dropbox `rev`, WebDAV strong `ETag` with `If-Match`, Drive `<file_id>:<version>`); a change fails with `remote_changed` (`retryable`) and discards that file's partial copy.
- **Durable resume, pause-is-cancel, and free space.** `dest_dir` and `state_dir` must be separate app-private folders on the same volume, protected from remembered saves folders (`gamefiles::saves_folders`, `destination_conflict`). An OS lock (`state_dir/lock`) and a process-wide slot serialize one download at a time (`busy`). Each chunk is written and fsynced to `parts/<id>.part` before atomically updating `parts/<id>.json` and `session.json` (in a `.save-relay-state`-marked folder). Pause is cancel: `save_relay_game_files_cancel` stops after the chunk in flight is durable and keeps the checkpoint; only `cleanup` discards partial state. Free space on the target volume is checked before the first byte and before each file (`storage_full`, class `fatal`, #371). Three consecutive dropped connections to a service's content host while its API host answers returns `download_host_blocked` (class `fatal`, #420).
- **Verified no-replace publication (`src/gamefiles/fsx.rs`).** Every finished part is hashed whole against the manifest's size and SHA-256, fsynced, and published through directory-handle-relative no-follow operations (`openat`/`mkdirat`/`renameat2` with `O_NOFOLLOW` on Unix; `FILE_FLAG_OPEN_REPARSE_POINT` refusal and `MoveFileExW` without replace on Windows). Existing destination files are adopted only when size and SHA-256 match; any mismatch is `destination_conflict` and is never overwritten.
- **Versioned C contract.** `save_relay_game_files_version()` is `2` (#371), additive over rc.3's version 1. Game-files error envelopes include `error.class` (`retryable`, `not_yet_uploaded`, `reauth_needed`, `fatal`).

## Why

- Thin mobile apps and desktop ports need multi-gigabyte resumable downloads over the user's own storage without duplicating range logic, crash recovery, or filesystem hardening in every port.
- Choosing `<os>` and legacy roots strictly in host code prevents a tampered manifest from redirecting downloads into another platform's tree, another folder, or player saves.
- No-replace publication and handle-relative no-follow traversal prevent symlink races and protect player saves and settings even when `dest_dir` contains a saves subfolder.
- Keeping pause identical to cancel removes a second state machine while preserving every fsynced chunk across app kills, battery loss, or user cancellation.

## Ruled out

- **Replacing existing destination files silently:** the interim #324 prototype overwrote existing files; v1 refuses mismatches as `destination_conflict` until an explicit update protocol is designed (#353).
- **Reading `<os>` or `legacy_root` from a remote manifest:** breaks the trust boundary between host and remote content.
- **Migrating ACNH's existing Dropbox folder:** reading `acnh-universal-game/<os>` in place avoids moving multi-gigabyte user folders and keeps legacy setups working.
- **A separate `paused` state or pause API:** pause is cancel (#371, locked by `tests/installer_contract_doc.rs`).
- **Widening Google Drive's OAuth scope beyond `drive.file`:** violates M10; files must be created by or shared with the app.
- **Parallel small-file fetching in v1:** deferred to keep memory bounds, locking and checkpointing simple.

## Risk

- Updating files already owned by a prior manifest still returns `destination_conflict` until #353 lands.
- On Windows, opening a regular file leaf by path carries a residual swap window for another process that already has write access inside the app-private folder (reparse points are still refused).
- Automated suites test all three providers over fakes and local servers (plus a Nextcloud container check in Linux CI); real Dropbox, real Google Drive, and real mobile OS kill/power-loss durability remain unverified on devices.
