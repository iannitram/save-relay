/// Launch the dual-screen `ctru-rs` homebrew UI when running on Nintendo 3DS (`horizon`).
#[cfg(target_os = "horizon")]
fn main() {
    save_relay_3ds::ui::run();
}

/// No-op host binary stub so `cargo check` and `cargo test` succeed off-console.
#[cfg(not(target_os = "horizon"))]
fn main() {}
