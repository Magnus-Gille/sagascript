//! What a run will do, decided before any work starts (#343).
//!
//! [`plan_run`] turns the command line and the saved settings into a
//! [`RunPlan`]: the files, the language and glossary, and which engine runs
//! them. It fails, in a fixed order, for everything that is wrong with the
//! request itself. What each file will do is decided by `file_plan`.

use std::path::PathBuf;

use sagascript_core::error::DictationError;
use sagascript_core::glossary::Glossary;
use sagascript_core::meeting::pipeline::language_detection::neutral_language_detection_model;
use sagascript_core::meeting::pipeline::language_routing::should_auto_route_file;
use sagascript_core::models::{FileModel, Language, PianissimoModel, WhisperModel};
use sagascript_core::run_context::RunContext;
use sagascript_core::settings::Settings;

#[cfg(feature = "diarization")]
use super::args::speaker_hint_from_args;
use super::args::TranscribeArgs;
use super::inputs::expand_inputs;
#[cfg(feature = "diarization")]
use super::meeting::validate_meeting_input_scope;
use super::resolve::resolve_file_model_for_run;
use crate::run_request::RunRequest;
#[cfg(feature = "diarization")]
use sagascript_core::meeting::pipeline::diarize::CachePolicy;
use sagascript_core::meeting::pipeline::inference::{not_downloaded, InferenceBackend};
#[cfg(feature = "diarization")]
use sagascript_core::meeting::pipeline::plan::{CacheRequest, DiarizationFlags};
use sagascript_core::meeting::pipeline::plan::{DecoderFlags, FileOptions};

// ---- the run ----------------------------------------------------------------------

/// What a `transcribe` invocation will do.
pub(super) struct RunPlan {
    pub(super) stored: Settings,
    pub(super) language: Language,
    pub(super) glossary: Glossary,
    pub(super) files: Vec<PathBuf>,
    pub(super) engine: EnginePlan,
}

/// Which engine runs the files, with what only that engine needs.
pub(super) enum EnginePlan {
    Pianissimo(PianissimoModel),
    Whisper {
        model: WhisperModel,
        /// The single-word hint items `--correct-hints` may repair a miss to;
        /// empty without the flag.
        correction_vocabulary: Vec<String>,
    },
    /// Defer model selection per file until local language detection runs on
    /// decoded audio (SAGA-610). Used only when `--language auto`, no `--model`,
    /// `file_transcription_model == Auto`, and a neutral multilingual Whisper
    /// model is installed.
    AutoRoute {
        allow_pianissimo: bool,
        correction_vocabulary: Vec<String>,
    },
}

/// Plans a run against the saved settings. `backend` is the one the run will
/// use, and its answer to which models are installed is the preflight's.
pub(super) fn plan_run(
    args: &TranscribeArgs,
    backend: &dyn InferenceBackend,
) -> Result<RunPlan, DictationError> {
    #[cfg(feature = "diarization")]
    speaker_hint_from_args(args)?;
    let stored = sagascript_core::machine::load();
    plan_run_with(args, stored, backend)
}

/// [`plan_run`] against the given settings.
///
/// The checks run in this order, and the first that fails ends the plan:
/// language and glossary, the inputs (none, `--meeting-json` scope, `--clipboard`
/// and `--diarize` with several), the model, Pianissimo's restrictions, and for
/// Whisper `--correct-hints` and the model's presence.
pub(super) fn plan_run_with(
    args: &TranscribeArgs,
    stored: Settings,
    backend: &dyn InferenceBackend,
) -> Result<RunPlan, DictationError> {
    let RunContext {
        language, glossary, ..
    } = RunRequest::from(args).resolve(&stored)?;

    let files = expand_inputs(&args.files, args.recursive)?;
    #[cfg(feature = "diarization")]
    if args.meeting_json {
        validate_meeting_input_scope(&args.files, args.recursive, &files)?;
    }
    if files.is_empty() {
        return Err(DictationError::FileDecodeError(
            "No supported audio/video files were found in the supplied inputs".to_string(),
        ));
    }
    if files.len() > 1 && args.clipboard {
        return Err(DictationError::SettingsError(
            "--clipboard is only available when transcribing one file".to_string(),
        ));
    }
    #[cfg(feature = "diarization")]
    if files.len() > 1 && args.diarize {
        return Err(DictationError::SettingsError(
            "--diarize is only available when transcribing one file".to_string(),
        ));
    }
    #[cfg(feature = "diarization")]
    let wants_diarization = args.diarize || args.meeting_json;
    #[cfg(not(feature = "diarization"))]
    let wants_diarization = false;
    if args.correct_names && wants_diarization {
        return Err(DictationError::SettingsError(
            "--correct-names is not available with --diarize or --meeting-json".to_string(),
        ));
    }
    #[cfg(feature = "diarization")]
    let has_diarize_cache = wants_diarization && args.diarize_cache.is_some();
    #[cfg(not(feature = "diarization"))]
    let has_diarize_cache = false;

    let needs_whisper = needs_whisper_for_args(args, has_diarize_cache);

    let explicit_auto = args.language.is_some() && language == Language::Auto;
    if should_auto_route_file(&stored, args.profile.as_deref(), explicit_auto)
        && args.model.is_none()
        && !has_diarize_cache
        && neutral_language_detection_model(|model| backend.is_downloaded(model)).is_some()
    {
        let correction_vocabulary = correction_vocabulary(args, &glossary)?;
        return Ok(RunPlan {
            stored,
            language,
            glossary,
            files,
            engine: EnginePlan::AutoRoute {
                allow_pianissimo: !needs_whisper,
                correction_vocabulary,
            },
        });
    }

    let selected_model =
        resolve_file_model_for_run(args.model.as_deref(), language, &stored, needs_whisper)?;

    let engine = match selected_model {
        FileModel::Pianissimo(model) => {
            // One pass: Pianissimo's words are merged into the speakers (SAGA-591). What
            // only Whisper has stays refused (the cache, --vad, --beam, --parallel).
            #[cfg(feature = "diarization")]
            if args.diarize_cache.is_some() {
                return Err(DictationError::SettingsError(
                    "--diarize-cache is not available with Pianissimo".to_string(),
                ));
            }
            EnginePlan::Pianissimo(model)
        }
        FileModel::Whisper(model) => {
            let correction_vocabulary = correction_vocabulary(args, &glossary)?;
            #[cfg(feature = "diarization")]
            let cache_may_bypass_model = args.diarize && args.diarize_cache.is_some();
            #[cfg(not(feature = "diarization"))]
            let cache_may_bypass_model = false;
            if !cache_may_bypass_model && !backend.is_downloaded(model) {
                return Err(not_downloaded(model));
            }
            EnginePlan::Whisper {
                model,
                correction_vocabulary,
            }
        }
    };
    Ok(RunPlan {
        stored,
        language,
        glossary,
        files,
        engine,
    })
}

/// The vocabulary `--correct-hints` repairs towards, or none without the flag.
pub(super) fn correction_vocabulary(
    args: &TranscribeArgs,
    glossary: &Glossary,
) -> Result<Vec<String>, DictationError> {
    if !args.correct_hints {
        return Ok(Vec::new());
    }
    if glossary.decoder_prompt().is_none() {
        return Err(DictationError::SettingsError(
            "--correct-hints requires a non-empty --hint/--prompt, saved initial_prompt, or selected profile dictionary"
                .to_string(),
        ));
    }
    let vocabulary = glossary.single_word_terms();
    // An explicit alias is a spacing-repair target on its own (#580).
    if vocabulary.is_empty() && glossary.squash_aliases().is_empty() {
        return Err(DictationError::SettingsError(
            "--correct-hints requires at least one single-word vocabulary item in the hint"
                .to_string(),
        ));
    }
    Ok(vocabulary)
}

/// Narrows the command line to what the pipelines of one file read. A command line run always
/// uses `CachePolicy::Normal`.
pub(super) fn file_options(args: &TranscribeArgs) -> FileOptions {
    FileOptions {
        progress_json: args.progress_json,
        correct_hints: args.correct_hints,
        correct_names: args.correct_names,
        decoder: DecoderFlags {
            vad: args.vad,
            no_vad: args.no_vad,
            beam_size: args.beam_size,
            parallel: args.parallel,
        },
        #[cfg(feature = "diarization")]
        diarization: args.diarize.then(|| DiarizationFlags {
            cache: args.diarize_cache.clone().map(|path| CacheRequest {
                path,
                policy: CachePolicy::Normal,
            }),
            exclusive_speech_embeddings: args.diarize_exclusive_speech_embeddings,
            threshold: args.diarize_threshold,
            diagnostics: args.diarize_diagnostics,
            speaker_count: args.speaker_count.into(),
            meeting_json: args.meeting_json,
        }),
    }
}

/// Returns whether the CLI flags require Whisper-only capabilities that
/// Pianissimo does not support. Plain `--diarize` and `--meeting-json` are
/// supported by Pianissimo in one pass (SAGA-591), so they do not force
/// Whisper unless combined with a Whisper-only option like `--diarize-cache`.
fn needs_whisper_for_args(args: &TranscribeArgs, has_diarize_cache: bool) -> bool {
    has_diarize_cache
        || args.vad
        || args.beam_size.is_some()
        || args.parallel.is_some()
        || args.correct_hints
        || args.prompt.is_some()
        || args.prompt_file.is_some()
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: TranscribeArgs,
    }

    fn parse(flags: &[&str]) -> TranscribeArgs {
        let mut argv = vec!["transcribe"];
        argv.extend_from_slice(flags);
        argv.push("input.wav");
        TestCli::parse_from(argv).args
    }

    #[test]
    fn diarization_without_whisper_only_flags_allows_pianissimo_default() {
        assert!(!needs_whisper_for_args(&parse(&[]), false));

        #[cfg(feature = "diarization")]
        {
            assert!(!needs_whisper_for_args(&parse(&["--diarize"]), false));
            assert!(!needs_whisper_for_args(
                &parse(&["--diarize", "--meeting-json"]),
                false
            ));
            // --diarize-cache forces Whisper
            let cached = parse(&["--diarize", "--diarize-cache", "cache.json"]);
            assert!(needs_whisper_for_args(&cached, true));
        }
    }

    #[test]
    fn whisper_only_flags_force_whisper_even_with_diarization() {
        assert!(needs_whisper_for_args(&parse(&["--vad"]), false));
        assert!(needs_whisper_for_args(&parse(&["--beam", "5"]), false));
        assert!(needs_whisper_for_args(&parse(&["--parallel", "2"]), false));
        assert!(needs_whisper_for_args(
            &parse(&["--correct-hints", "--json"]),
            false
        ));
        assert!(needs_whisper_for_args(&parse(&["--prompt", "term"]), false));
        assert!(needs_whisper_for_args(
            &parse(&["--prompt-file", "hints.txt"]),
            false
        ));
    }
}
