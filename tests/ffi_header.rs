//! `include/save_relay.h` is written by hand: every `#[no_mangle]` function in `src/ffi.rs`
//! must appear in it, with the same signature.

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
        "u8" => "uint8_t",
        "u16" => "uint16_t",
        "usize" => "size_t",
        "SaveRelayHost" => "SaveRelayHost",
        "SaveRelayHttpSink" => "SaveRelayHttpSink",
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
