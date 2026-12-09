// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8: crates/core/src/hub.rs (`is_home_network`,
// `check_home`, `connect_home`) and crates/core/src/hub/host.rs (`local_home_address`,
// `local_tailnet_address`, `pick_listen_addresses`, with their tests). See NOTICE.
//! Which addresses are the home network. The hub works by address, never by name: a caller
//! resolves a name (a tailnet's MagicDNS name, say) before it asks.

use crate::error::{Error, Result};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// True for loopback, 10/8, 172.16/12, 192.168/16, 169.254/16, 100.64/10 (the CGNAT range every
/// tailnet address is in), IPv6 loopback, fc00::/7 (a tailnet's IPv6 addresses,
/// fd7a:115c:a1e0::/48, are in it) and fe80::/10; false for anything else, an IPv4-mapped IPv6
/// address included. Every hub connection checks it first.
pub fn is_home_network(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => {
            let octets = addr.octets();
            addr.is_loopback()
                || octets[0] == 10
                || (octets[0] == 172 && (16..=31).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 168)
                || (octets[0] == 169 && octets[1] == 254)
                || is_tailnet_v4(octets)
        }
        IpAddr::V6(addr) => {
            let octets = addr.octets();
            addr.is_loopback()
                || octets[0] & 0xfe == 0xfc
                || (octets[0] == 0xfe && octets[1] & 0xc0 == 0x80)
        }
    }
}

/// 100.64.0.0/10, where a tailnet's IPv4 addresses come from.
fn is_tailnet_v4(octets: [u8; 4]) -> bool {
    octets[0] == 100 && octets[1] & 0xc0 == 0x40
}

/// `Ok` when `addr` is on the home network, else `Error::Hub` naming the address.
pub(crate) fn check_home(addr: IpAddr) -> Result<()> {
    if is_home_network(addr) {
        Ok(())
    } else {
        Err(Error::Hub(format!(
            "peer address {addr} is outside the home network"
        )))
    }
}

/// Run `connect` only when `addr` is on the home network: a public address is refused before
/// anything is opened or sent.
pub(crate) fn connect_home<T>(
    addr: SocketAddr,
    connect: impl FnOnce(SocketAddr) -> io::Result<T>,
) -> Result<T> {
    check_home(addr.ip())?;
    Ok(connect(addr)?)
}

/// This device's address on the home network, if it has one: the local address of the route to
/// a private address. Nothing is sent (a UDP `connect` only picks the route). `None` when the
/// route's address is not on the home network, or is loopback. The probe is 10.255.255.254, not
/// the source's 10.255.255.255: that is the broadcast address of a 10/8 network, and a UDP `connect`
/// to a broadcast address is refused without `SO_BROADCAST`, so a LAN on 10.x/8 found nothing.
pub fn local_home_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(10, 255, 255, 254), 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (is_home_network(ip) && !ip.is_loopback()).then_some(ip)
}

/// This device's address on the owner's tailnet, if it has one: the local address of the route to
/// the tailnet's service address, 100.100.100.100 (nothing is sent). Only an address in
/// 100.64.0.0/10 that differs from `local_home_address` counts.
pub fn local_tailnet_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket
        .connect((Ipv4Addr::new(100, 100, 100, 100), 9))
        .ok()?;
    let ip = socket.local_addr().ok()?.ip();
    let IpAddr::V4(addr) = ip else {
        return None;
    };
    (is_tailnet_v4(addr.octets()) && Some(ip) != local_home_address()).then_some(ip)
}

/// The addresses a hub listens on: the home-network ones among `lan` and `tailnet`, LAN first,
/// each once. Loopback, unspecified and public addresses are dropped.
pub fn pick_listen_addresses(lan: Option<IpAddr>, tailnet: Option<IpAddr>) -> Vec<IpAddr> {
    let usable =
        |addr: &IpAddr| is_home_network(*addr) && !addr.is_loopback() && !addr.is_unspecified();
    let mut addresses = Vec::new();
    for addr in lan.into_iter().chain(tailnet) {
        if usable(&addr) && !addresses.contains(&addr) {
            addresses.push(addr);
        }
    }
    addresses
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::MemoryHubStream;
    use std::io::{Read, Write};

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn a_public_peer_is_refused_before_connecting_or_sending() {
        for address in ["8.8.8.8", "2001:4860:4860::8888", "::ffff:8.8.8.8"] {
            let (mut sender, mut receiver) = MemoryHubStream::pair();
            let mut connected = false;
            let result = connect_home(SocketAddr::new(ip(address), 5353), |_| {
                connected = true;
                sender.write_all(b"must never be sent")?;
                Ok(())
            });
            match result {
                Err(Error::Hub(message)) => assert!(message.contains(address), "{message}"),
                other => panic!("{address}: {other:?}"),
            }
            assert!(!connected);
            drop(sender);
            let mut bytes = Vec::new();
            receiver.read_to_end(&mut bytes).unwrap();
            assert!(bytes.is_empty());
        }
    }

    #[test]
    fn an_ipv4_mapped_address_is_never_home_even_when_private() {
        // `is_home_network` judges an IPv6 address as IPv6: a mapped private IPv4 address is in
        // none of the IPv6 home ranges. A peer that shows up that way is refused, never waved
        // through as the IPv4 address it maps.
        for address in [
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:172.16.0.1",
            "::ffff:192.168.1.1",
            "::ffff:169.254.1.1",
            "::ffff:100.64.0.1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_home_network(ip(address)), "{address}");
        }
    }

    #[test]
    fn a_home_peer_is_connected() {
        let result = connect_home(SocketAddr::new(ip("192.168.1.20"), 1), |addr| {
            Ok(addr.port())
        });
        assert_eq!(result.unwrap(), 1);
    }

    #[test]
    fn lan_only() {
        assert_eq!(
            pick_listen_addresses(Some(ip("192.168.1.20")), None),
            [ip("192.168.1.20")]
        );
    }

    #[test]
    fn lan_and_tailnet_keep_the_lan_first() {
        assert_eq!(
            pick_listen_addresses(Some(ip("192.168.1.20")), Some(ip("100.101.102.103"))),
            [ip("192.168.1.20"), ip("100.101.102.103")]
        );
    }

    #[test]
    fn tailnet_only() {
        assert_eq!(
            pick_listen_addresses(None, Some(ip("100.101.102.103"))),
            [ip("100.101.102.103")]
        );
    }

    #[test]
    fn public_addresses_are_refused() {
        assert!(pick_listen_addresses(Some(ip("8.8.8.8")), None).is_empty());
        assert!(pick_listen_addresses(None, Some(ip("2001:4860::1"))).is_empty());
        assert_eq!(
            pick_listen_addresses(Some(ip("192.168.1.20")), Some(ip("8.8.8.8"))),
            [ip("192.168.1.20")]
        );
    }

    #[test]
    fn loopback_and_unspecified_are_refused() {
        for address in ["127.0.0.1", "::1", "0.0.0.0", "::"] {
            let address = ip(address);
            assert!(pick_listen_addresses(Some(address), None).is_empty());
            assert!(pick_listen_addresses(None, Some(address)).is_empty());
        }
    }

    #[test]
    fn duplicates_are_removed() {
        let lan = ip("192.168.1.20");
        assert_eq!(pick_listen_addresses(Some(lan), Some(lan)), [lan]);
        let tailnet = ip("100.101.102.103");
        assert_eq!(
            pick_listen_addresses(Some(lan), Some(tailnet)),
            [lan, tailnet]
        );
    }

    #[test]
    fn this_devices_addresses_are_home_addresses_when_found() {
        // Whatever network the test machine is on: an answer is never loopback or public.
        if let Some(addr) = local_home_address() {
            assert!(is_home_network(addr) && !addr.is_loopback(), "{addr}");
        }
        if let Some(addr) = local_tailnet_address() {
            assert!(
                matches!(addr, IpAddr::V4(v4) if is_tailnet_v4(v4.octets())),
                "{addr}"
            );
            assert_ne!(Some(addr), local_home_address());
        }
    }
}
