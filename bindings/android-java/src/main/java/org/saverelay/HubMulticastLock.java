/*
 * SPDX-License-Identifier: MIT
 *
 * The Java twin of save-relay's Kotlin wrapper (HubMulticastLock in SaveRelay.kt), for apps built
 * without Kotlin. New in save-relay: ACNH-Universal's Java copy of the wrapper has no hub calls.
 */
package org.saverelay;

/**
 * Releasable handle for a Wi-Fi multicast lock held across one {@link SaveRelay#hubDiscover} call
 * (#535).
 */
public interface HubMulticastLock {
    /** Releases the held multicast lock once mDNS browsing finishes. */
    void release();
}
