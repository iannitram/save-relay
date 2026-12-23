/*
 * SPDX-License-Identifier: MIT
 *
 * The Java twin of save-relay's Kotlin wrapper (SaveRelayHost.kt), for apps built without Kotlin.
 * Adapted from iannitram/ACNH-Universal android/java/org/saverelay/SaveRelayHost.java at
 * d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see NOTICE).
 */
package org.saverelay;

/**
 * What the app supplies to save-relay: its credential store and its HTTP client.
 */
public interface SaveRelayHost {
    /** The secret stored under {@code account}, or {@code null} when there is none. */
    byte[] credentialGet(String account);

    /**
     * Stores (or replaces) {@code secret} under {@code account}; {@code false} when it could not be
     * stored.
     *
     * <p>Besides setup, the library calls this in the middle of {@code pull}, {@code push},
     * {@code status} or a game-file call when Google Drive or Dropbox rotates the refresh token,
     * before it uses the new access token. Returning {@code false} (or throwing) then ends that
     * call with error code {@code token_not_stored} (class {@code fatal}) in its envelope, so the
     * new token is never lost silently: make the store writable and call again
     * ({@code reauth_needed} means sign in again).
     */
    boolean credentialSet(String account, String secret);

    /** Removes the secret stored under {@code account}; {@code false} when it could not be. */
    boolean credentialDelete(String account);

    /**
     * Performs one HTTP request and returns {@link SaveRelayResponse#toWire()}, or {@code null}
     * on a transport failure (DNS, TLS, connection, timeout). When {@code maxResponseBytes} is not
     * 0, read at most {@code maxResponseBytes + 1} body bytes and return them: a longer answer is
     * refused as too large (a range the server ignored), which {@code null} would turn into a
     * retryable network failure.
     *
     * <p>Do not follow redirects ({@code setInstanceFollowRedirects(false)}): return a 3xx answer
     * as it is, {@code Location} header included. The library judges every hop itself and cannot
     * see one this method followed.
     *
     * <p>Android {@code HttpURLConnection} notes (see {@code docs/android.md}):
     * <ul>
     * <li>For {@code POST} with no {@code Content-Type} header, set
     * {@code Content-Type: application/octet-stream}.</li>
     * <li>Only call {@code setDoOutput(true)} when {@code body} is non-empty.</li>
     * <li>Default {@code Accept-Encoding} to {@code identity} so response bytes are not
     * transparently unzipped.</li>
     * <li>Catch {@code Throwable} and log class, method, and sanitized message and URL. Remove
     * query, fragment, userinfo, and secrets; omit unsafe message or path data. Never log headers
     * or bodies.</li>
     * </ul>
     */
    byte[] http(String method, String url, String headers, byte[] body, long maxResponseBytes);
}
