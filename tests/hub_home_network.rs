#![cfg(feature = "hub")]
// Ported from iannitram/ACNH-Universal at 5d403cb8, crates/core/tests/hub_home_network.rs (MIT;
// see NOTICE): the home-network check (#433), range edges included.
use save_relay::hub::is_home_network;
use std::net::IpAddr;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

#[test]
fn ipv4_private_ranges_are_home() {
    for s in [
        "127.0.0.1",
        "127.255.255.255",
        "10.0.0.0",
        "10.255.255.255",
        "172.16.0.0",
        "172.31.255.255",
        "192.168.0.0",
        "192.168.255.255",
        "169.254.0.0",
        "169.254.255.255",
    ] {
        assert!(is_home_network(ip(s)), "{s}");
    }
}

#[test]
fn tailnet_addresses_are_home() {
    // 100.64.0.0/10 is the range a tailnet's IPv4 addresses come from (owner ruling on #358,
    // 2026-12-01: "Yes. Home or tailnet"); its IPv6 prefix fd7a:115c:a1e0::/48 is in fc00::/7.
    for s in [
        "100.64.0.0",
        "100.100.100.100",
        "100.127.255.255",
        "fd7a:115c:a1e0::1",
        "fd7a:115c:a1e0:ab12:4843:cd96:6200:1",
    ] {
        assert!(is_home_network(ip(s)), "{s}");
    }
}

#[test]
fn just_outside_the_tailnet_range_is_not_home() {
    for s in ["100.63.255.255", "100.128.0.0", "100.0.0.1", "101.64.0.0"] {
        assert!(!is_home_network(ip(s)), "{s}");
    }
}

#[test]
fn ipv4_just_outside_the_ranges_is_not_home() {
    for s in [
        "0.0.0.0",
        "8.8.8.8",
        "9.255.255.255",
        "11.0.0.0",
        "126.255.255.255",
        "128.0.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "192.167.255.255",
        "192.169.0.0",
        "169.253.255.255",
        "169.255.0.0",
        "255.255.255.255",
    ] {
        assert!(!is_home_network(ip(s)), "{s}");
    }
}

#[test]
fn ipv6_loopback_unique_local_and_link_local_are_home() {
    for s in [
        "::1",
        "fc00::",
        "fd12:3456::1",
        "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "fe80::",
        "fe80::1",
        "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    ] {
        assert!(is_home_network(ip(s)), "{s}");
    }
}

#[test]
fn ipv6_just_outside_the_ranges_is_not_home() {
    for s in [
        "::",
        "::2",
        "1::1",
        "2001:4860:4860::8888",
        "fbff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "fe00::",
        "fe7f:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "fec0::",
        "ff02::1",
    ] {
        assert!(!is_home_network(ip(s)), "{s}");
    }
}
