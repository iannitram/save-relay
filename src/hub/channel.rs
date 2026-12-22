// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8 (identical to d088071a in the hub):
// crates/core/src/hub.rs lines 461-640 (`CHUNK_SIZE`, `hub_error`, `transfer_error`, `keyed`,
// `derive`, `random_salt`, `Channel`, `handshake_for`, `handshake`), itself adapted from
// iannitram/totk-universal at 80148e16 (lines 546-1136 there). See NOTICE. Changes here: the
// wire tag and HMAC label come from a per-app `ChannelWire`, the stream is `hub::Stream`, random
// salts come from `getrandom`, keys and derived material are wiped on drop (K8), and errors are
// plain `Error::Hub` values that never leak keys, paths or protocol bytes.
//! The authenticated, encrypted channel every hub transfer rides on.
//!
//! Each connection begins with a mutual HMAC-SHA256 handshake over the app's 8-byte wire tag,
//! fresh 256-bit salts from both sides, and the target name. Only after the peer proves the
//! pairing key (looked up locally by the device name the peer claims) do both sides derive fresh
//! directional ChaCha20-Poly1305 keys from the handshake transcript. Every frame thereafter is
//! length-prefixed and sealed with a monotonically increasing 64-bit counter nonce (zero-padded
//! to 96 bits; never wraps) and caller-supplied associated data.
//!
//! Wire values are per-app (`ChannelWire`): an app that already shipped a hub passes its own
//! 8-byte tag and HMAC label (`ChannelWire::new`), while a new one takes `ChannelWire::for_app`.

use super::pair::{ct_eq32, hmac32};
use super::peers::{find_peer, HubPeers, Peer};
use super::stream::{Deadline, Stream};
use crate::error::{Error, Result};
use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, KeyInit as AeadKeyInit, Nonce};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Plaintext bytes per transfer chunk (the final chunk may be shorter).
pub const CHUNK_SIZE: usize = 64 * 1024;

/// The 8-byte wire tag of `ChannelWire::for_app`.
pub const SAVE_RELAY_CHANNEL_TAG: [u8; 8] = *b"SRLYHUB1";

/// Poly1305 authentication tag size in bytes.
const TAG_LEN: usize = 16;

/// What makes one app's sealed hub channel its own: the 8-byte wire tag that opens the handshake
/// and the HMAC domain label prefix every proof and directional key is derived under. Two apps
/// with different values cannot establish a channel by mistake; an app that already shipped a hub
/// passes its own values (`ChannelWire::new`), while a new one takes `ChannelWire::for_app`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelWire {
    tag: [u8; 8],
    label: String,
}

impl ChannelWire {
    /// An app's own 8-byte wire tag and HMAC domain label prefix.
    pub fn new(tag: [u8; 8], label: impl Into<String>) -> ChannelWire {
        ChannelWire {
            tag,
            label: label.into(),
        }
    }

    /// save-relay's values for the app `app_id`: `SAVE_RELAY_CHANNEL_TAG` and the label
    /// `save-relay/<app-id>/hub/transfer/v1/`, so two apps never accept each other's handshakes
    /// or derive the same channel keys.
    pub fn for_app(app_id: &str) -> ChannelWire {
        ChannelWire::new(
            SAVE_RELAY_CHANNEL_TAG,
            format!("save-relay/{app_id}/hub/transfer/v1/"),
        )
    }

    /// The 8-byte wire tag sent at the start of the handshake.
    pub fn tag(&self) -> &[u8; 8] {
        &self.tag
    }

    /// The HMAC domain label prefix every handshake proof and key derivation uses.
    pub fn label(&self) -> &str {
        &self.label
    }
}

fn hub_error(message: &str) -> Error {
    Error::Hub(message.into())
}

/// Collapse transport and filesystem errors into a plain `Error::Hub` message without paths,
/// keys or protocol bytes. Existing `Error::Hub` values pass through unchanged.
pub fn transfer_error(error: Error) -> Error {
    match error {
        Error::Hub(_) => error,
        _ => hub_error("transfer interrupted or a build file is unavailable"),
    }
}

fn derive(wire: &ChannelWire, key: &[u8; 32], role: &[u8], data: &[u8]) -> Zeroizing<[u8; 32]> {
    hmac32(key, &[wire.label.as_bytes(), role, data])
}

fn random_salt() -> Result<[u8; 32]> {
    let mut salt = [0u8; 32];
    getrandom::getrandom(&mut salt).map_err(|_| hub_error("could not start a fresh transfer"))?;
    Ok(salt)
}

/// An authenticated, encrypted framing channel with separate directional ChaCha20-Poly1305 keys
/// and monotonically increasing 64-bit counter nonces.
///
/// No `Debug` implementation: the ciphers, counters and keys are private protocol state.
pub struct Channel {
    send: ChaCha20Poly1305,
    receive: ChaCha20Poly1305,
    sent: u64,
    received: u64,
}

impl Drop for Channel {
    fn drop(&mut self) {
        // Both `ChaCha20Poly1305` ciphers wipe their keys on drop (feature `zeroize`).
        self.sent.zeroize();
        self.received.zeroize();
    }
}

/// Marker confirming `Channel` wipes its key material when dropped.
impl ZeroizeOnDrop for Channel {}

impl Channel {
    fn new(wire: &ChannelWire, key: &[u8; 32], transcript: &[u8], server: bool) -> Channel {
        let server_key = derive(wire, key, b"server-key", transcript);
        let client_key = derive(wire, key, b"client-key", transcript);
        let (outbound, inbound) = if server {
            (server_key, client_key)
        } else {
            (client_key, server_key)
        };
        Channel {
            send: ChaCha20Poly1305::new_from_slice(&*outbound).expect("32-byte AEAD key"),
            receive: ChaCha20Poly1305::new_from_slice(&*inbound).expect("32-byte AEAD key"),
            sent: 0,
            received: 0,
        }
    }

    // Each directional key is fresh for this connection. A monotonically increasing
    // 64-bit sequence, prefixed by four zero bytes, is the 96-bit nonce. Never wrap.
    fn nonce(sequence: &mut u64) -> Result<Nonce> {
        let mut bytes = [0u8; 12];
        bytes[4..].copy_from_slice(&sequence.to_be_bytes());
        *sequence = sequence
            .checked_add(1)
            .ok_or_else(|| hub_error("transfer too long"))?;
        Ok(bytes.into())
    }

    fn frame_length(plaintext_len: usize) -> Result<u32> {
        plaintext_len
            .checked_add(TAG_LEN)
            .and_then(|total| u32::try_from(total).ok())
            .ok_or_else(|| hub_error("transfer frame is too large"))
    }

    /// Seal `bytes` with `aad` and write one length-prefixed frame to `stream`.
    pub fn send(&mut self, stream: &mut dyn Stream, aad: &[u8], mut bytes: Vec<u8>) -> Result<()> {
        let length = Self::frame_length(bytes.len())?;
        let nonce = Self::nonce(&mut self.sent)?;
        self.send
            .encrypt_in_place(&nonce, aad, &mut bytes)
            .map_err(|_| hub_error("could not seal a transfer chunk"))?;
        debug_assert_eq!(u32::try_from(bytes.len()), Ok(length));
        stream
            .write_all(&length.to_be_bytes())
            .and_then(|()| stream.write_all(&bytes))
            .and_then(|()| stream.flush())
            .map_err(|error| transfer_error(error.into()))
    }

    /// Read one length-prefixed frame from `stream`, check that its plaintext length is at most
    /// `max`, and open it with `aad`.
    pub fn receive(&mut self, stream: &mut dyn Stream, aad: &[u8], max: usize) -> Result<Vec<u8>> {
        let mut length = [0u8; 4];
        stream
            .read_exact(&mut length)
            .map_err(|error| transfer_error(error.into()))?;
        let length = u32::from_be_bytes(length) as usize;
        if length < TAG_LEN || length - TAG_LEN > max {
            return Err(hub_error("invalid transfer frame"));
        }
        let mut bytes = vec![0u8; length];
        stream
            .read_exact(&mut bytes)
            .map_err(|error| transfer_error(error.into()))?;
        let nonce = Self::nonce(&mut self.received)?;
        self.receive
            .decrypt_in_place(&nonce, aad, &mut bytes)
            .map_err(|_| hub_error("a transfer chunk failed authentication"))?;
        Ok(bytes)
    }
}

/// Authenticate both sides over `stream` with the pairing `key` and open a sealed `Channel`
/// bound to `wire` and `target`.
///
/// Both fresh 256-bit salts and `target` are authenticated with distinct role labels. On the
/// server (`server == true`), an unpaired client sees only the wire tag and a random salt, never
/// the server's proof or any frame. The server gives the client's salt and proof one deadline,
/// `stream`'s read timeout, and calls [`Stream::configure_transfer`] once the proof checks out.
pub fn handshake(
    stream: &mut dyn Stream,
    wire: &ChannelWire,
    key: &[u8; 32],
    target: &str,
    server: bool,
) -> Result<Channel> {
    handshake_inner(stream, wire, key, target, server).map_err(transfer_error)
}

fn handshake_inner(
    stream: &mut dyn Stream,
    wire: &ChannelWire,
    key: &[u8; 32],
    target: &str,
    server: bool,
) -> Result<Channel> {
    let mut server_salt = [0u8; 32];
    let mut client_salt = [0u8; 32];
    let deadline = if server {
        Some(Deadline::start(stream)?)
    } else {
        None
    };
    if let Some(deadline) = &deadline {
        server_salt = random_salt()?;
        stream.write_all(&wire.tag)?;
        stream.write_all(&server_salt)?;
        stream.flush()?;
        deadline.read_exact(stream, &mut client_salt)?;
    } else {
        let mut version = [0u8; 8];
        stream.read_exact(&mut version)?;
        if version != wire.tag {
            return Err(hub_error("unsupported hub transfer protocol"));
        }
        stream.read_exact(&mut server_salt)?;
        client_salt = random_salt()?;
        stream.write_all(&client_salt)?;
    }
    let mut transcript = Vec::with_capacity(wire.tag.len() + 64 + target.len());
    transcript.extend_from_slice(&wire.tag);
    transcript.extend_from_slice(&server_salt);
    transcript.extend_from_slice(&client_salt);
    transcript.extend_from_slice(target.as_bytes());
    let send_label: &[u8] = if server {
        b"server-proof"
    } else {
        b"client-proof"
    };
    let receive_label: &[u8] = if server {
        b"client-proof"
    } else {
        b"server-proof"
    };
    let proof = derive(wire, key, send_label, &transcript);
    let mut received = [0u8; 32];
    if let Some(deadline) = &deadline {
        deadline.read_exact(stream, &mut received)?;
    } else {
        stream.write_all(&*proof)?;
        stream.flush()?;
        stream.read_exact(&mut received)?;
    }
    let expected = derive(wire, key, receive_label, &transcript);
    if !ct_eq32(&expected, &received) {
        return Err(hub_error("this device is not paired for this target"));
    }
    if server {
        // The device has proved the pairing key: it may now take as long as a transfer takes.
        stream.configure_transfer()?;
        stream.write_all(&*proof)?;
        stream.flush()?;
    }
    Ok(Channel::new(wire, key, &transcript, server))
}

/// Decode `peer`'s pairing key (refusing an invalid key before touching `stream`) and run
/// `handshake`.
pub fn handshake_peer(
    stream: &mut dyn Stream,
    wire: &ChannelWire,
    peer: &Peer,
    target: &str,
    server: bool,
) -> Result<Channel> {
    let key = peer.key()?;
    handshake(stream, wire, &key, target, server)
}

/// Hub-side handshake: look up `device` in `peers` first, refusing an unpaired name
/// before any byte moves on `stream`, then authenticate with that peer's key.
pub fn handshake_hub_in(
    stream: &mut dyn Stream,
    wire: &ChannelWire,
    peers: &HubPeers<'_>,
    device: &str,
    target: &str,
) -> Result<Channel> {
    let peer = find_peer(peers.hub_dir, peers.store, peers.app, device)
        .map_err(transfer_error)?
        .ok_or_else(|| hub_error("this device is not paired"))?;
    handshake_peer(stream, wire, &peer, target, true)
}

/// Device-side handshake: look up `hub_name` in `peers` first, refusing an unpaired
/// name before any byte moves on `stream`, then authenticate with that peer's key.
pub fn handshake_device_in(
    stream: &mut dyn Stream,
    wire: &ChannelWire,
    peers: &HubPeers<'_>,
    hub_name: &str,
    target: &str,
) -> Result<Channel> {
    let peer = find_peer(peers.hub_dir, peers.store, peers.app, hub_name)
        .map_err(transfer_error)?
        .ok_or_else(|| hub_error("this device is not paired"))?;
    handshake_peer(stream, wire, &peer, target, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::stream::MemoryHubStream;
    use std::io::Write;

    fn test_wire() -> ChannelWire {
        ChannelWire::for_app("example-game")
    }

    fn key(byte: u8) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = byte.wrapping_add(i as u8);
        }
        out
    }

    fn wipes_on_drop<T: ZeroizeOnDrop>() {}

    #[test]
    fn channel_and_ciphers_wipe_on_drop() {
        use hmac::digest::CtOutput;
        use sha2_hub::Sha256;

        wipes_on_drop::<Sha256>();
        wipes_on_drop::<CtOutput<Sha256>>();
        wipes_on_drop::<ChaCha20Poly1305>();
        wipes_on_drop::<Channel>();
    }

    #[test]
    fn wiping_derive_matches_reference_hmac() {
        use hmac::{Hmac, KeyInit as MacKeyInit, Mac};
        use sha2_hub::Sha256;

        let wire = test_wire();
        let k = key(19);
        let transcript = b"reference-transcript";
        for role in [
            &b"client-proof"[..],
            &b"server-proof"[..],
            &b"client-key"[..],
            &b"server-key"[..],
        ] {
            let mut reference = <Hmac<Sha256> as MacKeyInit>::new_from_slice(&k).unwrap();
            reference.update(wire.label().as_bytes());
            reference.update(role);
            reference.update(transcript);
            assert_eq!(
                &derive(&wire, &k, role, transcript)[..],
                reference.finalize().as_bytes().as_slice()
            );
        }
    }

    #[test]
    fn frame_length_limit_refuses_overflow() {
        let max_plaintext = (u32::MAX as usize) - TAG_LEN;
        assert_eq!(Channel::frame_length(0).unwrap(), TAG_LEN as u32);
        assert_eq!(Channel::frame_length(max_plaintext).unwrap(), u32::MAX);
        assert_eq!(
            Channel::frame_length(max_plaintext + 1).unwrap_err(),
            Error::Hub("transfer frame is too large".into())
        );
        assert_eq!(
            Channel::frame_length(usize::MAX).unwrap_err(),
            Error::Hub("transfer frame is too large".into())
        );
    }

    #[test]
    fn wire_for_app_is_scoped_and_separates_derived_keys() {
        let a = ChannelWire::for_app("game-a");
        let b = ChannelWire::for_app("game-b");
        assert_eq!(a.tag(), &SAVE_RELAY_CHANNEL_TAG);
        assert_eq!(a.label(), "save-relay/game-a/hub/transfer/v1/");
        assert_eq!(b.label(), "save-relay/game-b/hub/transfer/v1/");
        let k = key(7);
        let transcript = b"same-transcript";
        assert_ne!(
            *derive(&a, &k, b"server-key", transcript),
            *derive(&b, &k, b"server-key", transcript)
        );
        assert_ne!(
            *derive(&a, &k, b"server-proof", transcript),
            *derive(&a, &k, b"client-proof", transcript)
        );
    }

    #[test]
    fn nonce_encodes_counter_and_refuses_wrap() {
        let mut seq = 0u64;
        assert_eq!(
            Channel::nonce(&mut seq).unwrap().as_slice(),
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(seq, 1);
        assert_eq!(
            Channel::nonce(&mut seq).unwrap().as_slice(),
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
        );
        let mut max = u64::MAX;
        assert_eq!(
            Channel::nonce(&mut max).unwrap_err(),
            Error::Hub("transfer too long".into())
        );
        assert_eq!(max, u64::MAX);
    }

    #[test]
    fn frame_bounds_and_aad_are_enforced() {
        let wire = test_wire();
        let k = key(3);
        let transcript = b"unit-transcript";
        let mut server = Channel::new(&wire, &k, transcript, true);
        let mut client = Channel::new(&wire, &k, transcript, false);
        let (mut s, mut c) = MemoryHubStream::pair();

        // Empty plaintext is valid when max == 0.
        server.send(&mut s, b"empty", Vec::new()).unwrap();
        assert_eq!(
            client.receive(&mut c, b"empty", 0).unwrap(),
            Vec::<u8>::new()
        );

        // `max = usize::MAX` does not overflow `max + TAG_LEN`.
        server.send(&mut s, b"big-max", b"ok".to_vec()).unwrap();
        assert_eq!(
            client.receive(&mut c, b"big-max", usize::MAX).unwrap(),
            b"ok"
        );

        // Plaintext over max is refused before decrypting or consuming a receive nonce.
        server.send(&mut s, b"aad", b"hello".to_vec()).unwrap();
        assert_eq!(
            client.receive(&mut c, b"aad", 4).unwrap_err(),
            Error::Hub("invalid transfer frame".into())
        );
        assert_eq!(client.received, 2);
        // Drain the 21 unread bytes from that rejected frame so the stream is aligned.
        let mut discard = [0u8; 5 + TAG_LEN];
        std::io::Read::read_exact(&mut c, &mut discard).unwrap();

        // A frame shorter than the 16-byte authentication tag is refused without consuming a nonce.
        s.write_all(&15u32.to_be_bytes()).unwrap();
        assert_eq!(
            client.receive(&mut c, b"aad", 64).unwrap_err(),
            Error::Hub("invalid transfer frame".into())
        );
        assert_eq!(client.received, 2);

        // Nonce 2 is still unused: a valid frame sealed with sequence 2 opens cleanly.
        server.sent = 2;
        server
            .send(&mut s, b"after-reject", b"still-aligned".to_vec())
            .unwrap();
        assert_eq!(
            client.receive(&mut c, b"after-reject", 64).unwrap(),
            b"still-aligned"
        );
        assert_eq!(client.received, 3);

        // Wrong AAD fails authentication (fresh channel so nonces align).
        let mut server = Channel::new(&wire, &k, transcript, true);
        let mut client = Channel::new(&wire, &k, transcript, false);
        server
            .send(&mut s, b"right-aad", b"secret".to_vec())
            .unwrap();
        assert_eq!(
            client.receive(&mut c, b"wrong-aad", 64).unwrap_err(),
            Error::Hub("a transfer chunk failed authentication".into())
        );
    }

    #[test]
    fn mismatched_target_fails_handshake() {
        let wire = test_wire();
        let k = key(9);
        let (mut s, mut c) = MemoryHubStream::pair();
        let (server, client) = std::thread::scope(|scope| {
            let wire_s = wire.clone();
            let server = scope.spawn(move || handshake(&mut s, &wire_s, &k, "linux", true));
            let client = handshake(&mut c, &wire, &k, "macos", false);
            drop(c);
            (server.join().unwrap(), client)
        });
        assert_eq!(
            server.err().unwrap(),
            Error::Hub("this device is not paired for this target".into())
        );
        assert!(matches!(client, Err(Error::Hub(_))));
    }

    #[test]
    fn transfer_error_keeps_hub_errors_and_strips_details_from_others() {
        let hub = Error::Hub("a transfer chunk failed authentication".into());
        assert_eq!(transfer_error(hub.clone()), hub);

        let leaked = Error::Io("/example/secret/peers.json: permission denied".into());
        let plain = transfer_error(leaked);
        assert_eq!(
            plain,
            Error::Hub("transfer interrupted or a build file is unavailable".into())
        );
        assert!(!plain.to_string().contains("peers.json"));
        assert!(!plain.to_string().contains("/example"));
    }

    #[test]
    fn invalid_peer_key_is_refused_before_touching_stream() {
        let wire = test_wire();
        let bad = Peer {
            device: "phone".into(),
            key_hex: String::new(),
        };
        let (mut s, other) = MemoryHubStream::pair();
        drop(other);
        for server in [true, false] {
            let err = handshake_peer(&mut s, &wire, &bad, "android", server)
                .err()
                .unwrap();
            assert_eq!(err, Error::Hub("this device is not paired".into()));
        }
    }
}
