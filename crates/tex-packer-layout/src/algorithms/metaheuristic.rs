use alloc::vec;
use alloc::vec::Vec;

use super::rectpack2d::RectPack2D;
use super::skyline::{SkylineMode, SkylinePacker};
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
            (self.next_u64() as usize) % upper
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
    let mut remaining: Vec<usize> = order.to_vec();
    let mut start_offset = 0usize;
    let mut rejected: Vec<usize> = Vec::with_capacity(remaining.len());
    let mut pages: Vec<Vec<RawPlacement>> = Vec::new();
    let min_item_area = items.iter().map(|i| i.grid_area()).min().unwrap_or(1);
    let min_item_side = items.iter().map(|i| i.min_side()).min().unwrap_or(1);

    while start_offset < remaining.len() {
        if let Some(cap) = max_pages
            && pages.len() >= cap as usize
        {
            return None;
        }
        let active = &remaining[start_offset..];

        // O(1) exclusive-page fast path: if item 0 leaves less than `min_item_side` on both axes,
        // no second item can fit alongside it.
        let first_idx = active[0];
        let first_item = &items[first_idx];
        let exclusive_upright = first_item.rw <= gw
            && first_item.rh <= gh
            && (gw - first_item.rw) < min_item_side
            && (gh - first_item.rh) < min_item_side;
        if exclusive_upright {
            pages.push(vec![RawPlacement {
                work_idx: first_idx,
                gx: 0,
                gy: 0,
                gw: first_item.rw,
                gh: first_item.rh,
                rotated: false,
            }]);
            start_offset += 1;
            continue;
        }

        rejected.clear();
        let mut placements = Vec::new();
        let mut stopped_at = active.len();
        if use_skyline {
            let mut engine = SkylinePacker::new(gw, gh, SkylineMode::Fitness, false);
            for (pos, &idx) in active.iter().enumerate() {
                if engine.is_full() || engine.remaining_area() < min_item_area {
                    stopped_at = pos;
                    break;
                }
                if let Some(p) = engine.try_place(&items[idx], idx) {
                    placements.push(p);
                } else {
                    rejected.push(idx);
                }
            }
        } else {
            let mut engine = RectPack2D::new(gw, gh);
            for (pos, &idx) in active.iter().enumerate() {
                if engine.is_full() || engine.remaining_area() < min_item_area {
                    stopped_at = pos;
                    break;
                }
                if let Some(p) = engine.try_place(&items[idx], idx) {
                    placements.push(p);
                } else {
                    rejected.push(idx);
                }
            }
        }

        if placements.is_empty() {
            return None;
        }
        pages.push(placements);
        if rejected.is_empty() {
            start_offset += stopped_at;
        } else {
            if stopped_at < active.len() {
                rejected.extend_from_slice(&active[stopped_at..]);
            }
            core::mem::swap(&mut remaining, &mut rejected);
            start_offset = 0;
        }
    }
    Some(pages)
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

type BatchWinner<K> = Option<(K, usize, Vec<usize>, Vec<Vec<RawPlacement>>)>;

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
                    Some((key, *iter, perm.clone(), pages))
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
                    winner = Some((key, *iter, perm.clone(), pages));
                }
            }
            winner
        };

        if let Some((key, _, perm, pages)) = batch_winner
            && best.as_ref().is_none_or(|(bk, _)| key < *bk)
        {
            elite_perm = Some(perm);
            best = Some((key, pages));
        }

        done += batch_len;
    }

    best
}
