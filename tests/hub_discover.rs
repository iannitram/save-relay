// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): crates/core/tests/hub_discover.rs
// 79-110 and 147-170, itself adapted from iannitram/totk-universal at
// 80148e16e60b5ca5d34ca87d3ef3360567490352. See NOTICE. The pairing half (112-144) belongs to
// the pairing piece; the two-apps test is this port's own.
//! mDNS announce and discover for the hub (#498): one service, filtered by app id, home-network
//! addresses only.
#![cfg(feature = "hub")]

use save_relay::gamefiles::HostOs;
use save_relay::hub::{announce, discover};

#[test]
fn zero_wait_does_not_start_mdns() {
    assert!(discover("game-one", 0).unwrap().is_empty());
}

#[test]
fn a_bad_app_id_is_refused_before_mdns_starts() {
    assert_eq!(discover("", 100).unwrap_err().code(), "hub");
    let lo = ["127.0.0.1".parse().unwrap()];
    let result = announce(
        "",
        "x",
        "x.local.",
        "desk",
        &[HostOs::Linux],
        &lo,
        1234,
        None,
    );
    assert!(matches!(result, Err(error) if error.code() == "hub"));
}

#[test]
fn announcement_rejects_public_and_unspecified_addresses_before_starting_mdns() {
    let linux = [HostOs::Linux];
    for address in ["8.8.8.8", "2001:4860:4860::8888", "0.0.0.0", "::"] {
        let result = announce(
            "game-one",
            "test",
            "test.local.",
            "desk",
            &linux,
            &[address.parse().unwrap()],
            1234,
            None,
        );
        assert!(
            matches!(result, Err(error) if error.code() == "hub"),
            "{address}"
        );
    }
    let lo = ["127.0.0.1".parse().unwrap()];
    let announce_with = |hostname: &str, hub: &str, targets: &[HostOs], addresses, port| {
        announce(
            "game-one", "test", hostname, hub, targets, addresses, port, None,
        )
    };
    assert!(announce_with("test.local.", "desk", &linux, &[], 1234).is_err());
    assert!(announce_with("test.local.", "desk", &linux, &lo, 0).is_err());
    assert!(announce_with("test.example.", "desk", &linux, &lo, 1234).is_err());
    assert!(announce_with("test.local.", "", &linux, &lo, 1234).is_err());
    assert!(announce_with("test.local.", "desk", &[], &lo, 1234).is_err());
    let public = Some("8.8.8.8:1234".parse().unwrap());
    let result = announce(
        "game-one",
        "test",
        "test.local.",
        "desk",
        &linux,
        &lo,
        1234,
        public,
    );
    assert!(result.is_err());
}

// Only Linux CI may send multicast: macOS must never prompt for Local Network access.
#[cfg(target_os = "linux")]
#[test]
fn discovers_a_fake_hub_on_loopback() {
    use save_relay::hub::{is_home_network, TcpHubStream};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let instance = format!("hub-discover-{}", addr.port());
    let hostname = format!("{instance}.local.");
    let _announcement = announce(
        "game-loopback",
        &instance,
        &hostname,
        "strix-halo",
        &[HostOs::Linux, HostOs::Android],
        &[addr.ip()],
        addr.port(),
        Some("100.101.102.103:4433".parse().unwrap()),
    )
    .unwrap();
    let found = discover("game-loopback", 5000).unwrap();
    assert!(found.iter().all(|hub| is_home_network(hub.addr)));
    let endpoint = found
        .iter()
        .find(|hub| hub.hub == "strix-halo" && (hub.addr, hub.port) == (addr.ip(), addr.port()))
        .expect("the advertised loopback hub was not discovered");
    assert_eq!(endpoint.targets, [HostOs::Linux, HostOs::Android]);

    // The discovered endpoint is a usable home-network TCP address.
    let worker = std::thread::spawn(move || listener.accept().map(|_| ()));
    drop(TcpHubStream::connect((endpoint.addr, endpoint.port).into()).unwrap());
    worker.join().unwrap().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn two_hubs_for_two_apps_are_each_found_only_by_their_own_app() {
    use std::net::TcpListener;

    let listeners = [
        TcpListener::bind("127.0.0.1:0").unwrap(),
        TcpListener::bind("127.0.0.1:0").unwrap(),
    ];
    let ports: Vec<u16> = listeners
        .iter()
        .map(|l| l.local_addr().unwrap().port())
        .collect();
    let apps = ["game-alpha", "game-beta"];
    let _announcements: Vec<_> = apps
        .iter()
        .zip(&ports)
        .map(|(app, port)| {
            let instance = format!("hub-{app}-{port}");
            announce(
                app,
                &instance,
                &format!("{instance}.local."),
                &format!("hub-{app}"),
                &[HostOs::Linux],
                &["127.0.0.1".parse().unwrap()],
                *port,
                None,
            )
            .unwrap()
        })
        .collect();
    for (app, port) in apps.iter().zip(&ports) {
        let found = discover(app, 5000).unwrap();
        assert!(
            found
                .iter()
                .any(|hub| hub.port == *port && hub.hub == format!("hub-{app}")),
            "{app}: {found:?}"
        );
        assert!(
            found.iter().all(|hub| hub.hub == format!("hub-{app}")),
            "{app} saw another app's hub: {found:?}"
        );
    }
}
