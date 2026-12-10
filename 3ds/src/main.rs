#[cfg(target_os = "horizon")]
fn main() {
    use ctru::prelude::*;

    let apt = Apt::new().unwrap();
    let gfx = Gfx::new().unwrap();
    let mut hid = Hid::new().unwrap();
    let _console = Console::new(gfx.top_screen.borrow_mut());

    println!(
        "save-relay {}: Press START to exit",
        env!("CARGO_PKG_VERSION")
    );

    while apt.main_loop() {
        hid.scan_input();
        if hid.keys_down().contains(KeyPad::START) {
            break;
        }
        gfx.wait_for_vblank();
    }
}

#[cfg(not(target_os = "horizon"))]
fn main() {}
