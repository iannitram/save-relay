use save_relay::steam::reg::parse_string_value;

#[test]
fn a_plain_string_value_is_split_into_name_and_value() {
    assert_eq!(
        parse_string_value(r#""Name"="Value""#),
        Some(("Name".to_string(), "Value".to_string()))
    );
    assert_eq!(
        parse_string_value("  \"A\"=\"B\"  "),
        Some(("A".to_string(), "B".to_string()))
    );
}

#[test]
fn the_default_value_has_an_empty_name() {
    assert_eq!(
        parse_string_value(r#"@="Windows""#),
        Some((String::new(), "Windows".to_string()))
    );
}

#[test]
fn escapes_are_decoded() {
    assert_eq!(
        parse_string_value(r#""Path"="C:\\Games\\Save""#),
        Some(("Path".to_string(), r"C:\Games\Save".to_string()))
    );
    assert_eq!(
        parse_string_value(r#""Quote"="say \"hi\"""#),
        Some(("Quote".to_string(), r#"say "hi""#.to_string()))
    );
    assert_eq!(
        parse_string_value(r#""Lines"="a\nb\r\nc\td\0""#),
        Some(("Lines".to_string(), "a\nb\r\nc\td\0".to_string()))
    );
}

#[test]
fn an_equal_sign_inside_the_value_is_kept() {
    assert_eq!(
        parse_string_value(r#""K"="a=b=c""#),
        Some(("K".to_string(), "a=b=c".to_string()))
    );
}

#[test]
fn a_non_string_value_is_not_a_string_value() {
    assert_eq!(parse_string_value(r#""K"=dword:00000001"#), None);
    assert_eq!(parse_string_value(r#""K"=hex:01,02,03"#), None);
    assert_eq!(parse_string_value(r#""K"=1"#), None);
}

#[test]
fn comments_sections_and_broken_lines_are_none() {
    assert_eq!(parse_string_value("; a comment"), None);
    assert_eq!(parse_string_value(r#"[HKEY_CURRENT_USER\Software]"#), None);
    assert_eq!(parse_string_value(r#""NoEquals""#), None);
    assert_eq!(parse_string_value(r#""K"="unterminated"#), None);
    assert_eq!(parse_string_value(r#""K"="bad \q escape""#), None);
    assert_eq!(parse_string_value(r#""K"="v" trailing"#), None);
    assert_eq!(parse_string_value(""), None);
}
