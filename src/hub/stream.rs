// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8: crates/core/src/hub.rs (`Transport`,
// `IO_TIMEOUT`, `TcpTransport`, `MemoryTransport`, and their tests in hub/tests.rs), itself
// adapted from iannitram/totk-universal at 80148e16. See NOTICE. Renamed: `Transport` is
// `Stream` here, since `http::Transport` is another thing in this crate.
//! The byte stream every hub protocol runs over: TCP on the home network, or an in-memory pair
//! in tests.

use super::net::{check_home, connect_home};
use super::service::REQUEST_TIMEOUT;
use crate::error::Result;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

/// A byte stream to a peer.
pub trait Stream: Read + Write {
    /// Limit how long one read may wait (`None`: no limit). A read that waits longer fails with
    /// `TimedOut` or `WouldBlock` and loses nothing, so pairing can read in short steps and still
    /// see the owner's answer. A stream that cannot time out keeps this default, which does
    /// nothing.
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        let _ = timeout;
        Ok(())
    }

    /// Limit how long one write may wait (`None`: no limit). A stream that cannot time out keeps
    /// this default, which does nothing.
    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        let _ = timeout;
        Ok(())
    }

    /// Whether [`set_read_timeout`](Stream::set_read_timeout) really limits a read. A protocol
    /// that watches the other side while it waits for something else reads only when this is
    /// true (pairing version 3, #542); a stream that wraps another one forwards it.
    fn can_time_out(&self) -> bool {
        false
    }

    /// The current read timeout on this stream, when the stream reports it.
    fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(None)
    }

    /// The current write timeout on this stream, when the stream reports it.
    fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(None)
    }

    /// Apply the long transfer settings (`IO_TIMEOUT` for both read and write, plus any transport
    /// tuning such as TCP_NODELAY) before running a bulk transfer.
    fn configure_transfer(&mut self) -> io::Result<()> {
        self.set_read_timeout(Some(IO_TIMEOUT))?;
        self.set_write_timeout(Some(IO_TIMEOUT))
    }
}

/// The longest a single read or write may stall before the peer counts as gone. Five minutes,
/// not less: a device hashes what it already has before it sends its have-list, and a shorter
/// limit would cut more pulls of large builds on slow disks there (`files::pull_hub` then has to
/// connect again).
pub const IO_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// One deadline for a message an unauthenticated peer sends, however many reads it takes: a
/// read timeout alone starts again with every byte, so a slow sender could hold a connection for
/// hours. The time allowed is the stream's read timeout when the deadline starts
/// (`REQUEST_TIMEOUT` when it has none).
pub(crate) struct Deadline {
    at: Instant,
    previous: Option<Duration>,
}

impl Deadline {
    pub(crate) fn start(stream: &dyn Stream) -> io::Result<Deadline> {
        let previous = stream.read_timeout()?;
        Ok(Deadline {
            at: Instant::now() + previous.unwrap_or(REQUEST_TIMEOUT),
            previous,
        })
    }

    /// `read_exact` that fails with `TimedOut` or `WouldBlock` once the deadline passes.
    pub(crate) fn read_exact(&self, stream: &mut dyn Stream, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let left = self.at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            stream.set_read_timeout(Some(left))?;
            match stream.read(buf) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(read) => buf = &mut buf[read..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Give the stream back the read timeout it had.
    pub(crate) fn end(self, stream: &mut dyn Stream) -> io::Result<()> {
        stream.set_read_timeout(self.previous)
    }
}

/// How long a connect may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A TCP stream whose peer is on the home network (`net::is_home_network`), checked before it
/// connects or before an accepted connection is used. Every read and write has `IO_TIMEOUT`, so
/// a silent peer cannot hang the other end.
#[derive(Debug)]
pub struct TcpHubStream {
    stream: TcpStream,
    written: u64,
}

impl TcpHubStream {
    /// Connect to `addr`; a peer outside the home network is `Error::Hub`, refused before a
    /// connection is opened.
    pub fn connect(addr: SocketAddr) -> Result<TcpHubStream> {
        connect_home(addr, |addr| {
            let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
            Self::configure(&stream)?;
            Ok(TcpHubStream { stream, written: 0 })
        })
    }

    /// Wrap an accepted connection, only when its peer is on the home network.
    pub fn from_stream(stream: TcpStream) -> Result<TcpHubStream> {
        check_home(stream.peer_addr()?.ip())?;
        Self::configure(&stream)?;
        Ok(TcpHubStream { stream, written: 0 })
    }

    fn configure(stream: &TcpStream) -> io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))
    }

    /// Bytes written to the peer so far on this connection.
    pub fn bytes_written(&self) -> u64 {
        self.written
    }

    /// The peer's address.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.stream.peer_addr()
    }
}

impl Read for TcpHubStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for TcpHubStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.stream.write(buf)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Stream for TcpHubStream {
    fn can_time_out(&self) -> bool {
        true
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }

    fn read_timeout(&self) -> io::Result<Option<Duration>> {
        self.stream.read_timeout()
    }

    fn write_timeout(&self) -> io::Result<Option<Duration>> {
        self.stream.write_timeout()
    }

    fn configure_transfer(&mut self) -> io::Result<()> {
        Self::configure(&self.stream)
    }
}

/// One end of a blocking, full-duplex in-memory byte stream, for hub protocol tests. A read
/// after the other end is dropped (and everything it sent was read) is end of file; a write to
/// a dropped end is `BrokenPipe`.
#[derive(Debug)]
pub struct MemoryHubStream {
    sender: Sender<Vec<u8>>,
    receiver: Receiver<Vec<u8>>,
    pending: VecDeque<u8>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

impl MemoryHubStream {
    /// Two connected ends: what one writes, the other reads.
    pub fn pair() -> (MemoryHubStream, MemoryHubStream) {
        let (a_tx, a_rx) = mpsc::channel();
        let (b_tx, b_rx) = mpsc::channel();
        let end = |sender, receiver| MemoryHubStream {
            sender,
            receiver,
            pending: VecDeque::new(),
            read_timeout: None,
            write_timeout: None,
        };
        (end(a_tx, b_rx), end(b_tx, a_rx))
    }
}

impl Read for MemoryHubStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pending.is_empty() {
            let received = match self.read_timeout {
                Some(timeout) => self
                    .receiver
                    .recv_timeout(timeout)
                    .map_err(|error| match error {
                        mpsc::RecvTimeoutError::Timeout => Some(io::ErrorKind::TimedOut),
                        mpsc::RecvTimeoutError::Disconnected => None,
                    }),
                None => self.receiver.recv().map_err(|_| None),
            };
            match received {
                Ok(bytes) => self.pending.extend(bytes),
                Err(Some(kind)) => return Err(kind.into()),
                Err(None) => return Ok(0),
            }
        }
        self.pending.read(buf)
    }
}

impl Write for MemoryHubStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !buf.is_empty() {
            self.sender
                .send(buf.to_vec())
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stream for MemoryHubStream {
    fn can_time_out(&self) -> bool {
        true
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.read_timeout = timeout;
        Ok(())
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.write_timeout = timeout;
        Ok(())
    }

    fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.read_timeout)
    }

    fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.write_timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use std::net::TcpListener;

    #[test]
    fn tcp_streams_set_io_timeouts_on_both_ends() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpHubStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let server = TcpHubStream::from_stream(accepted).unwrap();
        for end in [&client.stream, &server.stream] {
            assert_eq!(end.read_timeout().unwrap(), Some(IO_TIMEOUT));
            assert_eq!(end.write_timeout().unwrap(), Some(IO_TIMEOUT));
            assert!(end.nodelay().unwrap());
        }
    }

    #[test]
    fn tcp_streams_carry_bytes_and_count_what_they_wrote() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpHubStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let mut server = TcpHubStream::from_stream(accepted).unwrap();
        client.write_all(b"hello hub").unwrap();
        client.flush().unwrap();
        assert_eq!(client.bytes_written(), 9);
        let mut got = [0u8; 9];
        server.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"hello hub");
        assert_eq!(server.bytes_written(), 0);
        assert!(server.peer_addr().unwrap().ip().is_loopback());
    }

    #[test]
    fn a_tcp_read_timeout_can_be_shortened_and_loses_nothing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpHubStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let mut server = TcpHubStream::from_stream(accepted).unwrap();
        Stream::set_read_timeout(&mut server, Some(Duration::from_millis(20))).unwrap();
        let mut byte = [0u8; 1];
        let error = server.read(&mut byte).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ),
            "{error:?}"
        );
        client.write_all(b"x").unwrap();
        server.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
    }

    #[test]
    fn a_public_address_is_refused_without_a_connection() {
        // 192.0.2.1 is TEST-NET-1: never routed, and not a home address.
        let error = TcpHubStream::connect("192.0.2.1:9".parse().unwrap()).unwrap_err();
        assert!(matches!(error, Error::Hub(_)), "{error:?}");
        assert_eq!(error.code(), "hub");
    }

    #[test]
    fn memory_streams_are_full_duplex_and_end_when_dropped() {
        let (mut a, mut b) = MemoryHubStream::pair();
        a.write_all(b"ping").unwrap();
        b.write_all(b"pong").unwrap();
        let mut got = [0u8; 4];
        b.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping");
        a.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"pong");
        a.write_all(b"last").unwrap();
        drop(a);
        let mut rest = Vec::new();
        b.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"last");
        let error = b.write_all(b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_memory_read_times_out_and_loses_nothing() {
        let (mut a, mut b) = MemoryHubStream::pair();
        Stream::set_read_timeout(&mut b, Some(Duration::from_millis(10))).unwrap();
        assert_eq!(b.read_timeout().unwrap(), Some(Duration::from_millis(10)));
        Stream::set_write_timeout(&mut b, Some(Duration::from_secs(2))).unwrap();
        assert_eq!(b.write_timeout().unwrap(), Some(Duration::from_secs(2)));
        let mut byte = [0u8; 1];
        assert_eq!(
            b.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        a.write_all(b"late").unwrap();
        let mut got = [0u8; 4];
        b.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"late");
        assert_eq!(b.read(&mut []).unwrap(), 0, "an empty read reads nothing");
        b.configure_transfer().unwrap();
        assert_eq!(b.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert_eq!(b.write_timeout().unwrap(), Some(IO_TIMEOUT));
    }
}
