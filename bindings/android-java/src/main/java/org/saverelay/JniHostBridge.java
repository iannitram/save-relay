/*
 * SPDX-License-Identifier: MIT
 *
 * The Java twin of save-relay's Kotlin wrapper (JniHostBridge in SaveRelay.kt), for apps built
 * without Kotlin. ACNH-Universal's Java copy of the wrapper predates it (save-relay #779).
 */
package org.saverelay;

import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Objects;

/**
 * UTF-8 byte-array adapter between {@code save_relay_jni.c} and {@link SaveRelayHost} (#779), so
 * JNI callbacks never go through Modified UTF-8 and secret and header arrays are zeroed after use.
 * The JNI shim looks its methods up by name and signature: an app that shrinks its code (R8) must
 * keep them.
 */
final class JniHostBridge {
    private final SaveRelayHost host;

    JniHostBridge(SaveRelayHost host) {
        this.host = Objects.requireNonNull(host, "host");
    }

    public byte[] credentialGet(byte[] account) {
        return host.credentialGet(text(account));
    }

    public boolean credentialSet(byte[] account, byte[] secret) {
        try {
            return host.credentialSet(text(account), text(secret));
        } finally {
            Arrays.fill(secret, (byte) 0);
        }
    }

    public boolean credentialDelete(byte[] account) {
        return host.credentialDelete(text(account));
    }

    public byte[] http(
            byte[] method, byte[] url, byte[] headers, byte[] body, long maxResponseBytes) {
        try {
            return host.http(
                    text(method),
                    text(url),
                    headers == null ? null : text(headers),
                    body,
                    maxResponseBytes);
        } finally {
            if (headers != null) {
                Arrays.fill(headers, (byte) 0);
            }
        }
    }

    private static String text(byte[] bytes) {
        return new String(bytes, StandardCharsets.UTF_8);
    }
}
