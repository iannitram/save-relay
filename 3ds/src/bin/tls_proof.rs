//! Console TLS proof binary (`save-relay-tls-proof.3dsx`, #623): verifies TLS 1.2+ certificate and
//! host-name checks on a real Nintendo 3DS and writes the token-free report to
//! `sdmc:/save-relay-tls-proof.txt`.

#[cfg(target_os = "horizon")]
mod horizon_app {
    use ctru::prelude::*;
    use ctru::services::romfs::RomFS;
    use save_relay_3ds::http::CurlTransport;
    use save_relay_3ds::tls_proof::{
        run_proof, write_report_file, TlsProofReport, TlsProofTargets, PROOF_OUTPUT_PATH,
        PROOF_USER_AGENT,
    };
    use std::io::Write;
    use std::path::Path;

    /// Initialize 3DS services (`Apt`, `Gfx`, `Hid`, `RomFS`, `Soc`), run the three live TLS proof
    /// checks, print the report on screen, save it to `sdmc:/save-relay-tls-proof.txt`, and wait
    /// for `START` to return to the Homebrew Launcher.
    pub fn run() {
        let apt = Apt::new().expect("APT service");
        let gfx = Gfx::new().expect("GFX service");
        let mut hid = Hid::new().expect("HID service");
        let _romfs = RomFS::new().ok();
        let soc = Soc::new();

        let top_console = Console::new(gfx.top_screen.borrow_mut());
        let bottom_console = Console::new(gfx.bottom_screen.borrow_mut());

        top_console.select();
        top_console.clear();
        println!("save-relay 3DS TLS proof (#623)");
        println!("Running verified TLS checks...");
        let _ = std::io::stdout().flush();

        bottom_console.select();
        bottom_console.clear();
        println!("Checking:");
        println!("1. api.dropboxapi.com");
        println!("2. content.dropboxapi.com");
        println!("3. oauth2.googleapis.com");
        println!("4. www.googleapis.com");
        println!("5. wrong.host.badssl.com");
        println!("6. expired.badssl.com");
        let _ = std::io::stdout().flush();
        gfx.wait_for_vblank();

        let report = match soc {
            Ok(_soc_guard) => match CurlTransport::new(PROOF_USER_AGENT) {
                Ok(transport) => run_proof(&transport, &TlsProofTargets::live()),
                Err(err) => TlsProofReport::transport_unavailable(&err.to_string()),
            },
            Err(err) => {
                TlsProofReport::transport_unavailable(&format!("SOC Wi-Fi init failed: {err}"))
            }
        };

        let write_outcome = write_report_file(Path::new(PROOF_OUTPUT_PATH), &report);

        top_console.select();
        top_console.clear();
        for line in report.format_lines() {
            println!("{line}");
        }
        let _ = std::io::stdout().flush();

        bottom_console.select();
        bottom_console.clear();
        match write_outcome {
            Ok(()) => println!("Saved: {PROOF_OUTPUT_PATH}"),
            Err(err) => println!("SD write failed: {err}"),
        }
        println!();
        println!("Press START to exit.");
        let _ = std::io::stdout().flush();

        while apt.main_loop() {
            hid.scan_input();
            if hid.keys_down().contains(KeyPad::START) {
                break;
            }
            gfx.wait_for_vblank();
        }
    }
}

/// Launch the 3DS TLS proof app on Nintendo 3DS (`horizon`).
#[cfg(target_os = "horizon")]
fn main() {
    horizon_app::run();
}

/// No-op host binary stub so `cargo check`, `cargo clippy --all-targets`, and `cargo test` succeed
/// off-console.
#[cfg(not(target_os = "horizon"))]
fn main() {
    let _ = save_relay_3ds::tls_proof::PROOF_OUTPUT_PATH;
}
