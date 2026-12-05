//! The reusable diarization cache (#374): what a diarized run keeps so that a later one can skip
//! decoding and speaker analysis, and what selective meeting reprocessing reads.
//!
//! A cache file is a [`DiarizationCache`] under the [`CacheIdentity`] of the run that made it
//! (source hash, language, model, prompt, decoder) and the [`AnalysisIdentity`] of the models that
//! analysed it. A lookup answers [`CacheLookup::Hit`] only for the identity it was asked for; every
//! other case is a [`CacheLookup::Miss`] with the reason. Nothing here needs the ONNX engine: the
//! cache is compiled in every build. The CLI's diarized `transcribe` and `meeting reprocess`
//! commands read and write it through this module; the app never names it, and reaches a cache
//! only through reprocessing: planning (`meeting::reprocess::orchestrate::plan_reprocessing`, in
//! core) and, to execute a plan, the CLI's `execute_reprocessing`.
//!
//! The constructors and loaders that only tests need are compiled under `cfg(test)` or the
//! `test-support` feature, like `test_support`.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use crate::diarization::{model::DiarizationModel, DiarizationAnalysis, DiarizeConfig};
use crate::error::DictationError;
use crate::fsutil::{self, PublishError, PublishErrorKind};
use crate::hash::sha256_hex;
use crate::transcription::diagnostics::{
    CoverageProfile, LanguageDetection, LanguageRegionDiagnostics,
};
use crate::transcription::TranscriptSegment;
use serde::{Deserialize, Serialize};

const CACHE_SCHEMA_VERSION: u32 = 7;
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(any(test, feature = "test-support"))]
const DEFAULT_DIARIZATION_BEAM_SIZE: u32 = 0;
#[cfg(any(test, feature = "test-support"))]
const DEFAULT_DIARIZATION_TEMPERATURE_FALLBACK: bool = true;
const VAD_MODEL_ID: &str =
    "ggml-silero-v5.1.2.bin@29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf;threshold=0.5;min_silence_ms=400;speech_pad_ms=250;samples_overlap=0.0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheIdentity {
    schema_version: u32,
    input_sha256: String,
    language: String,
    model: String,
    prompt_sha256: String,
    decoder_beam_size: u32,
    temperature_fallback: bool,
    vad_model_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalysisIdentity {
    segmentation_sha256: String,
    embedding_sha256: String,
    min_segment: f64,
    min_gap: f64,
    /// None means a legacy cache did not record the extraction policy and is
    /// therefore never safe to reuse.
    #[serde(default)]
    exclusive_speech_embeddings: Option<bool>,
    // Retain unknown provenance only to detect it: never reuse an analysis
    // whose dependencies this binary does not understand.
    #[serde(
        flatten,
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    unsupported: std::collections::BTreeMap<String, serde_json::Value>,
}

impl AnalysisIdentity {
    pub(crate) fn current_with_policy(exclusive_speech_embeddings: bool) -> Self {
        Self {
            segmentation_sha256: DiarizationModel::PyannoteSegmentation3
                .download_integrity()
                .sha256
                .to_string(),
            embedding_sha256: DiarizationModel::WeSpeakerResNet34LM
                .download_integrity()
                .sha256
                .to_string(),
            min_segment: DiarizeConfig::default().min_segment,
            min_gap: DiarizeConfig::default().min_gap,
            exclusive_speech_embeddings: Some(exclusive_speech_embeddings),
            unsupported: std::collections::BTreeMap::new(),
        }
    }

    fn is_well_formed(&self) -> bool {
        self.unsupported.is_empty()
            && is_lowercase_sha256(&self.segmentation_sha256)
            && is_lowercase_sha256(&self.embedding_sha256)
            && self.min_segment.is_finite()
            && self.min_segment >= 0.0
            && self.min_gap.is_finite()
            && self.min_gap >= 0.0
            && self.exclusive_speech_embeddings.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiarizationCache {
    identity: CacheIdentity,
    #[serde(default)]
    pub analysis_identity: Option<AnalysisIdentity>,
    pub analysis: DiarizationAnalysis,
    pub transcript: Vec<(f64, f64, String)>,
    #[serde(default)]
    pub coverage_segments: Option<Vec<TranscriptSegment>>,
    #[serde(default)]
    pub coverage_profile: CoverageProfile,
    #[serde(default)]
    pub detected_language: Option<LanguageDetection>,
    #[serde(default)]
    pub language_regions: Option<LanguageRegionDiagnostics>,
}

pub enum CacheLookup {
    Hit(Box<DiarizationCache>),
    Miss(&'static str),
}

impl CacheIdentity {
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_input(
        input: &Path,
        language: &str,
        model: &str,
        prompt: Option<&str>,
    ) -> Result<Self, DictationError> {
        let input_sha256 = sha256_file(input)?;
        Self::for_source_sha256(&input_sha256, language, model, prompt)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_source_sha256(
        source_sha256: &str,
        language: &str,
        model: &str,
        prompt: Option<&str>,
    ) -> Result<Self, DictationError> {
        if !is_lowercase_sha256(source_sha256) {
            return Err(DictationError::FileDecodeError(
                "Meeting source hash must be a lowercase SHA-256 digest".to_string(),
            ));
        }
        Self::for_source_sha256_with_options(
            source_sha256,
            language,
            model,
            prompt,
            DEFAULT_DIARIZATION_BEAM_SIZE,
            DEFAULT_DIARIZATION_TEMPERATURE_FALLBACK,
            false,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_input_with_options(
        input: &Path,
        language: &str,
        model: &str,
        prompt: Option<&str>,
        decoder_beam_size: u32,
        temperature_fallback: bool,
        vad_enabled: bool,
    ) -> Result<Self, DictationError> {
        let input_sha256 = sha256_file(input)?;
        Self::for_source_sha256_with_options(
            &input_sha256,
            language,
            model,
            prompt,
            decoder_beam_size,
            temperature_fallback,
            vad_enabled,
        )
    }

    pub fn for_source_sha256_with_options(
        source_sha256: &str,
        language: &str,
        model: &str,
        prompt: Option<&str>,
        decoder_beam_size: u32,
        temperature_fallback: bool,
        vad_enabled: bool,
    ) -> Result<Self, DictationError> {
        if !is_lowercase_sha256(source_sha256) {
            return Err(DictationError::FileDecodeError(
                "Meeting source hash must be a lowercase SHA-256 digest".to_string(),
            ));
        }
        if decoder_beam_size == 1 || decoder_beam_size > 8 {
            return Err(DictationError::SettingsError(
                "diarization beam width must be 0 (greedy) or between 2 and 8".to_string(),
            ));
        }
        Ok(Self {
            schema_version: CACHE_SCHEMA_VERSION,
            input_sha256: source_sha256.to_string(),
            language: language.to_string(),
            model: model.to_string(),
            prompt_sha256: sha256_hex(prompt.unwrap_or_default()),
            decoder_beam_size,
            temperature_fallback,
            vad_model_id: vad_enabled.then(|| VAD_MODEL_ID.to_string()),
        })
    }
}

impl DiarizationCache {
    /// Synthetic fixture constructor retained for crate tests and legacy test helpers.
    /// Its coarse spans mirror the supplied transcript tuples; production cache writes use
    /// `new_with_coverage_segments` with authentic Whisper segment bounds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        identity: CacheIdentity,
        analysis: DiarizationAnalysis,
        transcript: Vec<(f64, f64, String)>,
        coverage_profile: CoverageProfile,
        detected_language: Option<LanguageDetection>,
        language_regions: Option<LanguageRegionDiagnostics>,
    ) -> Self {
        let coverage_segments = transcript
            .iter()
            .map(|(start, end, text)| TranscriptSegment {
                start: *start,
                end: *end,
                text: text.clone(),
                avg_logprob: None,
                no_speech_prob: 0.0,
            })
            .collect();
        Self::new_with_coverage_segments(
            identity,
            analysis,
            transcript,
            coverage_segments,
            coverage_profile,
            detected_language,
            language_regions,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new_with_coverage_segments(
        identity: CacheIdentity,
        analysis: DiarizationAnalysis,
        transcript: Vec<(f64, f64, String)>,
        coverage_segments: Vec<TranscriptSegment>,
        coverage_profile: CoverageProfile,
        detected_language: Option<LanguageDetection>,
        language_regions: Option<LanguageRegionDiagnostics>,
    ) -> Self {
        Self::new_with_coverage_segments_and_policy(
            identity,
            analysis,
            transcript,
            coverage_segments,
            coverage_profile,
            detected_language,
            language_regions,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_coverage_segments_and_policy(
        identity: CacheIdentity,
        analysis: DiarizationAnalysis,
        transcript: Vec<(f64, f64, String)>,
        coverage_segments: Vec<TranscriptSegment>,
        coverage_profile: CoverageProfile,
        detected_language: Option<LanguageDetection>,
        language_regions: Option<LanguageRegionDiagnostics>,
        exclusive_speech_embeddings: bool,
    ) -> Self {
        Self {
            identity,
            analysis_identity: Some(AnalysisIdentity::current_with_policy(
                exclusive_speech_embeddings,
            )),
            analysis,
            transcript,
            coverage_segments: Some(coverage_segments),
            coverage_profile,
            detected_language,
            language_regions,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn load(path: &Path, expected: &CacheIdentity) -> Result<CacheLookup, DictationError> {
    load_with_analysis_policy(path, expected, false)
}

pub fn load_with_analysis_policy(
    path: &Path,
    expected: &CacheIdentity,
    exclusive_speech_embeddings: bool,
) -> Result<CacheLookup, DictationError> {
    load_internal(path, expected, false, exclusive_speech_embeddings)
}

#[cfg(any(feature = "diarization", test))]
pub(crate) fn load_for_rediarization(
    path: &Path,
    expected: &CacheIdentity,
) -> Result<CacheLookup, DictationError> {
    load_internal(path, expected, true, false)
}

fn load_internal(
    path: &Path,
    expected: &CacheIdentity,
    allow_stale_analysis: bool,
    exclusive_speech_embeddings: bool,
) -> Result<CacheLookup, DictationError> {
    if !path.exists() {
        return Ok(CacheLookup::Miss("not found"));
    }
    let bytes = read_cache_bytes(path)?;
    let cached: DiarizationCache = serde_json::from_slice(&bytes).map_err(|_| {
        DictationError::FileDecodeError(format!(
            "Diarization cache {} is invalid JSON",
            path.display()
        ))
    })?;
    if cached.identity != *expected || cached.identity.schema_version != CACHE_SCHEMA_VERSION {
        return Ok(CacheLookup::Miss(
            "input, model, language, prompt, or schema changed",
        ));
    }
    if cached.coverage_segments.is_none() {
        return Ok(CacheLookup::Miss("coarse coverage segments are missing"));
    }
    let Some(analysis_identity) = cached.analysis_identity.as_ref() else {
        return Ok(CacheLookup::Miss("analysis provenance is missing"));
    };
    if !analysis_identity.is_well_formed() {
        return Ok(CacheLookup::Miss("analysis provenance is malformed"));
    }
    if !allow_stale_analysis
        && *analysis_identity != AnalysisIdentity::current_with_policy(exclusive_speech_embeddings)
    {
        return Ok(CacheLookup::Miss(
            "analysis model, minimum segment, minimum gap, or extraction policy changed",
        ));
    }
    if exclusive_speech_embeddings && cached.analysis.region_activity_support().is_none() {
        return Ok(CacheLookup::Miss(
            "exclusive-speech activity support is missing",
        ));
    }
    validate_cache_payload(&cached)?;
    Ok(CacheLookup::Hit(Box::new(cached)))
}

fn read_cache_bytes(path: &Path) -> Result<Vec<u8>, DictationError> {
    let metadata = std::fs::metadata(path).map_err(|error| cache_error(path, "inspect", error))?;
    if !metadata.is_file() {
        return Err(DictationError::FileDecodeError(format!(
            "Diarization cache {} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_CACHE_BYTES {
        return Err(DictationError::FileDecodeError(format!(
            "Diarization cache {} exceeds the {} MiB size limit",
            path.display(),
            MAX_CACHE_BYTES / (1024 * 1024)
        )));
    }

    let file = File::open(path).map_err(|error| cache_error(path, "open", error))?;
    let mut reader = BufReader::new(file).take(MAX_CACHE_BYTES + 1);
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| cache_error(path, "read", error))?;
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return Err(DictationError::FileDecodeError(format!(
            "Diarization cache {} exceeds the {} MiB size limit",
            path.display(),
            MAX_CACHE_BYTES / (1024 * 1024)
        )));
    }
    Ok(bytes)
}

fn validate_cache_payload(cached: &DiarizationCache) -> Result<(), DictationError> {
    cached.analysis.validate()?;
    if !cached.coverage_profile.validate() {
        return Err(DictationError::DiarizationError(
            "Cached diarization contains an invalid coverage profile".to_string(),
        ));
    }
    let duration = cached.coverage_profile.duration_seconds();
    if cached.transcript.iter().any(|(start, end, _)| {
        !start.is_finite()
            || !end.is_finite()
            || *start < 0.0
            || end < start
            || *end > duration + 0.001
    }) {
        return Err(DictationError::DiarizationError(
            "Cached diarization contains invalid transcript timestamps".to_string(),
        ));
    }
    if cached.coverage_segments.as_ref().is_some_and(|segments| {
        segments.iter().any(|segment| {
            !segment.start.is_finite()
                || !segment.end.is_finite()
                || segment.start < 0.0
                || segment.end < segment.start
                || segment.end > duration + 0.001
        })
    }) {
        return Err(DictationError::DiarizationError(
            "Cached diarization contains invalid coarse coverage timestamps".to_string(),
        ));
    }
    Ok(())
}

pub fn save(path: &Path, cache: &DiarizationCache) -> Result<(), DictationError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| cache_error(path, "create parent", error))?;
    }

    let temp_path = cache_temp_path(path);
    let write_result = (|| {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp_path)
            .map_err(|error| cache_error(path, "create", error))?;
        serde_json::to_writer(&mut file, cache).map_err(|error| {
            DictationError::FileDecodeError(format!(
                "Failed to serialize diarization cache {}: {error}",
                path.display()
            ))
        })?;
        file.write_all(b"\n")
            .map_err(|error| cache_error(path, "write", error))?;
        file.sync_all()
            .map_err(|error| cache_error(path, "sync", error))?;
        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(path).map_err(|error| cache_error(path, "replace", error))?;
        }
        std::fs::rename(&temp_path, path).map_err(|error| cache_error(path, "replace", error))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    write_result
}

/// Persist a newly recomputed cache without ever replacing an existing path:
/// [`fsutil::publish_new`], so the file appears complete or not at all.
pub fn save_new(path: &Path, cache: &DiarizationCache) -> Result<(), DictationError> {
    save_new_with(path, cache, &fsutil::RealFs)
}

fn save_new_with(
    path: &Path,
    cache: &DiarizationCache,
    ops: &dyn fsutil::PublishFs,
) -> Result<(), DictationError> {
    let mut bytes = serde_json::to_vec(cache).map_err(|error| {
        DictationError::FileDecodeError(format!(
            "Failed to serialize new diarization cache {}: {error}",
            path.display()
        ))
    })?;
    bytes.push(b'\n');
    let published =
        fsutil::publish_new_with(path, &bytes, ops).map_err(|error| publish_error(path, &error))?;
    if let Some(leftover) = published.leftover {
        // The cache is complete; only a private second name of it remains.
        // The path is the user's, so the log carries the error kind alone.
        tracing::warn!(
            kind = ?leftover.error.kind(),
            "a private cache staging file could not be removed"
        );
    }
    Ok(())
}

/// The error a failed [`save_new`] or cache publication reports; `path` is the
/// destination the caller asked for.
pub(crate) fn publish_error(path: &Path, error: &PublishError) -> DictationError {
    let cleanup = match &error.leftover {
        Some(leftover) => format!(
            "; its private temporary file {} could not be removed: {}",
            leftover.path.display(),
            leftover.error
        ),
        None => String::new(),
    };
    match &error.kind {
        PublishErrorKind::AlreadyExists => DictationError::FileDecodeError(format!(
            "Diarization cache output already exists: {}{cleanup}",
            path.display()
        )),
        PublishErrorKind::Commit(source) => DictationError::FileDecodeError(format!(
            "Failed to commit new diarization cache {}: {source}{cleanup}",
            path.display()
        )),
        PublishErrorKind::Stage(source) => DictationError::FileDecodeError(format!(
            "Failed to write new diarization cache {}: {source}{cleanup}",
            path.display()
        )),
        other => DictationError::FileDecodeError(format!(
            "Failed to create new diarization cache {}: {other}{cleanup}",
            path.display()
        )),
    }
}

/// The digest of a test fixture, read whole.
#[cfg(any(test, feature = "test-support"))]
fn sha256_file(path: &Path) -> Result<String, DictationError> {
    let bytes = std::fs::read(path).map_err(|error| cache_error(path, "hash", error))?;
    Ok(sha256_hex(bytes))
}

fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn cache_temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("diarization-cache");
    path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()))
}

fn cache_error(path: &Path, action: &str, error: std::io::Error) -> DictationError {
    DictationError::FileDecodeError(format!(
        "Failed to {action} diarization cache {}: {error}",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription::diagnostics::{LanguageRegion, TranscriptionWarning};
    use sagascript_testsupport::TempDir;

    fn identity(input: &Path) -> CacheIdentity {
        identity_for(input, "sv", "kb-whisper-large", Some("Grimnir"))
    }

    fn identity_for(
        input: &Path,
        language: &str,
        model: &str,
        prompt: Option<&str>,
    ) -> CacheIdentity {
        CacheIdentity::for_input(input, language, model, prompt).unwrap()
    }

    fn write_minimal_cache(path: &Path, identity: CacheIdentity) {
        write_cache_with_payload(
            path,
            identity,
            r#"{"raw_segments":[],"embeddings":[]}"#,
            Vec::new(),
        );
    }

    fn write_cache_with_payload(
        path: &Path,
        identity: CacheIdentity,
        analysis_json: &str,
        transcript: Vec<(f64, f64, String)>,
    ) {
        let analysis: DiarizationAnalysis = serde_json::from_str(analysis_json).unwrap();
        save(
            path,
            &DiarizationCache::new(
                identity,
                analysis,
                transcript,
                CoverageProfile::from_audio(&vec![0.1; 16_000]),
                None,
                None,
            ),
        )
        .unwrap();
    }

    #[test]
    fn identity_serialization_has_explicit_fields_and_no_threshold() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();

        let serialized = serde_json::to_value(identity(&input)).unwrap();
        let object = serialized.as_object().unwrap();
        let mut fields = object.keys().cloned().collect::<Vec<_>>();
        fields.sort();
        assert_eq!(
            fields,
            vec![
                "decoder_beam_size".to_string(),
                "input_sha256".to_string(),
                "language".to_string(),
                "model".to_string(),
                "prompt_sha256".to_string(),
                "schema_version".to_string(),
                "temperature_fallback".to_string(),
                "vad_model_id".to_string(),
            ]
        );
        assert_eq!(object["schema_version"], serde_json::json!(7));
        assert!(!object.contains_key("threshold"));
    }

    #[test]
    fn freshly_recomputed_identity_reuses_cached_intermediates() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let analysis_json = r#"{"raw_segments":[[0.0,1.0,0]],"embeddings":[]}"#;
        let transcript = vec![(0.0, 1.0, "cached transcript".to_string())];
        write_cache_with_payload(
            &cache_path,
            identity(&input),
            analysis_json,
            transcript.clone(),
        );

        let recomputed = identity_for(&input, "sv", "kb-whisper-large", Some("Grimnir"));
        let CacheLookup::Hit(hit) = load(&cache_path, &recomputed).unwrap() else {
            panic!("expected recomputed identity to hit");
        };
        assert_eq!(hit.transcript, transcript);
        let expected_analysis: serde_json::Value = serde_json::from_str(analysis_json).unwrap();
        assert_eq!(
            serde_json::to_value(&hit.analysis).unwrap(),
            expected_analysis
        );
    }

    #[test]
    fn cache_round_trip_preserves_analysis_and_word_timestamp_bits() {
        let dir = TempDir::new();
        let input = dir.join("synthetic.wav");
        let cache_path = dir.join("analysis.json");
        std::fs::write(&input, b"synthetic source bytes").unwrap();

        // This is the frame arithmetic used by diarization segmentation, retained
        // here to catch one-ULP JSON parser changes rather than decimal examples.
        let frame_start = 7.0_f64 * (270.0_f64 / 16_000.0_f64);
        let frame_end = 0.5_f64;
        let word_end = frame_start + 0.01_f64;
        let embedding_norm = (1..=256)
            .map(|value| {
                let value = value as f32;
                value * value
            })
            .sum::<f32>()
            .sqrt();
        let embedding = (1..=256)
            .map(|value| value as f32 / embedding_norm)
            .collect::<Vec<_>>();
        let analysis: DiarizationAnalysis = serde_json::from_value(serde_json::json!({
            "raw_segments": [[frame_start, frame_end, 0]],
            "embeddings": [[0, embedding]],
            "region_activity_support": [{
                "start": frame_start,
                "end": frame_end,
                "track": 0,
                "active_speech_seconds": 0.3,
                "overlap_seconds": 0.1
            }],
        }))
        .unwrap();
        let analysis_before = serde_json::to_value(&analysis).unwrap();
        let transcript = vec![(frame_start, word_end, "word".to_string())];
        let profile = CoverageProfile::from_audio(&vec![0.1_f32; 16_000]);
        let expected = identity_for(&input, "sv", "kb-whisper-large", None);
        save(
            &cache_path,
            &DiarizationCache::new_with_coverage_segments(
                expected.clone(),
                analysis,
                transcript.clone(),
                vec![TranscriptSegment {
                    start: frame_start,
                    end: word_end,
                    text: "word".to_string(),
                    avg_logprob: None,
                    no_speech_prob: 0.0,
                }],
                profile,
                None,
                None,
            ),
        )
        .unwrap();

        let CacheLookup::Hit(hit) = load(&cache_path, &expected).unwrap() else {
            panic!("synthetic precision cache should hit");
        };
        let analysis_after = serde_json::to_value(&hit.analysis).unwrap();
        assert_eq!(
            analysis_before["raw_segments"][0][0]
                .as_f64()
                .unwrap()
                .to_bits(),
            analysis_after["raw_segments"][0][0]
                .as_f64()
                .unwrap()
                .to_bits()
        );
        assert_eq!(
            analysis_before["raw_segments"][0][1]
                .as_f64()
                .unwrap()
                .to_bits(),
            analysis_after["raw_segments"][0][1]
                .as_f64()
                .unwrap()
                .to_bits()
        );
        for index in 0..256 {
            let before = analysis_before["embeddings"][0][1][index].as_f64().unwrap() as f32;
            let after = analysis_after["embeddings"][0][1][index].as_f64().unwrap() as f32;
            assert_eq!(
                before.to_bits(),
                after.to_bits(),
                "embedding component {index}"
            );
        }
        assert_eq!(hit.transcript[0].0.to_bits(), transcript[0].0.to_bits());
        assert_eq!(hit.transcript[0].1.to_bits(), transcript[0].1.to_bits());
    }

    #[test]
    fn empty_and_missing_prompt_are_the_same_identity() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let without_prompt = identity_for(&input, "sv", "kb-whisper-large", None);
        let empty_prompt = identity_for(&input, "sv", "kb-whisper-large", Some(""));
        assert_eq!(without_prompt, empty_prompt);
        write_minimal_cache(&cache_path, without_prompt);
        assert!(matches!(
            load(&cache_path, &empty_prompt).unwrap(),
            CacheLookup::Hit(_)
        ));
    }

    #[test]
    fn decoder_and_vad_changes_miss_but_threshold_is_not_in_identity() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        let cache_path = dir.join("analysis.json");
        std::fs::write(&input, b"audio").unwrap();
        let baseline = CacheIdentity::for_input_with_options(
            &input,
            "sv",
            "kb-whisper-large",
            None,
            0,
            true,
            false,
        )
        .unwrap();
        write_minimal_cache(&cache_path, baseline.clone());
        assert!(matches!(
            load(&cache_path, &baseline).unwrap(),
            CacheLookup::Hit(_)
        ));

        for changed in [
            CacheIdentity::for_input_with_options(
                &input,
                "sv",
                "kb-whisper-large",
                None,
                4,
                true,
                false,
            )
            .unwrap(),
            CacheIdentity::for_input_with_options(
                &input,
                "sv",
                "kb-whisper-large",
                None,
                0,
                false,
                false,
            )
            .unwrap(),
            CacheIdentity::for_input_with_options(
                &input,
                "sv",
                "kb-whisper-large",
                None,
                0,
                true,
                true,
            )
            .unwrap(),
        ] {
            assert!(matches!(
                load(&cache_path, &changed).unwrap(),
                CacheLookup::Miss(_)
            ));
        }
    }

    #[test]
    fn language_model_and_prompt_changes_miss_without_reason_matching() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let baseline = identity(&input);
        write_minimal_cache(&cache_path, baseline.clone());

        for changed in [
            identity_for(&input, "en", "kb-whisper-large", Some("Grimnir")),
            identity_for(&input, "sv", "kb-whisper-base", Some("Grimnir")),
            identity_for(&input, "sv", "kb-whisper-large", Some("Other")),
            identity_for(&input, "sv", "kb-whisper-large", Some(" Grimnir")),
        ] {
            assert!(matches!(
                load(&cache_path, &changed).unwrap(),
                CacheLookup::Miss(_)
            ));
            assert!(matches!(
                load_for_rediarization(&cache_path, &changed).unwrap(),
                CacheLookup::Miss(_)
            ));
        }

        let grimnir_hash =
            identity_for(&input, "sv", "kb-whisper-large", Some("Grimnir")).prompt_sha256;
        let other_hash =
            identity_for(&input, "sv", "kb-whisper-large", Some("Other")).prompt_sha256;
        let leading_space_hash =
            identity_for(&input, "sv", "kb-whisper-large", Some(" Grimnir")).prompt_sha256;
        assert_ne!(grimnir_hash, other_hash);
        assert_ne!(grimnir_hash, leading_space_hash);

        let stored_nonempty_path = dir.join("stored-nonempty.json");
        let expected_none = identity_for(&input, "sv", "kb-whisper-large", None);
        write_minimal_cache(
            &stored_nonempty_path,
            identity_for(&input, "sv", "kb-whisper-large", Some("Grimnir")),
        );
        assert!(matches!(
            load(&stored_nonempty_path, &expected_none).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load_for_rediarization(&stored_nonempty_path, &expected_none).unwrap(),
            CacheLookup::Miss(_)
        ));

        let stored_none_path = dir.join("stored-none.json");
        write_minimal_cache(&stored_none_path, expected_none);
        let expected_nonempty = identity_for(&input, "sv", "kb-whisper-large", Some("Grimnir"));
        assert!(matches!(
            load(&stored_none_path, &expected_nonempty).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load_for_rediarization(&stored_none_path, &expected_nonempty).unwrap(),
            CacheLookup::Miss(_)
        ));

        assert!(matches!(
            load(&cache_path, &baseline).unwrap(),
            CacheLookup::Hit(_)
        ));
    }

    #[test]
    fn round_trip_and_reject_changed_identity() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);
        let analysis: DiarizationAnalysis =
            serde_json::from_str(r#"{"raw_segments":[],"embeddings":[]}"#).unwrap();
        save(
            &cache_path,
            &DiarizationCache::new_with_coverage_segments(
                expected.clone(),
                analysis,
                vec![(0.0, 1.0, " hej".into())],
                vec![TranscriptSegment {
                    start: 0.0,
                    end: 1.0,
                    text: "coarse hej".into(),
                    avg_logprob: None,
                    no_speech_prob: 0.0,
                }],
                CoverageProfile::from_audio(&vec![0.1; 16_000]),
                Some(LanguageDetection {
                    language: "sv".into(),
                    probability: 0.99,
                }),
                Some(LanguageRegionDiagnostics {
                    regions: vec![LanguageRegion {
                        start: 0.0,
                        end: 1.0,
                        language: "sv".into(),
                        probability: 0.98,
                        window_count: 1,
                        stable: true,
                        first_sequence: 0,
                        last_sequence: 0,
                    }],
                    warnings: vec![TranscriptionWarning {
                        code: "test".into(),
                        message: "preserved".into(),
                        start: None,
                        end: None,
                    }],
                }),
            ),
        )
        .unwrap();

        let CacheLookup::Hit(hit) = load(&cache_path, &expected).unwrap() else {
            panic!("expected cache hit");
        };
        assert_eq!(hit.transcript.len(), 1);
        assert_eq!(
            hit.coverage_segments.as_ref().unwrap()[0].text,
            "coarse hej"
        );
        assert_eq!(hit.detected_language.unwrap().language, "sv");
        let regions = hit.language_regions.unwrap();
        assert_eq!(regions.regions[0].language, "sv");
        assert_eq!(regions.warnings[0].message, "preserved");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        std::fs::write(&input, b"changed").unwrap();
        let changed = identity(&input);
        assert!(matches!(
            load(&cache_path, &changed).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load_for_rediarization(&cache_path, &changed).unwrap(),
            CacheLookup::Miss(_)
        ));
    }

    #[test]
    fn schema4_json_without_coarse_field_is_a_normal_cache_miss() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);
        let mut old_identity = expected.clone();
        old_identity.schema_version = 4;
        let analysis: DiarizationAnalysis =
            serde_json::from_str(r#"{"raw_segments":[],"embeddings":[]}"#).unwrap();
        save(
            &cache_path,
            &DiarizationCache::new(
                old_identity.clone(),
                analysis,
                Vec::new(),
                CoverageProfile::from_audio(&[]),
                None,
                None,
            ),
        )
        .unwrap();
        let mut old_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        old_json.as_object_mut().unwrap().remove("coverage_profile");
        old_json
            .as_object_mut()
            .unwrap()
            .remove("coverage_segments");
        old_json
            .as_object_mut()
            .unwrap()
            .remove("analysis_identity");
        std::fs::write(&cache_path, serde_json::to_vec(&old_json).unwrap()).unwrap();

        assert!(matches!(
            load(&cache_path, &expected).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load_for_rediarization(&cache_path, &expected).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load(&cache_path, &old_identity).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load_for_rediarization(&cache_path, &old_identity).unwrap(),
            CacheLookup::Miss(_)
        ));
    }

    #[test]
    fn current_schema_without_coarse_coverage_is_a_cache_miss() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);
        write_minimal_cache(&cache_path, expected.clone());

        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("coverage_segments");
        std::fs::write(&cache_path, serde_json::to_vec(&json).unwrap()).unwrap();

        assert!(matches!(
            load(&cache_path, &expected).unwrap(),
            CacheLookup::Miss("coarse coverage segments are missing")
        ));
        assert!(matches!(
            load_for_rediarization(&cache_path, &expected).unwrap(),
            CacheLookup::Miss("coarse coverage segments are missing")
        ));
    }

    #[test]
    fn unknown_analysis_parameters_are_cache_misses_not_reused_or_parse_errors() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);
        write_minimal_cache(&cache_path, expected.clone());
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
        json["analysis_identity"]["future_analysis_parameter"] = serde_json::json!(true);
        std::fs::write(&cache_path, serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(matches!(
            load(&cache_path, &expected).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load_for_rediarization(&cache_path, &expected).unwrap(),
            CacheLookup::Miss(_)
        ));
    }

    #[test]
    fn stale_analysis_identity_misses_normal_reuse_and_rediarization_without_policy() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);
        write_minimal_cache(&cache_path, expected.clone());
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        json["analysis_identity"] = serde_json::json!({
            "segmentation_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "embedding_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "min_segment": 0.3,
            "min_gap": 0.5,
        });
        std::fs::write(&cache_path, serde_json::to_vec(&json).unwrap()).unwrap();

        assert!(matches!(
            load(&cache_path, &expected).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load_for_rediarization(&cache_path, &expected).unwrap(),
            CacheLookup::Miss(_)
        ));
    }

    #[test]
    fn exclusive_speech_policy_changes_analysis_identity() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        let cache_path = dir.join("analysis.json");
        std::fs::write(&input, b"audio").unwrap();
        let expected = identity(&input);
        write_minimal_cache(&cache_path, expected.clone());
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
        json["analysis_identity"]["exclusive_speech_embeddings"] = serde_json::json!(true);
        json["analysis"]["region_activity_support"] = serde_json::json!([]);
        std::fs::write(&cache_path, serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(matches!(
            load_with_analysis_policy(&cache_path, &expected, false).unwrap(),
            CacheLookup::Miss(_)
        ));
        assert!(matches!(
            load_with_analysis_policy(&cache_path, &expected, true).unwrap(),
            CacheLookup::Hit(_)
        ));
    }

    #[test]
    fn every_stale_analysis_dependency_misses_normal_reuse_but_rediarizes() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);

        for (field, value) in [
            (
                "segmentation_sha256",
                serde_json::json!(
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                ),
            ),
            (
                "embedding_sha256",
                serde_json::json!(
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                ),
            ),
            ("min_segment", serde_json::json!(0.31)),
            ("min_gap", serde_json::json!(0.51)),
        ] {
            write_minimal_cache(&cache_path, expected.clone());
            let mut json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
            json["analysis_identity"][field] = value;
            std::fs::write(&cache_path, serde_json::to_vec(&json).unwrap()).unwrap();

            assert!(matches!(
                load(&cache_path, &expected).unwrap(),
                CacheLookup::Miss(_)
            ));
            assert!(matches!(
                load_for_rediarization(&cache_path, &expected).unwrap(),
                CacheLookup::Hit(_)
            ));
        }
    }

    #[test]
    fn missing_or_malformed_analysis_identity_never_hits() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);

        for mutation in [
            serde_json::json!(null),
            serde_json::json!({
                "segmentation_sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "embedding_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "min_segment": 0.3,
                "min_gap": 0.5,
            }),
            serde_json::json!({
                "segmentation_sha256": "short",
                "embedding_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "min_segment": 0.3,
                "min_gap": 0.5,
            }),
            serde_json::json!({
                "segmentation_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "embedding_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "min_segment": -0.1,
                "min_gap": 0.5,
            }),
            serde_json::json!({
                "segmentation_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "embedding_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "min_segment": 0.3,
                "min_gap": -0.1,
            }),
        ] {
            write_minimal_cache(&cache_path, expected.clone());
            let mut json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
            json["analysis_identity"] = mutation;
            std::fs::write(&cache_path, serde_json::to_vec(&json).unwrap()).unwrap();

            assert!(!matches!(
                load(&cache_path, &expected),
                Ok(CacheLookup::Hit(_))
            ));
            assert!(!matches!(
                load_for_rediarization(&cache_path, &expected),
                Ok(CacheLookup::Hit(_))
            ));
        }

        write_minimal_cache(&cache_path, expected.clone());
        let mut missing: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        missing.as_object_mut().unwrap().remove("analysis_identity");
        std::fs::write(&cache_path, serde_json::to_vec(&missing).unwrap()).unwrap();
        assert!(!matches!(
            load(&cache_path, &expected),
            Ok(CacheLookup::Hit(_))
        ));
        assert!(!matches!(
            load_for_rediarization(&cache_path, &expected),
            Ok(CacheLookup::Hit(_))
        ));
    }

    #[test]
    fn corrupt_payload_is_rejected_by_both_loaders() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);

        write_minimal_cache(&cache_path, expected.clone());
        let mut invalid_analysis: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        invalid_analysis["analysis"]["raw_segments"] = serde_json::json!([[1.0, 0.0, 0]]);
        std::fs::write(&cache_path, serde_json::to_vec(&invalid_analysis).unwrap()).unwrap();
        assert!(load(&cache_path, &expected).is_err());
        assert!(load_for_rediarization(&cache_path, &expected).is_err());

        write_minimal_cache(&cache_path, expected.clone());
        let mut invalid_transcript: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        invalid_transcript["transcript"] = serde_json::json!([[0.0, 2.0, "outside"]]);
        std::fs::write(
            &cache_path,
            serde_json::to_vec(&invalid_transcript).unwrap(),
        )
        .unwrap();
        assert!(load(&cache_path, &expected).is_err());
        assert!(load_for_rediarization(&cache_path, &expected).is_err());

        write_minimal_cache(&cache_path, expected.clone());
        let mut invalid_coverage: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        invalid_coverage["coverage_segments"] = serde_json::json!([{
            "start": 0.8,
            "end": 0.2,
            "text": "malformed",
            "avg_logprob": null,
            "no_speech_prob": 0.0
        }]);
        std::fs::write(&cache_path, serde_json::to_vec(&invalid_coverage).unwrap()).unwrap();
        assert!(load(&cache_path, &expected).is_err());
        assert!(load_for_rediarization(&cache_path, &expected).is_err());

        std::fs::write(&cache_path, b"{").unwrap();
        assert!(load(&cache_path, &expected).is_err());
        assert!(load_for_rediarization(&cache_path, &expected).is_err());
    }

    #[test]
    fn malformed_cache_errors_do_not_echo_payload_text() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let expected = identity(&input);
        let marker = "CACHE_SECRET_MARKER";
        std::fs::write(
            &cache_path,
            format!(r#"{{"analysis":"{marker}","transcript":[}}"#),
        )
        .unwrap();

        for result in [
            load(&cache_path, &expected),
            load_for_rediarization(&cache_path, &expected),
        ] {
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("malformed cache must fail"),
            };
            assert!(error.to_string().contains("invalid JSON"));
            assert!(!error.to_string().contains(marker));
        }
    }

    #[test]
    fn loaders_reject_oversized_and_non_regular_cache_paths() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let expected = identity(&input);

        let oversized = dir.join("oversized.json");
        let file = File::create(&oversized).unwrap();
        file.set_len(MAX_CACHE_BYTES + 1).unwrap();
        drop(file);
        for result in [
            load(&oversized, &expected),
            load_for_rediarization(&oversized, &expected),
        ] {
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("oversized cache must fail"),
            };
            assert!(error.to_string().contains("exceeds the 256 MiB size limit"));
        }

        let directory = dir.join("cache-directory");
        std::fs::create_dir(&directory).unwrap();
        for result in [
            load(&directory, &expected),
            load_for_rediarization(&directory, &expected),
        ] {
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("non-regular cache path must fail"),
            };
            assert!(error.to_string().contains("not a regular file"));
        }
    }

    #[test]
    fn save_new_refuses_existing_destination_without_replacing_it() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        std::fs::write(&input, b"audio").unwrap();
        let cache_path = dir.join("analysis.json");
        let identity = identity(&input);
        write_minimal_cache(&cache_path, identity.clone());
        let original = std::fs::read(&cache_path).unwrap();
        let cache = serde_json::from_slice::<DiarizationCache>(&original).unwrap();

        let error = save_new(&cache_path, &cache).expect_err("existing output must be protected");
        assert!(error.to_string().contains("output already exists"));
        assert_eq!(std::fs::read(&cache_path).unwrap(), original);
        assert!(
            !std::fs::read_dir(&dir).unwrap().flatten().any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".analysis.json."))
        );
    }

    #[test]
    fn save_new_refuses_hardlinked_input_without_overwriting_either_link() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        let output = dir.join("analysis.json");
        std::fs::write(&input, b"input must survive").unwrap();
        std::fs::hard_link(&input, &output).unwrap();
        let cache = DiarizationCache::new(
            identity(&input),
            serde_json::from_str(r#"{"raw_segments":[],"embeddings":[]}"#).unwrap(),
            Vec::new(),
            CoverageProfile::from_audio(&[]),
            None,
            None,
        );

        let error = save_new(&output, &cache).expect_err("hardlinked output must be protected");
        assert!(error.to_string().contains("output already exists"));
        assert_eq!(std::fs::read(&input).unwrap(), b"input must survive");
        assert_eq!(std::fs::read(&output).unwrap(), b"input must survive");
    }

    #[test]
    fn save_new_succeeds_when_only_the_temporary_file_cannot_be_removed() {
        use crate::test_support::FaultyFs;
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        let output = dir.join("analysis.json");
        std::fs::write(&input, b"audio").unwrap();
        let cache = DiarizationCache::new(
            identity(&input),
            serde_json::from_str(r#"{"raw_segments":[],"embeddings":[]}"#).unwrap(),
            Vec::new(),
            CoverageProfile::from_audio(&[]),
            None,
            None,
        );

        save_new_with(&output, &cache, &FaultyFs::new().failing_remove())
            .expect("the cache is published, so the call succeeds");

        assert!(
            serde_json::from_slice::<DiarizationCache>(&std::fs::read(&output).unwrap()).is_ok()
        );
    }

    #[test]
    fn save_new_uses_private_permissions() {
        let dir = TempDir::new();
        let input = dir.join("audio.m4a");
        let output = dir.join("analysis.json");
        std::fs::write(&input, b"audio").unwrap();
        let cache = DiarizationCache::new(
            identity(&input),
            serde_json::from_str(r#"{"raw_segments":[],"embeddings":[]}"#).unwrap(),
            Vec::new(),
            CoverageProfile::from_audio(&[]),
            None,
            None,
        );
        save_new(&output, &cache).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&output).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
