// SPDX-License-Identifier: MIT
// The mirror of the hub-gated `tests/cli_hub.rs` for a build without the `hub` feature (#509):
// the phone configuration (`--no-default-features --features ffi`) refuses `save-relay hub` with
// a plain usage error instead of the `hub` sub-command.
#![cfg(not(feature = "hub"))]

use save_relay::cli::parse;
use save_relay::Error;

#[test]
fn hub_is_a_usage_error_without_the_hub_feature() {
    let error =
        parse(&["hub".to_string()]).expect_err("hub must be refused without the hub feature");
    match error {
        Error::Usage(message) => assert!(
            message.contains("built without the hub feature"),
            "{message}"
        ),
        other => panic!("expected a usage error, got {other:?}"),
    }
}
