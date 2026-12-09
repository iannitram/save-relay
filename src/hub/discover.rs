// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): crates/core/src/hub.rs 31-41 and
// 254-414 (`SERVICE`, `Found`, `Announcement`, `announce`, `discover`, `mdns_error`,
// `DiscoveryDaemon`, `resolved_hubs`) and crates/core/src/hub/tests.rs 34-64 (TXT filtering),
// which adapted the discovery from iannitram/totk-universal at
// 80148e16e60b5ca5d34ca87d3ef3360567490352 (crates/core/src/hub.rs 27-285). See NOTICE.
// Changed here: one service for every app, with the app id, a free-text hub name and
// `HostOs` targets in the TXT record, in place of a game-specific hub list.
//! Finding a hub on the home network over mDNS (DNS-SD), for any app (#498). Every hub
//! announces the one service `SERVICE`; its TXT record names the app it serves (`app`), the hub
//! (`hub`), the systems it prepares games for (`targets`) and, optionally, its tailnet address
//! (`tailnet`). A device browses for `SERVICE` and keeps only its own app's hubs. Only
//! home-network addresses (`net::is_home_network`) are announced or returned; multicast stays on
//! the local network.
//!
//! Android: receiving multicast needs a `WifiManager.MulticastLock` held by the app while it
//! browses. That belongs to the Kotlin side of the hub (its own piece), not to this crate.

use super::net::{check_home, is_home_network};
use crate::error::{Error, Result};
use crate::gamefiles::manifest::check_app_id;
use crate::gamefiles::HostOs;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// The mDNS service every hub announces (11 bytes of name, inside DNS-SD's 15). An app id of up
/// to 128 characters cannot fit in a service name, so it rides in the TXT record instead.
pub const SERVICE: &str = "_save-relay._tcp.local.";

/// A hub found on the home network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The hub's free-text name (`hub` in its TXT record).
    pub hub: String,
    pub addr: IpAddr,
    pub port: u16,
    /// The systems it prepares games for.
    pub targets: Vec<HostOs>,
}

/// An active mDNS announcement. Keep this value alive while the hub is listening; dropping it
/// sends the goodbye and stops its daemon.
pub struct Announcement {
    daemon: DiscoveryDaemon,
    fullname: String,
}

impl Drop for Announcement {
    fn drop(&mut self) {
        // Enqueue the goodbye before shutting down the daemon.
        if let Ok(done) = self.daemon.0.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_secs(2));
        }
    }
}

/// Announce a listening hub for `app_id` on the supplied local interfaces. All advertised
/// addresses must be home-network addresses; pass actual interface addresses, not wildcard bind
/// addresses. `instance` and `hostname` identify this service on the local network; the
/// hostname must end in `.local.` and should be unique to this hub. `hub` is its free-text name
/// and `targets` the systems it serves. `tailnet`, if given, is added to the TXT properties
/// only; multicast stays on the LAN.
#[allow(clippy::too_many_arguments)]
pub fn announce(
    app_id: &str,
    instance: &str,
    hostname: &str,
    hub: &str,
    targets: &[HostOs],
    addresses: &[IpAddr],
    port: u16,
    tailnet: Option<SocketAddr>,
) -> Result<Announcement> {
    check_app_id(app_id).map_err(|_| Error::Hub("announcement needs a valid app id".into()))?;
    if addresses.is_empty() || port == 0 {
        return Err(Error::Hub(
            "announcement needs an address and listening port".into(),
        ));
    }
    for address in addresses {
        check_home(*address)?;
    }
    if let Some(tailnet) = tailnet {
        check_home(tailnet.ip())?;
    }
    if instance.is_empty() || !hostname.ends_with(".local.") {
        return Err(Error::Hub(
            "announcement needs an instance and .local. hostname".into(),
        ));
    }
    if hub.is_empty() || targets.is_empty() {
        return Err(Error::Hub(
            "announcement needs a hub name and at least one target".into(),
        ));
    }
    let targets = targets
        .iter()
        .map(|os| os.token())
        .collect::<Vec<_>>()
        .join(",");
    let tailnet_text = tailnet.map(|address| address.to_string());
    let mut properties = vec![("app", app_id), ("hub", hub), ("targets", targets.as_str())];
    if let Some(tailnet) = tailnet_text.as_deref() {
        properties.push(("tailnet", tailnet));
    }
    let info = mdns_sd::ServiceInfo::new(
        SERVICE,
        instance,
        hostname,
        addresses,
        port,
        properties.as_slice(),
    )
    .map_err(mdns_error)?;
    let fullname = info.get_fullname().to_owned();
    let daemon = DiscoveryDaemon(mdns_sd::ServiceDaemon::new().map_err(mdns_error)?);
    daemon
        .0
        .disable_interface(mdns_sd::IfKind::All)
        .map_err(mdns_error)?;
    for address in addresses {
        daemon.0.enable_interface(*address).map_err(mdns_error)?;
    }
    daemon.0.register(info).map_err(mdns_error)?;
    Ok(Announcement { daemon, fullname })
}

/// Hubs announcing `SERVICE` for `app_id`, waited for up to `wait_ms`, sorted and without
/// duplicates. A zero wait starts no mDNS daemon.
pub fn discover(app_id: &str, wait_ms: u64) -> Result<Vec<Found>> {
    check_app_id(app_id).map_err(|_| Error::Hub("discovery needs a valid app id".into()))?;
    if wait_ms == 0 {
        return Ok(Vec::new());
    }
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(wait_ms))
        .ok_or_else(|| Error::Hub("discovery wait is too long".into()))?;
    let daemon = DiscoveryDaemon(mdns_sd::ServiceDaemon::new().map_err(mdns_error)?);
    let events = daemon.0.browse(SERVICE).map_err(mdns_error)?;
    let mut found = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match events.recv_timeout(remaining) {
            Ok(mdns_sd::ServiceEvent::ServiceResolved(service)) => {
                for hub in resolved_hubs(app_id, &service) {
                    if !found.contains(&hub) {
                        found.push(hub);
                    }
                }
            }
            Ok(_) => {}
            Err(_) if events.is_disconnected() => {
                return Err(Error::Hub("discovery daemon disconnected".into()));
            }
            Err(_) => break,
        }
    }
    found.sort_by(|a, b| (&a.hub, a.addr, a.port).cmp(&(&b.hub, b.addr, b.port)));
    Ok(found)
}

fn mdns_error(error: mdns_sd::Error) -> Error {
    Error::Hub(format!("mDNS: {error}"))
}

// Ensure every exit path stops the daemon, including a failed browse.
struct DiscoveryDaemon(mdns_sd::ServiceDaemon);

impl Drop for DiscoveryDaemon {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

/// A `targets` token. `mac` is the older spelling of `macos`, still read.
fn target(token: &str) -> Option<HostOs> {
    match token {
        "mac" => Some(HostOs::Macos),
        other => HostOs::from_token(other),
    }
}

// TXT schema: app=<app id>, hub=<free-text name>, targets=<comma-separated HostOs tokens>, and
// an optional tailnet=<ip:port> that the discovery parser ignores. A record for another app, or
// with a missing or bad app, hub or targets (any unknown token), or port 0, is dropped.
fn resolved_hubs(app_id: &str, service: &mdns_sd::ResolvedService) -> Vec<Found> {
    let port = service.get_port();
    if port == 0 || service.get_property_val_str("app") != Some(app_id) {
        return Vec::new();
    }
    let Some(hub) = service
        .get_property_val_str("hub")
        .filter(|name| !name.is_empty())
    else {
        return Vec::new();
    };
    let Some(targets) = service.get_property_val_str("targets") else {
        return Vec::new();
    };
    let Some(targets) = targets.split(',').map(target).collect::<Option<Vec<_>>>() else {
        return Vec::new();
    };
    service
        .get_addresses()
        .iter()
        .map(|addr| addr.to_ip_addr())
        .filter(|addr| is_home_network(*addr))
        .map(|addr| Found {
            hub: hub.into(),
            addr,
            port,
            targets: targets.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "game-one";

    fn service(port: u16, properties: &[(&str, &str)]) -> mdns_sd::ResolvedService {
        mdns_sd::ServiceInfo::new(
            SERVICE,
            "test",
            "test.local.",
            "127.0.0.1,8.8.8.8,::1",
            port,
            properties,
        )
        .unwrap()
        .as_resolved_service()
    }

    #[test]
    fn resolved_records_filter_public_addresses_and_malformed_txt() {
        let good = [("app", APP), ("hub", "desk"), ("targets", "macos,ios")];
        let found = resolved_hubs(APP, &service(1234, &good));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|hub| is_home_network(hub.addr)
            && hub.hub == "desk"
            && hub.port == 1234
            && hub.targets == [HostOs::Macos, HostOs::Ios]));
        assert!(resolved_hubs(APP, &service(0, &good)).is_empty());
        for properties in [
            [("app", APP), ("hub", "desk"), ("targets", "macos,unknown")],
            [("app", APP), ("hub", "desk"), ("targets", "")],
            [("app", APP), ("hub", ""), ("targets", "macos")],
            [("app", APP), ("hub", "desk"), ("other", "macos")],
            [("other", APP), ("hub", "desk"), ("targets", "macos")],
            [("app", "game-two"), ("hub", "desk"), ("targets", "macos")],
        ] {
            assert!(
                resolved_hubs(APP, &service(1234, &properties)).is_empty(),
                "{properties:?}"
            );
        }
    }

    #[test]
    fn the_older_mac_token_reads_as_macos() {
        let props = [
            ("app", APP),
            ("hub", "desk"),
            ("targets", "mac,linux,android,windows"),
        ];
        let found = resolved_hubs(APP, &service(1234, &props));
        assert_eq!(
            found[0].targets,
            [
                HostOs::Macos,
                HostOs::Linux,
                HostOs::Android,
                HostOs::Windows
            ]
        );
    }
}
