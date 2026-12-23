# save-relay

Share game saves between my machines through the service I pick once at setup (my own Nextcloud, Google Drive or Dropbox): the launcher pulls the newest saves before a game starts and pushes them after it quits. Built once, reused by every game port I maintain.

For Steam games without Steam Cloud, `save-relay steam-games` shows the store state and whether save-relay knows a saves folder. `save-relay install-wrap --no-steam-cloud` adds only games with a definite no and a known saves folder; unknown stays unknown. The panel also has an Add games view. See [`docs/wrap.md`](docs/wrap.md) and [`docs/panel.md`](docs/panel.md) for the browser and Game Mode flows. The Game Mode Steam-client callback is covered by automated tests and still needs a handheld check.

**Stage:** see `PIPELINE.md`.

## Install and remove, per platform

Save Relay runs from a plain download or comes bundled with a game. Download the matching asset and `SHA256SUMS` from the [releases](https://github.com/iannitram/save-relay/releases) page; check the original download before renaming or extracting it. Keep the executable in a stable folder: Steam launch options record its full path. Every release asset carries `LICENSE` and `NOTICE` (inside archives, built into the bare Windows and Linux binaries).

### Windows

Install: download `save-relay-<version>-x86_64-pc-windows-msvc.exe`. In PowerShell, run `Get-FileHash <file> -Algorithm SHA256` and compare it with the matching line in `SHA256SUMS`. Rename it to `save-relay.exe` and put it in a folder you keep, such as `%LOCALAPPDATA%\save-relay`, or beside a game. Run `.\save-relay.exe version` there; add the folder to PATH if you want to call it from elsewhere.

The Windows binary is unsigned by owner decision for 1.0 (Q6). SmartScreen may warn on first run: after checking the hash and source, choose **More info**, then **Run anyway** if you trust the download.

Remove: close Steam, run `.\save-relay.exe uninstall` from that folder (`save-relay uninstall` on PATH), then delete `save-relay.exe`. See the removal details below for optional sign-in cleanup.

### macOS (Apple Silicon)

Install: download `save-relay-<version>-aarch64-apple-darwin.zip`. Check its hash with `shasum -a 256 <file>` against `SHA256SUMS`, then open the zip (or use `ditto -x -k <file> .`). Put the extracted `save-relay` in `~/.local/bin` or another stable folder and run `./save-relay version` there. The zip preserves executable permissions and the signature.

A browser download may carry quarantine metadata, so Gatekeeper checks it on first run. The signed build is Developer ID signed and notarized by [`scripts/macos-sign.sh`](scripts/macos-sign.sh); the bare CLI cannot carry a stapled ticket, so Gatekeeper needs an online notarization check. The workflow can leave an rc or dry-run build unsigned when signing secrets are absent, but rejects an unsigned final tag. Check the release's signing status; these build rules do not record a successful signed release or a Mac device run. See [`docs/mac.md`](docs/mac.md) for bundled Mac ports.

Remove: close Steam, run `./save-relay uninstall` from its folder (`save-relay uninstall` on PATH), then delete the executable.

### Linux and SteamOS Desktop Mode

Install: download `save-relay-<version>-x86_64-unknown-linux-musl` and check it with `sha256sum -c --ignore-missing SHA256SUMS` in the download folder. Rename it to `save-relay`, put it in `~/.local/bin` or beside a game, then run `chmod +x save-relay` and `./save-relay version` there. The x86_64 musl binary is static and needs no matching glibc installation. Add its folder to PATH if needed.

Remove: close Steam, run `./save-relay uninstall` from its folder (`save-relay uninstall` on PATH), then delete the executable.

### SteamOS Game Mode (Decky)

Install: download `save-relay-decky-<version>.zip` and check its SHA-256 against `SHA256SUMS`. Install it with Decky Loader's option to install a plugin from a zip file (the menu names depend on your Decky Loader version and are not recorded in this repo). It carries its own Linux binary; see [`docs/panel.md`](docs/panel.md).

Remove: switch to Desktop Mode, close Steam, and run the plugin's `bin/save-relay uninstall` in a terminal (use the full path to that copy). Then return to Game Mode, press the three-dots quick access button, open Decky, its settings gear, **Plugins**, and uninstall **Save Relay**. `uninstall` prints those Decky removal directions; Decky removes the plugin itself.

### Games that bundle save-relay (including Android and iOS)

Install: nothing extra to install. The game includes the library; its own removal removes that copy. A thin app can also ask the library to install prepared game files from your chosen service, using the same sign-in. Those downloads are implemented in `src/gamefiles/`; see [`docs/assets.md`](docs/assets.md) for layout, resume and limits.

For game developers, pin a release tag and check the asset against `SHA256SUMS`. Android uses `save-relay-<version>-aarch64-linux-android.aar` with `kotlin-stdlib`, or `save-relay-<version>-aarch64-linux-android-java.aar` for an app without Kotlin (never both); see [`docs/android.md`](docs/android.md). iOS uses `save-relay-<version>-aarch64-apple-ios.zip`: link `lib/libsave_relay.a`, add `bindings/ios/SaveRelay.swift`, and point the import path at `bindings/ios` so its module map finds `include/save_relay.h`. Pass `SaveRelayKeychain()` or your own `SaveRelayCredentials`. There is no simulator slice or XCFramework. iOS is After 1.0 and not device-verified, the verify-and-publish entry point for files the app downloaded itself (`gameFilesPublishExternal`, #370) included.

Remove: remove the game through its normal removal flow. Cloud saves and sign-in grants at the service are separate; revoke access at the service if desired (see [`docs/PRIVACY.md`](docs/PRIVACY.md)).

### Supported OS versions and CPU types

These are the current release build targets, not device-verification claims. Sources: [release workflow](.github/workflows/release.yml), [`Cargo.toml`](Cargo.toml), [`scripts/android-aar.sh`](scripts/android-aar.sh), [`docs/android.md`](docs/android.md), [`docs/mac.md`](docs/mac.md) and [`bindings/`](bindings/).

| Platform | CPU / release target | OS version stated in the repo |
|---|---|---|
| Windows | x86_64 (`x86_64-pc-windows-msvc`); no arm64 asset | Minimum Windows version is not stated. |
| macOS CLI | Apple Silicon / arm64 (`aarch64-apple-darwin`); no Intel or Mac library asset | macOS 11.0 deployment target in `release.yml`. |
| Linux | x86_64 (`x86_64-unknown-linux-musl`); no aarch64 asset | Minimum distribution/kernel version is not stated. |
| SteamOS Desktop Mode and Game Mode | x86_64; Game Mode uses the same binary in Decky | Minimum SteamOS and Decky Loader versions are not stated. |
| Android library | arm64-v8a (`aarch64-linux-android`); no 32-bit ARM or x86 slice | Android 10 / API 29 minimum for the release AAR. CI's separate cross-build links for API 24; it does not lower the AAR minimum. |
| iOS library | arm64 devices (`aarch64-apple-ios`); no simulator slice | iOS 15.0 deployment target in `release.yml`; the example app also requires iOS 15 or later. |

### What the uninstall command removes

With Steam closed, `save-relay uninstall` restores the previous Steam launch options for every Steam user where Save Relay wrapped them. It keeps the newest three of its own `localconfig.vdf` backups per user and deletes older ones. `--dry-run` shows the plan; it refuses while Steam runs. Saves on this machine and on the service, the service folder, and the program file remain. Delete the program file yourself after running the command.

To also remove this machine's stored sign-in and save-relay state folders, use `save-relay uninstall --forget`; it asks first (`--yes` confirms, including for `--json`). It does not remove prepared game files from an app's download destination. Service setup is described in [`docs/services.md`](docs/services.md); security reports go through [`SECURITY.md`](SECURITY.md).

## Home-network hub

A build computer can publish prepared game files locally (`save-relay hub publish`) and serve them over your home network or tailnet (`save-relay hub serve`) to paired desktops, handhelds, and Android apps (`save-relay hub find`, `pair`, `pull`, and Kotlin `SaveRelay.hub*`) over an authenticated ChaCha20-Poly1305 channel without cloud accounts, internet exposure, or touching save sync. See [`docs/hub.md`](docs/hub.md) and [`docs/adr/0013-home-network-hub.md`](docs/adr/0013-home-network-hub.md); the hub is covered by CI tests and is not yet device-verified (#533, #536).

## Start here

- `IDEA.md`: the idea, in my words.
- `SPEC.md`: what it must do, what it won't do, and what 1.0 means.
- `ROADMAP.md` and `docs/code-map.md`: the plan and how the code is laid out; `docs/adr/`: the decisions behind it.
- `AGENTS.md`: rules for anyone, person or agent, changing the code.
- `CHANGELOG.md`: what changed and when.

## License

MIT.
