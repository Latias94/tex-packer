use alloc::vec::Vec;

use super::search::{Strategy, run_strategy};
use super::{RawPlacement, WorkItem};

/// Minimal deterministic `no_std` SplitMix64 PRNG (zero external dependencies).
#[derive(Debug, Clone, Copy)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    #[inline]
    const fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[inline]
    fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            0
        } else {
            // Compute modulo in u64 before narrowing so 32-bit (wasm32) and 64-bit targets
            // produce bit-identical sequences for the same seed.
            (self.next_u64() % (upper as u64)) as usize
        }
    }
}

/// Decodes an ordered permutation into multi-page raw placements using fast `RectPack2D`
/// or `SkylineFitness` with O(1) prefix advancement for exclusive/full-page items.
pub(crate) fn decode_sequence_multipage(
    items: &[WorkItem],
    order: &[usize],
    gw: u32,
    gh: u32,
    use_skyline: bool,
    max_pages: Option<u32>,
) -> Option<Vec<Vec<RawPlacement>>> {
    let strategy = if use_skyline {
        Strategy::SkylineFitness
    } else {
        Strategy::RectPack2D
    };
    run_strategy(items, order, gw, gh, strategy, max_pages)
}

pub(crate) struct SequenceSearchConfig {
    pub(crate) gw: u32,
    pub(crate) gh: u32,
    pub(crate) iterations: u32,
    pub(crate) seed: u64,
    pub(crate) max_pages: Option<u32>,
}

/// Bounded generational batch size for streaming deterministic ILS (limits peak RAM and enables parallel batches).
const ILS_BATCH_SIZE: usize = 16;

type BatchWinner<K> = Option<(K, usize, Vec<Vec<RawPlacement>>)>;

fn mutate_permutation(
    base: &[usize],
    items: &[WorkItem],
    mode: u32,
    rng: &mut SplitMix64,
) -> Vec<usize> {
    let mut perm = base.to_vec();
    let n = perm.len();
    match mode % 4 {
        0 => {
            // Local neighborhood swaps (1..=4 swaps).
            let swaps = 1 + rng.gen_range(4);
            for _ in 0..swaps {
                let a = rng.gen_range(n);
                let b = rng.gen_range(n);
                perm.swap(a, b);
            }
        }
        1 => {
            // Biased Random-Key style jittered sort around current rank.
            let mut keyed: Vec<(i64, usize)> = perm
                .iter()
                .enumerate()
                .map(|(rank, &idx)| {
                    let jitter = (rng.next_u64() % 17) as i64 - 8;
                    ((rank as i64) * 2 + jitter, idx)
                })
                .collect();
            keyed.sort_unstable_by_key(|&(k, idx)| (k, items[idx].id));
            perm = keyed.into_iter().map(|(_, idx)| idx).collect();
        }
        2 => {
            // Sub-segment shift (moves a small cluster earlier to break packing bottlenecks).
            let len = (1 + rng.gen_range((n / 4).clamp(1, 8))).min(n);
            let from = rng.gen_range(n - len + 1);
            let chunk: Vec<usize> = perm.drain(from..from + len).collect();
            let to = rng.gen_range(perm.len() + 1);
            perm.splice(to..to, chunk);
        }
        _ => {
            // Bounded window swap favoring large/medium items near the front.
            let window = (n / 2).max(2);
            let swaps = 2 + rng.gen_range(5);
            for _ in 0..swaps {
                let a = rng.gen_range(window);
                let b = rng.gen_range(n);
                perm.swap(a, b);
            }
        }
    }
    perm
}

/// Deterministic fixed-seed generational Iterated Local Search (ILS) sequence optimizer.
///
/// Processes bounded batches (`ILS_BATCH_SIZE`) so memory stays `O(batch * N)` even for large
/// iteration budgets, feeds the best incumbent elite sequence back into subsequent batches
/// (genuine iterative intensification + base-order diversification), and reduces each batch in
/// fixed deterministic index order so outputs are bit-identical across thread counts.
pub(crate) fn optimize_sequences<F, K>(
    items: &[WorkItem],
    base_orders: &[Vec<usize>],
    cfg: SequenceSearchConfig,
    score_pages: F,
) -> Option<(K, Vec<Vec<RawPlacement>>)>
where
    F: Fn(&[Vec<RawPlacement>]) -> Option<K> + Sync,
    K: Ord + Copy + Send,
{
    let SequenceSearchConfig {
        gw,
        gh,
        iterations,
        seed,
        max_pages,
    } = cfg;
    if iterations == 0 || items.len() < 2 || base_orders.is_empty() {
        return None;
    }

    let mut rng = SplitMix64::new(seed);
    let mut elite_perm: Option<Vec<usize>> = None;
    let mut best: Option<(K, Vec<Vec<RawPlacement>>)> = None;

    let total = iterations as usize;
    let mut done = 0usize;
    let mut batch_buf: Vec<(usize, Vec<usize>, bool)> = Vec::with_capacity(ILS_BATCH_SIZE);

    while done < total {
        let batch_len = (total - done).min(ILS_BATCH_SIZE);
        batch_buf.clear();

        for local_idx in 0..batch_len {
            let iter = done + local_idx;
            // Intensify around the best elite permutation on odd steps once an incumbent exists,
            // while diversifying across base orders on even steps.
            let parent: &[usize] = if let Some(ref elite) = elite_perm
                && (local_idx & 1) == 1
            {
                elite.as_slice()
            } else {
                base_orders[iter % base_orders.len()].as_slice()
            };
            // Decouple mutation operator mode from base-order index via RNG draw.
            let op_mode = (rng.next_u64() & 3) as u32;
            let perm = mutate_permutation(parent, items, op_mode, &mut rng);
            let use_skyline = (iter & 1) == 1;
            batch_buf.push((iter, perm, use_skyline));
        }

        // Evaluate this bounded batch deterministically (keeping only best result in the batch).
        #[cfg(feature = "parallel")]
        let batch_winner: BatchWinner<K> = {
            use rayon::prelude::*;
            batch_buf
                .par_iter()
                .filter_map(|(iter, perm, use_skyline)| {
                    let pages =
                        decode_sequence_multipage(items, perm, gw, gh, *use_skyline, max_pages)?;
                    let key = score_pages(&pages)?;
                    Some((key, *iter, pages))
                })
                .reduce_with(|a, b| if (a.0, a.1) <= (b.0, b.1) { a } else { b })
        };

        #[cfg(not(feature = "parallel"))]
        let batch_winner: BatchWinner<K> = {
            let mut winner: BatchWinner<K> = None;
            for (iter, perm, use_skyline) in &batch_buf {
                if let Some(pages) =
                    decode_sequence_multipage(items, perm, gw, gh, *use_skyline, max_pages)
                    && let Some(key) = score_pages(&pages)
                    && winner
                        .as_ref()
                        .is_none_or(|(wk, wi, ..)| (key, *iter) < (*wk, *wi))
                {
                    winner = Some((key, *iter, pages));
                }
            }
            winner
        };

        if let Some((key, iter, pages)) = batch_winner
            && best.as_ref().is_none_or(|(bk, _)| key < *bk)
        {
            elite_perm = Some(core::mem::take(&mut batch_buf[iter - done].1));
            best = Some((key, pages));
        }

        done += batch_len;
    }

    best
}
