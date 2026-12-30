//! `sagascript transcribe`: one file or a batch through Whisper (or Pianissimo),
//! with optional diarization (#343).
//!
//! `run` plans the command ([`plan`]) and hands it to an engine: the Whisper
//! batch below, or the Pianissimo one. `transcribe_file` does one input: it
//! plans the file and delegates to the plain or the diarized pipeline, whose
//! steps are modules of their own:
//!
//! - `args`: the command line (`TranscribeArgs`) and its value parsers;
//! - `plan`: what a run and each file will do, decided before any work starts;
//! - `inputs`: expanding directories into the files to work on;
//! - `resolve`: language and model IDs, which model a run gets, the one-run glossary;
//! - `source`: where the audio comes from: decoding, or a diarization cache hit;
//! - `inference`: the Whisper backend as a run uses it (`InferenceBackend`), model
//!   loading and the language check that follows;
//! - `plain`, `diarized`: the two pipelines of one file;
//! - `vocab_correction`: glossary aliases and the opt-in one-edit hint repair;
//! - `language_detection`, `language_regions`: the language check and the sampled
//!   region detection, with their diagnostics;
//! - `services`: the collaborators a file run is handed (the Whisper backend and,
//!   with diarization, the speaker analysis), which a test replaces;
//! - `diarize`: the diarization cache policy, the speaker analysis seam, decoder
//!   options and concurrent analysis;
//! - `meeting`: the meeting entry points the app and reprocessing call, with their
//!   cancellation control and source hashing;
//! - `pianissimo`: the Pianissimo (engine host) path;
//! - `progress`: `--progress-json` events;
//! - `output`: the per-file result, the three output modes, warnings and the clipboard.
//!
//! The paths other code imports (`sagascript_cli::transcribe::*`) are
//! re-exported below.

use std::path::{Path, PathBuf};
use std::time::Instant;

use sagascript_core::error::DictationError;
use sagascript_core::glossary::Glossary;
use sagascript_core::meeting::pipeline::language_routing::detect_and_route_file_model_cancellable;
use sagascript_core::models::{FileModel, Language, WhisperModel};
use sagascript_core::settings::Settings;
use sagascript_core::transcription::WhisperBackend;

use crate::output::{errln, Out};

mod args;
mod inputs;
mod meeting;
mod output;
mod pianissimo;
mod plain;
mod plan;
mod resolve;
mod vocab_correction;

pub use self::args::TranscribeArgs;
pub use self::output::copy_to_clipboard;
pub(crate) use self::resolve::{effective_glossary, resolve_one_run_prompt};
pub use self::resolve::{
    model_id_string, parse_language, parse_model, resolve_effective_model, resolve_file_model,
    resolve_file_model_for_run,
};

use self::output::{BatchExecution, BatchSink, Clipboard, SystemClipboard};
#[cfg(feature = "diarization")]
use self::pianissimo::with_pianissimo_words;
use self::pianissimo::{
    run_pianissimo_batch, run_pianissimo_file, InstalledPianissimo, PianissimoBatch,
    RoutedPianissimoFile,
};
use self::plain::run_plain;
use self::plan::{file_options, plan_run, EnginePlan, RunPlan};
use crate::cancel::Canceller;
#[cfg(feature = "diarization")]
use sagascript_core::meeting::pipeline::diarize::OnnxAnalyzer;
#[cfg(feature = "diarization")]
use sagascript_core::meeting::pipeline::diarized::run_diarized;
use sagascript_core::meeting::pipeline::outcome::FileTranscription;
use sagascript_core::meeting::pipeline::plan::{plan_file, FileMode, FileRequest};
use sagascript_core::meeting::pipeline::progress::emit_progress;
use sagascript_core::meeting::pipeline::services::Services;

pub fn run(args: TranscribeArgs, out: &Out) -> Result<(), DictationError> {
    crate::cancel::install();
    // The one place the process-wide canceller is named for a command line run.
    let canceller = &crate::cancel::GLOBAL;
    let progress_json = args.progress_json;
    let started = Instant::now();
    let result = run_inner(args, canceller, out);
    if canceller.is_cancelled() {
        emit_progress(out, progress_json, started, "cancelled", None);
    }
    result
}

/// Plans the run and hands it to its engine, wired to the process: the real
/// backends, the system clipboard, and `canceller`.
fn run_inner(args: TranscribeArgs, canceller: &Canceller, out: &Out) -> Result<(), DictationError> {
    // One backend for the run: it answers the plan's model preflight and, if the
    // plan picks Whisper, does the work.
    let backend = std::sync::Arc::new(WhisperBackend::new());
    let RunPlan {
        stored,
        language,
        glossary,
        files,
        engine,
    } = plan_run(&args, &*backend)?;
    match engine {
        #[cfg(feature = "diarization")]
        EnginePlan::Pianissimo(model) if args.diarize || args.meeting_json => {
            let batch = PianissimoBatch {
                model,
                args: &args,
                files: &files,
                language,
                glossary: &glossary,
                default_boost: stored.pianissimo_glossary_boost,
                clipboard: &SystemClipboard,
            };
            with_pianissimo_words(&batch, &InstalledPianissimo, canceller, out, |words| {
                run_whisper_batch(
                    &WhisperBatch {
                        args: &args,
                        files: &files,
                        stored: &stored,
                        language,
                        // Never read: the word source stands in for Whisper.
                        model: WhisperModel::KbWhisperBase,
                        glossary: &glossary,
                        correction_vocabulary: &[],
                        clipboard: &SystemClipboard,
                    },
                    Services {
                        backend: &*backend,
                        analyzer: &OnnxAnalyzer,
                        words: Some(words),
                        canceller,
                        build_revision: crate::GIT_HASH,
                    },
                    out,
                )
            })
        }
        EnginePlan::Pianissimo(model) => run_pianissimo_batch(
            &PianissimoBatch {
                model,
                args: &args,
                files: &files,
                language,
                glossary: &glossary,
                default_boost: stored.pianissimo_glossary_boost,
                clipboard: &SystemClipboard,
            },
            &InstalledPianissimo,
            canceller,
            out,
        ),
        EnginePlan::Whisper {
            model,
            correction_vocabulary,
        } => {
            let _abort_whisper = {
                let backend = backend.clone();
                canceller.register(move || backend.request_cancel())
            };
            run_whisper_batch(
                &WhisperBatch {
                    args: &args,
                    files: &files,
                    stored: &stored,
                    language,
                    model,
                    glossary: &glossary,
                    correction_vocabulary: &correction_vocabulary,
                    clipboard: &SystemClipboard,
                },
                Services {
                    backend: &*backend,
                    #[cfg(feature = "diarization")]
                    analyzer: &OnnxAnalyzer,
                    #[cfg(feature = "diarization")]
                    words: None,
                    canceller,
                    build_revision: crate::GIT_HASH,
                },
                out,
            )
        }
        EnginePlan::AutoRoute {
            allow_pianissimo,
            correction_vocabulary,
        } => {
            let _abort_whisper = {
                let backend = backend.clone();
                canceller.register(move || backend.request_cancel())
            };
            run_auto_routed_batch(
                &AutoRouteBatch {
                    args: &args,
                    files: &files,
                    stored: &stored,
                    glossary: &glossary,
                    correction_vocabulary: &correction_vocabulary,
                    allow_pianissimo,
                    clipboard: &SystemClipboard,
                },
                Services {
                    backend: &*backend,
                    #[cfg(feature = "diarization")]
                    analyzer: &OnnxAnalyzer,
                    #[cfg(feature = "diarization")]
                    words: None,
                    canceller,
                    build_revision: crate::GIT_HASH,
                },
                out,
            )
        }
    }
}

struct AutoRouteBatch<'a> {
    args: &'a TranscribeArgs,
    files: &'a [PathBuf],
    stored: &'a Settings,
    glossary: &'a Glossary,
    correction_vocabulary: &'a [String],
    allow_pianissimo: bool,
    clipboard: &'a dyn Clipboard,
}

/// Per-file local language detection and model routing for `--language auto`
/// when no explicit model is requested (SAGA-610).
fn run_auto_routed_batch(
    batch: &AutoRouteBatch<'_>,
    services: Services<'_>,
    out: &Out,
) -> Result<(), DictationError> {
    let AutoRouteBatch {
        args,
        files,
        stored,
        glossary,
        correction_vocabulary,
        allow_pianissimo,
        clipboard,
    } = *batch;
    let options = file_options(args);
    let mut loaded_whisper: Option<WhisperModel> = None;
    let mut sink = BatchSink::new(args, files.len());
    let (processed, failures) = process_batch_with(
        services.canceller,
        files,
        args.fail_fast,
        |index, file| {
            errln!(out, "[{}/{}] {}", index + 1, files.len(), file.display());
            let audio =
                sagascript_core::audio::decoder::decode_audio_file_with_control(file, &|| {
                    services.canceller.check()
                })?;
            let decision = detect_and_route_file_model_cancellable(
                out,
                stored,
                Language::Auto,
                &audio,
                allow_pianissimo,
                &|| services.canceller.check(),
            )?;
            match decision.model {
                #[cfg(feature = "diarization")]
                FileModel::Pianissimo(model) if args.diarize || args.meeting_json => {
                    let single_file = [file.to_path_buf()];
                    let p_batch = PianissimoBatch {
                        model,
                        args,
                        files: &single_file,
                        language: decision.effective_language,
                        glossary,
                        default_boost: stored.pianissimo_glossary_boost,
                        clipboard,
                    };
                    let mut output = with_pianissimo_words(
                        &p_batch,
                        &InstalledPianissimo,
                        services.canceller,
                        out,
                        |words| {
                            let mut model_loaded = false;
                            transcribe_file(
                                &FileRequest {
                                    options: &options,
                                    file,
                                    stored,
                                    language: decision.effective_language,
                                    // Never read: Pianissimo supplies the words.
                                    model: WhisperModel::KbWhisperBase,
                                    glossary,
                                    correction_vocabulary: &[],
                                    control: None,
                                },
                                Services {
                                    words: Some(words),
                                    ..services
                                },
                                &mut model_loaded,
                                out,
                            )
                        },
                    )?;
                    if let Some(detected) = decision.detected_language.as_ref() {
                        if let Some(obj) = output.json.as_object_mut() {
                            if obj
                                .get("detected_language")
                                .is_none_or(serde_json::Value::is_null)
                            {
                                if let Ok(value) = serde_json::to_value(detected) {
                                    obj.insert("detected_language".to_string(), value);
                                }
                            }
                        }
                    }
                    Ok(output)
                }
                FileModel::Pianissimo(model) => run_pianissimo_file(
                    RoutedPianissimoFile {
                        model,
                        args,
                        file,
                        language: decision.effective_language,
                        glossary,
                        default_boost: stored.pianissimo_glossary_boost,
                        detected_language: decision.detected_language.as_ref(),
                    },
                    &InstalledPianissimo,
                    services.canceller,
                    out,
                ),
                FileModel::Whisper(model) => {
                    let mut model_loaded = loaded_whisper == Some(model);
                    let mut output = transcribe_file(
                        &FileRequest {
                            options: &options,
                            file,
                            stored,
                            language: decision.effective_language,
                            model,
                            glossary,
                            correction_vocabulary,
                            control: None,
                        },
                        services,
                        &mut model_loaded,
                        out,
                    )?;
                    if model_loaded {
                        loaded_whisper = Some(model);
                    }
                    if let Some(detected) = decision.detected_language.as_ref() {
                        if let Some(obj) = output.json.as_object_mut() {
                            if obj
                                .get("detected_language")
                                .is_none_or(serde_json::Value::is_null)
                            {
                                if let Ok(value) = serde_json::to_value(detected) {
                                    obj.insert("detected_language".to_string(), value);
                                }
                            }
                        }
                    }
                    Ok(output)
                }
            }
        },
        |execution| sink.emit(out, args, clipboard, execution),
    )?;
    sink.finish(out)?;
    if failures > 0 {
        return Err(DictationError::TranscriptionFailed(format!(
            "{failures} of {processed} batch item(s) failed"
        )));
    }
    Ok(())
}

/// What a Whisper batch needs besides its [`Services`] and the output: the
/// planned run, and where `--clipboard` puts the transcript.
struct WhisperBatch<'a> {
    args: &'a TranscribeArgs,
    files: &'a [PathBuf],
    stored: &'a Settings,
    language: Language,
    model: WhisperModel,
    glossary: &'a Glossary,
    correction_vocabulary: &'a [String],
    clipboard: &'a dyn Clipboard,
}

/// Transcribes the files one after another with `services`, writing each
/// outcome as it is done and the batch's summary at the end.
///
/// Model loading is lazy so a validated diarization-cache hit never maps
/// several gigabytes of weights that it will not use. Batch processing is
/// sequential, so one flag safely preserves the load-once behavior.
fn run_whisper_batch(
    batch: &WhisperBatch<'_>,
    services: Services<'_>,
    out: &Out,
) -> Result<(), DictationError> {
    let WhisperBatch {
        args,
        files,
        stored,
        language,
        model,
        glossary,
        correction_vocabulary,
        clipboard,
    } = *batch;
    let mut model_loaded = false;
    let options = file_options(args);

    let mut sink = BatchSink::new(args, files.len());
    let (processed, failures) = process_batch_with(
        services.canceller,
        files,
        args.fail_fast,
        |index, file| {
            errln!(out, "[{}/{}] {}", index + 1, files.len(), file.display());
            transcribe_file(
                &FileRequest {
                    options: &options,
                    file,
                    stored,
                    language,
                    model,
                    glossary,
                    correction_vocabulary,
                    control: None,
                },
                services,
                &mut model_loaded,
                out,
            )
        },
        |execution| sink.emit(out, args, clipboard, execution),
    )?;
    sink.finish(out)?;

    if failures > 0 {
        return Err(DictationError::TranscriptionFailed(format!(
            "{failures} of {} batch item(s) failed",
            processed
        )));
    }
    Ok(())
}

fn process_batch_with<F, E>(
    canceller: &crate::cancel::Canceller,
    files: &[PathBuf],
    fail_fast: bool,
    mut process: F,
    mut emit: E,
) -> Result<(usize, usize), DictationError>
where
    F: FnMut(usize, &Path) -> Result<FileTranscription, DictationError>,
    E: FnMut(BatchExecution) -> Result<(), DictationError>,
{
    let mut processed = 0usize;
    let mut failures = 0usize;
    for (index, file) in files.iter().enumerate() {
        // Ctrl-C cancels the whole batch: no further files start and no
        // partial result for the interrupted one is emitted.
        canceller.check()?;
        let output = process(index, file);
        canceller.check()?;
        let failed = output.is_err();
        processed += 1;
        failures += usize::from(failed);
        emit(BatchExecution {
            source: file.clone(),
            output,
        })?;
        if failed && fail_fast {
            break;
        }
    }
    Ok((processed, failures))
}

/// Transcribes one input: plans the file, then runs the pipeline its mode
/// calls for. `model_loaded` is the batch's memory of whether the model is
/// resident.
fn transcribe_file(
    request: &FileRequest<'_>,
    services: Services<'_>,
    model_loaded: &mut bool,
    out: &Out,
) -> Result<FileTranscription, DictationError> {
    let plan = plan_file(request)?;
    match plan.mode {
        #[cfg(feature = "diarization")]
        FileMode::Diarized(diarization) => run_diarized(
            request,
            plan.started,
            *diarization,
            services,
            model_loaded,
            out,
        ),
        FileMode::Plain => run_plain(request, plan.started, services, model_loaded, out),
    }
}

#[cfg(test)]
#[path = "../transcribe_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../transcribe_file_tests.rs"]
mod file_tests;
