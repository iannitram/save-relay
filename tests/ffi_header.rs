//! `include/save_relay.h` is written by hand: every `#[no_mangle]` function in `src/ffi.rs`
//! must appear in it, with the same signature, and every `#[repr(C)]` struct must match its
//! header `typedef struct` field for field (order, names, types, callback signatures, and—with
//! `--features ffi`—size, alignment and field offsets).

fn c_type(rust: &str) -> String {
    let rust = rust.trim();
    if let Some(inner) = rust.strip_prefix("*const ") {
        return format!("const {} *", c_type(inner));
    }
    if let Some(inner) = rust.strip_prefix("*mut ") {
        return format!("{} *", c_type(inner));
    }
    match rust {
        "c_char" => "char",
        "c_int" => "int",
        "c_void" => "void",
        "u8" => "uint8_t",
        "u16" => "uint16_t",
        "u32" => "uint32_t",
        "usize" => "size_t",
        "SaveRelayHost" => "SaveRelayHost",
        "SaveRelayHttpSink" => "SaveRelayHttpSink",
        "SaveRelayHttpRequest" => "SaveRelayHttpRequest",
        "SaveRelayAskFn" => "SaveRelayAskFn",
        "" => "void",
        other => panic!("unhandled exported type: {other}"),
    }
    .into()
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

#[test]
fn every_exported_signature_matches_the_header() {
    let source = std::fs::read_to_string("src/ffi.rs").unwrap();
    let header = std::fs::read_to_string("include/save_relay.h").unwrap();
    let mut seen = 0;
    for export in source.split("#[no_mangle]").skip(1) {
        let signature = export.split('{').next().unwrap();
        let (name, rest) = signature
            .split_once("fn ")
            .unwrap()
            .1
            .split_once('(')
            .unwrap();
        let (args, result) = rest.split_once(')').unwrap();
        let args = args
            .split(',')
            .filter(|arg| !arg.trim().is_empty())
            .map(|arg| {
                let (name, rust) = arg.split_once(':').unwrap();
                format!("{} {}", c_type(rust), name.trim())
            })
            .collect::<Vec<_>>()
            .join(", ");
        let args = if args.is_empty() {
            "void".to_string()
        } else {
            args
        };
        let result = c_type(result.trim().strip_prefix("->").unwrap_or(""));
        let declaration = format!("{result} {name}({args});");
        assert!(
            compact(&header).contains(&compact(&declaration)),
            "include/save_relay.h lacks generated declaration: {declaration}"
        );
        seen += 1;
    }
    assert!(seen >= 12, "found only {seen} exported functions");
}

/// A host written in C++ or Objective-C must not throw or longjmp out of a callback through the
/// library's Rust frames (potn-dev#386, ACNH-Universal #682): the header says so beside the
/// callbacks, and says what to do instead.
#[test]
fn the_header_says_callbacks_return_normally() {
    let header = compact(&std::fs::read_to_string("include/save_relay.h").unwrap());
    let rule = header
        .split_once(&compact("CALLBACKS RETURN NORMALLY."))
        .expect("the callback rule is in the header")
        .1;
    let host = rule
        .find(&compact("typedef struct SaveRelayHost {"))
        .expect("the rule comes before SaveRelayHost");
    let rule = &rule[..host];
    for words in [
        "C++ exception",
        "Objective-C exception",
        "longjmp",
        "Catch everything",
    ] {
        assert!(rule.contains(&compact(words)), "the rule names {words}");
    }
}

/// Comments removed (outside string literals), so doc lines and `/* */` blocks never reach a parser.
fn without_comments(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        if in_string {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            if ch == '\\' && i + 1 < bytes.len() {
                i += 1;
                let escaped = text[i..].chars().next().unwrap();
                out.push(escaped);
                i += escaped.len_utf8();
            } else {
                if ch == '"' {
                    in_string = false;
                }
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i..].starts_with(b"'\"'") {
            out.push_str("'\"'");
            i += 3;
        } else if bytes[i] == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
        } else if bytes[i..].starts_with(b"/*") {
            let end = text[i + 2..].find("*/").expect("unterminated comment");
            out.push(' ');
            i += 2 + end + 2;
        } else if bytes[i..].starts_with(b"//") {
            match text[i + 2..].find('\n') {
                Some(nl) => i += 2 + nl,
                None => break,
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// A parameter type without its name: `const char *account` -> `constchar*`.
fn c_param_type(param: &str) -> String {
    let param = param.trim();
    let name_start = param.rfind(|c: char| !is_ident(c)).map(|i| i + 1);
    match name_start {
        // `void *user_data`, `size_t cap`: drop the trailing name. A bare `void` stays.
        Some(i) if i < param.len() => compact(&param[..i]),
        _ => compact(param),
    }
}

/// `int (*cred_get)(void *user_data, ...)` -> (`cred_get`, `int(*)(void*,...)`).
fn c_field(declaration: &str) -> (String, String) {
    let declaration = declaration.trim();
    if let Some(star) = declaration.find("(*") {
        let (name, rest) = declaration[star + 2..].split_once(')').unwrap();
        let params = rest.trim().strip_prefix('(').unwrap();
        let params = params.rsplit_once(')').unwrap().0;
        let params = params
            .split(',')
            .map(c_param_type)
            .collect::<Vec<_>>()
            .join(",");
        let result = compact(&declaration[..star]);
        return (name.trim().to_string(), format!("{result}(*)({params})"));
    }
    let name_start = declaration.rfind(|c: char| !is_ident(c)).unwrap() + 1;
    (
        declaration[name_start..].to_string(),
        compact(&declaration[..name_start]),
    )
}

/// The header's `typedef struct Name { ... } Name;` bodies, in order of appearance.
fn header_structs(header: &str) -> Vec<(String, Vec<(String, String)>)> {
    let header = without_comments(header);
    let mut found = Vec::new();
    for part in header.split("typedef struct ").skip(1) {
        let (name, rest) = part.split_once(['{', ';']).unwrap();
        // `typedef struct SaveRelayHttpSink SaveRelayHttpSink;` is opaque: no body.
        if !part[name.len()..].starts_with('{') {
            continue;
        }
        let (body, after) = rest.split_once('}').unwrap();
        let alias = after.split_once(';').unwrap().0.trim();
        let name = name.trim();
        assert_eq!(
            alias, name,
            "typedef struct {name} has mismatched alias {alias}"
        );
        let fields = body
            .split(';')
            .filter(|field| !field.trim().is_empty())
            .map(c_field)
            .collect();
        found.push((name.to_string(), fields));
    }
    found
}

/// `type CredGet = unsafe extern "C" fn(*mut c_void, ...) -> c_int;` -> `int(*)(void*,...)`.
fn rust_callback(source: &str, alias: &str) -> String {
    let marker = format!("type {alias} =");
    let text = source
        .split(&marker)
        .nth(1)
        .unwrap_or_else(|| panic!("src/ffi.rs has no {marker}"))
        .split(';')
        .next()
        .unwrap();
    assert!(
        text.contains("extern \"C\""),
        "{alias} is not an extern \"C\" callback: {text}"
    );
    let (params, result) = text.split_once("fn(").unwrap().1.rsplit_once(')').unwrap();
    let params = params
        .split(',')
        .filter(|param| !param.trim().is_empty())
        .map(|param| compact(&c_type(param)))
        .collect::<Vec<_>>()
        .join(",");
    let result = c_type(result.trim().strip_prefix("->").unwrap_or(""));
    format!("{}(*)({params})", compact(&result))
}

/// Every `#[repr(C)]` struct in `src/ffi.rs`: fields in order as (name, C type).
fn rust_structs(source: &str) -> Vec<(String, Vec<(String, String)>)> {
    let source = without_comments(source);
    let mut found = Vec::new();
    for part in source.split("#[repr(C)]").skip(1) {
        let rest = part.split_once("struct ").unwrap().1;
        let (name, rest) = rest.split_once('{').unwrap();
        let body = rest.split_once('}').unwrap().0;
        let fields = body
            .split(',')
            .filter(|field| !field.trim().is_empty())
            .map(|field| {
                let (name, rust) = field
                    .trim()
                    .strip_prefix("pub ")
                    .unwrap()
                    .split_once(':')
                    .unwrap();
                let rust = rust.trim();
                let ctype = match rust.strip_prefix("Option<") {
                    Some(alias) => rust_callback(&source, alias.trim_end_matches('>')),
                    None => compact(&c_type(rust)),
                };
                (name.trim().to_string(), ctype)
            })
            .collect();
        found.push((name.trim().to_string(), fields));
    }
    found
}

#[test]
fn every_repr_c_struct_matches_its_header_typedef_field_for_field() {
    let source = std::fs::read_to_string("src/ffi.rs").unwrap();
    let header = std::fs::read_to_string("include/save_relay.h").unwrap();
    // The header must declare the request before the host; the source order is free.
    let mut rust = rust_structs(&source);
    let mut c = header_structs(&header);
    rust.sort();
    c.sort();
    assert!(rust.len() >= 2, "found only {} repr(C) structs", rust.len());
    let names = |structs: &[(String, Vec<(String, String)>)]| {
        structs.iter().map(|s| s.0.clone()).collect::<Vec<_>>()
    };
    assert_eq!(
        names(&rust),
        names(&c),
        "src/ffi.rs and include/save_relay.h declare different structs"
    );
    for ((name, rust_fields), (_, c_fields)) in rust.iter().zip(&c) {
        assert_eq!(
            rust_fields, c_fields,
            "{name}: src/ffi.rs (left) and include/save_relay.h (right) differ in field order, name or type"
        );
    }
}

#[cfg(feature = "ffi")]
fn c_field_size_align(ctype: &str) -> (usize, usize) {
    use std::ffi::{c_char, c_int};
    use std::mem::{align_of, size_of};
    if ctype.contains("(*)") || ctype.ends_with('*') {
        return (size_of::<*const ()>(), align_of::<*const ()>());
    }
    match ctype {
        "size_t" => (size_of::<usize>(), align_of::<usize>()),
        "int" => (size_of::<c_int>(), align_of::<c_int>()),
        "uint8_t" => (size_of::<u8>(), align_of::<u8>()),
        "uint16_t" => (size_of::<u16>(), align_of::<u16>()),
        "char" => (size_of::<c_char>(), align_of::<c_char>()),
        other => panic!("unhandled C field type for layout check: {other}"),
    }
}

/// Standard C struct layout (field offsets, total size, alignment) computed from the header.
#[cfg(feature = "ffi")]
fn c_struct_layout(fields: &[(String, String)]) -> (Vec<(String, usize)>, usize, usize) {
    let mut offset = 0usize;
    let mut max_align = 1usize;
    let mut offsets = Vec::with_capacity(fields.len());
    for (name, ctype) in fields {
        let (size, align) = c_field_size_align(ctype);
        max_align = max_align.max(align);
        let rem = offset % align;
        if rem != 0 {
            offset += align - rem;
        }
        offsets.push((name.clone(), offset));
        offset += size;
    }
    let rem = offset % max_align;
    if rem != 0 {
        offset += max_align - rem;
    }
    (offsets, offset, max_align)
}

#[cfg(feature = "ffi")]
#[test]
fn repr_c_struct_sizes_and_offsets_match_the_header_layout() {
    use save_relay::ffi::{SaveRelayHost, SaveRelayHttpRequest};
    use std::mem::{align_of, offset_of, size_of};

    let header = std::fs::read_to_string("include/save_relay.h").unwrap();
    let structs = header_structs(&header);
    let find = |target: &str| {
        structs
            .iter()
            .find(|(name, _)| name == target)
            .map(|(_, fields)| c_struct_layout(fields))
            .unwrap_or_else(|| panic!("include/save_relay.h has no struct {target}"))
    };

    let (host_offsets, host_size, host_align) = find("SaveRelayHost");
    assert_eq!(size_of::<SaveRelayHost>(), host_size, "SaveRelayHost size");
    assert_eq!(
        align_of::<SaveRelayHost>(),
        host_align,
        "SaveRelayHost alignment"
    );
    let rust_host_offsets: Vec<(String, usize)> = vec![
        ("user_data".into(), offset_of!(SaveRelayHost, user_data)),
        ("home".into(), offset_of!(SaveRelayHost, home)),
        ("data".into(), offset_of!(SaveRelayHost, data)),
        ("config".into(), offset_of!(SaveRelayHost, config)),
        ("documents".into(), offset_of!(SaveRelayHost, documents)),
        ("cred_get".into(), offset_of!(SaveRelayHost, cred_get)),
        ("cred_set".into(), offset_of!(SaveRelayHost, cred_set)),
        ("cred_delete".into(), offset_of!(SaveRelayHost, cred_delete)),
        ("http".into(), offset_of!(SaveRelayHost, http)),
    ];
    assert_eq!(
        rust_host_offsets, host_offsets,
        "SaveRelayHost field offsets"
    );

    let (req_offsets, req_size, req_align) = find("SaveRelayHttpRequest");
    assert_eq!(
        size_of::<SaveRelayHttpRequest>(),
        req_size,
        "SaveRelayHttpRequest size"
    );
    assert_eq!(
        align_of::<SaveRelayHttpRequest>(),
        req_align,
        "SaveRelayHttpRequest alignment"
    );
    let rust_req_offsets: Vec<(String, usize)> = vec![
        ("method".into(), offset_of!(SaveRelayHttpRequest, method)),
        ("url".into(), offset_of!(SaveRelayHttpRequest, url)),
        ("headers".into(), offset_of!(SaveRelayHttpRequest, headers)),
        ("body".into(), offset_of!(SaveRelayHttpRequest, body)),
        (
            "body_len".into(),
            offset_of!(SaveRelayHttpRequest, body_len),
        ),
        (
            "max_response_bytes".into(),
            offset_of!(SaveRelayHttpRequest, max_response_bytes),
        ),
    ];
    assert_eq!(
        rust_req_offsets, req_offsets,
        "SaveRelayHttpRequest field offsets"
    );
}

#[test]
fn the_ask_callback_typedef_matches_between_rust_and_the_header_and_documents_malloc_free() {
    let source = std::fs::read_to_string("src/ffi.rs").unwrap();
    let header = std::fs::read_to_string("include/save_relay.h").unwrap();

    let rust_def = source
        .split("pub type SaveRelayAskFn =")
        .nth(1)
        .expect("src/ffi.rs lacks pub type SaveRelayAskFn")
        .split(';')
        .next()
        .unwrap();
    assert_eq!(
        compact(rust_def),
        compact(r#"Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char>"#),
        "SaveRelayAskFn Rust typedef changed: {rust_def}"
    );
    assert!(
        compact(&header).contains(&compact(
            "typedef char *(*SaveRelayAskFn)(void *user_data, const char *request_json);"
        )),
        "include/save_relay.h lacks matching SaveRelayAskFn typedef"
    );
    let ask_doc = header
        .split("typedef char *(*SaveRelayAskFn)")
        .next()
        .unwrap()
        .rsplit("PROMPT BRIDGE")
        .next()
        .expect("include/save_relay.h lacks PROMPT BRIDGE section before SaveRelayAskFn");
    for required in ["malloc", "free", "NULL", "CALLBACKS RETURN NORMALLY"] {
        assert!(
            ask_doc.contains(required),
            "SaveRelayAskFn header comment must document `{required}`"
        );
    }
}

/// Verify `include/save_relay.h` defines `SAVE_RELAY_HUB_VERSION 1`, declares all six
/// `save_relay_hub_*` entry points, and documents two-step pairing, disabled-feature fallback, and
/// sharing the game-files download slot (`save_relay_game_files_progress` / `_cancel`) (#532, #534).
#[test]
fn the_header_declares_hub_version_all_hub_functions_and_shared_slot_rules() {
    let header = std::fs::read_to_string("include/save_relay.h").unwrap();
    assert!(
        header.contains("#define SAVE_RELAY_HUB_VERSION 1"),
        "include/save_relay.h lacks `#define SAVE_RELAY_HUB_VERSION 1`"
    );
    let stripped = compact(&without_comments(&header));
    for decl in [
        "int save_relay_hub_version(void);",
        "char *save_relay_hub_discover(const char *app_id, uint32_t timeout_ms);",
        "char *save_relay_hub_paired(const char *app_id);",
        "char *save_relay_hub_pair_start(const char *app_id, const char *address, const char *hub_name);",
        "char *save_relay_hub_pair_finish(int accept);",
        "char *save_relay_hub_pull(const char *app_id, const char *address, const char *dest_dir, const char *state_dir);",
    ] {
        assert!(
            stripped.contains(&compact(decl)),
            "include/save_relay.h lacks declaration: {decl}"
        );
    }
    let hub_doc = header
        .split("#define SAVE_RELAY_HUB_VERSION 1")
        .next()
        .unwrap()
        .rsplit("Phone home-network hub")
        .next()
        .expect("include/save_relay.h lacks Phone home-network hub doc section");
    for required in [
        "built without the hub feature",
        "save_relay_game_files_progress",
        "save_relay_game_files_cancel",
        "cred_set",
        "peers.json",
        "hub.json",
    ] {
        assert!(
            hub_doc.contains(required),
            "hub header section must document `{required}`"
        );
    }
}
