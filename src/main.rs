//! `save-relay`: see `cli` for the commands.

use std::io::{IsTerminal, Write};

/// The licence and the notice travel inside the binary (#374): the Windows and Linux release
/// assets are bare executables, so this is how they carry them. `scripts/release-assets-check.sh`
/// looks for every line of both files in each binary.
static LICENCES: &str = concat!(include_str!("../LICENSE"), "\n", include_str!("../NOTICE"));

fn main() {
    // Keeps the text in an optimized, stripped build: nothing else reads it.
    std::hint::black_box(LICENCES);
    let raw: Vec<_> = std::env::args_os().skip(1).collect();
    let mut stdout = std::io::stdout();
    let json = raw.iter().any(|arg| arg == "--json");
    let args: Vec<String> = match raw.into_iter().map(|arg| arg.into_string()).collect() {
        Ok(args) => args,
        Err(_) => {
            let code = save_relay::cli::non_utf8_argument(json, &mut stdout);
            let _ = stdout.flush();
            std::process::exit(code);
        }
    };
    let code = match save_relay::cli::refuse_terminal_password(
        &args,
        std::io::stdin().is_terminal(),
        &mut stdout,
    ) {
        Some(code) => code,
        None => save_relay::cli::run(&args, &mut std::io::stdin(), &mut stdout),
    };
    let _ = stdout.flush();
    std::process::exit(code);
}
