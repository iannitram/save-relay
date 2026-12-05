package org.saverelay

// Ported from ACNH-Universal's android/java/io/github/acnhrecomp/Relay.java (its `Host`, MIT;
// copyright (c) 2026 BelmanteGu (SuperMarioWonderRecomp) and ACNHRecomp contributors; see NOTICE):
// https://github.com/iannitram/ACNH-Universal/commit/44f39b37
// https://github.com/iannitram/ACNH-Universal/commit/29c51319
// Made generic here, with the size cap of the game-file contract (`maxResponseBytes + 1` bytes are
// handed back, not a transport failure) and a credential store of its own (ROADMAP K21).

import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.ProtocolException
import java.net.URL
import java.net.URLDecoder
import java.net.URLEncoder
import java.nio.charset.StandardCharsets

/**
 * A ready [SaveRelayHost] for Android apps: the network through `HttpURLConnection`, following
 * the rules of `docs/android.md`, and the credentials in a [FileCredentialStore].
 *
 * ```kotlin
 * val files = context.filesDir
 * val host = HttpUrlConnectionHost(FileCredentialStore(File(files, "save-relay-credentials")))
 * val relay = SaveRelay(files.path, "$files/relay-data", "$files/relay-config", null, host)
 * ```
 *
 * Methods: `HttpURLConnection` sends only the methods the platform allows. Android's allows
 * GET, POST, PUT, DELETE, HEAD and PATCH, which covers Dropbox and Google Drive. Nextcloud's
 * WebDAV also needs PROPFIND, MKCOL, MOVE and COPY: an app that offers Nextcloud brings a host
 * built on a client that sends any method (OkHttp, for example). Here such a request is a
 * transport failure, and [lastFailure] says why.
 *
 * Nothing is logged but the exception's class, the method and the server's scheme and host:
 * never a path, a query, a header, a body or a token.
 *
 * @param credentials where the refresh token and app passwords are kept.
 * @param connectTimeoutMs the connect timeout of each request.
 * @param readTimeoutMs the read timeout of each request (between two reads, not the whole body).
 * @param log where a failure's one line goes (for example `{ Log.w("save-relay", it) }`), or null.
 */
open class HttpUrlConnectionHost(
    private val credentials: FileCredentialStore,
    private val connectTimeoutMs: Int = 20_000,
    private val readTimeoutMs: Int = 60_000,
    private val log: ((String) -> Unit)? = null,
) : SaveRelayHost {
    /**
     * The latest transport failure, for an error message on screen: the exception's class, the
     * method and the server, as in "UnknownHostException (POST https://api.dropboxapi.com)".
     * Null after a request that got an answer.
     */
    @Volatile
    var lastFailure: String? = null
        private set

    override fun credentialGet(account: String): ByteArray? =
        credentials.get(account)?.toByteArray(StandardCharsets.UTF_8)

    override fun credentialSet(account: String, secret: String): Boolean = credentials.set(account, secret)

    override fun credentialDelete(account: String): Boolean = credentials.delete(account)

    override fun http(
        method: String,
        url: String,
        headers: String?,
        body: ByteArray,
        maxResponseBytes: Long,
    ): ByteArray? {
        var connection: HttpURLConnection? = null
        try {
            val c = open(URL(url))
            connection = c
            c.connectTimeout = connectTimeoutMs
            c.readTimeout = readTimeoutMs
            c.instanceFollowRedirects = false // as the desktop transport: the core sees every answer
            c.useCaches = false
            c.requestMethod = method
            var contentType = false
            var encoding = false
            headers?.split('\n')?.forEach { line ->
                val colon = line.indexOf(':')
                if (colon <= 0) return@forEach
                val name = line.substring(0, colon).trim()
                val value = line.substring(colon + 1).trim()
                if (name.equals("Content-Length", true) || name.equals("Host", true)) return@forEach
                if (name.equals("Content-Type", true)) contentType = true
                if (name.equals("Accept-Encoding", true)) encoding = true
                c.addRequestProperty(name, value)
            }
            // A POST without a type gets "application/x-www-form-urlencoded" from HttpURLConnection,
            // which Dropbox's download and list calls refuse with 400 (their arguments travel in a
            // header). And no transparent gzip: the bytes and lengths stay the server's.
            if (method.equals("POST", true) && !contentType) {
                c.setRequestProperty("Content-Type", "application/octet-stream")
            }
            if (!encoding) c.setRequestProperty("Accept-Encoding", "identity")
            if (body.isNotEmpty()) { // an empty body is sent as none
                c.doOutput = true
                c.setFixedLengthStreamingMode(body.size)
                c.outputStream.use { it.write(body) }
            }
            val status = c.responseCode
            if (status !in 100..599) throw IOException("no HTTP status")
            val lines = StringBuilder()
            for ((name, values) in c.headerFields) {
                if (name == null) continue // the status line
                for (value in values) lines.append(name).append(": ").append(value).append('\n')
            }
            val stream: InputStream? = if (status < 400) c.inputStream else c.errorStream
            val answer = stream?.use { read(it, maxResponseBytes) } ?: ByteArray(0)
            lastFailure = null
            return SaveRelayResponse(status, lines.toString(), answer).toWire()
        } catch (e: Throwable) {
            val where = "$method ${server(url)}"
            val why = if (e is ProtocolException && connection?.requestMethod != method) {
                "this method is not supported by HttpURLConnection"
            } else {
                e.javaClass.simpleName
            }
            lastFailure = "$why ($where)"
            log?.invoke("save-relay http failed: $why ($where)")
            return null
        } finally {
            connection?.disconnect()
        }
    }

    /**
     * Opens the connection for [url]. Override it to set a proxy, a socket factory or a network
     * (`Network.openConnection`, to send over Wi-Fi only).
     */
    protected open fun open(url: URL): HttpURLConnection = url.openConnection() as HttpURLConnection

    private companion object {
        // The whole body, or at most `max + 1` bytes of it when `max` is not 0: the core refuses a
        // longer answer as too large (a range the server ignored), which a null would turn into a
        // network failure to retry.
        fun read(input: InputStream, max: Long): ByteArray {
            val out = ByteArrayOutputStream()
            val buffer = ByteArray(16 * 1024)
            val limit = if (max > 0 && max < Long.MAX_VALUE) max + 1 else Long.MAX_VALUE
            var total = 0L
            while (total < limit) {
                val want = minOf(buffer.size.toLong(), limit - total).toInt()
                val n = input.read(buffer, 0, want)
                if (n < 0) break
                out.write(buffer, 0, n)
                total += n
            }
            return out.toByteArray()
        }

        // scheme://host[:port] only: a path can hold an account name.
        fun server(url: String): String = try {
            val u = URL(url)
            u.protocol + "://" + u.host + (if (u.port >= 0) ":" + u.port else "")
        } catch (e: Exception) {
            "an unreadable address"
        }
    }
}

/**
 * The app's save-relay credentials (refresh tokens, Nextcloud app passwords) in one file that only
 * the app's user can read, in the app's private files folder. Each change is written to a
 * temporary file beside it, flushed to the disk and renamed over the old one, so a crash leaves the
 * old file or the new one, never half of one.
 *
 * Keep the file out of cloud backup and device-to-device transfer (`docs/android.md`): a refresh
 * token belongs to this device.
 *
 * A file that cannot be read makes [get] throw, which save-relay reports as a credential store
 * failure, not as "signed out".
 */
class FileCredentialStore(private val file: File) {
    @Suppress("PLATFORM_CLASS_MAPPED_TO_KOTLIN")
    private val lock = java.lang.Object()

    /** The secret of [account], or null when there is none. Throws when the file cannot be read. */
    fun get(account: String): String? = synchronized(lock) { load()[account] }

    /** Stores or replaces the secret of [account]. False when it could not be written. */
    fun set(account: String, secret: String): Boolean = synchronized(lock) {
        try {
            val all = load()
            all[account] = secret
            save(all)
            true
        } catch (e: Exception) {
            false
        }
    }

    /** Removes [account]; one that is not there is success. False when it could not be written. */
    fun delete(account: String): Boolean = synchronized(lock) {
        try {
            val all = load()
            if (all.remove(account) != null) save(all)
            true
        } catch (e: Exception) {
            false
        }
    }

    private fun load(): MutableMap<String, String> {
        val all = LinkedHashMap<String, String>()
        if (!file.exists()) return all
        val lines = String(file.readBytes(), StandardCharsets.UTF_8).split('\n')
        if (lines.firstOrNull() != HEADER) throw IOException("the credential file is not one this version reads")
        for (line in lines.drop(1)) {
            if (line.isEmpty()) continue
            val eq = line.indexOf('=')
            if (eq <= 0) throw IOException("the credential file is damaged")
            all[decode(line.substring(0, eq))] = decode(line.substring(eq + 1))
        }
        return all
    }

    private fun save(all: Map<String, String>) {
        val text = StringBuilder(HEADER).append('\n')
        for ((account, secret) in all) text.append(encode(account)).append('=').append(encode(secret)).append('\n')
        file.parentFile?.mkdirs()
        val temporary = File(file.path + ".tmp")
        temporary.delete()
        if (!temporary.createNewFile()) throw IOException("the credential file could not be created")
        ownerOnly(temporary)
        FileOutputStream(temporary).use { out ->
            out.write(text.toString().toByteArray(StandardCharsets.UTF_8))
            out.flush()
            out.fd.sync()
        }
        if (!temporary.renameTo(file)) {
            temporary.delete()
            throw IOException("the credential file could not be replaced")
        }
    }

    private companion object {
        const val HEADER = "save-relay credentials 1"

        fun encode(text: String): String = URLEncoder.encode(text, "UTF-8")

        fun decode(text: String): String = URLDecoder.decode(text, "UTF-8")

        // rw------- (the app's private folder is already the app's alone; this keeps it so).
        fun ownerOnly(f: File) {
            f.setReadable(false, false)
            f.setWritable(false, false)
            f.setExecutable(false, false)
            f.setReadable(true, true)
            f.setWritable(true, true)
        }
    }
}
