# save-relay

Share game saves between my machines through the service I pick once at setup (my own Nextcloud, Google Drive or Dropbox): the launcher pulls the newest saves before a game starts and pushes them after it quits. Built once, reused by every game port I maintain.

For Steam games without Steam Cloud, `save-relay steam-games` shows the store state and whether save-relay knows a saves folder. `save-relay install-wrap --no-steam-cloud` adds only games with a definite no and a known saves folder; unknown stays unknown. The panel also has an Add games view. See [`docs/wrap.md`](docs/wrap.md) and [`docs/panel.md`](docs/panel.md) for the browser and Game Mode flows. The Game Mode Steam-client callback is covered by automated tests and still needs a handheld check.

**Stage:** see `PIPELINE.md`.

## Install

Download the binary for your system and `SHA256SUMS` from the [releases](https://github.com/iannitram/save-relay/releases) page, and check the file before use. On Linux, run `sha256sum -c --ignore-missing SHA256SUMS` in the folder that holds the download and `SHA256SUMS`. Then run `chmod +x save-relay-<version>-x86_64-unknown-linux-musl` before you run it. On Windows, run `Get-FileHash <file> -Algorithm SHA256` and compare the hash with the matching line in `SHA256SUMS`. After checking the original download, rename it to `save-relay` on Linux/macOS or `save-relay.exe` on Windows and place it in a stable directory on your PATH. Steam launch options record its full path, so keep it there after wrapping games. The Linux binary is x86_64 and static, so it needs no system libraries; the Windows binary is x86_64 and unsigned by my decision for 1.0, so SmartScreen warns on first run (More info, then Run anyway, after checking the hash). On a Mac, 1.0 supports the arm64 command-line tool on Apple Silicon only (`SPEC.md` M17, narrowed 2026-11-25): the release workflow builds it and signs and notarizes it when the Apple secrets are set, but no signed build has shipped yet and the Mac build is not yet supported. Progress is in #238. From the next release the Mac download is `save-relay-<version>-aarch64-apple-darwin.zip`, so the executable bit survives: open it, and put the `save-relay` inside where you keep it; a final (non-rc) tag cannot ship it unsigned (#374). There is no Mac library asset and no Intel build. Every asset carries `LICENSE` and `NOTICE`: inside each zip, and built into the Linux and Windows binaries.

iOS is a Must for 1.0 (my ruling of 2026-11-17, `SPEC.md` M18): the release asset is #288 and the first iPhone round trip is #289. An iOS port pins a tag and does not build save-relay from source: download `save-relay-<version>-aarch64-apple-ios.zip` and `SHA256SUMS` from that tag's release, check the zip against `SHA256SUMS` (`shasum -a 256 -c --ignore-missing SHA256SUMS`), unzip it, link `lib/libsave_relay.a` and add `bindings/ios/SaveRelay.swift` to the app. For the credentials, pass `SaveRelayKeychain()` from that file (the Keychain, readable after the first unlock so a background push works), or your own `SaveRelayCredentials`. The zip keeps the repo's layout (`include/save_relay.h`, `bindings/ios/module.modulemap`), so the module map's `../../include/save_relay.h` resolves; point the app's import path at `bindings/ios`. An `rc` tag before `v1.0.0` (`v1.0.0-rc.2` or later) carries it. There is no simulator slice or xcframework. Android is a Must for 1.0 (my ruling of 2026-11-25, `SPEC.md` M20): the release workflow builds `save-relay-<version>-aarch64-linux-android.aar` (the library, the Kotlin wrapper, minimum API level 29; #375, `docs/android.md`), and the first tag after it carries it. The C-interface library builds for both are #49 and the bindings on top of them are #254. Thin apps on both also use the library to install their prepared game files (`SPEC.md` M19; #309, #310).

## Remove

With Steam closed, run `save-relay uninstall`. It puts every Steam launch option back to what it was before Save Relay wrapped it (for every Steam user), keeps the newest three of its own `localconfig.vdf` backups per user and deletes older ones, and tells you what it left: your saves (on this machine and on the service, never deleted), the Save Relay folder on the service, and the program file, which you delete yourself. `--dry-run` shows the plan. It refuses while Steam runs. It also says how to remove the Decky plugin in Game Mode (Decky's plugin list does that). To also remove this machine's stored sign-in and its save-relay state folders, add `--forget`; it asks first (`--yes` answers for you). Run `uninstall` before deleting the program.

## Start here

- `IDEA.md`: the idea, in my words.
- `SPEC.md`: what it must do, what it won't do, and what 1.0 means.
- `ROADMAP.md` and `docs/code-map.md`: the plan and how the code is laid out; `docs/adr/`: the decisions behind it.
- `AGENTS.md`: rules for anyone, person or agent, changing the code.
- `CHANGELOG.md`: what changed and when.

## License

MIT.
