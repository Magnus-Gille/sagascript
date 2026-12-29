use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use crate::error::DictationError;
use crate::models::{FileModel, Language, PianissimoModel, WhisperModel};
use crate::settings::{FileModelPreference, Settings};
use crate::transcription::diagnostics::LanguageDetection;

use super::super::language_detection::{DetectorLoader, EncoderPolicy, LanguageProbe};
use super::super::narrate::Narrator;
use super::{
    detect_and_route_file_model_cancellable, detect_and_route_file_model_with,
    detected_language_from_code, has_detection_signal, resolve_auto_routed_model,
    should_auto_route_file,
};

#[derive(Default)]
struct CaptureNarrator(Arc<Mutex<Vec<String>>>);

impl CaptureNarrator {
    fn text(&self) -> String {
        self.0.lock().unwrap().join("\n")
    }
}

impl Narrator for CaptureNarrator {
    fn err_line(&self, args: fmt::Arguments<'_>) {
        self.0.lock().unwrap().push(args.to_string());
    }

    fn handle(&self) -> Arc<dyn Narrator> {
        Arc::new(CaptureNarrator(Arc::clone(&self.0)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Load(WhisperModel, EncoderPolicy),
    Detect(WhisperModel),
    Drop(WhisperModel),
}

struct FakeProbe {
    model: WhisperModel,
    answer: Result<Option<LanguageDetection>, DictationError>,
    log: Rc<RefCell<Vec<Event>>>,
}

impl LanguageProbe for FakeProbe {
    fn detect_language(&self, _audio: &[f32]) -> Result<Option<LanguageDetection>, DictationError> {
        self.log.borrow_mut().push(Event::Detect(self.model));
        self.answer.clone()
    }
}

impl Drop for FakeProbe {
    fn drop(&mut self) {
        self.log.borrow_mut().push(Event::Drop(self.model));
    }
}

struct FakeLoader {
    answers: Vec<(
        WhisperModel,
        Result<Option<LanguageDetection>, DictationError>,
    )>,
    load_error: Option<WhisperModel>,
    log: Rc<RefCell<Vec<Event>>>,
}

impl FakeLoader {
    fn new() -> Self {
        Self {
            answers: Vec::new(),
            load_error: None,
            log: Rc::default(),
        }
    }

    fn answering(mut self, model: WhisperModel, language: &str, probability: f32) -> Self {
        self.answers.push((
            model,
            Ok(Some(LanguageDetection {
                language: language.to_string(),
                probability,
            })),
        ));
        self
    }

    fn failing_load(mut self, model: WhisperModel) -> Self {
        self.load_error = Some(model);
        self
    }

    fn failing_detect(mut self, model: WhisperModel) -> Self {
        self.answers.push((
            model,
            Err(DictationError::TranscriptionFailed(
                "synthetic failure".into(),
            )),
        ));
        self
    }

    fn events(&self) -> Vec<Event> {
        self.log.borrow().clone()
    }
}

impl DetectorLoader for FakeLoader {
    fn load(
        &self,
        model: WhisperModel,
        encoder: EncoderPolicy,
    ) -> Result<Box<dyn LanguageProbe>, DictationError> {
        self.log.borrow_mut().push(Event::Load(model, encoder));
        if self.load_error == Some(model) {
            return Err(DictationError::TranscriptionFailed("load failed".into()));
        }
        let answer = self
            .answers
            .iter()
            .find(|(candidate, _)| *candidate == model)
            .map(|(_, answer)| answer.clone())
            .unwrap_or(Ok(None));
        Ok(Box::new(FakeProbe {
            model,
            answer,
            log: Rc::clone(&self.log),
        }))
    }
}

fn speech_audio() -> Vec<f32> {
    vec![0.1; 16_000]
}

fn ready_set(models: &[FileModel]) -> impl Fn(FileModel) -> bool + '_ {
    move |candidate| models.contains(&candidate)
}

#[test]
fn swedish_detection_routes_to_pianissimo_when_supported_and_installed() {
    let loader = FakeLoader::new().answering(WhisperModel::Base, "sv", 0.98);
    let out = CaptureNarrator::default();
    let installed = [
        FileModel::Whisper(WhisperModel::Base),
        FileModel::Pianissimo(PianissimoModel::Swedish),
        FileModel::Whisper(WhisperModel::KbWhisperMedium),
    ];

    let decision = detect_and_route_file_model_with(
        &out,
        &loader,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();

    assert!(decision.routed);
    assert_eq!(decision.effective_language, Language::Swedish);
    assert_eq!(
        decision.model,
        FileModel::Pianissimo(PianissimoModel::Swedish)
    );
    assert_eq!(decision.detector_model, Some(WhisperModel::Base));
    assert_eq!(
        decision.detected_language,
        Some(LanguageDetection {
            language: "sv".into(),
            probability: 0.98,
        })
    );
    assert_eq!(
        loader.events(),
        [
            Event::Load(WhisperModel::Base, EncoderPolicy::NoDownload),
            Event::Detect(WhisperModel::Base),
            Event::Drop(WhisperModel::Base),
        ]
    );
    assert!(out.text().contains("Swedish (sv, p=0.980)"));
    assert!(out.text().contains("Pianissimo Swedish (pianissimo-sv)"));
}

#[test]
fn swedish_detection_routes_to_swedish_whisper_when_pianissimo_unsupported_or_missing() {
    let out = CaptureNarrator::default();
    let installed_no_pianissimo = [
        FileModel::Whisper(WhisperModel::Base),
        FileModel::Whisper(WhisperModel::KbWhisperMedium),
    ];
    let loader = FakeLoader::new().answering(WhisperModel::Base, "sv", 0.95);

    let decision = detect_and_route_file_model_with(
        &out,
        &loader,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed_no_pianissimo),
    )
    .unwrap();

    assert!(decision.routed);
    assert_eq!(decision.effective_language, Language::Swedish);
    assert_eq!(
        decision.model,
        FileModel::Whisper(WhisperModel::KbWhisperMedium)
    );

    // When allow_pianissimo is false (e.g. --beam / --vad / --diarize),
    // Pianissimo must never be selected even when installed and supported.
    let installed_with_pianissimo = [
        FileModel::Whisper(WhisperModel::Base),
        FileModel::Pianissimo(PianissimoModel::Swedish),
        FileModel::Whisper(WhisperModel::KbWhisperMedium),
    ];
    let loader_whisper_only = FakeLoader::new().answering(WhisperModel::Base, "sv", 0.95);
    let whisper_decision = detect_and_route_file_model_with(
        &out,
        &loader_whisper_only,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        false,
        true,
        &ready_set(&installed_with_pianissimo),
    )
    .unwrap();
    assert_eq!(
        whisper_decision.model,
        FileModel::Whisper(WhisperModel::KbWhisperMedium)
    );
}

#[test]
fn swedish_detection_falls_back_to_ready_detector_when_no_swedish_model_installed() {
    let out = CaptureNarrator::default();
    let loader = FakeLoader::new().answering(WhisperModel::Base, "sv", 0.96);
    let installed = [FileModel::Whisper(WhisperModel::Base)];

    let decision = detect_and_route_file_model_with(
        &out,
        &loader,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();

    assert!(decision.routed);
    assert_eq!(decision.effective_language, Language::Swedish);
    assert_eq!(decision.model, FileModel::Whisper(WhisperModel::Base));
}

#[test]
fn english_detection_routes_to_english_whisper_model() {
    let out = CaptureNarrator::default();
    let loader = FakeLoader::new().answering(WhisperModel::Base, "en", 0.99);
    let installed = [
        FileModel::Whisper(WhisperModel::Base),
        FileModel::Whisper(WhisperModel::BaseEn),
        FileModel::Pianissimo(PianissimoModel::Swedish),
    ];

    let decision = detect_and_route_file_model_with(
        &out,
        &loader,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();

    assert!(decision.routed);
    assert_eq!(decision.effective_language, Language::English);
    assert_eq!(decision.model, FileModel::Whisper(WhisperModel::BaseEn));
    assert!(out.text().contains("English (en, p=0.990)"));
    assert!(out.text().contains("Whisper Base (EN) (base.en)"));
}

#[test]
fn norwegian_danish_and_finnish_route_according_to_catalog_rules() {
    let installed = [
        FileModel::Whisper(WhisperModel::Base),
        FileModel::Whisper(WhisperModel::NbWhisperBase),
        FileModel::Pianissimo(PianissimoModel::Norwegian),
        FileModel::Pianissimo(PianissimoModel::Danish),
        FileModel::Whisper(WhisperModel::Medium),
    ];
    let ready = ready_set(&installed);

    for code in ["no", "nb", "nn"] {
        let det = LanguageDetection {
            language: code.into(),
            probability: 0.92,
        };
        let decision = resolve_auto_routed_model(
            &Settings::default(),
            Language::Auto,
            Some(&det),
            Some(WhisperModel::Base),
            true,
            true,
            &ready,
        )
        .unwrap();
        assert_eq!(decision.effective_language, Language::Norwegian);
        // Norwegian Pianissimo stays opt-in.
        assert_eq!(
            decision.model,
            FileModel::Whisper(WhisperModel::NbWhisperBase)
        );
    }

    let da = LanguageDetection {
        language: "da".into(),
        probability: 0.94,
    };
    let da_decision = resolve_auto_routed_model(
        &Settings::default(),
        Language::Auto,
        Some(&da),
        Some(WhisperModel::Base),
        true,
        true,
        &ready,
    )
    .unwrap();
    assert_eq!(da_decision.effective_language, Language::Danish);
    assert_eq!(
        da_decision.model,
        FileModel::Pianissimo(PianissimoModel::Danish)
    );

    let fi = LanguageDetection {
        language: "fi".into(),
        probability: 0.94,
    };
    let fi_decision = resolve_auto_routed_model(
        &Settings::default(),
        Language::Auto,
        Some(&fi),
        Some(WhisperModel::Base),
        true,
        true,
        &ready,
    )
    .unwrap();
    assert_eq!(fi_decision.effective_language, Language::Finnish);
    assert_eq!(fi_decision.model, FileModel::Whisper(WhisperModel::Base));
}

#[test]
fn explicit_language_or_model_bypasses_auto_detection_completely() {
    let loader = FakeLoader::new().answering(WhisperModel::Base, "en", 0.99);
    let out = CaptureNarrator::default();
    let installed = [
        FileModel::Whisper(WhisperModel::Base),
        FileModel::Whisper(WhisperModel::Small),
        FileModel::Pianissimo(PianissimoModel::Swedish),
    ];

    let explicit_lang = detect_and_route_file_model_with(
        &out,
        &loader,
        &Settings::default(),
        Language::Swedish,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();
    assert!(!explicit_lang.routed);
    assert_eq!(explicit_lang.effective_language, Language::Swedish);
    assert_eq!(
        explicit_lang.model,
        FileModel::Pianissimo(PianissimoModel::Swedish)
    );
    assert!(loader.events().is_empty());

    let explicit_model_settings = Settings {
        file_transcription_model: FileModelPreference::Whisper(WhisperModel::Small),
        ..Settings::default()
    };
    let explicit_model = detect_and_route_file_model_with(
        &out,
        &loader,
        &explicit_model_settings,
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();
    assert!(!explicit_model.routed);
    assert_eq!(explicit_model.effective_language, Language::Auto);
    assert_eq!(
        explicit_model.model,
        FileModel::Whisper(WhisperModel::Small)
    );
    assert!(loader.events().is_empty());
}

#[test]
fn silent_undetectable_or_missing_detector_falls_back_cleanly_to_whisper_auto() {
    let out = CaptureNarrator::default();
    let installed = [FileModel::Whisper(WhisperModel::Base)];

    // Empty audio skips detector.
    let loader_empty = FakeLoader::new();
    let empty_decision = detect_and_route_file_model_with(
        &out,
        &loader_empty,
        &Settings::default(),
        Language::Auto,
        &[],
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();
    assert!(!empty_decision.routed);
    assert_eq!(empty_decision.effective_language, Language::Auto);
    assert_eq!(empty_decision.model, FileModel::Whisper(WhisperModel::Base));
    assert!(loader_empty.events().is_empty());

    // Silent audio skips detector.
    let loader_silent = FakeLoader::new();
    let silence = vec![0.0; 16_000];
    let silent_decision = detect_and_route_file_model_with(
        &out,
        &loader_silent,
        &Settings::default(),
        Language::Auto,
        &silence,
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();
    assert!(!silent_decision.routed);
    assert_eq!(silent_decision.effective_language, Language::Auto);
    assert!(loader_silent.events().is_empty());

    // No multilingual model installed skips detector cleanly.
    let loader_none = FakeLoader::new();
    let no_model_decision = detect_and_route_file_model_with(
        &out,
        &loader_none,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &|_| false,
    )
    .unwrap();
    assert!(!no_model_decision.routed);
    assert_eq!(no_model_decision.effective_language, Language::Auto);
    assert_eq!(
        no_model_decision.model,
        FileModel::Whisper(WhisperModel::Base)
    );
    assert!(loader_none.events().is_empty());

    // Detector load failure falls back cleanly.
    let loader_fail = FakeLoader::new().failing_load(WhisperModel::Base);
    let fail_decision = detect_and_route_file_model_with(
        &out,
        &loader_fail,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();
    assert!(!fail_decision.routed);
    assert_eq!(fail_decision.effective_language, Language::Auto);
    assert_eq!(fail_decision.model, FileModel::Whisper(WhisperModel::Base));

    // Detector inference failure falls back cleanly.
    let loader_detect_fail = FakeLoader::new().failing_detect(WhisperModel::Base);
    let detect_fail_decision = detect_and_route_file_model_with(
        &out,
        &loader_detect_fail,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();
    assert!(!detect_fail_decision.routed);
    assert_eq!(detect_fail_decision.effective_language, Language::Auto);

    // Unsupported language keeps raw detection and falls back to Auto.
    let loader_fr = FakeLoader::new().answering(WhisperModel::Base, "fr", 0.99);
    let fr_decision = detect_and_route_file_model_with(
        &out,
        &loader_fr,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();
    assert!(!fr_decision.routed);
    assert_eq!(fr_decision.effective_language, Language::Auto);
    assert_eq!(
        fr_decision
            .detected_language
            .as_ref()
            .map(|d| d.language.as_str()),
        Some("fr")
    );

    // Low-confidence detection falls back cleanly to Auto.
    let loader_low = FakeLoader::new().answering(WhisperModel::Base, "sv", 0.30);
    let low_decision = detect_and_route_file_model_with(
        &out,
        &loader_low,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();
    assert!(!low_decision.routed);
    assert_eq!(low_decision.effective_language, Language::Auto);
}

#[test]
fn uncertain_detection_drops_cheap_detector_before_loading_accurate_model() {
    let out = CaptureNarrator::default();
    let loader = FakeLoader::new()
        .answering(WhisperModel::Base, "sv", 0.65)
        .answering(WhisperModel::LargeV3TurboQ8, "en", 0.96);
    let installed = [
        FileModel::Whisper(WhisperModel::Base),
        FileModel::Whisper(WhisperModel::LargeV3TurboQ8),
        FileModel::Whisper(WhisperModel::BaseEn),
        FileModel::Pianissimo(PianissimoModel::Swedish),
    ];

    let decision = detect_and_route_file_model_with(
        &out,
        &loader,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        true,
        &ready_set(&installed),
    )
    .unwrap();

    assert!(decision.routed);
    assert_eq!(decision.effective_language, Language::English);
    assert_eq!(decision.model, FileModel::Whisper(WhisperModel::BaseEn));
    assert_eq!(
        loader.events(),
        [
            Event::Load(WhisperModel::Base, EncoderPolicy::NoDownload),
            Event::Detect(WhisperModel::Base),
            Event::Drop(WhisperModel::Base),
            Event::Load(WhisperModel::LargeV3TurboQ8, EncoderPolicy::NoDownload),
            Event::Detect(WhisperModel::LargeV3TurboQ8),
            Event::Drop(WhisperModel::LargeV3TurboQ8),
        ]
    );
}

#[test]
fn signal_check_finds_speech_after_silent_intro_and_code_mapper_ignores_auto() {
    let mut audio = vec![0.0; 30 * 16_000];
    audio.extend(vec![0.05; 16_000]);
    assert!(has_detection_signal(&audio));
    assert!(!has_detection_signal(&vec![0.0001; 16_000]));

    assert_eq!(detected_language_from_code("SV"), Some(Language::Swedish));
    assert_eq!(detected_language_from_code("auto"), None);
    assert_eq!(detected_language_from_code("fr"), None);
}

#[test]
fn should_auto_route_file_requires_explicit_auto_and_unpinned_model() {
    let mut settings = Settings::default();
    let default_id = settings.default_profile().id;
    assert!(!should_auto_route_file(&settings, None, false));
    assert!(should_auto_route_file(&settings, None, true));

    // Explicit global model preference disables auto-routing.
    settings.file_transcription_model = FileModelPreference::Whisper(WhisperModel::KbWhisperMedium);
    assert!(!should_auto_route_file(&settings, None, true));

    // Reset global preference, pin a model on the default profile.
    settings.file_transcription_model = FileModelPreference::Auto;
    settings.profile_models.insert(
        default_id.clone(),
        FileModelPreference::Whisper(WhisperModel::KbWhisperLarge),
    );
    assert!(!should_auto_route_file(&settings, None, true));
    assert!(!should_auto_route_file(&settings, Some(&default_id), true));

    // Setting the profile preference back to Auto re-enables explicit auto-routing.
    settings
        .profile_models
        .insert(default_id.clone(), FileModelPreference::Auto);
    assert!(should_auto_route_file(&settings, Some(&default_id), true));
    assert!(!should_auto_route_file(&settings, Some(&default_id), false));
}

#[test]
fn cancellable_routing_aborts_before_loading_detector() {
    let out = CaptureNarrator::default();
    let err = detect_and_route_file_model_cancellable(
        &out,
        &Settings::default(),
        Language::Auto,
        &speech_audio(),
        true,
        &|| Err(DictationError::Cancelled),
    )
    .unwrap_err();
    assert!(matches!(err, DictationError::Cancelled));
}
