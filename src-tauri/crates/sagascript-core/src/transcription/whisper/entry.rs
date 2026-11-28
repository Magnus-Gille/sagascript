use std::time::Instant;

use tracing::{info, warn};
use whisper_rs::{
    get_lang_str, FullParams, SamplingStrategy, WhisperState, WhisperVadContext,
    WhisperVadContextParams, WhisperVadParams,
};

use crate::error::DictationError;
use crate::models::{Language, WhisperModel};
use crate::transcription::chunking::plan_chunks;
use crate::transcription::diagnostics::LanguageDetection;
use crate::transcription::model;

use super::parallel::{ParallelJob, MAX_PARALLEL_CHUNKS, MIN_PARALLEL_CHUNK_SAMPLES};
use super::progress::{clamped_progress_callback, started_progress_callback};
use super::stitch::{display_transcript, sanitize_segment_bounds, strip_timestamp_tokens};
use super::words::dtw_segment_timestamps;
use super::{
    ContextProfile, DictationTimings, TranscribeOptions, TranscribeRequest, TranscriptSegment,
    WhisperBackend,
};
use crate::transcription::diagnostics::without_prompt_echo;

/// Mean of per-token log-probabilities; `None` for an empty slice.
fn mean_logprob(plogs: &[f32]) -> Option<f32> {
    if plogs.is_empty() {
        return None;
    }
    Some(plogs.iter().sum::<f32>() / plogs.len() as f32)
}

/// Derive the same text-token log-probability mean for every Whisper output
/// path. The binding exposes token data, but not Whisper's internal segment
/// confidence value; token IDs at or above EOT are special tokens and are
/// excluded from this diagnostic.
pub(super) fn segment_mean_logprob(
    segment: &whisper_rs::WhisperSegment<'_>,
    token_eot: i32,
) -> Option<f32> {
    let mut plogs = Vec::with_capacity(segment.n_tokens().max(0) as usize);
    for token_index in 0..segment.n_tokens() {
        if let Some(token) = segment.get_token(token_index) {
            if token.token_id() < token_eot {
                plogs.push(token.token_data().plog);
            }
        }
    }
    mean_logprob(&plogs)
}

/// How a piece of audio is decoded, apart from the audio itself and the state
/// it runs on.
#[derive(Clone, Copy)]
pub(super) struct DecodeSettings<'a> {
    pub(super) model: WhisperModel,
    pub(super) language: Language,
    pub(super) options: &'a TranscribeOptions,
    /// End-of-text token id of the loaded context; token ids at or above it
    /// are special tokens, excluded from the avg-logprob diagnostic.
    pub(super) token_eot: i32,
}

/// One chunk to decode: its audio, where it starts in the whole recording and
/// how to decode it.
#[derive(Clone, Copy)]
pub(super) struct ChunkJob<'a> {
    pub(super) audio: &'a [f32],
    /// Seconds added to every segment time.
    pub(super) offset_seconds: f64,
    pub(super) settings: DecodeSettings<'a>,
}

/// Which decoding call site is asking for flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DecodePath {
    /// File transcription (single or parallel chunk), live dictation, CLI
    /// record and every other text path that goes through `full_params`.
    Text { segment_timestamps: bool },
    /// Word-timestamp / diarization / meeting path.
    WordTimestamps,
}

/// Per-call-site whisper decoding flags, kept pure so they can be unit tested.
///
/// Generative timestamps must stay ON everywhere: with `no_timestamps` whisper.cpp
/// advances its seek by a full 30 s window after each decode, so an early
/// end-of-text after a pause silently drops the rest of the window (issue #236,
/// about 11% of words on long Swedish audio, and the tail of any <=30 s clip).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DecodeFlags {
    pub(super) no_timestamps: bool,
    pub(super) token_timestamps: bool,
}

impl DecodeFlags {
    pub(super) fn for_path(path: DecodePath) -> Self {
        match path {
            DecodePath::Text { segment_timestamps } => Self {
                no_timestamps: false,
                token_timestamps: segment_timestamps,
            },
            DecodePath::WordTimestamps => Self {
                no_timestamps: false,
                token_timestamps: true,
            },
        }
    }
}

/// Re-decode the dense-speech spans the first pass left uncovered (#273),
/// once, within the redecode budget. Re-decodes are plain requests: no hooks
/// and no parallel chunks. A cancel (`cancelled`) during or after the
/// re-decodes discards the partial result as `Cancelled`.
///
/// Split out of [`WhisperBackend::transcribe_with_gap_recovery`] so the
/// wiring can be tested with a fake `decode`.
fn recover_gaps(
    audio: &[f32],
    language: Language,
    options: &TranscribeOptions,
    model: WhisperModel,
    segments: Vec<TranscriptSegment>,
    cancelled: &dyn Fn() -> bool,
    mut decode: impl FnMut(TranscribeRequest<'_>) -> Result<Vec<TranscriptSegment>, DictationError>,
) -> Result<Vec<TranscriptSegment>, DictationError> {
    let limits = crate::transcription::gap_redecode::RedecodeLimits::for_audio(
        audio.len() as f64 / 16_000.0,
        model.no_speech_threshold(),
    );
    let mut redecode_options = options.clone();
    redecode_options.parallel_chunks = 1;
    // The first pass's VAD already judged these spans silent; re-decode them
    // as plain audio or the retry would repeat the same decision.
    redecode_options.vad_model_path = None;
    let recovered = crate::transcription::gap_redecode::redecode_uncovered_speech_cancellable(
        audio,
        segments,
        &limits,
        cancelled,
        |slice| decode(TranscribeRequest::new(slice, language, &redecode_options)),
    );
    if cancelled() {
        return Err(WhisperBackend::cancelled_error());
    }
    Ok(recovered)
}

impl WhisperBackend {
    /// Run Whisper's local language classifier on a bounded, speech-rich
    /// preview of the decoded audio. English-only models cannot classify
    /// languages and return `Ok(None)`.
    ///
    /// The preview is capped at 30 seconds and chosen from the first five
    /// minutes by RMS energy. This keeps the check cheap while avoiding a
    /// silent intro when the recording starts later.
    pub fn detect_language(
        &self,
        audio: &[f32],
    ) -> Result<Option<LanguageDetection>, DictationError> {
        if audio.is_empty() {
            return Err(DictationError::NoAudioCaptured);
        }

        let is_multilingual = self.active_context()?.is_multilingual();
        if !is_multilingual {
            return Ok(None);
        }

        let preview = language_detection_preview(audio);
        let n_threads = whisper_threads().max(1) as usize;
        self.with_warm_state(|state| {
            state.pcm_to_mel(preview, n_threads).map_err(|error| {
                DictationError::TranscriptionFailed(format!(
                    "Language detection spectrogram failed: {error}"
                ))
            })?;
            let (language_id, probabilities) =
                state.lang_detect(0, n_threads).map_err(|error| {
                    DictationError::TranscriptionFailed(format!(
                        "Language detection failed: {error}"
                    ))
                })?;
            let language = get_lang_str(language_id).ok_or_else(|| {
                DictationError::TranscriptionFailed(format!(
                    "Language detection returned unknown language id {language_id}"
                ))
            })?;
            let probability = probabilities
                .get(language_id as usize)
                .copied()
                .unwrap_or_default();
            Ok(Some(LanguageDetection {
                language: language.to_string(),
                probability,
            }))
        })
    }

    /// Keep selection and inference in one transaction: startup warmup or a
    /// second language must not swap the active context between these steps.
    /// The request's hooks are honoured; a `live` request skips near-silent
    /// audio before any model is acquired. Blocking; desktop callers must use
    /// spawn_blocking.
    pub fn transcribe_dictation(
        &self,
        model: WhisperModel,
        request: TranscribeRequest<'_>,
        timings: &mut DictationTimings,
    ) -> Result<String, DictationError> {
        *timings = DictationTimings::default();
        let Some(request) = request.after_live_guard()? else {
            return Ok(String::new());
        };
        self.dictation_transaction(
            timings,
            |timings| {
                timings.model_cached = !self.needs_reload(model);
                self.ensure_model_inner(model, ContextProfile::FlashAttention)
            },
            || self.transcribe_text(request),
        )
    }

    /// The transaction behind [`Self::transcribe_dictation`]: wait for the load
    /// lock, make the model active (`select`, which also records whether it was
    /// already resident), then run `infer` while the selection stays pinned,
    /// timing each step. Split out so the bookkeeping can be tested without a
    /// loadable model.
    pub(super) fn dictation_transaction(
        &self,
        timings: &mut DictationTimings,
        select: impl FnOnce(&mut DictationTimings) -> Result<(), DictationError>,
        infer: impl FnOnce() -> Result<String, DictationError>,
    ) -> Result<String, DictationError> {
        *timings = DictationTimings::default();
        let model_started = Instant::now();
        timings.model_acquisition_started = true;
        let _load = match self.lock_load_bounded() {
            Ok(load) => load,
            Err(error) => {
                timings.model_ms = model_started.elapsed().as_secs_f64() * 1000.0;
                return Err(error);
            }
        };
        let selection = select(timings);
        timings.model_ms = model_started.elapsed().as_secs_f64() * 1000.0;
        selection?;
        timings.model_ready_at = Some(Instant::now());
        timings.inference_started = true;
        let inference_started = Instant::now();
        let result = infer();
        timings.inference_ms = inference_started.elapsed().as_secs_f64() * 1000.0;
        result
    }

    pub fn warmup_model(
        &self,
        model: WhisperModel,
        language: Language,
    ) -> Result<(), DictationError> {
        let mut timings = DictationTimings::default();
        self.transcribe_dictation(
            model,
            TranscribeRequest::new(&[0.0; 1600], language, &TranscribeOptions::default()),
            &mut timings,
        )?;
        Ok(())
    }

    /// Pre-compile inference kernels and warm the reusable state by running a
    /// short silent inference. Call once after the model is loaded so the first
    /// real dictation doesn't pay the Metal/CoreML kernel-compile + state-init
    /// cost. Best-effort — a failure here is non-fatal.
    pub fn warmup(&self, language: Language) -> Result<(), DictationError> {
        // 0.1s of silence is enough to build the compute graph and compile the
        // kernels (whisper pads to its 30s window internally regardless).
        let silence = vec![0.0f32; 1600];
        self.transcribe_text(TranscribeRequest::new(
            &silence,
            language,
            &TranscribeOptions::default(),
        ))?;
        info!("Whisper warmup complete");
        Ok(())
    }

    /// Transcribe on the loaded model and return the display text: the raw
    /// segment texts joined, then display-only non-speech marker normalization
    /// (see [`display_transcript`]). Timestamped segment text stays raw; use
    /// [`Self::transcribe_segments`] for it. Blocking — call from
    /// spawn_blocking.
    pub fn transcribe_text(
        &self,
        request: TranscribeRequest<'_>,
    ) -> Result<String, DictationError> {
        let language = request.language;
        let prompt = request.options.echo_guard_prompt().map(str::to_owned);
        let segments = self.transcribe_segments(request)?;
        // Whisper sometimes reads its own vocabulary prompt back over silence;
        // that is never what the user said (SAGA-579).
        let segments = without_prompt_echo(segments, prompt.as_deref());
        Ok(display_transcript(&segments, language))
    }

    /// Plain-file transcription with recovery of speech Whisper's windowing
    /// skipped (#273): runs [`Self::transcribe_segments`], then re-decodes
    /// dense-speech uncovered spans once, within a bounded budget (see
    /// [`crate::transcription::gap_redecode`]). The request's hooks observe the
    /// first pass only. Shared by the CLI and the app's plain file
    /// transcription; diarization and meeting paths do not use it. The display
    /// text of the result is [`display_transcript`].
    pub fn transcribe_with_gap_recovery(
        &self,
        request: TranscribeRequest<'_>,
    ) -> Result<Vec<TranscriptSegment>, DictationError> {
        // Near-silence is nothing to transcribe, not a first pass that came
        // back empty and has gaps to recover.
        let Some(request) = request.after_live_guard()? else {
            return Ok(Vec::new());
        };
        let (audio, language, options) = (request.audio, request.language, request.options);
        let segments = self.transcribe_segments(request)?;
        let model = self.loaded_model().ok_or(DictationError::ModelNotLoaded)?;
        recover_gaps(
            audio,
            language,
            options,
            model,
            segments,
            &|| self.is_cancel_requested(),
            |request| self.transcribe_segments(request),
        )
    }

    /// Core transcription entry point: the individual whisper segments with
    /// timing and confidence metadata ([`TranscriptSegment`]). Honors the
    /// request's [`TranscribeOptions`] (prompt, beam search, temperature
    /// fallback, VAD, parallel chunks) and hooks. Blocking — call from
    /// spawn_blocking.
    pub fn transcribe_segments(
        &self,
        request: TranscribeRequest<'_>,
    ) -> Result<Vec<TranscriptSegment>, DictationError> {
        let Some(request) = request.after_live_guard()? else {
            return Ok(Vec::new());
        };
        let TranscribeRequest {
            audio,
            language,
            options: opts,
            hooks,
            live: _,
        } = request;
        if audio.is_empty() {
            return Err(DictationError::NoAudioCaptured);
        }

        // End-of-text token id, used to exclude special tokens from the
        // avg-logprob computation (matching whisper.cpp's confidence examples:
        // text tokens have id < eot). Read from a context handle taken under
        // one short lock and dropped again, so no runtime lock is held when
        // with_warm_state acquires the state lock.
        let (model, token_eot) = self.active_model_and_eot()?;

        // Leave 0% (#237) once compute resources are held, i.e. right after
        // `on_encode_start` fires (or on the first real callback), so the
        // phase never goes "transcribing 1%" -> "encoding" and state-lock
        // waiting is not counted as transcribing.
        let on_progress = hooks.on_progress.unwrap_or_else(|| Box::new(|_| {}));
        let (on_progress, begin_progress) = started_progress_callback(on_progress);
        let on_encode_start = hooks.on_encode_start;
        let encode_start_then_begin = || {
            if let Some(on_encode_start) = on_encode_start {
                on_encode_start();
            }
            begin_progress();
        };
        let on_encode_start: Option<&dyn Fn()> = Some(&encode_start_then_begin);

        let settings = DecodeSettings {
            model,
            language,
            options: opts,
            token_eot,
        };
        let chunks = plan_chunks(
            audio,
            opts.parallel_chunks.clamp(1, MAX_PARALLEL_CHUNKS),
            MIN_PARALLEL_CHUNK_SAMPLES,
        );

        info!(
            "Starting local transcription: {} samples, {} threads/state, {} chunk(s), lang={:?}, beam={}, temp_fallback={}, vad={}",
            audio.len(),
            whisper_threads(),
            chunks.len(),
            language,
            opts.beam_size,
            opts.temperature_fallback,
            opts.vad_model_path.is_some()
        );

        if chunks.len() == 1 {
            return self.with_warm_state(|state| {
                if let Some(on_encode_start) = on_encode_start {
                    on_encode_start();
                }
                self.transcribe_chunk_segments(
                    state,
                    ChunkJob {
                        audio,
                        offset_seconds: 0.0,
                        settings,
                    },
                    on_progress,
                )
            });
        }

        self.transcribe_parallel_segments(ParallelJob {
            audio,
            chunks: &chunks,
            settings,
            on_progress: Box::new(on_progress),
            on_encode_start,
        })
    }

    /// Decode one chunk on `state` and return its segments, shifted by the
    /// chunk's offset.
    pub(super) fn transcribe_chunk_segments(
        &self,
        state: &mut WhisperState,
        job: ChunkJob<'_>,
        on_progress: impl FnMut(i32) + 'static,
    ) -> Result<Vec<TranscriptSegment>, DictationError> {
        let ChunkJob {
            audio,
            offset_seconds,
            settings:
                DecodeSettings {
                    model,
                    language,
                    options: opts,
                    token_eot,
                },
        } = job;
        if let Some(vad_path) = &opts.vad_model_path {
            // `WhisperState::full` is whisper.cpp's `whisper_full_with_state`,
            // which never applies the VAD parameters (only `whisper_full`
            // does), so VAD is applied here: detect speech spans and decode
            // each one separately, with no context carried between spans.
            if self.is_cancel_requested() {
                return Err(DictationError::Cancelled);
            }
            let spans = vad_speech_spans(vad_path, audio)?;
            if self.is_cancel_requested() {
                return Err(DictationError::Cancelled);
            }
            let mut plain = opts.clone();
            plain.vad_model_path = None;
            let total = spans.len().max(1) as i32;
            let mut on_progress = on_progress;
            let mut segments = Vec::new();
            for (index, (start, end)) in spans.into_iter().enumerate() {
                segments.extend(self.transcribe_chunk_plain(
                    state,
                    ChunkJob {
                        audio: &audio[start..end],
                        offset_seconds: offset_seconds + start as f64 / 16_000.0,
                        settings: DecodeSettings {
                            model,
                            language,
                            options: &plain,
                            token_eot,
                        },
                    },
                    |_| {},
                )?);
                on_progress((index as i32 + 1) * 100 / total);
            }
            // No speech at all is still a completed chunk.
            on_progress(100);
            return Ok(segments);
        }
        self.transcribe_chunk_plain(
            state,
            ChunkJob {
                audio,
                offset_seconds,
                settings: DecodeSettings {
                    model,
                    language,
                    options: opts,
                    token_eot,
                },
            },
            on_progress,
        )
    }

    /// Decode one chunk on `state` in a single Whisper call (no VAD split).
    fn transcribe_chunk_plain(
        &self,
        state: &mut WhisperState,
        job: ChunkJob<'_>,
        on_progress: impl FnMut(i32) + 'static,
    ) -> Result<Vec<TranscriptSegment>, DictationError> {
        let ChunkJob {
            audio,
            offset_seconds,
            settings:
                DecodeSettings {
                    model,
                    language,
                    options: opts,
                    token_eot,
                },
        } = job;
        let mut params = self.full_params(model, language, opts, on_progress)?;
        self.install_abort_callback(&mut params);
        state.full(params, audio).map_err(|error| {
            DictationError::TranscriptionFailed(format!("Whisper inference failed: {error}"))
        })?;

        let n_segments = state.full_n_segments();
        let mut segments = Vec::with_capacity(n_segments.max(0) as usize);
        let chunk_duration = audio.len() as f64 / 16_000.0;
        let mut previous_end = 0.0;
        for index in 0..n_segments {
            let Some(segment) = state.get_segment(index) else {
                continue;
            };
            let text = match segment.to_str() {
                Ok(text) => strip_timestamp_tokens(text),
                Err(error) => {
                    warn!(
                        "Segment {index} failed UTF-8 conversion, dropping from transcript: {error}"
                    );
                    continue;
                }
            };
            let raw_bounds = if opts.segment_timestamps {
                // `None` when the context has no DTW (a flash-attention
                // context never does): the segment's own timestamps stand.
                dtw_segment_timestamps(&segment, 0.0).unwrap_or_else(|| {
                    (
                        segment.start_timestamp() as f64 / 100.0,
                        segment.end_timestamp() as f64 / 100.0,
                    )
                })
            } else {
                (
                    segment.start_timestamp() as f64 / 100.0,
                    segment.end_timestamp() as f64 / 100.0,
                )
            };
            let (start, end) =
                sanitize_segment_bounds(raw_bounds.0, raw_bounds.1, chunk_duration, previous_end);
            previous_end = end;
            segments.push(TranscriptSegment {
                start: start + offset_seconds,
                end: end + offset_seconds,
                text,
                avg_logprob: segment_mean_logprob(&segment, token_eot),
                no_speech_prob: segment.no_speech_probability(),
            });
        }
        Ok(segments)
    }

    fn full_params(
        &self,
        model: WhisperModel,
        language: Language,
        opts: &TranscribeOptions,
        on_progress: impl FnMut(i32) + 'static,
    ) -> Result<FullParams<'static, 'static>, DictationError> {
        let beam_size = opts.beam_size.clamp(0, 8);
        let strategy = if beam_size >= 2 {
            SamplingStrategy::BeamSearch {
                beam_size: beam_size as i32,
                patience: -1.0,
            }
        } else {
            SamplingStrategy::Greedy { best_of: 1 }
        };
        let mut params = FullParams::new(strategy);
        params.set_language(language.whisper_code());
        params.set_n_threads(whisper_threads());
        params.set_temperature(0.0);
        params.set_temperature_inc(if opts.temperature_fallback { 0.2 } else { 0.0 });
        params.set_translate(false);
        let flags = DecodeFlags::for_path(DecodePath::Text {
            segment_timestamps: opts.segment_timestamps,
        });
        params.set_no_timestamps(flags.no_timestamps);
        params.set_token_timestamps(flags.token_timestamps);
        params.set_print_timestamps(false);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_no_speech_thold(model.no_speech_threshold());
        params.set_suppress_blank(true);
        if let Some(prompt) = &opts.prompt {
            if !prompt.is_empty() {
                params.set_initial_prompt(prompt);
            }
        }
        if let Some(vad_path) = &opts.vad_model_path {
            model::verify_vad_model(std::path::Path::new(vad_path))?;
            params.set_vad_model_path(Some(vad_path.as_str()));
            let mut vad = WhisperVadParams::new();
            vad.set_threshold(0.5);
            vad.set_min_silence_duration(200);
            vad.set_speech_pad(50);
            params.set_vad_params(vad);
            params.enable_vad(true);
        }
        params.set_progress_callback_safe(clamped_progress_callback(on_progress));
        Ok(params)
    }
}

/// Silence of at least this long ends a speech span (VAD segmented decode).
pub(super) const VAD_MIN_SILENCE_MS: i32 = 400;
/// Padding kept around each span so word edges are not clipped.
pub(super) const VAD_SPAN_PAD_SAMPLES: usize = 16_000 / 5;
/// A span never exceeds this, so one decode stays within Whisper's window.
const VAD_MAX_SPEECH_S: f32 = 28.0;

/// Speech spans (start, end sample offsets) found by the Silero VAD, padded
/// and merged when the padding makes neighbours touch. Empty when no speech.
pub(super) fn vad_speech_spans(
    vad_path: &str,
    audio: &[f32],
) -> Result<Vec<(usize, usize)>, DictationError> {
    model::verify_vad_model(std::path::Path::new(vad_path))?;
    if audio.is_empty() {
        return Ok(Vec::new());
    }
    let mut context =
        WhisperVadContext::new(vad_path, WhisperVadContextParams::new()).map_err(|error| {
            DictationError::TranscriptionFailed(format!("VAD init failed: {error}"))
        })?;
    let mut vad = WhisperVadParams::new();
    vad.set_threshold(0.5);
    vad.set_min_silence_duration(VAD_MIN_SILENCE_MS);
    vad.set_max_speech_duration(VAD_MAX_SPEECH_S);
    vad.set_speech_pad(50);
    let vad_failed =
        |detail: String| DictationError::TranscriptionFailed(format!("VAD failed: {detail}"));
    context
        .detect_speech(audio)
        .map_err(|error| vad_failed(error.to_string()))?;
    if !vad_scan_completed(context.probabilities()) {
        return Err(vad_failed("speech detection stopped early".to_string()));
    }
    let segments = context
        .segments_from_probabilities(vad)
        .map_err(|error| vad_failed(error.to_string()))?;
    let to_sample = |centiseconds: f32| (centiseconds.max(0.0) as f64 * 160.0).round() as usize;
    let raw: Vec<(usize, usize)> = segments
        .map(|segment| (to_sample(segment.start), to_sample(segment.end)))
        .collect();
    let padded = pad_and_merge_spans(&raw, audio.len(), VAD_SPAN_PAD_SAMPLES);
    Ok(split_long_spans(
        &padded,
        VAD_MAX_SPAN_SAMPLES,
        context.probabilities(),
    ))
}

/// whisper.cpp leaves its frame loop on a compute error and still reports
/// success, so the remaining probabilities keep the zero they were allocated
/// with. The model ends in a sigmoid and stays above zero even for digital
/// silence, so a trailing exact zero means the scan did not finish.
fn vad_scan_completed(probabilities: &[f32]) -> bool {
    probabilities.last().is_some_and(|&last| last > 0.0)
}

/// Longest span handed to one decode.
const VAD_MAX_SPAN_SAMPLES: usize = 28 * 16_000;
/// Samples behind each probability of the Silero VAD at 16 kHz.
const VAD_FRAME_SAMPLES: usize = 512;

/// Cut every span longer than `max` where the VAD heard the least speech in the
/// second half of its reach, so the cut falls in a pause rather than inside a
/// word. The last piece keeps at least an eighth of `max`. The VAD's own
/// maximum speech duration does not bound the length: whisper.cpp merges the
/// pieces again when less than 200 ms separates them, and padding merges more.
fn split_long_spans(
    spans: &[(usize, usize)],
    max: usize,
    probabilities: &[f32],
) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(spans.len());
    for &(mut start, end) in spans {
        while end - start > max {
            let reach = (start + max).min(end - max / 8);
            let cut = quietest_point(probabilities, start + max / 2, reach).unwrap_or(reach);
            out.push((start, cut));
            start = cut;
        }
        out.push((start, end));
    }
    out
}

/// Middle of the least speech-like VAD frame whose middle lies in `from..=to`,
/// the latest one on a tie.
fn quietest_point(probabilities: &[f32], from: usize, to: usize) -> Option<usize> {
    let middle = |frame: usize| frame * VAD_FRAME_SAMPLES + VAD_FRAME_SAMPLES / 2;
    let frames = from / VAD_FRAME_SAMPLES..probabilities.len().min(to / VAD_FRAME_SAMPLES + 1);
    frames
        .rev()
        .filter(|&frame| (from..=to).contains(&middle(frame)))
        .min_by(|&a, &b| probabilities[a].total_cmp(&probabilities[b]))
        .map(middle)
}

/// Pad every span by `pad` samples on both sides, clamp to `len` and merge
/// spans that then overlap or touch. Input spans are in time order.
fn pad_and_merge_spans(spans: &[(usize, usize)], len: usize, pad: usize) -> Vec<(usize, usize)> {
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for &(start, end) in spans {
        let start = start.saturating_sub(pad).min(len);
        let end = (end + pad).min(len);
        if end <= start {
            continue;
        }
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Choose at most 30 seconds from the first five minutes for language
/// detection, preferring the non-overlapping window with the highest RMS
/// energy. Scanning non-overlapping windows keeps this linear in the bounded
/// prefix and is sufficient to skip long silent intros.
fn language_detection_preview(audio: &[f32]) -> &[f32] {
    const PREVIEW_SAMPLES: usize = 30 * 16_000;
    const SCAN_SAMPLES: usize = 5 * 60 * 16_000;

    if audio.len() <= PREVIEW_SAMPLES {
        return audio;
    }

    let scan_end = audio.len().min(SCAN_SAMPLES);
    let mut best_start = 0usize;
    let mut best_mean_square = f64::NEG_INFINITY;
    for start in (0..scan_end).step_by(PREVIEW_SAMPLES) {
        let end = (start + PREVIEW_SAMPLES).min(scan_end);
        let window = &audio[start..end];
        let mean_square = window
            .iter()
            .map(|&sample| f64::from(sample) * f64::from(sample))
            .sum::<f64>()
            / window.len().max(1) as f64;
        if mean_square > best_mean_square {
            best_mean_square = mean_square;
            best_start = start;
        }
    }
    let best_end = (best_start + PREVIEW_SAMPLES).min(audio.len());
    &audio[best_start..best_end]
}

/// Choose a whisper CPU thread count. `num_cpus` counts all cores; on Apple
/// Silicon that includes the slower efficiency cores, and scheduling whisper's
/// CPU work onto them hurts latency. Target the performance-core count
/// (`hw.perflevel0.logicalcpu`) on macOS, falling back to `num_cpus / 2`
/// elsewhere or if the sysctl is unavailable. Computed once and cached.
pub(super) fn whisper_threads() -> i32 {
    use std::sync::OnceLock;
    static THREADS: OnceLock<i32> = OnceLock::new();
    *THREADS.get_or_init(|| {
        #[cfg(target_os = "macos")]
        if let Some(n) = macos_perf_cores() {
            return n;
        }
        (num_cpus::get() / 2).max(1) as i32
    })
}

/// Number of performance (P) cores on Apple Silicon via sysctl. Returns `None`
/// on Intel Macs (key absent) or if the query fails.
#[cfg(target_os = "macos")]
fn macos_perf_cores() -> Option<i32> {
    let out = std::process::Command::new("sysctl")
        .args(["-n", "hw.perflevel0.logicalcpu"])
        .output()
        .ok()?;
    String::from_utf8(out.stdout)
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|&n| n > 0)
}

#[cfg(test)]
#[path = "entry_tests.rs"]
mod tests;

#[cfg(test)]
mod vad_span_tests {
    use super::pad_and_merge_spans;

    #[test]
    fn pads_clamps_and_merges_touching_spans() {
        let spans = [(100, 200), (250, 400), (5_000, 5_100)];
        assert_eq!(
            pad_and_merge_spans(&spans, 5_150, 100),
            vec![(0, 500), (4_900, 5_150)]
        );
    }

    /// Probability 0.9 for `frames` frames, with the given frames quieter.
    fn probabilities(frames: usize, quiet: &[(usize, f32)]) -> Vec<f32> {
        let mut all = vec![0.9; frames];
        for &(frame, probability) in quiet {
            all[frame] = probability;
        }
        all
    }

    #[test]
    fn a_long_span_is_cut_at_the_quietest_frame_within_reach() {
        use super::{split_long_spans, VAD_FRAME_SAMPLES as F};
        // Frame 20 is quieter still but too early, frame 90 too late.
        let probs = probabilities(150, &[(20, 0.0), (70, 0.2), (85, 0.4), (90, 0.1)]);
        let cut = 70 * F + F / 2;
        assert_eq!(
            split_long_spans(&[(0, 150 * F)], 80 * F, &probs),
            vec![(0, cut), (cut, 150 * F)]
        );
    }

    #[test]
    fn every_piece_of_a_very_long_span_fits_and_the_tail_is_not_tiny() {
        use super::{split_long_spans, VAD_FRAME_SAMPLES as F};
        let max = 80 * F;
        for frames in [81, 160, 161, 1_000] {
            // Speech throughout: the latest allowed frame wins.
            let probs = probabilities(frames, &[]);
            let pieces = split_long_spans(&[(0, frames * F)], max, &probs);
            assert_eq!(pieces.first().unwrap().0, 0);
            assert_eq!(pieces.last().unwrap().1, frames * F);
            for pair in pieces.windows(2) {
                assert_eq!(pair[0].1, pair[1].0);
            }
            for &(start, end) in &pieces {
                assert!(end - start <= max, "{frames}: {pieces:?}");
                assert!(end - start >= max / 8, "{frames}: {pieces:?}");
            }
        }
    }

    #[test]
    fn short_spans_stay_whole_and_missing_probabilities_still_cut() {
        use super::split_long_spans;
        assert_eq!(
            split_long_spans(&[(0, 100), (300, 400)], 100, &[]),
            vec![(0, 100), (300, 400)]
        );
        assert_eq!(
            split_long_spans(&[(0, 250)], 100, &[]),
            vec![(0, 100), (100, 200), (200, 250)]
        );
    }

    #[test]
    fn a_zero_tail_means_the_vad_scan_stopped_early() {
        use super::vad_scan_completed;
        assert!(!vad_scan_completed(&[0.9, 0.2, 0.0, 0.0]));
        assert!(!vad_scan_completed(&[0.0]));
        assert!(!vad_scan_completed(&[]));
        assert!(vad_scan_completed(&[0.9, 0.0, 0.001]));
    }

    /// Guards the assumption behind `vad_scan_completed` against the real
    /// model. Needs the downloaded Silero VAD model.
    #[test]
    #[ignore = "needs the downloaded Silero VAD model"]
    fn digital_silence_scans_to_completion_with_the_real_model() {
        let path = crate::transcription::model::vad_model_path();
        let path = path.to_str().unwrap();
        for samples in [1, 512, 16_000 * 30, 16_000 * 600 + 7] {
            let spans = super::vad_speech_spans(path, &vec![0.0; samples])
                .expect("silence is not a VAD failure");
            assert!(spans.is_empty());
        }
    }

    #[test]
    fn no_speech_gives_no_spans() {
        assert!(pad_and_merge_spans(&[], 1_000, 100).is_empty());
    }
}
