//! `http::retry_after_seconds`: delta-seconds and IMF-fixdate `Retry-After` values.

use save_relay::http::retry_after_seconds;

const RFC_DATE: &str = "Sun, 06 Nov 1994 08:49:37 GMT";
const RFC_UNIX: u64 = 784_111_777;

#[test]
fn delta_seconds_are_read_as_u64() {
    assert_eq!(retry_after_seconds("0", 100), Some(0));
    assert_eq!(retry_after_seconds("7", 100), Some(7));
    assert_eq!(retry_after_seconds("86400", 100), Some(86400));
    assert_eq!(
        retry_after_seconds("18446744073709551615", 0),
        Some(u64::MAX)
    );
}

#[test]
fn ascii_whitespace_is_trimmed() {
    assert_eq!(retry_after_seconds("  7  ", 0), Some(7));
    assert_eq!(retry_after_seconds("\t7\r\n", 0), Some(7));
    assert_eq!(
        retry_after_seconds(&format!(" {RFC_DATE} "), RFC_UNIX - 5),
        Some(5)
    );
}

#[test]
fn empty_and_non_numeric_values_are_rejected() {
    for value in [
        "",
        "   ",
        "\t\r\n",
        "+7",
        "-1",
        "7.5",
        "7s",
        "1 2",
        "18446744073709551616",
        "999999999999999999999999999999",
    ] {
        assert_eq!(retry_after_seconds(value, 0), None, "{value:?}");
    }
}

#[test]
fn imf_fixdate_is_seconds_until_then() {
    assert_eq!(retry_after_seconds(RFC_DATE, 0), Some(RFC_UNIX));
    assert_eq!(retry_after_seconds(RFC_DATE, RFC_UNIX - 77), Some(77));
    assert_eq!(retry_after_seconds(RFC_DATE, RFC_UNIX), Some(0));
    assert_eq!(retry_after_seconds(RFC_DATE, RFC_UNIX + 1), Some(0));
    assert_eq!(
        retry_after_seconds("Thu, 01 Jan 1970 00:00:00 GMT", 0),
        Some(0)
    );
    assert_eq!(
        retry_after_seconds("Wed, 31 Dec 1969 23:59:59 GMT", 0),
        Some(0)
    );
}

#[test]
fn leap_years_and_month_lengths_are_checked() {
    assert!(retry_after_seconds("Thu, 29 Feb 2024 00:00:00 GMT", 0).is_some());
    assert_eq!(
        retry_after_seconds("Wed, 29 Feb 2023 00:00:00 GMT", 0),
        None
    );
    assert!(retry_after_seconds("Tue, 29 Feb 2000 00:00:00 GMT", 0).is_some());
    assert_eq!(
        retry_after_seconds("Mon, 29 Feb 2100 00:00:00 GMT", 0),
        None
    );
    assert_eq!(
        retry_after_seconds("Mon, 31 Apr 2024 00:00:00 GMT", 0),
        None
    );
    assert_eq!(
        retry_after_seconds("Mon, 00 Jan 2024 00:00:00 GMT", 0),
        None
    );
    assert_eq!(
        retry_after_seconds("Mon, 32 Jan 2024 00:00:00 GMT", 0),
        None
    );
}

#[test]
fn time_of_day_is_in_range() {
    assert!(retry_after_seconds("Mon, 01 Jan 2024 23:59:59 GMT", 0).is_some());
    for value in [
        "Mon, 01 Jan 2024 24:00:00 GMT",
        "Mon, 01 Jan 2024 00:60:00 GMT",
        "Mon, 01 Jan 2024 00:00:60 GMT",
        "Mon, 01 Jan 2024 0:00:00 GMT",
    ] {
        assert_eq!(retry_after_seconds(value, 0), None, "{value:?}");
    }
}

#[test]
fn anything_other_than_the_exact_form_is_rejected() {
    for value in [
        "Foo, 06 Nov 1994 08:49:37 GMT",
        "sun, 06 Nov 1994 08:49:37 GMT",
        "Sun 06 Nov 1994 08:49:37 GMT",
        "Sun, 6 Nov 1994 08:49:37 GMT",
        "Sun, 06 nov 1994 08:49:37 GMT",
        "Sun, 06 Foo 1994 08:49:37 GMT",
        "Sun, 06 Nov 94 08:49:37 GMT",
        "Sun, 06 Nov 1994 08:49:37 UTC",
        "Sun, 06 Nov 1994 08:49:37 gmt",
        "Sun, 06 Nov 1994 08.49.37 GMT",
        "Sun, 06 Nov 1994 08:49:37 GMT extra",
        "Sunday, 06 Nov 1994 08:49:37 GMT",
        "Sun, 06-Nov-1994 08:49:37 GMT",
        "06 Nov 1994 08:49:37 GMT",
    ] {
        assert_eq!(retry_after_seconds(value, 0), None, "{value:?}");
    }
}
