//! Local voice samples for later personal fine-tuning (SAGA-616, ADR 0011).
//!
//! When the user opts in (`Settings::voice_samples_enabled`), a successful
//! dictation leaves a 16 kHz mono WAV and a JSON sidecar with its transcript in
//! one folder on this computer. Nothing here touches the network; the folder
//! is only ever read by the user, the CLI (`sagascript voice-samples`) or a
//! later local training run.
//!
//! Storage: one `<id>.wav` and one `<id>.json` per sample, each published with
//! [`fsutil::publish_new`]. The WAV is written first and the JSON last, so the
//! JSON is the commit marker: [`list`] ignores a WAV without one and
//! [`prune`] sweeps it once it is a minute old. Every operation touches single
//! files and tolerates a file another process removed, so the app and the CLI
//! can run at the same time without a lock.
//!
//! Privacy: text and audio never reach a log, errors are scrubbed of absolute
//! paths, the folder is created `0700` and the files `0600` on Unix.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::audio::wav::encode_wav;
use crate::fsutil;
use crate::path_scrub::scrub_paths;

/// Environment variable that moves the folder (isolated CLI sessions, tests).
pub const DIR_ENV: &str = "SAGASCRIPT_VOICE_SAMPLES_DIR";
const DIR_NAME: &str = "VoiceSamples";
/// The sample rate of every stored WAV.
pub const SAMPLE_RATE: u32 = 16_000;
/// Clips shorter than this carry too little speech to train on.
pub const MIN_SECONDS: f64 = 1.0;
/// Clips longer than this are unwieldy for fine-tuning batches.
pub const MAX_SECONDS: f64 = 30.0;
/// How long a WAV without its JSON is left alone: a save in flight writes the
/// WAV first, so a younger one may still be completing.
const ORPHAN_GRACE: std::time::Duration = std::time::Duration::from_secs(60);
/// Default cap of the folder in megabytes.
pub const DEFAULT_MAX_MB: u32 = 2048;

#[derive(Debug, Error)]
pub enum VoiceSampleError {
    #[error("No voice sample with id {0}")]
    NotFound(String),
    #[error("Invalid voice sample id")]
    InvalidId,
    #[error("The corrected text is empty")]
    EmptyText,
    #[error("Voice sample storage failed: {0}")]
    Io(String),
}

impl VoiceSampleError {
    fn io(error: impl std::fmt::Display) -> Self {
        Self::Io(scrub_paths(&error.to_string()))
    }

    /// Stable machine-readable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "voice_sample_not_found",
            Self::InvalidId => "voice_sample_invalid_id",
            Self::EmptyText => "voice_sample_empty_text",
            Self::Io(_) => "voice_sample_io",
        }
    }
}

/// The sidecar of one sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceSample {
    pub id: String,
    /// UTC, RFC 3339 with milliseconds.
    pub recorded_at: String,
    pub language: String,
    pub model: String,
    pub duration_s: f64,
    /// What the engine returned, before dictionary corrections.
    pub raw_text: String,
    /// What was pasted (raw text after dictionary corrections).
    pub text: String,
    /// The right text, when the user supplied one with [`correct`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrected_text: Option<String>,
}

impl VoiceSample {
    /// The best known transcript: the correction, else the pasted text.
    pub fn target_text(&self) -> &str {
        self.corrected_text.as_deref().unwrap_or(&self.text)
    }
}

/// What a dictation hands over.
pub struct NewSample<'a> {
    pub audio: &'a [f32],
    pub language: &'a str,
    pub model: &'a str,
    pub raw_text: &'a str,
    pub text: &'a str,
}

/// Totals of the folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    pub count: usize,
    pub corrected: usize,
    pub total_seconds: f64,
    pub total_bytes: u64,
}

/// The folder in use: [`DIR_ENV`] if set, else `<app data>/Sagascript/VoiceSamples`.
pub fn dir() -> PathBuf {
    match std::env::var_os(DIR_ENV) {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        // Beside the models (`<data>/Sagascript/Models`); the layering test keeps
        // the settings store out of this module.
        _ => dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Sagascript")
            .join(DIR_NAME),
    }
}

/// Whether a clip of `seconds` is worth keeping.
pub fn duration_is_usable(seconds: f64) -> bool {
    (MIN_SECONDS..=MAX_SECONDS).contains(&seconds)
}

/// The cap in bytes for a setting in megabytes (0 = nothing is saved).
pub fn max_bytes(max_mb: u32) -> u64 {
    u64::from(max_mb) * 1024 * 1024
}

/// Whether `id` has the shape [`new_id`] generates: 17 digits (UTC time to the
/// millisecond), `-`, 6 lowercase hex digits. Every operation, destructive
/// cleanup included, only touches files named like this, so an unrelated file
/// in a folder chosen through [`DIR_ENV`] is never taken for a sample.
fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 24
        && bytes[..17].iter().all(u8::is_ascii_digit)
        && bytes[17] == b'-'
        && bytes[18..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

fn json_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn wav_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.wav"))
}

/// Path of a sample's WAV, for the CLI's `export`.
pub fn audio_path(dir: &Path, id: &str) -> Result<PathBuf, VoiceSampleError> {
    if !valid_id(id) {
        return Err(VoiceSampleError::InvalidId);
    }
    let path = wav_path(dir, id);
    if path.is_file() {
        Ok(path)
    } else {
        Err(VoiceSampleError::NotFound(id.to_string()))
    }
}

fn new_id() -> String {
    let stamp: String = crate::timestamp::utc_now_millis()
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let unique = uuid::Uuid::new_v4().simple().to_string();
    format!("{stamp}-{}", &unique[..6])
}

fn ensure_dir(dir: &Path) -> Result<(), VoiceSampleError> {
    fs::create_dir_all(dir).map_err(VoiceSampleError::io)?;
    restrict(dir, 0o700);
    Ok(())
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) {}

/// Save one sample, then prune the folder to `max_bytes`. Returns `None`
/// without writing when the clip is outside the usable length, has no text, or
/// the cap is zero.
pub fn record(
    dir: &Path,
    sample: &NewSample<'_>,
    max_bytes: u64,
) -> Result<Option<VoiceSample>, VoiceSampleError> {
    let duration_s = sample.audio.len() as f64 / f64::from(SAMPLE_RATE);
    if max_bytes == 0 || !duration_is_usable(duration_s) || sample.text.trim().is_empty() {
        return Ok(None);
    }
    ensure_dir(dir)?;
    let entry = VoiceSample {
        id: new_id(),
        recorded_at: crate::timestamp::utc_now_millis(),
        language: sample.language.to_string(),
        model: sample.model.to_string(),
        duration_s,
        raw_text: sample.raw_text.to_string(),
        text: sample.text.to_string(),
        corrected_text: None,
    };
    let wav = wav_path(dir, &entry.id);
    fsutil::publish_new(&wav, &encode_wav(sample.audio)).map_err(VoiceSampleError::io)?;
    restrict(&wav, 0o600);
    let json = json_path(dir, &entry.id);
    let bytes = serde_json::to_vec_pretty(&entry).map_err(VoiceSampleError::io)?;
    if let Err(error) = fsutil::publish_new(&json, &bytes) {
        let _ = fs::remove_file(&wav);
        return Err(VoiceSampleError::io(error));
    }
    restrict(&json, 0o600);
    prune(dir, max_bytes)?;
    Ok(Some(entry))
}

fn read_sidecar(path: &Path) -> Option<VoiceSample> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Every complete sample, oldest first. A missing folder is empty.
pub fn list(dir: &Path) -> Vec<VoiceSample> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut samples: Vec<VoiceSample> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| read_sidecar(&path))
        .filter(|sample| valid_id(&sample.id) && wav_path(dir, &sample.id).is_file())
        .collect();
    samples.sort_by(|a, b| a.id.cmp(&b.id));
    samples
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn sample_bytes(dir: &Path, id: &str) -> u64 {
    file_len(&wav_path(dir, id)) + file_len(&json_path(dir, id))
}

/// Totals of the folder.
pub fn status(dir: &Path) -> Status {
    let samples = list(dir);
    Status {
        count: samples.len(),
        corrected: samples
            .iter()
            .filter(|s| s.corrected_text.is_some())
            .count(),
        total_seconds: samples.iter().map(|s| s.duration_s).sum(),
        total_bytes: samples.iter().map(|s| sample_bytes(dir, &s.id)).sum(),
    }
}

/// Set the right text of a sample.
pub fn correct(dir: &Path, id: &str, text: &str) -> Result<VoiceSample, VoiceSampleError> {
    if !valid_id(id) {
        return Err(VoiceSampleError::InvalidId);
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(VoiceSampleError::EmptyText);
    }
    let path = json_path(dir, id);
    let mut sample =
        read_sidecar(&path).ok_or_else(|| VoiceSampleError::NotFound(id.to_string()))?;
    sample.corrected_text = Some(text.to_string());
    let bytes = serde_json::to_vec_pretty(&sample).map_err(VoiceSampleError::io)?;
    // Same-directory staging then rename: a reader sees the old or the new
    // sidecar, never half of one.
    let staging = tempfile::NamedTempFile::new_in(dir).map_err(VoiceSampleError::io)?;
    fs::write(staging.path(), &bytes).map_err(VoiceSampleError::io)?;
    restrict(staging.path(), 0o600);
    staging
        .persist(&path)
        .map_err(|error| VoiceSampleError::io(error.error))?;
    Ok(sample)
}

/// Delete one sample (JSON first, so it never lists half-deleted).
pub fn delete(dir: &Path, id: &str) -> Result<(), VoiceSampleError> {
    if !valid_id(id) {
        return Err(VoiceSampleError::InvalidId);
    }
    let json = json_path(dir, id);
    if !json.is_file() {
        return Err(VoiceSampleError::NotFound(id.to_string()));
    }
    fs::remove_file(&json).map_err(VoiceSampleError::io)?;
    match fs::remove_file(wav_path(dir, id)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VoiceSampleError::io(error)),
    }
}

/// Delete every sample (and leftovers of interrupted saves), then the folder
/// if nothing else is in it. Files that are not ours are never touched.
/// Returns how many samples went.
pub fn delete_all(dir: &Path) -> Result<usize, VoiceSampleError> {
    let count = list(dir).len();
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(0);
    };
    for path in entries.filter_map(Result::ok).map(|e| e.path()) {
        let ours = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(valid_id)
            && path
                .extension()
                .is_some_and(|ext| ext == "wav" || ext == "json");
        if ours {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(VoiceSampleError::io(error)),
            }
        }
    }
    // Fails (and is ignored) when the folder holds anything else.
    let _ = fs::remove_dir(dir);
    Ok(count)
}

/// Bring the folder under `max_bytes`: orphan WAVs go first, then the oldest
/// samples without a correction, then the oldest corrected ones.
pub fn prune(dir: &Path, max_bytes: u64) -> Result<(), VoiceSampleError> {
    if let Ok(entries) = fs::read_dir(dir) {
        for path in entries.filter_map(Result::ok).map(|e| e.path()) {
            // A WAV is orphaned only once no save can still be finishing it.
            let old_enough = fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age >= ORPHAN_GRACE);
            let orphan = old_enough
                && path.extension().is_some_and(|ext| ext == "wav")
                && path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|id| valid_id(id) && !json_path(dir, id).is_file());
            if orphan {
                let _ = fs::remove_file(&path);
            }
        }
    }
    let samples = list(dir);
    let mut total: u64 = samples.iter().map(|s| sample_bytes(dir, &s.id)).sum();
    let (plain, corrected): (Vec<_>, Vec<_>) = samples
        .iter()
        .partition(|sample| sample.corrected_text.is_none());
    for sample in plain.into_iter().chain(corrected) {
        if total <= max_bytes {
            break;
        }
        let bytes = sample_bytes(dir, &sample.id);
        match delete(dir, &sample.id) {
            Ok(()) | Err(VoiceSampleError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        total = total.saturating_sub(bytes);
    }
    Ok(())
}

/// A finished dictation, owned so a worker thread can save it.
pub struct PendingSample {
    pub audio: Vec<f32>,
    pub language: String,
    pub model: String,
    pub raw_text: String,
    pub text: String,
}

/// The byte cap to save under, or `None` when the user has not opted in (or
/// set the cap to 0).
pub fn cap_for(settings: &crate::settings::Settings) -> Option<u64> {
    (settings.voice_samples_enabled && settings.voice_samples_max_mb > 0)
        .then(|| max_bytes(settings.voice_samples_max_mb))
}

/// Save `sample` on a short-lived thread so dictation never waits for the
/// disk. A failure is logged as a code only: no text, audio or path.
pub fn save_in_background(sample: PendingSample, max_bytes: u64) {
    let spawned = std::thread::Builder::new()
        .name("voice-sample-save".into())
        .spawn(move || {
            let new = NewSample {
                audio: &sample.audio,
                language: &sample.language,
                model: &sample.model,
                raw_text: &sample.raw_text,
                text: &sample.text,
            };
            match record(&dir(), &new, max_bytes) {
                Ok(Some(saved)) => {
                    tracing::info!(duration_s = saved.duration_s, "Voice sample saved")
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(code = error.code(), "Voice sample not saved"),
            }
        });
    if spawned.is_err() {
        tracing::warn!("Voice sample not saved: could not start the worker");
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
