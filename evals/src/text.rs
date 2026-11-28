//! Local text similarity: TF-IDF vectors and their cosine. No network and no model call, and
//! every map is ordered, so the same texts always give the same numbers.

use std::collections::BTreeMap;

/// Lowercased runs of `[a-z0-9_]`, each followed by its `_`-separated parts when it has any.
/// Tokens shorter than two characters or made only of digits are dropped.
pub fn tokens(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut out = Vec::new();
    for word in lower
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        .filter(|w| !w.is_empty())
    {
        push_token(&mut out, word);
        if word.contains('_') {
            for part in word.split('_') {
                push_token(&mut out, part);
            }
        }
    }
    out
}

fn push_token(out: &mut Vec<String>, token: &str) {
    if token.len() >= 2 && !token.chars().all(|c| c.is_ascii_digit()) {
        out.push(token.to_string());
    }
}

/// A text's L2-normalised TF-IDF weights.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TextVector(BTreeMap<String, f64>);

/// Document frequencies of a set of texts, for weighting terms in new ones.
#[derive(Debug, Clone, PartialEq)]
pub struct Corpus {
    documents: usize,
    document_frequency: BTreeMap<String, usize>,
}

impl Corpus {
    pub fn new(documents: &[&str]) -> Corpus {
        let mut document_frequency: BTreeMap<String, usize> = BTreeMap::new();
        for doc in documents {
            let mut seen = tokens(doc);
            seen.sort();
            seen.dedup();
            for term in seen {
                *document_frequency.entry(term).or_default() += 1;
            }
        }
        Corpus {
            documents: documents.len(),
            document_frequency,
        }
    }

    /// `(1 + ln count) × (ln((1 + N) / (1 + df)) + 1)` per known term, L2-normalised. Terms the
    /// corpus has never seen are ignored.
    pub fn vector(&self, text: &str) -> TextVector {
        let mut counts: BTreeMap<String, u32> = BTreeMap::new();
        for term in tokens(text) {
            *counts.entry(term).or_default() += 1;
        }
        let n = self.documents as f64;
        let mut weights: BTreeMap<String, f64> = counts
            .into_iter()
            .filter_map(|(term, count)| {
                let df = *self.document_frequency.get(&term)? as f64;
                let idf = ((1.0 + n) / (1.0 + df)).ln() + 1.0;
                Some((term, (1.0 + f64::from(count).ln()) * idf))
            })
            .collect();
        let norm = weights.values().map(|w| w * w).sum::<f64>().sqrt();
        if norm > 0.0 {
            weights.values_mut().for_each(|w| *w /= norm);
        }
        TextVector(weights)
    }
}

/// The dot product of two normalised vectors; 0 when either is empty.
pub fn cosine(a: &TextVector, b: &TextVector) -> f64 {
    a.0.iter()
        .filter_map(|(term, wa)| Some(wa * b.0.get(term)?))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus() -> Corpus {
        Corpus::new(&["fix retry bug", "fix parser bug"])
    }

    #[test]
    fn tokens_split_paths_and_snake_case() {
        assert_eq!(
            tokens("src/llm_router/mod.rs"),
            ["src", "llm_router", "llm", "router", "mod", "rs"]
        );
        assert_eq!(tokens("Fix bug #12 in a_b"), ["fix", "bug", "in", "a_b"]);
    }

    #[test]
    fn identical_texts_have_cosine_one_disjoint_zero() {
        let c = corpus();
        let doc = c.vector("fix retry bug");
        assert!((cosine(&doc, &doc) - 1.0).abs() < 1e-9);
        assert_eq!(cosine(&c.vector("retry"), &c.vector("parser")), 0.0);
        assert_eq!(cosine(&c.vector(""), &doc), 0.0);
    }

    #[test]
    fn rarer_terms_weigh_more() {
        let c = corpus();
        let first = c.vector("fix retry bug");
        let second = c.vector("fix parser bug");
        assert!((cosine(&first, &second) - 0.5031).abs() < 1e-4);
        assert!((cosine(&c.vector("retry"), &first) - 0.7049).abs() < 1e-4);
    }

    #[test]
    fn terms_outside_the_corpus_are_ignored() {
        let c = corpus();
        assert_eq!(c.vector("fix zebra"), c.vector("fix"));
    }
}
