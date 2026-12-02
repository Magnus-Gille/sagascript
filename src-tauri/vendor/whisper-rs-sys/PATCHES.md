# Patched copy of whisper-rs-sys 0.14.1

Vendored from crates.io (`whisper-rs-sys` 0.14.1, unchanged except as listed here) and
selected with `[patch.crates-io]` in `src-tauri/Cargo.toml`.

## Changes

- `whisper.cpp/src/whisper.cpp`, `whisper_exp_compute_token_level_timestamps_dtw`: the DTW
  median filter is narrowed to fit a very short window instead of tripping
  `WHISPER_ASSERT(filter_width < a->ne[2])`, which called `abort()` (SIGABRT, exit -6) and
  could not be caught (SAGA-589). This backports the idea of ggml-org/whisper.cpp#4096
  ("narrow the DTW median filter instead of asserting on short windows"), merged upstream
  after whisper-rs-sys 0.15.0 (2026-03-12, which still has the assert), so no released binding has it
  yet. The narrowing here is our own, written from the idea of #4096; it may differ slightly from the
  merged upstream change in how short windows are smoothed.

## Checking the copy

Apart from the change above and this file, the directory is byte-identical to the crates.io
`whisper-rs-sys` 0.14.1 crate (`cargo` no longer checksums it, since it is a path source). To check:
download `https://static.crates.io/crates/whisper-rs-sys/whisper-rs-sys-0.14.1.crate`, unpack it and
`diff -r` it against this directory.

## Removal

Delete this directory and the `whisper-rs-sys` entry of `[patch.crates-io]` once a `whisper-rs-sys`
release newer than 0.15.0 bundles a whisper.cpp that contains #4096 (merged 2026-10-19) and
`whisper-rs` depends on it. Check the bundled `median_filter` call site; do not go by version number
alone: 0.15.0 does not have the fix.
