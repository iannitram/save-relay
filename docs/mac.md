# Save Relay in a Mac port

A Mac game port links save-relay as a Rust crate inside its own app bundle. That is a different thing from save-relay's own Mac release (M17), which is the signed and notarized arm64 CLI. This page is for the port. It records what ACNH-Universal learned shipping save sync on Apple Silicon Macs, so the next port does not learn it again (issue #355). None of it is device-verified in this repo: the sources are ACNH-Universal's commits, linked below.

## Linking

Pin save-relay to one commit, and turn on the two desktop features:

```toml
[target.'cfg(not(any(target_os = "ios", target_os = "android")))'.dependencies]
save-relay = { git = "https://github.com/iannitram/save-relay", rev = "<commit>", default-features = false, features = ["http", "keyring"] }
```

An iOS build of the same port leaves out `keyring` and brings its own `CredentialStore`. Move the pinned commit on purpose, in a change of its own, and say what it brings.

## Folders

`PathVars::current()` on a Mac puts `{data}` and `{config}` in `~/Library/Application Support`, and `AppDirs::from_vars` adds `save-relay` to both: the service choice and the last-synced records live in `~/Library/Application Support/save-relay`. The port's saves and settings go in its own folder beside it. Never write into the app bundle: its signature seals every file in it, and a changed bundle fails Gatekeeper's check again.

## Code identity and the keychain

`KeyringStore` keeps the login in the login keychain, and macOS ties a keychain item to the code identity of the program that wrote it. What the person sees after an update depends on how the app is signed:

| Signature | After an update |
|---|---|
| Ad hoc (`codesign -s -`) | A new identity every build: the Mac asks for the login password before save sync can read its login, after every update. |
| A self-signed certificate that stays the same | The same identity every build: the Mac asks once per program; **Always Allow** keeps the access through later updates. |
| Developer ID | Also a stable identity; expect the same as a self-signed certificate (not tried by a port yet). |

A port that cannot keep one certificate, or does not want the one prompt, can keep the login in a private file instead: `creds::FileStore` (one `0600` file, in a `0700` folder it makes) under `creds::MigratingStore`, with `KeyringStore` behind it. The first read after the change moves an existing login out of the keychain (the last prompt), and signing out deletes the file. These types come with #342. ACNH-Universal made this change in its #431 by the owner's choice; save-relay's own CLI keeps the keychain (M6).

```rust
let creds = save_relay::creds::MigratingStore::new(
    save_relay::creds::FileStore::new(port_data_dir.join("save-sync-login.json")),
    save_relay::creds::KeyringStore::new(),
);
```

**One store for every program.** A port usually has more than one program reading the login: a launcher, the game, a command line. They must all pick the same store from one function. If one reads the file and another the keychain, the second asks for the password or finds no login.

## The exit push

The push at exit has to run on every way out of the game. On a Mac that is Cmd-Q, the app menu's Quit **and** the window's close button. SDL reports the close button as `SDL_EVENT_WINDOW_CLOSE_REQUESTED`, not `SDL_EVENT_QUIT`, so a port that pushes on quit only must handle both.

## Sources

- Linking at a pinned commit: ACNH-Universal `crates/core/Cargo.toml`.
- Signing with a stable certificate, ad hoc otherwise (ACNH #431): https://github.com/iannitram/ACNH-Universal/commit/bd160512934a757da47c012b8663dd334eb83de5
- The login file and the move out of the keychain (ACNH #431): https://github.com/iannitram/ACNH-Universal/commit/1a3bbc63d2b67368767b3b48d889effa012a4577
- One store for the launcher and the command line (ACNH #431): https://github.com/iannitram/ACNH-Universal/commit/4009970b4e2ccf8a534ff882bccf0fb90ae6354e
- The close button runs the exit push (ACNH #432): https://github.com/iannitram/ACNH-Universal/commit/367d2a9c1335ddad6f851c9096b46fc532498773
