//! Links devkitPro's curl, mbedTLS, zlib and libctru archives into a console build; does
//! nothing on a host.
//!
//! Adapted from dwalker109/cloudpoint (MIT licence, Copyright (c) 2026 dwalker109),
//! `cloudpoint_lib/build.rs` and `cloudpoint_app/build.rs` at commit
//! 51a71d61b107fa92ed014f0b05f8a7c006f7f851; the full licence text is in `NOTICE`.

/// Emit linker search paths, the `-u fchown` shim retention flag, and the static archive group on `armv6k-nintendo-3ds`.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DEVKITPRO");
    let target = std::env::var("TARGET").unwrap_or_default();
    if target == "armv6k-nintendo-3ds" {
        let devkitpro = std::env::var("DEVKITPRO").expect("DEVKITPRO not set");
        println!("cargo:rustc-link-search=native={devkitpro}/portlibs/3ds/lib");
        println!("cargo:rustc-link-search=native={devkitpro}/libctru/lib");

        // Match ctru-sys/build.rs so debug (`-lctrud`) and release (`-lctru`) console builds link
        // the same libctru archive inside the static group.
        let cargo_rustflags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
        let rustflags_libctru = cargo_rustflags
            .split('\x1F')
            .find(|flag| flag.starts_with("-lctru"))
            .and_then(|flag| flag.strip_prefix("-l"));
        let linked_libctru = rustflags_libctru.unwrap_or_else(|| {
            let debuginfo = std::env::var("DEBUG").unwrap_or_default();
            match debuginfo.as_str() {
                "0" | "false" | "none" => "ctru",
                _ => "ctrud",
            }
        });

        // devkitARM's libsysbase omits `fchown`, which Rust's `std::os::unix::fs::fchown`
        // (referenced by `craft-atomic`) calls. Force GNU ld to retain our ENOSYS shim from
        // `libsave_relay_3ds.rlib` before scanning `libstd.rlib`.
        println!("cargo:rustc-link-arg=-Wl,-u,fchown");

        // Group the static portlibs, libctru and newlib (`libc`, `libm`) at the end of the linker
        // command line so GNU ld resolves `libcurl.a <-> libmbedtls.a <-> libmbedx509.a <->
        // libmbedcrypto.a / libz.a <-> libctru.a <-> libc.a` regardless of crate archive order.
        println!("cargo:rustc-link-arg=-Wl,--start-group");
        println!("cargo:rustc-link-arg=-Wl,-lcurl");
        println!("cargo:rustc-link-arg=-Wl,-lmbedtls");
        println!("cargo:rustc-link-arg=-Wl,-lmbedx509");
        println!("cargo:rustc-link-arg=-Wl,-lmbedcrypto");
        println!("cargo:rustc-link-arg=-Wl,-lz");
        println!("cargo:rustc-link-arg=-Wl,-l{linked_libctru}");
        println!("cargo:rustc-link-arg=-Wl,-lc");
        println!("cargo:rustc-link-arg=-Wl,-lm");
        println!("cargo:rustc-link-arg=-Wl,--end-group");
    }
}
