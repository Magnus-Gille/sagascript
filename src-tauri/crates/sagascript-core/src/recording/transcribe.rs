//! Offline transcription building blocks for completed recording bundles.

use std::path::Path;

use crate::error::DictationError;

use super::decode::decode_track_role;
use super::{merge_by_source, Manifest, Merged, RecordingError, Source, SourceSegment};

/// A corrupt manifest must not force allocation for more than one day of audio.
const MAX_TRACK_SAMPLES: u64 = 24 * 3600 * 16_000;

/// The track roles the transcription uses.
const ROLES: [(&str, Source); 2] = [("mic", Source::Me), ("system", Source::Others)];

/// The roles of `manifest` that can be transcribed, microphone first.
pub fn transcribable_roles(manifest: &Manifest) -> Vec<(&'static str, Source)> {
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

/// Whether `samples` hold any sound at all; a silent track would only make
/// the engine invent text.
pub fn has_signal(samples: &[f32]) -> Result<bool, DictationError> {
    crate::audio::has_audio_signal(samples)
        .map_err(|reason| RecordingError::CorruptTrack { reason }.into())
}

/// The samples of the `role` track on the recording's timeline: 16 kHz mono,
/// chunks placed by their start sample (a hole before a chunk is silence).
/// A recording that is still being written is refused with `RecoveryNeeded`.
pub fn track_samples(
    folder: &Path,
    role: &str,
    check: &dyn Fn() -> Result<(), DictationError>,
) -> Result<Vec<f32>, DictationError> {
    let mut samples: Vec<f32> = Vec::new();
    for chunk in decode_track_role(folder, role)? {
        check()?;
        let chunk = chunk?;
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

/// Transcribe each source on the shared recording timeline, one buffer at a time.
/// The caller can retain provenance for silent tracks before deciding whether to transcribe.
pub fn transcribe_sources(
    folder: &Path,
    roles: &[(&str, Source)],
    check: &dyn Fn() -> Result<(), DictationError>,
    mut before_decode: impl FnMut(Source),
    mut transcribe: impl FnMut(Source, &[f32]) -> Result<Vec<SourceSegment>, DictationError>,
) -> Result<Merged, DictationError> {
    let mut microphone = Vec::new();
    let mut system = Vec::new();
    for &(role, source) in roles {
        check()?;
        before_decode(source);
        let samples = track_samples(folder, role, check)?;
        let segments = transcribe(source, &samples)?;
        match source {
            Source::Me => microphone = segments,
            Source::Others => system = segments,
        }
    }
    check()?;
    Ok(merge_by_source(&microphone, &system))
}

/// Extract valid word timings. Nonempty text without timestamps must not
/// become a silent track when another source succeeds.
pub fn pianissimo_word_times(
    result: &crate::transcription::pianissimo_backend::PianissimoResult,
) -> Result<Vec<(f64, f64, String)>, DictationError> {
    let mut words: Vec<_> = result
        .words
        .iter()
        .filter_map(|word| {
            let text = word.word.trim();
            (word.start.is_finite()
                && word.end.is_finite()
                && word.start >= 0.0
                && word.end > word.start
                && !text.is_empty())
            .then(|| (word.start, word.end, text.to_owned()))
        })
        .collect();
    if words.is_empty() && !result.text.trim().is_empty() {
        return Err(DictationError::TranscriptionFailed(
            "Pianissimo returned no usable word times for this track. Use a Whisper model.".into(),
        ));
    }
    words.sort_by(|left, right| left.0.total_cmp(&right.0));
    Ok(words)
}

/// Whether `source` should run speaker diarization given whether the `system`
/// track actually has audio signal.
///
/// In a two-track recording where `system` has audio (`system_has_signal`),
/// the microphone captures the local user alone (`Source::Me`), so running
/// pyannote diarization on `mic` only risks splitting one voice into
/// `Microphone 1` / `Microphone 2` mid-sentence. Only the `system` track
/// (remote participants) needs diarization. When there is no `system` track or
/// the `system` track is silent (e.g. an in-person room recording with "Both"
/// left enabled), `mic` still diarizes.
pub fn should_diarize_source(source: Source, system_has_signal: bool) -> bool {
    match source {
        Source::Others => true,
        Source::Me => !system_has_signal,
    }
}

/// Group timed words of one un-diarized track (such as the local microphone in
/// a two-track recording) into source segments without speaker numbers.
pub fn plain_track_segments(words: Vec<(f64, f64, String)>) -> Vec<SourceSegment> {
    SourceSegment::group_words(
        words
            .iter()
            .map(|(start, end, text)| (*start, *end, text.as_str(), None)),
    )
}

/// Analyze one track before asking the speech engine for its timed words.
/// Run these phases sequentially so they don't compete for memory on long recordings.
#[cfg(feature = "diarization")]
pub fn diarize_track(
    samples: &[f32],
    check: &dyn Fn() -> Result<(), DictationError>,
    words: impl FnOnce() -> Result<Vec<(f64, f64, String)>, DictationError>,
) -> Result<Vec<SourceSegment>, DictationError> {
    diarize_track_with_progress(samples, check, |_| {}, words)
}

/// Same as [`diarize_track`], reporting `0..=100` progress during speaker analysis.
#[cfg(feature = "diarization")]
pub fn diarize_track_with_progress(
    samples: &[f32],
    check: &dyn Fn() -> Result<(), DictationError>,
    on_progress: impl FnMut(u8),
    words: impl FnOnce() -> Result<Vec<(f64, f64, String)>, DictationError>,
) -> Result<Vec<SourceSegment>, DictationError> {
    use crate::diarization::{analyze_with_control, cluster, DiarizeConfig};
    use crate::meeting::pipeline::diarize_chunked::analyze_speakers_chunked_with_progress;

    let config = DiarizeConfig::default();
    let (analysis, _) = analyze_speakers_chunked_with_progress(samples, on_progress, |chunk| {
        analyze_with_control(chunk, &config, check)
    })?;
    check()?;
    let speakers = cluster(&analysis, &config)?;
    let words = words()?;
    check()?;
    Ok(attribute_track(&speakers, words))
}

#[cfg(feature = "diarization")]
pub(crate) fn attribute_track(
    speakers: &[crate::diarization::SpeakerSegment],
    words: Vec<(f64, f64, String)>,
) -> Vec<SourceSegment> {
    use crate::diarization::merge::merge_with_diagnostics;
    use crate::diarization::report::AttributionReason;
    use crate::diarization::TimestampedSegment;

    let timestamps: Vec<_> = words
        .into_iter()
        .map(|(start, end, text)| TimestampedSegment { start, end, text })
        .collect();
    let (segments, evidence) = merge_with_diagnostics(speakers, &timestamps);
    let words = segments.iter().zip(evidence).map(|(segment, attribution)| {
        let speaker = if matches!(attribution.reason, AttributionReason::NoSpeakerEvidence) {
            None
        } else {
            segment
                .speaker
                .strip_prefix("SPEAKER_")
                .and_then(|id| id.parse().ok())
        };
        (segment.start, segment.end, segment.text.as_str(), speaker)
    });
    SourceSegment::group_words(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_diarize_source_skips_mic_only_when_system_has_signal() {
        assert!(!should_diarize_source(Source::Me, true));
        assert!(should_diarize_source(Source::Others, true));

        // Silent or absent system track (e.g. in-person room recording): still diarize mic.
        assert!(should_diarize_source(Source::Me, false));
        assert!(should_diarize_source(Source::Others, false));
    }

    #[test]
    fn plain_track_segments_groups_words_without_speaker_numbers() {
        let segments =
            plain_track_segments(vec![(0.0, 0.3, "Hej".into()), (0.35, 0.7, "där.".into())]);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].speaker, None);
        assert_eq!(segments[0].text, "Hej där.");
    }

    #[test]
    fn reading_one_source_preserves_its_offset_without_opening_the_other() {
        use std::time::Duration;

        use sagascript_testsupport::TempDir;

        use crate::recording::test_recordings::{deliver_all, record, Take, MONO48};
        use crate::recording::test_signals::STARTED_AT;
        use crate::recording::{Quality, RecordingStore};

        let temp = TempDir::new();
        let store = RecordingStore::new(temp.path().join("Recordings"));
        let made = record(
            &store,
            "Meeting",
            STARTED_AT,
            Quality::Lossless,
            &[
                Take::mic(MONO48),
                Take::system(MONO48, Duration::from_millis(500)),
            ],
            |session, handles| {
                deliver_all(
                    session,
                    handles,
                    Duration::from_secs(2),
                    Duration::from_millis(100),
                )
            },
        );
        let both_present = track_samples(&made.folder, "system", &|| Ok(())).unwrap();
        std::fs::remove_file(made.folder.join("mic.flac")).unwrap();
        let system_only = track_samples(&made.folder, "system", &|| Ok(())).unwrap();

        assert!(both_present[..7_900]
            .iter()
            .all(|sample| sample.abs() < 1e-6));
        assert!(both_present[8_400..12_000]
            .iter()
            .any(|sample| sample.abs() > 0.1));
        assert_eq!(system_only, both_present);
        assert!(track_samples(&made.folder, "mic", &|| Ok(())).is_err());
    }

    #[test]
    fn recording_tracks_share_a_timeline_and_keep_independent_speakers() {
        use std::time::Duration;

        use sagascript_testsupport::TempDir;

        use crate::recording::test_recordings::{deliver_all, record, Take, MONO48};
        use crate::recording::test_signals::STARTED_AT;
        use crate::recording::{Quality, RecordingStore};

        let temp = TempDir::new();
        let store = RecordingStore::new(temp.path().join("Recordings"));
        let made = record(
            &store,
            "Meeting",
            STARTED_AT,
            Quality::Lossless,
            &[
                Take::mic(MONO48),
                Take::system(MONO48, Duration::from_millis(500)),
            ],
            |session, handles| {
                deliver_all(
                    session,
                    handles,
                    Duration::from_secs(2),
                    Duration::from_millis(100),
                )
            },
        );
        let roles = transcribable_roles(&made.outcome.manifest);
        let stages = std::cell::RefCell::new(Vec::new());
        let result = transcribe_sources(
            &made.folder,
            &roles,
            &|| Ok(()),
            |source| stages.borrow_mut().push((source, "decoding")),
            |source, samples| {
                stages.borrow_mut().push((source, "transcribing"));
                let words = if source == Source::Others {
                    assert!(samples[..7_900].iter().all(|sample| sample.abs() < 1e-6));
                    assert!(samples[8_400..12_000]
                        .iter()
                        .any(|sample| sample.abs() > 0.1));
                    vec![
                        (0.6, 0.9, "first remote", Some(0)),
                        (1.0, 1.4, "second remote", Some(1)),
                    ]
                } else {
                    vec![(0.1, 0.3, "local speaker", Some(0))]
                };
                Ok(SourceSegment::group_words(words))
            },
        )
        .unwrap();
        assert_eq!(
            stages.into_inner(),
            [
                (Source::Me, "decoding"),
                (Source::Me, "transcribing"),
                (Source::Others, "decoding"),
                (Source::Others, "transcribing"),
            ]
        );
        let speakers: Vec<_> = result
            .turns
            .iter()
            .map(|turn| (turn.source, turn.speaker))
            .collect();
        assert_eq!(
            speakers,
            [
                (Source::Me, Some(0)),
                (Source::Others, Some(0)),
                (Source::Others, Some(1))
            ]
        );
        assert_eq!(result.echo_dropped, 0);
    }

    #[test]
    fn spoken_pianissimo_text_needs_word_times_for_a_source_transcript() {
        use crate::transcription::pianissimo_backend::{PianissimoResult, PianissimoWord};

        let mut result = PianissimoResult {
            text: "hello".into(),
            words: vec![PianissimoWord {
                word: "hello".into(),
                start: f64::NAN,
                end: 1.0,
            }],
            window_timings: vec![],
        };
        assert!(pianissimo_word_times(&result).is_err());
        result.words[0].start = 0.5;
        assert_eq!(
            pianissimo_word_times(&result).unwrap(),
            [(0.5, 1.0, "hello".into())]
        );
        result.text.clear();
        result.words.clear();
        assert!(pianissimo_word_times(&result).unwrap().is_empty());
    }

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
