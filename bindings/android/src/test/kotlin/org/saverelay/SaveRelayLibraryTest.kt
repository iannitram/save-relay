package org.saverelay

fun main() {
    val loaded = mutableListOf<String>()
    SaveRelayLibrary.loader = { loaded.add(it) }

    // Initialising the object (and reading DEFAULT_NAME / resetting) must not load anything.
    check(SaveRelayLibrary.DEFAULT_NAME == "save_relay") { "unexpected DEFAULT_NAME" }
    SaveRelayLibrary.resetForTest()
    check(loaded.isEmpty()) { "object init loaded: $loaded" }

    // Custom library name: loads once, second ensureLoaded() is a no-op.
    SaveRelayLibrary.useLibrary("x")
    SaveRelayLibrary.ensureLoaded()
    check(loaded == listOf("x")) { "expected [x], got $loaded" }
    SaveRelayLibrary.ensureLoaded()
    check(loaded == listOf("x")) { "expected single load, got $loaded" }

    // Calling useLibrary after the first load throws IllegalStateException.
    val lateError = try {
        SaveRelayLibrary.useLibrary("y")
        null
    } catch (e: IllegalStateException) {
        e
    }
    check(lateError != null) { "expected IllegalStateException after load" }

    // Empty or blank name throws IllegalArgumentException.
    SaveRelayLibrary.resetForTest()
    for (bad in listOf("", "   ")) {
        val argError = try {
            SaveRelayLibrary.useLibrary(bad)
            null
        } catch (e: IllegalArgumentException) {
            e
        }
        check(argError != null) { "expected IllegalArgumentException for '$bad'" }
    }

    // Without useLibrary, ensureLoaded loads the default name "save_relay".
    loaded.clear()
    SaveRelayLibrary.resetForTest()
    SaveRelayLibrary.ensureLoaded()
    check(loaded == listOf("save_relay")) { "expected [save_relay], got $loaded" }

    println("ok")
}
