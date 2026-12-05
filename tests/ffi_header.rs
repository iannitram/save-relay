//! `include/save_relay.h` is written by hand: every `#[no_mangle]` function in `src/ffi.rs`
//! must appear in it, with the same signature, and every `#[repr(C)]` struct must match its
//! header `typedef struct` field for field (order, names, types, callback signatures).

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
        "usize" => "size_t",
        "SaveRelayHost" => "SaveRelayHost",
        "SaveRelayHttpSink" => "SaveRelayHttpSink",
        "SaveRelayHttpRequest" => "SaveRelayHttpRequest",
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

/// Comments removed, so doc lines and `/* */` blocks never reach a parser.
fn without_comments(text: &str) -> String {
    let mut text = text.replace("\r\n", "\n");
    while let Some(start) = text.find("/*") {
        let end = start + text[start..].find("*/").expect("unterminated comment") + 2;
        text.replace_range(start..end, " ");
    }
    text.lines()
        .map(|line| line.split("//").next().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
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
        let body = rest.split_once('}').unwrap().0;
        let fields = body
            .split(';')
            .filter(|field| !field.trim().is_empty())
            .map(c_field)
            .collect();
        found.push((name.trim().to_string(), fields));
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
