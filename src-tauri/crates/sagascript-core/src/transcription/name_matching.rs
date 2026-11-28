//! Deterministic repair of misheard personal names against the user's own
//! dictionary (SAGA-585). No model and no network: a Swedish-aware phonetic key
//! plus a Damerau-Levenshtein distance on the keys, behind guards that keep
//! ordinary words out of reach:
//!
//! - only dictionary terms that start with an uppercase letter are targets;
//! - the transcript word (or the first of a 2–3 word split) must start with an
//!   uppercase letter and not open the text, so a lowercase word is never edited;
//! - a capitalised word whose lowercase form also occurs in the text is an
//!   ordinary word and is left alone;
//! - a word that already is a term is never touched, and a match must beat the
//!   runner-up term, so two close terms fail closed.

use crate::glossary::{squash_key, squash_windows};

/// Shortest squashed form a fuzzy match may start from or end at.
const MIN_LEN: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameCorrection {
    pub start: usize,
    pub end: usize,
    pub original: String,
    pub replacement: String,
}

/// Swedish-aware phonetic key. Vowels are kept (merged in groups), consonant
/// clusters that sound alike collapse to one symbol, doubles collapse.
pub fn phonetic_key(word: &str) -> String {
    let lower: Vec<char> = squash_key(word)
        .chars()
        .map(|c| match c {
            'é' | 'è' | 'ë' => 'e',
            'ü' => 'y',
            'à' | 'á' | 'â' => 'a',
            other => other,
        })
        .collect();
    let at = |i: usize| lower.get(i).copied();
    let is_front = |c: Option<char>| matches!(c, Some('e' | 'i' | 'y' | 'ä' | 'ö'));
    let mut out = String::new();
    let mut i = 0;
    while i < lower.len() {
        let c = lower[i];
        let rest = |s: &str| {
            s.chars()
                .enumerate()
                .all(|(k, ch)| lower.get(i + k) == Some(&ch))
        };
        let (symbol, advance) = if rest("sch") || rest("skj") || rest("stj") {
            ('ʃ', 3)
        } else if rest("chr") {
            ('k', 2) // Christer, Christoffer
        } else if rest("sj")
            || rest("sh")
            || rest("ch")
            || rest("tj")
            || rest("kj")
            || (c == 's' && at(i + 1) == Some('k') && is_front(at(i + 2)))
        {
            ('ʃ', 2)
        } else if rest("ph") {
            ('f', 2)
        } else if rest("ck") || rest("kh") || rest("qu") {
            ('k', 2)
        } else if rest("th") || rest("dt") {
            ('t', 2)
        } else if c == 'c' {
            (if is_front(at(i + 1)) { 's' } else { 'k' }, 1)
        } else if c == 'h' && out.chars().last().is_some_and(|p| !is_vowel_key(p)) {
            // `h` after a consonant is silent in names (Thomas, Sachin).
            ('\0', 1)
        } else {
            (
                match c {
                    'w' => 'v',
                    'z' => 's',
                    'q' => 'k',
                    'j' | 'y' => 'i',
                    'å' | 'u' => 'o',
                    'ä' => 'e',
                    other => other,
                },
                1,
            )
        };
        if symbol != '\0' && !out.ends_with(symbol) {
            out.push(symbol);
        }
        i += advance;
    }
    out
}

fn is_vowel_key(c: char) -> bool {
    matches!(c, 'a' | 'e' | 'i' | 'o' | 'ö')
}

/// Optimal-string-alignment (restricted Damerau-Levenshtein) distance.
fn distance(a: &[char], b: &[char]) -> usize {
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[n][m]
}

struct Term<'a> {
    text: &'a str,
    squash: Vec<char>,
    key: Vec<char>,
}

/// Cost of matching a squashed window to a term, or `None` when too far.
fn match_cost(window: &str, term: &Term, words: usize) -> Option<(usize, usize)> {
    let squash: Vec<char> = window.chars().collect();
    if squash.len() < MIN_LEN {
        return None;
    }
    let key: Vec<char> = phonetic_key(window).chars().collect();
    if key.first() != term.key.first() {
        return None;
    }
    let raw = distance(&squash, &term.squash);
    // Hongkong / Hongkongs: an inflection is the same name, not a misheard one.
    if raw == 1 && squash.len().abs_diff(term.squash.len()) == 1 {
        let (long, short) = if squash.len() > term.squash.len() {
            (&squash, &term.squash)
        } else {
            (&term.squash, &squash)
        };
        if long.last() == Some(&'s') && long[..long.len() - 1] == short[..] {
            return None;
        }
    }
    let key_distance = distance(&key, &term.key);
    let allowed = if words > 1 {
        // A split must sound exactly like the term (Men Doza, Jeline Ek).
        key_distance == 0 && raw <= 3
    } else if key_distance == 0 {
        raw <= 3
    } else if squash.len() >= 9 {
        key_distance <= 2
    } else if squash.len() >= 7 {
        key_distance <= 1
    } else {
        false // 5–6 letters: only an exact phonetic match is safe enough
    };
    allowed.then_some((key_distance, raw))
}

/// Whether the word at byte `start` opens the text or a sentence.
fn opens_sentence(text: &str, start: usize) -> bool {
    text[..start]
        .trim_end_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '(' | '[' | '«' | '»' | '“' | '”' | '–' | '—'
                )
        })
        .chars()
        .last()
        .is_none_or(|c| matches!(c, '.' | '!' | '?' | ':'))
}

fn starts_upper(word: &str) -> bool {
    word.chars().next().is_some_and(char::is_uppercase)
}

/// Repairs capitalised words and 2–3 word splits of `text` that sound like a
/// term of `terms`. Returns the new text and the applied corrections.
pub fn correct_names(text: &str, terms: &[String]) -> (String, Vec<NameCorrection>) {
    correct_names_in_context(text, terms, text)
}

/// Like [`correct_names`], for one segment of a larger transcript: `context`
/// is the whole transcript, so a lowercase occurrence in another segment still
/// protects the word. A segment start counts as a sentence start (conservative).
pub fn correct_names_in_context(
    text: &str,
    terms: &[String],
    context: &str,
) -> (String, Vec<NameCorrection>) {
    let mut seen = std::collections::HashSet::new();
    let targets: Vec<Term> = terms
        .iter()
        .filter(|t| seen.insert(t.as_str()))
        .filter(|t| starts_upper(t) && t.chars().all(char::is_alphabetic))
        .map(|t| Term {
            text: t,
            squash: squash_key(t).chars().collect(),
            key: phonetic_key(t).chars().collect(),
        })
        .filter(|t| t.squash.len() >= MIN_LEN)
        .collect();
    if targets.is_empty() {
        return (text.to_string(), Vec::new());
    }
    let term_keys: std::collections::HashSet<String> =
        terms.iter().map(|t| squash_key(t)).collect();
    let is_exact_term = |word: &str| term_keys.contains(&squash_key(word));
    let lower_words: std::collections::HashSet<String> = context
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && w.chars().next().is_some_and(char::is_lowercase))
        .map(str::to_string)
        .collect();
    // A whole-word lowercase occurrence of the same (joined) word.
    let lowercase_elsewhere = |key: &str| lower_words.contains(key);

    let mut candidates: Vec<(usize, usize, usize, usize, String)> = Vec::new();
    for window in squash_windows(text, 3) {
        let first = &text[window.words[0].0..window.words[0].1];
        if opens_sentence(text, window.start) || !starts_upper(first) {
            continue;
        }
        // A split is two or three names' worth of capitals (Men Doza), so a
        // lowercase word is never swallowed (Carl son til Eva).
        if window.words.len() > 1
            && window
                .words
                .iter()
                .any(|(s, e)| !starts_upper(&text[*s..*e]))
        {
            continue;
        }
        // A hyphen is deliberate in Swedish compounds (Super-G): never joined.
        if text[window.start..window.end].contains('-') {
            continue;
        }
        if lowercase_elsewhere(&window.key) {
            continue;
        }
        if window
            .words
            .iter()
            .any(|(s, e)| is_exact_term(&text[*s..*e]))
        {
            continue;
        }
        // Plain match, then the genitive form (Martellis -> Martelli + s).
        let last_word = window.words[window.words.len() - 1];
        let mut options: Vec<(String, &str)> = vec![(window.key.clone(), "")];
        if let Some(stem) = text[last_word.0..last_word.1].strip_suffix(['s', 'S']) {
            if !stem.is_empty() {
                let mut key = window.key.clone();
                key.pop();
                options.push((key, "s"));
            }
        }
        // Every option competes on cost; the genitive wins a tie, so that
        // `Martelis` becomes `Martellis` and not `Martelli`.
        let mut best_option: Option<(usize, usize, String)> = None;
        for (key, suffix) in options.into_iter().rev() {
            let mut scored: Vec<(usize, usize, &Term)> = targets
                .iter()
                .filter_map(|t| match_cost(&key, t, window.words.len()).map(|(k, r)| (k, r, t)))
                .collect();
            scored.sort_by_key(|(k, r, _)| (*k, *r));
            let Some((k, r, best)) = scored.first().copied() else {
                continue;
            };
            if scored
                .get(1)
                .is_some_and(|(k2, r2, _)| (*k2, *r2) == (k, r))
            {
                continue;
            }
            let replacement = format!("{}{}", best.text, suffix);
            if best_option
                .as_ref()
                .is_none_or(|(bk, br, _)| (k, r) < (*bk, *br))
            {
                best_option = Some((k, r, replacement));
            }
        }
        if let Some((k, r, replacement)) = best_option {
            if replacement != text[window.start..window.end] {
                candidates.push((k, r, window.start, window.end, replacement));
            }
        }
    }
    // Cheapest first, then wider; keep the disjoint ones.
    candidates.sort_by(|a, b| {
        (a.0, a.1, std::cmp::Reverse(a.3 - a.2)).cmp(&(b.0, b.1, std::cmp::Reverse(b.3 - b.2)))
    });
    let mut chosen: Vec<&(usize, usize, usize, usize, String)> = Vec::new();
    for c in &candidates {
        if chosen.iter().all(|o| c.3 <= o.2 || c.2 >= o.3) {
            chosen.push(c);
        }
    }
    chosen.sort_by_key(|c| c.2);
    let mut out = String::with_capacity(text.len());
    let mut corrections = Vec::new();
    let mut cursor = 0;
    for c in chosen {
        out.push_str(&text[cursor..c.2]);
        out.push_str(&c.4);
        corrections.push(NameCorrection {
            start: c.2,
            end: c.3,
            original: text[c.2..c.3].to_string(),
            replacement: c.4.clone(),
        });
        cursor = c.3;
    }
    out.push_str(&text[cursor..]);
    (out, corrections)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(list: &[&str]) -> Vec<String> {
        list.iter().map(|t| t.to_string()).collect()
    }

    fn fix(text: &str, list: &[&str]) -> String {
        correct_names(text, &terms(list)).0
    }

    #[test]
    fn repairs_a_misspelled_name() {
        assert_eq!(
            fix("Jag pratade med Karlson igår.", &["Carlsson"]),
            "Jag pratade med Carlsson igår."
        );
        assert_eq!(
            fix("Vi fick mail av Kristofer idag.", &["Christoffer"]),
            "Vi fick mail av Christoffer idag."
        );
    }

    #[test]
    fn repairs_a_split_name_and_keeps_the_genitive() {
        assert_eq!(
            fix("Det var Men Doza som sa det.", &["Mendoza"]),
            "Det var Mendoza som sa det."
        );
        assert_eq!(
            fix("Det var Martellis bil.", &["Martelli"]),
            "Det var Martellis bil."
        );
        assert_eq!(
            fix("Det var Martelis bil.", &["Martelli"]),
            "Det var Martellis bil."
        );
    }

    #[test]
    fn leaves_ordinary_words_alone() {
        let names = &["Carlsson"];
        // Each guard on a word that would otherwise match.
        assert_eq!(fix("han sa karlson idag.", names), "han sa karlson idag."); // lowercase
        assert_eq!(fix("Karlson kom idag.", names), "Karlson kom idag."); // opens the text
        assert_eq!(fix(" Karlson kom idag.", names), " Karlson kom idag."); // after whitespace
        assert_eq!(
            fix("Det var bra. Karlson kom.", names),
            "Det var bra. Karlson kom."
        ); // sentence start
        assert_eq!(
            fix("Vi ser Karlson och karlson.", names),
            "Vi ser Karlson och karlson."
        ); // also lowercase
        assert_eq!(
            fix("Vi mötte Carl son till Eva.", &["Carlsson"]),
            "Vi mötte Carl son till Eva."
        );
        // A capitalised ordinary word one letter off a short term.
        assert_eq!(
            fix("Vi ser Vissa saker.", &["Villa"]),
            "Vi ser Vissa saker."
        );
    }

    #[test]
    fn exact_terms_inflections_and_ambiguity_are_untouched() {
        assert_eq!(
            fix("Vi såg Hongkong igår.", &["Hongkongs"]),
            "Vi såg Hongkong igår."
        );
        assert_eq!(
            fix("Vi såg Karlsson igår.", &["Karlsson", "Carlsson"]),
            "Vi såg Karlsson igår."
        );
        // Two equally close terms: fail closed.
        assert_eq!(
            fix("Vi såg Berglind igår.", &["Berglund", "Bergland"]),
            "Vi såg Berglind igår."
        );
        // Hyphen is deliberate.
        assert_eq!(
            fix("Det är Super-G idag.", &["SuperG"]),
            "Det är Super-G idag."
        );
    }

    #[test]
    fn genitive_suffix_is_lowercase() {
        assert_eq!(
            fix("Det var HONGKONGS bil.", &["Hongkong"]),
            "Det var Hongkongs bil."
        );
        assert_eq!(
            fix("Det var Hongkongs bil.", &["Hongkong"]),
            "Det var Hongkongs bil."
        );
    }

    #[test]
    fn duplicate_terms_and_lowercase_splits_and_quotes() {
        assert_eq!(
            fix("Jag såg Karlson idag.", &["Carlsson", "Carlsson"]),
            "Jag såg Carlsson idag."
        );
        assert_eq!(
            fix("Vi har sett Men Doza och mendoza.", &["Mendoza"]),
            "Vi har sett Men Doza och mendoza."
        );
        assert_eq!(
            fix("Han sa: \"Karlson kom.\"", &["Carlsson"]),
            "Han sa: \"Karlson kom.\""
        );
    }

    #[test]
    fn context_lowercase_protects_across_segments() {
        let t = terms(&["Carlsson"]);
        let (text, _) =
            correct_names_in_context("Vi såg Karlson idag.", &t, "Vi såg Karlson idag. karlson");
        assert_eq!(text, "Vi såg Karlson idag.");
    }

    #[test]
    fn lowercase_terms_are_not_targets() {
        assert_eq!(fix("Se Worktre nu.", &["worktree"]), "Se Worktre nu.");
    }

    #[test]
    fn reports_spans_of_the_original_text() {
        let (text, applied) =
            correct_names("Hej Karlson och Mendåso.", &terms(&["Carlsson", "Mendoza"]));
        assert_eq!(text, "Hej Carlsson och Mendoza.");
        assert_eq!(applied.len(), 2);
        assert_eq!(
            &"Hej Karlson och Mendåso."[applied[0].start..applied[0].end],
            "Karlson"
        );
    }

    #[test]
    fn phonetic_key_merges_swedish_spellings() {
        assert_eq!(phonetic_key("Sjöberg"), phonetic_key("Schöberg"));
        assert_eq!(phonetic_key("Carlsson"), phonetic_key("Karlson"));
        assert_ne!(phonetic_key("Maria"), phonetic_key("Marit"));
    }
}
