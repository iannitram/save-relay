// From dwalker109/cloudpoint (MIT licence, Copyright (c) 2026 dwalker109), patches/libz-sys/build.rs
// at commit 51a71d61b107fa92ed014f0b05f8a7c006f7f851; the full licence text is in save-relay's NOTICE.
fn main() {
    let target = std::env::var("TARGET").unwrap();

    if target == "armv6k-nintendo-3ds" {
        // Use the pre-built portlib
        let devkitpro = std::env::var("DEVKITPRO").expect("DEVKITPRO not set");
        let portlibs = format!("{devkitpro}/portlibs/3ds");
        println!("cargo:rustc-link-search=native={portlibs}/lib");
        println!("cargo:rustc-link-lib=static=z");
        println!("cargo:root={portlibs}");
        println!("cargo:include={portlibs}/include");
    } else {
        // Use real libz-sys behaviour
        println!("cargo:rustc-link-lib=z");
        println!("cargo:include=/usr/include");
        println!("cargo:root=/usr");
    }
}
