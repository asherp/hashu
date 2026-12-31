//! Random worker names for rented rigs, e.g. `mrr-accio-lumos`.
//!
//! A name is a prefix, then a word of one part of speech and a word of
//! another from one Glossia word list: today the spells (latin/hp), a verb
//! then a noun. When every pair is in use a number is added
//! (`mrr-accio-lumos-2`). Only words of plain lowercase a–z are used, so the
//! names are safe in MRR and Stratum worker names.
//!
//! Shared by the rental dry run (`crate::autorent`) and the "Name workers by
//! rental" button. To change list, change [`SPELLS`].

use std::collections::HashSet;
use std::sync::OnceLock;

use glossia::Pos;
use rand::seq::SliceRandom;

/// Which Glossia list a name is drawn from, and in what order.
#[derive(Clone, Copy, Debug)]
pub struct Scheme {
    pub language: &'static str,
    pub wordlist: &'static str,
    pub first: Pos,
    pub second: Pos,
}

/// The spells: a verb then a noun (`accio-lumos`).
pub const SPELLS: Scheme = Scheme {
    language: "latin",
    wordlist: "hp",
    first: Pos::V,
    second: Pos::N,
};

/// The two word columns of a scheme.
#[derive(Debug, Default)]
pub struct Words {
    pub first: Vec<String>,
    pub second: Vec<String>,
}

impl Words {
    pub fn load(s: Scheme) -> Self {
        let pos =
            glossia::build_pos_mapping_for_wordlist(s.language, s.wordlist).unwrap_or_default();
        let column = |want: Pos| {
            let mut v: Vec<String> = pos
                .iter()
                .filter(|(w, p)| plain(w) && p.contains(&want))
                .map(|(w, _)| w.clone())
                .collect();
            v.sort();
            v
        };
        Self {
            first: column(s.first),
            second: column(s.second),
        }
    }

    /// Pairs of different words.
    pub fn pairs(&self) -> usize {
        let both = self
            .first
            .iter()
            .filter(|w| self.second.contains(w))
            .count();
        self.first.len() * self.second.len() - both
    }

    /// `<prefix>-<first>-<second>` not in `taken`; once every pair is taken,
    /// the same with `-2`, `-3`… on the end.
    pub fn pick(&self, prefix: &str, taken: &HashSet<String>) -> String {
        let mut rng = rand::thread_rng();
        let mut pairs: Vec<(&String, &String)> = self
            .first
            .iter()
            .flat_map(|a| self.second.iter().map(move |b| (a, b)))
            .filter(|(a, b)| a != b)
            .collect();
        pairs.shuffle(&mut rng);
        for n in 1u32.. {
            let suffix = if n == 1 {
                String::new()
            } else {
                format!("-{n}")
            };
            for (a, b) in &pairs {
                let name = format!("{prefix}-{a}-{b}{suffix}");
                if !taken.contains(&name) {
                    return name;
                }
            }
            if pairs.is_empty() {
                let name = format!("{prefix}-{n}");
                if !taken.contains(&name) {
                    return name;
                }
            }
        }
        unreachable!()
    }
}

/// Lowercase ASCII letters only.
pub fn plain(w: &str) -> bool {
    !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase())
}

fn spells() -> &'static Words {
    static W: OnceLock<Words> = OnceLock::new();
    W.get_or_init(|| Words::load(SPELLS))
}

/// A spell name with `prefix`, not in `taken`: `mrr-accio-lumos`.
pub fn pick(prefix: &str, taken: &HashSet<String>) -> String {
    spells().pick(prefix, taken)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spells_are_verbs_then_nouns() {
        let w = spells();
        assert!(w.first.len() >= 30, "{:?}", w.first);
        assert!(w.second.len() >= 20, "{:?}", w.second);
        assert!(w.first.contains(&"accio".to_string()));
        assert!(w.second.contains(&"aguamenti".to_string()));
        assert!(w.pairs() > 800, "{}", w.pairs());
        let n = pick("mrr", &HashSet::new());
        let parts: Vec<&str> = n.split('-').collect();
        assert_eq!(parts.len(), 3, "{n}");
        assert_eq!(parts[0], "mrr");
        assert!(w.first.iter().any(|x| x == parts[1]), "{n}");
        assert!(w.second.iter().any(|x| x == parts[2]), "{n}");
    }

    #[test]
    fn numbers_once_every_pair_is_taken() {
        let w = Words {
            first: vec!["accio".into(), "lumos".into()],
            second: vec!["lumos".into(), "nox".into()],
        };
        assert_eq!(w.pairs(), 3);
        let mut taken = HashSet::new();
        for _ in 0..3 {
            let n = w.pick("mrr", &taken);
            assert!(!n.ends_with("-2"), "{n}");
            assert!(taken.insert(n));
        }
        assert!(!taken.contains("mrr-lumos-lumos"));
        let n = w.pick("mrr", &taken);
        assert!(n.ends_with("-2"), "{n}");
    }

    #[test]
    fn an_empty_list_falls_back_to_numbers() {
        let w = Words::default();
        let mut taken = HashSet::new();
        assert_eq!(w.pick("mrr", &taken), "mrr-1");
        taken.insert("mrr-1".to_string());
        assert_eq!(w.pick("mrr", &taken), "mrr-2");
    }

    #[test]
    fn plain_is_lowercase_letters() {
        assert!(plain("expelliarmus"));
        assert!(!plain(""));
        assert!(!plain("Lumos"));
        assert!(!plain("größe"));
        assert!(!plain("a-b"));
    }
}
