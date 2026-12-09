use save_relay::http::parse_content_range;

#[test]
fn a_signed_number_is_rejected() {
    assert_eq!(parse_content_range("bytes +0-+99/+1000"), None);
    assert_eq!(parse_content_range("bytes 0-+99/1000"), None);
    assert_eq!(parse_content_range("bytes 0-99/+1000"), None);
    assert_eq!(parse_content_range("bytes +0-99/1000"), None);
    assert_eq!(parse_content_range("bytes 0-99/1000+"), None);
}
