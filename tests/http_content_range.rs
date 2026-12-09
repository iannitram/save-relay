use save_relay::http::parse_content_range;

#[test]
fn a_full_content_range_is_split_into_first_last_and_total() {
    assert_eq!(parse_content_range("bytes 0-99/1000"), Some((0, 99, 1000)));
    assert_eq!(
        parse_content_range("  bytes 0-99/1000  "),
        Some((0, 99, 1000))
    );
    assert_eq!(parse_content_range("bytes 5-5/6"), Some((5, 5, 6)));
    assert_eq!(
        parse_content_range("bytes 0 - 99 / 1000"),
        Some((0, 99, 1000))
    );
}

#[test]
fn a_range_must_have_three_numbers() {
    assert_eq!(parse_content_range("bytes 0-99"), None);
    assert_eq!(parse_content_range("bytes 0/1000"), None);
    assert_eq!(parse_content_range("bytes /1000"), None);
    assert_eq!(parse_content_range("bytes 0-/1000"), None);
}

#[test]
fn only_the_bytes_unit_and_decimal_numbers_are_accepted() {
    assert_eq!(parse_content_range("items 0-99/1000"), None);
    assert_eq!(parse_content_range("bytes 0-99/*"), None);
    assert_eq!(parse_content_range("bytes a-b/c"), None);
    assert_eq!(parse_content_range("bytes -1-99/1000"), None);
    assert_eq!(parse_content_range(""), None);
}
