//! Word lattice represents many possible intepretations of the phonetic input.

use bstr::ByteSlice;
use log::trace;

use crate::{
    conversion::{Candidate, Composition, Gap, Span, Symbol},
    dictionary::{CompositeDict, LookupStrategy, StringTable},
    user::corrections::CorrectionMarks,
    zhuyin::{Syllable, SyllableVec},
};

/// Word lattice contains different word sequences discovered from input.
#[derive(Debug)]
pub struct Lattice {
    pub(crate) len: usize,
    pub(crate) edges: Vec<Vec<Edge>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Edge {
    pub(crate) end: u8,
    pub(crate) cand: Candidate,
}

impl Edge {
    pub(crate) fn beginning() -> Self {
        Edge {
            end: 0,
            cand: Candidate::unknown(),
        }
    }
}

impl Lattice {
    /// Builds a word lattice from any string, instead of phonetic input.
    ///
    /// # Parameters
    ///
    /// - `find_words`: A closure that maps a sub-string to a [`WordId`](crate::dictionary::WordId)
    pub fn from_str(s: &str, st: &mut StringTable) -> Lattice {
        // Cache char indexes
        let mut chars_vec: Vec<usize> = s.as_bytes().grapheme_indices().map(|ci| ci.0).collect();
        // Add end of string offset
        chars_vec.push(s.len());
        // Number of chars
        let len = chars_vec.len() - 1;

        let mut edges = vec![vec![]; len];
        for start in 0..len {
            let max_end = usize::min(start + SyllableVec::MAX_LEN, len);
            for end in (start + 1)..=max_end {
                let s_start = chars_vec[start];
                let s_end = chars_vec[end];
                let substr = &s[s_start..s_end];
                if let Some(wid) = st.get_wid(substr) {
                    edges[start].push(Edge {
                        end: end as u8,
                        cand: Candidate {
                            wid,
                            hist_prob: f64::NEG_INFINITY,
                            corr: CorrectionMarks::default(),
                            user_pref: None,
                            src: Span { start, end },
                        },
                    });
                } else if (end - start) == 1 {
                    edges[start].push(Edge {
                        end: end as u8,
                        cand: Candidate {
                            wid: st.intern(substr),
                            hist_prob: f64::NEG_INFINITY,
                            corr: CorrectionMarks::default(),
                            user_pref: None,
                            src: Span { start, end },
                        },
                    });
                }
            }
        }
        Lattice { len, edges }
    }
}

/// Builds word lattice from a composition.
#[derive(Debug, Clone)]
pub struct LatticeBuilder {
    pub strategy: LookupStrategy,
}

impl LatticeBuilder {
    /// Finds all possible words sequences from a composition then creates a word lattice.
    pub fn build_lattice(
        &self,
        st: &StringTable,
        dict: &CompositeDict,
        com: &Composition,
    ) -> Lattice {
        let len = com.len();
        let mut edges = vec![vec![]; len];
        for start in 0..com.symbols.len() {
            let max_end = usize::min(start + SyllableVec::MAX_LEN, com.symbols.len());
            for end in (start + 1)..=max_end {
                for cand in self.find_words(st, dict, start, &com.symbols[start..end], com) {
                    edges[start].push(Edge {
                        end: end as u8,
                        cand,
                    });
                }
            }
        }
        Lattice { len, edges }
    }

    fn find_words(
        &self,
        st: &StringTable,
        dict: &CompositeDict,
        start: usize,
        symbols: &[Symbol],
        com: &Composition,
    ) -> Vec<Candidate> {
        if symbols.len() == 1
            && let Some(sym) = symbols[0].to_char()
            && let Some(wid) = st.get_wid(&sym)
        {
            return vec![Candidate {
                wid,
                hist_prob: f64::NEG_INFINITY,
                corr: CorrectionMarks::default(),
                user_pref: None,
                src: Span {
                    start,
                    end: start + 1,
                },
            }];
        }

        let end = start + symbols.len();

        for i in (start..end).skip(1) {
            if let Some(Gap::Break) = com.gap(i) {
                // There exists a break point that forbids connecting these
                // syllables.
                trace!("No viable words for {:?} due to break point", symbols);
                return vec![];
            }
        }

        for selection in &com.selections {
            if selection.start == start && selection.end == end {
                return vec![Candidate {
                    wid: selection.wid,
                    hist_prob: f64::NEG_INFINITY,
                    corr: CorrectionMarks::default(),
                    user_pref: None,
                    src: Span { start, end },
                }];
            }
            if selection.intersect_range(start, end) {
                // There's a conflicting partial intersecting selection.
                trace!(
                    "No viable word for {:?} due to conflicting user selection {:?}",
                    symbols, selection
                );
                return vec![];
            }
        }

        if symbols.iter().any(|sym| sym.is_char()) {
            return vec![];
        }

        let syllables: Vec<Syllable> = symbols
            .iter()
            .map(|s| s.to_syllable().unwrap_or_default())
            .collect();

        let span = Span { start, end };

        dict.lookup(&syllables, self.strategy)
            .iter()
            .map(|w| w.to_candidate(span))
            .collect()
    }
}
