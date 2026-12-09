package org.saverelay.example

import org.saverelay.FileCredentialStore
import java.io.ByteArrayOutputStream
import java.io.File
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.charset.StandardCharsets
import kotlin.concurrent.thread

/**
 * The JVM test for [CleartextTestHost] (#594), run beside `SaveRelayLibraryTest`: the class imports
 * no `android.*` type, so a loopback `ServerSocket` on a thread stands in for the local Nextcloud
 * test container. Each check calls the host's public `http` and reads the wire answer back.
 */
fun main() {
    val credentials = File.createTempFile("save-relay-cleartext", ".txt")
    credentials.deleteOnExit()
    val host = CleartextTestHost(FileCredentialStore(credentials))

    // A Content-Length response: the status line and every header are parsed and the body is exact.
    val fixedBody = "hello fixed".toByteArray(StandardCharsets.UTF_8)
    val fixedResponse = (
        "HTTP/1.1 200 OK\r\n" +
            "Content-Length: ${fixedBody.size}\r\n" +
            "Content-Type: text/plain\r\n" +
            "X-Test: yes\r\n" +
            "\r\n"
        ).toByteArray(StandardCharsets.ISO_8859_1) + fixedBody
    withServer(fixedResponse) { port ->
        val wire = host.http("GET", "http://127.0.0.1:$port/whatever", null, ByteArray(0), 0)
        checkNotNull(wire) { "the fixed-length request failed" }
        val answer = parse(wire)
        check(answer.status == 200) { "expected status 200, got ${answer.status}" }
        check(answer.headers.contains("Content-Type: text/plain")) {
            "the Content-Type header was not parsed: ${answer.headers}"
        }
        check(answer.headers.contains("X-Test: yes")) {
            "the X-Test header was not parsed: ${answer.headers}"
        }
        check(String(answer.body, StandardCharsets.UTF_8) == "hello fixed") {
            "expected the fixed body, got ${String(answer.body, StandardCharsets.UTF_8)}"
        }
    }

    // A chunked response is decoded across chunks.
    val chunkedResponse = (
        "HTTP/1.1 200 OK\r\n" +
            "Transfer-Encoding: chunked\r\n" +
            "\r\n" +
            "5\r\nhello\r\n" +
            "6\r\n world\r\n" +
            "0\r\n\r\n"
        ).toByteArray(StandardCharsets.ISO_8859_1)
    withServer(chunkedResponse) { port ->
        val wire = host.http("GET", "http://127.0.0.1:$port/chunked", null, ByteArray(0), 0)
        checkNotNull(wire) { "the chunked request failed" }
        val answer = parse(wire)
        check(answer.status == 200) { "expected status 200, got ${answer.status}" }
        check(answer.headers.contains("Transfer-Encoding: chunked")) {
            "the Transfer-Encoding header was not parsed: ${answer.headers}"
        }
        check(String(answer.body, StandardCharsets.UTF_8) == "hello world") {
            "expected the decoded chunked body, got ${String(answer.body, StandardCharsets.UTF_8)}"
        }
    }

    // A response longer than maxResponseBytes keeps maxResponseBytes + 1 bytes, never more.
    val longBody = ByteArray(100) { 'x'.code.toByte() }
    val longResponse = (
        "HTTP/1.1 200 OK\r\n" +
            "Content-Length: ${longBody.size}\r\n" +
            "\r\n"
        ).toByteArray(StandardCharsets.ISO_8859_1) + longBody
    withServer(longResponse) { port ->
        val wire = host.http("GET", "http://127.0.0.1:$port/long", null, ByteArray(0), 10)
        checkNotNull(wire) { "the capped request failed" }
        val answer = parse(wire)
        check(answer.status == 200) { "expected status 200, got ${answer.status}" }
        check(answer.body.size == 11) {
            "expected maxResponseBytes + 1 = 11 bytes, got ${answer.body.size}"
        }
    }

    // A failed request logs the class, the method and the host only: never the path or query,
    // the userinfo, the request headers or the request body.
    val lines = mutableListOf<String>()
    val logging = CleartextTestHost(FileCredentialStore(credentials), log = { lines.add(it) })
    val closedPort = ServerSocket(0).use { it.localPort }
    val failure = logging.http(
        "POST",
        "http://admin:hunter2@127.0.0.1:$closedPort/secret/path?token=abc",
        "Authorization: Bearer topsecret\nContent-Type: text/plain",
        "bodysecret".toByteArray(StandardCharsets.UTF_8),
        0,
    )
    check(failure == null) { "a connection to a closed port must fail" }
    check(lines.size == 1) { "expected one failure line, got $lines" }
    val line = lines.single()
    check(line.contains("127.0.0.1")) { "the failure line must name the host: $line" }
    for (leak in listOf("admin", "hunter2", "secret", "token", "Bearer", "/secret", "bodysecret")) {
        check(!line.contains(leak)) { "the failure line leaks `$leak`: $line" }
    }

    println("ok")
}

/** One parsed wire answer: the status, the header lines and the body. */
private class Answer(val status: Int, val headers: String, val body: ByteArray)

/** Splits [SaveRelayResponse.toWire] back into its status, headers and body. */
private fun parse(wire: ByteArray): Answer {
    val buffer = ByteBuffer.wrap(wire).order(ByteOrder.BIG_ENDIAN)
    val status = buffer.int
    val headerLength = buffer.int
    val headerBytes = ByteArray(headerLength)
    buffer.get(headerBytes)
    val bodyBytes = ByteArray(buffer.remaining())
    buffer.get(bodyBytes)
    return Answer(status, String(headerBytes, StandardCharsets.UTF_8), bodyBytes)
}

/** Runs [response] from a loopback ServerSocket on a thread while [body] talks to it. */
private fun withServer(response: ByteArray, body: (port: Int) -> Unit) {
    val server = ServerSocket()
    server.bind(InetSocketAddress("127.0.0.1", 0))
    val worker = thread {
        try {
            server.accept().use { socket ->
                readRequestHead(socket)
                socket.getOutputStream().write(response)
                socket.getOutputStream().flush()
            }
        } catch (ignored: Throwable) {
        }
    }
    try {
        body(server.localPort)
    } finally {
        server.close()
        worker.join(5_000)
    }
}

/** Reads one request head (up to and including the empty line), leaving any body unread. */
private fun readRequestHead(socket: Socket) {
    val input = socket.getInputStream()
    val head = ByteArrayOutputStream()
    var matched = 0
    while (matched < 4) {
        val b = input.read()
        if (b < 0) return
        head.write(b)
        matched = when {
            b == '\r'.code && (matched == 0 || matched == 2) -> matched + 1
            b == '\n'.code && (matched == 1 || matched == 3) -> matched + 1
            else -> 0
        }
    }
}
