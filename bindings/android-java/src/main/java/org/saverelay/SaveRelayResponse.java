/*
 * SPDX-License-Identifier: MIT
 *
 * The Java twin of save-relay's Kotlin wrapper (SaveRelayResponse in SaveRelayHost.kt), for apps
 * built without Kotlin. Adapted from iannitram/ACNH-Universal
 * android/java/org/saverelay/SaveRelayResponse.java at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
 * (MIT; see NOTICE).
 */
package org.saverelay;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;

/** One HTTP answer, as {@link SaveRelayHost#http} returns it. */
public final class SaveRelayResponse {
    public final int status;
    public final String headers;
    public final byte[] body;

    public SaveRelayResponse(int status, String headers, byte[] body) {
        this.status = status;
        this.headers = headers;
        this.body = body == null ? new byte[0] : body;
    }

    /**
     * The big-endian bytes the native library reads: the status, the length of the UTF-8 headers,
     * the headers, then the body.
     */
    public byte[] toWire() {
        byte[] headerBytes =
                (headers == null ? "" : headers).getBytes(StandardCharsets.UTF_8);
        ByteBuffer wire = ByteBuffer.allocate(8 + headerBytes.length + body.length)
                .order(ByteOrder.BIG_ENDIAN);
        wire.putInt(status);
        wire.putInt(headerBytes.length);
        wire.put(headerBytes);
        wire.put(body);
        return wire.array();
    }
}
