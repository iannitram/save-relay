use save_relay::error::http_status;

#[test]
fn a_status_right_after_a_known_prefix_is_returned() {
    assert_eq!(http_status("dropbox 503"), Some(503));
    assert_eq!(http_status("drive: HTTP 429 (rate limited)"), Some(429));
    assert_eq!(http_status("webdav 507"), Some(507));
    assert_eq!(http_status("token endpoint: 502"), Some(502));
    assert_eq!(http_status("device endpoint: 500"), Some(500));
    assert_eq!(http_status("answer 418"), Some(418));
}

#[test]
fn digits_away_from_a_prefix_are_not_a_status() {
    assert_eq!(http_status("webdav GET track500.pak: 200"), None);
    assert_eq!(http_status("track500.pak"), None);
    assert_eq!(http_status("Dropbox 503"), None);
    assert_eq!(http_status("  dropbox 503"), None);
    assert_eq!(http_status("dropbox  503"), None);
}

#[test]
fn a_status_needs_exactly_three_digits() {
    assert_eq!(http_status("dropbox 50"), None);
    assert_eq!(http_status("dropbox 5030"), None);
    assert_eq!(http_status("dropbox abc"), None);
    assert_eq!(http_status("dropbox "), None);
    assert_eq!(http_status(""), None);
}
