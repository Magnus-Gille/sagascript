//! Engine-agnostic long-audio window planning and aligned-token merging.
//!
//! This is an exact port of the chunking and merge logic used by
//! [parakeet-mlx](https://github.com/senstella/parakeet-mlx) (Apache-2.0,
//! `parakeet_mlx/alignment.py`), which is also what KlangAI's official MLX
//! build of Pianissimo uses for long audio. An engine transcribes one window
//! and returns aligned tokens; this module plans the windows, shifts token
//! times to the global timeline, merges the per-window token streams and
//! renders the final text. See `THIRD_PARTY_NOTICES.md` for attribution.
//!
//! Behavioural parity is verified against golden fixtures recorded from the
//! Python reference (`tests/chunk_merge_golden.rs`). Deliberately preserved
//! reference quirks: strict `<`/`>` comparisons, first-best tie-breaking in the
//! contiguous search, LCS back-tracking that prefers moving `j` on ties, and
//! gap resolution that only takes window B's gap when it is strictly longer.
//!
//! One deliberate deviation (SAGA-608): windows that share only punctuation
//! (the engine spelled the same speech differently in each) are cut at the
//! middle, at a word boundary, instead of stitched on the punctuation.

use serde::{Deserialize, Serialize};

/// One aligned SentencePiece token. `end` is always `start + duration`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignedToken {
    pub id: u32,
    /// Token text; a leading space (already converted from `▁`) starts a word.
    pub text: String,
    pub start: f64,
    pub duration: f64,
    pub end: f64,
    /// Not used by merging; carried through for engines that report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

impl AlignedToken {
    pub fn new(id: u32, text: impl Into<String>, start: f64, duration: f64) -> Self {
        Self {
            id,
            text: text.into(),
            start,
            duration,
            end: start + duration,
            confidence: None,
        }
    }
}

/// A window of samples `[start_sample, end_sample)` to transcribe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub start_sample: usize,
    pub end_sample: usize,
}

/// The contiguous merge found no run of matching tokens long enough.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("No pairs exceeding {enough_pairs}")]
pub struct MergeError {
    pub enough_pairs: usize,
}

/// Which strategy [`merge_window_traced`] used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePath {
    Contiguous,
    Lcs,
}

/// Plan windows like the reference runner: `size = window_s * sr`,
/// `step = (window_s - overlap_s) * sr` (both truncated to whole samples);
/// a start every `step` samples until a window reaches the end. Audio no longer
/// than one window yields a single window. Invalid parameters (zero window or
/// overlap >= window) also yield a single window covering everything.
pub fn plan_windows(
    total_samples: usize,
    sample_rate: u32,
    window_s: f64,
    overlap_s: f64,
) -> Vec<Window> {
    let sr = f64::from(sample_rate);
    let size = (window_s * sr) as usize;
    let step = ((window_s - overlap_s) * sr) as usize;
    if total_samples <= size || size == 0 || step == 0 {
        return vec![Window {
            start_sample: 0,
            end_sample: total_samples,
        }];
    }
    let mut out = Vec::new();
    let mut s = 0;
    while s < total_samples {
        out.push(Window {
            start_sample: s,
            end_sample: (s + size).min(total_samples),
        });
        if s + size >= total_samples {
            break;
        }
        s += step;
    }
    out
}

/// How many windows [`plan_windows`] returns, computed from the length alone
/// (saturating arithmetic, nothing allocated), so an absurd length is as cheap
/// as a small one.
///
/// The plan starts a window every `step` samples, ends it at `start + size`,
/// and stops after the first window that reaches the end (or when the next
/// start would be past the end, which only happens when `step > size`). So it
/// has `1 + ceil((total - size) / step)` windows, capped at `ceil(total / step)`
/// starts before the end; a single window when the audio fits one or the
/// parameters cannot slide (`size` or `step` zero).
pub fn count_windows(
    total_samples: usize,
    sample_rate: u32,
    window_s: f64,
    overlap_s: f64,
) -> usize {
    let sr = f64::from(sample_rate);
    let size = (window_s * sr) as usize;
    let step = ((window_s - overlap_s) * sr) as usize;
    if total_samples <= size || size == 0 || step == 0 {
        return 1;
    }
    let starting_before_the_end = total_samples.div_ceil(step);
    let up_to_the_one_that_reaches_it = (total_samples - size).div_ceil(step).saturating_add(1);
    starting_before_the_end.min(up_to_the_one_that_reaches_it)
}

/// How many windows [`plan_for_total`] returns, without building them.
pub fn count_planned_windows(
    total_samples: usize,
    sample_rate: u32,
    max_window_s: f64,
    preferred_window_s: f64,
    overlap_s: f64,
) -> usize {
    let max_window = (max_window_s * f64::from(sample_rate)) as usize;
    if total_samples <= max_window {
        1
    } else {
        count_windows(
            total_samples,
            sample_rate,
            preferred_window_s.min(max_window_s),
            overlap_s,
        )
    }
}

/// The windows a file job transcribes, planned once the length is known: one
/// window `[0, total)` when `total <= max_window_s * sr`, otherwise
/// [`plan_windows`] with the window the engine prefers (capped at its maximum).
///
/// This is the plan [`WindowPlanner`] reproduces incrementally.
pub fn plan_for_total(
    total_samples: usize,
    sample_rate: u32,
    max_window_s: f64,
    preferred_window_s: f64,
    overlap_s: f64,
) -> Vec<Window> {
    let max_window = (max_window_s * f64::from(sample_rate)) as usize;
    if total_samples <= max_window {
        vec![Window {
            start_sample: 0,
            end_sample: total_samples,
        }]
    } else {
        plan_windows(
            total_samples,
            sample_rate,
            preferred_window_s.min(max_window_s),
            overlap_s,
        )
    }
}

/// Plans the windows of [`plan_for_total`] while the audio is still arriving.
///
/// Feed it the number of samples available so far and whether the audio has
/// ended; it hands out each window as soon as the window is *determined*, never
/// before. For any arrival pattern the windows it hands out, in order, are
/// exactly those `plan_for_total` returns for the final length.
///
/// Why this is possible: a window `[s, s + size)` is the same for every total
/// length `>= s + size`, and a window that runs to the end of the audio needs
/// the end to be known. Nothing is handed out while `available <= max_window`
/// and the audio has not ended, because a total that short is a single window
/// `[0, total)` rather than the first window of the regular plan.
#[derive(Debug, Clone)]
pub struct WindowPlanner {
    /// Longest audio planned as one window.
    max_window: usize,
    /// Regular window length and start-to-start distance.
    size: usize,
    step: usize,
    /// Start of the next regular window.
    next_start: usize,
    /// End of the last window handed out.
    last_end: Option<usize>,
    done: bool,
}

impl WindowPlanner {
    pub fn new(
        sample_rate: u32,
        max_window_s: f64,
        preferred_window_s: f64,
        overlap_s: f64,
    ) -> Self {
        let sr = f64::from(sample_rate);
        let window_s = preferred_window_s.min(max_window_s);
        Self {
            max_window: (max_window_s * sr) as usize,
            size: (window_s * sr) as usize,
            step: ((window_s - overlap_s) * sr) as usize,
            next_start: 0,
            last_end: None,
            done: false,
        }
    }

    /// True once every window was handed out: nothing more will ever come.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// The next window, if it is determined by `available` samples (the number
    /// that exist now) and `finished` (no more will arrive). Call again until it
    /// returns `None`; `available` may only grow between calls, and `finished`
    /// may only go from false to true.
    pub fn next_window(&mut self, available: usize, finished: bool) -> Option<Window> {
        if self.done {
            return None;
        }
        // The last window handed out already reached the end.
        if finished && self.last_end.is_some_and(|end| end >= available) {
            self.done = true;
            return None;
        }
        if !finished && available <= self.max_window {
            return None;
        }
        // Audio of up to one maximum window, or a plan that cannot slide
        // (no window, or no step): one window over everything, once the end is known.
        if self.last_end.is_none()
            && (available <= self.max_window || self.size == 0 || self.step == 0)
        {
            if !finished {
                return None;
            }
            self.done = true;
            return Some(Window {
                start_sample: 0,
                end_sample: available,
            });
        }
        let start = self.next_start;
        let full_end = start.saturating_add(self.size);
        let end = if full_end <= available {
            full_end
        } else if finished && start < available {
            available
        } else {
            self.done = finished;
            return None;
        };
        self.last_end = Some(end);
        self.next_start = start.saturating_add(self.step);
        if finished && end >= available {
            self.done = true;
        }
        Some(Window {
            start_sample: start,
            end_sample: end,
        })
    }
}

/// Shift window-relative tokens onto the global timeline
/// (`start += offset; end = start + duration`).
pub(crate) fn offset_tokens(tokens: &mut [AlignedToken], offset_s: f64) {
    for t in tokens {
        t.start += offset_s;
        t.end = t.start + t.duration;
    }
}

fn overlap_regions<'a>(
    a: &'a [AlignedToken],
    b: &'a [AlignedToken],
    overlap: f64,
) -> (Vec<&'a AlignedToken>, Vec<&'a AlignedToken>) {
    let a_end = a[a.len() - 1].end;
    let b_start = b[0].start;
    (
        a.iter().filter(|t| t.end > b_start - overlap).collect(),
        b.iter().filter(|t| t.start < a_end + overlap).collect(),
    )
}

fn cutoff_merge(a: &[AlignedToken], b: &[AlignedToken]) -> Vec<AlignedToken> {
    let cutoff = (a[a.len() - 1].end + b[0].start) / 2.0;
    a.iter()
        .filter(|t| t.end <= cutoff)
        .chain(b.iter().filter(|t| t.start >= cutoff))
        .cloned()
        .collect()
}

/// Whether `token` continues the word before it: `tokens_to_words` joins every
/// piece without a leading space to the word, punctuation inside it included
/// ("e-post").
fn continues_word(token: &AlignedToken) -> bool {
    !starts_word(token)
}

/// Like [`cutoff_merge`], for windows that share no word piece: `a` runs to the
/// cut and is extended to the end of the word it cuts, so a word is never left
/// half written, and `b` takes over from the cut, no earlier than `a` ends and
/// from the start of a word.
fn word_cutoff_merge(a: &[AlignedToken], b: &[AlignedToken]) -> Vec<AlignedToken> {
    let cutoff = (a[a.len() - 1].end + b[0].start) / 2.0;
    let mut keep = a.iter().take_while(|t| t.end <= cutoff).count();
    // A few pieces make a word; a long run of them is a script without spaces,
    // where there is no word boundary to cut at.
    let mut extended = keep;
    // The cut may fall inside the first piece of a word; that word started
    // before the cut, so it stays with `a` rather than being skipped by both.
    if extended < a.len() && a[extended].start < cutoff && starts_word(&a[extended]) {
        extended += 1;
    }
    while extended < a.len() && continues_word(&a[extended]) {
        extended += 1;
    }
    if extended - keep > MAX_WORD_PIECES {
        return cutoff_merge(a, b);
    }
    keep = extended;
    let a_end = a[..keep].last().map_or(f64::MIN, |t| t.end);
    let from = cutoff.max(a_end);
    let resume: Vec<AlignedToken> = b
        .iter()
        .skip_while(|t| t.start < from || !starts_word(t))
        .cloned()
        .collect();
    // No word boundary left in `b` to resume at (a script without spaces):
    // cutting it all away would drop speech, so cut plainly instead.
    if resume.is_empty() && b.iter().any(|t| t.start >= from) {
        return cutoff_merge(a, b);
    }
    let mut out = a[..keep].to_vec();
    out.extend(resume);
    out
}

fn starts_word(token: &AlignedToken) -> bool {
    token.text.starts_with(' ') || token.text.starts_with('▁')
}

/// The most SentencePiece pieces one word is taken to have.
const MAX_WORD_PIECES: usize = 6;

/// Whether the matched pieces say anything about where two windows line up: at
/// least one is more than punctuation.
fn has_word_anchor<'a>(mut matched: impl Iterator<Item = &'a AlignedToken>) -> bool {
    matched.any(|t| t.text.chars().any(char::is_alphanumeric))
}

fn matches(x: &AlignedToken, y: &AlignedToken, overlap: f64) -> bool {
    x.id == y.id && (x.start - y.start).abs() < overlap / 2.0
}

/// Stitch `a` and `b` along matched index pairs (indices into `a` and `b`).
fn stitch(
    a: &[AlignedToken],
    b: &[AlignedToken],
    idx_a: &[usize],
    idx_b: &[usize],
) -> Vec<AlignedToken> {
    let mut result: Vec<AlignedToken> = a[..idx_a[0]].to_vec();
    for i in 0..idx_a.len() {
        result.push(a[idx_a[i]].clone());
        if i + 1 < idx_a.len() {
            let gap_a = &a[idx_a[i] + 1..idx_a[i + 1]];
            let gap_b = &b[idx_b[i] + 1..idx_b[i + 1]];
            result.extend_from_slice(if gap_b.len() > gap_a.len() {
                gap_b
            } else {
                gap_a
            });
        }
    }
    result.extend_from_slice(&b[idx_b[idx_b.len() - 1] + 1..]);
    result
}

/// `merge_longest_contiguous` from parakeet-mlx. Errors when the longest
/// contiguous matching run is shorter than half the overlap region of `a`.
pub fn merge_longest_contiguous(
    a: &[AlignedToken],
    b: &[AlignedToken],
    overlap_duration: f64,
) -> Result<Vec<AlignedToken>, MergeError> {
    if a.is_empty() || b.is_empty() {
        return Ok(if a.is_empty() { b.to_vec() } else { a.to_vec() });
    }
    if a[a.len() - 1].end <= b[0].start {
        return Ok([a, b].concat());
    }
    let (oa, ob) = overlap_regions(a, b, overlap_duration);
    let enough_pairs = oa.len() / 2;
    if oa.len() < 2 || ob.len() < 2 {
        return Ok(cutoff_merge(a, b));
    }

    let mut best: Vec<(usize, usize)> = Vec::new();
    for i in 0..oa.len() {
        for j in 0..ob.len() {
            if matches(oa[i], ob[j], overlap_duration) {
                let mut current = Vec::new();
                let (mut k, mut l) = (i, j);
                while k < oa.len() && l < ob.len() && matches(oa[k], ob[l], overlap_duration) {
                    current.push((k, l));
                    k += 1;
                    l += 1;
                }
                if current.len() > best.len() {
                    best = current;
                }
            }
        }
    }

    // A run of punctuation alone is not a match (see the LCS merge).
    if best.len() >= enough_pairs && has_word_anchor(best.iter().map(|&(k, _)| oa[k])) {
        // Every reference caller has enough_pairs >= 1 here, so `best` is non-empty.
        let a_start = a.len() - oa.len();
        let idx_a: Vec<usize> = best.iter().map(|p| a_start + p.0).collect();
        let idx_b: Vec<usize> = best.iter().map(|p| p.1).collect();
        Ok(stitch(a, b, &idx_a, &idx_b))
    } else {
        Err(MergeError { enough_pairs })
    }
}

/// `merge_longest_common_subsequence` from parakeet-mlx.
pub fn merge_longest_common_subsequence(
    a: &[AlignedToken],
    b: &[AlignedToken],
    overlap_duration: f64,
) -> Vec<AlignedToken> {
    if a.is_empty() || b.is_empty() {
        return if a.is_empty() { b.to_vec() } else { a.to_vec() };
    }
    if a[a.len() - 1].end <= b[0].start {
        return [a, b].concat();
    }
    let (oa, ob) = overlap_regions(a, b, overlap_duration);
    if oa.len() < 2 || ob.len() < 2 {
        return cutoff_merge(a, b);
    }

    let mut dp = vec![vec![0usize; ob.len() + 1]; oa.len() + 1];
    for i in 1..=oa.len() {
        for j in 1..=ob.len() {
            dp[i][j] = if matches(oa[i - 1], ob[j - 1], overlap_duration) {
                dp[i - 1][j - 1] + 1
            } else {
                dp[i - 1][j].max(dp[i][j - 1])
            };
        }
    }

    let mut pairs = Vec::new();
    let (mut i, mut j) = (oa.len(), ob.len());
    while i > 0 && j > 0 {
        if matches(oa[i - 1], ob[j - 1], overlap_duration) {
            pairs.push((i - 1, j - 1));
            i -= 1;
            j -= 1;
        } else if dp[i - 1][j] > dp[i][j - 1] {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    pairs.reverse();
    if pairs.is_empty() {
        return cutoff_merge(a, b);
    }
    // Punctuation alone proves nothing about where two windows line up: when the
    // windows spell the same speech differently ("femton" against "15"), the
    // commas still match, and stitching on them puts words out of order and
    // repeats them (SAGA-608). With no word piece in common, cut at the middle.
    if !has_word_anchor(pairs.iter().map(|&(i, _)| oa[i])) {
        return word_cutoff_merge(a, b);
    }
    let a_start = a.len() - oa.len();
    let idx_a: Vec<usize> = pairs.iter().map(|p| a_start + p.0).collect();
    let idx_b: Vec<usize> = pairs.iter().map(|p| p.1).collect();
    stitch(a, b, &idx_a, &idx_b)
}

/// Contiguous merge with LCS fallback, as in the reference runner; also
/// reports which strategy produced the result.
pub fn merge_window_traced(
    acc: &[AlignedToken],
    next: &[AlignedToken],
    overlap_duration: f64,
) -> (Vec<AlignedToken>, MergePath) {
    match merge_longest_contiguous(acc, next, overlap_duration) {
        Ok(r) => (r, MergePath::Contiguous),
        Err(_) => (
            merge_longest_common_subsequence(acc, next, overlap_duration),
            MergePath::Lcs,
        ),
    }
}

/// Contiguous merge with LCS fallback (see [`merge_window_traced`]).
pub(crate) fn merge_window(
    acc: &[AlignedToken],
    next: &[AlignedToken],
    overlap_duration: f64,
) -> Vec<AlignedToken> {
    merge_window_traced(acc, next, overlap_duration).0
}

/// A word assembled from SentencePiece tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Word {
    pub word: String,
    pub start: f64,
    pub end: f64,
}

/// Group tokens into words: a token beginning with a space or `▁` starts a new
/// word; empty words are dropped (matches the bench `words_from_tokens`).
pub(crate) fn tokens_to_words(tokens: &[AlignedToken]) -> Vec<Word> {
    let mut words = Vec::new();
    let mut cur: Option<Word> = None;
    for t in tokens {
        if cur.is_none() || t.text.starts_with(' ') || t.text.starts_with('▁') {
            if let Some(w) = cur.take() {
                if !w.word.is_empty() {
                    words.push(w);
                }
            }
            cur = Some(Word {
                word: t.text.trim().trim_start_matches('▁').to_string(),
                start: t.start,
                end: t.end,
            });
        } else if let Some(w) = cur.as_mut() {
            w.word.push_str(&t.text);
            w.end = t.end;
        }
    }
    if let Some(w) = cur {
        if !w.word.is_empty() {
            words.push(w);
        }
    }
    words
}

/// A sentence as produced by `tokens_to_sentences` (default config).
#[derive(Debug, Clone, PartialEq)]
pub struct Sentence {
    pub text: String,
    /// Tokens stably sorted by start time, like the reference.
    pub tokens: Vec<AlignedToken>,
}

fn push_sentence(out: &mut Vec<Sentence>, tokens: Vec<AlignedToken>) {
    let text: String = tokens.iter().map(|t| t.text.as_str()).collect();
    let mut tokens = tokens;
    tokens.sort_by(|x, y| x.start.total_cmp(&y.start));
    out.push(Sentence { text, tokens });
}

/// `tokens_to_sentences` with the default (unlimited) `SentenceConfig`:
/// a sentence ends after a token containing `!`, `?`, `。`, `？`, `！`, or a `.`
/// that is the last token or is followed by a token containing a space.
pub fn tokens_to_sentences(tokens: &[AlignedToken]) -> Vec<Sentence> {
    let mut sentences = Vec::new();
    let mut current: Vec<AlignedToken> = Vec::new();
    for (idx, token) in tokens.iter().enumerate() {
        current.push(token.clone());
        let tx = &token.text;
        let is_punct = tx.contains('!')
            || tx.contains('?')
            || tx.contains('。')
            || tx.contains('？')
            || tx.contains('！')
            || (tx.contains('.')
                && (idx == tokens.len() - 1 || tokens[idx + 1].text.contains(' ')));
        if is_punct {
            push_sentence(&mut sentences, std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        push_sentence(&mut sentences, current);
    }
    sentences
}

/// Final text: concatenated sentence texts, stripped (`sentences_to_result(..).text`).
pub fn tokens_to_text(tokens: &[AlignedToken]) -> String {
    tokens_to_sentences(tokens)
        .iter()
        .map(|s| s.text.as_str())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Merge per-window token streams (already offset to the global timeline, in
/// window order) exactly as the reference runner does.
pub fn merge_all(windows: Vec<Vec<AlignedToken>>, overlap_duration: f64) -> Vec<AlignedToken> {
    let mut acc: Vec<AlignedToken> = Vec::new();
    for w in windows {
        acc = if acc.is_empty() {
            w
        } else {
            merge_window(&acc, &w, overlap_duration)
        };
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tk(id: u32, text: &str, start: f64) -> AlignedToken {
        AlignedToken::new(id, text, start, 0.08)
    }

    fn stream(n: u32) -> Vec<AlignedToken> {
        (0..n)
            .map(|i| tk(i + 1, &format!(" w{i}"), f64::from(i) * 0.1))
            .collect()
    }

    #[test]
    fn plan_single_window() {
        let w = plan_windows(16000 * 10, 16000, 15.0, 2.0);
        assert_eq!(
            w,
            vec![Window {
                start_sample: 0,
                end_sample: 160000
            }]
        );
        assert_eq!(plan_windows(0, 16000, 15.0, 2.0).len(), 1);
    }

    #[test]
    fn plan_multi_window() {
        // 40s, 15s window, 2s overlap => step 13s: starts 0,13,26; 26+15>=40 stops.
        let w = plan_windows(16000 * 40, 16000, 15.0, 2.0);
        let starts: Vec<_> = w.iter().map(|x| x.start_sample).collect();
        assert_eq!(starts, vec![0, 208000, 416000]);
        assert_eq!(w[2].end_sample, 640000);
        // exact fit: 28s => 0,13; 13+15>=28 stops.
        assert_eq!(plan_windows(16000 * 28, 16000, 15.0, 2.0).len(), 2);
    }

    #[test]
    fn plan_invalid_params_single_window() {
        assert_eq!(plan_windows(1000, 16000, 0.0, 0.0).len(), 1);
        assert_eq!(plan_windows(16000 * 40, 16000, 5.0, 5.0).len(), 1);
    }

    #[test]
    fn empty_inputs() {
        let s = stream(3);
        assert_eq!(merge_window(&[], &s, 2.0), s);
        assert_eq!(merge_window(&s, &[], 2.0), s);
        assert!(merge_window(&[], &[], 2.0).is_empty());
    }

    #[test]
    fn no_overlap_concatenates() {
        let a = stream(3);
        let mut b = stream(3);
        offset_tokens(&mut b, 10.0);
        assert_eq!(merge_window(&a, &b, 2.0).len(), 6);
    }

    #[test]
    fn identical_tokens_dedupe() {
        let a = stream(10);
        let merged = merge_window(&a, &a, 2.0);
        assert_eq!(merged, a);
    }

    #[test]
    fn lcs_fallback_when_contiguous_fails() {
        // Alternating matches: longest contiguous run is 1, needs >= 3 of 6.
        let a: Vec<_> = (0..6).map(|i| tk(i + 1, "x", f64::from(i) * 0.1)).collect();
        let b: Vec<_> = (0..6)
            .map(|i| {
                tk(
                    if i % 2 == 0 { i + 1 } else { 100 + i },
                    "y",
                    f64::from(i) * 0.1,
                )
            })
            .collect();
        assert!(merge_longest_contiguous(&a, &b, 2.0).is_err());
        let (_, path) = merge_window_traced(&a, &b, 2.0);
        assert_eq!(path, MergePath::Lcs);
    }

    #[test]
    fn words_and_text() {
        let toks = vec![
            tk(1, " Hej", 0.0),
            tk(2, "san", 0.1),
            tk(3, " du", 0.2),
            tk(4, ".", 0.3),
            tk(5, " Nu", 0.4),
        ];
        let words = tokens_to_words(&toks);
        assert_eq!(words.len(), 3);
        assert_eq!(words[0].word, "Hejsan");
        assert!((words[0].end - 0.18).abs() < 1e-9);
        assert_eq!(words[1].word, "du.");
        assert_eq!(tokens_to_text(&toks), "Hejsan du. Nu");
        assert_eq!(tokens_to_sentences(&toks).len(), 2);
    }

    #[test]
    fn property_exact_overlaps_reconstruct_stream() {
        // Deterministic LCG for varied stream lengths and window geometries.
        let mut seed = 12345u64;
        let mut rnd = |m: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % m
        };
        for _ in 0..200 {
            let n = 60 + rnd(200) as usize;
            let full: Vec<AlignedToken> = (0..n)
                .map(|i| tk(1 + (i as u32 * 7) % 997, &format!(" t{i}"), i as f64 * 0.1))
                .collect();
            let win = 20 + rnd(20) as usize;
            let ov = 6 + rnd(8) as usize;
            let step = win - ov;
            let overlap_s = ov as f64 * 0.1;
            let mut acc: Vec<AlignedToken> = Vec::new();
            let mut s = 0;
            loop {
                let e = (s + win).min(n);
                let w = full[s..e].to_vec();
                acc = if acc.is_empty() {
                    w
                } else {
                    merge_window(&acc, &w, overlap_s + 0.05)
                };
                if e >= n {
                    break;
                }
                s += step;
            }
            assert_eq!(acc, full, "n={n} win={win} ov={ov}");
        }
    }
}

#[cfg(test)]
mod planner_tests {
    use super::*;

    /// xorshift64: deterministic pseudo-random numbers without a dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Drive a planner over `total` samples arriving as `arrivals` (increasing
    /// available counts ending at `total`), calling `next_window` until `None`
    /// after every arrival and once more with `finished`. Returns the windows in
    /// order, plus the `available` each was handed out at.
    fn run(planner: &mut WindowPlanner, total: usize, arrivals: &[usize]) -> Vec<(Window, usize)> {
        let mut out = Vec::new();
        for &available in arrivals {
            while let Some(w) = planner.next_window(available, false) {
                out.push((w, available));
            }
        }
        while let Some(w) = planner.next_window(total, true) {
            out.push((w, total));
        }
        assert!(planner.is_done(), "done once the audio ended");
        out
    }

    /// Increasing arrival counts ending at `total`: random steps, sometimes tiny,
    /// sometimes spanning several windows.
    fn arrivals(total: usize, sr: usize, rng: &mut Rng) -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < total {
            let step = match rng.below(4) {
                0 => 1 + rng.below(3),
                1 => 1 + rng.below(sr / 2 + 1),
                2 => sr + rng.below(sr),
                _ => 1 + rng.below(8 * sr),
            };
            at = (at + step).min(total);
            out.push(at);
        }
        out
    }

    /// (sample rate, max window s, preferred window s, overlap s)
    const CAPS: &[(u32, f64, f64, f64)] = &[
        (16_000, 15.0, 15.0, 2.0),
        (16_000, 10.0, 10.0, 4.0),
        (16_000, 30.0, 15.0, 2.0),
        (16_000, 15.0, 20.0, 2.0),
        (16_000, 15.0, 15.0, 0.0),
        (16_000, 15.0, 15.0, 7.5),
        (16_000, 15.0, 15.0, 15.0), // overlap == window: cannot slide
        (16_000, 15.0, 15.0, 20.0),
        (16_000, 15.0, 0.0, 0.0),
        (100, 15.0, 15.0, 2.0),
        (100, 1.5, 1.2, 0.3),
        (1, 3.0, 3.0, 1.0),
    ];

    #[test]
    fn incremental_plan_equals_the_batch_plan_for_any_arrival_pattern() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut cases = 0usize;
        for &(sr, max_s, pref_s, overlap_s) in CAPS {
            let max_window = (max_s * f64::from(sr)) as usize;
            let mut totals: Vec<usize> = vec![0, 1, 2, max_window.saturating_sub(1), max_window];
            // Around the max window and around the boundaries of the first windows.
            let step = ((pref_s.min(max_s) - overlap_s) * f64::from(sr)) as usize;
            let size = (pref_s.min(max_s) * f64::from(sr)) as usize;
            for k in 0..5 {
                for d in [0usize, 1, 2] {
                    totals.push(max_window + k * step.max(1) + d);
                    totals.push((k * step + size).saturating_sub(d));
                    totals.push(k * step + size + d);
                }
            }
            totals.extend((0..60).map(|_| rng.below(12 * max_window.max(8))));
            for total in totals {
                let want = plan_for_total(total, sr, max_s, pref_s, overlap_s);
                for _ in 0..6 {
                    let arrivals = arrivals(total, (sr as usize).max(1), &mut rng);
                    let mut planner = WindowPlanner::new(sr, max_s, pref_s, overlap_s);
                    let got = run(&mut planner, total, &arrivals);
                    let windows: Vec<Window> = got.iter().map(|(w, _)| *w).collect();
                    assert_eq!(
                        windows, want,
                        "sr {sr} max {max_s} pref {pref_s} overlap {overlap_s} total {total} arrivals {arrivals:?}"
                    );
                    // Nothing before the audio is longer than one maximum window, and
                    // every window is handed out only once all its samples exist.
                    for (w, available) in &got {
                        assert!(w.end_sample <= *available);
                        assert!(*available > max_window || *available == total);
                    }
                    cases += 1;
                }
                // The whole length at once (the batch case).
                let mut planner = WindowPlanner::new(sr, max_s, pref_s, overlap_s);
                let all_at_once = run(&mut planner, total, &[total]);
                assert_eq!(
                    all_at_once.iter().map(|(w, _)| *w).collect::<Vec<_>>(),
                    want
                );
            }
        }
        assert!(cases > 4000, "{cases}");
    }

    /// Totals that exercise a plan: its edges (exact multiples of the step, the
    /// window and the maximum window, and one either side) and random ones.
    fn totals_around(
        sr: u32,
        max_s: f64,
        pref_s: f64,
        overlap_s: f64,
        rng: &mut Rng,
    ) -> Vec<usize> {
        let max_window = (max_s * f64::from(sr)) as usize;
        let size = (pref_s.min(max_s) * f64::from(sr)) as usize;
        let step = ((pref_s.min(max_s) - overlap_s) * f64::from(sr)) as usize;
        let mut totals = vec![0, 1, 2, 3, max_window, size];
        for k in 0..40 {
            for base in [
                k * step.max(1),
                k * step.max(1) + size,
                k * step.max(1) + max_window,
            ] {
                for delta in [-2i64, -1, 0, 1, 2] {
                    if let Some(total) = base.checked_add_signed(delta as isize) {
                        totals.push(total);
                    }
                }
            }
        }
        totals.extend((0..200).map(|_| rng.below(60 * max_window.max(8))));
        totals
    }

    #[test]
    fn the_window_count_formula_equals_the_length_of_the_plan() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut caps = CAPS.to_vec();
        // Windows that skip audio between them (a negative overlap), fractions
        // that truncate, and a one-sample step.
        caps.extend([
            (16_000, 15.0, 15.0, -5.0),
            (16_000, 15.0, 15.0, -0.5),
            (100, 2.0, 2.0, 1.99), // a step of one sample
            (16_000, 15.0, 7.3, 0.7),
            (44_100, 10.0, 9.99, 0.01),
            (7, 2.0, 2.0, 0.9),
        ]);
        let mut checked = 0;
        for &(sr, max_s, pref_s, overlap_s) in &caps {
            for total in totals_around(sr, max_s, pref_s, overlap_s, &mut rng) {
                assert_eq!(
                    count_windows(total, sr, pref_s.min(max_s), overlap_s),
                    plan_windows(total, sr, pref_s.min(max_s), overlap_s).len(),
                    "plan_windows: sr {sr} window {pref_s} overlap {overlap_s} total {total}"
                );
                assert_eq!(
                    count_planned_windows(total, sr, max_s, pref_s, overlap_s),
                    plan_for_total(total, sr, max_s, pref_s, overlap_s).len(),
                    "plan_for_total: sr {sr} max {max_s} pref {pref_s} overlap {overlap_s} total {total}"
                );
                checked += 1;
            }
        }
        assert!(checked > 5_000, "{checked}");
    }

    #[test]
    fn counting_windows_of_an_absurd_length_neither_allocates_nor_overflows() {
        // A header can claim any length. The count is arithmetic, not a plan.
        for total in [usize::MAX, usize::MAX - 1, usize::MAX / 2, 1 << 62] {
            let n = count_planned_windows(total, 16_000, 15.0, 15.0, 2.0);
            let step = 13 * 16_000usize;
            assert_eq!(n, 1 + (total - 15 * 16_000).div_ceil(step), "{total}");
            assert_eq!(count_windows(total, 1, 1e-9, 0.0), 1, "no window to slide");
        }
        assert_eq!(count_windows(usize::MAX, 16_000, 15.0, 15.0), 1);
    }

    #[test]
    fn nothing_is_planned_until_more_than_one_window_exists_or_the_audio_ended() {
        let mut planner = WindowPlanner::new(16_000, 15.0, 15.0, 2.0);
        assert_eq!(planner.next_window(0, false), None);
        assert_eq!(planner.next_window(240_000, false), None, "== max window");
        assert_eq!(
            planner.next_window(240_001, false),
            Some(Window {
                start_sample: 0,
                end_sample: 240_000
            })
        );
        // The second window runs to the end of the audio, which is not known yet.
        assert_eq!(planner.next_window(440_000, false), None);
        assert_eq!(
            planner.next_window(448_000, false),
            Some(Window {
                start_sample: 208_000,
                end_sample: 448_000
            })
        );
        // Audio that ends exactly there has no third window.
        assert_eq!(planner.next_window(448_000, true), None);
        assert!(planner.is_done());
    }

    #[test]
    fn a_short_file_is_one_window_once_it_ended() {
        let mut planner = WindowPlanner::new(16_000, 15.0, 15.0, 2.0);
        assert_eq!(planner.next_window(100_000, false), None);
        assert_eq!(
            planner.next_window(100_000, true),
            Some(Window {
                start_sample: 0,
                end_sample: 100_000
            })
        );
        assert_eq!(planner.next_window(100_000, true), None);
        assert!(planner.is_done());
    }

    #[test]
    fn a_plan_that_cannot_slide_is_one_window_over_everything() {
        // overlap == window: step 0.
        let mut planner = WindowPlanner::new(16_000, 15.0, 15.0, 15.0);
        assert_eq!(planner.next_window(1_000_000, false), None);
        assert_eq!(
            planner.next_window(1_000_000, true),
            Some(Window {
                start_sample: 0,
                end_sample: 1_000_000
            })
        );
        assert_eq!(planner.next_window(1_000_000, true), None);
    }
}

/// SAGA-608: a recording of someone counting, windowed at 30 s with 6 s overlap
/// (real engine-host tokens from a Windows ARM64 run). The first window wrote the
/// numbers as words ("femton"), the second as digits ("1", "5"), so the only
/// tokens the two windows had in common were the commas. The merge paired those
/// commas, stitched the windows at the wrong places and returned words out of
/// order and twice ("17 18 17 20", segments ending before they start).
#[cfg(test)]
mod windows_that_disagree_on_spelling {
    use super::*;

    /// (id, text, start, duration)
    type Row = (u32, &'static str, f64, f64);

    const FIRST: &[Row] = &[
        (275, "▁s", 12.08, 0.16),
        (540, "ju", 12.24, 0.32),
        (7877, ",", 13.2, 0.32),
        (7481, "▁åt", 13.52, 0.24),
        (327, "ta", 13.76, 0.24),
        (7877, ",", 15.12, 0.32),
        (544, "▁ni", 15.44, 0.16),
        (7869, "o", 15.6, 0.24),
        (7877, ",", 16.56, 0.32),
        (280, "▁t", 16.88, 0.16),
        (572, "io", 17.04, 0.24),
        (7877, ",", 18.08, 0.24),
        (460, "▁el", 18.32, 0.24),
        (526, "va", 18.8, 0.32),
        (7877, ",", 19.28, 0.32),
        (3448, "▁tol", 19.6, 0.16),
        (7879, "v", 20.0, 0.24),
        (7877, ",", 20.72, 0.24),
        (640, "▁tr", 20.96, 0.24),
        (861, "ett", 21.2, 0.24),
        (289, "on", 21.44, 0.32),
        (7877, ",", 22.16, 0.24),
        (309, "▁f", 22.4, 0.16),
        (7836, "jort", 22.56, 0.24),
        (289, "on", 22.8, 0.24),
        (7877, ",", 23.36, 0.24),
        (5759, "▁fem", 23.6, 0.16),
        (2414, "ton", 24.0, 0.32),
        (7877, ",", 24.72, 0.32),
        (6481, "▁sex", 25.04, 0.16),
        (2414, "ton", 25.44, 0.32),
        (7877, ",", 26.16, 0.24),
        (3876, "▁sj", 26.4, 0.16),
        (351, "ut", 26.56, 0.24),
        (2414, "ton", 26.8, 0.24),
        (7877, ",", 27.68, 0.24),
        (535, "▁ar", 27.92, 0.16),
        (2414, "ton", 28.32, 0.32),
        (7877, ",", 28.96, 0.24),
        (285, "▁n", 29.2, 0.08),
        (1190, "itt", 29.28, 0.16),
        (289, "on", 29.44, 0.16),
    ];

    /// Window-relative times; the window starts at 24 s.
    const SECOND: &[Row] = &[
        (7863, "▁", 0.08, 0.08),
        (235, "1", 0.16, 0.16),
        (237, "3", 0.32, 0.24),
        (7877, ",", 0.8, 0.24),
        (7863, "▁", 1.04, 0.16),
        (235, "1", 1.2, 0.24),
        (240, "6", 1.44, 0.32),
        (7877, ",", 2.16, 0.24),
        (7863, "▁", 2.4, 0.16),
        (235, "1", 2.56, 0.24),
        (241, "7", 2.8, 0.24),
        (7877, ",", 3.68, 0.32),
        (7863, "▁", 4.0, 0.16),
        (235, "1", 4.16, 0.16),
        (242, "8", 4.32, 0.32),
        (7877, ",", 5.12, 0.24),
        (7863, "▁", 5.36, 0.16),
        (235, "1", 5.52, 0.24),
        (243, "9", 5.76, 0.24),
        (7877, ",", 6.4, 0.24),
        (7863, "▁", 6.64, 0.16),
        (236, "2", 6.8, 0.24),
        (234, "0", 7.04, 0.32),
        (7877, ",", 7.68, 0.24),
        (7863, "▁", 7.92, 0.08),
        (236, "2", 8.0, 0.24),
    ];

    fn tokens(rows: &[Row], offset: f64) -> Vec<AlignedToken> {
        rows.iter()
            .map(|(id, text, start, duration)| {
                AlignedToken::new(*id, text.replace('▁', " "), start + offset, *duration)
            })
            .collect()
    }

    #[test]
    fn nothing_is_repeated_or_out_of_order() {
        let merged = merge_window(&tokens(FIRST, 0.0), &tokens(SECOND, 24.0), 6.0);

        let starts: Vec<f64> = merged.iter().map(|t| t.start).collect();
        assert!(
            starts.windows(2).all(|pair| pair[0] <= pair[1]),
            "tokens are in time order: {starts:?}"
        );
        let words = tokens_to_words(&merged);
        assert!(
            words.iter().all(|word| word.start <= word.end),
            "no word ends before it starts: {words:?}"
        );
        let text: Vec<&str> = words
            .iter()
            .map(|word| word.word.trim_end_matches(','))
            .collect();
        // Each spoken number is there once, in order: from the first window up to
        // the cut, from the second after it (15 and 16 are in the first window).
        assert!(
            text.contains(&"femton") && text.contains(&"sexton"),
            "{text:?}"
        );
        let seventeen = text
            .iter()
            .filter(|w| **w == "sjutton" || **w == "17")
            .count();
        assert_eq!(seventeen, 1, "17 once: {text:?}");
        let at = |w: &str| text.iter().position(|x| *x == w);
        assert!(at("sexton") < at("sjutton"), "{text:?}");
        assert!(at("sjutton") < at("18"), "{text:?}");
        assert!(at("18") < at("19") && at("19") < at("20"), "{text:?}");
    }

    #[test]
    fn a_word_whose_first_piece_straddles_the_cut_is_kept() {
        // Cut at the midpoint 26.0 falls inside " sex" (25.5-26.5).
        let a = vec![
            AlignedToken::new(1, " fem".to_string(), 24.0, 0.5),
            AlignedToken::new(2, "ton".to_string(), 24.5, 0.5),
            AlignedToken::new(3, ",".to_string(), 25.0, 0.2),
            AlignedToken::new(4, " sex".to_string(), 25.5, 1.0),
            AlignedToken::new(5, "ton".to_string(), 26.5, 0.5),
            AlignedToken::new(6, ",".to_string(), 27.0, 0.1),
        ];
        let b = vec![
            AlignedToken::new(7, " 1".to_string(), 25.0, 0.2),
            AlignedToken::new(8, "7".to_string(), 25.2, 0.2),
            AlignedToken::new(9, " 18".to_string(), 30.0, 0.5),
        ];
        let merged = word_cutoff_merge(&a, &b);
        let text = tokens_to_text(&merged);
        assert!(text.contains("sexton"), "{text}");
        assert!(text.contains("18") && !text.contains("17"), "{text}");
    }

    #[test]
    fn a_hyphenated_word_is_not_cut_at_the_hyphen() {
        // Cut falls on the hyphen of " e-post".
        let a = vec![
            AlignedToken::new(1, " fem".to_string(), 24.0, 0.5),
            AlignedToken::new(2, " e".to_string(), 25.0, 0.5),
            AlignedToken::new(3, "-".to_string(), 25.5, 1.0),
            AlignedToken::new(4, "post".to_string(), 26.5, 0.5),
        ];
        let b = vec![
            AlignedToken::new(5, " mejl".to_string(), 25.2, 0.5),
            AlignedToken::new(6, " tack".to_string(), 30.0, 0.5),
        ];
        let text = tokens_to_text(&word_cutoff_merge(&a, &b));
        assert!(text.contains("e-post") && text.contains("tack"), "{text}");
        assert!(!text.contains("mejl"), "{text}");
    }

    #[test]
    fn spaceless_windows_sharing_only_punctuation_lose_nothing() {
        let mk = |rows: &[(&str, f64)]| -> Vec<AlignedToken> {
            rows.iter()
                .enumerate()
                .map(|(i, (t, s))| AlignedToken::new(i as u32, t.to_string(), *s, 1.0))
                .collect()
        };
        let a = mk(&[
            ("私", 24.0),
            ("は", 25.0),
            ("、", 26.0),
            ("学", 27.0),
            ("生", 28.0),
            ("、", 29.0),
        ]);
        let b = mk(&[
            ("わ", 24.0),
            ("た", 25.0),
            ("、", 26.0),
            ("が", 27.0),
            ("く", 28.0),
            ("、", 29.0),
            ("で", 30.0),
            ("す", 31.0),
            ("。", 32.0),
        ]);
        let text = tokens_to_text(&word_cutoff_merge(&a, &b));
        assert!(text.contains("です"), "{text}");
    }
}
