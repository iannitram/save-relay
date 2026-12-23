# iPhone relay-check test app

This is a device-only acceptance harness for #289 (Nextcloud) and #401 (Dropbox and Google Drive), not a production app. It uses a separate `relay-check` game, an app-private saves folder and the fixed remote root `save-relay-ios-check`. Never point it at real game saves. The Nextcloud app password and the Dropbox or Google Drive refresh token go through the host credential callback to the app's Keychain; the UI clears its password field when an operation begins. The app does not persist or print the password. The network adapter accepts HTTPS only and does not log headers or request bodies. Keep the displayed envelopes private and remove account details before posting evidence.

## Build and install

1. Download `save-relay-<version>-aarch64-apple-ios.zip` and `SHA256SUMS` from the [current release](https://github.com/iannitram/save-relay/releases) (`v1.0.0-rc.4` or later: the app calls `accountStatus()`, which `rc.2` lacks); verify the zip's SHA-256 against the matching line, then unzip it. Google Drive sign-in needs the library from a tagged release, because only that carries the Google client secret.
2. In Xcode on a Mac, create an iOS App project (SwiftUI, iOS 15 or later), delete its generated app and content-view Swift files, and add `RelayCheck.swift` from this folder plus `bindings/ios/SaveRelay.swift` from the extracted release. Add the extracted `lib/libsave_relay.a` under **Frameworks, Libraries, and Embedded Content**.
3. Set **Import Paths** (`SWIFT_INCLUDE_PATHS`) to the extracted `bindings/ios` directory. Keep its `module.modulemap` and `../../include/save_relay.h` at the release zip's original relative paths. Set a unique bundle identifier and select the owner's signing team. Select a physical iPhone and build/run. The asset has no simulator slice.
4. In the app, enter the HTTPS Nextcloud address, account and a dedicated app password. Tap **Setup** and confirm the JSON envelope has `ok: true`. The app cannot sign in on the owner's behalf; the owner supplies and enters the credential.

## Dropbox and Google Drive sign-in

**This sign-in path has never run on a device.** Whether an iOS app can receive the loopback redirect (`http://127.0.0.1:53710/`) is the open risk K21; only a device run can settle it. CI only type-checks the app. The tester signs in with their own account (no agent signs in).

Do the following once for **Dropbox** and once for **Google Drive**:

1. Tap **Sign in to Dropbox** (or **Sign in to Google Drive**). The sign-in page opens inside the app. Stay in the app: iOS can stop the listener of a suspended app.
2. Note the wording of the consent screen (M10): it should ask only for save-relay's own folder or files.
3. Approve. The browser should show "Return to the app"; tap **Done**. If Done was tapped before approving, tap **Cancel** and start again.
4. Check that **Result** shows the redirect line, an envelope with `ok: true`, and an account status naming the service.
5. Do the round trip below, with the Mac CLI set up on the same service and the same test root.

Record on #401: how the redirect arrived (or exactly what the browser showed instead), whether Google accepted the desktop client from an iPhone, the consent wording, the hashes, the release tag and the device and iOS versions. The envelopes name the account: remove it before posting. Never post a redirect address. If the browser cannot reach the app, record that; if iOS asks for local network access or refuses it, adding `NSLocalNetworkUsageDescription` to the app's Info.plist is the thing to try. A fix found on a device becomes its own issue.

## Round trip

On the Mac, use a test manifest with id `relay-check`, `saves_from: "launcher"`, and `include: ["**/*"]`; use a temporary saves directory holding only `check.txt`. Configure the Mac CLI with the **same** test root `save-relay-ios-check`, preferably under a separate test configuration, then push the test file. Record the `pushed` envelope and `shasum -a 256 check.txt`.

On the iPhone, tap **Pull**. Record the `pulled` envelope and displayed SHA-256; compare to the Mac hash. Change the **Contents for next push** field and tap **Write and push**. Record its envelope and SHA-256. On the Mac, pull into the test directory and compare its file hash to the iPhone's. Paste sanitized envelopes and hashes on #289 (Nextcloud) or #401 (Dropbox, Google Drive) and record the release tag and device/OS versions. A conflict or `ok: false` is not a passing round trip.

The automated workflow type-checks this source with the iOS SDK. It does not install or run the app, verify signing or Keychain behavior, or contact Nextcloud, Dropbox or Google Drive. The owner-device acceptance remains open until both directions are demonstrated.
