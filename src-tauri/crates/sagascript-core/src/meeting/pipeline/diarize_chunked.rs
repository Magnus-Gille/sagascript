//! Chunked speaker analysis for long files (SAGA-588).
//!
//! The ONNX speaker analysis grows far faster than linearly in memory with the
//! length of the audio (about 23 GB for an hour, about 50 GB for 3.6 hours).
//! Audio over [`TRIGGER_SECONDS`] is therefore analysed in chunks of
//! [`CHUNK_SECONDS`] that overlap by [`OVERLAP_SECONDS`], and the chunks'
//! analyses are stitched in file time. Each chunk owns the range up to the
//! midpoint of its overlap with the next one and its raw speaker regions are
//! cut to that range, so nothing is dropped or counted twice. Speakers are
//! matched across chunks by the usual clustering of all embeddings together.
//!
//! Only the speaker analysis is chunked. Whisper still reads the whole audio in
//! one pass (it works in fixed windows already), so the transcript has no seams
//! to reconcile.

use crate::diarization::{AnalysisPart, DiarizationAnalysis, DiarizationTimings};
use crate::error::DictationError;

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

/// Runs `analyze` on the whole audio when it is short, else per chunk, and
/// stitches the chunks' analyses.
pub fn analyze_speakers_chunked(
    audio: &[f32],
    analyze: impl Fn(&[f32]) -> Result<(DiarizationAnalysis, DiarizationTimings), DictationError>,
) -> Result<(DiarizationAnalysis, DiarizationTimings), DictationError> {
    analyze_speakers_chunked_with_progress(audio, |_| {}, analyze)
}

/// Same as [`analyze_speakers_chunked`], reporting coarse `0..=100` progress
/// across chunks so callers can update a determinate progress bar.
pub fn analyze_speakers_chunked_with_progress(
    audio: &[f32],
    mut on_progress: impl FnMut(u8),
    analyze: impl Fn(&[f32]) -> Result<(DiarizationAnalysis, DiarizationTimings), DictationError>,
) -> Result<(DiarizationAnalysis, DiarizationTimings), DictationError> {
    on_progress(0);
    if audio.len() <= TRIGGER_SECONDS * SAMPLE_RATE {
        let out = analyze(audio)?;
        on_progress(100);
        return Ok(out);
    }
    let chunks = plan_chunks(audio.len());
    let total = chunks.len().max(1);
    let mut parts = Vec::with_capacity(chunks.len());
    let mut timings = DiarizationTimings::default();
    for (index, chunk) in chunks.into_iter().enumerate() {
        let (analysis, t) = analyze(&audio[chunk.start_sample..chunk.end_sample])?;
        timings.model_load_seconds += t.model_load_seconds;
        timings.segmentation_seconds += t.segmentation_seconds;
        timings.segment_extraction_seconds += t.segment_extraction_seconds;
        timings.embeddings_seconds += t.embeddings_seconds;
        timings.total_seconds += t.total_seconds;
        parts.push(AnalysisPart {
            analysis,
            offset_seconds: chunk.start_sample as f64 / SAMPLE_RATE as f64,
            own_start: chunk.own_start,
            own_end: chunk.own_end,
        });
        let pct = (((index + 1) * 100) / total).min(100) as u8;
        on_progress(pct);
    }
    Ok((DiarizationAnalysis::concat_shifted(parts), timings))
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

    fn analysis(segs: &[(f64, f64, usize)]) -> DiarizationAnalysis {
        let embeddings: Vec<_> = (0..segs.len()).map(|i| (i, vec![0.0f32; 256])).collect();
        serde_json::from_value(serde_json::json!({
            "raw_segments": segs,
            "embeddings": embeddings,
        }))
        .unwrap()
    }

    #[test]
    fn short_audio_is_one_call() {
        let calls = std::cell::Cell::new(0);
        let audio = vec![0.0f32; TRIGGER_SECONDS * SAMPLE_RATE];
        analyze_speakers_chunked(&audio, |a| {
            calls.set(calls.get() + 1);
            assert_eq!(a.len(), audio.len());
            Ok((analysis(&[]), DiarizationTimings::default()))
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn long_audio_is_cut_into_bounded_chunks_and_validates() {
        let audio = vec![0.0f32; 25 * 60 * SAMPLE_RATE];
        let maxlen = std::cell::Cell::new(0);
        let (stitched, _) = analyze_speakers_chunked(&audio, |a| {
            maxlen.set(maxlen.get().max(a.len()));
            let secs = a.len() as f64 / SAMPLE_RATE as f64;
            let segs: Vec<_> = (0..(secs / 30.0) as usize)
                .map(|i| (i as f64 * 30.0, i as f64 * 30.0 + 20.0, 0))
                .collect();
            Ok((analysis(&segs), DiarizationTimings::default()))
        })
        .unwrap();
        assert!(maxlen.get() <= CHUNK_SECONDS * SAMPLE_RATE);
        stitched.validate().unwrap();
        let tracks: std::collections::BTreeSet<_> =
            stitched.raw_segment_tracks().into_iter().collect();
        assert!(tracks.len() > 1, "tracks are kept apart per chunk");
    }

    #[test]
    fn chunked_analysis_reports_monotonic_progress() {
        let audio = vec![0.0f32; 25 * 60 * SAMPLE_RATE];
        let mut reported = Vec::new();
        analyze_speakers_chunked_with_progress(
            &audio,
            |pct| reported.push(pct),
            |_| Ok((analysis(&[]), DiarizationTimings::default())),
        )
        .unwrap();
        assert_eq!(reported.first(), Some(&0));
        assert_eq!(reported.last(), Some(&100));
        assert!(reported.len() >= 3);
        assert!(reported.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn a_region_spanning_the_whole_chunk_is_not_counted_twice() {
        let seconds = 25 * 60;
        let audio = vec![0.0f32; seconds * SAMPLE_RATE];
        let (stitched, _) = analyze_speakers_chunked(&audio, |a| {
            let secs = a.len() as f64 / SAMPLE_RATE as f64;
            Ok((analysis(&[(0.0, secs, 0)]), DiarizationTimings::default()))
        })
        .unwrap();
        stitched.validate().unwrap();
        let covered = stitched.raw_segment_total_seconds();
        assert!((covered - seconds as f64).abs() < 1e-6, "covered {covered}");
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

    #[test]
    fn a_short_region_split_by_the_seam_is_kept_on_both_sides() {
        let first = analysis(&[(99.8, 100.2, 0)]);
        let second = analysis(&[(0.0, 0.2, 0)]);
        let stitched = DiarizationAnalysis::concat_shifted(vec![
            AnalysisPart {
                analysis: first,
                offset_seconds: 0.0,
                own_start: 0.0,
                own_end: 100.0,
            },
            AnalysisPart {
                analysis: second,
                offset_seconds: 100.0,
                own_start: 100.0,
                own_end: f64::INFINITY,
            },
        ]);
        assert_eq!(stitched.raw_segment_tracks().len(), 2);
    }
}
