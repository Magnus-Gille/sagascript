// Live capture is optional (`record` feature) so a pure batch-transcribe
// build carries no cpal — and on Linux, no ALSA.
#[cfg(feature = "record")]
pub mod capture;
pub mod decoder;
#[cfg(feature = "record")]
pub mod devices;
#[cfg(feature = "record")]
mod follow;
pub mod permission;
mod preflight;
pub mod resample;
pub mod speech;
pub mod wav;

pub use speech::{has_audio_signal, level_stats, LevelStats, FIRST_500_MS_SAMPLES};

#[cfg(feature = "record")]
pub use capture::AudioCaptureService;
