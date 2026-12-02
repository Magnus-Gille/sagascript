# Patched copy of whisper-rs-sys 0.14.1

Vendored from crates.io (`whisper-rs-sys` 0.14.1, unchanged except as listed here) and
selected with `[patch.crates-io]` in `src-tauri/Cargo.toml`.

## Changes

- `whisper.cpp/src/whisper.cpp`, `whisper_exp_compute_token_level_timestamps_dtw`: the DTW
  median filter is narrowed to fit a very short window instead of tripping
  `WHISPER_ASSERT(filter_width < a->ne[2])`, which called `abort()` (SIGABRT, exit -6) and
  could not be caught (SAGA-589). This backports the idea of ggml-org/whisper.cpp#4096
  ("narrow the DTW median filter instead of asserting on short windows"), merged upstream
  after whisper-rs-sys 0.15.0, so no released binding has it yet.

## Removal

Delete this directory and the `whisper-rs-sys` entry of `[patch.crates-io]` once a
`whisper-rs-sys` release bundles a whisper.cpp that contains #4096 and `whisper-rs` depends on it.
