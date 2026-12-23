//! Fleet reports to the hub and the drift check (#530): the record line, the private fleet file,
//! the sealed `Report` operation over loopback and in memory, and drift from save cards.
#![cfg(feature = "hub")]

use save_relay::card::{Card, CARD_FILE, FORMAT};
use save_relay::creds::MemoryStore;
use save_relay::gamefiles::HostOs;
use save_relay::hub::fleet::{
    drift, latest_save_device, read_fleet, remove_record, save_record, DeviceRecord, Drift,
    FLEET_FILE, MAX_FLEET_BYTES, MAX_RECORDS,
};
use save_relay::hub::peers::{forget_peer, remember_peer};
use save_relay::hub::{
    report_hub, send_report, serve_request_reported, FleetWire, HostConfig, HubHost, HubPeers,
    MemoryHubStream, Operation, Peer, RequestHandler, RouteWire, Stream, REQUEST_TIMEOUT,
};
use save_relay::layout::Layout;
use save_relay::remote::{MemoryRemote, Precondition, Remote};
use save_relay::state::ServerState;
use save_relay::{Error, Result};
use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const APP: &str = "example-game";
const KEY: [u8; 32] = [9; 32];

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hub-fleet-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn record(device: &str) -> DeviceRecord {
    DeviceRecord {
        device: device.into(),
        os: HostOs::Linux,
        version: "1.2.3".into(),
        build_id: Some("build-7".into()),
        last_sync: Some("2026-03-04T05:06:07Z".into()),
        free_bytes: Some(1234),
    }
}

#[test]
fn a_record_round_trips_with_and_without_the_optional_fields() {
    let full = record("Living Room PC");
    let line = full.to_line().unwrap();
    assert_eq!(
        line,
        "Living Room PC\tlinux\t1.2.3\tbuild-7\t2026-03-04T05:06:07Z\t1234"
    );
    assert_eq!(DeviceRecord::from_line(&line).unwrap(), full);

    let bare = DeviceRecord {
        build_id: None,
        last_sync: None,
        free_bytes: None,
        ..full
    };
    let line = bare.to_line().unwrap();
    assert_eq!(line, "Living Room PC\tlinux\t1.2.3\t\t\t");
    assert_eq!(DeviceRecord::from_line(&line).unwrap(), bare);
}

#[test]
fn a_field_with_a_tab_newline_or_control_character_is_refused() {
    for bad in ["a\tb", "a\nb", "a\rb", "a\u{7}b"] {
        for spoil in [
            |r: &mut DeviceRecord, s: &str| r.device = s.into(),
            |r: &mut DeviceRecord, s: &str| r.version = s.into(),
            |r: &mut DeviceRecord, s: &str| r.build_id = Some(s.into()),
            |r: &mut DeviceRecord, s: &str| r.last_sync = Some(s.into()),
        ] {
            let mut r = record("phone");
            spoil(&mut r, bad);
            assert!(r.to_line().is_err(), "{bad:?}");
        }
    }
    for line in [
        "phone\tlinux\t1\t\t\t\textra",
        "phone\tlinux\t1\t\t",
        "phone\tplan9\t1\t\t\t",
        "phone\tlinux\t1\t\tyesterday\t",
        "phone\tlinux\t1\t\t\t-1",
        "phone\tlinux\t\t\t\t",
        "phone\tlinux\t1\nphone\t\t\t",
    ] {
        assert!(DeviceRecord::from_line(line).is_err(), "{line:?}");
    }
    let mut long = record("phone");
    long.version = "v".repeat(129);
    assert!(long.to_line().is_err());
}

#[test]
fn a_build_only_report_keeps_the_earlier_sync_and_space_fields() {
    let dir = TempDir::new();
    save_record(dir.path(), &record("phone")).unwrap();
    let build_only = DeviceRecord {
        build_id: Some("build-8".into()),
        last_sync: None,
        free_bytes: None,
        ..record("phone")
    };
    save_record(dir.path(), &build_only).unwrap();
    let kept = read_fleet(dir.path()).unwrap();
    assert_eq!(kept.len(), 1, "one line per device");
    assert_eq!(kept[0].build_id.as_deref(), Some("build-8"));
    assert_eq!(kept[0].last_sync.as_deref(), Some("2026-03-04T05:06:07Z"));
    assert_eq!(kept[0].free_bytes, Some(1234));
}

#[test]
fn a_report_without_a_build_keeps_the_earlier_one_only_for_the_same_version() {
    let dir = TempDir::new();
    save_record(dir.path(), &record("phone")).unwrap();
    let no_build = DeviceRecord {
        build_id: None,
        ..record("phone")
    };
    save_record(dir.path(), &no_build).unwrap();
    assert_eq!(read_fleet(dir.path()).unwrap(), [record("phone")]);

    let updated = DeviceRecord {
        version: "1.2.4".into(),
        ..no_build
    };
    save_record(dir.path(), &updated).unwrap();
    assert_eq!(read_fleet(dir.path()).unwrap(), [updated]);
}

#[cfg(unix)]
#[test]
fn the_fleet_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new();
    save_record(dir.path(), &record("phone")).unwrap();
    let mode = fs::metadata(dir.path().join(FLEET_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_malformed_or_oversize_file_is_refused_without_echoing_it_and_is_left_alone() {
    let oversize = vec![b'S'; MAX_FLEET_BYTES + 1];
    for content in [&b"SECRET-CONTENT\n"[..], &[0xff, 0xfe][..], &oversize[..]] {
        let dir = TempDir::new();
        let path = dir.path().join(FLEET_FILE);
        fs::write(&path, content).unwrap();
        for error in [
            read_fleet(dir.path()).unwrap_err(),
            save_record(dir.path(), &record("phone")).unwrap_err(),
        ] {
            assert_eq!(error, Error::Hub("the fleet file is not valid".into()));
        }
        assert_eq!(fs::read(&path).unwrap(), content);
    }
}

#[test]
fn the_fleet_file_holds_at_most_the_record_limit() {
    let dir = TempDir::new();
    for i in 0..MAX_RECORDS {
        save_record(dir.path(), &record(&format!("device-{i}"))).unwrap();
    }
    assert!(save_record(dir.path(), &record("one-too-many")).is_err());
    // A device already listed can still report.
    save_record(dir.path(), &record("device-0")).unwrap();
    assert_eq!(read_fleet(dir.path()).unwrap().len(), MAX_RECORDS);
    remove_record(dir.path(), "device-1").unwrap();
    save_record(dir.path(), &record("one-too-many")).unwrap();
}

#[test]
fn forgetting_a_device_drops_its_fleet_line() {
    let dir = TempDir::new();
    let store = MemoryStore::new();
    remember_peer(dir.path(), &store, APP, "phone", &KEY).unwrap();
    remember_peer(dir.path(), &store, APP, "deck", &KEY).unwrap();
    save_record(dir.path(), &record("phone")).unwrap();
    save_record(dir.path(), &record("deck")).unwrap();
    assert!(forget_peer(dir.path(), &store, APP, "phone").unwrap());
    let left: Vec<String> = read_fleet(dir.path())
        .unwrap()
        .into_iter()
        .map(|r| r.device)
        .collect();
    assert_eq!(left, ["deck"]);
}

#[test]
fn drift_names_the_device_that_made_the_latest_save_or_nothing() {
    let this = record("My Phone");
    let other = DeviceRecord {
        version: "2.0.0".into(),
        build_id: Some("build-9".into()),
        ..record("Living Room PC")
    };
    let same = record("Old Deck");
    let records = [this.clone(), other, same];
    assert_eq!(
        drift(&records, &this, "living-room-pc"),
        Some(Drift {
            device: "living-room-pc".into(),
            version: "2.0.0".into(),
            build_id: Some("build-9".into()),
        })
    );
    assert_eq!(drift(&records, &this, "my-phone"), None, "this device");
    assert_eq!(drift(&records, &this, "old-deck"), None, "same build");
    assert_eq!(drift(&records, &this, "never-reported"), None);
}

#[test]
fn an_unknown_build_is_not_drift_but_another_version_still_is() {
    let known = record("Living Room PC");
    let unknown = DeviceRecord {
        build_id: None,
        ..known.clone()
    };
    let phone = |build: &DeviceRecord| DeviceRecord {
        device: "My Phone".into(),
        ..build.clone()
    };
    for (other, this) in [(&unknown, &known), (&known, &unknown), (&unknown, &unknown)] {
        let records = std::slice::from_ref(other);
        assert_eq!(drift(records, &phone(this), "living-room-pc"), None);
        let newer = DeviceRecord {
            version: "2.0.0".into(),
            ..phone(this)
        };
        assert_eq!(
            drift(records, &newer, "living-room-pc"),
            Some(Drift {
                device: "living-room-pc".into(),
                version: other.version.clone(),
                build_id: other.build_id.clone(),
            })
        );
    }
}

#[test]
fn the_latest_save_device_comes_from_the_current_entry_card() {
    let remote = MemoryRemote::new();
    let layout = Layout::new("saves").unwrap();
    assert_eq!(latest_save_device(&remote, &layout, APP).unwrap(), None);

    let current = "20260304T050607Z-living-room-pc";
    // A later entry that is not current: the losing side of a conflict, kept as a backup.
    let backup = "20260304T050608Z-my-phone";
    for dir in [
        "saves".to_string(),
        layout.game_dir(APP),
        layout.history_dir(APP),
    ] {
        remote.mkcol(&dir).unwrap();
    }
    for (entry, device) in [(current, "living-room-pc"), (backup, "my-phone")] {
        let card = Card {
            format: FORMAT,
            device: device.into(),
            time: "2026-03-04T05:06:07Z".into(),
            playtime_secs: None,
            place: None,
            picture: None,
        };
        remote.mkcol(&layout.entry_dir(APP, entry)).unwrap();
        remote
            .put(
                &format!("{}/{CARD_FILE}", layout.entry_dir(APP, entry)),
                card.to_json().as_bytes(),
                &Precondition::Absent,
            )
            .unwrap();
    }
    let state = ServerState {
        format: 1,
        game: APP.into(),
        revision: 1,
        device: "living-room-pc".into(),
        time: "2026-03-04T05:06:07Z".into(),
        entry: current.into(),
        files: Vec::new(),
    };
    remote
        .put(
            &layout.state_path(APP),
            state.to_json().as_bytes(),
            &Precondition::Absent,
        )
        .unwrap();
    assert_eq!(
        latest_save_device(&remote, &layout, APP)
            .unwrap()
            .as_deref(),
        Some("living-room-pc")
    );
}

fn hub_with(dir: &TempDir, devices: &[&str]) -> (HubHost, Arc<MemoryStore>) {
    let store = Arc::new(MemoryStore::new());
    for device in devices {
        remember_peer(&dir.path().join(APP), &*store, APP, device, &KEY).unwrap();
    }
    let host = HubHost::start(
        vec![TcpListener::bind("127.0.0.1:0").unwrap()],
        HostConfig {
            app_id: APP.into(),
            name: "hub".into(),
            targets: vec![HostOs::Windows],
            hub_dir: dir.path().to_path_buf(),
            store: Arc::clone(&store) as _,
            files: None,
            pair: false,
            announce: false,
            on_request: None,
        },
    )
    .unwrap();
    (host, store)
}

fn report(host: &HubHost, record: &DeviceRecord, key: [u8; 32]) -> Result<()> {
    report_hub(
        host.address(),
        &RouteWire::for_app(APP),
        &FleetWire::for_app(APP),
        &Peer::new("hub", &key),
        record,
    )
}

#[test]
fn a_paired_device_reports_over_loopback_and_a_spoofed_name_is_refused() {
    let dir = TempDir::new();
    let (host, _store) = hub_with(&dir, &["phone", "deck"]);
    let app_dir = dir.path().join(APP);

    report(&host, &record("phone"), KEY).unwrap();
    assert_eq!(read_fleet(&app_dir).unwrap(), [record("phone")]);

    // "phone" routes and authenticates, then claims to be "deck" in the sealed record.
    let route = RouteWire::for_app(APP);
    let mut stream = save_relay::hub::connect(
        host.address(),
        &route,
        Operation::Report,
        "phone",
        HostOs::Linux,
    )
    .unwrap();
    let error = send_report(
        &mut stream,
        &FleetWire::for_app(APP),
        &Peer::new("hub", &KEY),
        &record("deck"),
    )
    .unwrap_err();
    assert_eq!(
        error,
        Error::Hub("the hub refused the report: the report names another device".into())
    );
    assert_eq!(read_fleet(&app_dir).unwrap(), [record("phone")]);

    // Unpaired, and a paired name without its key.
    assert!(report(&host, &record("stranger"), KEY).is_err());
    assert!(report(&host, &record("deck"), [1; 32]).is_err());
    assert_eq!(read_fleet(&app_dir).unwrap(), [record("phone")]);
    host.stop();
}

#[test]
fn a_hub_that_does_not_know_the_operation_gets_a_plain_message() {
    // What an older hub does with wire byte 4: read the header and close.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let old_hub = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut header = [0u8; 16];
        stream.read_exact(&mut header).unwrap();
    });
    let error = report_hub(
        address,
        &RouteWire::for_app(APP),
        &FleetWire::for_app(APP),
        &Peer::new("hub", &KEY),
        &record("phone"),
    )
    .unwrap_err();
    old_hub.join().unwrap();
    let text = error.to_string();
    assert!(text.contains("did not take the report"), "{text}");
    assert!(text.contains("update"), "{text}");
}

#[test]
fn report_hub_refuses_an_address_outside_the_home_network() {
    let error = report_hub(
        "192.0.2.1:9".parse().unwrap(),
        &RouteWire::for_app(APP),
        &FleetWire::for_app(APP),
        &Peer::new("hub", &KEY),
        &record("phone"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("home network"), "{error}");
}

/// A handler written before `report` existed still compiles and refuses it.
struct PairOnly;

impl RequestHandler for PairOnly {
    fn pair(&mut self, _: &mut dyn Stream, _: &str, _: HostOs) -> Result<()> {
        Ok(())
    }

    fn files(&mut self, _: &mut dyn Stream, _: &Peer, _: HostOs) -> Result<()> {
        Ok(())
    }
}

#[test]
fn a_handler_without_report_refuses_it_and_an_unpaired_name_never_reaches_it() {
    let dir = TempDir::new();
    let store = MemoryStore::new();
    remember_peer(dir.path(), &store, APP, "phone", &KEY).unwrap();
    let peers = HubPeers {
        hub_dir: dir.path(),
        store: &store,
        app: APP,
    };
    let wire = RouteWire::for_app(APP);
    for (device, expected) in [
        ("phone", "unsupported hub request"),
        ("stranger", "this device is not paired"),
    ] {
        let (mut server, mut client) = MemoryHubStream::pair();
        save_relay::hub::write_route(&mut client, &wire, Operation::Report, device, HostOs::Linux)
            .unwrap();
        let (_, result) =
            serve_request_reported(&mut server, &wire, &peers, REQUEST_TIMEOUT, &mut PairOnly);
        assert_eq!(result.unwrap_err(), Error::Hub(expected.into()));
    }
}
