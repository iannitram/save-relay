package org.saverelay.example

import org.saverelay.FileCredentialStore
import org.saverelay.HttpUrlConnectionHost
import org.saverelay.SaveRelayResponse
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.InputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.net.URL
import java.nio.charset.StandardCharsets

/**
 * Debug harness only, never shipped. It sends every method over plain `http://` and hands any other
 * URL to [HttpUrlConnectionHost]. It exists solely so the harness can talk to a local Nextcloud test
 * container over adb: `HttpURLConnection` cannot send PROPFIND, MKCOL, MOVE or COPY there, and this
 * little socket client can. A real Nextcloud app brings OkHttp (or similar), as
 * `HttpUrlConnectionHost`'s header says.
 */
class CleartextTestHost(
    credentials: FileCredentialStore,
    private val log: ((String) -> Unit)? = null,
) : HttpUrlConnectionHost(credentials, log = log) {

    override fun http(
        method: String,
        url: String,
        headers: String?,
        body: ByteArray,
        maxResponseBytes: Long,
    ): ByteArray? {
        if (!url.startsWith("http://", ignoreCase = true)) {
            return super.http(method, url, headers, body, maxResponseBytes)
        }
        var socket: Socket? = null
        try {
            val target = URL(url)
            val host = target.host
            val port = if (target.port >= 0) target.port else 80
            val path = buildString {
                append(if (target.path.isNullOrEmpty()) "/" else target.path)
                if (target.query != null) append('?').append(target.query)
            }
            val request = StringBuilder()
            request.append(method).append(' ').append(path).append(" HTTP/1.1\r\n")
            request.append("Host: ").append(host)
            if (port != 80) request.append(':').append(port)
            request.append("\r\n")
            var acceptEncoding = false
            headers?.split('\n')?.forEach { raw ->
                val line = raw.trim()
                if (line.isEmpty()) return@forEach
                val colon = line.indexOf(':')
                if (colon <= 0) return@forEach
                val name = line.substring(0, colon).trim()
                if (name.equals("Content-Length", true) ||
                    name.equals("Host", true) ||
                    name.equals("Connection", true)
                ) {
                    return@forEach
                }
                if (name.equals("Accept-Encoding", true)) acceptEncoding = true
                request.append(name).append(": ").append(line.substring(colon + 1).trim()).append("\r\n")
            }
            if (!acceptEncoding) request.append("Accept-Encoding: identity\r\n")
            request.append("Connection: close\r\n")
            if (body.isNotEmpty() || declaresEmptyLength(method)) {
                request.append("Content-Length: ").append(body.size).append("\r\n")
            }
            request.append("\r\n")

            val connection = Socket()
            socket = connection
            connection.connect(InetSocketAddress(host, port), CONNECT_TIMEOUT_MS)
            connection.soTimeout = READ_TIMEOUT_MS
            val output = connection.getOutputStream()
            output.write(request.toString().toByteArray(StandardCharsets.UTF_8))
            if (body.isNotEmpty()) output.write(body)
            output.flush()

            val input = connection.getInputStream()
            val statusLine = readLine(input) ?: throw IOException("no status line")
            val statusParts = statusLine.trim().split(Regex("\\s+"))
            if (statusParts.size < 2) throw IOException("bad status line")
            val status = statusParts[1].toIntOrNull() ?: throw IOException("bad status")
            if (status !in 100..599) throw IOException("bad status")

            val responseHeaders = StringBuilder()
            var chunked = false
            var contentLength: Long? = null
            var line = readLine(input) ?: throw IOException("no header end")
            while (line.isNotEmpty()) {
                val colon = line.indexOf(':')
                if (colon > 0) {
                    val name = line.substring(0, colon).trim()
                    val value = line.substring(colon + 1).trim()
                    responseHeaders.append(name).append(": ").append(value).append('\n')
                    if (name.equals("Transfer-Encoding", true) && value.contains("chunked", true)) {
                        chunked = true
                    }
                    if (name.equals("Content-Length", true)) {
                        val parsed = value.toLongOrNull()
                        if (parsed != null) contentLength = parsed
                    }
                }
                line = readLine(input) ?: throw IOException("no header end")
            }

            val limit =
                if (maxResponseBytes > 0L && maxResponseBytes < Long.MAX_VALUE) {
                    maxResponseBytes + 1
                } else {
                    Long.MAX_VALUE
                }
            val fixedLength = contentLength
            val answer = when {
                method.equals("HEAD", true) || status == 204 || status == 304 -> ByteArray(0)
                chunked -> readChunked(input, limit)
                fixedLength != null -> readFixed(input, fixedLength, limit)
                else -> readUpTo(input, limit)
            }
            return SaveRelayResponse(status, responseHeaders.toString(), answer).toWire()
        } catch (e: Throwable) {
            log?.invoke("save-relay http failed: ${e.javaClass.simpleName} ($method http://${hostOf(url)})")
            return null
        } finally {
            try {
                socket?.close()
            } catch (ignored: Throwable) {
            }
        }
    }

    /** The host of [url] for a log line, never a path or a query. */
    private fun hostOf(url: String): String = try {
        URL(url).host
    } catch (e: Throwable) {
        "an unreadable address"
    }

    private fun declaresEmptyLength(method: String): Boolean =
        METHODS_WITH_EMPTY_LENGTH.any { it.equals(method, true) }

    /** One header or status line of the answer, without its line end. */
    private fun readLine(input: InputStream): String? {
        val out = ByteArrayOutputStream()
        while (true) {
            val b = input.read()
            if (b < 0) {
                if (out.size() == 0) return null
                break
            }
            if (b == '\n'.code) break
            if (b != '\r'.code) out.write(b)
        }
        return String(out.toByteArray(), StandardCharsets.ISO_8859_1)
    }

    /** At most [limit] bytes from [input], or fewer at the end of the body. */
    private fun readUpTo(input: InputStream, limit: Long): ByteArray {
        val out = ByteArrayOutputStream()
        val buffer = ByteArray(16 * 1024)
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

    /** Exactly [length] body bytes, or at most [limit] of them when the cap is lower. */
    private fun readFixed(input: InputStream, length: Long, limit: Long): ByteArray {
        if (length <= 0L) return ByteArray(0)
        return readUpTo(input, minOf(length, limit))
    }

    /** A chunked body, decoded, at most [limit] bytes. */
    private fun readChunked(input: InputStream, limit: Long): ByteArray {
        val out = ByteArrayOutputStream()
        val buffer = ByteArray(16 * 1024)
        var total = 0L
        while (total < limit) {
            val sizeLine = readLine(input) ?: throw IOException("no chunk size")
            val semicolon = sizeLine.indexOf(';')
            val hex = (if (semicolon >= 0) sizeLine.substring(0, semicolon) else sizeLine).trim()
            val size = hex.toLongOrNull(16) ?: throw IOException("bad chunk size")
            if (size < 0L) throw IOException("bad chunk size")
            if (size == 0L) {
                while (true) {
                    val trailer = readLine(input) ?: break
                    if (trailer.isEmpty()) break
                }
                break
            }
            var remaining = minOf(size, limit - total)
            val wanted = remaining
            while (remaining > 0L) {
                val n = input.read(buffer, 0, minOf(buffer.size.toLong(), remaining).toInt())
                if (n < 0) throw IOException("truncated chunk")
                out.write(buffer, 0, n)
                remaining -= n
                total += n
            }
            if (wanted < size) break
            readLine(input) ?: throw IOException("no chunk end")
        }
        return out.toByteArray()
    }

    private companion object {
        const val CONNECT_TIMEOUT_MS = 20_000
        const val READ_TIMEOUT_MS = 60_000
        val METHODS_WITH_EMPTY_LENGTH =
            listOf("POST", "PUT", "PROPFIND", "MKCOL", "MOVE", "COPY", "PATCH", "DELETE")
    }
}
