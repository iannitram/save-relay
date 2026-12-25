# Android integration notes

Android apps call save-relay through `org.saverelay.SaveRelay`, `org.saverelay.SaveRelaySession`, and `org.saverelay.SaveRelayHost` (`bindings/android/src/main/kotlin/org/saverelay/`) over the JNI file `bindings/android/src/main/cpp/save_relay_jni.c` and the C interface (`--no-default-features --features ffi,hub`). Take them from a release's `.aar` (below), or, for an app without Kotlin, the Java classes of its `-java.aar` (`org.saverelay.SaveRelay` and `SaveRelayHost` in Java, see "The Java artifact" below), or build them from source: link `libsave_relay.a` and compile the JNI file.

## The release asset

**Minimum API level: 29 (Android 10).** It is the floor of the phone ports that use save-relay (ACNH-Universal and Azahar both have `minSdk 29`); the `.aar`'s manifest declares it and the library is linked for `aarch64-linux-android29`. 64-bit ARM only (`arm64-v8a`): no 32-bit ARM or x86 slice, so no emulator image other than an arm64 one.

Each release tag carries `save-relay-<version>-aarch64-linux-android.aar` (#375), built and checked by `scripts/android-aar.sh` in the release workflow, and, from the release that adds #507, its Java twin `save-relay-<version>-aarch64-linux-android-java.aar` (see "The Java artifact" below). Check each against the release's `SHA256SUMS` (`sha256sum -c --ignore-missing SHA256SUMS`) before you use it. Inside the Kotlin `.aar`:

| Entry | What |
|---|---|
| `AndroidManifest.xml` | package `org.saverelay`, `minSdkVersion` 29, `android.permission.INTERNET` and `android.permission.CHANGE_WIFI_MULTICAST_STATE` (#535) |
| `classes.jar` | the Kotlin wrapper: `SaveRelay`, `SaveRelaySession`, `SaveRelayLibrary`, `SaveRelayHost`, `HubMulticastLock`, `MulticastLockProvider`, `HttpUrlConnectionHost`, `FileCredentialStore`, `LoopbackSignIn`, `GameFilesWorker`, `GameFilesNetwork`, `GameFilesDownloadJob`, `GameFilesDownloadService` |
| `jni/arm64-v8a/libsave_relay.so` | the JNI file and the C interface in one library, the name `System.loadLibrary("save_relay")` loads; 16 KB page aligned; only `JNI_OnLoad`, `Java_org_saverelay_SaveRelay_*`, and `Java_org_saverelay_SaveRelaySession_*` entries are exported |
| `R.txt` | empty: no resources |
| `LICENSE`, `NOTICE` | save-relay's licence and the projects it uses |
| `sources/` | what the binary parts are built from: `kotlin/org/saverelay/*.kt`, `cpp/save_relay_jni.c`, `include/save_relay.h` |

With Gradle, put the file in the app module's `libs/` and depend on it and on the Kotlin standard library, which the `.aar` does not carry (a Kotlin app has it already):

```kotlin
dependencies {
    implementation(files("libs/save-relay-1.0.0-aarch64-linux-android.aar"))
    implementation("org.jetbrains.kotlin:kotlin-stdlib:2.0.21") // or newer
}
```

Restrict the app's ABIs to `arm64-v8a` (`ndk { abiFilters += "arm64-v8a" }`), or the other ABIs install without the library and `SaveRelay` fails to load. Without Gradle's `.aar` support, unzip it: put `classes.jar` on the compile classpath and `libsave_relay.so` in the APK's `lib/arm64-v8a/`. An app that calls the C interface from its own native code builds from source instead: the `.so` keeps the `save_relay_*` symbols to itself.

This note records host-integration guidance for Android 10 through Android 17 (including Android 15, API 35, and the Galaxy Tab S12+ target), including lessons from the linked ACNH-Universal work. There is no recorded Android device run in this repo; builds and automated tests do not establish device verification.

## The Java artifact (an app without Kotlin)

An app that has no Kotlin compiler, stdlib or build step for it takes the Java twin instead of the Kotlin `.aar`: `save-relay-<version>-aarch64-linux-android-java.aar` (#507). It is a second release asset next to the Kotlin one, not an addition to it. **Use one of the two `.aar` files, never both:** they declare the same classes (`org.saverelay.SaveRelay` and the rest) and carry the same `jni/arm64-v8a/libsave_relay.so`, so an app with both fails to build on the duplicates.

Pick the Java artifact when the app is written in Java, or its build compiles with `javac` and `d8` alone. Pick the Kotlin `.aar` when the app already uses Kotlin: it adds the ready pieces listed below, which the Java artifact does not carry.

| Entry | What |
|---|---|
| `AndroidManifest.xml` | package `org.saverelay`, `minSdkVersion` 29, `INTERNET` and `CHANGE_WIFI_MULTICAST_STATE`, the same as the Kotlin `.aar` |
| `classes.jar` | the Java 8 classes: `SaveRelay`, `SaveRelayHost`, `SaveRelayResponse`, `SaveRelayLibrary`, `HubMulticastLock`, `MulticastLockProvider`, and the package-private `JniHostBridge` |
| `jni/arm64-v8a/libsave_relay.so` | the same library as the Kotlin `.aar`, byte for byte (the one `System.loadLibrary("save_relay")` loads) |
| `R.txt`, `LICENSE`, `NOTICE` | empty, and save-relay's licence and the projects it uses |
| `sources/java/org/saverelay/*.java`, `sources/cpp/save_relay_jni.c`, `sources/include/save_relay.h` | what the binary parts are built from; no Kotlin sources |

What it does **not** carry, so the app writes or omits these itself: `HttpUrlConnectionHost`, `FileCredentialStore`, `LoopbackSignIn`, `SaveRelaySession`, the game-file download shells and worker (`GameFilesWorker`, `GameFilesDownloadJob`, `GameFilesDownloadService`), and a ready multicast-lock provider. The app supplies its own `SaveRelayHost` (below), and the browser sign-in (`signInStart` / `signInFinish`) runs as described in "Browser OAuth" below, with the same rules.

Add it with Gradle the same way as the Kotlin one, without the Kotlin stdlib line, and keep the ABI filter:

```kotlin
dependencies {
    implementation(files("libs/save-relay-1.0.0-aarch64-linux-android-java.aar"))
}
android {
    defaultConfig { ndk { abiFilters += "arm64-v8a" } }
}
```

**The app supplies its own `SaveRelayHost`.** It is an interface with four methods, and the library calls them while a call runs, on the thread that made it or a worker thread: `byte[] credentialGet(String account)` (the stored secret, or `null`), `boolean credentialSet(String account, String secret)`, `boolean credentialDelete(String account)`, and `byte[] http(String method, String url, String headers, byte[] body, long maxResponseBytes)`, whose result is the answer's wire bytes (`SaveRelayResponse(status, headers, body).toWire()`). Follow the HTTP rules of "`SaveRelayHost.http` with `HttpURLConnection`" above (no redirects, no transparent gzip, no logged secrets, `Throwable` caught and sanitised), and keep the credentials in a file excluded from cloud backup, as in "Credentials: `FileCredentialStore`". The Java artifact has no reference host, so there is no equivalent of `HttpUrlConnectionHost` to copy from: write one, or take the Kotlin file as the model.

```java
SaveRelayLibrary.useLibrary("save_relay");        // optional: the default name
SaveRelay relay = new SaveRelay(
        getFilesDir().getPath(),
        getFilesDir() + "/relay-data",
        getFilesDir() + "/relay-config",
        null,                                      // documents: null when not used
        myHost);                                   // your SaveRelayHost
// Call every method off the main thread, as the Kotlin wrapper requires.
String status = relay.status(manifestJson, savesDir);
relay.close();
```

Java has no default arguments: pass `null` where the Kotlin wrapper has a default, and use the `hubDiscover` and `hubPull` overloads that take a `MulticastLockProvider` to hold a Wi-Fi multicast lock while the hub is browsed. The calls without that argument hold none. A remembered `hub.json` address or an explicit `ip:port` still connects, but on Wi-Fi the device may drop the multicast replies, so mDNS discovery can find fewer hubs. A lock provider with `WifiManager` (the permission is in the `.aar` manifest):

```java
MulticastLockProvider wifi = new MulticastLockProvider() {
    @Override
    public HubMulticastLock acquire() {
        final WifiManager.MulticastLock lock = wifiManager.createMulticastLock("save-relay");
        lock.setReferenceCounted(false);
        lock.acquire();
        return new HubMulticastLock() {
            @Override
            public void release() {
                lock.release();
            }
        };
    }
};
String hubs = relay.hubDiscover(appId, 3000, wifi);
```

The example uses anonymous classes because lambdas and method references, compiled with `javac` against `android.jar` alone, need build-tools' `core-lambda-stubs.jar` on the classpath; the wrapper itself uses none.

A `SecurityException` from `acquire()` or a missing `WifiManager` is caught by the library, and the call goes on without the lock, as the Kotlin extension does.

**R8 and ProGuard.** The JNI shim finds `JniHostBridge`'s methods by name and signature, and the native methods by name. The `.aar` ships no consumer rules, so the app keeps them:

```
-keep class org.saverelay.JniHostBridge { *; }
-keepclasseswithmembernames class org.saverelay.SaveRelay {
    native <methods>;
}
```

**What the Java artifact is checked for.** Its CI job (`check.yml`, the `bindings` job) compiles the Java sources with `javac` alone against `android.jar`, with `-source 8 -target 8` and no Kotlin class on the path, then runs `d8 --min-api 29` over them; it then runs the Java test (`bindings/android-java/src/test/java/org/saverelay/SaveRelayJavaTest.java`) on the JVM against a host build of the library. The release gate `scripts/android-aar.sh check-java` checks the asset's entries, its `.so`'s exports and a caller compiled with `javac` alone. `tests/ffi_bindings.rs` fails when the Java wrapper and `include/save_relay.h` disagree on a native, a constant or a version. None of this runs the library on an Android device: there is no recorded device run of the Java artifact, and the host JVM test does not establish one.

## Embed in your own `.so`

A native game port that links save-relay's C interface into its own shared library (for example `lib<yourlib>.so`) can still use the Kotlin wrapper (`classes.jar` or `sources/kotlin/org/saverelay/*.kt`) by compiling `save_relay_jni.c` directly into that library and telling `SaveRelay` which library to load.

1. **Build the Rust static library** with no default features and the `ffi,hub` features (or `ffi` alone if your app does not use the home-network hub):

   ```sh
   cargo build --release --target aarch64-linux-android --no-default-features --features ffi,hub
   ```

2. **Compile `save_relay_jni.c` into your `.so` and link `libsave_relay.a`** (take `sources/cpp/save_relay_jni.c` and `sources/include/` from the `.aar`, or from `bindings/android/src/main/cpp/` and `include/` in this repo):

   ```cmake
   add_library(${YOUR_LIB} SHARED
       # ... your game/runtime sources ...
       path/to/save_relay_jni.c)
   target_include_directories(${YOUR_LIB} PRIVATE
       # ... your include dirs ...
       path/to/save-relay/include)
   target_link_libraries(${YOUR_LIB} PRIVATE /path/to/libsave_relay.a android log)
   ```

3. **Select your library before first use** in Kotlin/Java, before creating a `SaveRelay` or calling `SaveRelay.interfaceVersion()`:

   ```kotlin
   SaveRelay.useLibrary("<yourlib>")
   ```

**Never ship `libsave_relay.so` alongside your own `.so` that embeds save-relay:** two copies of the native library hold two separate hosts (credentials, locks, and download state).

## When a phone app pulls and pushes

These are the moments an Android app calls save-relay, as ACNH-Universal's Android app ships them (links below), under the owner's rule for phones (Q11 as changed by owner ruling 2026-12-05, "Keep the lock until quit": the open-elsewhere mark is written at launch and stays until the game quits; the background push is a checkpoint that keeps it; a failed push leaves it up as a warning). Nothing here is device-verified in this repo.

| Moment | Call | Notes |
|---|---|---|
| Before Play | `session::Controller::before_play` (`src/session.rs`, #491), or `pull` on a worker thread with a "syncing" screen | The shared Rust before-Play session controller (`src/session.rs`, over a `Prompt` trait) drives this loop: start the game only after a sync (`ok`), with save sync off (after first-start "Not now" or Turn off save sync), or after Play anyway. `conflict`: ask, then `pull` again with `keep-server` or `keep-local`. `held`: show the other device and offer Check again or Play anyway (`pullAnyway`, which writes this device's mark past the other one). Offline: keep the person on the screen with Retry rather than starting on an old save (`busy` behind a running checkpoint is an error with Retry, never offline). A refused sign-in asks to sign in again through the existing sign-in start/finish calls. A pull writes the mark (Q11). |
| App goes to the background (`onPause` / `APP_CMD_PAUSE`) | `checkpoint` on a worker thread; return at once | The saves go up, but this device keeps its mark and its play session: another device still sees the game as open here (#364). The process may be frozen or killed right after, so never block the main thread on it. |
| Game quits, or the activity is destroyed | `pushBounded`, default wait 3000 ms | The real quit: a successful push clears the mark. The library raises `push_waiting` before starting its worker; if the wait runs out, the worker continues while the process lives. See the bounded final push section below. |
| Next start | `session::Controller::before_play` (`status`, then `pull`) | `Controller::before_play` reads `status`'s `push_waiting` flag and pulls; if `data.push_waiting` is true and the server has not moved, `pull` uploads the local saves first under normal sync rules. The library's durable flag records an unfinished push. |
| The app is back in front (resume), before a pull | `remark(game)` on a worker thread | If a checkpoint could not write this device's open-elsewhere mark back, `data.mark_waiting` in `status` is true; `remark` retries the write and clears it (`data.outcome` is `kept`, `elsewhere`, `moved_on` or `nothing_to_do`, #504). When the flag is not set it does nothing and touches no server. |
| A restart or "back to the start screen" inside the app | the bounded push above, after saying "Saving..." on screen | Draw the notice before the push starts: a blank pause of seconds reads as a crash. |

- **One sync at a time.** Run the pull, the background push and the final push through one lock in the app, and let only the first caller run the final push (the others return at once).
- **Bounded final push is implemented.** Kotlin `pushBounded` calls `save_relay_push_bounded` in `src/ffi.rs`; the library owns its worker and durable `push_waiting` flag. Keep the host alive if the result is `late`, as described below.
- **Checkpoint, not push, in the background.** Kotlin `checkpoint` calls `save_relay_checkpoint` in `src/ffi.rs` (#364), which keeps the device marked as playing through the background upload.

Sources: the bounded final push and its waiting flag, ACNH-Universal PR #424 ([`051faf5`](https://github.com/iannitram/ACNH-Universal/commit/051faf52), [`07d8beb`](https://github.com/iannitram/ACNH-Universal/commit/07d8beb0)); "Saving..." before a restart, [`b6bdd63`](https://github.com/iannitram/ACNH-Universal/commit/b6bdd63887c629f21fa0843857f2240717205d97) (#677/#690); pull before the game and the background push, [`44f39b3`](https://github.com/iannitram/ACNH-Universal/commit/44f39b37), [`dc9fd7b`](https://github.com/iannitram/ACNH-Universal/commit/dc9fd7b1).

### Folders

Keep everything in the app's private files folder (`Context.getFilesDir()`), apart from each other: save-relay's `config` and `data` folders (for example `relay-config/` and `relay-data/`), the game's saves, and the game-file download's `destDir` and `stateDir` (`SaveRelay.gameFilesDownload`: same file system, neither inside the other, neither inside a saves folder). ACNH-Universal puts its prepared game in `game/` and its saves and settings in `root/` ([`0f666bc`](https://github.com/iannitram/ACNH-Universal/commit/0f666bc4), #192). Exclude all of it from cloud backup and device transfer.

### The game-file download in the background

`gameFilesDownload` runs for minutes to hours. The reference shells in `bindings/android/src/main/kotlin/org/saverelay/` wrap `GameFilesWorker` (#513):

- on Android 14 and later (API 34+), `GameFilesDownloadJob` is a **user-initiated data transfer job** (`setUserInitiated(true)`, `NETWORK_TYPE_UNMETERED`, `setPersisted(true)`), whose `onStopJob` cancels and reschedules; a timeout (`JobParameters.STOP_REASON_TIMEOUT`) stops with the host's `pauseMessage` on a separate notification and is not rescheduled. It attaches its progress notification with `JobService.setNotification(params, id, notification, JOB_END_NOTIFICATION_POLICY_REMOVE)` (Android 14+ requires this for user-initiated jobs) and leaves `onNetworkChanged` empty: JobScheduler calls it while the network still meets the constraints, and the unmetered constraint stops the job through `onStopJob` when the network really leaves it. It is not held to the daily time limit Android 15 puts on `dataSync` foreground services;
- before that, `GameFilesDownloadService` is a **foreground service** of type `dataSync` with the host's progress notification and a partial wake lock, ended exactly once. A `ConnectivityManager.NetworkCallback` cancels the run when the network becomes metered and relaunches it, for the same sink, after the unmetered wait (Wi-Fi or Ethernet, VPN-aware, as ACNH's `awaitUnmetered`), so gigabytes never go over mobile data. The metered cancel does not end the service (the cancelled run's interrupted finish is suppressed) and an interrupt during the wait ends it quietly; Android 15's daily `dataSync` limit arrives in `onTimeout`, which stops with the host's `pauseMessage`, releases the wake lock and ends once. `GameFilesDownload.start(context)` picks the job on 14+ and otherwise the service.

The host app declares the job, the service and these seven permissions. The `.aar` manifest carries only `INTERNET` and `CHANGE_WIFI_MULTICAST_STATE` (below); `scripts/android-aar.sh check` confirms that.

```xml
<uses-permission android:name="android.permission.RUN_USER_INITIATED_JOBS"/>
<uses-permission android:name="android.permission.FOREGROUND_SERVICE"/>
<uses-permission android:name="android.permission.FOREGROUND_SERVICE_DATA_SYNC"/>
<uses-permission android:name="android.permission.POST_NOTIFICATIONS"/>
<uses-permission android:name="android.permission.WAKE_LOCK"/>
<uses-permission android:name="android.permission.RECEIVE_BOOT_COMPLETED"/>
<uses-permission android:name="android.permission.ACCESS_NETWORK_STATE"/>

<service android:name="org.saverelay.GameFilesDownloadService"
         android:exported="false"
         android:foregroundServiceType="dataSync"/>
<service android:name="org.saverelay.GameFilesDownloadJob"
         android:permission="android.permission.BIND_JOB_SERVICE"
         android:exported="false"/>
```

`RECEIVE_BOOT_COMPLETED` is what `setPersisted(true)` needs. The shells build the notification from the host's `notificationTitle`, `notificationText`, `notificationIcon`, `tapScreen` and `pauseMessage`; no wording lives in save-relay. In both, call `gameFilesCancel` when the system stops the work, and `gameFilesDownload` again when it runs again: it continues where it stopped. Starting the download's service before the browser opens for the sign-in also keeps the app's network while the browser is in front (see Browser OAuth below).

### The download worker (`GameFilesWorker`)

`bindings/android/src/main/kotlin/org/saverelay/GameFilesWorker.kt` is the pure-Kotlin state machine that keeps one download moving, with no Android class in it. The job and service shells above drive it; this file only decides when to start, stop and restart the engine call.

```kotlin
val engine = SaveRelayGameFilesEngine(relay, appId, destDir, stateDir)
val host = object : GameFilesWorkerHost { /* the app's strings and sink */ }
GameFilesDownload.install(context, engine, host)
GameFilesDownload.start(context) // the job on 14+, else the service
```

- **Read-only install.** `SaveRelayGameFilesEngine(relay, appId, destDir, stateDir, readOnly = true)` makes every run call `gameFilesDownloadReadOnly`, so the installed files are left without write permission; pass it on every start: the lock is remembered only once a download has completed, and only while the folder paths stay the same. To remove the game, give the folders back their write permission first. Keep `destDir` under `getFilesDir()`: shared or external storage may ignore permissions without an error. Not device-verified; see [`assets.md`](assets.md#read-only-install-497).
- **One per process.** The worker's companion guard refuses a second live one; create it once, alongside the `SaveRelay` singleton, and keep it.
- **Start, stop, restart in place.** A `start` while the old run is winding down marks a restart instead of launching a second run. A stopped run reports `interrupted` to its sink; a restarted run reports nothing so the fresh run speaks for it.
- **The stuck rule.** A run that reports no new bytes for 60 s (`GameFilesWorker.STUCK_MILLIS`) is stuck. `restartIfStuck()` cancels it and relaunches for the same sink once its download call returns. A fresh run counts as moving before its first byte. Poll it while a download may be running; it answers `false` when the run is moving, already stopping, or gone (the caller then starts a run itself).
- **The generation check.** Each run has a generation. A stale run, such as a progress poll still returning after its run ended, can neither report progress to nor end a newer run.
- **Restart order.** A restart calls `gameFilesCancel`, waits for the old `gameFilesDownload` call to return, then launches the next one. It never calls download while the old call runs, so the engine never answers `busy`. Cancel stops after the current chunk is durable; a blocked read ends at the host's 60 s read timeout.

The **`GameFilesWorkerHost`** supplies everything the user sees: `notificationTitle`, `notificationText`, `notificationIcon`, `tapScreen`, `pauseMessage`, and `sink()`, the `GameFilesProgressSink` that receives `onProgress(done, total)` and `onFinish(fail, interrupted)`. No notification wording lives in save-relay; `fail` comes from the library's error (or null) and the host chooses the message for an interrupted run.

## SaveRelaySession

`org.saverelay.SaveRelaySession` (`bindings/android/src/main/kotlin/org/saverelay/SaveRelaySession.kt`, #519) wraps the C session controller (`save_relay_session_*`, #514) over `save_relay_jni.c`. It owns the background worker threads and blocking prompt queue from ACNH-Universal's Android bridge while importing no Android UI or `Intent` classes: your app draws its own dialogs or screens on the main thread and hands the player's choice back through `session.answer(...)`.

### Lifecycle methods

| Lifecycle call | Native C entry | Threading & behavior |
|---|---|---|
| `beforeGame(onComplete)` / `beforeGame()` | `save_relay_session_before_game` | Runs `session::Controller::before_play` on a worker thread (`beforeGame(onComplete)` spawns `"save-relay-before-game"` and ignores duplicate taps while running; `beforeGame()` runs synchronously on the caller's worker thread). Blocks on the internal prompt queue whenever user input is needed, then delivers the `"session-before-game"` envelope (`data.start` is `"synced"` or `"sync_off"`), or error code `"cancelled"` when the launch was abandoned: the answer was `"quit"`, the session was destroyed while a prompt was up or before the next one (`onDestroy` answers it with `"quit"`), or ten `null` replies came in a row. Nothing more is synced and nothing is marked; do not start the game. A session destroyed while a sync runs with no prompt up lets the sync finish, runs the final push on the same worker thread to clear the mark, and also answers `"cancelled"`. Launches of one `savesDir` run one at a time over all sessions, so a newer session's `beforeGame` waits for that push. |
| `onPause(onComplete)` / `background()` | `save_relay_session_background` | Schedules a checkpoint push on `"save-relay-session-bg"` and returns at once so `Activity.onPause()` never blocks the main thread. Uploads local changes while keeping this device's open-elsewhere mark (`playing.json`) and play session. Does nothing before `beforeGame` or when the session started with save sync off. |
| `onResume(onComplete)` / `resume()` | `save_relay_session_resume` | Schedules `Controller::resume` on `"save-relay-session-bg"` (ordered after any queued `onPause`) and returns at once. Retries `playing.json` only when a prior checkpoint left `mark_waiting` set; otherwise makes no network call. |
| `syncNow()` | `save_relay_session_sync_now` | Starts an on-demand in-game checkpoint push ("Sync now") on the library's `SyncNowSlot` worker thread and returns at once (`data.started` is `false` when one is already running; never queued). |
| `status()` | `save_relay_session_status` | Offline read of local session state (`ready`, `ready_code`, `outcome`, `outcome_code`, `booted`, `pulled`, `final_push_running`, `restored_ready`, `push_waiting`, `mark_waiting`, `last_synced`, `service`). Safe from any thread. |
| `afterGame(timeoutMs = 0)` | `save_relay_session_after_game` | Runs the final push on clean game exit (`timeoutMs = 0` waits until finished), clearing the open-elsewhere mark and resetting play state so a subsequent `onDestroy()` answers `"not_booted"` instead of pushing twice. The library keeps one play session per game id, and only the `SaveRelaySession` object whose `beforeGame` last started the game ends it: on any other object `afterGame`, `onDestroy` and `close` change nothing and answer `"not_booted"`, so an older screen destroyed late never ends a newer play session. Use one object from `beforeGame` to `onDestroy`. |
| `onDestroy(timeoutMs = 3000)` / `close()` | `save_relay_session_after_game` | Detaches the prompt listener, answers any waiting prompt with `"quit"`, shuts down the pause/resume executor, and runs the bounded final push for up to `SaveRelaySession.FINAL_PUSH_TIMEOUT_MS` (3000 ms), sharing `SaveRelay.pushBounded`'s single `session::run_bounded` slot and durable `push_waiting` flag. |

### The JSON `ask` prompt bridge

During `beforeGame`, `save_relay_jni.c`'s `session_ask` attaches the Rust worker thread via `AttachCurrentThread`, passes the request JSON as a standard UTF-8 `ByteArray` (#779), clears any Java exception so the callback returns normally to Rust, and copies the `{"answer":"..."}` reply into a `malloc` buffer that Rust wipes and frees.

1. **Receive prompts and re-attach across rotation.** Pass `onPrompt` to `SaveRelaySession(relay, manifestJson, savesDir) { requestJson -> ... }`, or call `session.setPromptListener(...)` in `onStart`/`onResume` and `session.clearPromptListener()` when an Activity detaches. Attaching a non-null listener while a prompt is already waiting immediately re-delivers `session.pendingPrompt()` to the new screen.
2. **Prompt kinds (`kind`) and valid `session.answer(choice)` tokens:**
   - `"sign_in"` (`again`, `allow_not_now`, `message`; requests never carry secrets, account usernames, or paths): complete sign-in through `SaveRelay.setup` or `LoopbackSignIn`, then call `session.answer("signed_in")`, `session.answer("not_now")` (when `allow_not_now` is `true`), or `session.answer("cancel")`.
   - `"conflict"` (`server`, `local` summary strings `"<device>, saved <YYYY-MM-DD HH:MM UTC>, <play time>"`): call `session.answer("server")` or `session.answer("local")`. Which save to keep is always chosen explicitly; an empty reply or `cancelPrompt()` asks again until one side is picked, and only `"quit"` or ten `null` replies in a row end it without a choice (the launch is cancelled and both saves stay).
   - `"held"` (`device`, `since`): another device's `playing.json` mark is up; call `session.answer("play_anyway")` or `session.answer("check_again")`.
   - `"blocked"` (`why` is `"offline"`, `"error"`, or `"sign_in_cancelled"`, `message`, `can_turn_off`): call `session.answer("retry")`, `session.answer("sign_in_again")` (when `why == "sign_in_cancelled"`), or `session.answer("turn_off")` (when `can_turn_off` is `true`; offline never offers `"turn_off"`).
3. **No answer.** `session.cancelPrompt()` sends a `null` reply, which means "the screen cannot be shown right now": the library asks again, waiting a little longer each time, and ten in a row (a little over four seconds) cancel the launch. An empty or unparseable reply takes the harmless default (`cancel`, `check_again`, or `retry`) after a brief pause.
4. **Cancelling the launch.** `session.answer("quit")` ends `beforeGame` from any prompt. It and the ten `null` replies give `onComplete` an error envelope (`ok` is `false`, code `"cancelled"`), so start the game only when `ok` is `true`.

```kotlin
val session = SaveRelaySession(relay, manifestJson, savesDir) { requestJson ->
    mainHandler.post { showSaveSyncDialog(requestJson, session) }
}

// Play button:
session.beforeGame { envelope ->
    // ok: data.start is "synced" or "sync_off". Otherwise (such as "cancelled") nothing was
    // synced: stay on the menu.
    if (JSONObject(envelope).getBoolean("ok")) {
        mainHandler.post { launchGameActivity(envelope) }
    }
}

// Activity lifecycle:
override fun onResume() { super.onResume(); session.onResume() }
override fun onPause() { session.onPause(); super.onPause() }
override fun onDestroy() { session.onDestroy(); super.onDestroy() }
```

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

## Settings screen for sign-in

A settings screen that shows the signed-in service and account, signs in, and signs out (the Save sync screen of Azahar-Universal, Azahar-Universal #27 and #29) uses these calls. Each name and return type is the one in `bindings/android/src/main/kotlin/org/saverelay/`:

| Call | What the screen does with it |
|---|---|
| `SaveRelay.accountStatus(): String` | Answers the JSON envelope with `data.configured` (`true` when this device is set up), `data.service` and `data.account` (`null` when it is not). It reads local config only and makes no network call, so the screen can read it each time it opens. |
| `LoopbackSignIn.start(service, device, root, open): Int` | Starts a browser sign-in (`dropbox` or `gdrive`) and returns its number. `open` receives the sign-in page's URL and hands it to a Custom Tab (see "Open the page in a Custom Tab" above). A newer `start` supersedes an older one. It throws `LoopbackSignIn.StartException`, whose message is the reason, when save-relay refuses the sign-in or the loopback port cannot be opened, and it rethrows whatever `open` throws. Catch both, show the reason, and keep the previous state. |
| `LoopbackSignIn.await(gen): String?` | `null` when the sign-in finished and this device is set up. Otherwise the reason in words: `cancelled`, `another sign-in started`, or save-relay's own message. Show it, and keep the previous state. |
| `LoopbackSignIn.cancel(gen)` | The Cancel button. |
| `LoopbackSignIn.setForeground(active)` | `true` from `onResume` and `false` from `onPause` of the host Activity, so the helper waits for the app to be in front before it calls `signInFinish`. |
| `SaveRelay.signInFinish(redirectUrl): String` | Completes a browser sign-in. `LoopbackSignIn` calls it for you. An app with its own loopback listener calls it itself, on a worker thread, once the app is in front (see "Required flow" above). |
| `SaveRelay.setup(server, user, password, device, root): String` | Signs in to Nextcloud with an address, a user name and an app password, with no browser step. The wrapper clears its copy of the password after the call. |
| `SaveRelay.signOut(): String` | Deletes the sign-in credentials and forgets the setup, and ends a second cloud's sign-in too. For Dropbox and Google Drive it first tries to revoke the token at the provider over the network; `data.revocation` answers `revoked`, `failed` or `not_applicable`, and the sign-out carries on whichever it is. Saves and the games this device remembers stay on the device. |

Rules for the screen:

- **Worker threads.** `LoopbackSignIn.start`, `await`, `SaveRelay.signInFinish`, `SaveRelay.setup` and `SaveRelay.signOut` block, so they run on a worker thread, never the main thread. `signOut` uses the network to revoke the token: on the main thread Android refuses that call, and the token stays valid at the provider. The screen posts its state change back to the main thread.
- **Failures keep the previous state.** A cancelled or failed sign-in leaves the screen as it was and says why in plain words, whether `await` answered the reason or `start` threw it.
- **The credential file stays on the device.** The refresh token and any app password are in `FileCredentialStore` (see "Credentials: `FileCredentialStore`" below). Keep it excluded from cloud backup and device transfer in the app's data-extraction rules.
- **Nothing sensitive is logged or shown.** Never log or display the code, the `state`, a token, the redirect URL, the loopback address, or the password.

## Two clouds (`mirrorStatus` / `mirrorSync` / `mirrorOff` / `mirrorSignInStart` / `mirrorSignInFinish`)

A device can hold saves on two services at once (ADR 0012, X10): a primary (`config.json`, the
sign-in above) and a second cloud (`mirror.json`). Once the second cloud is set up, `push`,
`pull` and `checkpoint` run through both and their envelope carries a `data.mirror` object.
Sign in to the **primary first** with `signInStart` / `signInFinish`; `mirrorSignInStart`
refuses (error code `usage`) when there is no primary or the chosen service is the primary's.

- **Set up the second cloud.** Start its sign-in with `mirrorSignInStart(service, redirectUri,
  device, root)` (the browser rules of "Browser OAuth" above apply unchanged: on Android 15+
  return to the app before finishing), then complete it with `mirrorSignInFinish(redirectUrl)`.
  The finish writes `mirror.json` and the second cloud's refresh token; `config.json` is not
  touched. The primary's root and device are used. Run both off the main thread.
- **`data.mirror` in a push or pull.** When a second cloud is set up, `data.mirror` is
  `{"served_by": "primary"|"secondary", "verdict": "empty"|"in_sync"|"seed"|"fast_forward"|
  "diverged", "pending": bool}`. `served_by` is the cloud the command ran on, `verdict` the
  reconcile outcome, and `pending` true when a cloud is behind and `mirrorSync` should catch it
  up. Without a second cloud the key is absent, so single-cloud output is unchanged.
- **`mirrorStatus`.** The second-cloud display: `data.primary`, `data.secondary`,
  `data.games[]` (`game`, `verdict`) and `data.pending` (the games a cloud is behind on).
  Read-only. Answers error code `usage` when no second cloud is set up.
- **`mirrorSync` after the app returns to the foreground.** Run it on resume (a worker thread):
  it retries the games that were pending and reconciles the rest; `data.synced` names the games
  left level and `data.pending` the ones still behind. Android 15+ blocks a backgrounded app's
  outbound network, so call it once the Activity is back in front, as with `signInFinish`.
- **`mirrorOff`.** Turns the second cloud off (`sign-out --mirror`): its refresh token goes
  through `SaveRelayHost.credentialDelete` and `mirror.json` is forgotten; the primary, its
  token and its pending sign-in stay, and the saves stay.

## Home-network hub (`hubVersion` / `hubDiscover` / `hubPaired` / `hubPairStart` / `hubPairFinish` / `hubPull`)

An Android app can discover a build computer running `save-relay hub serve` on the home network, pair once by 6-digit numeric comparison, and pull prepared game files over the sealed ChaCha20-Poly1305 channel without cloud credentials ([`docs/hub.md`](hub.md), [ADR 0013](adr/0013-home-network-hub.md), #532, #534, #535). The hub path is **not yet device-verified**; the Android hardware check is tracked on [#536](https://github.com/iannitram/save-relay/issues/536).

### Permissions and local-network mDNS on Android 10–17

- **Manifest permissions in the `.aar`.** The `.aar` manifest declares two normal install-time permissions:
  - `android.permission.INTERNET` — outbound TCP sockets to the hub's LAN or tailnet `ip:port` (`100.64.0.0/10`, `fc00::/7`, RFC 1918, link-local), UDP 5353 mDNS sockets, cloud HTTPS, and loopback OAuth.
  - `android.permission.CHANGE_WIFI_MULTICAST_STATE` — allows holding a `WifiManager.MulticastLock` while browsing `_save-relay._tcp.local.` so Android's Wi-Fi hardware filter delivers incoming multicast DNS packets instead of dropping them to save power.
- **No runtime local-network permission prompt.** On Android 10 through Android 17 (API 29+, including Android 15–17 on the Galaxy Tab S12+), both `INTERNET` and `CHANGE_WIFI_MULTICAST_STATE` are normal (`PROTECTION_NORMAL`) install-time permissions granted automatically without a runtime dialog. Unlike iOS (`NSLocalNetworkUsageDescription`), Android has no OS local-network permission prompt for LAN sockets or mDNS. Android 12+'s `NEARBY_WIFI_DEVICES` runtime permission (and `ACCESS_FINE_LOCATION` before it) governs Wi-Fi Direct, Wi-Fi Aware, and SSID/BSSID scan results — **not** standard UDP multicast DNS or TCP connections on the active Wi-Fi interface — so host apps do not request location or nearby-devices permissions for the hub.
- **`WifiManager.MulticastLock` lifecycle and clean fallback.** The Android `Context` extensions in `HubMulticastLock.kt` (`relay.hubDiscover(context, appId, timeoutMs)` and `relay.hubPull(context, appId, address, destDir, stateDir)` when `address` is `null` or blank; `hubPaired(appId)` is an offline disk read and needs no lock) acquire a non-reference-counted `WifiManager.MulticastLock` around the native call and release it in `finally`. If `Context` was not passed (`MulticastLockProvider.NOOP`), `WifiManager` is absent, Wi-Fi is off (for example USB Ethernet or cellular + tailnet), or a host stripped `CHANGE_WIFI_MULTICAST_STATE` (`SecurityException`), lock acquisition catches the exception and proceeds cleanly: direct TCP connections to a remembered `hub.json` address or explicit `ip:port` (including over a tailnet) still work without multicast.

### Kotlin and C calls

Run every blocking or network call (`hubDiscover`, `hubPaired`, `hubPairStart`, `hubPairFinish`, `hubPull`) off the UI thread:

| Kotlin (`org.saverelay.SaveRelay` & `HubMulticastLock.kt`) | Native C entry (`include/save_relay.h`) | Behavior |
|---|---|---|
| `SaveRelay.HUB_VERSION` / `relay.hubVersion()` | `save_relay_hub_version()` | Returns `1` when built with `hub` (`0` without), callable before `save_relay_init`; `save_relay_interface_version()` stays `1`. |
| `relay.hubDiscover(context, appId, timeoutMs)` (or `relay.hubDiscover(appId, timeoutMs, multicastLock)`) | `save_relay_hub_discover(app_id, timeout_ms)` | Browses `_save-relay._tcp.local.` for `timeoutMs` (holding `WifiManager.MulticastLock` when `context` is supplied; `timeoutMs == 0` starts no mDNS) and returns hubs serving `appId` whose `targets` include `android`. |
| `relay.hubPaired(appId)` | `save_relay_hub_paired(app_id)` | Offline disk read (`hub::read_paired_state`) returning `data.hub_name`, `data.hub_address` from `hub.json`, and paired `data.peers` from `peers.json` without running mDNS. |
| `relay.hubPairStart(appId, address, hubName)` | `save_relay_hub_pair_start(app_id, address, hub_name)` | Connects to `address` (`<ip:port>` on the home network or tailnet) using this device's persisted hub identity (`<config>/save-relay/hub/device-id.txt`), declines any earlier unanswered attempt, runs the commitment-first X25519 exchange, and returns `data.digits` (6 digits) to show on screen while keeping the attempt open in memory. |
| `relay.hubPairFinish(accept)` | `save_relay_hub_pair_finish(accept)` | Answers with the person's Accept (`accept = true`) or refusal (`false`); once the hub owner also confirms, saves the 32-byte pairing key through `SaveRelayHost.credentialSet` (`hub/<appId>/<hubName>`, excluded from cloud backup via `FileCredentialStore`) and writes `peers.json` and `hub.json`. |
| `relay.hubPull(context, appId, address, destDir, stateDir)` (or `relay.hubPull(appId, address, destDir, stateDir, multicastLock)`) | `save_relay_hub_pull(app_id, address, dest_dir, state_dir)` | Claims the single process-wide download slot, connects to `address` (or, when `address` is `null` or blank, holds `WifiManager.MulticastLock` while `hub::find_paired` checks live mDNS before falling back to `hub.json`), streams missing files over ChaCha20-Poly1305 into `stateDir/parts/`, verifies SHA-256, and publishes into `destDir` through `gamefiles::engine::external`. |
| `relay.hubProgress()` / `relay.hubCancel()` | `save_relay_game_files_progress()` / `save_relay_game_files_cancel()` | Reads live progress or cancels after the current 64 KiB chunk is durable, sharing the exact same download slot as `gameFilesDownload` (`gameFilesProgress` / `gameFilesCancel`); starting a cloud download and a hub pull at once answers `busy`. |

## `SaveRelayHost.http` with `HttpURLConnection`

- **Dropbox bodyless `POST` requests:** Android's `HttpURLConnection` sets `Content-Type: application/x-www-form-urlencoded` on a `POST` that has no `Content-Type` header, which Dropbox's download and list RPCs reject with HTTP 400 (their arguments travel in `Dropbox-API-Arg`). When `method` is `POST` and the caller did not supply `Content-Type`, set `Content-Type: application/octet-stream`.
- **No redirects:** Set `instanceFollowRedirects = false` and return a 3xx answer as it is, `Location` included: the core judges it, and a followed redirect can carry `Authorization` to another host.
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

The same file holds `FileCredentialStore`: the refresh token, any app password, and any 32-byte hub pairing keys (`hub/<app>/<hub>`) in one file in the app's private files folder, readable by the app's user only, replaced through a flushed temporary file so a crash never leaves half of it. A file it cannot read is a credential store failure, not "signed out". Keep it out of cloud backup and device transfer, because refresh tokens and hub pairing keys belong to one device (`android:dataExtractionRules`, Android 12 and later; `android:fullBackupContent` before):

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

## Bounded final push (`pushBounded`) and `push_waiting`

Use `checkpoint` when the app goes to the background while the game keeps running (it uploads saves without clearing the open-elsewhere mark). Use `pushBounded(manifestJson, savesDir, resolve, timeoutMs)` when the Activity is being destroyed (`onDestroy`) or the app is exiting: it runs `push` on a worker thread and waits at most `timeoutMs` (must be `> 0`; defaults to `SaveRelay.FINAL_PUSH_TIMEOUT_MS`, 3000 ms) so shutdown never hangs.

`pushBounded` returns a `push` envelope (`ok: true`) whose `data.state` distinguishes the three outcomes:

- **`done`:** the push finished within `timeoutMs`. `data` also carries the normal `push` `SyncReport` fields (`action`, `revision`, `counts`, `message`, etc.).
- **`late`:** the push is still running past `timeoutMs`. The worker keeps going while the process lives, and the `push_waiting` flag stays raised until the saves are in step.
- **`taken`:** another final push is already running in this process. Once the running final push finishes, another `pushBounded` call is accepted.

Inner push failures within `timeoutMs` and invalid arguments (such as `timeoutMs <= 0`) return the normal `push` error envelope (`ok: false`, `error.code`, `error.message`).

### `push_waiting` flag

Before `pushBounded` spawns its worker (and before `push` or `checkpoint` sends any request), the library writes a durable `push-waiting/<game>.json` marker in the app's data folder; it clears the marker once a sync leaves the saves in step with the server. `status` reports it as `data.push_waiting`. If the OS kills the process after `late` or mid-push, the next launch sees `push_waiting: true` in `status` and its `pull` uploads the local saves first. Keep the application-level `SaveRelay` singleton alive across shutdown rather than calling `close()` while a `late` push may still be running.

## The debug harness (device checks over adb)

`bindings/android/example/` is a test-only app for running save-relay calls on a real phone or tablet from adb, without a game app. Its first users are the hub's device check (#536) and the download job's (#518). CI's `bindings` job builds it in its "Build the debug harness APK (Android)" step, from the Kotlin binding and the `.aar`, with `bindings/android/example/build.sh` (kotlinc, `d8`, `aapt2`, `zipalign`, `apksigner`; no Gradle); the APK lands at `build/example/save-relay-check.apk` (download the job's artifact if the workflow uploads one, or run the script from a checkout).

Never shipped in a release; debug key; the first device run is recorded on #484.

The steps for a save round trip with a PC (build from the release `.aar`, set up, pull, push, compare hashes) are in [the harness README](../bindings/android/example/README.md) (#389), with the Dropbox and Google Drive sign-in steps (#388).

```sh
# Install it over an arm64 device, then run one check; the activity finishes by itself
# (`gameFilesDownloadJob` once its job finishes).
adb install -r save-relay-check.apk
adb shell am start -n org.saverelay.example/.CheckActivity --es check interfaceVersion

# Read the answer: one logcat line, or the file in the app's private folder.
adb logcat -d -s SaveRelayCheck
adb shell run-as org.saverelay.example cat files/results/interfaceVersion.json
```

Checks: `interfaceVersion`, `status`, `where`, `syncOff`, `setup`, `pull`, `push`, `gameFilesDownloadJob`, `gameFilesInstalled`, `gameFilesCleanup`, `hubVersion`, `hubDiscover`, `hubPaired`, `hubPairStart`, `hubPairFinish`, `hubPull`, `hubProgress`, `hubCancel`, `signIn`, `signInCancel`, `list`.

All checks share one process-wide `SaveRelay`, and `.CheckActivity` is `singleTask`, so a second `am start` (`hubPairFinish` after `hubPairStart`, `hubProgress` or `hubCancel` while `hubPull` runs) reaches the same native host. The manifest declares the download job, its service and the seven permissions of the download section above, plus `CHANGE_WIFI_MULTICAST_STATE` for the hub (#518, #536).

The harness builds `CleartextTestHost`, so an `http://` URL goes out over a plain socket with any method (WebDAV's PROPFIND, MKCOL, MOVE and COPY included); every other URL still goes through `HttpUrlConnectionHost`. It is for a local test container only.

Each check returns the library's own JSON envelope and writes it to `<filesDir>/results/<check>.json` and one logcat line `RESULT <check> <json>`:

- `interfaceVersion`: `{"ok":true,"command":"interface-version","data":{"version":N}}` from `SaveRelay.interfaceVersion()`.
- `status`: `SaveRelay.accountStatus()` (whether this device is set up, and for which service and account).
- `where`: `SaveRelay.whereOpen()` (every game this device remembers and who has it open).
- `syncOff`: `SaveRelay.syncOff()` (turns save sync off but keeps a game-files setup).
- `setup`: `SaveRelay.setup(server, user, password, device, root)` from `--es server`, `--es user` and `--es password` (all required) and optional `--es device` and `--es root`. A missing extra answers `usage` naming it. The password is read from the extra, passed to `setup`, and never logged or written to a result file or an envelope. `adb shell am start -n org.saverelay.example/.CheckActivity --es check setup --es server https://HOST --es user USER --es password PASS`

  `adb` itself records the whole `am start ... --es password ...` command line in the device's log (`adbd` in logcat), so use a throwaway account and a throwaway app password only.
- `pull`: `SaveRelay.pull(manifestJson, savesDir, resolve)` for the `--es game` id and optional `--es resolve` (`keep-server` or `keep-local`). The harness builds the manifest and uses `<filesDir>/saves/<game>` (created if missing). The id is 1 to 64 characters of `a-z`, `0-9` and `-`, starting with a letter or digit; anything else answers `usage` without calling the library. `adb shell am start -n org.saverelay.example/.CheckActivity --es check pull --es game demo --es resolve keep-server`
- `push`: `SaveRelay.push(manifestJson, savesDir, resolve)` with the same `--es game` and `--es resolve` and the same manifest and saves folder as `pull`. `adb shell am start -n org.saverelay.example/.CheckActivity --es check push --es game demo`
- `gameFilesDownloadJob` (#518): `GameFilesDownload.install` with a `SaveRelayGameFilesEngine` for `--es app` (same id rule as `game`), then `GameFilesDownload.start` (the job on Android 14+, else the service) into `<filesDir>/game-files/<app>/dest` and `state`. The activity stays open while the job runs; logcat shows `STARTED`, `PROGRESS ... done=N total=N` and `FINISH ... interrupted=... fail=...` lines. An interrupted run (Wi-Fi off) writes nothing and waits for the system to run the job again; a finished run writes `gameFilesInstalledWithVerify(verify = true)`'s envelope, or `download` with the failure. A second start while one is active answers `busy`.
- `gameFilesInstalled`: `SaveRelay.gameFilesInstalledWithVerify` for `--es app`, optional `--es kind` (`cloud`, the default, or `hub` for `hubPull`'s folders) and `--es verify` (`true`, the default, or `false`).
- `gameFilesCleanup`: `SaveRelay.gameFilesCleanup(stateDir)` for `--es app` and optional `--es kind`.
- `hubVersion`: `{"ok":true,"command":"hub-version","data":{"version":N}}` from `SaveRelay.hubVersion()`.
- `hubDiscover`: `relay.hubDiscover(context, app, timeoutMs)` (holds the `MulticastLock`) for `--es app` and optional `--es timeoutMs` (default 3000).
- `hubPaired`: `SaveRelay.hubPaired(app)` for `--es app`.
- `hubPairStart` / `hubPairFinish`: `SaveRelay.hubPairStart(app, address, hub)` from `--es app`, `--es address` and `--es hub` (all required) answers the digits; compare them with the hub's, then `hubPairFinish` with `--es accept true` or `false`.
- `hubPull`: `relay.hubPull(context, app, address, destDir, stateDir)` for `--es app` and optional `--es address` (none: live mDNS, then the paired `hub.json`) into `<filesDir>/hub-files/<app>/dest` and `state`, logging a `PROGRESS hubPull <json>` line whenever `hubProgress` changes.
- `hubProgress` / `hubCancel`: `SaveRelay.hubProgress()` / `SaveRelay.hubCancel()`, for a `hubPull` running from an earlier `am start`; `hubPull` again resumes.
- `signIn` (#388): `LoopbackSignIn` over the shared `SaveRelay` for `--es service dropbox` or `gdrive` (anything else answers `usage`) and optional `--es device` and `--es root`. It opens the page, waits for the browser to come back through `SignInReturn` (`saverelaycheck://signed-in`), and answers `SaveRelay.accountStatus()`, or `sign_in_failed` with the reason. Logcat shows `LOOPBACK signIn <address>` and, when the return link arrives, `RETURN signIn`; the sign-in page, code, state and tokens are not logged. A second `signIn` while one waits answers `busy`.
- `signInCancel`: stops a waiting `signIn`, which then writes its own result.
- `list`: names the checks, as `{"ok":true,"command":"list","data":{"checks":[...]}}`.

A start without `check` runs nothing, writes no result, and closes the activity unless a check, a sign-in or a download is still waiting. An unknown check answers `{"ok":false,"error":{"code":"usage",...}}`. A missing required extra answers `usage` naming the extra, never its value. The extra `arg` is reserved and ignored. No secret is written to a result or a log line.
