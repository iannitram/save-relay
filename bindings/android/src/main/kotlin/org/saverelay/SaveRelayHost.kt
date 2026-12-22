package org.saverelay

import java.nio.ByteBuffer
import java.nio.ByteOrder

interface SaveRelayHost {
    fun credentialGet(account: String): ByteArray?
    /**
     * Stores (or replaces) [secret] under [account]; `false` when it could not be stored.
     *
     * Besides setup, the library calls this in the middle of `pull`, `push`, `status` or a
     * game-file call when Google Drive or Dropbox rotates the refresh token, before it uses the
     * new access token. Returning `false` (or throwing) then ends that call with error code
     * `token_not_stored` (class `fatal`) in its envelope, so the new token is never lost
     * silently: make the store writable and call again (`reauth_needed` means sign in again).
     */
    fun credentialSet(account: String, secret: String): Boolean
    fun credentialDelete(account: String): Boolean
    /**
     * Performs one HTTP request and returns [SaveRelayResponse.toWire], or `null` on a transport
     * failure (DNS, TLS, connection, timeout). When [maxResponseBytes] is not 0, read at most
     * `maxResponseBytes + 1` body bytes and return them: a longer answer is refused as too large
     * (a range the server ignored), which `null` would turn into a retryable network failure.
     *
     * Do not follow redirects (`instanceFollowRedirects = false`): return a 3xx answer as it is,
     * `Location` header included. The library judges every hop itself and cannot see one this
     * method followed.
     *
     * Android `HttpURLConnection` notes (see `docs/android.md`):
     * - For `POST` with no `Content-Type` header, set `Content-Type: application/octet-stream`.
     * - Only call `setDoOutput(true)` when [body] is non-empty.
     * - Default `Accept-Encoding` to `identity` so response bytes are not transparently unzipped.
     * - Catch `Throwable` and log class, method, and sanitized message and URL. Remove query,
     *   fragment, userinfo, and secrets; omit unsafe message or path data. Never log headers/bodies.
     */
    fun http(
        method: String,
        url: String,
        headers: String?,
        body: ByteArray,
        maxResponseBytes: Long,
    ): ByteArray?
}

class SaveRelayResponse(
    @JvmField val status: Int,
    @JvmField val headers: String? = null,
    @JvmField val body: ByteArray = ByteArray(0),
) {
    fun toWire(): ByteArray {
        val headerBytes = (headers ?: "").toByteArray(Charsets.UTF_8)
        val wire = ByteBuffer.allocate(8 + headerBytes.size + body.size)
            .order(ByteOrder.BIG_ENDIAN)
        wire.putInt(status)
        wire.putInt(headerBytes.size)
        wire.put(headerBytes)
        wire.put(body)
        return wire.array()
    }
}
