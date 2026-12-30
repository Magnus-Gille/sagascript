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
use sagascript_core::meeting::pipeline::language_routing::{
    detect_and_route_file_model_cancellable, has_ready_language_detector, should_auto_route_file,
};
use sagascript_core::models::{FileModel, Language, PianissimoModel};
use sagascript_core::recording::transcribe::{
    has_signal, plain_track_segments, should_diarize_source, track_samples, transcribable_roles,
};
use sagascript_core::recording::{
    cancel_echo_cancellable, merge_by_source, read_recording, render_labelled, segments_from_words,
    AecConfig, Source, SourceSegment, TimedWord, Turn,
};
use sagascript_core::settings::Settings;
use sagascript_core::transcription::diagnostics::{without_prompt_echo, LanguageDetection};
use sagascript_core::transcription::pianissimo_backend::PianissimoBackend;
use sagascript_core::transcription::{
    ContextProfile, TranscribeOptions, TranscribeRequest, WhisperBackend,
};

use crate::output::{errln, outln, Out};
use crate::record::{prepare_with, RecordModel};
use crate::run_request::RunRequest;
use crate::transcribe::model_id_string;

/// A Whisper segment whose own no-speech estimate is above this is dropped.
const MAX_NO_SPEECH_PROB: f32 = 0.8;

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

    /// Distinguish individual speakers within each recording track
    #[cfg_attr(
        feature = "diarization",
        arg(
            long,
            long_help = "Distinguish individual speakers within each track. Text labels are numbered by source. JSON adds each turn's source ('mic' or 'system') and gives each speaker a source-qualified ID. Requires the diarization models."
        )
    )]
    #[cfg_attr(not(feature = "diarization"), arg(skip))]
    pub diarize: bool,

    /// Export a source-attributed meeting JSON document that can be reviewed and exported
    #[cfg_attr(
        feature = "diarization",
        arg(long, requires = "diarize", conflicts_with = "json")
    )]
    #[cfg_attr(not(feature = "diarization"), arg(skip))]
    pub meeting_json: bool,

    /// Label for what the microphone heard (default: Me)
    #[arg(long, value_name = "NAME", default_value = "Me")]
    pub me_label: String,

    /// Label for what the computer played (default: Others)
    #[arg(long, value_name = "NAME", default_value = "Others")]
    pub others_label: String,

    /// Apply offline adaptive echo cancellation to the microphone track using the system audio track
    #[arg(long)]
    pub echo_cancel: bool,
}

#[derive(Debug, Serialize)]
struct TurnJson {
    speaker: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'static str>,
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
    /// Raw local language detection metadata when `--language auto` ran routing.
    #[serde(skip_serializing_if = "Option::is_none")]
    detected_language: Option<LanguageDetection>,
    /// The roles that were transcribed, in the order `mic`, `system`.
    tracks: Vec<String>,
    /// Microphone segments dropped as echo of the system track.
    echo_dropped: usize,
    /// Whether offline adaptive echo cancellation attenuated and replaced the microphone audio.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    echo_cancelled: bool,
    text: String,
    turns: Vec<TurnJson>,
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
    let request = RunRequest {
        profile: args.profile.as_deref(),
        language: args.language.as_deref(),
        prompt: args.prompt.as_deref(),
        prompt_file: args.prompt_file.as_deref(),
    };
    let prepared = prepare_with(
        request,
        args.model.as_deref(),
        args.prompt.is_some() || args.prompt_file.is_some(),
        stored,
        false,
    )?;
    if args.diarize && !sagascript_core::diarization::model::all_models_downloaded() {
        return Err(DictationError::DiarizationError(
            "Diarization models not found. Run: sagascript download-model diarization".into(),
        ));
    }
    let explicit_auto = args.language.is_some() && prepared.language == Language::Auto;
    let should_auto_route = should_auto_route_file(stored, args.profile.as_deref(), explicit_auto)
        && args.model.is_none()
        && has_ready_language_detector();

    let (model, effective_language, detected_language) = if should_auto_route {
        let mut probed = None;
        for (role, _) in &roles {
            crate::cancel::check()?;
            let samples = track_samples(&folder, role, &crate::cancel::check)?;
            if has_signal(&samples)? {
                let preview_len = samples.len().min(5 * 60 * TARGET_SAMPLE_RATE as usize);
                let allow_pianissimo =
                    !args.diarize && args.prompt.is_none() && args.prompt_file.is_none();
                let decision = detect_and_route_file_model_cancellable(
                    out,
                    stored,
                    Language::Auto,
                    &samples[..preview_len],
                    allow_pianissimo,
                    &crate::cancel::check,
                )?;
                let model = match decision.model {
                    FileModel::Whisper(model) => RecordModel::Whisper(model),
                    FileModel::Pianissimo(model) => RecordModel::Pianissimo(model),
                };
                probed = Some((
                    model,
                    decision.effective_language,
                    decision.detected_language,
                ));
                break;
            }
        }
        if let Some(routed) = probed {
            routed
        } else {
            #[expect(
                clippy::expect_used,
                reason = "prepare without save_only always resolves the model"
            )]
            let model = prepared.model.expect("the transcription model is resolved");
            (model, prepared.language, None)
        }
    } else {
        #[expect(
            clippy::expect_used,
            reason = "prepare without save_only always resolves the model"
        )]
        let model = prepared.model.expect("the transcription model is resolved");
        (model, prepared.language, None)
    };

    let engine = Engine::open(
        model,
        effective_language,
        &prepared.glossary,
        stored,
        args.diarize,
        out,
    )?;

    let mut meeting_input = args
        .meeting_json
        .then(sagascript_core::recording::meeting::RecordingMeetingInput::default);
    let (mic, system, echo_cancelled) =
        transcribe_tracks(&folder, &roles, args, &engine, meeting_input.as_mut(), out)?;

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
    if let Some(meeting_input) = meeting_input {
        let transcript = meeting_input.into_transcript(
            manifest.recording_id,
            effective_language.id(),
            engine.model_id(),
            sagascript_core::recording::Merged {
                turns,
                echo_dropped: merged.echo_dropped,
            },
            (&args.me_label, &args.others_label),
        )?;
        out.json(&transcript)?;
        return Ok(());
    }
    // Keep the one-source plain-text format unless speaker labels were requested.
    let single = roles.len() == 1 && !args.diarize;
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
        out.json(&TranscriptJson {
            recording_id: manifest.recording_id.clone(),
            model: engine.model_id().to_string(),
            language: effective_language.id().to_string(),
            detected_language,
            tracks: roles.iter().map(|(role, _)| (*role).to_string()).collect(),
            echo_dropped: merged.echo_dropped,
            echo_cancelled,
            text,
            turns: turns.iter().map(|turn| turn_json(turn, args)).collect(),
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

fn transcribe_tracks(
    folder: &Path,
    roles: &[(&'static str, Source)],
    args: &TranscribeArgs,
    engine: &Engine,
    mut meeting_input: Option<&mut sagascript_core::recording::meeting::RecordingMeetingInput>,
    out: &Out,
) -> Result<(Vec<SourceSegment>, Vec<SourceSegment>, bool), DictationError> {
    let has_both_tracks = roles.iter().any(|(_, s)| *s == Source::Me)
        && roles.iter().any(|(_, s)| *s == Source::Others);
    if args.echo_cancel && has_both_tracks {
        return transcribe_tracks_with_aec(folder, args, engine, meeting_input, out);
    }
    if args.echo_cancel && !has_both_tracks {
        errln!(
            out,
            "Echo cancellation needs both microphone and system audio tracks; skipped."
        );
    }
    let mut mic: Vec<SourceSegment> = Vec::new();
    let mut system: Vec<SourceSegment> = Vec::new();
    // Process `system` before `mic` so a silent `system` track still diarizes `mic`.
    let mut ordered_roles: Vec<_> = roles.to_vec();
    ordered_roles.sort_by_key(|(_, source)| usize::from(*source != Source::Others));
    let mut system_has_signal = false;
    for (role, source) in ordered_roles {
        crate::cancel::check()?;
        errln!(out, "Reading the {role} track...");
        let samples = track_samples(folder, role, &crate::cancel::check)?;
        if let Some(input) = meeting_input.as_deref_mut() {
            input.add_track(source, &samples, &crate::cancel::check)?;
        }
        let segments = if has_signal(&samples)? {
            if source == Source::Others {
                system_has_signal = true;
            }
            let diarize_this_track =
                args.diarize && should_diarize_source(source, system_has_signal);
            engine.track_segments(&samples, role, diarize_this_track, args.diarize, out)?
        } else {
            errln!(out, "The {role} track is silent; skipped.");
            Vec::new()
        };
        match source {
            Source::Me => mic = segments,
            Source::Others => system = segments,
        }
    }
    Ok((mic, system, false))
}

fn apply_aec_preserving_provenance(
    mic_samples: Vec<f32>,
    system_samples: &[f32],
    meeting_input: Option<&mut sagascript_core::recording::meeting::RecordingMeetingInput>,
    check: &dyn Fn() -> Result<(), DictationError>,
    out: &Out,
) -> Result<(Vec<f32>, bool), DictationError> {
    // Always fingerprint the raw aligned tracks from disk so `source_sha256`
    // stays independent of any AEC algorithm changes.
    let mut meeting_input = meeting_input;
    if let Some(input) = meeting_input.as_deref_mut() {
        input.add_track(Source::Me, &mic_samples, check)?;
        input.add_track(Source::Others, system_samples, check)?;
    }

    let aec = cancel_echo_cancellable(&mic_samples, system_samples, &AecConfig::default(), check)?;
    let (transcribe_mic, echo_cancelled) = match aec.cleaned {
        Some(cleaned) => {
            errln!(
                out,
                "Echo cancellation applied (delay ~{:.0} ms, {:.1} dB attenuation).",
                aec.report.estimated_delay_ms,
                aec.report.attenuation_db
            );
            (cleaned, true)
        }
        None if aec.report.echo_detected => {
            errln!(
                out,
                "Echo detected (delay ~{:.0} ms) but attenuation ({:.1} dB) was below threshold; microphone track left unchanged.",
                aec.report.estimated_delay_ms,
                aec.report.attenuation_db
            );
            (mic_samples, false)
        }
        None => {
            errln!(
                out,
                "No significant acoustic echo detected; microphone track left unchanged."
            );
            (mic_samples, false)
        }
    };
    if let Some(input) = meeting_input {
        input.set_echo_cancelled(echo_cancelled);
    }
    Ok((transcribe_mic, echo_cancelled))
}

fn transcribe_tracks_with_aec(
    folder: &Path,
    args: &TranscribeArgs,
    engine: &Engine,
    meeting_input: Option<&mut sagascript_core::recording::meeting::RecordingMeetingInput>,
    out: &Out,
) -> Result<(Vec<SourceSegment>, Vec<SourceSegment>, bool), DictationError> {
    crate::cancel::check()?;
    errln!(out, "Reading the mic track...");
    let mic_samples = track_samples(folder, "mic", &crate::cancel::check)?;
    crate::cancel::check()?;
    errln!(out, "Reading the system track...");
    let system_samples = track_samples(folder, "system", &crate::cancel::check)?;
    let mic_has_signal = has_signal(&mic_samples)?;
    let sys_has_signal = has_signal(&system_samples)?;
    let (transcribe_mic, echo_cancelled) = if mic_has_signal && sys_has_signal {
        apply_aec_preserving_provenance(
            mic_samples,
            &system_samples,
            meeting_input,
            &crate::cancel::check,
            out,
        )?
    } else {
        if let Some(input) = meeting_input {
            input.add_track(Source::Me, &mic_samples, &crate::cancel::check)?;
            input.add_track(Source::Others, &system_samples, &crate::cancel::check)?;
            input.set_echo_cancelled(false);
        }
        (mic_samples, false)
    };
    let mic_has_signal_after = if echo_cancelled {
        has_signal(&transcribe_mic)?
    } else {
        mic_has_signal
    };
    let mic = if mic_has_signal_after {
        let diarize_mic = args.diarize && should_diarize_source(Source::Me, sys_has_signal);
        engine.track_segments(&transcribe_mic, "mic", diarize_mic, args.diarize, out)?
    } else {
        errln!(out, "The mic track is silent; skipped.");
        Vec::new()
    };
    let system = if sys_has_signal {
        engine.track_segments(&system_samples, "system", args.diarize, args.diarize, out)?
    } else {
        errln!(out, "The system track is silent; skipped.");
        Vec::new()
    };
    Ok((mic, system, echo_cancelled))
}

fn turn_json(turn: &Turn, args: &TranscribeArgs) -> TurnJson {
    let source = turn.source.id();
    let speaker = match turn.speaker {
        Some(speaker) => format!("{source}-{speaker}"),
        None => source.into(),
    };
    TurnJson {
        speaker,
        source: args.diarize.then_some(match turn.source {
            Source::Me => "mic",
            Source::Others => "system",
        }),
        label: turn.label(&args.me_label, &args.others_label),
        start: turn.start,
        end: turn.end,
        text: turn.text.clone(),
    }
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
        model: PianissimoModel,
    },
}

impl Engine {
    fn open(
        model: RecordModel,
        language: Language,
        glossary: &Glossary,
        stored: &Settings,
        diarize: bool,
        out: &Out,
    ) -> Result<Self, DictationError> {
        match model {
            RecordModel::Whisper(model) => {
                errln!(out, "Loading model: {}...", model.display_name());
                let backend = Arc::new(WhisperBackend::new());
                backend.load_model_with_profile(model, ContextProfile::for_diarization(diarize))?;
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
                    stored,
                    model,
                )?);
                backend.set_boost(
                    sagascript_core::transcription::engine_host::BoostSpec::from_glossary(
                        stored.pianissimo_glossary_boost,
                        glossary,
                    ),
                );
                let abort = {
                    let backend = backend.clone();
                    crate::cancel::register(move || backend.request_abort())
                };
                Ok(Self::Pianissimo {
                    backend,
                    _abort: abort,
                    model,
                })
            }
        }
    }

    fn model_id(&self) -> &'static str {
        match self {
            Self::Whisper { model_id, .. } => model_id,
            Self::Pianissimo { model, .. } => model.id(),
        }
    }

    fn track_segments(
        &self,
        samples: &[f32],
        role: &str,
        diarize: bool,
        word_level: bool,
        out: &Out,
    ) -> Result<Vec<SourceSegment>, DictationError> {
        #[cfg(feature = "diarization")]
        if diarize {
            errln!(
                out,
                "Transcribing and separating speakers in the {role} track..."
            );
            return self.diarized_segments(samples);
        }
        #[cfg(not(feature = "diarization"))]
        debug_assert!(!diarize);
        if word_level {
            errln!(out, "Transcribing the {role} track...");
            return Ok(plain_track_segments(self.word_times(samples)?));
        }
        self.segments(samples, role, out)
    }

    fn word_times(&self, samples: &[f32]) -> Result<Vec<(f64, f64, String)>, DictationError> {
        use sagascript_core::recording::transcribe::pianissimo_word_times;
        match self {
            Self::Whisper {
                backend,
                language,
                options,
                ..
            } => {
                #[cfg(feature = "diarization")]
                {
                    use sagascript_core::meeting::pipeline::inference::InferenceBackend;
                    backend
                        .transcribe_for_diarization(
                            samples,
                            *language,
                            options.prompt.as_deref(),
                            options,
                        )
                        .map(|result| result.segments)
                }
                #[cfg(not(feature = "diarization"))]
                {
                    let request = TranscribeRequest::new(samples, *language, options);
                    backend.transcribe_segments(request).map(|segments| {
                        without_prompt_echo(segments, options.prompt.as_deref())
                            .into_iter()
                            .filter(|segment| segment.no_speech_prob <= MAX_NO_SPEECH_PROB)
                            .map(|segment| (segment.start, segment.end, segment.text))
                            .collect()
                    })
                }
            }
            Self::Pianissimo { backend, .. } => {
                let result = backend.transcribe_with_cancel(
                    samples,
                    |_| {},
                    crate::cancel::GLOBAL.flag(),
                )?;
                pianissimo_word_times(&result)
            }
        }
    }

    #[cfg(feature = "diarization")]
    fn diarized_segments(&self, samples: &[f32]) -> Result<Vec<SourceSegment>, DictationError> {
        use sagascript_core::recording::transcribe::diarize_track;

        diarize_track(samples, &crate::cancel::check, || self.word_times(samples))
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
                            speaker: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_only_json_keeps_legacy_speaker_id_and_omits_track_field() {
        let turn = Turn {
            source: Source::Others,
            start: 0.0,
            end: 1.0,
            text: "hello".into(),
            speaker: None,
        };
        let args = TranscribeArgs {
            others_label: "Remote".into(),
            ..TranscribeArgs::default()
        };
        let value = serde_json::to_value(turn_json(&turn, &args)).unwrap();
        assert_eq!(value["speaker"], "others");
        assert_eq!(value["label"], "Remote");
        assert!(value.get("source").is_none());
    }

    #[test]
    fn aec_provenance_hashes_raw_audio_while_returning_cleaned_mic() {
        use sagascript_core::recording::meeting::RecordingMeetingInput;
        use sagascript_core::recording::Merged;
        use std::f32::consts::TAU;

        let len = 16_000 * 4;
        let far: Vec<f32> = (0..len)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                0.25 * (TAU * 220.0 * t).sin() + 0.15 * (TAU * 710.0 * t).sin()
            })
            .collect();
        let delay = 400usize; // 25 ms
        let raw_mic: Vec<f32> = (0..len)
            .map(|i| {
                if i >= delay {
                    0.5 * far[i - delay]
                } else {
                    0.0
                }
            })
            .collect();

        let make_doc = |input: RecordingMeetingInput| {
            input
                .into_transcript(
                    "rec-1".into(),
                    "en",
                    "base",
                    Merged {
                        turns: vec![Turn {
                            source: Source::Others,
                            start: 0.0,
                            end: 1.0,
                            text: "hello".into(),
                            speaker: Some(0),
                        }],
                        echo_dropped: 0,
                    },
                    ("Me", "Others"),
                )
                .unwrap()
        };

        let mut baseline_input = RecordingMeetingInput::default();
        baseline_input
            .add_track(Source::Me, &raw_mic, &|| Ok(()))
            .unwrap();
        baseline_input
            .add_track(Source::Others, &far, &|| Ok(()))
            .unwrap();
        let baseline = make_doc(baseline_input);

        let (out, captured) = Out::capture();
        let mut aec_input = RecordingMeetingInput::default();
        let (cleaned, applied) = apply_aec_preserving_provenance(
            raw_mic.clone(),
            &far,
            Some(&mut aec_input),
            &|| Ok(()),
            &out,
        )
        .unwrap();
        let with_aec = make_doc(aec_input);

        assert!(applied);
        assert_ne!(cleaned, raw_mic);
        assert_eq!(with_aec.source_sha256, baseline.source_sha256);
        assert!(with_aec.recording.unwrap().echo_cancelled);
        assert!(captured.stderr().contains("Echo cancellation applied"));
    }

    #[test]
    fn transcript_json_omits_echo_cancelled_when_false_and_includes_when_true() {
        let base = TranscriptJson {
            recording_id: "rec-1".into(),
            model: "base".into(),
            language: "en".into(),
            detected_language: None,
            tracks: vec!["mic".into(), "system".into()],
            echo_dropped: 0,
            echo_cancelled: false,
            text: "hi".into(),
            turns: Vec::new(),
        };
        let off = serde_json::to_value(&base).unwrap();
        assert!(off.get("echo_cancelled").is_none());

        let on = serde_json::to_value(TranscriptJson {
            echo_cancelled: true,
            ..base
        })
        .unwrap();
        assert_eq!(on["echo_cancelled"], true);
    }

    #[cfg(feature = "diarization")]
    #[test]
    fn attributed_turns_keep_both_source_and_distinct_speaker_keys() {
        let system =
            SourceSegment::group_words([(0.25, 0.8, "one", Some(0)), (1.25, 1.8, "two", Some(1))]);
        let merged = merge_by_source(&[], &system);
        let args = TranscribeArgs {
            diarize: true,
            others_label: "Remote".into(),
            ..TranscribeArgs::default()
        };
        let turns: Vec<_> = merged
            .turns
            .iter()
            .map(|turn| turn_json(turn, &args))
            .collect();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].source, Some("system"));
        assert_eq!(turns[1].source, Some("system"));
        assert_ne!(turns[0].speaker, turns[1].speaker);
        assert_eq!(turns[0].label, "Remote 1");
        assert_eq!(turns[1].label, "Remote 2");
    }
}
