//! `sagascript recordings transcribe`: transcribe a saved recording, with the
//! speakers told apart by where the sound came from (SAGA-289). A recording
//! with a `mic` and a `system` track is transcribed track by track and merged
//! by time into "Me" and "Others"; the library work (merge, echo guard) is
//! `sagascript_core::recording::by_source`.

use std::path::Path;
use std::sync::Arc;

use clap::Args;
use indicatif::{ProgressBar, ProgressStyle};
use serde::Serialize;

use sagascript_core::audio::resample::TARGET_SAMPLE_RATE;
use sagascript_core::error::DictationError;
use sagascript_core::glossary::Glossary;
use sagascript_core::models::{Language, PianissimoModel};
use sagascript_core::recording::{
    decode_tracks, merge_by_source, read_recording, render_labelled, segments_from_words, Manifest,
    RecordingError, Source, SourceSegment, TimedWord, Turn,
};
use sagascript_core::settings::Settings;
use sagascript_core::transcription::diagnostics::without_prompt_echo;
use sagascript_core::transcription::pianissimo_backend::PianissimoBackend;
use sagascript_core::transcription::{TranscribeOptions, TranscribeRequest, WhisperBackend};

use crate::output::{errln, outln, Out};
use crate::record::{prepare_with, RecordModel};
use crate::run_request::RunRequest;
use crate::transcribe::model_id_string;

/// The longest track decoded: a day of 16 kHz samples. A manifest that places
/// audio beyond it is corrupt, and must not allocate for it.
/// A Whisper segment whose own no-speech estimate is above this is dropped.
const MAX_NO_SPEECH_PROB: f32 = 0.8;

const MAX_TRACK_SAMPLES: u64 = 24 * 3600 * 16_000;

/// Flags of `recordings transcribe`.
#[derive(Args, Clone, Debug, Default)]
pub struct TranscribeArgs {
    /// Language for transcription [possible values: en, sv, no, fi, da, auto (less accurate)]
    #[arg(short, long, value_name = "LANG")]
    pub language: Option<String>,

    /// Use this dictation profile's language, model and personal dictionary
    #[arg(long, value_name = "ID", conflicts_with = "language")]
    pub profile: Option<String>,

    /// Whisper model ID, or pianissimo-sv / pianissimo-da / pianissimo-no [see: sagascript list-models]
    #[arg(short, long, value_name = "MODEL_ID")]
    pub model: Option<String>,

    /// Hint the Whisper decoder with domain-specific vocabulary. Not supported by Pianissimo.
    #[arg(long, visible_alias = "hint", value_name = "TEXT")]
    pub prompt: Option<String>,

    /// Read the Whisper hint from a file instead of the command line
    #[arg(
        long,
        visible_alias = "hint-file",
        value_name = "PATH",
        conflicts_with = "prompt"
    )]
    pub prompt_file: Option<std::path::PathBuf>,

    /// Label for what the microphone heard (default: Me)
    #[arg(long, value_name = "NAME", default_value = "Me")]
    pub me_label: String,

    /// Label for what the computer played (default: Others)
    #[arg(long, value_name = "NAME", default_value = "Others")]
    pub others_label: String,
}

#[derive(Debug, Serialize)]
struct TurnJson {
    speaker: &'static str,
    label: String,
    start: f64,
    end: f64,
    text: String,
}

#[derive(Debug, Serialize)]
struct TranscriptJson {
    recording_id: String,
    model: String,
    language: String,
    /// The roles that were transcribed, in the order `mic`, `system`.
    tracks: Vec<String>,
    /// Microphone segments dropped as echo of the system track.
    echo_dropped: usize,
    text: String,
    turns: Vec<TurnJson>,
}

/// The track roles the transcription uses.
const ROLES: [(&str, Source); 2] = [("mic", Source::Me), ("system", Source::Others)];

/// The roles of `manifest` that can be transcribed, microphone first.
pub(crate) fn transcribable_roles(manifest: &Manifest) -> Vec<(&'static str, Source)> {
    roles_present(manifest.tracks.iter().map(|track| track.role.as_str()))
}

fn roles_present<'a>(
    present: impl IntoIterator<Item = &'a str> + Clone,
) -> Vec<(&'static str, Source)> {
    ROLES
        .iter()
        .copied()
        .filter(|(role, _)| present.clone().into_iter().any(|have| have == *role))
        .collect()
}

pub(crate) fn run(
    root: &Path,
    name: &str,
    args: &TranscribeArgs,
    json: bool,
    stored: &Settings,
    out: &Out,
) -> Result<(), DictationError> {
    crate::cancel::install();
    let (folder, manifest) = read_recording(root, name)?;
    let roles = transcribable_roles(&manifest);
    if roles.is_empty() {
        return Err(DictationError::FileDecodeError(
            "The recording has no microphone or system audio track".into(),
        ));
    }
    let prepared = prepare_with(
        RunRequest {
            profile: args.profile.as_deref(),
            language: args.language.as_deref(),
            prompt: args.prompt.as_deref(),
            prompt_file: args.prompt_file.as_deref(),
        },
        args.model.as_deref(),
        args.prompt.is_some() || args.prompt_file.is_some(),
        stored,
        false,
    )?;
    #[expect(
        clippy::expect_used,
        reason = "prepare without save_only always resolves the model"
    )]
    let model = prepared.model.expect("the transcription model is resolved");
    let engine = Engine::open(model, prepared.language, &prepared.glossary, out)?;

    let mut mic: Vec<SourceSegment> = Vec::new();
    let mut system: Vec<SourceSegment> = Vec::new();
    for (role, source) in &roles {
        crate::cancel::check()?;
        errln!(out, "Reading the {role} track...");
        let samples = track_samples(&folder, role)?;
        let segments = if has_signal(&samples)? {
            engine.segments(&samples, role, out)?
        } else {
            errln!(out, "The {role} track is silent; skipped.");
            Vec::new()
        };
        match source {
            Source::Me => mic = segments,
            Source::Others => system = segments,
        }
    }

    let merged = merge_by_source(&mic, &system);
    let turns: Vec<Turn> = merged
        .turns
        .into_iter()
        .map(|mut turn| {
            turn.text = prepared.glossary.correct_text(&turn.text).0;
            turn
        })
        .collect();
    if turns.is_empty() {
        return Err(DictationError::NoAudioCaptured);
    }
    // One source: the text is not labelled, as `record --transcribe` prints it.
    let single = roles.len() == 1;
    let text = if single {
        turns
            .iter()
            .map(|turn| turn.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        render_labelled(&turns, &args.me_label, &args.others_label)
    };
    if json {
        let label = |source: Source| match source {
            Source::Me => args.me_label.clone(),
            Source::Others => args.others_label.clone(),
        };
        out.json(&TranscriptJson {
            recording_id: manifest.recording_id.clone(),
            model: engine.model_id().to_string(),
            language: prepared.language.id().to_string(),
            tracks: roles.iter().map(|(role, _)| (*role).to_string()).collect(),
            echo_dropped: merged.echo_dropped,
            text,
            turns: turns
                .iter()
                .map(|turn| TurnJson {
                    speaker: turn.source.id(),
                    label: label(turn.source),
                    start: turn.start,
                    end: turn.end,
                    text: turn.text.clone(),
                })
                .collect(),
        })?;
    } else {
        if merged.echo_dropped > 0 {
            errln!(
                out,
                "{} microphone segment(s) left out as an echo of the system audio.",
                merged.echo_dropped
            );
        }
        outln!(out, "{text}")?;
    }
    Ok(())
}

/// Whether `samples` hold any sound at all; a silent track would only make
/// the engine invent text.
fn has_signal(samples: &[f32]) -> Result<bool, DictationError> {
    sagascript_core::audio::has_audio_signal(samples)
        .map_err(|reason| RecordingError::CorruptTrack { reason }.into())
}

/// The samples of the `role` track on the recording's timeline: 16 kHz mono,
/// chunks placed by their start sample (a hole before a chunk is silence).
/// A recording that is still being written is refused with `RecoveryNeeded`.
fn track_samples(folder: &Path, role: &str) -> Result<Vec<f32>, DictationError> {
    let mut samples: Vec<f32> = Vec::new();
    for chunk in decode_tracks(folder)? {
        crate::cancel::check()?;
        let chunk = chunk?;
        if chunk.role != role {
            continue;
        }
        place(&mut samples, chunk.start_sample, &chunk.samples)?;
    }
    Ok(samples)
}

fn place(samples: &mut Vec<f32>, start: u64, chunk: &[f32]) -> Result<(), DictationError> {
    let end = start.saturating_add(chunk.len() as u64);
    if end > MAX_TRACK_SAMPLES {
        return Err(RecordingError::CorruptTrack {
            reason: "a track places audio beyond any plausible length",
        }
        .into());
    }
    let (start, end) = (start as usize, end as usize);
    if samples.len() < end {
        samples.resize(end, 0.0);
    }
    samples[start..end].copy_from_slice(chunk);
    Ok(())
}

/// The engine the run chose, loaded once for both tracks.
enum Engine {
    Whisper {
        backend: Arc<WhisperBackend>,
        _abort: crate::cancel::AborterGuard<'static>,
        language: Language,
        options: TranscribeOptions,
        model_id: &'static str,
    },
    Pianissimo {
        backend: Arc<PianissimoBackend>,
        _abort: crate::cancel::AborterGuard<'static>,
        model_id: &'static str,
    },
}

impl Engine {
    fn open(
        model: RecordModel,
        language: Language,
        glossary: &Glossary,
        out: &Out,
    ) -> Result<Self, DictationError> {
        match model {
            RecordModel::Whisper(model) => {
                errln!(out, "Loading model: {}...", model.display_name());
                let backend = Arc::new(WhisperBackend::new());
                backend.load_model(model)?;
                let abort = {
                    let backend = backend.clone();
                    crate::cancel::register(move || backend.request_cancel())
                };
                Ok(Self::Whisper {
                    backend,
                    _abort: abort,
                    language,
                    options: TranscribeOptions {
                        prompt: glossary.decoder_prompt(),
                        ..TranscribeOptions::default()
                    },
                    model_id: model_id_string(model),
                })
            }
            RecordModel::Pianissimo(model) => {
                errln!(out, "Loading model: Pianissimo...");
                let backend = Arc::new(PianissimoBackend::start_with_cancel(
                    crate::cancel::GLOBAL.flag(),
                    &sagascript_core::machine::load(),
                    model,
                )?);
                let abort = {
                    let backend = backend.clone();
                    crate::cancel::register(move || backend.request_abort())
                };
                Ok(Self::Pianissimo {
                    backend,
                    _abort: abort,
                    model_id: pianissimo_id(model),
                })
            }
        }
    }

    fn model_id(&self) -> &'static str {
        match self {
            Self::Whisper { model_id, .. } | Self::Pianissimo { model_id, .. } => model_id,
        }
    }

    /// The timed segments of one track's samples.
    fn segments(
        &self,
        samples: &[f32],
        role: &str,
        out: &Out,
    ) -> Result<Vec<SourceSegment>, DictationError> {
        let seconds = samples.len() as f64 / f64::from(TARGET_SAMPLE_RATE);
        let bar = (seconds > 10.0).then(|| {
            let pb = ProgressBar::new(100);
            pb.set_style(
                ProgressStyle::with_template("  Transcribing [{bar:40}] {pos}%")
                    .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );
            pb
        });
        if bar.is_none() {
            errln!(out, "Transcribing the {role} track...");
        } else {
            errln!(out, "Transcribing the {role} track:");
        }
        let progress = bar.clone();
        let result = match self {
            Self::Whisper {
                backend,
                language,
                options,
                ..
            } => {
                let request =
                    TranscribeRequest::new(samples, *language, options).on_progress(move |pct| {
                        if let Some(pb) = &progress {
                            crate::set_transcription_progress(pb, pct);
                        }
                    });
                backend.transcribe_segments(request).map(|segments| {
                    // A vocabulary hint the decoder reads back is not speech.
                    without_prompt_echo(segments, options.prompt.as_deref())
                        .into_iter()
                        // Whisper invents text over silence; its own estimate says so.
                        .filter(|segment| segment.no_speech_prob <= MAX_NO_SPEECH_PROB)
                        .map(|segment| SourceSegment {
                            start: segment.start,
                            end: segment.end,
                            text: segment.text,
                        })
                        .collect::<Vec<_>>()
                })
            }
            Self::Pianissimo { backend, .. } => {
                backend
                    .transcribe_with_cancel(
                        samples,
                        move |pct| {
                            if let Some(pb) = &progress {
                                crate::set_transcription_progress(pb, i32::from(pct));
                            }
                        },
                        crate::cancel::GLOBAL.flag(),
                    )
                    .and_then(|result| {
                        let words: Vec<TimedWord> = result
                            .words
                            .iter()
                            .map(|word| TimedWord {
                                text: word.word.clone(),
                                start: word.start,
                                end: word.end,
                            })
                            .collect();
                        if words.is_empty() && !result.text.trim().is_empty() {
                            // Without word times the turns cannot be ordered.
                            return Err(DictationError::TranscriptionFailed(
                                "Pianissimo returned no word times for this track; use a Whisper model with --model".into(),
                            ));
                        }
                        Ok(segments_from_words(&words))
                    })
            }
        };
        if let Some(pb) = bar {
            pb.finish_and_clear();
        }
        result
    }
}

fn pianissimo_id(model: PianissimoModel) -> &'static str {
    model.id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_puts_a_chunk_at_its_start_and_pads_the_hole() {
        let mut samples = Vec::new();
        place(&mut samples, 3, &[1.0, 2.0]).unwrap();
        assert_eq!(samples, [0.0, 0.0, 0.0, 1.0, 2.0]);
        place(&mut samples, 0, &[9.0]).unwrap();
        assert_eq!(samples[0], 9.0);
    }

    #[test]
    fn place_refuses_a_track_beyond_any_plausible_length() {
        let mut samples = Vec::new();
        assert!(place(&mut samples, MAX_TRACK_SAMPLES, &[0.0]).is_err());
        assert!(samples.is_empty());
    }

    #[test]
    fn roles_come_microphone_first_and_ignore_other_roles() {
        let roles: Vec<&str> = roles_present(["system", "mic", "other"])
            .into_iter()
            .map(|(role, _)| role)
            .collect();
        assert_eq!(roles, ["mic", "system"]);
        assert!(roles_present(["other"]).is_empty());
    }

    #[test]
    fn a_system_only_recording_is_transcribable() {
        assert_eq!(roles_present(["system"]), [("system", Source::Others)]);
    }

    #[test]
    fn silence_is_not_transcribed() {
        assert!(!has_signal(&[]).unwrap());
        assert!(!has_signal(&[0.0; 16_000]).unwrap());
        assert!(has_signal(&[0.0, 0.2, -0.3]).unwrap());
        assert!(has_signal(&[f32::NAN]).is_err());
    }
}
