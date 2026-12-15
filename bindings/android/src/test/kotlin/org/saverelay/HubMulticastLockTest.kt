// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see
// NOTICE): runtime/src/platform_android_wrapper.cpp (lines 1190-1231).
package org.saverelay

/** Fake [RawMulticastLock] recording call order and simulating missing permission or release failures. */
private class FakeRawMulticastLock(
    private val events: MutableList<String>,
    private val throwOnAcquire: Throwable? = null,
    private val throwOnRelease: Throwable? = null,
) : RawMulticastLock {
    var refCounted: Boolean? = null
        private set

    override var isHeld: Boolean = false
        private set

    /** Records `setReferenceCounted` in [events]. */
    override fun setReferenceCounted(refCounted: Boolean) {
        this.refCounted = refCounted
        events.add("setReferenceCounted($refCounted)")
    }

    /** Records `acquire` in [events] and marks the fake lock held unless [throwOnAcquire] is set. */
    override fun acquire() {
        events.add("acquire")
        throwOnAcquire?.let { throw it }
        isHeld = true
    }

    /** Records `release` in [events] and clears [isHeld], optionally throwing [throwOnRelease]. */
    override fun release() {
        events.add("release")
        isHeld = false
        throwOnRelease?.let { throw it }
    }
}

/** Verifies the lock is configured non-reference-counted, acquired before discovery, and released after. */
private fun testAcquireBeforeDiscoverAndReleaseAfter() {
    val events = ArrayList<String>()
    val raw = FakeRawMulticastLock(events)
    val provider = multicastLockProvider { raw }

    val envelope =
        discoverWithMulticastLock(provider) {
            check(raw.isHeld) { "multicast lock must be held while discovery runs" }
            check(raw.refCounted == false) { "multicast lock must be non-reference-counted" }
            events.add("discover")
            """{"ok":true,"command":"hub-find","data":{"hubs":[]}}"""
        }

    check(envelope.contains("\"hub-find\"")) { "unexpected discovery envelope: $envelope" }
    check(!raw.isHeld) { "multicast lock must be released after discovery returns" }
    val expected = listOf("setReferenceCounted(false)", "acquire", "discover", "release")
    check(events == expected) { "expected $expected, got $events" }
}

/** Verifies the lock is released in `finally` even when discovery throws an exception. */
private fun testReleaseInFinallyWhenDiscoverThrows() {
    val events = ArrayList<String>()
    val raw = FakeRawMulticastLock(events)
    val provider = multicastLockProvider { raw }

    var caught: IllegalStateException? = null
    try {
        discoverWithMulticastLock(provider) {
            events.add("discover-throw")
            throw IllegalStateException("simulated native discovery failure")
        }
    } catch (e: IllegalStateException) {
        caught = e
    }

    check(caught?.message == "simulated native discovery failure") {
        "expected discovery failure to propagate, got $caught"
    }
    check(!raw.isHeld) { "multicast lock must be released even when discovery throws" }
    val expected = listOf("setReferenceCounted(false)", "acquire", "discover-throw", "release")
    check(events == expected) { "expected $expected, got $events" }
}

/** Verifies missing permission (`SecurityException`) or absent Wi-Fi carries on without throwing or releasing. */
private fun testMissingPermissionOrMissingWifiCarriesOn() {
    val deniedEvents = ArrayList<String>()
    val deniedRaw =
        FakeRawMulticastLock(
            deniedEvents,
            throwOnAcquire = SecurityException("CHANGE_WIFI_MULTICAST_STATE not granted"),
        )
    val deniedProvider = multicastLockProvider { deniedRaw }

    val deniedAnswer =
        discoverWithMulticastLock(deniedProvider) {
            deniedEvents.add("discover-without-lock")
            "ok-without-permission"
        }
    check(deniedAnswer == "ok-without-permission") { "expected discovery to proceed, got $deniedAnswer" }
    check(!deniedRaw.isHeld) { "unacquired lock must not report held" }
    check(deniedEvents == listOf("setReferenceCounted(false)", "acquire", "discover-without-lock")) {
        "unexpected events on permission denial: $deniedEvents"
    }

    val noWifiEvents = ArrayList<String>()
    val noWifiProvider = multicastLockProvider { null }
    val noWifiAnswer =
        discoverWithMulticastLock(noWifiProvider) {
            noWifiEvents.add("discover-no-wifi")
            "ok-no-wifi"
        }
    check(noWifiAnswer == "ok-no-wifi") { "expected discovery without Wi-Fi, got $noWifiAnswer" }
    check(noWifiEvents == listOf("discover-no-wifi")) { "unexpected events: $noWifiEvents" }
}

/** Verifies a throwing `release()` does not mask a successful discovery result or an original failure. */
private fun testReleaseFailureDoesNotMaskDiscoveryOutcome() {
    val events = ArrayList<String>()
    val raw = FakeRawMulticastLock(events, throwOnRelease = RuntimeException("wifi service died"))
    val provider = multicastLockProvider { raw }

    val answer =
        discoverWithMulticastLock(provider) {
            events.add("discover")
            "discovery-envelope"
        }
    check(answer == "discovery-envelope") { "release failure masked answer: $answer" }
    check(SaveRelay.HUB_VERSION == 1) { "SaveRelay.HUB_VERSION must equal 1" }
}

/** Verifies [pullWithMulticastLock] acquires the lock only when `address` is null or blank (#534, #535). */
private fun testPullAcquiresLockOnlyWhenAddressIsNullOrBlank() {
    val autoEvents = ArrayList<String>()
    val autoRaw = FakeRawMulticastLock(autoEvents)
    val autoProvider = multicastLockProvider { autoRaw }

    val autoAnswer =
        pullWithMulticastLock(null, autoProvider) {
            check(autoRaw.isHeld) { "multicast lock must be held when hubPull address is null" }
            autoEvents.add("pull-auto")
            "pulled-auto"
        }
    check(autoAnswer == "pulled-auto") { "unexpected auto pull answer: $autoAnswer" }
    check(!autoRaw.isHeld) { "multicast lock must be released after auto hubPull" }
    check(autoEvents == listOf("setReferenceCounted(false)", "acquire", "pull-auto", "release")) {
        "unexpected auto pull events: $autoEvents"
    }

    val blankEvents = ArrayList<String>()
    val blankRaw = FakeRawMulticastLock(blankEvents)
    val blankAnswer =
        pullWithMulticastLock("  ", multicastLockProvider { blankRaw }) {
            check(blankRaw.isHeld) { "multicast lock must be held when hubPull address is blank" }
            blankEvents.add("pull-blank")
            "pulled-blank"
        }
    check(blankAnswer == "pulled-blank")
    check(!blankRaw.isHeld)

    val directEvents = ArrayList<String>()
    val directRaw = FakeRawMulticastLock(directEvents)
    val directAnswer =
        pullWithMulticastLock("192.168.1.10:4123", multicastLockProvider { directRaw }) {
            check(!directRaw.isHeld) { "explicit address must not acquire multicast lock" }
            directEvents.add("pull-direct")
            "pulled-direct"
        }
    check(directAnswer == "pulled-direct") { "unexpected direct pull answer: $directAnswer" }
    check(directEvents == listOf("pull-direct")) { "explicit address touched multicast lock: $directEvents" }
}

/** Pure-JVM entry point verifying [MulticastLockProvider], [discoverWithMulticastLock], and [pullWithMulticastLock] (#535). */
fun main() {
    testAcquireBeforeDiscoverAndReleaseAfter()
    testReleaseInFinallyWhenDiscoverThrows()
    testMissingPermissionOrMissingWifiCarriesOn()
    testReleaseFailureDoesNotMaskDiscoveryOutcome()
    testPullAcquiresLockOnlyWhenAddressIsNullOrBlank()
    println("HubMulticastLockTest: ok")
}
