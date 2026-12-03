//! SAGA-589: the whisper.cpp in the build must be the patched one. Without the patch, a very short
//! final window aborts the whole process (SIGABRT) inside the DTW median filter, which no Rust
//! code can catch. A native regression test needs model weights, so this guards the wiring: the
//! workspace patches `whisper-rs-sys` to the vendored copy, and that copy carries the fix.

use std::fs;
use std::path::PathBuf;

fn src_tauri() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn whisper_rs_sys_is_patched_to_the_vendored_copy() {
    let manifest = fs::read_to_string(src_tauri().join("Cargo.toml")).expect("workspace manifest");
    assert!(
        manifest
            .lines()
            .any(|line| line.trim() == r#"whisper-rs-sys = { path = "vendor/whisper-rs-sys" }"#),
        "[patch.crates-io] must point whisper-rs-sys at vendor/whisper-rs-sys"
    );
}

#[test]
fn the_vendored_whisper_cpp_narrows_the_dtw_filter_instead_of_asserting() {
    let source =
        fs::read_to_string(src_tauri().join("vendor/whisper-rs-sys/whisper.cpp/src/whisper.cpp"))
            .expect("vendored whisper.cpp");
    assert!(
        source.contains("backport of ggml-org/whisper.cpp#4096")
            && source.contains("while (mf_width >= n_audio_tokens && mf_width > 1) {")
            && source.contains("mf_width -= 2;")
            && source.contains("median_filter_user_data mf_user_data = {mf_width};")
            && source.contains("if (n_audio_tokens > mf_width) {"),
        "the DTW median filter must be narrowed to short windows (vendor/whisper-rs-sys/PATCHES.md)"
    );
}
