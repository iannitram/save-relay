/*
 * SPDX-License-Identifier: MIT
 *
 * The Java twin of save-relay's Kotlin wrapper (MulticastLockProvider in SaveRelay.kt), for apps
 * built without Kotlin. New in save-relay: ACNH-Universal's Java copy of the wrapper has no hub
 * calls.
 */
package org.saverelay;

/**
 * Supplies a {@link HubMulticastLock} around {@link SaveRelay#hubDiscover} (#535). The Java
 * artifact has no ready Android provider: {@code docs/android.md} shows one over
 * {@code WifiManager.MulticastLock}.
 */
public interface MulticastLockProvider {
    /** A provider that holds no lock, for an app that manages multicast itself. */
    MulticastLockProvider NOOP = new MulticastLockProvider() {
        @Override
        public HubMulticastLock acquire() {
            return null;
        }
    };

    /** Acquires a multicast lock for mDNS discovery, or returns {@code null}. */
    HubMulticastLock acquire();
}
