//! Splits identifiers and prose into words, and scores symbols against a query.

use std::collections::HashMap;

use crate::symbol::{Item, Kind, Vis};

type WordId = u32;

/// The searchable words of one symbol, as ids into a `Vocabulary`. All but `name` are sorted.
#[derive(Debug, Clone, Default)]
pub struct SymbolWords {
    /// Lowercase name without underscores.
    squashed: String,
    name: Vec<WordId>,
    path: Vec<WordId>,
    signature: Vec<WordId>,
    doc: Vec<WordId>,
}

#[derive(Debug, Default)]
pub struct Vocabulary {
    ids: HashMap<String, WordId>,
    /// Number of symbols each word appears in.
    counts: Vec<u32>,
    symbols: u32,
}

const NAME: f32 = 10.0;
const PATH: f32 = 4.0;
const SIGNATURE: f32 = 3.0;
const DOC: f32 = 2.0;

impl Vocabulary {
    pub fn add(&mut self, path: &str, item: &Item) -> SymbolWords {
        let name = self.ids(&item.name);
        let parent = path.rsplit_once("::").map_or("", |(p, _)| p);
        let path = self.sorted_ids(parent);
        let mut signature = item.signature.clone();
        for member in &item.members {
            signature.push(' ');
            signature.push_str(&member.name);
        }
        let signature = self.sorted_ids(&signature);
        let doc = self.sorted_ids(&item.doc);
        let mut all: Vec<WordId> = [&name, &path, &signature, &doc]
            .into_iter()
            .flatten()
            .copied()
            .collect();
        all.sort_unstable();
        all.dedup();
        for id in all {
            self.counts[id as usize] += 1;
        }
        self.symbols += 1;
        SymbolWords {
            squashed: squash(&item.name),
            name,
            path,
            signature,
            doc,
        }
    }

    fn ids(&mut self, text: &str) -> Vec<WordId> {
        split(text)
            .map(|word| {
                let next = self.counts.len() as WordId;
                *self.ids.entry(stem(&word)).or_insert_with(|| {
                    self.counts.push(0);
                    next
                })
            })
            .collect()
    }

    fn sorted_ids(&mut self, text: &str) -> Vec<WordId> {
        let mut ids = self.ids(text);
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Rare words say more about what is wanted than common ones.
    fn weight(&self, id: WordId) -> f32 {
        let count = self.counts[id as usize] as f32;
        (1.0 + self.symbols as f32 / (1.0 + count)).ln()
    }
}

pub struct Query {
    squashed: String,
    words: Vec<Option<WordId>>,
    weights: Vec<f32>,
}

/// How well a symbol matches.
pub struct Score {
    pub score: f32,
    /// Every word of the query was found.
    pub complete: bool,
}

impl Query {
    pub fn new(vocabulary: &Vocabulary, text: &str) -> Query {
        let mut stems: Vec<String> = Vec::new();
        for word in split(text) {
            let stem = stem(&word);
            if !stems.contains(&stem) {
                stems.push(stem);
            }
        }
        let meaningful: Vec<String> = stems.iter().filter(|s| !is_stop_word(s)).cloned().collect();
        let stems = if meaningful.is_empty() {
            stems
        } else {
            meaningful
        };
        let words: Vec<Option<WordId>> = stems
            .iter()
            .map(|s| vocabulary.ids.get(s).copied())
            .collect();
        let rarest = (1.0 + vocabulary.symbols as f32).ln();
        let weights = words
            .iter()
            .map(|w| w.map_or(rarest, |w| vocabulary.weight(w)))
            .collect();
        Query {
            squashed: squash(text),
            words,
            weights,
        }
    }

    /// Whether the query is exactly this symbol's name, give or take case and underscores.
    pub fn is_name(&self, words: &SymbolWords) -> bool {
        words.squashed == self.squashed
    }

    pub fn score(&self, words: &SymbolWords, item: &Item) -> Option<Score> {
        if self.squashed.is_empty() {
            return None;
        }
        let name = if self.is_name(words) {
            200.0
        } else if self.squashed.len() < 2 {
            0.0
        } else if words.squashed.starts_with(&self.squashed) {
            90.0
        } else if self.squashed.len() >= 3 && words.squashed.contains(&self.squashed) {
            70.0
        } else {
            0.0
        };
        let (mut sum, mut possible, mut found) = (0.0, 0.0, 0);
        let mut name_hits = 0;
        for (word, weight) in self.words.iter().zip(&self.weights) {
            possible += NAME * weight;
            let Some(word) = word else { continue };
            let mut best = 0.0f32;
            if words.name.contains(word) {
                best = NAME;
                name_hits += 1;
            } else if words.path.binary_search(word).is_ok() {
                best = PATH;
            } else if words.signature.binary_search(word).is_ok() {
                best = SIGNATURE;
            }
            if words.doc.binary_search(word).is_ok() {
                // Agreement between the docs and the code is worth a little extra.
                best = best.max(DOC) + if best > 0.0 { 1.0 } else { 0.0 };
            }
            if best > 0.0 {
                found += 1;
                sum += best * weight;
            }
        }
        if found == 0 && name == 0.0 {
            return None;
        }
        let complete = found == self.words.len() || name > 0.0;
        let coverage = found as f32 / self.words.len().max(1) as f32;
        let mut score = name + 60.0 * coverage * sum / possible.max(f32::EPSILON);
        // Of two names containing the words, the one with little else in it is closer.
        score += 15.0 * name_hits as f32 / words.name.len().max(self.words.len()).max(1) as f32;
        score += match item.kind {
            Kind::Struct | Kind::Enum | Kind::Trait | Kind::Union => 4.0,
            Kind::Fn | Kind::Macro | Kind::Type => 2.0,
            Kind::Const | Kind::Static | Kind::Mod => 0.0,
        };
        if item.vis == Vis::Public {
            score += 4.0;
        }
        if item.doc.is_empty() {
            score -= 1.0;
        }
        Some(Score { score, complete })
    }
}

/// Lowercase words of an identifier or sentence: `HTTPServer_v2 runs` gives
/// `http`, `server`, `v2`, `runs`.
pub fn split(text: &str) -> impl Iterator<Item = String> {
    let mut words = Vec::new();
    for run in text.split(|c: char| !c.is_alphanumeric()) {
        let chars: Vec<char> = run.chars().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let lower_to_upper = !chars[i - 1].is_uppercase() && chars[i].is_uppercase();
            // The `S` of `HTTPServer`.
            let acronym_end = chars[i - 1].is_uppercase()
                && chars[i].is_uppercase()
                && chars.get(i + 1).is_some_and(|c| c.is_lowercase());
            if lower_to_upper || acronym_end {
                words.push(chars[start..i].iter().collect::<String>().to_lowercase());
                start = i;
            }
        }
        if start < chars.len() {
            words.push(chars[start..].iter().collect::<String>().to_lowercase());
        }
    }
    words.into_iter()
}

pub fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Crude stemming, so that `parse`, `parses`, `parser` and `parsing` meet.
fn stem(word: &str) -> String {
    for suffix in ["ing", "ers", "er", "ed", "es", "s", "e"] {
        if let Some(rest) = word.strip_suffix(suffix)
            && rest.chars().count() >= 3
            && !(suffix == "s" && rest.ends_with('s'))
        {
            // `spawn` + `ning`, `run` + `ning`
            let mut chars = rest.chars().rev();
            let (last, before) = (chars.next(), chars.next());
            if matches!(suffix, "ing" | "er" | "ers" | "ed")
                && last == before
                && last.is_some_and(|c| !matches!(c, 's' | 'l' | 'a' | 'e' | 'i' | 'o' | 'u'))
                && rest.chars().count() >= 4
            {
                return rest[..rest.len() - last.map_or(0, char::len_utf8)].to_string();
            }
            return rest.to_string();
        }
    }
    word.to_string()
}

fn is_stop_word(stem: &str) -> bool {
    matches!(
        stem,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "by"
            | "do"
            | "does"
            | "for"
            | "from"
            | "how"
            | "in"
            | "into"
            | "is"
            | "it"
            | "of"
            | "on"
            | "or"
            | "that"
            | "the"
            | "thing"
            | "this"
            | "to"
            | "what"
            | "when"
            | "wher"
            | "where"
            | "which"
            | "with"
            | "code"
            | "function"
    )
}

/// Edit distance, giving up above `max`.
pub fn distance(a: &str, b: &str, max: usize) -> Option<usize> {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { diagonal } else { diagonal + 1 };
            diagonal = row[j + 1];
            row[j + 1] = cost.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row.last().copied().filter(|d| *d <= max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        split(text).collect()
    }

    #[test]
    fn splits_identifiers() {
        assert_eq!(words("spawn_blocking"), ["spawn", "blocking"]);
        assert_eq!(words("HTTPServer"), ["http", "server"]);
        assert_eq!(words("JoinHandle<R>"), ["join", "handle", "r"]);
        assert_eq!(words("MAX_SIZE"), ["max", "size"]);
        assert_eq!(words("utf8Text"), ["utf8", "text"]);
    }

    #[test]
    fn stems_meet() {
        for word in ["parse", "parser", "parsers", "parsing", "parsed", "parses"] {
            assert_eq!(stem(word), "pars", "{word}");
        }
        assert_eq!(stem("running"), stem("run"));
        assert_eq!(stem("class"), "class");
    }

    #[test]
    fn distance_is_bounded() {
        assert_eq!(distance("spwan", "spawn", 2), Some(2));
        assert_eq!(distance("lock", "unlock", 1), None);
    }
}
