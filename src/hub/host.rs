// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): crates/core/src/hub/host.rs lines
// 27-75 (`RequestRecord`, its `Display`, `HostStatus`) and the display test at lines 395-435. See
// NOTICE. Changes here: the record's error text is this crate's `Error` as `code: message`, and
// `HostStatus` sits beside the records with no screens to draw it.
//! What a running hub reports: one record per finished request, its one-line display for the
//! hub's log, and what the hub shows its owner.

use super::session::WaitingDevice;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Called with each finished request, for the hub's log.
pub type RequestHook = Arc<dyn Fn(&RequestRecord) + Send + Sync>;

/// One finished request, as the hub writes it to its log.
///
/// The fields never carry a key, and the device is only a paired name (or `"unpaired"`), so a
/// record can hold no pairing digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRecord {
    /// The peer's address, when the listener knew it.
    pub addr: Option<SocketAddr>,
    /// The paired device's name, or `"unpaired"`; `None` when no routing header was read.
    pub device: Option<String>,
    /// The routed operation's stable name (`"pair"` or `"files"`); `None` without a header.
    pub op: Option<&'static str>,
    /// Bytes the hub wrote back for this request.
    pub bytes_sent: u64,
    /// How long the request took.
    pub elapsed: Duration,
    /// The request's outcome; a failure carries the error's `code: message`.
    pub result: std::result::Result<(), String>,
}

impl std::fmt::Display for RequestRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let addr = self
            .addr
            .map(|addr| addr.to_string())
            .unwrap_or_else(|| "unknown".into());
        let device = self.device.as_deref().unwrap_or("unknown");
        let op = self.op.unwrap_or("?");
        let bytes = self.bytes_sent;
        match &self.result {
            Ok(()) => write!(
                f,
                "hub: {addr} {device} {op} sent {bytes} bytes in {} s: ok",
                self.elapsed.as_secs()
            ),
            Err(text) => write!(
                f,
                "hub: {addr} {device} {op} sent {bytes} bytes in {} s: failed ({text})",
                self.elapsed.as_secs()
            ),
        }
    }
}

/// What a hub shows its owner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostStatus {
    /// Pairing is armed: a new device can ask to pair.
    pub pairing: bool,
    /// The device waiting for the owner's Codes match or Not mine, with its six digits.
    pub waiting: Option<WaitingDevice>,
    /// Requests answered successfully so far.
    pub served: u32,
    /// The code of the last failed request, if any.
    pub last_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_record_is_one_line_with_its_result() {
        let addr: SocketAddr = "100.87.92.92:51234".parse().unwrap();
        let ok = RequestRecord {
            addr: Some(addr),
            device: Some("amd-handheld".into()),
            op: Some("prepared"),
            bytes_sent: 10431 * 1024 * 1024,
            elapsed: Duration::from_secs(554),
            result: Ok(()),
        };
        assert_eq!(
            ok.to_string(),
            "hub: 100.87.92.92:51234 amd-handheld prepared sent 10937696256 bytes in 554 s: ok"
        );
        let failed = RequestRecord {
            addr: Some(addr),
            device: Some("amd-handheld".into()),
            op: Some("prepared"),
            bytes_sent: 741 * 1024 * 1024,
            elapsed: Duration::from_secs(907),
            result: Err("io-timeout: read timed out".into()),
        };
        assert_eq!(
            failed.to_string(),
            "hub: 100.87.92.92:51234 amd-handheld prepared sent 776994816 bytes in 907 s: \
             failed (io-timeout: read timed out)"
        );
        let unknown = RequestRecord {
            addr: None,
            device: None,
            op: None,
            bytes_sent: 0,
            elapsed: Duration::ZERO,
            result: Ok(()),
        };
        assert_eq!(
            unknown.to_string(),
            "hub: unknown unknown ? sent 0 bytes in 0 s: ok"
        );
    }
}
