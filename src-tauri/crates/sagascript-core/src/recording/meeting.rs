//! Produce a reviewable meeting from the audio and turns of a recording bundle.

use std::collections::BTreeMap;

use crate::audio::resample::TARGET_SAMPLE_RATE;
use crate::error::DictationError;
use crate::hash::StreamingSha256;
use crate::meeting::{
    MeetingError, MeetingRecording, MeetingSegmentInput, MeetingSpeaker, MeetingTranscript,
    RecordingTrack,
};
use crate::recording::{Merged, Source};

/// Fingerprint the actual aligned 16 kHz audio passed to each transcriber.
/// This includes any timeline padding and correction, with a separate digest
/// per source so the bundle cannot be mistaken for one regular audio file.
#[derive(Default)]
pub struct RecordingMeetingInput {
    microphone: Option<String>,
    system: Option<String>,
    duration_samples: usize,
    echo_cancelled: bool,
}

impl RecordingMeetingInput {
    /// Record whether offline adaptive echo cancellation was applied to the microphone track.
    pub fn set_echo_cancelled(&mut self, applied: bool) {
        self.echo_cancelled = applied;
    }

    pub fn add_track(
        &mut self,
        source: Source,
        samples: &[f32],
        check: &dyn Fn() -> Result<(), DictationError>,
    ) -> Result<(), DictationError> {
        let slot = match source {
            Source::Me => &mut self.microphone,
            Source::Others => &mut self.system,
        };
        if slot.is_some() {
            return Err(MeetingError::DuplicateId("recording track").into());
        }
        let mut hasher = StreamingSha256::new();
        let mut buffer = [0; 16_384];
        for chunk in samples.chunks(buffer.len() / 4) {
            check()?;
            let (words, _) = buffer.as_chunks_mut::<4>();
            for (dest, sample) in words.iter_mut().zip(chunk) {
                *dest = sample.to_le_bytes();
            }
            hasher.update(&buffer[..chunk.len() * 4]);
        }
        check()?;
        *slot = Some(hasher.finish_hex());
        self.duration_samples = self.duration_samples.max(samples.len());
        Ok(())
    }

    pub fn into_transcript(
        self,
        recording_id: String,
        language: &str,
        model: &str,
        mut merged: Merged,
        labels: (&str, &str),
    ) -> Result<MeetingTranscript, DictationError> {
        if merged.turns.is_empty() {
            return Err(DictationError::NoAudioCaptured);
        }
        let mut identity = StreamingSha256::new();
        identity.update(b"sagascript recording aligned mono PCM 16 kHz f32le v1\0");
        for (role, digest) in [("mic", &self.microphone), ("system", &self.system)] {
            if let Some(digest) = digest {
                identity.update(role.as_bytes());
                identity.update(b"\0");
                identity.update(digest.as_bytes());
            }
        }
        let duration = self.duration_samples as f64 / f64::from(TARGET_SAMPLE_RATE);
        // Keep the input order for ties, just as MeetingTranscript::new does.
        merged.turns.sort_by(|left, right| {
            left.start
                .total_cmp(&right.start)
                .then_with(|| left.end.total_cmp(&right.end))
        });

        let mut speakers = BTreeMap::new();
        let mut tracks = Vec::new();
        let mut segments = Vec::new();
        for turn in merged.turns {
            let (prefix, track, captured) = match turn.source {
                Source::Me => ("mic", RecordingTrack::Mic, self.microphone.is_some()),
                Source::Others => ("system", RecordingTrack::System, self.system.is_some()),
            };
            if !captured {
                return Err(MeetingError::InvalidField("recording segment track").into());
            }
            let speaker = turn
                .speaker
                .map_or_else(|| prefix.to_owned(), |index| format!("{prefix}-{index}"));
            speakers
                .entry(speaker.clone())
                .or_insert_with(|| turn.label(labels.0, labels.1));
            segments.push(MeetingSegmentInput {
                start: turn.start,
                // Whisper can end the last segment in its padded final window.
                end: if turn.end.is_finite() {
                    turn.end.min(duration)
                } else {
                    turn.end
                },
                text: turn.text,
                speaker,
            });
            tracks.push(track);
        }

        let transcript = MeetingTranscript::new(
            identity.finish_hex(),
            language,
            model,
            duration,
            segments,
            speakers
                .into_iter()
                .map(|(id, label)| MeetingSpeaker { id, label })
                .collect(),
        )?;
        let segment_tracks = transcript
            .segments
            .iter()
            .map(|segment| segment.id.clone())
            .zip(tracks)
            .collect();
        Ok(transcript.with_recording(MeetingRecording {
            recording_id,
            segment_tracks,
            echo_dropped: merged.echo_dropped,
            echo_cancelled: self.echo_cancelled,
        })?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::review::{CorrectionFile, CorrectionOperation, MeetingReview};
    use crate::meeting::MeetingExportFormat;
    use crate::recording::Turn;

    fn meeting(microphone: f32, reverse: bool) -> MeetingTranscript {
        let mut input = RecordingMeetingInput::default();
        let samples = vec![microphone; 16_000];
        let system = vec![0.4; 32_000];
        let mut tracks = [(Source::Me, &samples), (Source::Others, &system)];
        if reverse {
            tracks.reverse();
        }
        for (source, samples) in tracks {
            input.add_track(source, samples, &|| Ok(())).unwrap();
        }
        let turn = |source, start, speaker, text: &str| Turn {
            source,
            start,
            end: if start == 1.0 { 2.25 } else { start + 0.25 },
            speaker: Some(speaker),
            text: text.into(),
        };
        input
            .into_transcript(
                "test-recording".into(),
                "sv",
                "base",
                Merged {
                    turns: vec![
                        turn(Source::Others, 1.0, 1, "Second remote speaker"),
                        turn(Source::Me, 0.5, 0, "Local speaker"),
                        turn(Source::Others, 0.0, 0, "First remote speaker"),
                    ],
                    echo_dropped: 2,
                },
                ("Microphone", "System audio"),
            )
            .unwrap()
    }

    #[test]
    fn recording_tracks_and_timestamps_survive_review_and_export() {
        let document = meeting(0.1, false);
        assert_eq!(document.duration_seconds, 2.0);
        assert_eq!(document.segments[2].end, 2.0);
        assert_eq!(
            document
                .segments
                .iter()
                .map(|turn| turn.speaker.as_str())
                .collect::<Vec<_>>(),
            ["system-0", "mic-0", "system-1"]
        );
        let review = MeetingReview::new(document.clone()).unwrap();
        let review = review
            .apply_corrections(&CorrectionFile {
                schema_version: 1,
                source_sha256: document.source_sha256.clone(),
                original_revision: review.original_revision.clone(),
                expected_revision: review.revision.clone(),
                operations: vec![
                    CorrectionOperation::MergeSpeakers {
                        from_id: "system-1".into(),
                        into_id: "system-0".into(),
                    },
                    CorrectionOperation::RenameSpeaker {
                        speaker_id: "system-0".into(),
                        label: "Colleague".into(),
                    },
                ],
            })
            .unwrap();
        let saved = review.export(MeetingExportFormat::Json).unwrap();
        let reopened: MeetingReview = serde_json::from_str(&saved).unwrap();
        assert_eq!(review, reopened);
        let edited = reopened.materialize().unwrap();
        assert_eq!(document.recording, edited.recording);
        let recording = edited.recording.as_ref().unwrap();
        assert_eq!(
            recording.segment_tracks["seg-000001"],
            RecordingTrack::System
        );
        assert_eq!(recording.segment_tracks["seg-000002"], RecordingTrack::Mic);
        assert_eq!(recording.echo_dropped, 2);
        let output = edited.export(MeetingExportFormat::Json).unwrap();
        assert_eq!(
            serde_json::from_str::<MeetingTranscript>(&output).unwrap(),
            edited
        );
        for format in [
            MeetingExportFormat::Plain,
            MeetingExportFormat::Markdown,
            MeetingExportFormat::Srt,
            MeetingExportFormat::Vtt,
        ] {
            let text = reopened.export(format).unwrap();
            assert!(text.contains("Microphone 1 · Microphone"));
            assert!(text.contains("Colleague · System audio"));
        }
        let mut invalid = edited;
        invalid.recording.as_mut().unwrap().segment_tracks.clear();
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn bundle_identity_changes_with_audio_and_is_independent_of_track_order() {
        let original = meeting(0.1, false);
        assert_eq!(original.source_sha256, meeting(0.1, true).source_sha256);
        assert_ne!(original.source_sha256, meeting(0.2, false).source_sha256);
    }

    #[test]
    fn echo_cancelled_metadata_is_backwards_compatible() {
        // Default (off) omits the field for backwards-compatible JSON output.
        let default_doc = meeting(0.1, false);
        let default_json = serde_json::to_value(&default_doc).unwrap();
        assert!(default_json["recording"].get("echo_cancelled").is_none());
        let reparsed_default: MeetingTranscript = serde_json::from_value(default_json).unwrap();
        assert!(!reparsed_default.recording.unwrap().echo_cancelled);

        // When enabled, the field is serialized and preserved across round-trip.
        let mut input = RecordingMeetingInput::default();
        input.set_echo_cancelled(true);
        input
            .add_track(Source::Me, &vec![0.1; 16_000], &|| Ok(()))
            .unwrap();
        input
            .add_track(Source::Others, &vec![0.2; 16_000], &|| Ok(()))
            .unwrap();
        let aec_doc = input
            .into_transcript(
                "rec-aec".into(),
                "en",
                "base",
                Merged {
                    turns: vec![Turn {
                        source: Source::Me,
                        start: 0.0,
                        end: 0.5,
                        text: "hello".into(),
                        speaker: Some(0),
                    }],
                    echo_dropped: 0,
                },
                ("Me", "Others"),
            )
            .unwrap();
        let aec_json = serde_json::to_value(&aec_doc).unwrap();
        assert_eq!(aec_json["recording"]["echo_cancelled"], true);
        let reparsed_aec: MeetingTranscript = serde_json::from_value(aec_json).unwrap();
        assert!(reparsed_aec.recording.unwrap().echo_cancelled);
    }
}
