# Manifest Format

A manifest is a small JSON file that each game port ships so a game joins with no code changes in save-relay.
There is one manifest per game, because each game has its own revision, history and conflicts.

## Fields

| Field | Description |
|-------|-------------|
| `format` | 1 normally; 2 with `strict_scope: true` |
| `id` | The game id: 1-64 characters of `a-z`, `0-9`, `-`, starting with a letter or digit, and not a Windows device name (`con`, `prn`, `aux`, `nul`, `com0`-`com9`, `lpt0`-`lpt9`). It names the game's folder on the server |
| `name` | A display name, not empty |
| `saves` | The saves folder template per platform; at least one, unless `saves_from` is set |
| `saves_from` | The only value is `"launcher"`: the launcher always passes `--saves-dir`, so `saves` may be `{}` |
| `include` | Glob patterns of the files that count as saves, relative to the saves folder; at least one |
| `exclude` | Patterns left out even when included |
| `strict_scope` | With format 2, must be `true`: reject remote revisions with paths outside these patterns; omitted or false for format 1 |

## Patterns

Glob patterns use these rules:
- `*` matches any characters inside one folder level
- `?` matches one character
- `**` matches any number of folder levels
- Patterns are relative to the saves folder, using `/` only
- Patterns may not start with `/`, contain `\`, or contain a `..` segment

## Machines with different patterns (S12)

The patterns are per machine: each machine reads its own manifest, and the server keeps only the file list of the current revision. When two machines' `include` or `exclude` differ, a file one machine does not scan can still be in the revision another machine pushed:

- A pull writes every file of the current revision to the saves folder, whatever this machine's patterns say, so the file is on disk here.
- Each sync, `status` and `restore` then treats such a file as part of this machine's saves, with whatever is on disk, when the current revision or the last sync names it. Unchanged since the last sync, it is not read as a change: a pull replaces it, or removes it when the other machine did, after the safety copy. Edited or deleted here, it is a change like any other: a push publishes the edit, and when the server changed too the launcher asks, and the side not kept stays in history.
- If a file of the current revision is missing from the saves folder (deleted by hand, or never pulled), a push does not go ahead: it fails with a message naming the files, and the server is left alone. Restore the current history entry, or make the two manifests agree. Answering a conflict with "keep local" brings the missing files down from the current revision first. A file this machine has under a name that differs only in case is not missing: the new revision holds this machine's name.
- A strict manifest (below) never reads outside its patterns, and refuses such a revision.

Keep the `include` and `exclude` lists the same on every machine that shares a game, so no file is ever left out of a push.

Symbolic links in the saves folder are never followed or uploaded; `push` and `status` name each one
skipped in `message` (`Symbolic links skipped: profile-link.`). The saves folder may itself be a link,
but a pull refuses (`io`, naming the path) if anything below it is one. A save set holding two paths that
differ only in case is refused before a push, because Dropbox, Windows and macOS would collide them into one file.
Before a pull or restore replaces or deletes saves it copies them, paths kept, into `<data>/save-relay/safety/<game>/<UTC stamp>/` (in an
app, the host's data folder): `safety_copy` in the report names it, `save-relay where` lists the newest three kept (K6). A failed copy, or a save the game wrote since the scan, stops it with nothing replaced.

## Placeholders

The following placeholders are supported:
- `{home}` - expands to the home directory
- `{data}` - expands to the data directory
- `{config}` - expands to the config directory
- `{documents}` - expands to the documents directory

### Linux
- Home: `$HOME`
- Data: `$XDG_DATA_HOME`, else `~/.local/share`
- Config: `$XDG_CONFIG_HOME`, else `~/.config`
- Documents: `~/Documents`

### Windows
- Home: `%USERPROFILE%`
- Data: `%LOCALAPPDATA%`
- Config: `%APPDATA%`
- Documents: `%USERPROFILE%\Documents`

### macOS
- Home: `$HOME`
- Data and config: `~/Library/Application Support`
- Documents: `~/Documents`

Any other `{...}` placeholder is an error.

## --saves-dir Override

A launcher that lets the player move the saves folder passes `--saves-dir <folder>`. It wins over the template. A `saves_from` game requires it.

### Ports with save slots

Pass the selected slot's folder as `--saves-dir <slot-folder>` and pass `--slot <n>` (`n` from 1
to 10) on every save-relay command for that game (`pull`, `push`, `status`, `history`, `repair`,
`restore`, `answer`, `picture`, and `wrap` with `--game`). Each slot gets the server and local id
`<game id>-slot-<n>` (for example `demo-game-slot-3`), with its own revision, history, mark and
last-sync record. The full `<game id>-slot-<n>` must still fit the 64-character id rule (so a base
id used with slots 1-10 is at most 56 characters, or 57 for 1-9). On the CLI, `--manifest` may
carry either `<game id>` or `<game id>-slot-<n>`. On the C interface (no `--slot` flag), put
`<game id>-slot-<n>` in the manifest's `id` and pass the same id to `save_relay_history`. If the
folder changes under one id, save-relay treats the old last-sync record as absent and uses
first-sync rules rather than comparing saves across folders.

For launchers adopting `v1.0.0-rc.2`, use the [versioned argv contract](../examples/slot-contract-v1.0.0-rc.2.json)
as an integration fixture. Substitute each placeholder in its own argument, and validate that
`data.game` is exactly `<game>-slot-<n>` on both successful and conflict responses. Keep the same
slot and folder when retrying a conflict. For `history`, pass the slot even though no folder is
needed. Test two distinct populated slots and an empty third, including history and conflict
resolution, before migrating an existing launcher; see [issue #301](https://github.com/iannitram/save-relay/issues/301).

The helper cannot tell whether an omitted `--slot` was accidental, because unslotted games may
move their saves folder. Do not infer slot identity from directory names; supply `--slot` (or a
slot-suffixed manifest id on the C interface) and check `data.game` on successful sync/history
reports, including conflict and held reports. Error envelopes have no `data.game`.

### Several games in one saves folder

For Uncharted's `SameAsWindows` layout the launcher passes the shared
`savedata/1/<title_id>` folder as `--saves-dir`. Use a distinct id and a disjoint prefix for each
game. For example, the following is the first game's manifest; use `uncharted-shared-2` and
`SAVEDATA02*/**` for the second, and `uncharted-shared-3` and `SAVEDATA03*/**` for the third:

```json
{
  "format": 2,
  "id": "uncharted-shared-1",
  "name": "Uncharted 1",
  "saves": {},
  "saves_from": "launcher",
  "include": ["SAVEDATA01*/**"],
  "exclude": ["**/*.tmp"],
  "strict_scope": true
}
```

These patterns leave `where.json`, temporary files, and the other games' prefixes outside the
scanned set. With `strict_scope`, sync and restore refuse a current revision or selected history
entry containing any path outside the patterns before transferring or publishing changes. They do
not silently discard those paths. Inspect and migrate any existing broad or shared history first.
Use the same patterns on every machine and keep the game ids and slot ids distinct.
Each game id (`<id>` or `<id>-slot-<n>`) holds one OS file lock (`<data>/locks/<game>.lock`) across `pull`, `push`, `checkpoint` and `restore`: different games (and different slots) never wait on each other, while a second sync of the same game waits up to 10 seconds and then fails with `busy` (exit code `1`, class `retryable`).

**Version requirement:** format 2 requires a build containing this feature on every client.
Version `v1.0.0-rc.2` and earlier reject format 2 in manifest files. Remembered format 2 records
encode the version as a string so older clients also reject them. Upgrade and verify all clients
before using a shared directory; old clients with a separate, previously remembered format 1
manifest remain unsafe. With format 1, S12 behavior above remains unchanged.
For launcher-managed slots, also pass the selected slot folder and `--slot <n>` as described above.

A 3DS title's id, `3ds-` and its 16-hex title id, has one fixed manifest (`docs/3ds-layouts.md`).

## Sidecar

The sidecar file is `.save-relay-meta.json`, in the saves folder. It is read at the start of each sync. If it is missing, nothing happens.

Fields are `place` (text) and `picture` (path relative to the saves folder). Unknown fields are ignored.

The `place` field has whitespace (including new lines) converted to one space, trimmed, and cut to 80 characters. An empty value means no place.

The `picture` field must be a JPEG or PNG file (checked by the file's first bytes, not its name). It must be at most 512 KiB; larger files are left out with a note. The path must be inside the saves folder: no leading `/`, no `\`, no `:`, no `..`.

The picture is copied into the save card in the history. It never stays in the saves folder.

Files named `.save-relay-*` are never treated as saves: scan and transfer skip them. Use `.save-relay-` as the prefix for the picture file so it is never synced as a save. Example file: `.save-relay-cover.jpg`.

A bad sidecar never fails a push: bad JSON or a bad picture path is left out and shows as a note in the message the push prints. A picture that cannot be read is left out with a note too.

```jsonc
{
  "place": "Example place",
  "picture": ".save-relay-cover.jpg"
}
```

## Examples

```json
{
  "format": 1,
  "id": "uncharted-1",
  "name": "Uncharted: Drake's Fortune",
  "saves": { "linux": "{data}/uncharted-pc/user", "windows": "{data}/uncharted-pc/user" },
  "include": ["Uncharted 1/SAVEDATA*/**"],
  "exclude": ["**/*.tmp"]
}
```

```json
{
  "format": 1,
  "id": "second-game",
  "name": "Second Game",
  "saves": { 
    "linux": "{documents}/second-game",
    "windows": "{documents}/second-game", 
    "mac": "{documents}/second-game"
  },
  "include": ["**"]
}
```

```json
{
  "format": 1,
  "id": "launcher-game",
  "name": "Launcher Game",
  "saves": {},
  "saves_from": "launcher",
  "include": ["**"]
}
```
