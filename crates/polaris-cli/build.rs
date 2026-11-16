//! Windows reserves 1 MiB for the main thread; macOS and Linux give 8 MiB.
//! `#[tokio::main]` keeps the whole CLI future (the TUI and turn loops run on
//! this thread) on that stack, and a debug build outgrows 1 MiB, so the
//! product binary reserves the same 8 MiB as Unix.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // ponytail: MSVC only (the supported Windows target, D7); a GNU
        // target would need `-Wl,--stack,8388608` instead.
        println!("cargo:rustc-link-arg-bin=polaris=/STACK:8388608");
    }
}
