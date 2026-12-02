//! The speaker steps of a diarized run (#343): clustering the analysis into
//! speaker segments, and merging the words into them.

use std::time::Instant;

use crate::diarization::merge::merge_with_diagnostics;
use crate::diarization::report::DiarizationReport;
use crate::diarization::speaker_hint::SpeakerHintOutcome;
use crate::diarization::{
    cluster_with_outcome, DiarizationAnalysis, DiarizeConfig, DiarizedSegment, SpeakerSegment,
    TimestampedSegment,
};
use crate::error::DictationError;
use crate::transcription::TranscriptSegment;

use super::super::narrate::errln;
use super::super::narrate::Narrator;
use super::super::plan::{DiarizationPlan, FileRequest};
use super::super::progress::Progress;
use crate::meeting::control::{meeting_checkpoint, MeetingControl, MeetingPhase};
use crate::meeting::source::verify_meeting_source_unchanged;

/// What [`cluster_speakers`] needs.
pub(super) struct ClusterRequest<'a> {
    pub(super) analysis: &'a DiarizationAnalysis,
    pub(super) config: &'a DiarizeConfig,
    pub(super) control: Option<&'a MeetingControl<'a>>,
    pub(super) progress: &'a Progress,
}

/// The speaker segments of an analysis, and how the speaker-count hint came out.
pub(super) struct Clustered {
    pub(super) speaker_segments: Vec<SpeakerSegment>,
    pub(super) hint_outcome: Option<SpeakerHintOutcome>,
    pub(super) seconds: f64,
}

/// Groups the analysis into speaker segments, applying the speaker-count hint.
pub(super) fn cluster_speakers(
    step: &ClusterRequest<'_>,
    out: &dyn Narrator,
) -> Result<Clustered, DictationError> {
    let ClusterRequest {
        analysis,
        config,
        control,
        progress,
    } = *step;
    let clustering_started = Instant::now();
    progress.meeting_phase("clustering");
    meeting_checkpoint(control, MeetingPhase::Clustering)?;
    let (speaker_segments, hint_outcome) = cluster_with_outcome(analysis, config)?;
    meeting_checkpoint(control, MeetingPhase::Clustering)?;
    let seconds = clustering_started.elapsed().as_secs_f64();
    errln!(out, "Found {} speaker segment(s)", speaker_segments.len());
    if std::env::var("SAGA_DIAR_DEBUG").is_ok() {
        for s in &speaker_segments {
            errln!(out, "DIARSEG\t{:.3}\t{:.3}\t{}", s.start, s.end, s.speaker);
        }
    }
    Ok(Clustered {
        speaker_segments,
        hint_outcome,
        seconds,
    })
}

/// What [`merge_speakers`] needs.
pub(super) struct MergeRequest<'a> {
    pub(super) request: &'a FileRequest<'a>,
    pub(super) plan: &'a DiarizationPlan,
    pub(super) analysis: &'a DiarizationAnalysis,
    pub(super) speakers: &'a [SpeakerSegment],
    /// Word timings: `(start, end, text)`.
    pub(super) words: Vec<(f64, f64, String)>,
    pub(super) coverage_segments: &'a [TranscriptSegment],
    pub(super) hint_outcome: Option<SpeakerHintOutcome>,
    pub(super) config: &'a DiarizeConfig,
    pub(super) duration: f64,
    pub(super) progress: &'a Progress,
    /// The source revision the report records.
    pub(super) build_revision: &'a str,
    /// Another engine's words: the report then carries no Whisper decoder
    /// settings or segment confidences, which that engine does not have.
    pub(super) foreign_words: bool,
}

/// The words merged into the speakers, with the report that explains it.
pub(super) struct Merged {
    pub(super) diarized: Vec<DiarizedSegment>,
    pub(super) report: DiarizationReport,
    /// When the merge began: the performance report counts its diagnostics
    /// from here to the end of the shaping.
    pub(super) started: Instant,
}

/// Merges the speakers into the words and builds the diarization report,
/// checking it and the source file one last time.
pub(super) fn merge_speakers(
    step: MergeRequest<'_>,
    out: &dyn Narrator,
) -> Result<Merged, DictationError> {
    let MergeRequest {
        request,
        plan,
        analysis,
        speakers,
        words,
        coverage_segments,
        hint_outcome,
        config,
        duration,
        progress,
        build_revision,
        foreign_words,
    } = step;
    let FileRequest { file, control, .. } = *request;
    let diagnostics = plan.flags.diagnostics;
    errln!(out, "Got {} word/segment(s) for merging", words.len());
    if std::env::var("SAGA_DIAR_DEBUG").is_ok() {
        for (st, en, tx) in &words {
            errln!(out, "WORD\t{:.3}\t{:.3}\t{}", st, en, tx.replace('\t', " "));
        }
    }

    progress.meeting_phase("finalizing");
    let started = Instant::now();
    let transcript: Vec<TimestampedSegment> = words
        .into_iter()
        .map(|(start, end, text)| TimestampedSegment { start, end, text })
        .collect();

    let (diarized, attributions) = merge_with_diagnostics(speakers, &transcript);
    let mut report = analysis.report(
        speakers,
        config,
        attributions,
        diagnostics,
        plan.source_sha256.clone(),
        duration,
        build_revision.into(),
        env!("CARGO_PKG_VERSION").into(),
    )?;
    report.decoder = (!foreign_words).then(|| plan.decoder_evidence.clone());
    report.speaker_hint_outcome = hint_outcome;
    report.asr_segments = coverage_segments
        .iter()
        .filter(|_| diagnostics && !foreign_words)
        .map(|segment| crate::diarization::report::AsrSegmentEvidence {
            start: segment.start,
            end: segment.end,
            avg_logprob: segment.avg_logprob,
            no_speech_prob: Some(segment.no_speech_prob),
        })
        .collect();
    report
        .validate()
        .map_err(|error| DictationError::DiarizationError(error.to_string()))?;
    verify_meeting_source_unchanged(file, &plan.source_sha256, control)?;
    Ok(Merged {
        diarized,
        report,
        started,
    })
}
