package org.saverelay

// Ported from ACNH-Universal's android/java/io/github/acnhrecomp/DropboxAuth.java (MIT; copyright
// (c) 2026 BelmanteGu (SuperMarioWonderRecomp) and ACNHRecomp contributors; see NOTICE), where it
// was written for the Android 15 sign-in failure of ACNH-Universal #261:
// https://github.com/iannitram/ACNH-Universal/commit/9e95cf74
// https://github.com/iannitram/ACNH-Universal/commit/753ba5a6
// https://github.com/iannitram/ACNH-Universal/commit/dc9fd7b1
// Made generic here: any app, Dropbox or Google Drive, the app's own return link and words.

import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketException
import java.net.SocketTimeoutException
import java.net.URI
import java.net.URLDecoder
import java.nio.charset.StandardCharsets

/**
 * The browser sign-in for Dropbox and Google Drive on Android, done the way `docs/android.md`
 * says it must be on Android 15 and later (#306, #307).
 *
 * [start] asks save-relay for the sign-in page ([SaveRelay.signInStart]), listens on the
 * loopback address of [redirectUri] (Dropbox's registered one is [DROPBOX_REDIRECT]) and hands
 * the page to the app's `open` callback (a Custom Tab, see `docs/android.md`). When the browser
 * comes back with this sign-in's `state`, the helper answers at once with a page that sends the
 * browser back to the app ([returnLink]), waits until the app says it is in front again
 * ([setForeground]), and only then calls [SaveRelay.signInFinish], trying again a few times,
 * [FINISH_RETRY_MS] apart, while save-relay answers `server_unreachable` or `server_error`
 * (it keeps the pending sign-in for those). [await] gives the outcome.
 *
 * Use one instance per app. Call [setForeground] from the activity's `onResume` (true) and
 * `onPause` (false). A foreground service that is already running (a game-file download) also
 * gives the app the network: pass `hasNetwork` to say so.
 *
 * Nothing of the sign-in is logged: not the address, the code, the state or a token.
 *
 * @param relay the app's one [SaveRelay].
 * @param returnLink the link the browser opens to come back, for example
 *   `intent://signed-in#Intent;scheme=myapp;package=com.example.myapp;end`. The activity it
 *   opens should forward only the link's `Uri` to the main one (`docs/android.md`).
 * @param words the text of the pages the browser shows (the app's name and language).
 * @param redirectUri the loopback address registered for the service; its port is listened on.
 * @param hasNetwork true while something other than the activity keeps the app's network
 *   (a running foreground service); checked while the helper waits for the foreground.
 */
class LoopbackSignIn(
    private val relay: SaveRelay,
    private val returnLink: String,
    private val words: Words = Words(),
    private val redirectUri: String = DROPBOX_REDIRECT,
    private val hasNetwork: () -> Boolean = { false },
) {
    /** The words of the three pages the browser can show. Plain text: the helper escapes it. */
    class Words(
        val appName: String = "the app",
        val returning: String = "Returning to the app",
        val goBack: String = "Go back to the app to finish signing in.",
        val button: String = "Back to the app",
        val cancelled: String = "The sign-in was cancelled. Go back to the app.",
        val notThis: String = "This is not the current sign-in. Go back to the app.",
    )

    /** The sign-in could not start: save-relay refused it, or the loopback port is taken. */
    class StartException(message: String) : Exception(message)

    @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
    private val lock = java.lang.Object()
    private var generation = 0
    private var finished = 0
    private var failed: String? = null
    private var foreground = false
    private var cancelled = false
    private var waiting: ServerSocket? = null

    private val port: Int = URI(redirectUri).port.also {
        require(it in 1..65535) { "redirectUri must name a loopback port" }
    }

    /** The activity is in front (`onResume`: true) or not (`onPause`: false). */
    fun setForeground(active: Boolean) {
        synchronized(lock) {
            foreground = active
            if (active) lock.notifyAll()
        }
    }

    /** The number of the latest sign-in ([start]'s answer), for [await] and [cancel]. */
    fun current(): Int = synchronized(lock) { generation }

    /**
     * Starts a sign-in to [service] (`dropbox` or `gdrive`) and opens its page through [open],
     * which is called on this thread. Returns this sign-in's number. A newer start supersedes an
     * older one, whose [await] then answers "another sign-in started". Call it off the main
     * thread: [SaveRelay.signInStart] may read the disk.
     *
     * @throws StartException when save-relay refuses or the loopback port cannot be opened.
     */
    fun start(service: String, device: String? = null, root: String? = null, open: (String) -> Unit): Int {
        val gen: Int
        synchronized(lock) {
            closeWaiting()
            failed = null
            cancelled = false
            gen = ++generation
            lock.notifyAll() // an older await ends: superseded
        }
        val started = relay.signInStart(service, redirectUri, device, root)
        if (!started.contains("\"ok\":true")) throw StartException(errorMessage(started))
        val url = jsonString(started, "url") ?: throw StartException("save-relay's answer has no sign-in page")
        val query = try {
            URI(url).rawQuery ?: ""
        } catch (e: java.net.URISyntaxException) {
            throw StartException("save-relay's sign-in page is not a valid address")
        }
        val state = queryParam(query, "state") ?: throw StartException("save-relay's sign-in page has no state")
        val server = try {
            ServerSocket(port, 4, InetAddress.getByName("127.0.0.1"))
        } catch (e: Exception) {
            throw StartException("the sign-in's loopback port $port could not be opened (${e.javaClass.simpleName})")
        }
        server.soTimeout = SIGN_IN_TIMEOUT_MS
        synchronized(lock) {
            if (gen != generation) { // superseded while starting
                server.close()
                return gen
            }
            waiting = server
        }
        Thread({ listen(server, state, gen) }, "save-relay sign-in").start()
        try {
            open(url)
        } catch (t: Throwable) {
            cancel(gen)
            throw t
        }
        return gen
    }

    /**
     * Waits for sign-in [gen] to end: null when save-relay is set up, otherwise why not
     * ("cancelled", "another sign-in started", or save-relay's message). Blocks: call it off
     * the main thread.
     */
    fun await(gen: Int): String? {
        synchronized(lock) {
            while (finished < gen && generation == gen) {
                try {
                    lock.wait()
                } catch (e: InterruptedException) {
                    return "interrupted"
                }
            }
            return if (generation != gen) "another sign-in started" else failed
        }
    }

    /** Stops sign-in [gen] waiting for the browser or for the app to come back. */
    fun cancel(gen: Int) {
        synchronized(lock) {
            if (gen != generation) return
            cancelled = true
            closeWaiting()
            lock.notifyAll()
        }
    }

    private fun closeWaiting() {
        try {
            waiting?.close()
        } catch (ignored: Exception) {
        }
        waiting = null
    }

    private fun listen(server: ServerSocket, state: String, gen: Int) {
        var error: String? = try {
            serve(server, state, gen)
        } catch (e: Exception) {
            if (server.isClosed) "cancelled" else "the sign-in stopped (${e.javaClass.simpleName})"
        } finally {
            try {
                server.close()
            } catch (ignored: Exception) {
            }
            synchronized(lock) { if (waiting === server) waiting = null }
        }
        synchronized(lock) {
            if (gen == generation) {
                if (cancelled && error == null) error = "cancelled"
                failed = error
                finished = gen
                lock.notifyAll()
            }
        }
    }

    // Answers requests until one carries this sign-in's state, sends the browser back to the app,
    // and hands the redirect to save-relay once the app has its network again.
    private fun serve(server: ServerSocket, state: String, gen: Int): String? {
        while (true) {
            val socket: Socket = server.accept()
            try {
                socket.soTimeout = REQUEST_TIMEOUT_MS
                val input = socket.getInputStream()
                val line = readLine(input)
                // Read the rest of the request: closing with it unread resets the connection and
                // the browser shows an error instead of the page.
                while (readLine(input).isNotEmpty()) {
                }
                val space = line.lastIndexOf(' ')
                val target = if (line.startsWith("GET ") && space > 4) line.substring(4, space) else ""
                val query = target.substringAfter('?', "")
                val code = queryParam(query, "code")
                val err = queryParam(query, "error")
                if ((code == null && err == null) || queryParam(query, "state") != state) {
                    // a favicon, a preconnect, or an older sign-in's page reloaded
                    reply(socket.getOutputStream(), 404, page(words.notThis))
                    continue
                }
                if (err != null) {
                    reply(socket.getOutputStream(), 200, page(words.cancelled))
                    return queryParam(query, "error_description")?.takeIf { it.isNotEmpty() }
                        ?: err.ifEmpty { "cancelled" }
                }
                // Back to the app before the code is exchanged: a backgrounded app on Android 15+
                // has no outbound network (docs/android.md).
                reply(socket.getOutputStream(), 200, returnPage())
                closeQuietly(socket)
                if (!waitForNetwork(gen)) return "cancelled"
                return finish(redirectBase() + target, gen)
            } catch (ignored: SocketTimeoutException) {
                // one connection that never sent its request: wait for the next
            } catch (e: SocketException) {
                if (server.isClosed) throw e // cancelled
            } finally {
                closeQuietly(socket)
            }
        }
    }

    private fun finish(redirectUrl: String, gen: Int): String? {
        var error: String? = null
        for (attempt in 1..FINISH_TRIES) {
            if (synchronized(lock) { generation != gen || cancelled }) return "cancelled"
            val answer = relay.signInFinish(redirectUrl)
            if (answer.contains("\"ok\":true")) return null
            error = errorMessage(answer)
            val code = jsonString(answer, "code")
            if (code != "server_unreachable" && code != "server_error") break
            if (attempt < FINISH_TRIES) {
                val deadline = System.currentTimeMillis() + FINISH_RETRY_MS
                synchronized(lock) {
                    while (generation == gen && !cancelled) {
                        val remaining = deadline - System.currentTimeMillis()
                        if (remaining <= 0L) break
                        try {
                            lock.wait(remaining)
                        } catch (ignored: InterruptedException) {
                            return error
                        }
                    }
                    if (generation != gen || cancelled) return "cancelled"
                }
            }
        }
        return error
    }

    private fun waitForNetwork(gen: Int): Boolean {
        synchronized(lock) {
            while (!foreground && !hasNetwork() && generation == gen && !cancelled) {
                try {
                    lock.wait(FOREGROUND_POLL_MS)
                } catch (ignored: InterruptedException) {
                    return false
                }
            }
            return generation == gen && !cancelled
        }
    }

    // scheme://host:port, without the redirect's path: the request target carries the path.
    private fun redirectBase(): String {
        val uri = URI(redirectUri)
        return "${uri.scheme}://${uri.rawAuthority}"
    }

    private fun returnPage(): String {
        val href = html(returnLink)
        return head() + "<h2>" + html(words.returning) + "</h2><p>" + html(words.goBack) + "</p>" +
            "<p><a href=\"" + href + "\" style=\"display:inline-block;padding:16px 28px;" +
            "border-radius:26px;background:#1a73e8;color:#fff;font-size:20px;text-decoration:none\">" +
            html(words.button) + "</a></p>" +
            "<script>location.replace(" + jsString(returnLink) + ")</script>"
    }

    private fun page(text: String): String =
        head() + "<h2>" + html(words.appName) + "</h2><p>" + html(text) + "</p>"

    private fun head(): String =
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\">" +
            "<title>" + html(words.appName) + "</title>" +
            "<body style=\"font-family:sans-serif;padding:2em;text-align:center\">"

    companion object {
        /** The loopback redirect registered for save-relay's Dropbox app (`src/clients.rs`). */
        const val DROPBOX_REDIRECT = "http://127.0.0.1:53710/"

        /** How many times [SaveRelay.signInFinish] is tried while the network is still coming back. */
        const val FINISH_TRIES = 4

        /** The wait between those tries: Android lifts the background block as the activity resumes. */
        const val FINISH_RETRY_MS = 300L

        private const val SIGN_IN_TIMEOUT_MS = 15 * 60 * 1000
        private const val REQUEST_TIMEOUT_MS = 5000
        private const val FOREGROUND_POLL_MS = 500L
        private const val MAX_LINE = 8192

        private fun closeQuietly(socket: Socket) {
            try {
                socket.close()
            } catch (ignored: Exception) {
            }
        }

        private fun readLine(input: InputStream): String {
            val bytes = ByteArrayOutputStream()
            while (bytes.size() < MAX_LINE) {
                val c = input.read()
                if (c < 0 || c == '\n'.code) break
                bytes.write(c)
            }
            return String(bytes.toByteArray(), StandardCharsets.UTF_8).trim()
        }

        private fun reply(out: OutputStream, status: Int, body: String) {
            val bytes = body.toByteArray(StandardCharsets.UTF_8)
            val reason = if (status == 200) "OK" else "Not Found"
            val headers = "HTTP/1.1 $status $reason\r\nContent-Type: text/html; charset=utf-8\r\n" +
                "Content-Length: ${bytes.size}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
            out.write(headers.toByteArray(StandardCharsets.US_ASCII))
            out.write(bytes)
            out.flush()
        }

        internal fun queryParam(query: String, name: String): String? {
            for (pair in query.split('&')) {
                val eq = pair.indexOf('=')
                if (eq > 0 && pair.substring(0, eq) == name) {
                    return try {
                        URLDecoder.decode(pair.substring(eq + 1), "UTF-8")
                    } catch (ignored: IllegalArgumentException) {
                        null
                    }
                }
            }
            return null
        }

        private fun html(text: String): String = text
            .replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
            .replace("\"", "&quot;").replace("'", "&#39;")

        // A JavaScript string literal that cannot end the script element.
        private fun jsString(text: String): String {
            val out = StringBuilder("\"")
            for (c in text) {
                when {
                    c == '"' || c == '\\' -> out.append('\\').append(c)
                    c < ' ' || c == '<' || c == '>' || c == '&' || c == '\'' ->
                        out.append(String.format("\\u%04x", c.code))
                    else -> out.append(c)
                }
            }
            return out.append('"').toString()
        }

        private fun errorMessage(envelope: String): String =
            jsonString(envelope, "message")?.takeIf { it.isNotEmpty() } ?: "save-relay could not sign in"

        /**
         * The first string value of [key] in a save-relay envelope, or null. Enough for the
         * envelopes of `signInStart` and `signInFinish`, whose keys this helper reads
         * (`url`, `code`, `message`) appear once in the part it looks at.
         */
        internal fun jsonString(json: String, key: String): String? {
            val marker = "\"" + key + "\":"
            var at = json.indexOf(marker)
            if (at < 0) return null
            at += marker.length
            while (at < json.length && json[at] == ' ') at++
            if (at >= json.length || json[at] != '"') return null
            val out = StringBuilder()
            var i = at + 1
            while (i < json.length) {
                val c = json[i]
                when (c) {
                    '"' -> return out.toString()
                    '\\' -> {
                        if (i + 1 >= json.length) return null
                        when (val e = json[i + 1]) {
                            'n' -> out.append('\n')
                            't' -> out.append('\t')
                            'r' -> out.append('\r')
                            'b' -> out.append('\b')
                            'f' -> out.append('\u000c')
                            'u' -> {
                                if (i + 6 > json.length) return null
                                val unit = json.substring(i + 2, i + 6).toIntOrNull(16) ?: return null
                                out.append(unit.toChar())
                                i += 4
                            }
                            else -> out.append(e)
                        }
                        i += 2
                        continue
                    }
                    else -> out.append(c)
                }
                i++
            }
            return null
        }
    }
}
