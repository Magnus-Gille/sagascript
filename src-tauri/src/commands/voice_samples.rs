//! The Settings window's side of the local voice samples (SAGA-616, ADR 0011):
//! the totals, "show folder" and "delete all". The setters of the two settings
//! are in `settings.rs`; the CLI equivalent is `sagascript voice-samples`.

use sagascript_core::voice_samples;
use tracing::info;

use crate::command_error::CommandError;

#[derive(Debug, Clone, serde::Serialize)]
pub struct VoiceSamplesStatus {
    pub count: u32,
    pub corrected: u32,
    pub total_seconds: f64,
    pub total_bytes: u64,
    /// The folder the samples are kept in, shown so the user knows where.
    pub folder: String,
}

fn status_in(dir: &std::path::Path) -> VoiceSamplesStatus {
    let status = voice_samples::status(dir);
    VoiceSamplesStatus {
        count: u32::try_from(status.count).unwrap_or(u32::MAX),
        corrected: u32::try_from(status.corrected).unwrap_or(u32::MAX),
        total_seconds: status.total_seconds,
        total_bytes: status.total_bytes,
        folder: dir.display().to_string(),
    }
}

fn blocking_error(error: tokio::task::JoinError) -> CommandError {
    CommandError::task_failed(error.to_string())
}

/// Totals of the saved voice samples.
#[tauri::command]
pub async fn get_voice_samples_status() -> Result<VoiceSamplesStatus, CommandError> {
    tokio::task::spawn_blocking(|| status_in(&voice_samples::dir()))
        .await
        .map_err(blocking_error)
}

/// Delete every saved voice sample and their folder.
#[tauri::command]
pub async fn delete_voice_samples() -> Result<(), CommandError> {
    let count = tokio::task::spawn_blocking(|| voice_samples::delete_all(&voice_samples::dir()))
        .await
        .map_err(blocking_error)?
        .map_err(|error| {
            CommandError::Io("Could not delete the voice samples.".into()).because(error)
        })?;
    info!(count, "Voice samples deleted");
    Ok(())
}

/// Show the voice-sample folder in Finder or Explorer.
#[tauri::command]
pub async fn reveal_voice_samples() -> Result<(), CommandError> {
    let dir = voice_samples::dir();
    let target = dir.clone();
    tokio::task::spawn_blocking(move || std::fs::create_dir_all(&target))
        .await
        .map_err(blocking_error)?
        .map_err(|error| {
            CommandError::Io("Could not open the voice sample folder.".into()).because(error)
        })?;
    super::recording::reveal_in_file_manager(&dir)
}

#[cfg(test)]
#[path = "voice_samples_tests.rs"]
mod tests;
