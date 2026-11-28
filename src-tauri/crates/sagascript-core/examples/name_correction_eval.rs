//! Text-level evaluation of `name_matching::correct_names` (SAGA-585).
//! Usage: name_correction_eval PAIRS.jsonl [hypothesis-field] [from-clip] [to-clip]
//! Glossary = capitalised, non-sentence-initial tokens of every reference.
use sagascript_core::transcription::name_matching::correct_names;
use std::collections::BTreeSet;

fn norm(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}
fn ed(a: &[String], b: &[String]) -> usize {
    let mut d: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let prev = d.clone();
        d[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            d[j + 1] = (prev[j + 1] + 1)
                .min(d[j] + 1)
                .min(prev[j] + usize::from(x != y));
        }
    }
    d[b.len()]
}
fn names(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut sentence_start = true;
    for tok in text.split(|c: char| c.is_whitespace() || c == '-') {
        let word: String = tok.chars().filter(|c| c.is_alphabetic()).collect();
        if !sentence_start
            && word.chars().next().is_some_and(char::is_uppercase)
            && word.chars().count() >= 5
        {
            out.push(word);
        }
        sentence_start = tok.ends_with(['.', '!', '?']);
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: name_correction_eval PAIRS.jsonl [field] [from] [to]");
        std::process::exit(2);
    }
    let field = args.get(2).map(String::as_str).unwrap_or("pianissimo");
    let (lo, hi) = (
        args.get(3).and_then(|v| v.parse().ok()).unwrap_or(0usize),
        args.get(4)
            .and_then(|v| v.parse().ok())
            .unwrap_or(usize::MAX),
    );
    let rows: Vec<serde_json::Value> = std::fs::read_to_string(&args[1])
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let mut glossary: BTreeSet<String> = BTreeSet::new();
    for r in &rows {
        glossary.extend(names(r["ref"].as_str().unwrap()));
    }
    let own: Vec<String> = glossary.iter().cloned().collect();
    glossary.extend(
        include_str!("swedish_distractor_names.txt")
            .lines()
            .filter(|l| !l.is_empty() && std::env::var("NAME_EVAL_DISTRACTORS").is_ok())
            .map(String::from),
    );
    let terms: Vec<String> = glossary.into_iter().collect();
    eprintln!("terms: {} (own names {})", terms.len(), own.len());
    let (mut words, mut before, mut after, mut name_before, mut name_after) = (0, 0, 0, 0, 0);
    let (mut fixed, mut broke, mut changed_good, mut changed_bad) = (0, 0, 0, 0);
    for (i, r) in rows.iter().enumerate() {
        if i < lo || i > hi {
            continue;
        }
        let (reference, hyp) = (r["ref"].as_str().unwrap(), r[field].as_str().unwrap());
        let (new, corrections) = correct_names(hyp, &terms);
        let rw = norm(reference);
        words += rw.len();
        let (b, a) = (ed(&rw, &norm(hyp)), ed(&rw, &norm(&new)));
        before += b;
        after += a;
        let ref_names: Vec<String> = names(reference).iter().map(|n| n.to_lowercase()).collect();
        let (nb, na) = (
            ref_names.iter().filter(|n| !norm(hyp).contains(n)).count(),
            ref_names.iter().filter(|n| !norm(&new).contains(n)).count(),
        );
        name_before += nb;
        name_after += na;
        for c in &corrections {
            let good = a < b
                || ref_names.contains(
                    &c.replacement
                        .to_lowercase()
                        .trim_end_matches('s')
                        .to_string(),
                )
                || ref_names.contains(&c.replacement.to_lowercase());
            if good {
                changed_good += 1
            } else {
                changed_bad += 1
            }
            println!(
                "clip {i}: {:?} -> {:?}  [{}]",
                c.original,
                c.replacement,
                if good { "ok" } else { "CHECK" }
            );
        }
        if a < b {
            fixed += 1
        }
        if a > b {
            broke += 1
        }
    }
    println!(
        "field={field} clips={lo}..{} words={words}",
        hi.min(rows.len().saturating_sub(1))
    );
    println!(
        "WER before {:.3}% after {:.3}%",
        100.0 * before as f64 / words as f64,
        100.0 * after as f64 / words as f64
    );
    println!(
        "ref names missing: {name_before} -> {name_after}; clips better {fixed} worse {broke}"
    );
    println!("rewrites plausible {changed_good}, to-check {changed_bad}");
}
