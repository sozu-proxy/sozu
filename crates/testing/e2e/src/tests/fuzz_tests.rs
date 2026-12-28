//! Integration test that runs fuzz targets for a bounded time.
//! Requires: cargo-fuzz installed, nightly Rust toolchain.
//!
//! Each registered target (one `#[test]` wrapper per cargo-fuzz target
//! below) runs 10 s of fuzzing and is part of the default `cargo test`
//! run. When the nightly toolchain or `cargo-fuzz` is not
//! available — common on developer machines without `rustup` nightly
//! and on CI legs that lack the install step — the tests log a notice
//! and return cleanly rather than panicking, so the rest of the e2e
//! suite still runs. To enable the conformance gate locally, install
//! the prerequisites with `rustup toolchain install nightly` and
//! `cargo install cargo-fuzz`.

use std::process::Command;

/// Probe whether the prerequisites (nightly toolchain + cargo-fuzz) are
/// available. Returns `Some(reason)` when the test should be skipped, with
/// a one-line human description of which prerequisite is missing.
fn fuzz_prereqs_missing() -> Option<&'static str> {
    if Command::new("rustup")
        .args(["which", "--toolchain", "nightly", "cargo"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_none()
    {
        return Some("nightly toolchain not installed — `rustup toolchain install nightly`");
    }
    if Command::new("cargo")
        .args(["+nightly", "fuzz", "--version"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_none()
    {
        return Some("cargo-fuzz not installed — `cargo install cargo-fuzz`");
    }
    None
}

/// Whether `kawa` has a vector scan for this processor. The crate has it only with
/// its feature `simd`, which this build may lack, so the processor is asked here.
fn has_vector_scan() -> bool {
    #[cfg(target_arch = "x86_64")]
    let has_one = std::is_x86_feature_detected!("sse4.2");
    #[cfg(not(target_arch = "x86_64"))]
    let has_one = cfg!(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ));
    has_one
}

/// Run a single fuzz target for `max_total_time=10` seconds. Skips
/// gracefully (with a stderr notice) when prerequisites are missing.
fn run_fuzz_target(target: &str) {
    if let Some(reason) = fuzz_prereqs_missing() {
        eprintln!("{target}: skipping fuzz run — {reason}");
        return;
    }
    let status = Command::new("cargo")
        .args([
            "+nightly",
            "fuzz",
            "run",
            // `cargo fuzz` otherwise looks for `fuzz/` at the repository root only.
            "--fuzz-dir",
            ".",
            target,
            "--",
            "-max_total_time=10",
        ])
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../fuzz"))
        .status()
        .expect("failed to spawn cargo fuzz despite prereq probe — environment race?");
    assert!(status.success(), "{target} exited with failure");
}

#[test]
fn fuzz_frame_parser() {
    run_fuzz_target("fuzz_frame_parser");
}

#[test]
fn fuzz_hpack_decoder() {
    run_fuzz_target("fuzz_hpack_decoder");
}

#[test]
fn fuzz_udp_flow() {
    run_fuzz_target("fuzz_udp_flow");
}

#[test]
fn fuzz_tcp_clienthello() {
    run_fuzz_target("fuzz_tcp_clienthello");
}

#[test]
fn fuzz_kawa_h1() {
    if !has_vector_scan() {
        eprintln!(
            "fuzz_kawa_h1: skipping fuzz run — no SSE4.2 or NEON here, so no two scans to compare"
        );
        return;
    }
    run_fuzz_target("fuzz_kawa_h1");
}
