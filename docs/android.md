# Android integration notes

Android apps link `libsave_relay.a` (built with `--no-default-features --features ffi`), compile `bindings/android/src/main/cpp/save_relay_jni.c`, and call it through `org.saverelay.SaveRelay` and `org.saverelay.SaveRelayHost` (`bindings/android/src/main/kotlin/org/saverelay/`).

This note records platform rules verified on Android 15 (API 35) devices so every host app avoids the same pitfalls.

## Browser OAuth (`signInStart` / `signInFinish`) on Android 15+

Dropbox and Google Drive sign-in use PKCE in the system browser, returning to a loopback address (for Dropbox, `http://127.0.0.1:53710/`) served by a `ServerSocket` in the app.

**Do not call `signInFinish(redirectUrl)` inside the loopback HTTP handler while the browser is still in the foreground.**

- ~5 seconds after the browser takes the foreground, Android 15's network policy marks an app without an active foreground service as `blocked=APP_BACKGROUND` (`dumpsys connectivity`).
- Loopback (`127.0.0.1`) still reaches the app's `ServerSocket`, so the OAuth redirect arrives while the app is still backgrounded.
- Outbound DNS/HTTPS from the backgrounded app is blocked by Android's UID firewall, causing `POST https://api.dropboxapi.com/oauth2/token` to fail with `UnknownHostException: Unable to resolve host "api.dropboxapi.com": No address associated with hostname`.

### Required flow

1. **Return to the app first.** When the loopback handler receives the matching `state` and `code`, immediately reply with an HTML page that redirects back to the app via an `intent://` URI (plus a manual "Back to app" button in case the browser blocks auto-redirect) and close the client socket.
2. **Reuse the host Activity.** Mark the Activity that handles the return `intent://` scheme with `android:launchMode="singleTask"` in `AndroidManifest.xml` so the browser brings the existing Activity back to the front instead of spawning a second instance on top of the browser's task.
3. **Wait for foreground (or a foreground service).** Track `onResume()` / `onPause()` on the host Activity. Wait until the Activity is foregrounded (or a foreground service is running) before calling `signInFinish(redirectUrl)` on a worker thread.
4. **Retry briefly on network errors.** `netd` lifts the UID background firewall rule as the Activity resumes; if the first `signInFinish` call races it, sleep briefly (e.g., 300 ms) and retry up to a few times. `save_relay_sign_in_finish` preserves the pending sign-in state on `server_unreachable` and `server_error` specifically so retries with the same `redirectUrl` work without restarting OAuth.

### The reference helper: `LoopbackSignIn`

`bindings/android/src/main/kotlin/org/saverelay/LoopbackSignIn.kt` does steps 1-4 for you (ported from ACNH-Universal's Dropbox sign-in, #346). It uses no Android SDK class, so the app supplies the three Android parts:

```kotlin
val signIn = LoopbackSignIn(
    relay,                                   // the app's one SaveRelay
    returnLink = "intent://signed-in#Intent;scheme=myapp;package=com.example.myapp;end",
    words = LoopbackSignIn.Words(appName = "My App"),
)
// Activity.onResume / onPause
signIn.setForeground(true)  /  signIn.setForeground(false)
// on a worker thread
val gen = signIn.start("dropbox", device = "Android") { url -> openInCustomTab(activity, url) }
val failure = signIn.await(gen)            // null: signed in and set up
// a Cancel button
signIn.cancel(gen)
```

- `start` answers the browser's redirect with a page that opens `returnLink` (and a button for a browser that asks for a tap first), waits for `setForeground(true)` (or `hasNetwork`, for an app whose foreground service already runs), then calls `signInFinish`, up to 4 times 300 ms apart while the answer is `server_unreachable` or `server_error`.
- A request without this sign-in's `state` (a favicon, a preconnect, an older sign-in's page reloaded) gets a 404 page and the helper keeps listening; a newer `start` supersedes an older one.
- Nothing is logged: not the redirect, the code, the state or a token.

### Open the page in a Custom Tab

Open the sign-in page in a Chrome Custom Tab (`androidx.browser.customtabs.CustomTabsIntent`, or an `ACTION_VIEW` intent with the `android.support.customtabs.extra.SESSION` extra set) and fall back to the default browser only when no Custom Tab provider is installed. In ACNH-Universal's tests, Firefox as the default browser answered Dropbox's Allow with a 404 page instead of following the loopback redirect (ACNH-Universal #673/#737, [`78bf40c`](https://github.com/iannitram/ACNH-Universal/commit/78bf40c1da71aae4f083ea9aa81de35f8e8f4249)). That finding is from one app's testing, not a run recorded here.

### Return through a separate activity

The return link needs an activity with a `BROWSABLE` filter. Give that filter to a small exported activity that forwards only the link's `Uri` to the main `singleTask` activity and finishes, rather than to the main activity itself, so nothing else a web page puts in an intent reaches it (ACNH-Universal #364, [`fbe8999`](https://github.com/iannitram/ACNH-Universal/commit/fbe89998)):

```xml
<activity android:name=".SignInReturn" android:exported="true" android:noHistory="true"
          android:excludeFromRecents="true" android:theme="@android:style/Theme.Translucent.NoTitleBar">
    <intent-filter>
        <action android:name="android.intent.action.VIEW"/>
        <category android:name="android.intent.category.DEFAULT"/>
        <category android:name="android.intent.category.BROWSABLE"/>
        <data android:scheme="myapp" android:host="signed-in"/>
    </intent-filter>
</activity>
```

## `SaveRelayHost.http` with `HttpURLConnection`

- **Dropbox bodyless `POST` requests:** Android's `HttpURLConnection` sets `Content-Type: application/x-www-form-urlencoded` on a `POST` that has no `Content-Type` header, which Dropbox's download and list RPCs reject with HTTP 400 (their arguments travel in `Dropbox-API-Arg`). When `method` is `POST` and the caller did not supply `Content-Type`, set `Content-Type: application/octet-stream`.
- **Empty request bodies:** Only call `setDoOutput(true)` and `setFixedLengthStreamingMode(body.size)` when `body.isNotEmpty()`.
- **No transparent gzip:** If the caller did not set `Accept-Encoding`, set `Accept-Encoding: identity` so response bytes and lengths match what the server sent.
- **Diagnostics without leaking secrets:** Catch `Throwable` (not only `Exception`) and log the exception class, a sanitized message, HTTP method, and a sanitized URL. Remove the query, fragment, and userinfo; redact sensitive path components and secrets from the message as well, or omit the message/path if they cannot be safely sanitized. Never log headers, bodies, authorization codes, or tokens. Returning `null` without diagnostics reduces every failure to `"the app's network call failed"`.

### A ready host: `HttpUrlConnectionHost`

`bindings/android/src/main/kotlin/org/saverelay/HttpUrlConnectionHost.kt` follows the rules above and the game-file contract of `SaveRelay.gameFilesDownload` (it sends `Range` and `If-Match` as given, returns every header, follows no redirect, and hands back `maxResponseBytes + 1` bytes of an over-long answer so the core refuses it as too large instead of retrying). Ported from ACNH-Universal's host (#347):

```kotlin
val files = context.filesDir
val host = HttpUrlConnectionHost(
    FileCredentialStore(File(files, "save-relay-credentials")),
    log = { Log.w("save-relay", it) },
)
val relay = SaveRelay(files.path, "$files/relay-data", "$files/relay-config", null, host)
```

- **Methods.** Android's `HttpURLConnection` sends GET, POST, PUT, DELETE, HEAD and PATCH: enough for Dropbox and Google Drive. Nextcloud's WebDAV also needs PROPFIND, MKCOL, MOVE and COPY, so an app that offers Nextcloud writes its host on a client that sends any method (OkHttp, for example); this one answers such a request as a transport failure and says why in `lastFailure`.
- **Logging.** One line per failure: the exception's class, the method and the server's scheme and host. Never a path, query, header, body or token.
- **`open(url)`** can be overridden to send over one network (`Network.openConnection`, for a Wi-Fi-only download) or through a proxy.

### Credentials: `FileCredentialStore`

The same file holds `FileCredentialStore`: the refresh token and any app password in one file in the app's private files folder, readable by the app's user only, replaced through a flushed temporary file so a crash never leaves half of it. A file it cannot read is a credential store failure, not "signed out". Keep it out of cloud backup and device transfer, because a refresh token belongs to one device (`android:dataExtractionRules`, Android 12 and later; `android:fullBackupContent` before):

```xml
<data-extraction-rules>
    <cloud-backup>
        <exclude domain="file" path="save-relay-credentials"/>
    </cloud-backup>
    <device-transfer>
        <exclude domain="file" path="save-relay-credentials"/>
    </device-transfer>
</data-extraction-rules>
```

