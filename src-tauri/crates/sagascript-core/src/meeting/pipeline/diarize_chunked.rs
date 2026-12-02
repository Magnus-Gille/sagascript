//! Chunked speaker analysis for long files (SAGA-588).
//!
//! The ONNX analysis and the Whisper word timing grow far faster than linearly
//! in memory with the length of the audio (about 23 GB for an hour, about 50 GB
//! for 3.6 hours). Audio over [`TRIGGER_SECONDS`] is therefore analysed in
//! chunks of [`CHUNK_SECONDS`] that overlap by [`OVERLAP_SECONDS`]; the parts
//! are stitched in file time. Each chunk owns the range up to the midpoint of
//! its overlap with the next one, and raw speaker segments are cut to the owned range, and words are reconciled
//! at the seam (`append_words`). Speakers are
//! matched across chunks by the usual clustering of all embeddings together.

use crate::diarization::{AnalysisPart, DiarizationAnalysis, DiarizationTimings};
use crate::error::DictationError;
use crate::transcription::{
    DiarizationTranscription, DiarizationTranscriptionTimings, TranscriptSegment,
};

/// The same tuple as `diarize::AnalysisOutcome`, which needs the `diarization`
/// feature; this module does not, so its tests run in every build.
pub type AnalysisOutcome = (
    DiarizationAnalysis,
    DiarizationTimings,
    DiarizationTranscription,
);

const SAMPLE_RATE: usize = 16_000;
/// Audio at most this long is analysed in one piece, as before.
pub const TRIGGER_SECONDS: usize = 15 * 60;
pub const CHUNK_SECONDS: usize = 10 * 60;
pub const OVERLAP_SECONDS: usize = 90;

/// One chunk: its sample range, and the file-time range it owns.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub start_sample: usize,
    pub end_sample: usize,
    pub own_start: f64,
    pub own_end: f64,
}

/// Plans the chunks of `total_samples`. The last chunk is never shorter than
/// the overlap, so no chunk is a sliver.
pub fn plan_chunks(total_samples: usize) -> Vec<Chunk> {
    let chunk = CHUNK_SECONDS * SAMPLE_RATE;
    let step = (CHUNK_SECONDS - OVERLAP_SECONDS) * SAMPLE_RATE;
    let mut ranges = Vec::new();
    let mut start = 0;
    loop {
        let end = (start + chunk).min(total_samples);
        ranges.push((start, end));
        if end == total_samples {
            break;
        }
        start += step;
    }
    let rate = SAMPLE_RATE as f64;
    let boundary = |i: usize| (ranges[i + 1].0 + ranges[i].1) as f64 / 2.0 / rate;
    (0..ranges.len())
        .map(|i| Chunk {
            start_sample: ranges[i].0,
            end_sample: ranges[i].1,
            own_start: if i == 0 { 0.0 } else { boundary(i - 1) },
            own_end: if i + 1 == ranges.len() {
                f64::INFINITY
            } else {
                boundary(i)
            },
        })
        .collect()
}

/// Words this close to the seam, in seconds, may be copies of the last kept word.
const SEAM_REACH: f64 = 3.0;
/// Two copies of a word whose starts differ by less than this are the same word.
const SAME_WORD_WITHIN: f64 = 1.0;

fn same_text(a: &str, b: &str) -> bool {
    let norm = |t: &str| {
        t.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    norm(a) == norm(b)
}

/// Appends one chunk's words (in file time) to the words kept so far.
///
/// The two chunks transcribe the overlap independently and may time the word
/// at the seam differently, so ownership by midpoint alone could keep it twice
/// or drop it. Instead the chunk's words are cut at its end (`own.1`) and
/// continue from where the kept words stop: a word already covered in time, or
/// the same word as the last kept one, is skipped; everything after is kept.
fn append_words(
    kept: &mut Vec<(f64, f64, String)>,
    words: Vec<(f64, f64, String)>,
    own: (f64, f64),
) {
    // Only the last word of the earlier chunks is compared with, and only for
    // words near the seam: repeated words deeper in the chunk ("no no") stay.
    let last = kept.last().cloned();
    for word in words {
        let midpoint = (word.0 + word.1) / 2.0;
        if midpoint >= own.1 {
            continue;
        }
        // With nothing kept yet, the earlier chunks found nothing to reconcile with.
        if let Some(last) = &last {
            let at_seam = midpoint < own.0 + SEAM_REACH;
            let covered = word.1 <= last.1 + 0.05;
            let same_word =
                same_text(&word.2, &last.2) && (word.0 - last.0).abs() < SAME_WORD_WITHIN;
            // The same entry timed a little later by the next chunk (a word, or
            // a whole segment under VAD) overlaps the last kept one mostly.
            let overlap = last.1.min(word.1) - last.0.max(word.0);
            let shorter = (last.1 - last.0).min(word.1 - word.0).max(1e-3);
            let same_span = overlap / shorter >= 0.5;
            if covered || (at_seam && (same_word || same_span)) {
                continue;
            }
        }
        kept.push(word);
    }
}

/// Appends one chunk's coverage segments (file time) to those kept so far.
/// Like the words, they are cut at the chunk's end and continue from where the
/// kept ones stop; a segment that starts inside what is already covered is
/// trimmed to start where it ends, so no interval is lost or counted twice.
fn append_coverage(
    kept: &mut Vec<TranscriptSegment>,
    segments: Vec<TranscriptSegment>,
    own: (f64, f64),
) {
    let covered_to = kept.last().map(|s| s.end);
    for mut segment in segments {
        if (segment.start + segment.end) / 2.0 >= own.1 {
            continue;
        }
        if let Some(covered_to) = covered_to {
            if segment.end <= covered_to + 0.05 {
                continue;
            }
            segment.start = segment.start.max(covered_to);
        }
        kept.push(segment);
    }
}

/// Runs `analyze` on the whole audio when it is short, else per chunk, and
/// stitches the chunks' results.
pub fn analyze_chunked(
    audio: &[f32],
    analyze: impl Fn(&[f32]) -> Result<AnalysisOutcome, DictationError>,
) -> Result<AnalysisOutcome, DictationError> {
    if audio.len() <= TRIGGER_SECONDS * SAMPLE_RATE {
        return analyze(audio);
    }
    let mut parts = Vec::new();
    let mut timings = DiarizationTimings::default();
    let mut words = Vec::new();
    let mut coverage: Vec<TranscriptSegment> = Vec::new();
    let mut transcription_timings = DiarizationTranscriptionTimings::default();
    for chunk in plan_chunks(audio.len()) {
        let offset = chunk.start_sample as f64 / SAMPLE_RATE as f64;
        let own = (chunk.own_start, chunk.own_end);
        let (analysis, t, transcription) = analyze(&audio[chunk.start_sample..chunk.end_sample])?;
        timings.model_load_seconds += t.model_load_seconds;
        timings.segmentation_seconds += t.segmentation_seconds;
        timings.segment_extraction_seconds += t.segment_extraction_seconds;
        timings.embeddings_seconds += t.embeddings_seconds;
        timings.total_seconds += t.total_seconds;
        transcription_timings.whisper_inference_seconds +=
            transcription.timings.whisper_inference_seconds;
        transcription_timings.word_timestamp_attribution_seconds +=
            transcription.timings.word_timestamp_attribution_seconds;
        let shifted: Vec<(f64, f64, String)> = transcription
            .segments
            .into_iter()
            .map(|(a, b, t)| (a + offset, b + offset, t))
            .collect();
        append_words(&mut words, shifted, own);
        let shifted: Vec<TranscriptSegment> = transcription
            .coverage_segments
            .into_iter()
            .map(|mut c| {
                c.start += offset;
                c.end += offset;
                c
            })
            .collect();
        append_coverage(&mut coverage, shifted, own);
        parts.push(AnalysisPart {
            analysis,
            offset_seconds: offset,
            own_start: own.0,
            own_end: own.1,
        });
    }
    Ok((
        DiarizationAnalysis::concat_shifted(parts),
        timings,
        DiarizationTranscription {
            segments: words,
            coverage_segments: coverage,
            timings: transcription_timings,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_covers_everything_with_owned_ranges_that_tile() {
        for minutes in [16usize, 25, 60, 218, 1260] {
            let total = minutes * 60 * SAMPLE_RATE + 12_345;
            let chunks = plan_chunks(total);
            assert_eq!(chunks[0].start_sample, 0);
            assert_eq!(chunks.last().unwrap().end_sample, total);
            for pair in chunks.windows(2) {
                assert_eq!(pair[0].own_end, pair[1].own_start);
                assert!(pair[1].start_sample < pair[0].end_sample, "must overlap");
                assert_eq!(
                    pair[0].end_sample - pair[1].start_sample,
                    OVERLAP_SECONDS * SAMPLE_RATE
                );
            }
            for c in &chunks {
                let len = c.end_sample - c.start_sample;
                assert!(len <= CHUNK_SECONDS * SAMPLE_RATE);
                assert!(len >= OVERLAP_SECONDS * SAMPLE_RATE, "no sliver chunks");
            }
        }
    }

    fn outcome(words: Vec<(f64, f64, &str)>, segs: Vec<(f64, f64, usize)>) -> AnalysisOutcome {
        let embeddings: Vec<_> = (0..segs.len()).map(|i| (i, vec![0.0f32; 256])).collect();
        let analysis: DiarizationAnalysis = serde_json::from_value(serde_json::json!({
            "raw_segments": segs,
            "embeddings": embeddings,
        }))
        .unwrap();
        (
            analysis,
            DiarizationTimings::default(),
            DiarizationTranscription {
                segments: words
                    .into_iter()
                    .map(|(a, b, t)| (a, b, t.to_string()))
                    .collect(),
                coverage_segments: Vec::new(),
                timings: DiarizationTranscriptionTimings::default(),
            },
        )
    }

    #[test]
    fn short_audio_is_one_call() {
        let calls = std::cell::Cell::new(0);
        let audio = vec![0.0f32; TRIGGER_SECONDS * SAMPLE_RATE];
        analyze_chunked(&audio, |a| {
            calls.set(calls.get() + 1);
            assert_eq!(a.len(), audio.len());
            Ok(outcome(vec![], vec![]))
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn long_audio_is_stitched_without_gaps_or_duplicates() {
        let audio = vec![0.0f32; 25 * 60 * SAMPLE_RATE];
        let maxlen = std::cell::Cell::new(0);
        // Every chunk reports one word per 10 s and one segment per 30 s, in its own time.
        let (analysis, _, transcription) = analyze_chunked(&audio, |a| {
            maxlen.set(maxlen.get().max(a.len()));
            let secs = a.len() as f64 / SAMPLE_RATE as f64;
            let words = (0..(secs / 10.0) as usize)
                .map(|i| (i as f64 * 10.0, i as f64 * 10.0 + 5.0, "w"))
                .collect();
            let segs = (0..(secs / 30.0) as usize)
                .map(|i| (i as f64 * 30.0, i as f64 * 30.0 + 20.0, 0))
                .collect();
            Ok(outcome(words, segs))
        })
        .unwrap();
        assert!(maxlen.get() <= CHUNK_SECONDS * SAMPLE_RATE);
        // Chunks start every 510 s, a multiple of 10 s: words land on the same
        // 10 s grid in file time, so duplicates would show up as equal starts.
        let starts: Vec<f64> = transcription.segments.iter().map(|w| w.0).collect();
        assert!(
            starts.windows(2).all(|w| w[0] < w[1]),
            "ordered, no doubles"
        );
        assert!(starts.first().copied().unwrap() < 10.0);
        assert!(starts.last().copied().unwrap() > 25.0 * 60.0 - 40.0);
        analysis.validate().unwrap();
        let tracks: std::collections::BTreeSet<_> =
            analysis.raw_segment_tracks().into_iter().collect();
        assert!(tracks.len() > 1, "tracks are kept apart per chunk");
    }

    #[test]
    fn seam_word_with_shifted_timing_is_kept_once() {
        let own = (550.0, f64::INFINITY);
        let mut kept = vec![(550.0, 550.4, "hej".to_string())];
        // Next chunk times the same word later, and has the following word.
        append_words(
            &mut kept,
            vec![
                (550.3, 550.9, "Hej,".to_string()),
                (551.0, 551.4, "du".to_string()),
            ],
            own,
        );
        let texts: Vec<_> = kept.iter().map(|w| w.2.as_str()).collect();
        assert_eq!(texts, ["hej", "du"]);
    }

    #[test]
    fn seam_word_timed_before_the_boundary_is_not_lost() {
        let own = (555.0, f64::INFINITY);
        // The previous chunk dropped a word it timed after the boundary; the
        // next chunk timed it before the boundary. Nothing is lost.
        let mut kept = vec![(553.0, 553.4, "a".to_string())];
        append_words(&mut kept, vec![(554.0, 554.4, "b".to_string())], own);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn a_region_spanning_the_whole_chunk_is_not_counted_twice() {
        let seconds = 25 * 60;
        let audio = vec![0.0f32; seconds * SAMPLE_RATE];
        let (analysis, _, _) = analyze_chunked(&audio, |a| {
            let secs = a.len() as f64 / SAMPLE_RATE as f64;
            Ok(outcome(vec![], vec![(0.0, secs, 0)]))
        })
        .unwrap();
        analysis.validate().unwrap();
        let covered = analysis.raw_segment_total_seconds();
        assert!((covered - seconds as f64).abs() < 1e-6, "covered {covered}");
    }

    #[test]
    fn repeated_words_inside_a_chunk_are_kept() {
        let own = (550.0, f64::INFINITY);
        let mut kept = vec![(540.0, 540.4, "ja".to_string())];
        append_words(
            &mut kept,
            vec![
                (560.0, 560.3, "no".to_string()),
                (560.5, 560.8, "no".to_string()),
            ],
            own,
        );
        assert_eq!(kept.len(), 3);
    }

    fn seg(start: f64, end: f64) -> TranscriptSegment {
        TranscriptSegment {
            start,
            end,
            text: "x".to_string(),
            avg_logprob: None,
            no_speech_prob: 0.0,
        }
    }

    #[test]
    fn coverage_across_the_seam_has_no_gap_and_no_double() {
        let own = (550.0, f64::INFINITY);
        let mut kept = vec![seg(540.0, 549.0)];
        // The earlier chunk's segment that straddles the boundary was not kept;
        // the next chunk's copy of it is, trimmed to start where coverage ends.
        append_coverage(&mut kept, vec![seg(548.0, 556.0), seg(556.0, 560.0)], own);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[1].start, 549.0);
        assert_eq!(kept[1].end, 556.0);
    }

    #[test]
    fn first_words_and_coverage_at_a_seam_are_kept_when_nothing_came_before() {
        let own = (550.0, f64::INFINITY);
        let mut words = Vec::new();
        append_words(&mut words, vec![(548.0, 549.0, "a".to_string())], own);
        assert_eq!(words.len(), 1);
        let mut coverage = Vec::new();
        append_coverage(&mut coverage, vec![seg(540.0, 560.0)], own);
        assert_eq!(coverage.len(), 1);
    }

    #[test]
    fn a_long_segment_timed_far_before_the_seam_is_not_lost() {
        // Segment granularity (VAD): one entry spans 20 s and its midpoint is
        // more than 3 s before the owned range, the earlier chunk cut it away.
        let own = (550.0, f64::INFINITY);
        let mut kept = vec![(500.0, 520.0, "x".to_string())];
        append_words(&mut kept, vec![(525.0, 565.0, "lång".to_string())], own);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn a_segment_timed_later_by_the_next_chunk_is_not_doubled() {
        let own = (550.0, f64::INFINITY);
        let mut kept = vec![(540.0, 551.0, "Hela meningen.".to_string())];
        // Same sentence, starts 2 s later and ends 3 s later.
        append_words(
            &mut kept,
            vec![(542.0, 554.0, "Hela meningen.".to_string())],
            own,
        );
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn clipped_regions_keep_valid_activity_support() {
        let analysis: DiarizationAnalysis = serde_json::from_value(serde_json::json!({
            "raw_segments": [[0.0, 100.0, 0]],
            "embeddings": [[0, vec![0.0f32; 256]]],
            "region_activity_support": [{
                "start": 0.0, "end": 100.0, "track": 0,
                "active_speech_seconds": 80.0, "overlap_seconds": 20.0
            }],
        }))
        .unwrap();
        let stitched = DiarizationAnalysis::concat_shifted(vec![AnalysisPart {
            analysis,
            offset_seconds: 0.0,
            own_start: 0.0,
            own_end: 50.0,
        }]);
        stitched.validate().unwrap();
        let support = stitched.region_activity_support().unwrap();
        assert_eq!(support.len(), 1);
        assert!((support[0].active_speech_seconds - 40.0).abs() < 1e-9);
    }
}
