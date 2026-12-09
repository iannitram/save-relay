//! One line of a `.reg` export: a quoted string value, or the default value.
//!
//! A line is either `"name"="value"` (the name may be the empty string) or `@="value"`
//! (the name is the empty string). A section `[...]`, a comment `;`, a line whose first
//! character is none of `"` and `@`, a non-string value (`dword:...`, `hex:...`), a
//! missing `=` or quote, an unknown escape, or text after the value's closing quote are
//! `None`. Escapes inside the quoted text are decoded; pure text, no I/O.

/// Parses one line of a `.reg` export: `"name"="value"` (the name may be the empty
/// string) or the default `@="value"` (the name is the empty string).
pub fn parse_string_value(line: &str) -> Option<(String, String)> {
    let s = line.trim_matches(|c: char| c.is_ascii_whitespace());
    let first = s.chars().next()?;
    if first != '"' && first != '@' {
        return None;
    }
    if first == '@' {
        // The default value: `@=` then a quoted value; the name is the empty string.
        if s.as_bytes().get(1) != Some(&b'=') {
            return None;
        }
        let (value, after) = parse_quoted(s, 2)?;
        if !only_ascii_ws(&s[after..]) {
            return None;
        }
        Some((String::new(), value))
    } else {
        // `"name"="value"`: a quoted name, then `=` immediately, then a quoted value.
        let (name, after_name) = parse_quoted(s, 0)?;
        if s.as_bytes().get(after_name) != Some(&b'=') {
            return None;
        }
        let (value, after) = parse_quoted(s, after_name + 1)?;
        if !only_ascii_ws(&s[after..]) {
            return None;
        }
        Some((name, value))
    }
}

/// The quoted text starting at `pos` (which must be a `"`): its contents, with the
/// escapes decoded, and the index just past the closing quote.
fn parse_quoted(s: &str, pos: usize) -> Option<(String, usize)> {
    if s.as_bytes().get(pos) != Some(&b'"') {
        return None;
    }
    let content_start = pos + 1;
    let close = find_unescaped_quote(s, content_start)?;
    let raw = &s[content_start..close];
    let value = decode_escapes(raw)?;
    Some((value, close + 1))
}

/// The byte index of the next unescaped `"` from `from`.
fn find_unescaped_quote(s: &str, from: usize) -> Option<usize> {
    let mut idx = from;
    while idx < s.len() {
        let ch = s[idx..].chars().next()?;
        match ch {
            '"' => return Some(idx),
            '\\' => {
                idx += ch.len_utf8();
                if idx >= s.len() {
                    return None;
                }
                idx += s[idx..].chars().next()?.len_utf8();
            }
            _ => idx += ch.len_utf8(),
        }
    }
    None
}

/// Decodes `\\` to `\`, `\"` to `"`, `\n` to a newline, `\r` to a carriage return,
/// `\t` to a tab and `\0` to a NUL; any other escape is `None`.
fn decode_escapes(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('0') => out.push('\0'),
            _ => return None,
        }
    }
    Some(out)
}

/// Whether `rest` is empty or holds only ASCII whitespace.
fn only_ascii_ws(rest: &str) -> bool {
    rest.chars().all(|c| c.is_ascii_whitespace())
}
