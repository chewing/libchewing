//! Decode WordLattice to ranked hypotheses

use std::{
    collections::{BTreeSet, BinaryHeap},
    iter,
};

use crate::{
    conversion::{
        Candidate, OrderedF64, Span,
        word_lattice::{Edge, Lattice},
    },
    dictionary::{CompositeEntry, WordId},
    lm::static_lm::StaticLm,
    user::UserHistory,
};

/// Converts word lattice to possible sentence hypotheses.
///
/// The current algorithm runs with complexity O(L·E·K) where *L* is
/// the length of the sentence, *E* is the number of words in the lattice,
/// *K* is the number of returned results.
#[derive(Clone, Debug)]
pub struct Decoder {
    /// Bigram and unigram language model.
    pub lm: StaticLm,
    /// Bigram to unigram back-off weight.
    ///
    /// [`Decoder::LAMBDA`] can be used as the default.
    ///
    /// Valid lambda should be between 0.1 and 0.9. Values outside of that
    /// range will ruin the decoding accuracy.
    pub lambda: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct DecoderCtx<'a> {
    pub hist: &'a UserHistory,
}

/// A possible sentence output.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Hypothesis {
    /// Candidate word or string in input order.
    pub candidates: Vec<Candidate>,
    /// Cost calculated from probabilities. Lower is better.
    pub cost: f64,
}

impl Decoder {
    /// Default bigram to unigram back-off weight
    pub const LAMBDA: f64 = 0.8;

    /// Decodes the word lattice and returns the n-best hypotheses.
    ///
    /// # Parameters
    ///
    /// - `lattice`: a word lattice
    /// - `n`: decode the n-best hypotheses
    ///
    /// # Returns
    ///
    /// A list of [`Hypothesis`] sorted from most likely to least likely.
    pub fn decoden(&self, ctx: DecoderCtx<'_>, mut lattice: Lattice, n: u8) -> Vec<Hypothesis> {
        if lattice.edges.is_empty() {
            return vec![Hypothesis::default()];
        }

        // Prune
        const KEEP_PER_SPAN: usize = 20;
        for es in lattice.edges.iter_mut() {
            if es.len() <= KEEP_PER_SPAN {
                continue;
            }
            let mut ranked: Vec<_> = es
                .iter()
                .map(|e| {
                    (
                        e.end,
                        OrderedF64(self.cost_fun(ctx, &Candidate::unknown(), &e.cand)),
                        e.clone(),
                    )
                })
                .collect();
            // group by span end, cheapest-first within each span
            ranked.sort_by_key(|&(end, cost, _)| (end, cost));

            es.clear();
            for group in ranked.chunk_by(|a, b| a.0 == b.0) {
                es.extend(group.iter().take(KEEP_PER_SPAN).map(|(_, _, e)| e.clone()));
            }
        }

        let paths = find_k_paths(n, &lattice, |w1, w2| self.cost_fun(ctx, w1, w2));
        paths
    }
    /// Rank the candidate list using the decoder's cost function.
    ///
    /// # Returns
    ///
    /// Candidates sorted from most likely to least likely.
    pub fn rank(
        &self,
        ctx: DecoderCtx<'_>,
        prevs: Vec<CompositeEntry>,
        nexts: Vec<CompositeEntry>,
        candidates: Vec<CompositeEntry>,
    ) -> Vec<CompositeEntry> {
        let unknown = CompositeEntry {
            wid: WordId::UNKNOWN,
            ..Default::default()
        };
        let span = Span::default();
        let mut ranked = Vec::with_capacity(prevs.len() * nexts.len() * candidates.len());
        for cand in &candidates {
            let cand_cand = &cand.to_candidate(span);
            for prev in prevs.iter().chain(iter::once(&unknown)) {
                let prev_cand = &prev.to_candidate(span);
                for next in nexts.iter().chain(iter::once(&unknown)) {
                    let next_cand = &next.to_candidate(span);
                    let cost = self.cost_fun(ctx, prev_cand, cand_cand)
                        + self.cost_fun(ctx, cand_cand, next_cand);
                    ranked.push((OrderedF64(cost), cand));
                }
            }
        }
        let mut seen = BTreeSet::new();
        ranked.sort_by_key(|(cost, _)| *cost);
        ranked
            .into_iter()
            .filter(|(_, w)| {
                if seen.contains(&w.wid) {
                    false
                } else {
                    seen.insert(w.wid);
                    true
                }
            })
            .map(|(_, w)| w.clone())
            .collect()
    }
    fn cost_fun(&self, ctx: DecoderCtx<'_>, w1: &Candidate, w2: &Candidate) -> f64 {
        let (wid1, wid2) = (w1.wid, w2.wid);
        let (hist_prob, user_pref) = (w2.hist_prob, w2.user_pref);
        // Linear interpolation base unigram and history unigram
        let p_uni = log10_sum_exp(
            LOG10_LAMBDA_BASE_UNIGRAM.algebraic_add(self.lm.unigram(wid2)),
            LOG10_LAMBDA_HIST_UNIGRAM.algebraic_add(hist_prob),
        );
        let p_bi = log10_sum_exp(
            LOG10_LAMBDA_BASE_BIGRAM.algebraic_add(self.lm.bigram(wid1, wid2)),
            LOG10_LAMBDA_HIST_BIGRAM.algebraic_add(ctx.hist.bigram(wid1, wid2)),
        );
        // Linear interpolation unigram and bigram
        let bigram_weight = self.lambda.log10();
        let unigram_weight = 1.0f64.algebraic_sub(self.lambda).log10();
        let mixed = log10_sum_exp(
            bigram_weight.algebraic_add(p_bi),
            unigram_weight.algebraic_add(p_uni),
        );
        let cost = -mixed;
        // If there is any user pref and >= 0, shift it by base, otherwise keep 0
        let raw_user_pref = match user_pref {
            Some(raw) if raw >= 0 => raw + 20,
            Some(raw) => raw,
            None => 0,
        };
        let manual_gain = (raw_user_pref as f64).algebraic_div(100.0);
        let corr_bonus = correction_bonus(w1, w2, cost);
        cost.algebraic_sub(
            MANUAL_BOOST_FACTOR
                .algebraic_mul(w2.src.len().max(1) as f64)
                .algebraic_mul(manual_gain),
        )
        .algebraic_sub(corr_bonus)
    }
}

#[inline]
fn correction_bonus(w1: &Candidate, w2: &Candidate, cost: f64) -> f64 {
    let mut bonus = 0.0;
    if w2.corr.lefts.contains(&w1.wid) {
        bonus = EXACT_BONUS.algebraic_mul(w2.src.len().max(1) as f64);
    } else if w1.corr.rights.contains(&w2.wid) {
        bonus = EXACT_BONUS.algebraic_mul(w1.src.len().max(1) as f64);
    } else if w2.corr.global {
        bonus = GLOBAL_BONUS.algebraic_mul(w2.src.len().max(1) as f64);
    }
    if bonus > 0.0 {
        bonus = bonus.max(cost);
    }
    bonus
}

const MANUAL_BOOST_FACTOR: f64 = 5.0;
const LOG10_LAMBDA_HIST_UNIGRAM: f64 = -0.221849;
const LOG10_LAMBDA_BASE_UNIGRAM: f64 = -0.30103;
const LOG10_LAMBDA_HIST_BIGRAM: f64 = -0.221849;
const LOG10_LAMBDA_BASE_BIGRAM: f64 = -0.30103;
const EXACT_BONUS: f64 = 10.0;
const GLOBAL_BONUS: f64 = 5.0;

#[inline(always)]
fn log10_sum_exp(a: f64, b: f64) -> f64 {
    let hi = a.max(b);
    let lo = a.min(b);
    10f64
        .powf(lo.algebraic_sub(hi))
        .algebraic_add(1.0)
        .log10()
        .algebraic_add(hi)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct KEntry {
    cost: OrderedF64,
    tid: usize,
}

/// k-best Viterbi over the state space `(position, last surface)`.
///
/// R. Schwartz and Y. . -L. Chow, "The N-best algorithms: an efficient
/// and exact procedure for finding the N most likely sentence
/// hypotheses," International Conference on Acoustics, Speech, and
/// Signal Processing, Albuquerque, NM, USA, 1990, pp. 81-84 vol.1, doi:
/// 10.1109/ICASSP.1990.115542. keywords: {Natural languages;Acoustic
/// beams;Speech},
fn find_k_paths<F>(k: u8, lattice: &Lattice, cost_fn: F) -> Vec<Hypothesis>
where
    F: Fn(&Candidate, &Candidate) -> f64,
{
    let len = lattice.len;
    let keep = k as usize;

    let mut trails: Vec<(usize, &Edge)> = vec![];
    // layers[p]: up to k-best (cost, tid) prefixes ending at p with a surface.
    let mut layers: Vec<Vec<(Candidate, BinaryHeap<KEntry>)>> = vec![vec![]; len + 1];

    // TODO: avoid using beginning of sentence marker for now because the correction
    // module causes bad decoding quality.
    let beg = Edge::beginning();
    trails.push((0, &beg));
    layers[0].push((
        Candidate::unknown(),
        BinaryHeap::from([KEntry {
            cost: OrderedF64(0.0),
            tid: 0,
        }]),
    ));

    for p in 0..len {
        let layer = std::mem::take(&mut layers[p]);
        for (prev, entries) in layer {
            for e in &lattice.edges[p] {
                let cost = cost_fn(&prev, &e.cand);
                let keep_list = get_keep_list(&mut layers[e.end as usize], &e.cand);
                for ent in &entries {
                    insert_keep_k(
                        keep_list,
                        OrderedF64(ent.cost.0 + cost),
                        ent.tid,
                        e,
                        &mut trails,
                        keep,
                    );
                }
            }
        }
    }

    let end = Candidate::end();
    let mut finals: Vec<KEntry> = layers[len]
        .iter()
        .flat_map(|(_, es)| es.iter().copied())
        .collect();

    // Close the path with EOS.
    // NB: Only do this if the lattice is one word long. User
    // has reported that for longer sentence it produces unexpected selection.
    if lattice.len < 2 {
        for e in &mut finals {
            if e.tid != 0 {
                let last = &trails[e.tid].1.cand;
                e.cost = OrderedF64(e.cost.0 + cost_fn(last, &end));
            }
        }
    }

    finals.sort_by_key(|e| e.cost);
    finals
        .into_iter()
        .take(keep)
        .map(|e| Hypothesis {
            candidates: reconstruct(&trails, e.tid),
            cost: e.cost.0,
        })
        .collect()
}

fn get_keep_list<'a>(
    layer: &'a mut Vec<(Candidate, BinaryHeap<KEntry>)>,
    surface: &Candidate,
) -> &'a mut BinaryHeap<KEntry> {
    if let Some(i) = layer.iter().position(|(s, _)| s.wid == surface.wid) {
        &mut layer[i].1
    } else {
        layer.push((surface.clone(), BinaryHeap::new()));
        let last = layer.len() - 1;
        &mut layer[last].1
    }
}

fn insert_keep_k<'e>(
    keep_list: &mut BinaryHeap<KEntry>,
    cost: OrderedF64,
    parent_tid: usize,
    e: &'e Edge,
    trails: &mut Vec<(usize, &'e Edge)>,
    keep: usize,
) {
    if keep == 0 {
        return;
    }
    if keep_list.len() == keep && keep_list.peek().is_some_and(|k| k.cost <= cost) {
        return;
    }
    let tid = trails.len();
    trails.push((parent_tid, e));
    keep_list.push(KEntry { cost, tid });
    while keep_list.len() > keep {
        keep_list.pop();
    }
}

fn reconstruct(trails: &[(usize, &Edge)], tid: usize) -> Vec<Candidate> {
    let mut index = tid;
    let mut acc = Vec::with_capacity(64);
    while let Some((tid, edge)) = trails.get(index) {
        acc.push(edge.cand.clone());
        index = *tid;
        if index == 0 {
            break;
        }
    }
    acc.reverse();
    acc
}

#[cfg(test)]
mod test {
    use crate::{
        conversion::{
            Candidate, Hypothesis, Lattice, Span, decoder::find_k_paths, word_lattice::Edge,
        },
        dictionary::WordId,
        user::corrections::CorrectionMarks,
    };

    fn word(wid: u32) -> Candidate {
        Candidate {
            wid: WordId(wid),
            hist_prob: 0.0,
            corr: CorrectionMarks::default(),
            user_pref: None,
            src: Span::default(),
        }
    }

    fn simple_cost(_c1: &Candidate, c2: &Candidate) -> f64 {
        if c2.wid == WordId::BOS || c2.wid == WordId::EOS {
            0.0
        } else {
            1.0
        }
    }

    #[test]
    fn simple_shortest_path() {
        let lattice = Lattice {
            len: 2,
            edges: vec![
                vec![
                    Edge {
                        end: 1,
                        cand: word(1),
                    },
                    Edge {
                        end: 2,
                        cand: word(3),
                    },
                ],
                vec![Edge {
                    end: 2,
                    cand: word(2),
                }],
            ],
        };

        assert_eq!(
            vec![Hypothesis {
                candidates: vec![word(3),],
                cost: 1.0
            }],
            find_k_paths(1, &lattice, simple_cost)
        );
    }

    fn multiple_cost(_c1: &Candidate, c2: &Candidate) -> f64 {
        if c2.wid == WordId::BOS || c2.wid == WordId::EOS {
            0.0
        } else {
            c2.wid.0 as f64
        }
    }

    #[test]
    fn multi_edge_shortest_path() {
        let lattice = Lattice {
            len: 2,
            edges: vec![
                vec![
                    Edge {
                        end: 1,
                        cand: word(1),
                    },
                    Edge {
                        end: 1,
                        cand: word(4),
                    },
                    Edge {
                        end: 2,
                        cand: word(5),
                    },
                ],
                vec![Edge {
                    end: 2,
                    cand: word(2),
                }],
            ],
        };

        assert_eq!(
            vec![Hypothesis {
                candidates: vec![word(1), word(2),],
                cost: 3.0
            }],
            find_k_paths(1, &lattice, multiple_cost)
        );
    }

    #[test]
    fn decode_empty_lattice() {
        let lattice = Lattice {
            len: 0,
            edges: vec![],
        };

        assert_eq!(
            vec![Hypothesis {
                candidates: vec![Candidate {
                    wid: WordId::UNKNOWN,
                    ..Default::default()
                },],
                cost: 0.0
            }],
            find_k_paths(1, &lattice, |_, _| 1.0)
        );
    }
}
