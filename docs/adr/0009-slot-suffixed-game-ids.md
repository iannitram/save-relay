# 0009: Save slots use slot-suffixed game ids (`<game id>-slot-<n>`)

**Decided:** 2026-11-12 (owner ruling on #240: options 1 and 3), extended by #301 (PR #315, `examples/slot-contract-v1.0.0-rc.2.json`) and #313 (PR #327, C interface).

## What was decided

- **Independent server and local id per slot.** A save slot is identified by `<game id>-slot-<n>`, where `<n>` is an integer from `1` to `10`. Each slot has its own server folder (`<root>/<game id>-slot-<n>/`), revision sequence, history, open-elsewhere mark, and local last-synced record.
- **Desktop CLI (`src/cli.rs` `selected_game`).** Passing `--slot <n>` (`1..=10`) on `pull`, `push`, `status`, `history`, `repair`, `restore`, `answer`, `picture`, or `wrap` (where `--slot` requires `--game <id>`) appends `-slot-<n>` to the game id. Values outside `1..=10` fail with `Error::Usage` (`--slot must be 1-10`).
- **Validation and length bound (`GameArg::load`, `manifest::check_id`).** The full suffixed id `<game id>-slot-<n>` is validated by `manifest::check_id`: 1-64 characters of `a-z`, `0-9`, `-`, starting with a letter or digit, and not a Windows reserved device name. Because `-slot-10` is 8 characters, a base game id used with slots 1-10 may be at most 56 characters (57 for slots 1-9). When `--manifest` is passed on the CLI, `GameArg::load` accepts a manifest whose `id` equals either the unsuffixed base id or the full `<game id>-slot-<n>`, and rewrites the loaded manifest's `id` to the suffixed id.
- **C interface (`src/ffi.rs`, #313).** The C functions take no separate slot argument. A mobile app selects a slot by setting `manifest_json`'s `id` directly to `<game id>-slot-<n>`, passing that slot's folder as `saves_dir`, and passing the same `<game id>-slot-<n>` to `save_relay_history`.
- **Folder-change safeguard (#240).** `LastSynced` stores the canonical saves folder path; `plan::decide_with_mark_for_folder` treats a changed folder under the same id as an absent last-synced record (using first-sync decisions instead of diffing across folders), preventing silent cross-slot overwrites if a launcher switches folders.
- **Launcher verification (#301).** Launchers using slots follow `examples/slot-contract-v1.0.0-rc.2.json`, pass `--slot <n>` on every command (including `history` and conflict retries) and `--saves-dir` on commands that use saves, and assert that `data.game` in successful sync/history reports, including conflict and held reports, equals `<game id>-slot-<n>`. Error envelopes have no `data.game`.

## Why

- Representing each slot as its own game id gives every slot independent revisions, retention, history, conflict prompts, and open-elsewhere marks with zero changes to `state.json`, server layout, or any of the three storage backends.
- Recording the canonical saves folder in `LastSynced` guards against accidental cross-slot comparison without breaking unslotted games that legitimately move their saves folder.
- Passing the suffixed id in `manifest.id` on the C interface avoids duplicating every C function signature for slots while remaining byte-for-byte compatible with the CLI (`tests/ffi.rs` `slot_suffixed_manifests_keep_ffi_slots_separate`).

## Ruled out

- **Inferring slot numbers from directory names:** fragile across ports and violates "never guess" (M13).
- **Nested slot subfolders inside one game's `state.json`:** couples slots under one compare-and-swap lock, complicates retention and restore, and breaks compatibility with `v1.0.0-rc.1` server trees.
- **A mandatory manifest field declaring slotted games without version negotiation:** older binaries would silently ignore an unknown field and write to the unsuffixed id.
- **Adding a `slot` parameter to every C FFI function:** unnecessary when `manifest.id` already carries the validated game id.

## Risk

- Save Relay cannot detect an omitted `--slot` flag on its own, because unslotted games may legitimately change their saves folder. Launchers must pass `--slot` consistently and verify `data.game` on sync/history reports.
- The 64-character `check_id` bound applies after appending `-slot-<n>`, so ports with long game ids must leave room for the 8-character `-slot-10` suffix.
- The panel front end (`panel/`) lists each slot as its own game id and has no slot-grouping UI.
