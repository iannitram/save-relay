#[cfg(target_os = "horizon")]
fn main() {
    save_relay_3ds::ui::run();
}

#[cfg(not(target_os = "horizon"))]
fn main() {}
