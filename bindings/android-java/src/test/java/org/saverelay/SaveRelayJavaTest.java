/*
 * SPDX-License-Identifier: MIT
 *
 * JVM test of save-relay's Java wrapper (#507), no android.jar needed. The library-name and
 * build-id cases mirror the Kotlin tests SaveRelayLibraryTest and JsonStringArrayTest.
 *
 *   java -cp <classes> org.saverelay.SaveRelayJavaTest [<host library>]
 *
 * Without an argument nothing native is loaded. With the path of a shared library built from
 * save_relay_jni.c and a host build of the C interface (features ffi,hub), every native is also
 * called once and close() is driven against a download in flight. No call touches the network:
 * the test host's http answers null.
 */
package org.saverelay;

import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

public final class SaveRelayJavaTest {
    public static void main(String[] args) throws Exception {
        libraryName();
        wireLayout();
        buildIds();
        hostBridge();
        multicastLock();
        if (args.length == 1) {
            nativeCalls(args[0]);
            System.out.println("ok (with the native library)");
        } else {
            System.out.println("ok (no native library)");
        }
    }

    private static void check(boolean condition, String what) {
        if (!condition) {
            throw new AssertionError(what);
        }
    }

    private static void equal(Object actual, Object expected, String what) {
        check(expected.equals(actual), what + ": expected " + expected + ", got " + actual);
    }

    private static boolean throwsType(Class<? extends Throwable> type, Runnable call) {
        try {
            call.run();
            return false;
        } catch (Throwable thrown) {
            return type.isInstance(thrown);
        }
    }

    private static final List<String> LOADED = new ArrayList<String>();

    private static void libraryName() {
        SaveRelayLibrary.loader = LOADED::add;
        equal(SaveRelayLibrary.DEFAULT_NAME, "save_relay", "DEFAULT_NAME");
        SaveRelayLibrary.resetForTest();

        // useLibrary through SaveRelay loads nothing: that class has no static loader.
        SaveRelay.useLibrary("x");
        check(LOADED.isEmpty(), "useLibrary loaded " + LOADED);
        SaveRelayLibrary.ensureLoaded();
        SaveRelayLibrary.ensureLoaded();
        equal(LOADED, Collections.singletonList("x"), "one load of the chosen name");
        check(throwsType(IllegalStateException.class, () -> SaveRelay.useLibrary("y")),
                "useLibrary after the load must throw");

        SaveRelayLibrary.resetForTest();
        for (String bad : new String[] {"", "   ", "\t\n", "\u2003", "\u00a0\u2007\u202f"}) {
            check(throwsType(IllegalArgumentException.class, () -> SaveRelay.useLibrary(bad)),
                    "a blank name must be refused");
        }
        check(throwsType(NullPointerException.class, () -> SaveRelay.useLibrary(null)),
                "null is refused as Kotlin refuses it");

        LOADED.clear();
        SaveRelayLibrary.ensureLoaded();
        equal(LOADED, Collections.singletonList("save_relay"), "the default name");

        // A load that fails can be tried again.
        SaveRelayLibrary.resetForTest();
        SaveRelayLibrary.loader = name -> {
            throw new UnsatisfiedLinkError(name);
        };
        check(throwsType(UnsatisfiedLinkError.class, SaveRelayLibrary::ensureLoaded), "no link");
        SaveRelay.useLibrary("z");
        LOADED.clear();
        SaveRelayLibrary.loader = LOADED::add;
        SaveRelayLibrary.ensureLoaded();
        equal(LOADED, Collections.singletonList("z"), "the retry");
    }

    /** The bytes the Kotlin SaveRelayResponse.toWire writes for the same answers. */
    private static void wireLayout() {
        byte[] wire = new SaveRelayResponse(206, "A: \u00e9\n", new byte[] {0, -1, 7}).toWire();
        byte[] expected = {
            0, 0, 0, (byte) 206, 0, 0, 0, 6, 'A', ':', ' ', (byte) 0xC3, (byte) 0xA9, '\n',
            0, -1, 7,
        };
        check(Arrays.equals(wire, expected), "toWire: " + Arrays.toString(wire));
        byte[] empty = new SaveRelayResponse(0x01020304, null, null).toWire();
        check(Arrays.equals(empty, new byte[] {1, 2, 3, 4, 0, 0, 0, 0}),
                "toWire without headers and body: " + Arrays.toString(empty));
    }

    private static void buildIds() {
        check(SaveRelay.jsonStringArray(null) == null, "null must give null");
        check(SaveRelay.jsonStringArray(Collections.<String>emptyList()) == null, "empty");
        String id = "line\nbreak\ttab\rreturn\\backslash\"quote\u0001ctrl\bbs\fff\u001f";
        equal(SaveRelay.jsonStringArray(Collections.singletonList(id)),
                "[\"line\\nbreak\\ttab\\rreturn\\\\backslash\\\"quote\\u0001ctrl\\bbs"
                        + "\\u000cff\\u001f\"]",
                "escapes");
        equal(SaveRelay.jsonStringArray(Arrays.asList("a", "b")), "[\"a\",\"b\"]", "two ids");
        equal(SaveRelay.jsonStringArray(Arrays.asList("", "b")), "[\"\",\"b\"]", "an empty id");
    }

    private static final String EMOJI = "Deck \ud83c\udfae";

    private static byte[] utf8(String text) {
        return text.getBytes(StandardCharsets.UTF_8);
    }

    /** Records what reaches the app; its http gives {@code answer}, null unless a test sets it. */
    private static class FakeHost implements SaveRelayHost {
        final Map<String, String> store = new HashMap<String, String>();
        final List<String> seen = new ArrayList<String>();
        boolean broken;
        boolean refuses;
        byte[] answer;

        @Override
        public byte[] credentialGet(String account) {
            String secret = store.get(account);
            return secret == null ? null : utf8(secret);
        }

        @Override
        public boolean credentialSet(String account, String secret) {
            if (broken) {
                throw new IllegalStateException("store");
            }
            if (refuses) {
                return false;
            }
            store.put(account, secret);
            return true;
        }

        @Override
        public boolean credentialDelete(String account) {
            if (refuses) {
                return false;
            }
            store.remove(account);
            return true;
        }

        @Override
        public byte[] http(String method, String url, String headers, byte[] body, long max) {
            if (broken) {
                throw new IllegalStateException("network");
            }
            seen.add(method + " " + url + " " + headers + " " + max);
            return answer;
        }
    }

    private static void hostBridge() {
        final FakeHost host = new FakeHost();
        final JniHostBridge bridge = new JniHostBridge(host);
        String account = "acct " + EMOJI;
        String stored = "s3cret " + EMOJI;
        byte[] secret = utf8(stored);
        check(bridge.credentialSet(utf8(account), secret), "set");
        check(Arrays.equals(secret, new byte[secret.length]), "the secret is wiped");
        equal(host.store, Collections.singletonMap(account, stored),
                "the secret is stored under its account, 4-byte characters whole");
        check(Arrays.equals(bridge.credentialGet(utf8(account)), utf8(stored)), "get");
        check(bridge.credentialGet(utf8("absent")) == null, "absent");
        check(bridge.credentialDelete(utf8(account)) && host.store.isEmpty(), "delete");

        byte[] headers = utf8("A: b\n");
        bridge.http(utf8("GET"), utf8("https://example.test/"), headers, new byte[0], 5);
        bridge.http(utf8("GET"), utf8("https://example.test/"), null, new byte[0], 0);
        equal(host.seen, Arrays.asList(
                "GET https://example.test/ A: b\n 5", "GET https://example.test/ null 0"), "http");
        check(Arrays.equals(headers, new byte[headers.length]), "the headers are wiped");

        // What the host answers is what the library hears: a refusal is not a success.
        host.answer = new byte[] {0, -1, 7};
        check(bridge.http(utf8("GET"), utf8("u"), null, new byte[0], 0) == host.answer,
                "the http answer is passed on");
        host.answer = null;
        check(bridge.http(utf8("GET"), utf8("u"), null, new byte[0], 0) == null, "no answer");
        host.store.put(account, stored);
        host.refuses = true;
        check(!bridge.credentialSet(utf8(account), utf8("new")), "a refused set is false");
        check(!bridge.credentialDelete(utf8(account)), "a refused delete is false");
        host.refuses = false;

        // Wiped also when the host throws; the exception goes on to the JNI shim.
        host.broken = true;
        final byte[] lost = utf8("token");
        check(throwsType(IllegalStateException.class,
                () -> bridge.credentialSet(utf8("a"), lost)), "set throws");
        final byte[] sent = utf8("Authorization: x\n");
        check(throwsType(IllegalStateException.class,
                () -> bridge.http(utf8("GET"), utf8("u"), sent, new byte[0], 0)), "http throws");
        check(Arrays.equals(lost, new byte[lost.length])
                && Arrays.equals(sent, new byte[sent.length]), "wiped after a throw");
        check(throwsType(NullPointerException.class, () -> new JniHostBridge(null)), "no host");
    }

    private static void multicastLock() {
        final List<String> events = new ArrayList<String>();
        HubMulticastLock lock = SaveRelay.acquireQuietly(() -> () -> events.add("release"));
        SaveRelay.releaseQuietly(lock);
        equal(events, Collections.singletonList("release"), "released once");
        check(SaveRelay.acquireQuietly(() -> {
            throw new SecurityException("denied");
        }) == null, "a denied lock is no lock");
        check(SaveRelay.acquireQuietly(MulticastLockProvider.NOOP) == null, "no-op");
        SaveRelay.releaseQuietly(null);
        SaveRelay.releaseQuietly(() -> {
            throw new IllegalStateException("gone");
        });
    }

    // With the native library.

    private static void envelope(String answer, String command) {
        check(answer.startsWith("{\"ok\":") && answer.contains("\"command\":\"" + command + "\""),
                "a " + command + " envelope, got " + answer);
    }

    private static SaveRelay open(File root, SaveRelayHost host) {
        return new SaveRelay(
                new File(root, "home " + EMOJI).getPath(),
                new File(root, "data").getPath(),
                new File(root, "config").getPath(),
                null,
                host);
    }

    private static void nativeCalls(String library) throws Exception {
        SaveRelayLibrary.resetForTest();
        SaveRelayLibrary.loader = name -> System.load(new File(library).getAbsolutePath());
        equal(SaveRelay.interfaceVersion(), SaveRelay.INTERFACE_VERSION, "interface version");
        File root = Files.createTempDirectory("save-relay-java").toFile();
        FakeHost host = new FakeHost();
        SaveRelay relay = open(root, host);
        try {
            check(relay.isReady && relay.isReady() && relay.getInitialized().equals(
                    relay.initialized), relay.initialized);
            everyCall(relay, root);
            hubLock(relay, root);
        } finally {
            relay.close();
        }
        closeWaits(root, host);
    }

    /** One call of each method: an unbound native would throw UnsatisfiedLinkError. */
    private static void everyCall(SaveRelay r, File root) {
        String dest = new File(root, "dest").getPath();
        String state = new File(root, "state").getPath();
        String app = "example-game";
        List<String> ids = Arrays.asList("abc");
        equal(r.gameFilesVersion(), SaveRelay.GAME_FILES_VERSION, "game-files version");
        equal(r.hubVersion(), SaveRelay.HUB_VERSION, "hub version");
        envelope(r.pull(null, null, null), "pull");
        envelope(r.push(null, null, null), "push");
        envelope(r.checkpoint(null, null, null), "push");
        envelope(r.remark("demo-game"), "remark");
        envelope(r.pushBounded(null, null, null, SaveRelay.FINAL_PUSH_TIMEOUT_MS), "push");
        envelope(r.status(null, null), "status");
        envelope(r.pullAnyway(null, null, null), "pull");
        envelope(r.resolveConflict("{}"), "resolve-conflict");
        envelope(r.history("demo-game"), "history");
        envelope(r.restore(null, null, null), "restore");
        envelope(r.whereOpen(), "where");
        envelope(r.signOut(), "sign-out");
        envelope(r.syncOff(), "sync-off");
        envelope(r.accountStatus(), "status");
        envelope(r.mirrorStatus(), "mirror");
        envelope(r.mirrorSync(), "mirror");
        envelope(r.mirrorOff(), "sign-out");
        envelope(r.setup(null, null, "secret", null, null), "setup");
        envelope(r.signInStart(null, null, null, null), "setup");
        envelope(r.signInFinish(null), "setup");
        envelope(r.mirrorSignInStart(null, null, null, null), "setup");
        envelope(r.mirrorSignInFinish(null), "setup");
        envelope(r.gameFilesList(), "game-files-list");
        envelope(r.gameFilesPlan(app, dest, state), "game-files-plan");
        envelope(r.gameFilesDownload(app, dest, state), "game-files-download");
        envelope(r.gameFilesDownloadReadOnly(app, dest, state, null, null, null),
                "game-files-download");
        envelope(r.gameFilesDownloadReadOnly(app, dest, state, "old/android", ids, null),
                "game-files-download");
        envelope(r.gameFilesPublishExternal(app, dest, state, null, null, null),
                "game-files-publish-external");
        envelope(r.gameFilesInstalled(app, dest, state), "game-files-installed");
        envelope(r.gameFilesInstalledWithVerify(app, dest, state, true), "game-files-installed");
        envelope(r.gameFilesPlanLegacy(app, dest, state, "old/android"), "game-files-plan");
        envelope(r.gameFilesDownloadLegacy(app, dest, state, "old/android"),
                "game-files-download");
        envelope(r.gameFilesPlanExpecting(app, dest, state, ids, null), "game-files-plan");
        envelope(r.gameFilesDownloadExpecting(app, dest, state, ids, null),
                "game-files-download");
        envelope(r.gameFilesPlanLegacyExpecting(app, dest, state, "old/android", ids, null),
                "game-files-plan");
        envelope(r.gameFilesDownloadLegacyExpecting(app, dest, state, "old/android", ids, null),
                "game-files-download");
        envelope(r.gameFilesProgress(), "game-files-progress");
        envelope(r.gameFilesCancel(), "game-files-cancel");
        envelope(r.gameFilesCleanup(state), "game-files-cleanup");
        envelope(r.downloadGameFiles(null, dest), "game-files");
        envelope(r.gameFilesStatus(null, dest), "game-files-status");
        envelope(r.hubDiscover(app, 0), "hub-find");
        envelope(r.hubPaired(app), "hub-paired");
        envelope(r.hubPairStart(app, "203.0.113.1:1", "hub"), "hub-pair");
        envelope(r.hubPairFinish(false), "hub-pair");
        envelope(r.hubPull(app, "203.0.113.1:1", dest, state), "hub-pull");
        envelope(r.hubProgress(), "game-files-progress");
        envelope(r.hubCancel(), "game-files-cancel");
    }

    /** A lock is held around discovery and an address-less pull, and not otherwise. */
    private static void hubLock(SaveRelay relay, File root) {
        final List<String> events = new ArrayList<String>();
        MulticastLockProvider provider = () -> {
            events.add("acquire");
            return () -> events.add("release");
        };
        String dest = new File(root, "dest").getPath();
        String state = new File(root, "state").getPath();
        relay.hubDiscover("example-game", 0, provider);
        equal(events, Arrays.asList("acquire", "release"), "discover");
        events.clear();
        relay.hubPull("example-game", "203.0.113.1:1", dest, state, provider);
        check(events.isEmpty(), "an explicit address takes no lock: " + events);
        relay.hubPull("example-game", " ", dest, state, provider);
        equal(events, Arrays.asList("acquire", "release"), "a blank address");
        check(throwsType(NullPointerException.class,
                () -> relay.hubPull(null, null, dest, state)), "appId is required");
    }

    private static void closeWaits(File root, FakeHost host) throws Exception {
        final SaveRelay relay = open(root, host);
        final CountDownLatch running = new CountDownLatch(1);
        final CountDownLatch finish = new CountDownLatch(1);
        final boolean[] interrupted = new boolean[1];
        Thread download = new Thread(() -> relay.trackedDownload("game-files-download", () -> {
            running.countDown();
            await(finish);
            return "";
        }));
        Thread closer = new Thread(() -> {
            relay.close();
            interrupted[0] = Thread.currentThread().isInterrupted();
        });
        download.start();
        await(running);
        closer.start();
        closer.join(500);
        check(closer.isAlive(), "close() must wait for the download");
        closer.interrupt();
        closer.join(500);
        check(closer.isAlive(), "an interrupt must not end the wait");
        finish.countDown();
        closer.join(10_000);
        download.join(10_000);
        check(!closer.isAlive() && !download.isAlive(), "close() returns after the download");
        check(interrupted[0], "the interrupt flag is kept");

        final String closed = "\"code\":\"usage\",\"message\":\"SaveRelay is closed\"}}";
        equal(relay.gameFilesDownload("a", "b", "c"),
                "{\"ok\":false,\"command\":\"game-files-download\",\"error\":{\"class\":\"fatal\","
                        + closed,
                "a closed game-files call");
        equal(relay.hubPull("a", null, "b", "c"),
                "{\"ok\":false,\"command\":\"hub-pull\",\"error\":{" + closed,
                "a closed hub call");

        // An older instance's close() leaves the newer one's host in place.
        SaveRelay older = open(root, host);
        SaveRelay newer = open(root, host);
        older.close();
        host.seen.clear();
        envelope(newer.setup("https://example.test/", "user", "password", null, null), "setup");
        check(!host.seen.isEmpty(), "the newer instance still reaches its host");
        newer.close();
        newer.close();
    }

    private static void await(CountDownLatch latch) {
        try {
            check(latch.await(10, TimeUnit.SECONDS), "a latch timed out");
        } catch (InterruptedException e) {
            throw new AssertionError(e);
        }
    }
}
