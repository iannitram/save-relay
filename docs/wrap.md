# Wrap a Steam game

Sync a game's saves every time Steam starts it.

## wrap

`wrap` pulls the saves from the server, runs the game as a child process with this terminal's input and output, and pushes after the game ends. The game's own exit code is the exit code. The game always starts. A conflict or held game becomes a pending choice; with no answer in 120 seconds the game starts on this machine's saves, and nothing on the server is overwritten.

```text
save-relay wrap -- %command%
```

Put that line in the game's Launch Options in Steam, or let `install-wrap` do it for you. `install-wrap` writes the full path to the program in place of `save-relay`. Options for `wrap` (`--game`, `--manifest`, `--saves-dir`) go before the `--`.

The executable must be named `save-relay` on Linux/macOS or `save-relay.exe` on Windows. Verify the downloaded release against `SHA256SUMS` before renaming it; put it in a stable directory on PATH. Steam records its full path, so leave it there after adding wraps. If you move it, remove and add the wraps again with the binary in its new location.

## Azahar in Steam

Desktop Azahar keeps one folder per title, so it has its own wrap, which takes the title ids of the games to sync (`save-relay 3ds list` shows them; `00040000e0000000` below stands for one, and more than one may be given):

```text
save-relay 3ds wrap 00040000e0000000 -- %command%
```

Set it as the launch option of the Steam entry that starts Azahar (with the full path of `save-relay` if Steam does not find it). It pulls each title, starts Azahar, and pushes each title after Azahar quits. It asks nothing: conflicts follow the 3DS rule (`docs/3ds.md`, "Desktop Azahar"). Azahar always starts; what could not be synced is a line on standard error. After Azahar quits, the push waits up to five seconds for its last process to go (an AppImage's mount helper outlives the emulator for a moment). The exit code is Azahar's. When Steam or Windows force-closes the launch, the sections on that below apply.

## install-wrap

`install-wrap` adds the wrap to the Launch Options of the games you name by Steam app id, or of every installed game save-relay knows with `--all-known`. `--dry-run` shows what would change and writes nothing. `--remove` takes the wrap back out.

Steam must be closed: save-relay refuses to run while Steam is open, and never closes Steam for you. Before the first change to each file it writes a backup beside it, named `localconfig.vdf.save-relay-<stamp>.bak`. Only one `install-wrap` runs at a time.

```text
save-relay install-wrap --dry-run 1234560
save-relay install-wrap 1234560
save-relay install-wrap --all-known --dry-run
save-relay install-wrap --remove 1234560
```

## which

`which` shows the saves folder save-relay will use for a game, and where it came from: your own manifest, or the ludusavi data. It works offline if the ludusavi data was fetched before. With no copy and no network it fails with `server_unreachable` (exit 5).

```text
save-relay which 1234560
```

## Games without Steam Cloud

`steam-games` lists installed Steam games, whether the public store says they use Steam Cloud, whether save-relay knows their saves folder, and whether they are already wrapped. Steam receives only the app ids needed for the store lookup. `unknown` means the store did not give a yes-or-no game answer; it is never treated as `no`.

`--no-steam-cloud` shows only games with a known `no` answer. `install-wrap --no-steam-cloud` wraps only those games whose saves folder is known. Unknown games and games without a known saves folder are reported as skipped. The command needs Steam closed, as described above, and does not wrap anything when the store answer is unknown.

```text
save-relay steam-games
save-relay steam-games --no-steam-cloud
save-relay install-wrap --no-steam-cloud --dry-run
save-relay install-wrap --no-steam-cloud
```

## Your own manifest

A manifest you wrote (`--manifest`) always wins over the ludusavi data. `--manifest` is remembered for that game id. `--saves-dir` only applies to ludusavi-found games or to a game without a manifest.

## Proton

On Linux, saves under the Proton prefix `steamapps/compatdata/<appid>/pfx` are read with the Windows folders mapped (`<winAppData>`, `<winDocuments>` and so on). The user is `steamuser`. Saves a game keeps in the Windows registry are not covered.

## Pending choices and answer

When the server has saves this machine does not, or another machine still has the game open, `wrap` stops and asks before the game starts. That is a pending choice. Answer it from another terminal or from the panel:

- two versions: `keep-server` uses the server's saves, `keep-local` keeps this machine's saves.
- open elsewhere: `wait` waits for the other machine, `play-anyway` starts now (you can lose the other machine's newest saves).

With no answer in 120 seconds the game starts on this machine's saves, and nothing on the server is overwritten. A conflict nobody answered stays pending; a held choice does not, because it is only asked before the game starts. `answer` with no pending choice exits 2.

A `pull` or `push` run by hand that leaves the saves in step, or a `restore` that succeeds, removes the pending choice, so a later `answer` exits 2. The choice stays after a conflict, a held game, a server that cannot be reached or a `restore` that failed, and after a `push` with nothing to do. While `wrap` waits for the answer, an answer it has not read yet stays too, and a `push` or `restore` does not remove a held choice.

A choice still pending after the wait (an unanswered conflict, or one the exit push found) is applied by `answer` itself, at once. Such a late answer starts no game, so it writes no open-elsewhere mark, and it clears the one the ended game left. While `wrap` still runs the game, `answer` applies nothing and exits 1 (`busy`), so the running game's saves are not replaced; answer after the game quits. An answer holds even when the server changed after the question, for example because the second cloud came back: `keep-local` publishes this machine's saves over a newer save from another device, and that save stays in the history. If the server cannot be reached, `answer` exits 5 (`server_unreachable`) and the choice stays pending.

```text
save-relay answer steam-1234560 keep-server
save-relay answer steam-1234560 play-anyway
```

## When the saves folder is unclear

`which <appid>` exits 2 with `save_location_unclear` when there is no single folder to use. `wrap` in that case prints the error and starts the game without sync (the game still starts; nothing is pushed). To fix it, write your own manifest for the game (see manifest.md) and pass it once: `wrap --manifest <file> -- %command%`. save-relay remembers it for that game.

A save path that cannot be resolved on this machine counts toward "exactly one" too: an unknown placeholder, a `<storeUserId>` with more than one Steam user, or a `<base>` with no appmanifest. With one resolvable folder and such a path beside it, the location is unclear, not that folder.

## A machine that has never run the game

The ludusavi data names the game's saves folder even where the game has never run. When a save path with a glob is the only one named (Hades on Linux: `~/.local/share/Hades/*.sav`), save-relay uses its folder without requiring it to exist. The first `wrap` (or `pull`) on that machine downloads the server's saves into the folder, creating it, and that first launch is not a conflict. A folder that did not exist when it was located is not remembered for the game: the next launch locates it again.

A save path with no glob that is not on disk yet (Hades' `Saved Games/Hades` on a machine that has not run it) stays `save_location_unclear` until the game has run once: it could be a folder or a file, and save-relay does not guess from the name.

Whether a Windows game runs under Proton comes from the launch (Steam sets `STEAM_COMPAT_DATA_PATH`), not from the prefix folder being on disk. If a Proton prefix folder and a native saves folder are both on disk, the location is unclear and the person says which with their own manifest; a leftover prefix never wins.

## When Steam force-closes the game (Linux, macOS)

On SIGINT (Ctrl-C in the terminal), SIGTERM or SIGHUP (Steam's force exit, a logout, a shutdown) `wrap` stops waiting, passes the signal on to the game, runs the exit push and clears this device's `playing.json` mark, then exits with 128 plus the signal number: 130 for SIGINT, 143 for SIGTERM and 129 for SIGHUP. A second signal while it does this ends `wrap` at once and leaves the mark, so the next launch handles it as an interrupted session.

The game has 3 seconds to exit after the signal. If it is still running, `wrap` kills and reaps it before pushing. A signal during the pull or the choice wait before the game starts is not handled.

## When the console closes (Windows)

On console close, logoff or shutdown, `wrap` waits up to 1 second for the game to exit on its own. GUI games do not receive console events. If the game is still running, `wrap` leaves it alone, skips the exit push and leaves `playing.json` for the next launch. If the game exits, `wrap` pushes its saves. The console handler waits for cleanup, including storage of any rotated refresh token, within one shared 4.5 second budget. A second event or an expired budget ends `wrap` immediately.

Ctrl-C and Ctrl-Break are the Windows counterparts of the termination signals on Linux and macOS (SIGINT, SIGTERM and SIGHUP there) and are handled like the close event: `wrap` stops waiting for the game, gives it the same 1 second to exit, runs the exit push, clears this device's `playing.json` mark, then exits 130 for Ctrl-C or 131 for Ctrl-Break (close, logoff and shutdown exit 128 plus the event number). A game sharing wrap's console receives the same Ctrl-C or Ctrl-Break; a game started without a console (a window game launched by Steam) never sees it through the console. A Ctrl-C or Ctrl-Break during the pull or the choice wait before the game starts is not handled.

Manual acceptance check (#264): the automated tests call the handler directly. In a disposable Windows console with a fixture game, check that a real console close reaches the registered `SetConsoleCtrlHandler` handler. Check both a game that exits on its own within the stop wait (complete save uploaded, mark cleared) and a GUI game that keeps running (game survives, no upload, mark retained). Check logoff and shutdown on a test session as well. These OS delivery checks remain manual and have not been run by the automated suite.
