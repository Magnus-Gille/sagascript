//! `sagascript voice-samples`: the local voice samples that opt-in dictation
//! saves for later personal fine-tuning (SAGA-616, ADR 0011). Everything here
//! reads and writes one folder on this computer; nothing is uploaded.

use std::fs;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use sagascript_core::error::DictationError;
use sagascript_core::voice_samples::{self as samples, VoiceSampleError};
use serde_json::json;

use crate::output::{errln, outln, Out};

#[derive(Args)]
pub struct VoiceSamplesArgs {
    #[command(subcommand)]
    pub action: VoiceSamplesAction,
}

#[derive(Subcommand)]
pub enum VoiceSamplesAction {
    /// Print the folder the samples are kept in.
    Path,
    /// Show how many samples there are, how long they are and how much disk they use.
    Status {
        /// Machine-readable JSON on stdout
        #[arg(long)]
        json: bool,
    },
    /// List the samples, oldest first.
    List {
        /// Machine-readable JSON on stdout
        #[arg(long)]
        json: bool,
    },
    /// Set the right text of a sample (used instead of what was pasted when training).
    Correct {
        /// Sample id from `voice-samples list`
        id: String,
        /// The text that should have been written
        text: String,
    },
    /// Copy the samples to a folder you choose: WAV files plus a manifest.jsonl for training.
    Export {
        /// An existing, empty folder or one that does not exist yet
        destination: PathBuf,
    },
    /// Delete one sample, or every sample with --all --yes.
    Delete {
        /// Sample id from `voice-samples list`
        id: Option<String>,
        /// Delete every sample and the folder itself
        #[arg(long, conflicts_with = "id")]
        all: bool,
        /// Confirm --all
        #[arg(long)]
        yes: bool,
    },
}

pub fn json_requested(action: &VoiceSamplesAction) -> bool {
    matches!(
        action,
        VoiceSamplesAction::Status { json: true } | VoiceSamplesAction::List { json: true }
    )
}

fn fail(error: VoiceSampleError) -> DictationError {
    DictationError::SettingsError(format!("{} ({})", error, error.code()))
}

pub fn run(args: VoiceSamplesArgs, out: &Out) -> Result<(), DictationError> {
    run_in(&samples::dir(), args.action, out)
}

fn run_in(dir: &Path, action: VoiceSamplesAction, out: &Out) -> Result<(), DictationError> {
    match action {
        VoiceSamplesAction::Path => outln!(out, "{}", dir.display())?,
        VoiceSamplesAction::Status { json } => {
            let status = samples::status(dir);
            if json {
                out.json(&status)?;
            } else {
                outln!(
                    out,
                    "{} samples ({} with a correction), {:.1} minutes, {:.1} MB",
                    status.count,
                    status.corrected,
                    status.total_seconds / 60.0,
                    status.total_bytes as f64 / (1024.0 * 1024.0)
                )?;
            }
        }
        VoiceSamplesAction::List { json } => {
            let list = samples::list(dir);
            if json {
                out.json(&list)?;
            } else {
                for sample in &list {
                    let mark = if sample.corrected_text.is_some() {
                        "*"
                    } else {
                        " "
                    };
                    outln!(
                        out,
                        "{}{} {:5.1}s [{}] {}",
                        sample.id,
                        mark,
                        sample.duration_s,
                        sample.language,
                        sample.target_text()
                    )?;
                }
            }
        }
        VoiceSamplesAction::Correct { id, text } => {
            samples::correct(dir, &id, &text).map_err(fail)?;
            errln!(out, "Corrected {id}.");
        }
        VoiceSamplesAction::Export { destination } => {
            let count = export(dir, &destination)?;
            errln!(out, "Exported {count} samples.");
        }
        VoiceSamplesAction::Delete { id, all, yes } => match (id, all) {
            (Some(id), false) => {
                samples::delete(dir, &id).map_err(fail)?;
                errln!(out, "Deleted {id}.");
            }
            (None, true) if yes => {
                let count = samples::delete_all(dir).map_err(fail)?;
                errln!(out, "Deleted {count} samples.");
            }
            (None, true) => {
                return Err(DictationError::SettingsError(
                    "Refusing to delete every voice sample without --yes".to_string(),
                ))
            }
            _ => {
                return Err(DictationError::SettingsError(
                    "Give a sample id, or --all --yes".to_string(),
                ))
            }
        },
    }
    Ok(())
}

/// Copy the WAVs to `destination` and write `manifest.jsonl` there, one line
/// per sample: `{"audio": "<id>.wav", "text": <best text>, ...}`.
fn export(dir: &Path, destination: &Path) -> Result<usize, DictationError> {
    let io = |error: std::io::Error| {
        DictationError::SettingsError(sagascript_core::path_scrub::scrub_paths(&format!(
            "Could not export voice samples: {error}"
        )))
    };
    if destination.exists() && destination.read_dir().map_err(io)?.next().is_some() {
        return Err(DictationError::SettingsError(
            "The export folder must be empty".to_string(),
        ));
    }
    fs::create_dir_all(destination).map_err(io)?;
    let list = samples::list(dir);
    let mut manifest = String::new();
    for sample in &list {
        let source = samples::audio_path(dir, &sample.id).map_err(fail)?;
        let name = format!("{}.wav", sample.id);
        fs::copy(&source, destination.join(&name)).map_err(io)?;
        let line = json!({
            "audio": name,
            "text": sample.target_text(),
            "corrected": sample.corrected_text.is_some(),
            "raw_text": sample.raw_text,
            "language": sample.language,
            "model": sample.model,
            "duration_s": sample.duration_s,
        });
        manifest.push_str(&line.to_string());
        manifest.push('\n');
    }
    fs::write(destination.join("manifest.jsonl"), manifest).map_err(io)?;
    Ok(list.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sagascript_core::voice_samples::{record, NewSample};

    fn seed(dir: &Path, text: &str) -> String {
        let audio = vec![0.1f32; 32_000];
        record(
            dir,
            &NewSample {
                audio: &audio,
                language: "sv",
                model: "Pianissimo",
                raw_text: text,
                text,
            },
            u64::MAX,
        )
        .unwrap()
        .unwrap()
        .id
    }

    fn run_action(dir: &Path, action: VoiceSamplesAction) -> (Result<(), DictationError>, String) {
        let (out, captured) = Out::capture();
        let result = run_in(dir, action, &out);
        (result, captured.stdout())
    }

    #[test]
    fn status_json_counts_samples() {
        let tmp = tempfile::tempdir().unwrap();
        seed(tmp.path(), "hej");
        let (result, stdout) = run_action(tmp.path(), VoiceSamplesAction::Status { json: true });
        result.unwrap();
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(value["count"], 1);
        assert_eq!(value["corrected"], 0);
    }

    #[test]
    fn correct_then_export_writes_the_manifest_with_the_corrected_text() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("samples");
        let id = seed(&dir, "hej varlden");
        let (result, _) = run_action(
            &dir,
            VoiceSamplesAction::Correct {
                id: id.clone(),
                text: "hej världen".into(),
            },
        );
        result.unwrap();
        let target = tmp.path().join("out");
        let (result, _) = run_action(
            &dir,
            VoiceSamplesAction::Export {
                destination: target.clone(),
            },
        );
        result.unwrap();
        assert!(target.join(format!("{id}.wav")).is_file());
        let manifest = fs::read_to_string(target.join("manifest.jsonl")).unwrap();
        let line: serde_json::Value =
            serde_json::from_str(manifest.lines().next().unwrap()).unwrap();
        assert_eq!(line["text"], "hej världen");
        assert_eq!(line["raw_text"], "hej varlden");
        assert_eq!(line["corrected"], true);
        // A second export into the now non-empty folder is refused.
        let (again, _) = run_action(
            &dir,
            VoiceSamplesAction::Export {
                destination: target,
            },
        );
        assert!(again.is_err());
    }

    #[test]
    fn delete_all_needs_yes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("samples");
        seed(&dir, "hej");
        let all = |yes| VoiceSamplesAction::Delete {
            id: None,
            all: true,
            yes,
        };
        assert!(run_action(&dir, all(false)).0.is_err());
        assert_eq!(samples::list(&dir).len(), 1);
        run_action(&dir, all(true)).0.unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn delete_without_an_id_or_all_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let action = VoiceSamplesAction::Delete {
            id: None,
            all: false,
            yes: false,
        };
        assert!(run_action(tmp.path(), action).0.is_err());
    }
}
