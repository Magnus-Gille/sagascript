//! Speakers by audio source (SAGA-289 follow-up): a recording that holds a
//! `mic` track and a `system` track is transcribed track by track, and the
//! two lists of segments are merged by time into one conversation whose
//! speakers are *where the sound came from*: the microphone ("me") or what the
//! computer played ("others").
//!
//! Pure functions over timed text, so every rule is unit-tested without audio
//! or a model. Decoding and transcribing live in the callers.
//!
//! # Echo
//!
//! Without headphones the microphone also hears the loudspeakers, so the same
//! words can come out of both tracks. There is no echo cancellation yet
//! (design §4.6, SAGA-309). [`merge_by_source`] therefore drops a microphone
//! segment only when it overlaps a system segment in time **and** nearly all
//! its words are in that system segment. A wrong drop deletes the user's own
//! words, so the rule is conservative and the number of drops is reported.

/// Where a stretch of speech came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// The microphone: the person at this computer.
    Me,
    /// What the computer played: everyone else on the call.
    Others,
}

impl Source {
    /// Stable id for JSON output: `me` or `others`.
    pub fn id(self) -> &'static str {
        match self {
            Self::Me => "me",
            Self::Others => "others",
        }
    }
}

/// One timed piece of text from a single track, in seconds on the recording's
/// timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceSegment {
    pub start: f64,
    pub end: f64,
    pub text: String,
    /// Speaker identity within this track, if the track was diarized.
    pub speaker: Option<usize>,
}

/// One turn of the merged conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub source: Source,
    pub start: f64,
    pub end: f64,
    pub text: String,
    /// Speaker identity within this turn's source.
    pub speaker: Option<usize>,
}

impl Turn {
    /// Label the source, with a one-based speaker number when one is known.
    pub fn label(&self, me: &str, others: &str) -> String {
        let label = match self.source {
            Source::Me => me,
            Source::Others => others,
        };
        match self.speaker {
            Some(speaker) => format!("{label} {}", speaker as u128 + 1),
            None => label.to_string(),
        }
    }
}

/// The merged conversation and what the echo guard did.
#[derive(Debug, Clone, PartialEq)]
pub struct Merged {
    pub turns: Vec<Turn>,
    /// Microphone segments dropped as echo of the system track.
    pub echo_dropped: usize,
}

/// How far (seconds) a microphone segment may sit from a system segment and
/// still count as overlapping it: the room's delay plus Whisper's coarse
/// segment times.
const ECHO_WINDOW_SECONDS: f64 = 1.0;
/// The share of a microphone segment's words that must be a verbatim, unbroken
/// run in the system segment for it to be echo.
const ECHO_WORD_SHARE: f64 = 0.8;
/// Fewer words than this are never dropped: a short reply at the same moment
/// as the call is far likelier two people talking than an echo.
const ECHO_MIN_WORDS: usize = 5;
/// Same-source turns closer than this are joined into one turn.
const JOIN_GAP_SECONDS: f64 = 1.5;

/// Words of `text` for comparison: lower case, letters and digits only.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn overlaps(a: &SourceSegment, b: &SourceSegment) -> bool {
    a.start < b.end + ECHO_WINDOW_SECONDS && b.start < a.end + ECHO_WINDOW_SECONDS
}

/// Whether `mic` is an echo of something in `system`.
fn is_echo(mic: &SourceSegment, system: &[SourceSegment]) -> bool {
    let mic_words = words(&mic.text);
    if mic_words.len() < ECHO_MIN_WORDS {
        return false;
    }
    system.iter().filter(|seg| overlaps(mic, seg)).any(|seg| {
        let run = longest_common_run(&mic_words, &words(&seg.text));
        run as f64 / mic_words.len() as f64 >= ECHO_WORD_SHARE
    })
}

/// The length of the longest run of consecutive words that `a` and `b` share.
fn longest_common_run(a: &[String], b: &[String]) -> usize {
    let mut best = 0;
    let mut previous = vec![0_usize; b.len() + 1];
    for word in a {
        let mut current = vec![0_usize; b.len() + 1];
        for (j, other) in b.iter().enumerate() {
            if word == other {
                current[j + 1] = previous[j] + 1;
                best = best.max(current[j + 1]);
            }
        }
        previous = current;
    }
    best
}

/// One recognised word with its time.
#[derive(Debug, Clone, PartialEq)]
pub struct TimedWord {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

/// A pause this long between two words ends a candidate segment. Adjacent
/// same-source turns without another source in between are still rejoined by
/// [`merge_by_source`] up to [`JOIN_GAP_SECONDS`], so keeping this short lets
/// cross-track replies interleave cleanly without fragmenting monologues.
const PAUSE_SECONDS: f64 = 0.5;
/// After sentence-ending punctuation, a shorter pause ends a candidate segment
/// so an answer after a short question on the other track never glues onto the
/// preceding sentence and sorts before the question.
const SENTENCE_PAUSE_SECONDS: f64 = 0.2;
/// A segment never runs longer than this; it is cut at the next word.
const MAX_SEGMENT_SECONDS: f64 = 15.0;

fn ends_sentence(text: &str) -> bool {
    let trimmed = text.trim_end_matches(['"', '\'', '”', '’', '»', ')', ']']);
    trimmed.ends_with(['.', '?', '!', '…'])
}

/// Group the words of an engine that reports words but no segments (Pianissimo)
/// into segments: a new one starts after a pause or when the current one has
/// run [`MAX_SEGMENT_SECONDS`].
pub fn segments_from_words(words: &[TimedWord]) -> Vec<SourceSegment> {
    SourceSegment::group_words(
        words
            .iter()
            .map(|word| (word.start, word.end, word.text.as_str(), None)),
    )
}

impl SourceSegment {
    /// Group consecutive words of the same speaker for timing and echo
    /// comparison. Split at pauses or speaker changes.
    pub fn group_words<'a>(
        words: impl IntoIterator<Item = (f64, f64, &'a str, Option<usize>)>,
    ) -> Vec<Self> {
        let mut segments: Vec<Self> = Vec::new();
        let mut open: Option<Self> = None;
        for (start, end, text, speaker) in words {
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            open = match open.take() {
                Some(mut seg)
                    if seg.speaker == speaker
                        && start - seg.end < PAUSE_SECONDS
                        && (!ends_sentence(&seg.text)
                            || start - seg.end < SENTENCE_PAUSE_SECONDS)
                        && end - seg.start <= MAX_SEGMENT_SECONDS =>
                {
                    seg.end = seg.end.max(end);
                    seg.text.push(' ');
                    seg.text.push_str(text);
                    Some(seg)
                }
                previous => {
                    segments.extend(previous);
                    Some(Self {
                        start,
                        end,
                        text: text.into(),
                        speaker,
                    })
                }
            };
        }
        segments.extend(open);
        segments
    }
}

/// Merge the segments of the two tracks into one conversation, ordered by
/// start time (the microphone first on a tie), echo dropped, neighbouring
/// turns of one source joined.
pub fn merge_by_source(mic: &[SourceSegment], system: &[SourceSegment]) -> Merged {
    let mut echo_dropped = 0;
    let mut tagged: Vec<Turn> = Vec::with_capacity(mic.len() + system.len());
    for seg in mic {
        let text = seg.text.trim();
        if text.is_empty() {
            continue;
        }
        if is_echo(seg, system) {
            echo_dropped += 1;
            continue;
        }
        tagged.push(Turn {
            source: Source::Me,
            start: seg.start,
            end: seg.end,
            text: text.to_string(),
            speaker: seg.speaker,
        });
    }
    for seg in system {
        let text = seg.text.trim();
        if !text.is_empty() {
            tagged.push(Turn {
                source: Source::Others,
                start: seg.start,
                end: seg.end,
                text: text.to_string(),
                speaker: seg.speaker,
            });
        }
    }
    // Stable sort: the microphone segments were pushed first, so they win ties.
    tagged.sort_by(|a, b| a.start.total_cmp(&b.start));

    let mut turns: Vec<Turn> = Vec::with_capacity(tagged.len());
    for turn in tagged {
        match turns.last_mut() {
            Some(last)
                if last.source == turn.source
                    && last.speaker == turn.speaker
                    && turn.start - last.end <= JOIN_GAP_SECONDS =>
            {
                last.end = last.end.max(turn.end);
                last.text.push(' ');
                last.text.push_str(&turn.text);
            }
            _ => turns.push(turn),
        }
    }
    Merged {
        turns,
        echo_dropped,
    }
}

/// The conversation as text, one line per turn: `Me: ...` / `Others: ...`.
pub fn render_labelled(turns: &[Turn], me: &str, others: &str) -> String {
    turns
        .iter()
        .map(|turn| format!("{}: {}", turn.label(me, others), turn.text))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start: f64, end: f64, text: &str) -> SourceSegment {
        SourceSegment {
            start,
            end,
            text: text.to_string(),
            speaker: None,
        }
    }

    fn attributed(start: f64, end: f64, text: &str, speaker: usize) -> SourceSegment {
        SourceSegment {
            speaker: Some(speaker),
            ..seg(start, end, text)
        }
    }

    #[test]
    fn groups_attributed_words_before_the_echo_guard_checks_them() {
        let words = ["this", "is", "the", "same", "system", "audio"];
        let grouped = |speaker| {
            SourceSegment::group_words(words.iter().enumerate().map(|(index, word)| {
                let start = index as f64 * 0.3;
                (start, start + 0.2, *word, Some(speaker))
            }))
        };

        let merged = merge_by_source(&grouped(0), &grouped(2));

        assert_eq!(merged.echo_dropped, 1);
        assert_eq!(sources(&merged), [Source::Others]);
        assert_eq!(merged.turns[0].speaker, Some(2));
    }

    #[test]
    fn keeps_numbered_speakers_distinct_across_and_within_sources() {
        let mic = [attributed(0.0, 1.0, "mic", 0)];
        let system = [
            attributed(1.0, 2.0, "first", 0),
            attributed(2.2, 2.6, "still first", 0),
            attributed(2.7, 3.5, "second", 1),
        ];

        let merged = merge_by_source(&mic, &system);

        assert_eq!(
            sources(&merged),
            [Source::Me, Source::Others, Source::Others]
        );
        assert_eq!(merged.turns[1].end, 2.6);
        assert_eq!(
            render_labelled(&merged.turns, "Me", "Others"),
            "Me 1: mic\nOthers 1: first still first\nOthers 2: second"
        );
    }

    fn sources(merged: &Merged) -> Vec<Source> {
        merged.turns.iter().map(|t| t.source).collect()
    }

    #[test]
    fn orders_by_start_and_labels_the_source() {
        let mic = [
            seg(10.0, 12.0, "How are you"),
            seg(30.0, 32.0, "Fine thanks"),
        ];
        let system = [
            seg(0.0, 3.0, "Hello everyone"),
            seg(20.0, 24.0, "Good, and you"),
        ];
        let merged = merge_by_source(&mic, &system);
        assert_eq!(
            sources(&merged),
            [Source::Others, Source::Me, Source::Others, Source::Me]
        );
        assert_eq!(merged.turns[0].text, "Hello everyone");
        assert_eq!(merged.echo_dropped, 0);
    }

    #[test]
    fn the_microphone_wins_a_tie() {
        let merged = merge_by_source(&[seg(5.0, 6.0, "me first")], &[seg(5.0, 6.0, "then them")]);
        assert_eq!(sources(&merged), [Source::Me, Source::Others]);
    }

    #[test]
    fn joins_neighbouring_turns_of_one_source_only() {
        let mic = [
            seg(0.0, 2.0, "one"),
            seg(2.5, 4.0, "two"),
            seg(20.0, 21.0, "three"),
        ];
        let merged = merge_by_source(&mic, &[]);
        assert_eq!(merged.turns.len(), 2);
        assert_eq!(merged.turns[0].text, "one two");
        assert_eq!(merged.turns[0].end, 4.0);
        assert_eq!(merged.turns[1].text, "three");
    }

    #[test]
    fn another_source_in_between_keeps_turns_apart() {
        let mic = [seg(0.0, 2.0, "one"), seg(2.5, 4.0, "two")];
        let system = [seg(2.0, 2.5, "interjection")];
        let merged = merge_by_source(&mic, &system);
        assert_eq!(sources(&merged), [Source::Me, Source::Others, Source::Me]);
    }

    #[test]
    fn drops_a_microphone_segment_that_echoes_the_call() {
        let system = [seg(10.0, 14.0, "We should move the release to Thursday")];
        let mic = [seg(10.4, 14.4, "we should move the release to thursday")];
        let merged = merge_by_source(&mic, &system);
        assert_eq!(sources(&merged), [Source::Others]);
        assert_eq!(merged.echo_dropped, 1);
    }

    #[test]
    fn keeps_the_same_words_when_they_are_far_apart_in_time() {
        let system = [seg(10.0, 14.0, "We should move the release to Thursday")];
        let mic = [seg(60.0, 64.0, "We should move the release to Thursday")];
        let merged = merge_by_source(&mic, &system);
        assert_eq!(sources(&merged), [Source::Others, Source::Me]);
        assert_eq!(merged.echo_dropped, 0);
    }

    #[test]
    fn keeps_different_words_that_overlap_in_time() {
        let system = [seg(10.0, 14.0, "We should move the release to Thursday")];
        let mic = [seg(11.0, 13.0, "No, Friday is better for me")];
        let merged = merge_by_source(&mic, &system);
        assert_eq!(merged.turns.len(), 2);
        assert_eq!(merged.echo_dropped, 0);
    }

    #[test]
    fn words_scattered_through_a_long_system_segment_are_not_an_echo() {
        let system = [seg(
            10.0,
            40.0,
            "yes that is what we decided and it is right for the plan we made last week",
        )];
        // Every word is in the system segment, but not as a run.
        let mic = [seg(20.0, 22.0, "yes that is right we decided plan")];
        let merged = merge_by_source(&mic, &system);
        assert_eq!(merged.echo_dropped, 0);
        assert_eq!(merged.turns.len(), 2);
    }

    #[test]
    fn a_short_answer_is_never_dropped_as_echo() {
        let system = [seg(10.0, 11.0, "Yes")];
        let mic = [seg(10.0, 11.0, "yes")];
        let merged = merge_by_source(&mic, &system);
        assert_eq!(sources(&merged), [Source::Me, Source::Others]);
        assert_eq!(merged.echo_dropped, 0);
    }

    #[test]
    fn an_empty_system_track_leaves_the_microphone_text_as_it_is() {
        let merged = merge_by_source(&[seg(0.0, 1.0, "  just me talking here ")], &[]);
        assert_eq!(merged.turns.len(), 1);
        assert_eq!(merged.turns[0].text, "just me talking here");
    }

    #[test]
    fn empty_segments_are_skipped() {
        let merged = merge_by_source(&[seg(0.0, 1.0, "  ")], &[seg(1.0, 2.0, "")]);
        assert!(merged.turns.is_empty());
    }

    #[test]
    fn renders_one_labelled_line_per_turn() {
        let merged = merge_by_source(&[seg(5.0, 6.0, "hi")], &[seg(0.0, 1.0, "hello")]);
        assert_eq!(
            render_labelled(&merged.turns, "Me", "Others"),
            "Others: hello\nMe: hi"
        );
    }

    fn word(text: &str, start: f64, end: f64) -> TimedWord {
        TimedWord {
            text: text.to_string(),
            start,
            end,
        }
    }

    #[test]
    fn words_close_together_form_one_segment() {
        let words = [word("hej", 0.0, 0.4), word(" då", 0.5, 0.9)];
        let segments = segments_from_words(&words);
        assert_eq!(segments, [seg(0.0, 0.9, "hej då")]);
    }

    #[test]
    fn a_pause_starts_a_new_segment() {
        let words = [word("hej", 0.0, 0.4), word("då", 2.0, 2.4)];
        assert_eq!(segments_from_words(&words).len(), 2);
    }

    #[test]
    fn a_long_run_of_words_is_cut() {
        let words: Vec<TimedWord> = (0..40)
            .map(|i| word("ord", f64::from(i) * 0.5, f64::from(i) * 0.5 + 0.4))
            .collect();
        let segments = segments_from_words(&words);
        assert!(segments.len() >= 2);
        assert!(segments
            .iter()
            .all(|s| s.end - s.start <= MAX_SEGMENT_SECONDS));
    }

    #[test]
    fn no_words_give_no_segments() {
        assert!(segments_from_words(&[]).is_empty());
        assert!(segments_from_words(&[word("  ", 0.0, 1.0)]).is_empty());
    }

    #[test]
    fn sentence_boundary_pause_splits_before_cross_track_merge() {
        let mic = SourceSegment::group_words([
            (1.0, 1.3, "Du", None),
            (1.3, 1.5, "får", None),
            (1.5, 1.8, "ställa", None),
            (1.8, 2.0, "den", None),
            (2.0, 2.3, "frågan.", None),
            // 0.35s gap after sentence end while the other track asks a short question.
            (2.65, 2.9, "Nej,", None),
            (2.9, 3.1, "inte", None),
            (3.1, 3.3, "för", None),
            (3.3, 3.7, "mobil.", None),
        ]);
        let system = [seg(2.4, 2.6, "Finns det för Android?")];

        let merged = merge_by_source(&mic, &system);
        assert_eq!(sources(&merged), [Source::Me, Source::Others, Source::Me]);
        assert_eq!(merged.turns[0].text, "Du får ställa den frågan.");
        assert_eq!(merged.turns[1].text, "Finns det för Android?");
        assert_eq!(merged.turns[2].text, "Nej, inte för mobil.");
    }

    #[test]
    fn short_pause_splits_for_interleaving_but_rejoins_when_uninterrupted() {
        let mic = SourceSegment::group_words([
            (0.0, 0.4, "första", None),
            (1.0, 1.4, "andra", None), // 0.6s gap >= PAUSE_SECONDS, <= JOIN_GAP_SECONDS
        ]);
        assert_eq!(mic.len(), 2);

        let uninterrupted = merge_by_source(&mic, &[]);
        assert_eq!(uninterrupted.turns.len(), 1);
        assert_eq!(uninterrupted.turns[0].text, "första andra");

        let interleaved = merge_by_source(&mic, &[seg(0.5, 0.9, "fråga")]);
        assert_eq!(
            sources(&interleaved),
            [Source::Me, Source::Others, Source::Me]
        );
    }

    #[test]
    fn source_ids_are_stable() {
        assert_eq!(Source::Me.id(), "me");
        assert_eq!(Source::Others.id(), "others");
    }
}
