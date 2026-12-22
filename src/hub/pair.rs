// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8: crates/core/src/hub/pair.rs (the exchange,
// ACNH #822; it replaced totk-universal's SPAKE2 pairing). See NOTICE. Changes here: the magic
// and every label come from a per-app `PairWire` (an app passes its own, so ACNH-Universal keeps
// its values and its devices still pair); a failure is a typed `Error::Pairing(PairFailure)`; peers go to the app's hub
// folder and keys to the host's credential store (`hub::peers`); random bytes come from
// `getrandom`; secrets are wiped once used (K8).
//! Pairing by numeric comparison: both screens show the same six digits and the person presses
//! Accept on each when they match. Nothing is typed.
//!
//! The magic and labels are the app's (`PairWire`): the source this was ported from fixed its
//! own app's values in the code; here each app passes its own, so an app that already shipped
//! pairing keeps pairing with its devices, and a new one takes `PairWire::for_app`.
//!
//! The exchange, version 2, on one connection (the hub answers first):
//!
//! 1. hub -> device: the magic and version, a status byte, and when the status is open the
//!    commitment `SHA-256(label/commit || hub_key || hub_nonce)`.
//! 2. device -> hub: the magic and version, `device_key`, `device_nonce`.
//! 3. hub -> device: `hub_key`, `hub_nonce` (the opening; the device checks the commitment).
//! 4. Both derive the six digits from a hash of the whole transcript, and the session keys from
//!    the X25519 secret and the transcript (HKDF-SHA256).
//! 5. device -> hub: Accept (a MAC under the session key) or Reject.
//! 6. hub -> device: after its own owner's Accept and the device's, a MAC'd answer; otherwise a
//!    refusal. The hub records the device only then, and the device records the hub only after
//!    checking that answer.
//!
//! A person can still leave before step 5: Reject, Back or an expired wait before the device's
//! Accept sends the all-zero refusal, and the hub records nothing. After its Accept the device
//! sends nothing more, and once the hub has read that Accept it reads nothing more either: it
//! waits only for its owner and the two-minute deadline, then records and answers. A read there
//! would wait for a byte a successful exchange never sends, and on a stream that cannot time
//! out (`Stream::set_read_timeout` left as its default) it would never return.
//!
//! So this order has one limit: if the owner accepts on the hub and the
//! device's Back or the device's own expiry comes after its Accept, the hub may record a
//! device that did not record the hub. That record is harmless: the device holds no key
//! for the hub, so it cannot open a channel without pairing again, and `remove_peer`
//! removes it today; `hub forget` is planned in #516. Sending the device's Accept
//! last would close this, at the cost of a wire change; it is not this version.
//!
//! The hub commits to its key before it sees the device's, so a man in the middle cannot try
//! keys until the two screens' digits agree: one guess in a million per attempt, and every
//! attempt needs a person's Accept on both screens.

use super::peers::{remember_peer, HubPeers, Peer};
use super::session::{Clock, PairingSession, Refused, SystemClock, PAIR_WAIT};
use super::stream::{Deadline, Stream};
use crate::error::{Error, PairFailure, Result};
use curve25519_dalek::montgomery::MontgomeryPoint;
use hmac::digest::CtOutput;
use sha2_hub::{Digest, Sha256};
use std::io;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

/// The exchange this build speaks. A peer on another one gets `PairFailure::Update`.
pub const PAIR_VERSION: u8 = 2;

/// What makes one app's pairing its own: the 7-byte magic that opens each side's first message,
/// and the label every hash, key and MAC of the exchange is bound to (it is also the default
/// context, `PairWire::context`). Two apps with different values cannot pair by mistake; an app
/// that keeps its values keeps the devices already paired with it. An app that already shipped
/// pairing passes its own values (`PairWire::new`), so its hubs and devices keep pairing; a new
/// one takes `PairWire::for_app`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairWire {
    magic: [u8; 7],
    label: String,
}

/// The magic of `PairWire::for_app`.
pub const SAVE_RELAY_MAGIC: [u8; 7] = *b"SRLYPAR";

impl PairWire {
    /// An app's own magic and label.
    pub fn new(magic: [u8; 7], label: impl Into<String>) -> PairWire {
        PairWire {
            magic,
            label: label.into(),
        }
    }

    /// save-relay's values for the app `app_id`: `SAVE_RELAY_MAGIC` and the label
    /// `save-relay/<app-id>/hub/pair/v2`, so two apps never derive the same digits or keys.
    pub fn for_app(app_id: &str) -> PairWire {
        PairWire::new(SAVE_RELAY_MAGIC, format!("save-relay/{app_id}/hub/pair/v2"))
    }

    /// The magic that opens each side's first message.
    pub fn magic(&self) -> &[u8; 7] {
        &self.magic
    }

    /// The label every hash, key and MAC is named under.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The context `pair_device_in` and `pair_hub_in` bind their transcript to: the label.
    pub fn context(&self) -> &[u8] {
        self.label.as_bytes()
    }

    /// `label/suffix`, the name of one hash or key of the exchange.
    fn named(&self, suffix: &str) -> Vec<u8> {
        format!("{}/{suffix}", self.label).into_bytes()
    }
}

const OPEN: u8 = 0;
const BUSY_STATUS: u8 = 1;
const CLOSED_STATUS: u8 = 2;
const ACCEPT: u8 = 1;
const ANSWER_LEN: usize = 33;
/// How often a waiting attempt looks at the other side and the owner's answer.
const POLL: Duration = Duration::from_millis(50);

fn fail(failure: PairFailure) -> Error {
    Error::Pairing(failure)
}

/// Which `PairFailure` an error from a pairing call is; `None` for any other error (the network
/// or the files, whose message says which).
pub fn pair_failure(error: &Error) -> Option<PairFailure> {
    match error {
        Error::Pairing(failure) => Some(*failure),
        _ => None,
    }
}

fn random32() -> Result<Zeroizing<[u8; 32]>> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut bytes[..])
        .map_err(|_| Error::Hub("could not start pairing: no random bytes".into()))?;
    Ok(bytes)
}

fn commitment(wire: &PairWire, key: &[u8; 32], nonce: &[u8; 32]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(wire.named("commit"));
    hash.update(key);
    hash.update(nonce);
    hash.finalize().into()
}

/// What both sides derive from one exchange. The keys are wiped when it is dropped.
struct Derived {
    wire: PairWire,
    digits: String,
    peer_key: [u8; 32],
    confirm_key: [u8; 32],
    transcript: [u8; 32],
}

impl Drop for Derived {
    fn drop(&mut self) {
        self.peer_key.zeroize();
        self.confirm_key.zeroize();
    }
}

/// HMAC-SHA256 for the hub's fixed 32-byte keys (RFC 2104). Keep the pads, inner digest
/// and output in wiping buffers, and enable SHA-256's zeroize feature for its keyed state.
/// The locked HMAC implementation's zeroize feature alone does not wipe its temporary pads
/// or inner digest; HKDF likewise leaves its PRK and expand blocks in ordinary arrays (K8).
pub(crate) fn hmac32(key: &[u8; 32], parts: &[&[u8]]) -> Zeroizing<[u8; 32]> {
    let mut pad = Zeroizing::new([0u8; 64]);
    pad[..32].copy_from_slice(key);
    for byte in pad.iter_mut() {
        *byte ^= 0x36;
    }
    let mut inner = Sha256::new();
    inner.update(&pad[..]);
    for part in parts {
        inner.update(part);
    }
    let mut inner_hash = Zeroizing::new([0u8; 32]);
    inner.finalize_into((&mut *inner_hash).into());
    for byte in pad.iter_mut() {
        *byte ^= 0x36 ^ 0x5c;
    }
    let mut outer = Sha256::new();
    outer.update(&pad[..]);
    outer.update(&inner_hash[..]);
    let mut output = Zeroizing::new([0u8; 32]);
    outer.finalize_into((&mut *output).into());
    output
}

/// Constant-time equality for 32-byte MACs; both temporary `CtOutput` copies wipe on drop (K8).
pub(crate) fn ct_eq32(expected: &[u8; 32], received: &[u8; 32]) -> bool {
    CtOutput::<Sha256>::new((*expected).into()) == CtOutput::<Sha256>::new((*received).into())
}

fn derive_pairing(
    wire: &PairWire,
    context: &[u8],
    commit: &[u8; 32],
    device: (&[u8; 32], &[u8; 32]),
    hub: (&[u8; 32], &[u8; 32]),
    shared: &MontgomeryPoint,
) -> Result<Derived> {
    // A low-order public key gives an all-zero secret: never a key anyone should trust.
    if shared.to_bytes() == [0; 32] {
        return Err(fail(PairFailure::Mismatch));
    }
    let mut hash = Sha256::new();
    hash.update(wire.named("transcript"));
    hash.update((context.len() as u32).to_be_bytes());
    hash.update(context);
    hash.update(commit);
    hash.update(device.0);
    hash.update(device.1);
    hash.update(hub.0);
    hash.update(hub.1);
    let transcript: [u8; 32] = hash.finalize().into();
    let mut digits = Sha256::new();
    digits.update(wire.named("digits"));
    digits.update(transcript);
    let digits = digits.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&digits[..8]);
    let value = u64::from_be_bytes(first);
    // RFC 5869: Extract, then one Expand block per 32-byte key (info || counter = 1).
    // All intermediate keys, including the inner HMAC digests, are wiped on every exit.
    let prk = hmac32(&transcript, &[shared.as_bytes()]);
    let mut derived = Derived {
        wire: wire.clone(),
        digits: format!("{:06}", value % 1_000_000),
        peer_key: [0; 32],
        confirm_key: [0; 32],
        transcript,
    };
    derived
        .peer_key
        .copy_from_slice(&hmac32(&prk, &[&wire.named("peer-key"), &[1]])[..]);
    derived
        .confirm_key
        .copy_from_slice(&hmac32(&prk, &[&wire.named("confirm-key"), &[1]])[..]);
    Ok(derived)
}

impl Derived {
    fn mac(&self, label: &[u8]) -> Zeroizing<[u8; 32]> {
        hmac32(
            &self.confirm_key,
            &[&self.wire.named(""), label, &self.transcript],
        )
    }

    fn accept(&self, label: &[u8]) -> [u8; ANSWER_LEN] {
        let mut answer = [0; ANSWER_LEN];
        answer[0] = ACCEPT;
        answer[1..].copy_from_slice(&self.mac(label)[..]);
        answer
    }

    fn accepted(&self, label: &[u8], answer: &[u8; ANSWER_LEN]) -> bool {
        let received: [u8; 32] = answer[1..].try_into().expect("answer has a 32-byte MAC");
        answer[0] == ACCEPT && ct_eq32(&self.mac(label), &received)
    }
}

fn read_version(t: &mut dyn Stream, wire: &PairWire) -> Result<()> {
    let mut version = [0; 8];
    t.read_exact(&mut version).map_err(|_| closed_early())?;
    check_version(&version, wire)
}

fn closed_early() -> Error {
    Error::Hub("the other device closed the connection before pairing".into())
}

fn check_version(version: &[u8; 8], wire: &PairWire) -> Result<()> {
    if version[..7] != wire.magic || version[7] != PAIR_VERSION {
        return Err(fail(PairFailure::Update));
    }
    Ok(())
}

fn write_version(t: &mut dyn Stream, wire: &PairWire) -> Result<()> {
    t.write_all(&wire.magic)?;
    t.write_all(&[PAIR_VERSION])?;
    Ok(())
}

/// Send a refusal (an all-zero answer), best effort: the other side may be gone already.
fn refuse(t: &mut dyn Stream) {
    let _ = t.write_all(&[0; ANSWER_LEN]).and_then(|()| t.flush());
}

/// Read `buf` whole while `stop` may end the wait: `stop` is asked between short reads and its
/// error ends the read. Bytes already read are kept across the short reads. False when the other
/// side closed first.
fn read_waiting(
    t: &mut dyn Stream,
    buf: &mut [u8],
    stop: &mut dyn FnMut() -> Option<Error>,
) -> Result<bool> {
    t.set_read_timeout(Some(POLL))?;
    let mut filled = 0;
    while filled < buf.len() {
        if let Some(error) = stop() {
            return Err(error);
        }
        match t.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(read) => filled += read,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

/// Record `device` in `peers`, its `key` in the credential store; the record.
fn remember(peers: &HubPeers<'_>, device: &str, key: &[u8; 32]) -> Result<Peer> {
    remember_peer(peers.hub_dir, peers.store, peers.app, device, key)?;
    Ok(Peer::new(device, key))
}

/// The device's side of one attempt, after the keys moved: show `digits`, then `finish` with the
/// person's answer.
pub struct DeviceAttempt<C: Clock = SystemClock> {
    derived: Derived,
    shown: Instant,
    clock: C,
}

impl<C: Clock> std::fmt::Debug for DeviceAttempt<C> {
    /// Names nothing of the exchange: no key, digits or transcript.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceAttempt")
            .field("wire", &self.derived.wire.label)
            .finish_non_exhaustive()
    }
}

impl DeviceAttempt<SystemClock> {
    /// Run the key exchange as the device over `t` (already routed to the hub's pairing), bound
    /// to `wire.context()`.
    pub fn begin(t: &mut dyn Stream, wire: &PairWire) -> Result<DeviceAttempt<SystemClock>> {
        DeviceAttempt::begin_with(t, wire, wire.context(), SystemClock)
    }
}

impl<C: Clock> DeviceAttempt<C> {
    /// `begin`, bound to `context` and timed by `clock`.
    pub fn begin_with(
        t: &mut dyn Stream,
        wire: &PairWire,
        context: &[u8],
        clock: C,
    ) -> Result<DeviceAttempt<C>> {
        read_version(t, wire)?;
        let mut status = [0; 1];
        t.read_exact(&mut status)?;
        match status[0] {
            OPEN => {}
            BUSY_STATUS => return Err(fail(PairFailure::Busy)),
            CLOSED_STATUS => return Err(fail(PairFailure::Closed)),
            _ => return Err(fail(PairFailure::Update)),
        }
        let mut commit = [0; 32];
        t.read_exact(&mut commit)?;
        let secret = random32()?;
        let key = MontgomeryPoint::mul_base_clamped(*secret).to_bytes();
        let nonce = random32()?;
        write_version(t, wire)?;
        t.write_all(&key)?;
        t.write_all(&nonce[..])?;
        t.flush()?;
        let mut opening = [0; 64];
        t.read_exact(&mut opening)?;
        let mut hub_key = [0u8; 32];
        let mut hub_nonce = [0u8; 32];
        hub_key.copy_from_slice(&opening[..32]);
        hub_nonce.copy_from_slice(&opening[32..]);
        let shared = Zeroizing::new(MontgomeryPoint(hub_key).mul_clamped(*secret));
        // The hub chose its key before it saw ours; another opening is a man in the middle.
        let derived = if commitment(wire, &hub_key, &hub_nonce) == commit {
            derive_pairing(
                wire,
                context,
                &commit,
                (&key, &nonce),
                (&hub_key, &hub_nonce),
                &shared,
            )
        } else {
            Err(fail(PairFailure::Mismatch))
        };
        let derived = match derived {
            Ok(derived) => derived,
            Err(error) => {
                // Tell the hub at once, so it stops showing digits nobody will confirm.
                refuse(t);
                return Err(error);
            }
        };
        let shown = clock.now();
        Ok(DeviceAttempt {
            derived,
            shown,
            clock,
        })
    }

    /// The six digits to show ("Check that the hub shows ...").
    pub fn digits(&self) -> &str {
        &self.derived.digits
    }

    /// Send the person's answer and, on Accept, wait for the hub's. The hub is recorded as
    /// `hub_name` in `peers` only after its MAC'd answer checks out. `cancel` ends the wait
    /// (Back) with nothing recorded; before the Accept it sends the refusal, after it nothing
    /// (the hub reads nothing more, so it may still record this device; see the module doc).
    pub fn finish(
        self,
        t: &mut dyn Stream,
        accept: bool,
        hub_name: &str,
        peers: &HubPeers<'_>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Peer> {
        let deadline = self.shown + PAIR_WAIT;
        if !accept || cancel() {
            refuse(t);
            return Err(fail(PairFailure::Cancelled));
        }
        if self.clock.now() >= deadline {
            refuse(t);
            return Err(fail(PairFailure::TimedOut));
        }
        // The hub may have refused already and closed; its answer still says so.
        let _ = t
            .write_all(&self.derived.accept(b"device-accept"))
            .and_then(|()| t.flush());
        let mut answer = [0; ANSWER_LEN];
        let clock = &self.clock;
        let complete = read_waiting(t, &mut answer, &mut || {
            if cancel() {
                Some(fail(PairFailure::Cancelled))
            } else if clock.now() >= deadline {
                Some(fail(PairFailure::TimedOut))
            } else {
                None
            }
        })?;
        if !complete || !self.derived.accepted(b"hub-accept", &answer) {
            return Err(fail(PairFailure::Mismatch));
        }
        remember(peers, hub_name, &self.derived.peer_key)
    }
}

/// Pair as the device over `t`: `confirm` is shown the digits and returns the person's answer
/// (Codes match or not). The hub is recorded as `hub_name` in `peers`.
pub fn pair_device_in(
    t: &mut dyn Stream,
    wire: &PairWire,
    hub_name: &str,
    peers: &HubPeers<'_>,
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Result<Peer> {
    let attempt = DeviceAttempt::begin(t, wire)?;
    let accept = confirm(attempt.digits());
    attempt.finish(t, accept, hub_name, peers, &|| false)
}

/// Pair as the hub over `t` with the device that calls itself `device`: the digits wait in
/// `pairing` (`PairingSession::waiting`) for the owner's `PairingSession::answer`. The device is
/// recorded in `peers` only after that Accept and the device's own.
pub fn pair_hub_in<C: Clock>(
    t: &mut dyn Stream,
    wire: &PairWire,
    pairing: &Mutex<PairingSession<C>>,
    device: &str,
    peers: &HubPeers<'_>,
) -> Result<Peer> {
    hub_side(t, wire, Some(pairing), device, peers, wire.context())
}

/// The hub's side of one attempt, bound to `context`. No `pairing` window is a closed one.
pub(crate) fn hub_side<C: Clock>(
    t: &mut dyn Stream,
    wire: &PairWire,
    pairing: Option<&Mutex<PairingSession<C>>>,
    device: &str,
    peers: &HubPeers<'_>,
    context: &[u8],
) -> Result<Peer> {
    let lock = || pairing.map(|p| p.lock().unwrap_or_else(|e| e.into_inner()));
    let reserved = match lock() {
        Some(mut session) => session.reserve(device),
        None => Err(Refused::Closed),
    };
    let id = match reserved {
        Ok(id) => id,
        Err(refused) => {
            let (status, failure) = match refused {
                Refused::Busy => (BUSY_STATUS, PairFailure::Busy),
                Refused::Closed => (CLOSED_STATUS, PairFailure::Closed),
            };
            write_version(t, wire)?;
            t.write_all(&[status])?;
            t.flush()?;
            return Err(fail(failure));
        }
    };
    let (result, send_refusal) = match hub_exchange(t, wire, &lock, id, device, peers, context) {
        Ok(peer) => (Ok(peer), false),
        Err((send_refusal, error)) => (Err(error), send_refusal),
    };
    if let Some(mut session) = lock() {
        session.finish(id, result.is_ok());
    }
    if send_refusal {
        refuse(t);
    }
    result
}

/// Run the hub's pairing message exchange for reserved slot `id`; on error returns
/// `(send_refusal, error)` so `hub_side` releases `id` in `PairingSession` before sending any
/// trailing refusal frame.
fn hub_exchange<'a, C: Clock + 'a>(
    t: &mut dyn Stream,
    wire: &PairWire,
    lock: &dyn Fn() -> Option<MutexGuard<'a, PairingSession<C>>>,
    id: u64,
    device: &str,
    peers: &HubPeers<'_>,
    context: &[u8],
) -> std::result::Result<Peer, (bool, Error)> {
    let no_refusal = |error: Error| (false, error);
    let secret = random32().map_err(no_refusal)?;
    let key = MontgomeryPoint::mul_base_clamped(*secret).to_bytes();
    let nonce = random32().map_err(no_refusal)?;
    let commit = commitment(wire, &key, &nonce);
    write_version(t, wire).map_err(no_refusal)?;
    t.write_all(&[OPEN]).map_err(|e| (false, e.into()))?;
    t.write_all(&commit).map_err(|e| (false, e.into()))?;
    t.flush().map_err(|e| (false, e.into()))?;
    // One deadline for the device's whole offer: it holds the window's one attempt meanwhile.
    let offered = Deadline::start(t).map_err(|e| (false, e.into()))?;
    let mut version = [0; 8];
    offered
        .read_exact(t, &mut version)
        .map_err(|_| (false, closed_early()))?;
    check_version(&version, wire).map_err(no_refusal)?;
    let mut offer = [0; 64];
    offered
        .read_exact(t, &mut offer)
        .map_err(|e| (false, e.into()))?;
    offered.end(t).map_err(|e| (false, e.into()))?;
    let mut device_key = [0u8; 32];
    let mut device_nonce = [0u8; 32];
    device_key.copy_from_slice(&offer[..32]);
    device_nonce.copy_from_slice(&offer[32..]);
    t.write_all(&key).map_err(|e| (false, e.into()))?;
    t.write_all(&nonce[..]).map_err(|e| (false, e.into()))?;
    t.flush().map_err(|e| (false, e.into()))?;
    let shared = Zeroizing::new(MontgomeryPoint(device_key).mul_clamped(*secret));
    let derived = derive_pairing(
        wire,
        context,
        &commit,
        (&device_key, &device_nonce),
        (&key, &nonce),
        &shared,
    )
    .map_err(no_refusal)?;
    let shown = match lock() {
        Some(mut session) => session.show(id, &derived.digits),
        None => return Err((false, fail(PairFailure::Closed))),
    };
    let deadline = shown + PAIR_WAIT;
    let state = || {
        lock()
            .map(|session| session.state(id))
            .unwrap_or((Some(false), Instant::now()))
    };
    // Wait for the device's answer and the owner's, in either order.
    let mut answer = [0; ANSWER_LEN];
    let read = read_waiting(t, &mut answer, &mut || {
        let (decided, now) = state();
        if now >= deadline {
            Some(fail(PairFailure::TimedOut))
        } else if decided == Some(false) {
            Some(fail(PairFailure::Mismatch))
        } else {
            None
        }
    });
    match read {
        Ok(true) => {}
        Ok(false) => return Err((false, fail(PairFailure::Mismatch))),
        Err(Error::Pairing(failure @ (PairFailure::Mismatch | PairFailure::TimedOut))) => {
            return Err((true, fail(failure)));
        }
        Err(error) => return Err((false, error)),
    }
    if !derived.accepted(b"device-accept", &answer) {
        return Err((true, fail(PairFailure::Mismatch)));
    }
    // Wait for the owner only: the device sends nothing after its Accept (see the module doc).
    loop {
        let (decided, now) = state();
        // Expiry wins even if the owner's late Accept arrived between polls.
        if now >= deadline {
            return Err((true, fail(PairFailure::TimedOut)));
        }
        match decided {
            Some(true) => break,
            Some(false) => {
                return Err((true, fail(PairFailure::Mismatch)));
            }
            None => std::thread::sleep(POLL),
        }
    }
    let peer = remember(peers, device, &derived.peer_key).map_err(no_refusal)?;
    t.write_all(&derived.accept(b"hub-accept"))
        .map_err(|e| (false, e.into()))?;
    t.flush().map_err(|e| (false, e.into()))?;
    Ok(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wiping_hmac_matches_the_locked_crate_for_fixed_size_keys() {
        use hmac::{Hmac, KeyInit, Mac};

        // Guard the feature that wipes SHA-256's keyed state and its block buffer.
        fn wipes_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        wipes_on_drop::<Sha256>();
        for key in [[0; 32], [0x0b; 32], [0xff; 32]] {
            for message in [&b""[..], &b"Hi There"[..], &[0xaa; 200][..]] {
                let mut reference = <Hmac<Sha256> as KeyInit>::new_from_slice(&key).unwrap();
                reference.update(message);
                let split = message.len() / 2;
                let actual = hmac32(&key, &[&message[..split], &message[split..]]);
                assert_eq!(&actual[..], reference.finalize().as_bytes().as_slice());
            }
        }
    }

    #[test]
    fn wiping_hkdf_keeps_the_existing_keys_and_confirmation_bytes() {
        use hkdf::Hkdf;
        use hmac::{Hmac, KeyInit, Mac};

        let (derived, _) = derive(b"c", [7; 32], [9; 32]);
        let shared = Zeroizing::new(
            MontgomeryPoint(MontgomeryPoint::mul_base_clamped([9; 32]).to_bytes())
                .mul_clamped([7; 32]),
        );
        let keys = Hkdf::<Sha256>::new(Some(&derived.transcript), shared.as_bytes());
        let mut peer_key = Zeroizing::new([0; 32]);
        let mut confirm_key = Zeroizing::new([0; 32]);
        keys.expand(&wire().named("peer-key"), &mut *peer_key)
            .unwrap();
        keys.expand(&wire().named("confirm-key"), &mut *confirm_key)
            .unwrap();
        assert_eq!(derived.peer_key, *peer_key);
        assert_eq!(derived.confirm_key, *confirm_key);
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&*confirm_key).unwrap();
        mac.update(&wire().named(""));
        mac.update(b"device-accept");
        mac.update(&derived.transcript);
        assert_eq!(
            &derived.accept(b"device-accept")[1..],
            mac.finalize().as_bytes().as_slice()
        );
    }

    fn wire() -> PairWire {
        PairWire::new(*b"TESTPAR", "test/hub/pair/v2")
    }

    fn derive(context: &[u8], device_secret: [u8; 32], hub_secret: [u8; 32]) -> (Derived, Derived) {
        let device_key = MontgomeryPoint::mul_base_clamped(device_secret).to_bytes();
        let hub_key = MontgomeryPoint::mul_base_clamped(hub_secret).to_bytes();
        let nonce = [1; 32];
        let commit = commitment(&wire(), &hub_key, &nonce);
        let side = |shared: MontgomeryPoint| {
            derive_pairing(
                &wire(),
                context,
                &commit,
                (&device_key, &nonce),
                (&hub_key, &nonce),
                &shared,
            )
            .unwrap()
        };
        (
            side(MontgomeryPoint(hub_key).mul_clamped(device_secret)),
            side(MontgomeryPoint(device_key).mul_clamped(hub_secret)),
        )
    }

    #[test]
    fn digits_keep_leading_zeros_and_both_sides_agree() {
        let (a, b) = derive(b"c", [7; 32], [9; 32]);
        assert_eq!(a.digits, b.digits);
        assert_eq!(a.digits.len(), 6);
        assert!(a.digits.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(a.peer_key, b.peer_key);
        assert_ne!(a.peer_key, a.confirm_key);
        // Another context (another device name or target) gives other digits and keys.
        let (other, _) = derive(b"d", [7; 32], [9; 32]);
        assert_ne!(other.peer_key, a.peer_key);
    }

    #[test]
    fn another_apps_wire_gives_other_keys_and_digits() {
        let app = PairWire::for_app("another-app");
        let device_secret = [3; 32];
        let hub_secret = [4; 32];
        let device_key = MontgomeryPoint::mul_base_clamped(device_secret).to_bytes();
        let hub_key = MontgomeryPoint::mul_base_clamped(hub_secret).to_bytes();
        let nonce = [2; 32];
        let shared = MontgomeryPoint(hub_key).mul_clamped(device_secret);
        let with = |wire: &PairWire| {
            let commit = commitment(wire, &hub_key, &nonce);
            derive_pairing(
                wire,
                wire.context(),
                &commit,
                (&device_key, &nonce),
                (&hub_key, &nonce),
                &shared,
            )
            .unwrap()
        };
        let (first, other) = (with(&wire()), with(&app));
        assert_ne!(first.peer_key, other.peer_key);
        assert_ne!(first.transcript, other.transcript);
        assert_ne!(
            commitment(&wire(), &hub_key, &nonce),
            commitment(&app, &hub_key, &nonce)
        );
    }

    #[test]
    fn a_low_order_key_is_refused() {
        let shared = MontgomeryPoint([0; 32]).mul_clamped([5; 32]);
        let derived = derive_pairing(
            &wire(),
            b"c",
            &[0; 32],
            (&[0; 32], &[0; 32]),
            (&[0; 32], &[0; 32]),
            &shared,
        );
        assert!(matches!(
            derived,
            Err(Error::Pairing(PairFailure::Mismatch))
        ));
    }

    #[test]
    fn a_wire_names_every_hash_under_its_label() {
        let wire = PairWire::new(*b"ABCDEFG", "some-app/hub/pair/v2");
        assert_eq!(wire.magic(), b"ABCDEFG");
        assert_eq!(wire.context(), b"some-app/hub/pair/v2");
        assert_eq!(wire.named("commit"), b"some-app/hub/pair/v2/commit");
        assert_eq!(wire.named(""), b"some-app/hub/pair/v2/");
        let app = PairWire::for_app("uncharted");
        assert_eq!(app.magic(), &SAVE_RELAY_MAGIC);
        assert_eq!(app.label(), "save-relay/uncharted/hub/pair/v2");
    }

    #[test]
    fn two_app_ids_derive_different_keys_and_digits_for_one_exchange() {
        let device_secret = [3; 32];
        let hub_secret = [4; 32];
        let device_key = MontgomeryPoint::mul_base_clamped(device_secret).to_bytes();
        let hub_key = MontgomeryPoint::mul_base_clamped(hub_secret).to_bytes();
        let nonce = [2; 32];
        let shared = MontgomeryPoint(hub_key).mul_clamped(device_secret);
        let with = |wire: &PairWire| {
            let commit = commitment(wire, &hub_key, &nonce);
            derive_pairing(
                wire,
                wire.context(),
                &commit,
                (&device_key, &nonce),
                (&hub_key, &nonce),
                &shared,
            )
            .unwrap()
        };
        let (a, b) = (
            with(&PairWire::for_app("app-a")),
            with(&PairWire::for_app("app-b")),
        );
        assert_ne!(a.peer_key, b.peer_key);
        assert_ne!(a.confirm_key, b.confirm_key);
        assert_ne!(a.transcript, b.transcript);
        // Six digits can collide by chance; these do not.
        assert_ne!(a.digits, b.digits);
    }

    #[test]
    fn a_device_attempts_debug_names_no_key_digits_or_transcript() {
        let (derived, _) = derive(b"c", [7; 32], [9; 32]);
        let digits = derived.digits.clone();
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let (peer_hex, transcript_hex) = (hex(&derived.peer_key), hex(&derived.transcript));
        let attempt = DeviceAttempt {
            derived,
            shown: Instant::now(),
            clock: SystemClock,
        };
        for text in [format!("{attempt:?}"), format!("{attempt:#?}")] {
            assert!(text.contains("DeviceAttempt"), "{text}");
            assert!(!text.contains(&digits), "{text}");
            assert!(!text.contains(&peer_hex[..16]), "{text}");
            assert!(!text.contains(&transcript_hex[..16]), "{text}");
            assert!(
                !text.contains("peer_key") && !text.contains("confirm_key"),
                "{text}"
            );
        }
    }

    #[test]
    fn an_accept_checks_only_under_its_own_label_and_transcript() {
        let (a, b) = derive(b"c", [7; 32], [9; 32]);
        let answer = a.accept(b"device-accept");
        assert!(b.accepted(b"device-accept", &answer));
        assert!(!b.accepted(b"hub-accept", &answer));
        let (other, _) = derive(b"d", [7; 32], [9; 32]);
        assert!(!other.accepted(b"device-accept", &answer));
        let mut refused = answer;
        refused[0] = 0;
        assert!(!b.accepted(b"device-accept", &refused));
        assert!(!b.accepted(b"device-accept", &[0; ANSWER_LEN]));
    }

    #[test]
    fn failures_map_to_their_kind() {
        for failure in [
            PairFailure::Mismatch,
            PairFailure::TimedOut,
            PairFailure::Busy,
            PairFailure::Closed,
            PairFailure::Update,
            PairFailure::Cancelled,
        ] {
            let error = fail(failure);
            assert_eq!(pair_failure(&error), Some(failure));
            assert_eq!(error.code(), "hub");
            assert_eq!(error.to_string(), failure.message());
        }
        assert_eq!(pair_failure(&Error::Hub("io".into())), None);
    }

    #[test]
    fn hub_errors_exit_1_and_only_a_busy_hub_is_worth_retrying() {
        use crate::error::Class;
        let hub = Error::Hub("peer address 8.8.8.8 is outside the home network".into());
        assert_eq!(hub.code(), "hub");
        assert_eq!(crate::api::exit_code(&hub), 1);
        assert_eq!(hub.class(), Class::Fatal);
        assert_eq!(
            hub.to_string(),
            "peer address 8.8.8.8 is outside the home network"
        );
        for failure in [
            PairFailure::Mismatch,
            PairFailure::TimedOut,
            PairFailure::Closed,
            PairFailure::Update,
            PairFailure::Cancelled,
        ] {
            assert_eq!(crate::api::exit_code(&fail(failure)), 1);
            assert_eq!(fail(failure).class(), Class::Fatal, "{failure:?}");
        }
        assert_eq!(crate::api::exit_code(&fail(PairFailure::Busy)), 1);
        assert_eq!(fail(PairFailure::Busy).class(), Class::Retryable);
    }
}
