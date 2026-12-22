// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8 (identical to d088071a in the hub),
// crates/core/tests/hub_transfer.rs (the fault-injecting stream wrapper and the flipped, swapped,
// replayed and unpaired cases, MIT; see NOTICE), itself adapted from iannitram/totk-universal at
// 80148e16. Changes here: drives `Channel` and the handshake directly over `MemoryHubStream`
// with per-app `ChannelWire` configs instead of a whole bundle transfer.
#![cfg(feature = "hub")]

use save_relay::creds::MemoryStore;
use save_relay::hub::{
    handshake, handshake_device_in, handshake_hub_in, remember_peer, ChannelWire, HubPeers,
    MemoryHubStream, Peer, Stream, CHUNK_SIZE, IO_TIMEOUT,
};
use save_relay::{Error, Result};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct HubDir(PathBuf);

impl HubDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hub-channel-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn side(&self, name: &str) -> Side {
        Side {
            dir: self.0.join(name),
            store: MemoryStore::new(),
        }
    }
}

/// The app id the pairing keys are filed under.
const APP: &str = "example-game";

/// One side's hub folder and its own credential store.
struct Side {
    dir: PathBuf,
    store: MemoryStore,
}

impl Side {
    fn peers(&self) -> HubPeers<'_> {
        HubPeers {
            hub_dir: &self.dir,
            store: &self.store,
            app: APP,
        }
    }
}

impl Drop for HubDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wire() -> ChannelWire {
    ChannelWire::for_app("example-game")
}

/// ACNH-Universal's own wire values, as ACNH passes them: verifies exact wire compatibility.
fn acnh_wire() -> ChannelWire {
    ChannelWire::new(*b"ACNHHUB1", "acnh-universal/hub/transfer/v1/")
}

fn key(seed: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = seed.wrapping_add((i as u8).wrapping_mul(3));
    }
    out
}

fn peer(device: &str, seed: u8) -> Peer {
    Peer::new(device, &key(seed))
}

/// Record `peer` on `side`, its key in that side's store.
fn remember(side: &Side, peer: Peer) {
    let dir: &Path = &side.dir;
    remember_peer(dir, &side.store, APP, &peer.device, &peer.key().unwrap()).unwrap();
}

#[derive(Default)]
struct Metrics {
    handshake_bytes: Vec<u8>,
    frames: usize,
    first_frame: Vec<u8>,
    max_io: usize,
}

enum Fault {
    None,
    /// Flip one byte at `byte_offset` inside the 1-indexed `frame`.
    Flip {
        frame: usize,
        byte_offset: usize,
    },
    /// Replace the 1-indexed `frame` with `saved` ciphertext from an earlier transfer.
    Replay {
        frame: usize,
        saved: Vec<u8>,
    },
    /// Deliver frame 1 again in frame 2's slot (out-of-order / swapped position).
    RepeatFirstAtSecond,
    /// Buffer frame 1 and emit frame 2 first, then frame 1 (true swap of two adjacent frames).
    SwapFirstTwo,
    /// Cut the stream halfway through the 1-indexed `frame`.
    Cut(usize),
}

/// Fault-injecting stream wrapper modelled on ACNH-Universal's `Inspect<T>`.
///
/// The server writes 72 handshake bytes (8-byte wire tag, 32-byte server salt, 32-byte server
/// proof), followed by length-prefixed AEAD frames (4-byte big-endian length, then ciphertext +
/// 16-byte Poly1305 tag).
struct Inspect<T> {
    inner: T,
    handshake: usize,
    pending_len: Option<[u8; 4]>,
    held_first: Option<([u8; 4], Vec<u8>)>,
    fault: Fault,
    metrics: Metrics,
}

impl<T> Inspect<T> {
    fn new(inner: T, fault: Fault) -> Self {
        Self {
            inner,
            handshake: 0,
            pending_len: None,
            held_first: None,
            fault,
            metrics: Metrics::default(),
        }
    }
}

impl<T: Read> Read for Inspect<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.metrics.max_io = self.metrics.max_io.max(buf.len());
        self.inner.read(buf)
    }
}

impl<T: Write> Write for Inspect<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.metrics.max_io = self.metrics.max_io.max(bytes.len());
        if self.handshake < 72 {
            self.inner.write_all(bytes)?;
            self.handshake += bytes.len();
            self.metrics.handshake_bytes.extend_from_slice(bytes);
            return Ok(bytes.len());
        }
        if self.pending_len.is_none() {
            assert_eq!(bytes.len(), 4, "expected 4-byte frame length prefix");
            let mut len = [0u8; 4];
            len.copy_from_slice(bytes);
            self.pending_len = Some(len);
            return Ok(bytes.len());
        }
        let len_prefix = self.pending_len.take().unwrap();
        self.metrics.frames += 1;
        if self.metrics.frames == 1 {
            self.metrics.first_frame = bytes.to_vec();
        }
        match &self.fault {
            Fault::Cut(at) if *at == self.metrics.frames => {
                self.inner.write_all(&len_prefix)?;
                self.inner.write_all(&bytes[..bytes.len() / 2])?;
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            Fault::Flip { frame, byte_offset } if *frame == self.metrics.frames => {
                let mut damaged = bytes.to_vec();
                damaged[*byte_offset] ^= 1;
                self.inner.write_all(&len_prefix)?;
                self.inner.write_all(&damaged)?;
            }
            Fault::Replay { frame, saved } if *frame == self.metrics.frames => {
                assert_eq!(saved.len(), bytes.len());
                self.inner.write_all(&len_prefix)?;
                self.inner.write_all(saved)?;
            }
            Fault::RepeatFirstAtSecond if self.metrics.frames == 2 => {
                assert_eq!(self.metrics.first_frame.len(), bytes.len());
                self.inner.write_all(&len_prefix)?;
                self.inner.write_all(&self.metrics.first_frame)?;
            }
            Fault::SwapFirstTwo if self.metrics.frames == 1 => {
                self.held_first = Some((len_prefix, bytes.to_vec()));
            }
            Fault::SwapFirstTwo if self.metrics.frames == 2 => {
                self.inner.write_all(&len_prefix)?;
                self.inner.write_all(bytes)?;
                if let Some((first_len, first_body)) = self.held_first.take() {
                    self.inner.write_all(&first_len)?;
                    self.inner.write_all(&first_body)?;
                }
            }
            _ => {
                self.inner.write_all(&len_prefix)?;
                self.inner.write_all(bytes)?;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Stream> Stream for Inspect<T> {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }
}

fn assert_hub<T>(result: Result<T>) {
    assert!(matches!(result, Err(Error::Hub(_))), "expected Error::Hub");
}

/// Run a server-to-client multi-frame send through `Inspect` and return both outcomes and metrics.
fn send_frames(
    server_wire: &ChannelWire,
    client_wire: &ChannelWire,
    server_key: [u8; 32],
    client_key: [u8; 32],
    frames: Vec<(Vec<u8>, Vec<u8>)>,
    fault: Fault,
) -> (Result<()>, Result<Vec<Vec<u8>>>, Metrics) {
    let (server_stream, mut client_stream) = MemoryHubStream::pair();
    let expected: Vec<(Vec<u8>, usize)> = frames
        .iter()
        .map(|(aad, body)| (aad.clone(), body.len()))
        .collect();
    thread::scope(|scope| {
        let server_wire = server_wire.clone();
        let server = scope.spawn(move || {
            let mut inspected = Inspect::new(server_stream, fault);
            let result = (|| -> Result<()> {
                let mut channel =
                    handshake(&mut inspected, &server_wire, &server_key, "mac", true)?;
                for (aad, body) in frames {
                    channel.send(&mut inspected, &aad, body)?;
                }
                Ok(())
            })();
            (result, inspected.metrics)
        });
        let client_result = (|| -> Result<Vec<Vec<u8>>> {
            let mut channel =
                handshake(&mut client_stream, client_wire, &client_key, "mac", false)?;
            let mut received = Vec::with_capacity(expected.len());
            for (aad, max) in expected {
                received.push(channel.receive(&mut client_stream, &aad, max)?);
            }
            Ok(received)
        })();
        drop(client_stream);
        let (server_result, metrics) = server.join().unwrap();
        (server_result, client_result, metrics)
    })
}

#[test]
fn normal_multi_frame_exchange_works_in_both_directions() {
    let w = wire();
    let k = key(11);
    let (server_stream, mut client_stream) = MemoryHubStream::pair();

    let server_frames = vec![
        (b"manifest/v1".to_vec(), b"manifest body".to_vec()),
        (b"chunk/0".to_vec(), vec![0xaa; CHUNK_SIZE]),
        (b"chunk/1".to_vec(), vec![0xbb; 1234]),
        (b"done".to_vec(), vec![1]),
    ];
    let client_frames = vec![
        (b"req/0".to_vec(), b"need chunk 0".to_vec()),
        (b"req/1".to_vec(), b"need chunk 1".to_vec()),
        (b"ack".to_vec(), vec![1]),
    ];

    let (server_got, client_got, metrics) = thread::scope(|scope| {
        let w_s = w.clone();
        let s_out = server_frames.clone();
        let c_in_aads: Vec<(Vec<u8>, usize)> = client_frames
            .iter()
            .map(|(a, b)| (a.clone(), b.len()))
            .collect();
        let server = scope.spawn(move || {
            let mut inspected = Inspect::new(server_stream, Fault::None);
            let mut channel = handshake(&mut inspected, &w_s, &k, "android", true).unwrap();
            let mut received = Vec::new();
            // Manifest out, then interleaved request-in / chunk-out, then final ack.
            channel
                .send(&mut inspected, &s_out[0].0, s_out[0].1.clone())
                .unwrap();
            for i in 0..2 {
                let req = channel
                    .receive(&mut inspected, &c_in_aads[i].0, c_in_aads[i].1)
                    .unwrap();
                received.push(req);
                channel
                    .send(&mut inspected, &s_out[i + 1].0, s_out[i + 1].1.clone())
                    .unwrap();
            }
            let ack = channel
                .receive(&mut inspected, &c_in_aads[2].0, c_in_aads[2].1)
                .unwrap();
            received.push(ack);
            channel
                .send(&mut inspected, &s_out[3].0, s_out[3].1.clone())
                .unwrap();
            (received, inspected.metrics)
        });

        let mut channel = handshake(&mut client_stream, &w, &k, "android", false).unwrap();
        let mut received = Vec::new();
        received.push(
            channel
                .receive(&mut client_stream, &server_frames[0].0, CHUNK_SIZE)
                .unwrap(),
        );
        for i in 0..2 {
            channel
                .send(
                    &mut client_stream,
                    &client_frames[i].0,
                    client_frames[i].1.clone(),
                )
                .unwrap();
            received.push(
                channel
                    .receive(&mut client_stream, &server_frames[i + 1].0, CHUNK_SIZE)
                    .unwrap(),
            );
        }
        channel
            .send(
                &mut client_stream,
                &client_frames[2].0,
                client_frames[2].1.clone(),
            )
            .unwrap();
        received.push(
            channel
                .receive(&mut client_stream, &server_frames[3].0, 1)
                .unwrap(),
        );
        drop(client_stream);
        let (server_got, metrics) = server.join().unwrap();
        (server_got, received, metrics)
    });

    let expected_client_bodies: Vec<Vec<u8>> = client_frames.into_iter().map(|(_, b)| b).collect();
    let expected_server_bodies: Vec<Vec<u8>> = server_frames.into_iter().map(|(_, b)| b).collect();
    assert_eq!(server_got, expected_client_bodies);
    assert_eq!(client_got, expected_server_bodies);
    assert_eq!(metrics.handshake_bytes.len(), 72);
    assert_eq!(metrics.frames, 4);
    assert!(metrics.max_io <= CHUNK_SIZE + 16);
}

#[test]
fn flipped_byte_in_any_frame_fails_authentication() {
    let w = wire();
    let p = peer("phone", 21);
    let k = *p.key().unwrap();
    let payloads = vec![
        (b"f0".to_vec(), vec![0x11; 64]),
        (b"f1".to_vec(), vec![0x22; 128]),
        (b"f2".to_vec(), vec![0x33; 32]),
    ];

    // Flip first byte of ciphertext and last byte of Poly1305 tag in each of the 3 frames.
    for (frame, body_len) in [(1, 64), (2, 128), (3, 32)] {
        for byte_offset in [0, body_len / 2, body_len + 15] {
            let (_, client, metrics) = send_frames(
                &w,
                &w,
                k,
                k,
                payloads.clone(),
                Fault::Flip { frame, byte_offset },
            );
            let error = client.unwrap_err();
            assert_eq!(
                error,
                Error::Hub("a transfer chunk failed authentication".into()),
                "frame {frame}, offset {byte_offset}"
            );
            assert!(metrics.frames >= frame);
            assert!(!format!("{error:?} {error}").contains(&p.key_hex));
        }
    }
}

#[test]
fn swapped_and_replayed_frames_are_refused() {
    let w = wire();
    let k = key(31);
    let same_aad_frames = vec![
        (b"same-aad".to_vec(), vec![0x44; 64]),
        (b"same-aad".to_vec(), vec![0x55; 64]),
        (b"same-aad".to_vec(), vec![0x66; 64]),
    ];

    // 1. Swapping frames 1 and 2 in transit fails authentication (nonce mismatch).
    let (_, swapped, _) = send_frames(&w, &w, k, k, same_aad_frames.clone(), Fault::SwapFirstTwo);
    assert_eq!(
        swapped.unwrap_err(),
        Error::Hub("a transfer chunk failed authentication".into())
    );

    // 2. Repeating frame 1 in frame 2's position is refused even with identical AAD and length.
    let (_, repeated, first_run) = send_frames(
        &w,
        &w,
        k,
        k,
        same_aad_frames.clone(),
        Fault::RepeatFirstAtSecond,
    );
    assert_eq!(
        repeated.unwrap_err(),
        Error::Hub("a transfer chunk failed authentication".into())
    );

    // 3. Replaying frame 1 from an earlier transfer (same key, same AAD, same plaintext) fails
    //    because each handshake uses fresh 256-bit salts and derives distinct session keys.
    let (_, replayed, second_run) = send_frames(
        &w,
        &w,
        k,
        k,
        same_aad_frames,
        Fault::Replay {
            frame: 1,
            saved: first_run.first_frame.clone(),
        },
    );
    assert_eq!(
        replayed.unwrap_err(),
        Error::Hub("a transfer chunk failed authentication".into())
    );
    assert_ne!(
        first_run.first_frame, second_run.first_frame,
        "fresh salts must produce distinct ciphertexts"
    );
}

#[test]
fn cut_mid_frame_returns_plain_hub_error() {
    let w = wire();
    let k = key(41);
    let frames = vec![
        (b"f0".to_vec(), vec![0x10; 1024]),
        (b"f1".to_vec(), vec![0x20; 1024]),
    ];
    let (served, pulled, metrics) = send_frames(&w, &w, k, k, frames, Fault::Cut(2));
    assert_hub(served);
    assert_hub(pulled);
    assert_eq!(metrics.frames, 2);
}

#[test]
fn wrong_pairing_key_fails_handshake_and_sends_no_frames() {
    let w = wire();
    let server_peer = peer("phone", 51);
    let wrong_peer = peer("phone", 99);
    let (served, pulled, metrics) = send_frames(
        &w,
        &w,
        *server_peer.key().unwrap(),
        *wrong_peer.key().unwrap(),
        vec![(b"secret".to_vec(), b"game bytes".to_vec())],
        Fault::None,
    );
    let server_err = served.unwrap_err();
    assert_eq!(
        server_err,
        Error::Hub("this device is not paired for this target".into())
    );
    let client_err = pulled.unwrap_err();
    assert!(matches!(client_err, Error::Hub(_)));
    // Server sent only tag (8) + server_salt (32) = 40 bytes; never server_proof, never any frame.
    assert_eq!(metrics.handshake_bytes.len(), 40);
    assert_eq!(metrics.frames, 0);
    for text in [
        format!("{server_err:?} {server_err}"),
        format!("{client_err:?} {client_err}"),
    ] {
        assert!(!text.contains(&server_peer.key_hex));
        assert!(!text.contains(&wrong_peer.key_hex));
    }
}

#[test]
fn unpaired_device_name_gets_nothing() {
    let dirs = HubDir::new();
    let hub_dir = dirs.side("hub");
    let dev_dir = dirs.side("device");
    remember(&hub_dir, peer("known-phone", 61));
    remember(&dev_dir, peer("my-hub", 61));

    let w = wire();
    let (server_stream, mut client_stream) = MemoryHubStream::pair();
    let (served, pulled, metrics) = thread::scope(|scope| {
        let w_s = w.clone();
        let server = scope.spawn(move || {
            let mut inspected = Inspect::new(server_stream, Fault::None);
            let res = handshake_hub_in(
                &mut inspected,
                &w_s,
                &hub_dir.peers(),
                "stranger",
                "android",
            );
            (res.map(|_| ()), inspected.metrics)
        });
        let client = handshake_device_in(
            &mut client_stream,
            &w,
            &dev_dir.peers(),
            "my-hub",
            "android",
        )
        .map(|_| ());
        drop(client_stream);
        let (served, metrics) = server.join().unwrap();
        (served, client, metrics)
    });

    assert_eq!(
        served.unwrap_err(),
        Error::Hub("this device is not paired".into())
    );
    assert_hub(pulled);
    assert!(
        metrics.handshake_bytes.is_empty(),
        "an unpaired name must be refused before any byte is written"
    );
    assert_eq!(metrics.frames, 0);
}

#[test]
fn rogue_server_wrong_proof_is_rejected_by_client() {
    use hmac::{Hmac, KeyInit as MacKeyInit, Mac};
    use sha2_hub::Sha256;

    let w = wire();
    let p = peer("my-hub", 65);
    let k = *p.key().unwrap();
    let (mut rogue_server, mut client_stream) = MemoryHubStream::pair();

    let client_err = thread::scope(|scope| {
        let tag = *w.tag();
        let label = w.label().to_string();
        let server = scope.spawn(move || {
            let server_salt = [0x37u8; 32];
            rogue_server.write_all(&tag).unwrap();
            rogue_server.write_all(&server_salt).unwrap();
            rogue_server.flush().unwrap();

            let mut client_salt = [0u8; 32];
            rogue_server.read_exact(&mut client_salt).unwrap();
            let mut client_proof = [0u8; 32];
            rogue_server.read_exact(&mut client_proof).unwrap();

            // Compute the real server proof and flip one bit so the client must verify every byte.
            let mut transcript = Vec::from(tag.as_slice());
            transcript.extend_from_slice(&server_salt);
            transcript.extend_from_slice(&client_salt);
            transcript.extend_from_slice(b"android");
            let mut mac = <Hmac<Sha256> as MacKeyInit>::new_from_slice(&k).unwrap();
            mac.update(label.as_bytes());
            mac.update(b"server-proof");
            mac.update(&transcript);
            let mut wrong_proof: [u8; 32] = mac.finalize().into_bytes().into();
            wrong_proof[31] ^= 1;

            rogue_server.write_all(&wrong_proof).unwrap();
            rogue_server.flush().unwrap();
            // Wait for the client to drop its half so the client sees the bad proof, not EOF.
            let mut eof = [0u8; 1];
            let _ = rogue_server.read(&mut eof);
        });

        let err = handshake(&mut client_stream, &w, &k, "android", false)
            .err()
            .unwrap();
        drop(client_stream);
        server.join().unwrap();
        err
    });

    assert_eq!(
        client_err,
        Error::Hub("this device is not paired for this target".into())
    );
    assert!(!format!("{client_err:?} {client_err}").contains(&p.key_hex));
}

#[test]
fn unpaired_hub_name_refuses_device_handshake_before_touching_stream() {
    let dirs = HubDir::new();
    let populated_dir = dirs.side("device-populated");
    let empty_dir = dirs.side("device-empty");
    remember(&populated_dir, peer("known-hub", 67));

    let w = wire();
    for dir in [&populated_dir, &empty_dir] {
        let (server_end, client_end) = MemoryHubStream::pair();
        drop(server_end);
        let mut inspected = Inspect::new(client_end, Fault::None);
        let err = handshake_device_in(&mut inspected, &w, &dir.peers(), "unknown-hub", "android")
            .err()
            .unwrap();
        assert_eq!(err, Error::Hub("this device is not paired".into()));
        assert_eq!(
            inspected.metrics.max_io, 0,
            "an unpaired hub name must be refused before any stream I/O"
        );
    }
}

#[test]
fn paired_devices_key_under_another_name_fails() {
    let dirs = HubDir::new();
    let hub_dir = dirs.side("hub");
    let device_a_dir = dirs.side("device-a");
    let device_b_dir = dirs.side("device-b");

    // Hub paired separately with device-a (key 71) and device-b (key 72).
    remember(&hub_dir, peer("device-a", 71));
    remember(&hub_dir, peer("device-b", 72));
    remember(&device_a_dir, peer("my-hub", 71));
    remember(&device_b_dir, peer("my-hub", 72));

    let w = wire();

    // Device A claims to be "device-b" while authenticating with device A's own key: must fail.
    let (server_stream, mut client_stream) = MemoryHubStream::pair();
    let (served, pulled, metrics) = thread::scope(|scope| {
        let w_s = w.clone();
        let hub_dir_ref = &hub_dir;
        let server = scope.spawn(move || {
            let mut inspected = Inspect::new(server_stream, Fault::None);
            let res = handshake_hub_in(
                &mut inspected,
                &w_s,
                &hub_dir_ref.peers(),
                "device-b",
                "android",
            );
            (res.map(|_| ()), inspected.metrics)
        });
        let client = handshake_device_in(
            &mut client_stream,
            &w,
            &device_a_dir.peers(),
            "my-hub",
            "android",
        )
        .map(|_| ());
        drop(client_stream);
        let (served, metrics) = server.join().unwrap();
        (served, client, metrics)
    });
    assert_eq!(
        served.unwrap_err(),
        Error::Hub("this device is not paired for this target".into())
    );
    assert_hub(pulled);
    assert_eq!(metrics.handshake_bytes.len(), 40);
    assert_eq!(metrics.frames, 0);

    // Under their own names, both device-a and device-b succeed.
    for (name, dir) in [("device-a", &device_a_dir), ("device-b", &device_b_dir)] {
        let (mut s, mut c) = MemoryHubStream::pair();
        let got = thread::scope(|scope| {
            let w_s = w.clone();
            let hub_dir_ref = &hub_dir;
            let server = scope.spawn(move || {
                let mut ch =
                    handshake_hub_in(&mut s, &w_s, &hub_dir_ref.peers(), name, "android").unwrap();
                ch.send(&mut s, b"ok", name.as_bytes().to_vec()).unwrap();
            });
            let mut ch =
                handshake_device_in(&mut c, &w, &dir.peers(), "my-hub", "android").unwrap();
            let msg = ch.receive(&mut c, b"ok", 64).unwrap();
            server.join().unwrap();
            msg
        });
        assert_eq!(got, name.as_bytes());
    }
}

#[test]
fn two_apps_wires_cannot_talk() {
    let k = key(81);
    let frames = vec![(b"hello".to_vec(), b"payload".to_vec())];

    // 1. Two apps under save-relay (same SRLYHUB1 tag, different app labels) fail verification.
    let app_a = ChannelWire::for_app("app-a");
    let app_b = ChannelWire::for_app("app-b");
    let (served, pulled, metrics) = send_frames(&app_a, &app_b, k, k, frames.clone(), Fault::None);
    assert_eq!(
        served.unwrap_err(),
        Error::Hub("this device is not paired for this target".into())
    );
    assert_hub(pulled);
    assert_eq!(metrics.handshake_bytes.len(), 40);
    assert_eq!(metrics.frames, 0);

    // 2. Different 8-byte wire tags (save-relay default vs ACNH's tag): client refuses immediately.
    let (served, pulled, metrics) = send_frames(&acnh_wire(), &app_a, k, k, frames, Fault::None);
    assert_hub(served);
    assert_eq!(
        pulled.unwrap_err(),
        Error::Hub("unsupported hub transfer protocol".into())
    );
    assert_eq!(metrics.frames, 0);
}

#[test]
fn acnh_values_wire_produces_acnh_tag_and_matches_wire_layout() {
    use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, KeyInit as AeadKeyInit, Nonce};
    use hmac::{Hmac, KeyInit as MacKeyInit, Mac};
    use sha2_hub::Sha256;

    let w = acnh_wire();
    let k = key(91);
    let frames = vec![
        (b"manifest/v1".to_vec(), b"bundle text".to_vec()),
        (b"chunk/v1/0".to_vec(), vec![0xcd; 256]),
    ];

    let (served, pulled, metrics) = send_frames(&w, &w, k, k, frames.clone(), Fault::None);
    served.unwrap();
    let received = pulled.unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0], frames[0].1);
    assert_eq!(received[1], frames[1].1);

    // Wire starts with ACNH's exact 8-byte tag, followed by 32-byte server salt and 32-byte
    // server proof (72 bytes total before frame 1).
    assert_eq!(metrics.handshake_bytes.len(), 72);
    assert_eq!(&metrics.handshake_bytes[..8], b"ACNHHUB1");
    assert_eq!(metrics.frames, 2);
    // First ciphertext frame length is plaintext length + 16-byte Poly1305 tag.
    assert_eq!(metrics.first_frame.len(), frames[0].1.len() + 16);

    // Independently speak ACNH's exact raw wire protocol on the server end and verify the client
    // side of `handshake` + `Channel` interoperates byte for byte.
    let (mut raw_server, mut client_stream) = MemoryHubStream::pair();
    let acnh_hmac = |role: &[u8], data: &[u8]| -> [u8; 32] {
        let mut mac = <Hmac<Sha256> as MacKeyInit>::new_from_slice(&k).unwrap();
        mac.update(b"acnh-universal/hub/transfer/v1/");
        mac.update(role);
        mac.update(data);
        mac.finalize().into_bytes().into()
    };
    let server_salt = [0x42u8; 32];
    let aad = b"manifest/v1";
    let plaintext = b"exact acnh wire payload";
    let client_aad = b"request/v1";
    let client_plaintext = b"exact acnh client payload";

    let (got_from_server, got_from_client) = thread::scope(|scope| {
        let server = scope.spawn(move || {
            raw_server.write_all(b"ACNHHUB1").unwrap();
            raw_server.write_all(&server_salt).unwrap();
            raw_server.flush().unwrap();

            let mut client_salt = [0u8; 32];
            raw_server.read_exact(&mut client_salt).unwrap();
            let mut client_proof = [0u8; 32];
            raw_server.read_exact(&mut client_proof).unwrap();

            let mut transcript = Vec::from(b"ACNHHUB1".as_slice());
            transcript.extend_from_slice(&server_salt);
            transcript.extend_from_slice(&client_salt);
            transcript.extend_from_slice(b"mac");

            assert_eq!(client_proof, acnh_hmac(b"client-proof", &transcript));

            let server_proof = acnh_hmac(b"server-proof", &transcript);
            raw_server.write_all(&server_proof).unwrap();
            raw_server.flush().unwrap();

            let server_key = acnh_hmac(b"server-key", &transcript);
            let server_cipher = ChaCha20Poly1305::new_from_slice(&server_key).unwrap();
            let mut buf = plaintext.to_vec();
            server_cipher
                .encrypt_in_place(&Nonce::from([0u8; 12]), aad, &mut buf)
                .unwrap();
            raw_server
                .write_all(&(buf.len() as u32).to_be_bytes())
                .unwrap();
            raw_server.write_all(&buf).unwrap();
            raw_server.flush().unwrap();

            // Also verify the client's outbound frame opens under ACNH's `client-key`.
            let mut len_bytes = [0u8; 4];
            raw_server.read_exact(&mut len_bytes).unwrap();
            let mut frame = vec![0u8; u32::from_be_bytes(len_bytes) as usize];
            raw_server.read_exact(&mut frame).unwrap();
            let client_key = acnh_hmac(b"client-key", &transcript);
            let client_cipher = ChaCha20Poly1305::new_from_slice(&client_key).unwrap();
            client_cipher
                .decrypt_in_place(&Nonce::from([0u8; 12]), client_aad, &mut frame)
                .unwrap();
            frame
        });

        let mut ch = handshake(&mut client_stream, &w, &k, "mac", false).unwrap();
        let received = ch.receive(&mut client_stream, aad, 64).unwrap();
        ch.send(&mut client_stream, client_aad, client_plaintext.to_vec())
            .unwrap();
        let from_client = server.join().unwrap();
        (received, from_client)
    });
    assert_eq!(got_from_server, plaintext);
    assert_eq!(got_from_client, client_plaintext);
}

#[test]
fn only_a_device_that_proves_the_key_gets_the_long_transfer_timeout() {
    let wire = wire();
    let short = Duration::from_secs(5);
    for (client_key, expected) in [(key(1), IO_TIMEOUT), (key(2), short)] {
        let (mut server, mut client) = MemoryHubStream::pair();
        server.set_read_timeout(Some(short)).unwrap();
        server.set_write_timeout(Some(short)).unwrap();
        thread::scope(|scope| {
            let device = wire.clone();
            scope.spawn(move || {
                let _ = handshake(&mut client, &device, &client_key, "linux", false);
            });
            let done = handshake(&mut server, &wire, &key(1), "linux", true);
            assert_eq!(done.is_ok(), expected == IO_TIMEOUT);
            assert_eq!(server.write_timeout().unwrap(), Some(expected));
            if done.is_ok() {
                assert_eq!(server.read_timeout().unwrap(), Some(expected));
            }
            drop(server);
        });
    }
}
