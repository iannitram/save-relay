package org.saverelay

/**
 * Selects and loads the native library that backs [SaveRelay].
 *
 * By default [SaveRelay] loads `"save_relay"` (`libsave_relay.so`). An app that links
 * save-relay's C interface and `save_relay_jni.c` into its own native library calls
 * [SaveRelay.useLibrary] once before the first [SaveRelay] is created or
 * [SaveRelay.interfaceVersion] is called.
 */
object SaveRelayLibrary {
    const val DEFAULT_NAME = "save_relay"

    private val lock = Any()
    private var name: String = DEFAULT_NAME
    private var loaded: Boolean = false

    internal var loader: (String) -> Unit = { System.loadLibrary(it) }

    @JvmStatic
    fun useLibrary(name: String) {
        if (name.isBlank()) {
            throw IllegalArgumentException("SaveRelay library name must not be blank")
        }
        synchronized(lock) {
            if (loaded) {
                throw IllegalStateException("SaveRelay native library is already loaded")
            }
            this.name = name
        }
    }

    @JvmStatic
    fun ensureLoaded() {
        synchronized(lock) {
            if (loaded) return
            loader(name)
            loaded = true
        }
    }

    internal fun resetForTest() {
        synchronized(lock) {
            loaded = false
            name = DEFAULT_NAME
        }
    }
}
