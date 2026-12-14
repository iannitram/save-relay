// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see
// NOTICE): runtime/src/platform_android_wrapper.cpp (lines 1190-1231) and
// runtime/src/hub_android.cpp (lines 1-68).
package org.saverelay

import android.content.Context
import android.net.wifi.WifiManager

/** Diagnostic tag passed to `WifiManager.createMulticastLock` while browsing for hubs (#535). */
internal const val HUB_MULTICAST_LOCK_TAG = "save-relay-hub"

/**
 * Android `WifiManager.MulticastLock` adapter implementing [MulticastLockProvider] (#535).
 *
 * Uses `applicationContext` (falling back to the supplied [Context]), configures a
 * non-reference-counted `MulticastLock`, and tolerates missing Wi-Fi hardware or a denied
 * `android.permission.CHANGE_WIFI_MULTICAST_STATE` permission by returning `null` so mDNS discovery
 * still runs rather than crashing.
 */
internal class AndroidMulticastLockProvider(
    context: Context,
) : MulticastLockProvider {
    private val appContext: Context = context.applicationContext ?: context
    private val delegate: MulticastLockProvider =
        multicastLockProvider {
            val wifi = appContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
                ?: return@multicastLockProvider null
            val lock = wifi.createMulticastLock(HUB_MULTICAST_LOCK_TAG)
                ?: return@multicastLockProvider null
            AndroidRawMulticastLock(lock)
        }

    /** Acquires the Android Wi-Fi multicast lock for one mDNS discovery window, or `null`. */
    override fun acquire(): HubMulticastLock? = delegate.acquire()
}

/** Thin wrapper adapting `WifiManager.MulticastLock` to [RawMulticastLock]. */
private class AndroidRawMulticastLock(
    private val lock: WifiManager.MulticastLock,
) : RawMulticastLock {
    /** Delegates reference-counting configuration to `WifiManager.MulticastLock`. */
    override fun setReferenceCounted(refCounted: Boolean) {
        lock.setReferenceCounted(refCounted)
    }

    /** Acquires multicast packet delivery from Android's Wi-Fi stack. */
    override fun acquire() {
        lock.acquire()
    }

    /** Reports whether the underlying `WifiManager.MulticastLock` is currently held. */
    override val isHeld: Boolean
        get() = lock.isHeld

    /** Releases the underlying `WifiManager.MulticastLock`. */
    override fun release() {
        lock.release()
    }
}

/**
 * Discovers home-network hubs over mDNS serving [appId] for Android, waiting up to [timeoutMs]
 * milliseconds (`"hub-find"` envelope) while holding a non-reference-counted
 * `WifiManager.MulticastLock` and releasing it in `finally` (#535).
 *
 * Requires `<uses-permission android:name="android.permission.CHANGE_WIFI_MULTICAST_STATE" />`
 * (bundled in the save-relay AAR's `AndroidManifest.xml`); if the permission or Wi-Fi service is
 * unavailable, discovery still proceeds without throwing. Call off the main thread.
 */
fun SaveRelay.hubDiscover(
    context: Context,
    appId: String,
    timeoutMs: Int,
): String = hubDiscover(appId, timeoutMs, AndroidMulticastLockProvider(context))

/**
 * Pulls the published game-files build for [appId] from a paired home-network hub into [destDir],
 * staging resumably under [stateDir] (`"hub-pull"` envelope) (#534, #535).
 *
 * When [address] is `null` or blank, holds a non-reference-counted `WifiManager.MulticastLock` so
 * live `hub::find_paired` mDNS discovery receives multicast replies on Android before falling back
 * to `hub.json`, and releases it in `finally`. When [address] is an explicit `"<ip>:<port>"`, no
 * multicast lock is acquired. Call off the main thread; poll [SaveRelay.hubProgress] and cancel
 * with [SaveRelay.hubCancel].
 */
fun SaveRelay.hubPull(
    context: Context,
    appId: String,
    address: String?,
    destDir: String,
    stateDir: String,
): String = hubPull(appId, address, destDir, stateDir, AndroidMulticastLockProvider(context))
