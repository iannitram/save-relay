//! The panel's two new commands for the second cloud (X9): `mirror-status` and `mirror-sync`,
//! each running the matching `save-relay mirror ...` command with `--json`, and taking no fields.
use save_relay::panel::{api_args, API_COMMANDS};

#[test]
fn the_panel_list_has_the_two_mirror_commands_after_the_ten_it_had() {
    assert_eq!(API_COMMANDS.len(), 12);
    assert_eq!(&API_COMMANDS[10..], &["mirror-status", "mirror-sync"]);
}

#[test]
fn each_runs_its_cli_command_with_json_last() {
    assert_eq!(
        api_args("mirror-status", b"{}").unwrap(),
        ["mirror", "status", "--json"]
    );
    assert_eq!(
        api_args("mirror-sync", b"").unwrap(),
        ["mirror", "sync", "--json"]
    );
}

#[test]
fn they_take_no_fields_and_no_other_mirror_command_is_reachable() {
    for command in ["mirror-status", "mirror-sync"] {
        assert!(api_args(command, b"{}").is_ok(), "{command} with no fields");
        for body in [
            &br#"{"game":"x"}"#[..],
            br#"{"service":"gdrive"}"#,
            br#"{"anyway":true}"#,
        ] {
            assert!(
                api_args(command, body).is_err(),
                "{command} {}",
                String::from_utf8_lossy(body)
            );
        }
    }
    for command in [
        "mirror",
        "mirror-off",
        "mirror-copy",
        "mirror-verify",
        "mirror-status;ls",
    ] {
        assert!(api_args(command, b"{}").is_err(), "{command}");
    }
}
