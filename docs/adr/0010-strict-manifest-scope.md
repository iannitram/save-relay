# 0010: Strict manifest scope (format 2) for shared saves folders

**Decided:** 2026-11-24, issue #303 (PR #318; locked by `tests/shared_save_layout.rs`). Follows the compatibility rules later recorded in ADR 0007 (#377).

## What was decided

- **Manifest format 2 with `strict_scope: true` (`src/manifest.rs`).** `Manifest::validate` accepts exactly two combinations: `format: 1` with `strict_scope` omitted or `false`, and `format: 2` with `strict_scope: true`. Any other combination fails with `Error::ManifestInvalid`.
- **Fail-closed remote scope check (`src/sync.rs` `check_strict_scope`).** When `strict_scope` is `true`, `pull`, `push`, `checkpoint`, `status`, and `restore` verify every path in the server's current `state.json` (and for `restore`, also every path in the selected history entry's `.save-relay-files.json`) against `glob::selected(&manifest.include, &manifest.exclude, path)` before any save-payload download, upload, or change to saves. Any path outside the manifest's patterns fails with `Error::StateInvalid` (`state_invalid`, exit 5), leaving saves and server content untouched. Local bookkeeping may already have changed: the CLI remembers the manifest and folder, the C interface stages a manifest, and an exit-side sync attempts to raise `push_waiting` before reading server state. Listing history does not scope-check every entry.
- **Format 1 keeps S12 behavior.** Format 1 manifests continue to pull every file in the current revision and carry out-of-pattern files via `carry_left_out` (`docs/manifest.md` § Machines with different patterns), so existing single-game ports whose machines have slightly different patterns do not silently drop files.
- **Shared-folder usage.** Ports where several games share one saves directory (for example Uncharted's `SameAsWindows` `savedata/1/<title_id>` holding `SAVEDATA01*/**`, `SAVEDATA02*/**`, `SAVEDATA03*/**`, `where.json`, and temporary files) give each game a distinct `id`, `"format": 2`, `"strict_scope": true`, and disjoint `include` prefixes, leaving neighbor games and shared metadata outside every game's scanned set.
- **Safe refusal by older clients.** `v1.0.0-rc.2` and earlier reject `"format": 2` when parsing a manifest file (`format: expected 1`). In remembered local game records (`LocalStore`), `serialize_format` writes format 2 as the JSON string `"2"` (`deserialize_format` accepts both `2` and `"2"`), so older clients that deserialize remembered records directly into `format: u32` fail to load the record instead of silently ignoring `strict_scope`.

## Why

- Under format 1's S12 rule, `pull` writes every path present in the server's current revision regardless of this machine's `include`/`exclude` patterns. In a shared directory, a broad legacy revision or a misconfigured peer could overwrite or delete another game's saves or shared files such as `where.json`.
- Refusing an out-of-scope revision or history entry before any transfer ensures a strict client never touches sibling games' files and never silently discards files from an older broad history.
- Encoding `strict_scope` behind a new format number (and string `"2"` in remembered records) prevents older builds from silently stripping the flag and syncing broadly into a shared folder.

## Ruled out

- **Silently filtering out-of-scope remote paths during pull, push, or restore:** would hide unexpected server state and could drop saves that another client depended on.
- **Making `strict_scope` an optional field on format 1:** older builds ignore unknown manifest fields and would operate without the guard.
- **Requiring every port to move saves into separate directories:** breaks existing emulators and games whose saves layout already shares one folder.

## Risk

- Every client sharing a format-2 game must upgrade to a build with #303 before switching. An older client that already remembered a format-1 manifest for the same game id will keep syncing with that old record unless upgraded or given a fresh game id.
- Existing broad server histories cannot be pulled or restored under a strict manifest until inspected and migrated (or separated under new game ids).
