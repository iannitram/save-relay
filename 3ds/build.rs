//! Links devkitPro's mbedTLS and zlib portlibs into a console build; does nothing on a host.
//!
//! From dwalker109/cloudpoint (MIT licence, Copyright (c) 2026 dwalker109),
//! `cloudpoint_lib/build.rs` at commit 51a71d61b107fa92ed014f0b05f8a7c006f7f851; the full
//! licence text is in `NOTICE`.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DEVKITPRO");
    let target = std::env::var("TARGET").unwrap_or_default();
    if target == "armv6k-nintendo-3ds" {
        let devkitpro = std::env::var("DEVKITPRO").expect("DEVKITPRO not set");
        println!("cargo:rustc-link-search=native={devkitpro}/portlibs/3ds/lib");
        println!("cargo:rustc-link-lib=static=mbedtls");
        println!("cargo:rustc-link-lib=static=mbedx509");
        println!("cargo:rustc-link-lib=static=mbedcrypto");
        println!("cargo:rustc-link-lib=static=z");
    }
}
