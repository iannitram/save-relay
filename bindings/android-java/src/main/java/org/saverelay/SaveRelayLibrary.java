/*
 * SPDX-License-Identifier: MIT
 *
 * The Java twin of save-relay's Kotlin wrapper (SaveRelayLibrary.kt), for apps built without
 * Kotlin. ACNH-Universal's Java copy of the wrapper loads its own library in SaveRelay; this
 * class replaces that with save-relay's useLibrary.
 */
package org.saverelay;

/**
 * Selects and loads the native library that backs {@link SaveRelay}.
 *
 * <p>By default {@link SaveRelay} loads {@code "save_relay"} ({@code libsave_relay.so}). An app
 * that links save-relay's C interface and {@code save_relay_jni.c} into its own native library
 * calls {@link SaveRelay#useLibrary} once before the first {@link SaveRelay} is created or
 * {@link SaveRelay#interfaceVersion} is called.
 */
public final class SaveRelayLibrary {
    public static final String DEFAULT_NAME = "save_relay";

    /** How a library is loaded; a test replaces it. */
    interface Loader {
        void load(String name);
    }

    private static final Object LOCK = new Object();
    private static String name = DEFAULT_NAME;
    private static boolean loaded;

    static Loader loader = new Loader() {
        @Override
        public void load(String library) {
            System.loadLibrary(library);
        }
    };

    private SaveRelayLibrary() {}

    public static void useLibrary(String name) {
        if (isBlank(name)) {
            throw new IllegalArgumentException("SaveRelay library name must not be blank");
        }
        synchronized (LOCK) {
            if (loaded) {
                throw new IllegalStateException("SaveRelay native library is already loaded");
            }
            SaveRelayLibrary.name = name;
        }
    }

    public static void ensureLoaded() {
        synchronized (LOCK) {
            if (loaded) {
                return;
            }
            loader.load(name);
            loaded = true;
        }
    }

    static void resetForTest() {
        synchronized (LOCK) {
            loaded = false;
            name = DEFAULT_NAME;
        }
    }

    /**
     * Kotlin's {@code isBlank}, no-break spaces included; {@code String.isBlank} is newer than
     * the Java this compiles for.
     */
    static boolean isBlank(String text) {
        for (int i = 0; i < text.length(); i++) {
            char ch = text.charAt(i);
            if (!Character.isWhitespace(ch) && !Character.isSpaceChar(ch)) {
                return false;
            }
        }
        return true;
    }
}
