# Android harness: round trip with a PC

The debug harness in this folder (`CheckActivity`) runs one save-relay check per `adb shell am start`; [docs/android.md](../../../docs/android.md#the-debug-harness-device-checks-over-adb) lists every check. This page is the steps for the Android device round trip of #389: a save pushed from a PC pulls on the phone or tablet through the release `.aar`, and back. It also holds the steps for the Dropbox and Google Drive sign-in of #388. **Nothing on this page has been run yet**: no Android device and no server sign-in were used to write it.

The harness is test-only and never shipped. Use the test game `android-check`, an empty test folder on the PC and the test root `save-relay-android-check`. Never point it at real saves.

## Nextcloud over `http://` only

The harness cannot sync with an `https://` Nextcloud. It sends `https://` through `HttpUrlConnectionHost`, and Android's `HttpURLConnection` cannot send the WebDAV methods the sync needs (PROPFIND, MKCOL, MOVE, COPY). It sends those over plain `http://` only (`CleartextTestHost`).

The steps below use a throwaway Nextcloud test server that the PC reaches at `http://localhost:8080`, and `adb reverse` so that the device reaches the same address over the adb connection. A run against a server that only speaks `https://` needs a harness change first.

## Build

1. From the release under test, download `save-relay-<version>-aarch64-linux-android.aar` and `SHA256SUMS`, and check the file (M20 is about the release asset, so do not build the `.aar` yourself):

   ```sh
   sha256sum -c --ignore-missing SHA256SUMS
   ```

2. From the root of a checkout of this repository, build the APK. You need a JDK 17, a Kotlin compiler, and the Android SDK's `platforms/android-35` and `build-tools`:

   ```sh
   AAR=/path/to/save-relay-<version>-aarch64-linux-android.aar \
     ANDROID_JAR=/path/to/sdk/platforms/android-35/android.jar \
     BUILD_TOOLS=/path/to/sdk/build-tools/<build-tools-version> \
     KOTLINC=/path/to/kotlinc/bin/kotlinc \
     OUT_DIR=build/example \
     bash bindings/android/example/build.sh
   ```

   `JAVA_HOME` is optional (without it `keytool` comes from `PATH`). A compile error against an older `.aar` means the harness uses a call that release does not have: take a newer release.

## Install

Use an arm64 device with Android 10 or later and USB debugging on.

```sh
adb install -r build/example/save-relay-check.apk
adb shell am start -n org.saverelay.example/.CheckActivity --es check interfaceVersion
adb logcat -d -s SaveRelayCheck
```

A `RESULT interfaceVersion {"ok":true,...}` line shows that the library loaded. Every check also writes its envelope to `files/results/<check>.json`:

```sh
adb shell run-as org.saverelay.example cat files/results/interfaceVersion.json
```

Each build signs with a new debug key, so a rebuilt APK does not install over the old one: run `adb uninstall org.saverelay.example` first (it deletes the app's data).

## Set up

Make a throwaway account on the test server, or at least a throwaway app password. **`adb` records the whole `am start` command line, password included, in the device's log.**

```sh
adb reverse tcp:8080 tcp:8080
adb shell am start -n org.saverelay.example/.CheckActivity --es check setup \
  --es server http://localhost:8080 --es user USER --es password APP_PASSWORD \
  --es device android-check --es root save-relay-android-check
adb shell run-as org.saverelay.example cat files/results/setup.json
```

On the PC, use the CLI from the same release, with a separate configuration (Linux shown; on another system use a PC user account with no save-relay setup). The two variables separate only save-relay's configuration and data folders, **not the sign-in**: that goes to the system's credential store, here under `USER@localhost:8080`. Pick a `USER` that no setup of your own on this PC uses at that address, because `setup` replaces that entry and `sign-out` deletes it. The password is read from standard input:

```sh
export XDG_CONFIG_HOME="$PWD/pc-config" XDG_DATA_HOME="$PWD/pc-data"
read -rs APP_PASSWORD
printf '%s\n' "$APP_PASSWORD" | save-relay setup --service nextcloud \
  --server http://localhost:8080 --user USER --root save-relay-android-check --password-stdin
```

## PC to Android

The manifest has the same id and include rules as the one `CheckActivity` builds for `--es game android-check`:

```sh
cat > android-check.json <<'JSON'
{"format":1,"id":"android-check","name":"Harness test game","saves":{},"saves_from":"launcher","include":["**/*"]}
JSON
mkdir pc-saves
echo from-pc > pc-saves/check.txt
save-relay push android-check --manifest android-check.json --saves-dir pc-saves --json
sha256sum pc-saves/check.txt
```

Then pull on the device and hash the file there (the harness keeps the game's saves in `files/saves/android-check` and shows no hash itself):

```sh
adb shell am start -n org.saverelay.example/.CheckActivity --es check pull --es game android-check
adb shell run-as org.saverelay.example cat files/results/pull.json
adb shell run-as org.saverelay.example sha256sum files/saves/android-check/check.txt
```

The envelope's `action` is `pulled` and the two hashes are the same.

## Android to PC

```sh
adb shell "run-as org.saverelay.example sh -c 'echo from-android > files/saves/android-check/check.txt'"
adb shell am start -n org.saverelay.example/.CheckActivity --es check push --es game android-check
adb shell run-as org.saverelay.example cat files/results/push.json
adb shell run-as org.saverelay.example sha256sum files/saves/android-check/check.txt
save-relay pull android-check --manifest android-check.json --saves-dir pc-saves --json
sha256sum pc-saves/check.txt
```

The device's envelope says `pushed`, the PC's says `pulled`, and the two hashes are the same. A `conflict`, a `held` or `"ok":false` is not a passing round trip.

## Where the secret is kept

Run this after the last check and before you clean up. It names the files in the app's private folder that hold the app password, and prints no password (run it in the PC shell of [Set up](#set-up), which has `APP_PASSWORD`):

```sh
adb shell run-as org.saverelay.example grep -rlF -e "$APP_PASSWORD" files
```

The only line must be `files/save-relay-credentials`, the file of the harness's credential callback. Any other file (the configuration, the data folder, a result) means the password leaked there. No line at all means the check did not work: that file percent-encodes its values, so use an app password made by Nextcloud (letters, digits and dashes), not one with other characters.

Never post the contents of `files/save-relay-credentials`.

## Evidence

Post on #389, with account names, addresses and passwords removed:

- the release tag and the `.aar`'s SHA-256;
- the device and its Android version;
- the `setup`, device `pull` and `push` envelopes, and the PC's `push` and `pull` envelopes;
- all four hashes;
- the output of [Where the secret is kept](#where-the-secret-is-kept);
- that the server was a test server over `http://` through `adb reverse`.

Afterwards: `save-relay sign-out` on the PC (in the same shell), `adb uninstall org.saverelay.example`, `adb reverse --remove tcp:8080`, and delete the app password.

## Dropbox and Google Drive sign-in

The steps for #388, on top of the build and install above; the owner signs in. `https://` is fine here: these services need only methods `HttpURLConnection` can send.

**Use a throwaway Dropbox or Google account**, on the device and on the PC. On the PC, `XDG_CONFIG_HOME` and `XDG_DATA_HOME` do not separate the sign-in: the system's credential store keeps one per service and account for the whole PC user. If you already use save-relay there with the same account, the test `setup` replaces your real sign-in, and the closing `sign-out` revokes and deletes it. A PC user account with no save-relay setup avoids the replaced entry, but not the revocation: revoking at the service can also end that account's save-relay sign-ins on other devices.

**Google Drive needs the `.aar` of a tagged release**: only that build carries the Google client secrets. Do one service at a time, and start each from an empty app:

```sh
adb shell pm clear org.saverelay.example
adb logcat -c
adb shell am start -n org.saverelay.example/.CheckActivity --es check signIn --es service dropbox \
  --es device android-check --es root save-relay-android-check
```

For Google Drive:

```sh
adb shell am start -n org.saverelay.example/.CheckActivity --es check signIn --es service gdrive \
  --es device android-check --es root save-relay-android-check
```

A browser page opens on the device. Before you allow, record the consent screen's wording: only the narrow access should be asked for (M10: Dropbox's app folder, Drive's `drive.file`). After you allow, the browser should come back to the app by itself, or through the page's "Back to the app" button. Then:

```sh
adb logcat -d -s SaveRelayCheck
adb shell run-as org.saverelay.example cat files/results/signIn.json
```

The result is `accountStatus()` with `"configured":true`. To give up on a waiting sign-in, run the line below; do not start other checks while the browser page is open, because a new start closes it.

```sh
adb shell am start -n org.saverelay.example/.CheckActivity --es check signInCancel
```

Then the round trip, both ways, with the PC set up on the same service, throwaway account and root. Work in a new, empty folder on the PC for each service, export `XDG_CONFIG_HOME` and `XDG_DATA_HOME` there as under [Set up](#set-up), and delete a `save-relay-android-check` folder that an earlier run left on the service:

```sh
save-relay setup --service dropbox --root save-relay-android-check
```

(or `--service gdrive`). Run [PC to Android](#pc-to-android) and [Android to PC](#android-to-pc) as written, with the same `pull` and `push` checks and hashes.

After the last sync, name the files that hold the device's refresh token. The script runs on the device and prints file names only; it searches for the end of the token, after any percent-encoded character:

```sh
adb shell run-as org.saverelay.example sh <<'SH'
token=$(sed -n -e '/^dropbox%3A/!{/^gdrive%3A/!d;}' -e 's/^[^=]*=//' -e 's/.*%[0-9A-F][0-9A-F]//' -e p files/save-relay-credentials)
grep -rlF -e "$token" files
SH
```

The only line must be `files/save-relay-credentials`. A list of every file means no token was found, so the check did not work.

Run `save-relay sign-out` on the PC only after the device's last check: signing out asks the service to revoke the sign-in, which can end the device's too.

Post on #388, for each service: the release tag, the device and Android version; how the redirect arrived (the `LOOPBACK` and `RETURN` lines, and whether the button was needed); whether Google accepted the desktop client from the device (a refusal is an owner step in the Google console); the consent screen's wording; the envelopes without account details; the hashes in both directions; and the names of the files that hold the token (never the credential file's contents).
