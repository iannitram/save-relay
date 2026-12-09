use save_relay::layout::parse_set_aside_name;

#[test]
fn a_canonical_set_aside_name_is_split() {
    assert_eq!(
        parse_set_aside_name("rev12-20261031T195100Z-amd-handheld"),
        Some((12, "20261031T195100Z-amd-handheld".to_string()))
    );
    assert_eq!(
        parse_set_aside_name("rev1-20261031T195100Z-x"),
        Some((1, "20261031T195100Z-x".to_string()))
    );
}

#[test]
fn the_revision_number_must_be_a_canonical_positive_decimal() {
    assert_eq!(parse_set_aside_name("rev0-20261031T195100Z-x"), None);
    assert_eq!(parse_set_aside_name("rev01-20261031T195100Z-x"), None);
    assert_eq!(parse_set_aside_name("rev-20261031T195100Z-x"), None);
    assert_eq!(parse_set_aside_name("revx-20261031T195100Z-x"), None);
}

#[test]
fn the_entry_must_be_a_stamp_and_a_device() {
    assert_eq!(parse_set_aside_name("rev12-"), None);
    assert_eq!(parse_set_aside_name("rev12-not-an-entry"), None);
    assert_eq!(parse_set_aside_name("rev12-20261031T195100Z"), None);
}

#[test]
fn a_foreign_name_is_none() {
    assert_eq!(parse_set_aside_name(""), None);
    assert_eq!(parse_set_aside_name("set-aside"), None);
    assert_eq!(parse_set_aside_name("xrev12-20261031T195100Z-x"), None);
    assert_eq!(parse_set_aside_name("rev12x-20261031T195100Z-x"), None);
}
