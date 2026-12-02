//! Chunked speaker analysis for long files (SAGA-588).
//!
//! The ONNX analysis and the Whisper word timing grow far faster than linearly
//! in memory with the length of the audio (about 23 GB for an hour, about 50 GB
//! for 3.6 hours). Audio over [`TRIGGER_SECONDS`] is therefore analysed in
//! chunks of [`CHUNK_SECONDS`] that overlap by [`OVERLAP_SECONDS`]; the parts
//! are stitched in file time. Each chunk owns the range up to the midpoint of
//! its overlap with the next one, and a segment or word belongs to the chunk
//! that owns its midpoint, so nothing is dropped or doubled. Speakers are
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

/// Keeps the items whose midpoint is in `[own_start, own_end)`, shifted by `offset`.
fn own_items<T>(
    items: Vec<T>,
    offset: f64,
    own: (f64, f64),
    span: impl Fn(&T) -> (f64, f64),
    shift: impl Fn(&mut T, f64),
) -> Vec<T> {
    items
        .into_iter()
        .filter_map(|mut item| {
            let (start, end) = span(&item);
            let midpoint = (start + end) / 2.0 + offset;
            (midpoint >= own.0 && midpoint < own.1).then(|| {
                shift(&mut item, offset);
                item
            })
        })
        .collect()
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
        words.extend(own_items(
            transcription.segments,
            offset,
            own,
            |w| (w.0, w.1),
            |w, o| {
                w.0 += o;
                w.1 += o;
            },
        ));
        coverage.extend(own_items(
            transcription.coverage_segments,
            offset,
            own,
            |s| (s.start, s.end),
            |s, o| {
                s.start += o;
                s.end += o;
            },
        ));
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
}
