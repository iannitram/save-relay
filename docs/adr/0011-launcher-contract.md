# 0011: The launcher contract (CLI, `wrap`, and C interface)

**Decided:** 2026-10-31 through 2026-12-05 across M1-M5, M8, M11, M12 (ADR 0003), #264, #301 (PR #315), #302 (PR #314), #311 (PR #317), #364, #365, #373, and #377 (ADR 0007).

## What was decided

- **One code path and one JSON envelope (`src/api.rs`, `src/cli.rs`, `src/ffi.rs`).** Desktop launchers invoke `save-relay <command> --json`; mobile apps link the C interface (`include/save_relay.h`), which builds the same arguments and runs `cli::run_with_net` with `--json` (#373, verified byte-for-byte in `tests/ffi.rs`). Every response is one JSON line:
  - Success: `{"ok":true,"command":"<cmd>","data":{...}}`
  - Failure: `{"ok":false,"command":"<cmd>","error":{"code":"<code>","message":"<text>"}}` (game-files commands add `error.class`: `retryable`, `not_yet_uploaded`, `reauth_needed`, or `fatal`).
  - Field names and error codes are additive only; existing fields and codes are never renamed or removed.
- **Stable CLI exit codes (`src/api.rs`, `src/cli/game_files.rs`).**
  - `0`: success (`noop`, `adopted`, `pulled`, `pushed`, `offline`, `deferred`, and non-sync commands).
  - `1`: local I/O or installer local/conflict failures (`io`, `storage_full`, `integrity_failed`, `destination_conflict`, `busy`).
  - `2`: caller or clarification errors (`usage`, `manifest_invalid`, `game_unknown`, `no_such_entry`, `save_location_unclear`, `steam_not_found`, `steam_running`, `no_pending_choice`).
  - `3`: `Action::Conflict` (saves unchanged; ask the player).
  - `4`: setup, auth, or credential store failures (`not_set_up`, `auth_failed`, `credentials`, `reauth_needed`, `sign_in_failed`, `token_not_stored`).
  - `5`: network, server, state, or quota errors (`server_unreachable`, `server_error`, `state_invalid`, `changed_on_server`, `account_full`, `not_found`, `range_unsupported`, `remote_changed`, `not_yet_uploaded`, `download_host_blocked`).
  - `6`: `Action::Held` (another device's open-elsewhere mark is present; saves unchanged).
  - `7`: `EXIT_CANCELLED` (`game-files download` stopped cleanly after a durable checkpoint).
- **Non-interactive setup and account status (#302, #311).**
  - `status --json` (no game) / `save_relay_account_status()` reads local config only (no network, no credential store) and returns `configured`, `service`, and `account`.
  - `setup nextcloud --url <url> --user <name> --password-stdin --json` reads the app password from piped standard input; `--password` and interactive terminal password entry are refused (#311).
  - `setup gdrive --json` / `setup dropbox --json` return a sign-in challenge completed by `setup <service> --finish --json`. Mobile apps call `save_relay_sign_in_start` and `save_relay_sign_in_finish` (transient `server_unreachable`/`server_error` preserves the pending sign-in for retry).
  - `sign-out --json` / `save_relay_sign_out()` deletes credentials before clearing config, leaving saves and remembered games intact.
- **Startup and host lifetime (C interface, ADR 0007).** Before calling `save_relay_init`, a host checks `save_relay_interface_version()` (`1`). Callbacks in `SaveRelayHost` (`cred_get`, `cred_set`, `cred_delete`, `http`) must return normally and never throw C++/Objective-C exceptions or `longjmp` across Rust frames. The host and its `user_data` must stay valid until every in-flight call returns (`save_relay_init` refuses replacement with `busy` while a game-file download runs).
- **Sync lifecycle order.**
  1. *Before Play:* call `pull` (`--manifest`, `--saves-dir`, and `--slot <n>` when slotted; or slot-suffixed `manifest.id` on C). On `noop`, `adopted`, `pulled`, or `pushed`, the library attempts to write this device's open-elsewhere mark (`playing.json`) and play session; bookkeeping failures are notes in `data.message`, not command failures. The launcher can then start the game. On `offline` (exit 0), start on local saves (M5). On `conflict` (exit 3), show `server`/`local` and `server_card`/`local_card`, ask the player, and retry `pull` with `--resolve keep-server|keep-local` using the same slot and folder. On `held` (exit 6), show `data.held` and offer Wait (poll `status` until `held` is `null`) or Play anyway (`pull --anyway` / `save_relay_pull_anyway`). After an interrupted quit push (`push_waiting: true` in `status`), `pull` uses normal sync rules: local-only changes upload, divergent changes conflict, and another device's mark can return `held`. The marker does not force an upload.
  2. *Background while running (mobile, #364, Q11):* call `push --checkpoint` / `save_relay_checkpoint` when backgrounded. Saves are uploaded, while this device keeps its open-elsewhere mark and play session until the real quit.
  3. *On Quit:* call `push` (on desktop, hook both app quit and window close — `docs/mac.md`; on mobile termination, call `save_relay_push_bounded` with a positive `timeout_ms` such as 3000 ms, #365, which returns `data.state` `"done"`, `"late"`, or `"taken"`, or a normal error envelope). `push`, `checkpoint`, and `push_bounded` attempt to raise the durable `push_waiting` flag before sending and clear it once saves are in step. A synced `push` attempts to clear this device's mark and session; `deferred` or `conflict` leaves both in place. Marker and session bookkeeping is best effort; inspect `data.message` for failures.
  4. *History and restore:* `history <game>` (with `--slot <n>` or suffixed id) lists entries newest first; `restore <game> <entry>` backs up unsynced local changes first (`data.backup`) and restores the entry as the newest revision.
- **Wrapped games (`save-relay wrap -- %command%`, `src/wrap.rs`, `docs/wrap.md`).** Runs the same `pull` -> child process -> `push` cycle when no launcher manages the game. The game always starts (even if `pull` fails), and `wrap` exits with the child's exit code. A `conflict` or `held` writes `<data>/save-relay/pending/<game>.json` and waits up to 120 seconds for `save-relay answer`; with no answer it launches local saves without overwriting the server. On Unix `SIGTERM`/`SIGHUP`, `wrap` forwards the signal, waits up to 3 seconds (killing and reaping if needed), runs the exit push, and exits `128 + signal`. On Windows console close, logoff, or shutdown (#264), `wrap` waits up to 1 second for the game to exit within a shared 4.5-second cleanup budget; if a GUI game keeps running, `wrap` leaves it alone, skips the push, and leaves `playing.json`.
- **Mid-call credential rotation and account quota.** Any command that refreshes OAuth tokens may call `cred_set` mid-call; a store failure stops immediately with `token_not_stored` (exit 4, fatal). An upload rejected because the remote account is full returns `account_full` (exit 5, fatal); earlier uploads in the same command may already have succeeded.

## Why

- Sharing one CLI/FFI execution path and envelope guarantees that desktop launchers, the Decky/browser panel, `wrap`, Android apps, and iOS apps observe identical conflict, mark, slot, and error semantics.
- Separating `checkpoint` from `push` (owner ruling 2026-12-05, Q11) lets phones back up progress on backgrounding without telling another device the game is closed.
- Attempting to raise `push_waiting` synchronously before `push_bounded` spawns its worker lets the next launch report an interrupted push when the marker write succeeds. Recovery follows the normal sync rules rather than trusting the flag as proof of local changes.
- Returning exit 0 for `offline` and `deferred`, exit 3 for `conflict`, and exit 6 for `held` lets launchers branch cleanly on either exit status or `data.action`.

## Ruled out

- **A separate JSON schema or engine for the C interface:** doubles the contract surface and invites drift.
- **Blocking game launch when offline:** violates M5.
- **Letting background pushes clear the open-elsewhere mark on phones:** reversed by owner ruling 2026-12-05 ("Keep the lock until quit", #364).
- **Cross-process locking for save sync inside the library:** callers own sync serialization; only game-file downloads hold an OS destination lock.

## Risk

- Save sync has no cross-process lock; a launcher or mobile app must serialize its own `pull`, `checkpoint`, and `push` calls (only `save_relay_push_bounded` guards overlapping final pushes via `FINAL_PUSH`, returning `"taken"`).
- `status --json` (global) checks only `config.json` and cannot detect revoked tokens or unreachable servers; launchers still need to handle `reauth_needed`, `auth_failed`, and `server_unreachable` on sync calls.
- Windows console-close event delivery in `wrap` (#264) and mobile `applicationWillTerminate` / `onDestroy` `push_bounded` timing remain unverified on real OS shutdown paths in CI.
