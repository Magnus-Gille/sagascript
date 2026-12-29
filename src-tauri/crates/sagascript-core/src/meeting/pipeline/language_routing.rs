//! Automatic language-to-model routing for `Language::Auto` file and
//! recording runs (SAGA-610).
//!
//! When a caller requests `Language::Auto` AND `FileModelPreference::Auto`,
//! this module runs local-only Whisper language identification (via
//! [`DetectorLoader`] with [`EncoderPolicy::NoDownload`]) on a short excerpt
//! of the decoded audio and resolves the best ready local model for the
//! detected language through [`Settings::effective_file_model_for_gated`] /
//! [`Settings::effective_whisper_file_model_for_gated`].
//!
//! Explicit languages and explicit model preferences bypass detection
//! completely. Silent audio, missing neutral models, detector failures, low
//! confidence, and unsupported languages fall back cleanly to Whisper
//! `Language::Auto` without error or network requests (ADR 0002).

use crate::error::DictationError;
use crate::models::{FileModel, Language, WhisperModel};
use crate::settings::{FileModelPreference, Settings, SettingsError};
use crate::transcription::diagnostics::LanguageDetection;
use crate::transcription::{model as whisper_model, pianissimo_backend, pianissimo_model};

use super::language_detection::{
    accurate_language_detection_model, neutral_language_detection_model, DetectorLoader,
    EncoderPolicy, InstalledDetectors,
};
use super::narrate::{errln, Narrator};

/// Minimum RMS energy for an audio excerpt to be sent to local language ID.
/// Matches `LANGUAGE_WINDOW_MIN_RMS` / `MIN_SPEECH_RMS`.
pub const AUTO_ROUTE_MIN_RMS: f64 = 0.0015;

/// Minimum classifier probability to trust a detected language for model
/// routing. Below this threshold we fall back cleanly to `Language::Auto`.
pub const AUTO_ROUTE_MIN_PROBABILITY: f32 = 0.50;

/// Confidence threshold above which the cheap neutral detector's result is
/// trusted without escalating to a larger multilingual Whisper model.
pub const AUTO_ROUTE_STRONG_PROBABILITY: f32 = 0.90;

/// Length of one preview window inspected for signal energy (30 seconds).
const SIGNAL_WINDOW_SAMPLES: usize = 30 * 16_000;

/// Maximum prefix scanned for a non-silent window (first 5 minutes), matching
/// `WhisperBackend::detect_language`.
const SIGNAL_SCAN_SAMPLES: usize = 5 * 60 * 16_000;

/// Map a Whisper ISO language code to a supported concrete [`Language`].
///
/// Returns `None` for `"auto"` and any language not in Sagascript's catalog.
/// Norwegian Bokmål (`"nb"`) and Nynorsk (`"nn"`) map to
/// [`Language::Norwegian`] so NB-Whisper models handle them; Pianissimo
/// Norwegian stays opt-in (`is_recommended() == false`).
pub fn detected_language_from_code(code: &str) -> Option<Language> {
    match code.trim().to_ascii_lowercase().as_str() {
        "en" => Some(Language::English),
        "sv" => Some(Language::Swedish),
        "no" | "nb" | "nn" => Some(Language::Norwegian),
        "fi" => Some(Language::Finnish),
        "da" => Some(Language::Danish),
        _ => None,
    }
}

/// Whether `audio` contains enough energy within its bounded preview scan
/// (first 5 minutes, 30 s windows) to be worth running language detection.
pub fn has_detection_signal(audio: &[f32]) -> bool {
    if audio.is_empty() {
        return false;
    }
    let scan_end = audio.len().min(SIGNAL_SCAN_SAMPLES);
    for start in (0..scan_end).step_by(SIGNAL_WINDOW_SAMPLES) {
        let end = (start + SIGNAL_WINDOW_SAMPLES).min(scan_end);
        let window = &audio[start..end];
        let mean_square = window
            .iter()
            .map(|&sample| f64::from(sample) * f64::from(sample))
            .sum::<f64>()
            / window.len().max(1) as f64;
        if mean_square.sqrt() >= AUTO_ROUTE_MIN_RMS {
            return true;
        }
    }
    false
}

/// Display name for a [`FileModel`].
pub fn file_model_display_name(model: FileModel) -> &'static str {
    match model {
        FileModel::Whisper(whisper) => whisper.display_name(),
        FileModel::Pianissimo(pianissimo) => pianissimo.display_name(),
    }
}

/// Result of attempting automatic language-to-model routing.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoRouteDecision {
    /// Language originally requested for the run.
    pub configured_language: Language,
    /// Language to use when transcribing (concrete when routed, else `Auto`).
    pub effective_language: Language,
    /// Raw Whisper detection result when detection ran and returned a value.
    pub detected_language: Option<LanguageDetection>,
    /// File transcription model selected for the run.
    pub model: FileModel,
    /// Neutral multilingual Whisper model used for detection, if any.
    pub detector_model: Option<WhisperModel>,
    /// `true` when detection ran and routed to a concrete supported language.
    pub routed: bool,
}

impl AutoRouteDecision {
    /// Privacy-safe human summary for stderr (no transcript text, no paths).
    pub fn summary_line(&self) -> Option<String> {
        if self.configured_language != Language::Auto {
            return None;
        }
        let model_name = file_model_display_name(self.model);
        let model_id = self.model.id();
        if self.routed {
            if let Some(detection) = &self.detected_language {
                return Some(format!(
                    "Auto-detected language: {} ({}, p={:.3}) -> routing to {} ({})",
                    self.effective_language.display_name(),
                    detection.language,
                    detection.probability,
                    model_name,
                    model_id
                ));
            }
            return Some(format!(
                "Auto-detected language: {} -> routing to {} ({})",
                self.effective_language.display_name(),
                model_name,
                model_id
            ));
        }
        if let Some(detection) = &self.detected_language {
            return Some(format!(
                "Auto-detected language: {} (p={:.3}, not routed) -> using {} ({})",
                detection.language, detection.probability, model_name, model_id
            ));
        }
        Some(format!(
            "Auto language detection unavailable or silent -> using {} ({})",
            model_name, model_id
        ))
    }
}

/// Pure routing helper: given an optional language detection result, choose
/// the effective language and local model without loading any detector.
pub fn resolve_auto_routed_model(
    settings: &Settings,
    configured_language: Language,
    detected: Option<&LanguageDetection>,
    detector_model: Option<WhisperModel>,
    allow_pianissimo: bool,
    pianissimo_supported: bool,
    is_ready: &dyn Fn(FileModel) -> bool,
) -> Result<AutoRouteDecision, SettingsError> {
    let resolve_for = |language: Language| -> Result<FileModel, SettingsError> {
        if allow_pianissimo {
            settings.effective_file_model_for_gated(language, pianissimo_supported, is_ready)
        } else {
            settings.effective_whisper_file_model_for_gated(language, is_ready)
        }
    };

    if configured_language != Language::Auto
        || settings.file_transcription_model != FileModelPreference::Auto
    {
        return Ok(AutoRouteDecision {
            configured_language,
            effective_language: configured_language,
            detected_language: None,
            model: resolve_for(configured_language)?,
            detector_model: None,
            routed: false,
        });
    }

    if let Some(detection) = detected {
        if detection.probability >= AUTO_ROUTE_MIN_PROBABILITY {
            if let Some(target_language) = detected_language_from_code(&detection.language) {
                let candidate = resolve_for(target_language)?;
                let model = if is_ready(candidate) {
                    candidate
                } else if let Some(fallback) = detector_model
                    .map(FileModel::Whisper)
                    .filter(|&model| is_ready(model) && model.is_compatible_with(target_language))
                {
                    fallback
                } else {
                    candidate
                };
                return Ok(AutoRouteDecision {
                    configured_language,
                    effective_language: target_language,
                    detected_language: Some(detection.clone()),
                    model,
                    detector_model,
                    routed: true,
                });
            }
        }
    }

    let candidate = resolve_for(Language::Auto)?;
    let model = if is_ready(candidate) {
        candidate
    } else if let Some(fallback) = detector_model
        .map(FileModel::Whisper)
        .filter(|&model| is_ready(model) && model.is_compatible_with(Language::Auto))
    {
        fallback
    } else {
        candidate
    };
    Ok(AutoRouteDecision {
        configured_language,
        effective_language: Language::Auto,
        detected_language: detected.cloned(),
        model,
        detector_model,
        routed: false,
    })
}

/// Shared opt-in predicate across desktop, `transcribe`, and `recordings transcribe` (SAGA-610).
///
/// Auto language-to-model routing runs ONLY when the caller explicitly requested
/// `Language::Auto` (`explicit_auto == true`), global `file_transcription_model`
/// is `Auto`, and the active profile does not pin an explicit model.
pub fn should_auto_route_file(
    settings: &Settings,
    profile_id: Option<&str>,
    explicit_auto: bool,
) -> bool {
    if !explicit_auto || settings.file_transcription_model != FileModelPreference::Auto {
        return false;
    }
    let resolved_id = profile_id
        .and_then(|id| settings.dictation_profile(id).ok())
        .map(|profile| profile.id)
        .unwrap_or_else(|| settings.default_profile().id);
    settings
        .profile_models
        .get(&resolved_id)
        .is_none_or(|pref| *pref == FileModelPreference::Auto)
}

fn file_model_ready(choice: FileModel) -> bool {
    match choice {
        FileModel::Whisper(whisper) => whisper_model::is_model_downloaded(whisper),
        FileModel::Pianissimo(model) => pianissimo_model::is_downloaded(model),
    }
}

/// Returns whether this machine has at least one neutral language-detection
/// model ready on disk.
pub fn has_ready_language_detector() -> bool {
    neutral_language_detection_model(|model| file_model_ready(FileModel::Whisper(model))).is_some()
}

/// Detect the spoken language of `audio` locally and route to the best ready
/// model using the machine's installed models and Pianissimo platform gate.
pub fn detect_and_route_file_model(
    out: &dyn Narrator,
    settings: &Settings,
    configured_language: Language,
    audio: &[f32],
    allow_pianissimo: bool,
) -> Result<AutoRouteDecision, DictationError> {
    detect_and_route_file_model_cancellable(
        out,
        settings,
        configured_language,
        audio,
        allow_pianissimo,
        &|| Ok(()),
    )
}

/// Cancellable variant of [`detect_and_route_file_model`]: calls `check_cancel`
/// before loading each local detector so Ctrl-C / desktop Cancel stops early.
pub fn detect_and_route_file_model_cancellable(
    out: &dyn Narrator,
    settings: &Settings,
    configured_language: Language,
    audio: &[f32],
    allow_pianissimo: bool,
    check_cancel: &dyn Fn() -> Result<(), DictationError>,
) -> Result<AutoRouteDecision, DictationError> {
    check_cancel()?;
    detect_and_route_file_model_with_cancel(
        out,
        &InstalledDetectors,
        settings,
        configured_language,
        audio,
        allow_pianissimo,
        pianissimo_backend::runtime_supported_on_this_os(),
        &file_model_ready,
        check_cancel,
    )
}

/// Injectable variant of [`detect_and_route_file_model`] for offline tests.
///
/// Zero network requests are ever made: every detector load requests
/// [`EncoderPolicy::NoDownload`].
#[expect(
    clippy::too_many_arguments,
    reason = "injectable offline test seam mirroring detect_and_route_file_model"
)]
pub fn detect_and_route_file_model_with(
    out: &dyn Narrator,
    detectors: &dyn DetectorLoader,
    settings: &Settings,
    configured_language: Language,
    audio: &[f32],
    allow_pianissimo: bool,
    pianissimo_supported: bool,
    is_ready: &dyn Fn(FileModel) -> bool,
) -> Result<AutoRouteDecision, DictationError> {
    detect_and_route_file_model_with_cancel(
        out,
        detectors,
        settings,
        configured_language,
        audio,
        allow_pianissimo,
        pianissimo_supported,
        is_ready,
        &|| Ok(()),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal cancellable seam shared by production and offline tests"
)]
fn detect_and_route_file_model_with_cancel(
    out: &dyn Narrator,
    detectors: &dyn DetectorLoader,
    settings: &Settings,
    configured_language: Language,
    audio: &[f32],
    allow_pianissimo: bool,
    pianissimo_supported: bool,
    is_ready: &dyn Fn(FileModel) -> bool,
    check_cancel: &dyn Fn() -> Result<(), DictationError>,
) -> Result<AutoRouteDecision, DictationError> {
    // Bypass detection completely for explicit languages or explicit models.
    if configured_language != Language::Auto
        || settings.file_transcription_model != FileModelPreference::Auto
    {
        return resolve_auto_routed_model(
            settings,
            configured_language,
            None,
            None,
            allow_pianissimo,
            pianissimo_supported,
            is_ready,
        )
        .map_err(DictationError::from);
    }

    if !has_detection_signal(audio) {
        let decision = resolve_auto_routed_model(
            settings,
            configured_language,
            None,
            None,
            allow_pianissimo,
            pianissimo_supported,
            is_ready,
        )?;
        if let Some(line) = decision.summary_line() {
            errln!(out, "{line}");
        }
        return Ok(decision);
    }

    let is_whisper_ready = |model: WhisperModel| is_ready(FileModel::Whisper(model));
    let Some(detector_model) = neutral_language_detection_model(is_whisper_ready) else {
        let decision = resolve_auto_routed_model(
            settings,
            configured_language,
            None,
            None,
            allow_pianissimo,
            pianissimo_supported,
            is_ready,
        )?;
        if let Some(line) = decision.summary_line() {
            errln!(out, "{line}");
        }
        return Ok(decision);
    };

    let detected = run_local_detection(
        out,
        detectors,
        is_whisper_ready,
        audio,
        detector_model,
        check_cancel,
    )?;
    let decision = resolve_auto_routed_model(
        settings,
        configured_language,
        detected.as_ref(),
        Some(detector_model),
        allow_pianissimo,
        pianissimo_supported,
        is_ready,
    )?;
    if let Some(line) = decision.summary_line() {
        errln!(out, "{line}");
    }
    tracing::info!(
        configured_language = decision.configured_language.id(),
        effective_language = decision.effective_language.id(),
        detected_language = decision
            .detected_language
            .as_ref()
            .map(|d| d.language.as_str()),
        detected_probability = decision.detected_language.as_ref().map(|d| d.probability),
        model = decision.model.id(),
        routed = decision.routed,
        "Auto language-to-model routing completed"
    );
    Ok(decision)
}

fn run_local_detection(
    out: &dyn Narrator,
    detectors: &dyn DetectorLoader,
    is_whisper_ready: impl Fn(WhisperModel) -> bool,
    audio: &[f32],
    detector_model: WhisperModel,
    check_cancel: &dyn Fn() -> Result<(), DictationError>,
) -> Result<Option<LanguageDetection>, DictationError> {
    check_cancel()?;
    errln!(
        out,
        "Detecting language locally with {}...",
        detector_model.display_name()
    );
    let detector = match detectors.load(detector_model, EncoderPolicy::NoDownload) {
        Ok(detector) => detector,
        Err(error) => {
            errln!(
                out,
                "Warning: local language detection was unavailable: {error}"
            );
            return Ok(None);
        }
    };
    check_cancel()?;
    let initial = match detector.detect_language(audio) {
        Ok(Some(detection)) => detection,
        Ok(None) => return Ok(None),
        Err(error) => {
            errln!(
                out,
                "Warning: local language detection was unavailable: {error}"
            );
            return Ok(None);
        }
    };
    if initial.probability >= AUTO_ROUTE_STRONG_PROBABILITY {
        return Ok(Some(initial));
    }

    // Release the cheap detector before loading the larger fallback to keep
    // peak memory bounded.
    drop(detector);
    check_cancel()?;

    let Some(accurate_model) = accurate_language_detection_model(is_whisper_ready, detector_model)
    else {
        return Ok(Some(initial));
    };
    errln!(
        out,
        "Language detection was uncertain ({} p={:.3}); verifying with {}...",
        initial.language,
        initial.probability,
        accurate_model.display_name()
    );
    let accurate_detector = match detectors.load(accurate_model, EncoderPolicy::NoDownload) {
        Ok(detector) => detector,
        Err(error) => {
            errln!(
                out,
                "Warning: accurate language verification was unavailable: {error}"
            );
            return Ok(Some(initial));
        }
    };
    check_cancel()?;
    match accurate_detector.detect_language(audio) {
        Ok(Some(verified)) => Ok(Some(verified)),
        Ok(None) => Ok(Some(initial)),
        Err(error) => {
            errln!(
                out,
                "Warning: accurate language verification was unavailable: {error}"
            );
            Ok(Some(initial))
        }
    }
}

#[cfg(test)]
#[path = "language_routing_tests.rs"]
mod tests;
