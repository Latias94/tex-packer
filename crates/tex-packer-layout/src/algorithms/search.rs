use alloc::collections::BTreeSet;
use alloc::vec;
use alloc::vec::Vec;

use super::beam::pack_filtered_beam_search;
use super::maxrects::{MaxRectsPacker, MaxRectsRule, pack_global_best_maxrects};
use super::metaheuristic::{SequenceSearchConfig, optimize_sequences};
use super::rectpack2d::RectPack2D;
use super::skyline::{SkylineMode, SkylinePacker, pack_global_skyline_fitness};
use super::{RawPlacement, SortOrder, WorkItem, sorted_indices};
use crate::error::{LayoutError, Result};
use crate::geometry::{Extent, Orientation, ValidatedSpacing};
use crate::options::{LayoutItem, LayoutOptions, Objective, RotationPolicy, Search};
use crate::plan::{LayoutPlan, Placement};

type MaterializedPages = Vec<(Extent, Vec<RawPlacement>)>;
type ScoredPages = (ScoreKey, MaterializedPages);
type BestCandidate = (ScoreKey, usize, MaterializedPages);

/// Runs deterministic offline 2D rectangle layout under the given options.
pub fn pack(items: &[LayoutItem], options: &LayoutOptions) -> Result<LayoutPlan> {
    if items.is_empty() {
        return Err(LayoutError::EmptyInput);
    }

    let spacing = options.spacing.validate()?;
    let max_valid_page = options.page.max_valid_size()?;
    let Some((max_gw, max_gh)) = spacing.usable_grid(max_valid_page) else {
        return Err(LayoutError::InvalidPageConstraint {
            reason: "spacing border/alignment leaves zero usable area in largest legal page",
        });
    };

    // Validate unique item IDs and upfront fit into the largest legal page.
    let mut seen_ids = BTreeSet::new();
    let mut work_items = Vec::with_capacity(items.len());
    let mut total_reserved_px_area = 0u128;
    let mut min_page_w = 1u32;
    let mut min_page_h = 1u32;

    for item in items {
        if !seen_ids.insert(item.id) {
            return Err(LayoutError::DuplicateItemId { id: item.id });
        }
        let allow_rot = matches!(options.rotation, RotationPolicy::Allowed) && item.allow_rotation;
        let Some((rw, rh)) = spacing.reserve_grid(item.size) else {
            return Err(LayoutError::ItemTooLarge {
                id: item.id,
                width: item.size.width(),
                height: item.size.height(),
                max_width: max_valid_page.width(),
                max_height: max_valid_page.height(),
            });
        };

        let fits_upright = rw <= max_gw && rh <= max_gh;
        let fits_rotated = allow_rot && rh <= max_gw && rw <= max_gh;
        if !fits_upright && !fits_rotated {
            return Err(LayoutError::ItemTooLarge {
                id: item.id,
                width: item.size.width(),
                height: item.size.height(),
                max_width: max_valid_page.width(),
                max_height: max_valid_page.height(),
            });
        }

        let res_w_px = rw as u128 * spacing.align as u128;
        let res_h_px = rh as u128 * spacing.align as u128;
        total_reserved_px_area += res_w_px * res_h_px;

        // Track minimal single-item page bounds (accounting for rotation if allowed).
        let (item_min_w, item_min_h) = if allow_rot {
            let s = rw.min(rh);
            (s, s)
        } else {
            (rw, rh)
        };
        let req_w = spacing
            .origin_offset
            .saturating_add(item_min_w.saturating_mul(spacing.align))
            .saturating_add(spacing.border);
        let req_h = spacing
            .origin_offset
            .saturating_add(item_min_h.saturating_mul(spacing.align))
            .saturating_add(spacing.border);
        min_page_w = min_page_w.max(req_w);
        min_page_h = min_page_h.max(req_h);

        work_items.push(WorkItem {
            id: item.id,
            content_size: item.size,
            rw,
            rh,
            allow_rot,
        });
    }

    if let Some(0) = options.max_pages {
        return Err(LayoutError::PageLimitExceeded {
            max_pages: 0,
            placed: 0,
            total: work_items.len(),
        });
    }

    // Build discrete candidate target page sizes (non-monotonic-safe: always includes `max_valid_page`).
    let single_page_plausible = total_reserved_px_area <= max_valid_page.area();
    let candidate_sizes = match (options.search, single_page_plausible) {
        (Search::Fast, _) => vec![max_valid_page],
        (Search::Balanced, true) => options.page.candidate_page_sizes(
            min_page_w,
            min_page_h,
            total_reserved_px_area,
            false,
        )?,
        (Search::Thorough | Search::Insane { .. }, true) => options.page.candidate_page_sizes(
            min_page_w,
            min_page_h,
            total_reserved_px_area,
            true,
        )?,
        (_, false) => vec![max_valid_page],
    };

    // Build strictly nested deterministic candidate portfolio:
    // Fast ⊂ Balanced ⊂ Thorough ⊂ Insane.
    let jobs = build_portfolio_jobs(options.search, &candidate_sizes, work_items.len());

    // Precompute sort permutations once.
    let orders = [
        sorted_indices(&work_items, SortOrder::Area),
        sorted_indices(&work_items, SortOrder::MaxSide),
        sorted_indices(&work_items, SortOrder::Perimeter),
        sorted_indices(&work_items, SortOrder::Height),
        sorted_indices(&work_items, SortOrder::Width),
        sorted_indices(&work_items, SortOrder::ShortSide),
        sorted_indices(&work_items, SortOrder::DiffSide),
    ];

    let eval_job = |job: &CandidateJob| -> Option<ScoredPages> {
        let (gw, gh) = spacing.usable_grid(job.target_page)?;
        // Reject target pages too small for any item before running the strategy.
        for item in &work_items {
            let fits = (item.rw <= gw && item.rh <= gh)
                || (item.allow_rot && item.rh <= gw && item.rw <= gh);
            if !fits {
                return None;
            }
        }
        let order = &orders[job.sort_idx];
        let raw_pages = run_strategy(&work_items, order, gw, gh, job.strategy, options.max_pages)?;
        materialize_and_score(&raw_pages, spacing, options)
    };

    // Evaluate deterministic portfolio (parallelized with deterministic index-ordered reduction when enabled).
    #[cfg(feature = "parallel")]
    let mut best: Option<BestCandidate> = {
        use rayon::prelude::*;
        jobs.par_iter()
            .enumerate()
            .filter_map(|(idx, job)| eval_job(job).map(|(score, pages)| (score, idx, pages)))
            .collect::<Vec<_>>()
            .into_iter()
            .min_by_key(|(score, idx, _)| (*score, *idx))
    };

    #[cfg(not(feature = "parallel"))]
    let mut best: Option<BestCandidate> = {
        let mut best = None;
        for (idx, job) in jobs.iter().enumerate() {
            if let Some((score, pages)) = eval_job(job)
                && best
                    .as_ref()
                    .is_none_or(|(bs, bi, _)| (score, idx) < (*bs, *bi))
            {
                best = Some((score, idx, pages));
            }
        }
        best
    };

    // Insane tier strictly extends Thorough via deterministic fixed-seed sequence metaheuristic.
    if let Search::Insane { iterations, seed } = options.search
        && iterations > 0
    {
        let base_orders = vec![
            orders[0].clone(),
            orders[1].clone(),
            orders[2].clone(),
            orders[3].clone(),
        ];
        // Also try the tightest target size from best solution if single-page.
        let mut target_sizes = vec![max_valid_page];
        if let Some((_, _, ref best_pages)) = best
            && best_pages.len() == 1
        {
            for &sz in &candidate_sizes {
                if sz.area() < best_pages[0].0.area() && !target_sizes.contains(&sz) {
                    target_sizes.push(sz);
                }
            }
        }
        // Strictly partition total `iterations` budget across target sizes (never exceeding `iterations`).
        let num_targets = target_sizes.len() as u32;
        let base_share = iterations / num_targets;
        let remainder = iterations % num_targets;
        for (t_idx, target) in target_sizes.into_iter().enumerate() {
            let per_size_iters = base_share + u32::from((t_idx as u32) < remainder);
            if per_size_iters == 0 {
                continue;
            }
            let Some((gw, gh)) = spacing.usable_grid(target) else {
                continue;
            };
            if work_items.iter().any(|item| {
                !(item.rw <= gw && item.rh <= gh)
                    && !(item.allow_rot && item.rh <= gw && item.rw <= gh)
            }) {
                continue;
            }
            if let Some((_, raw_pages)) = optimize_sequences(
                &work_items,
                &base_orders,
                SequenceSearchConfig {
                    gw,
                    gh,
                    iterations: per_size_iters,
                    seed: seed.wrapping_add((t_idx as u64).wrapping_mul(0x9E37_79B9)),
                    max_pages: options.max_pages,
                },
                |pages| materialize_and_score(pages, spacing, options).map(|(k, _)| k),
            ) && let Some((score, pages)) = materialize_and_score(&raw_pages, spacing, options)
            {
                let cand_id = jobs.len() + t_idx;
                if best
                    .as_ref()
                    .is_none_or(|(bs, bi, _)| (score, cand_id) < (*bs, *bi))
                {
                    best = Some((score, cand_id, pages));
                }
            }
        }
    }

    let Some((_, _, chosen_pages)) = best else {
        return Err(LayoutError::PageLimitExceeded {
            max_pages: options.max_pages.unwrap_or(0),
            placed: 0,
            total: work_items.len(),
        });
    };

    // Materialize final validated `LayoutPlan`.
    let mut plan_pages = Vec::with_capacity(chosen_pages.len());
    let mut plan_placements = Vec::with_capacity(work_items.len());

    for (page_idx, (page_size, raw_list)) in chosen_pages.into_iter().enumerate() {
        let start = plan_placements.len();
        for raw in raw_list {
            let item = &work_items[raw.work_idx];
            let orientation = if raw.rotated {
                Orientation::Rotated90Cw
            } else {
                Orientation::Upright
            };
            let (allocation, content) = spacing
                .materialize(
                    raw.gx,
                    raw.gy,
                    raw.gw,
                    raw.gh,
                    item.content_size,
                    orientation,
                )
                .ok_or(LayoutError::InvariantViolation {
                    reason: "placement coordinates overflow u32 during materialization",
                })?;
            plan_placements.push(Placement {
                item_id: item.id,
                page_index: page_idx as u32,
                content,
                allocation,
                orientation,
            });
        }
        let end = plan_placements.len();
        plan_pages.push(LayoutPlan::new_page(page_idx as u32, page_size, start..end));
    }

    let plan = LayoutPlan::from_validated_parts(plan_pages, plan_placements);
    plan.validate(options)?;
    Ok(plan)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ScoreKey {
    primary: u128,
    secondary: u128,
    tertiary: u128,
}

#[derive(Debug, Clone, Copy)]
enum Strategy {
    RectPack2D,
    SkylineBottomLeft,
    SkylineFitness,
    SkylineFitnessWaste,
    GlobalSkylineFitness,
    MaxRects(MaxRectsRule),
    GlobalBestMaxRects(MaxRectsRule),
    FilteredBeam {
        beam_width: usize,
        branch_limit: usize,
    },
}

#[derive(Debug, Clone, Copy)]
struct CandidateJob {
    target_page: Extent,
    sort_idx: usize,
    strategy: Strategy,
}

/// Constructs strictly nested deterministic candidate lists:
/// every job in `Fast` appears in `Balanced`; every job in `Balanced` appears in `Thorough`/`Insane`.
fn build_portfolio_jobs(
    search: Search,
    candidate_sizes: &[Extent],
    item_count: usize,
) -> Vec<CandidateJob> {
    let max_size = *candidate_sizes.last().expect("at least one candidate size");
    let mut jobs = Vec::new();

    // --- Tier 1: Fast (always included in all higher tiers!) ---
    for &sort_idx in &[0usize, 1] {
        // AreaDesc, MaxSideDesc
        jobs.push(CandidateJob {
            target_page: max_size,
            sort_idx,
            strategy: Strategy::RectPack2D,
        });
        jobs.push(CandidateJob {
            target_page: max_size,
            sort_idx,
            strategy: Strategy::SkylineBottomLeft,
        });
        jobs.push(CandidateJob {
            target_page: max_size,
            sort_idx,
            strategy: Strategy::SkylineFitness,
        });
    }
    if matches!(search, Search::Fast) {
        return jobs;
    }

    // --- Tier 2: Balanced (strictly extends Fast) ---
    // Global Skyline-Fitness + WasteMap Skyline + true MaxRects (BAF, BSSF, BL) + multi-sort + discrete page sizes.
    for &target_page in candidate_sizes {
        jobs.push(CandidateJob {
            target_page,
            sort_idx: 0,
            strategy: Strategy::GlobalSkylineFitness,
        });
        for &sort_idx in &[0usize, 1, 2, 3] {
            jobs.push(CandidateJob {
                target_page,
                sort_idx,
                strategy: Strategy::RectPack2D,
            });
            jobs.push(CandidateJob {
                target_page,
                sort_idx,
                strategy: Strategy::SkylineFitnessWaste,
            });
        }
        // True MaxRects on key sort orders (skip huge N > 2500 on non-max sizes to keep Balanced snappy).
        if item_count <= 2500 || target_page == max_size {
            for &sort_idx in &[0usize, 1] {
                jobs.push(CandidateJob {
                    target_page,
                    sort_idx,
                    strategy: Strategy::MaxRects(MaxRectsRule::BestAreaFit),
                });
                jobs.push(CandidateJob {
                    target_page,
                    sort_idx,
                    strategy: Strategy::MaxRects(MaxRectsRule::BestShortSideFit),
                });
                jobs.push(CandidateJob {
                    target_page,
                    sort_idx,
                    strategy: Strategy::MaxRects(MaxRectsRule::BottomLeft),
                });
            }
        }
    }
    if matches!(search, Search::Balanced) {
        return jobs;
    }

    // --- Tier 3: Thorough (strictly extends Balanced; also inherited by Insane) ---
    for &target_page in candidate_sizes {
        for &sort_idx in &[4usize, 5, 6] {
            jobs.push(CandidateJob {
                target_page,
                sort_idx,
                strategy: Strategy::RectPack2D,
            });
            jobs.push(CandidateJob {
                target_page,
                sort_idx,
                strategy: Strategy::SkylineFitnessWaste,
            });
        }
        if item_count <= 1500 {
            jobs.push(CandidateJob {
                target_page,
                sort_idx: 0,
                strategy: Strategy::MaxRects(MaxRectsRule::BestLongSideFit),
            });
            jobs.push(CandidateJob {
                target_page,
                sort_idx: 0,
                strategy: Strategy::MaxRects(MaxRectsRule::ContactPoint),
            });
            jobs.push(CandidateJob {
                target_page,
                sort_idx: 0,
                strategy: Strategy::GlobalBestMaxRects(MaxRectsRule::BestShortSideFit),
            });
            jobs.push(CandidateJob {
                target_page,
                sort_idx: 0,
                strategy: Strategy::GlobalBestMaxRects(MaxRectsRule::BestAreaFit),
            });
        }
        if item_count <= 400 {
            jobs.push(CandidateJob {
                target_page,
                sort_idx: 0,
                strategy: Strategy::FilteredBeam {
                    beam_width: 4,
                    branch_limit: 3,
                },
            });
            jobs.push(CandidateJob {
                target_page,
                sort_idx: 1,
                strategy: Strategy::FilteredBeam {
                    beam_width: 4,
                    branch_limit: 3,
                },
            });
        }
    }

    jobs
}

/// Runs one concrete packing strategy across as many pages as needed, using double-buffered
/// `remaining`/`rejected` with single-pass per page (guaranteeing `<= 2N` placement attempts
/// on degenerate full-page inputs instead of `N²`).
fn run_strategy(
    items: &[WorkItem],
    order: &[usize],
    gw: u32,
    gh: u32,
    strategy: Strategy,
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

        // O(1) exclusive-page fast path: if item 0 leaves `< min_item_side` on both axes
        // (even after rotation check), no second item can share this page — avoids Θ(N²)
        // scans and capacity allocations on full-page / half-page+1 inputs across ALL strategies.
        let first_idx = active[0];
        let first = &items[first_idx];
        let exclusive_upright = first.rw <= gw
            && first.rh <= gh
            && (gw - first.rw) < min_item_side
            && (gh - first.rh) < min_item_side;
        let exclusive_rot = !exclusive_upright
            && first.allow_rot
            && first.rh <= gw
            && first.rw <= gh
            && (gw - first.rh) < min_item_side
            && (gh - first.rw) < min_item_side;
        if exclusive_upright || exclusive_rot {
            let (pw, ph, rot) = if exclusive_upright {
                (first.rw, first.rh, false)
            } else {
                (first.rh, first.rw, true)
            };
            pages.push(vec![RawPlacement {
                work_idx: first_idx,
                gx: 0,
                gy: 0,
                gw: pw,
                gh: ph,
                rotated: rot,
            }]);
            start_offset += 1;
            continue;
        }

        rejected.clear();

        let (placements, consumed_prefix) = match strategy {
            Strategy::RectPack2D => {
                let mut engine = RectPack2D::new(gw, gh);
                let mut placed = Vec::new();
                let mut stopped_at = active.len();
                for (pos, &idx) in active.iter().enumerate() {
                    if engine.is_full() || engine.remaining_area() < min_item_area {
                        stopped_at = pos;
                        break;
                    }
                    if let Some(p) = engine.try_place(&items[idx], idx) {
                        placed.push(p);
                    } else {
                        rejected.push(idx);
                    }
                }
                if rejected.is_empty() {
                    (placed, Some(stopped_at))
                } else {
                    if stopped_at < active.len() {
                        rejected.extend_from_slice(&active[stopped_at..]);
                    }
                    (placed, None)
                }
            }
            Strategy::SkylineBottomLeft => {
                let mut engine = SkylinePacker::new(gw, gh, SkylineMode::BottomLeft, false);
                let mut placed = Vec::new();
                let mut stopped_at = active.len();
                for (pos, &idx) in active.iter().enumerate() {
                    if engine.is_full() || engine.remaining_area() < min_item_area {
                        stopped_at = pos;
                        break;
                    }
                    if let Some(p) = engine.try_place(&items[idx], idx) {
                        placed.push(p);
                    } else {
                        rejected.push(idx);
                    }
                }
                if rejected.is_empty() {
                    (placed, Some(stopped_at))
                } else {
                    if stopped_at < active.len() {
                        rejected.extend_from_slice(&active[stopped_at..]);
                    }
                    (placed, None)
                }
            }
            Strategy::SkylineFitness => {
                let mut engine = SkylinePacker::new(gw, gh, SkylineMode::Fitness, false);
                let mut placed = Vec::new();
                let mut stopped_at = active.len();
                for (pos, &idx) in active.iter().enumerate() {
                    if engine.is_full() || engine.remaining_area() < min_item_area {
                        stopped_at = pos;
                        break;
                    }
                    if let Some(p) = engine.try_place(&items[idx], idx) {
                        placed.push(p);
                    } else {
                        rejected.push(idx);
                    }
                }
                if rejected.is_empty() {
                    (placed, Some(stopped_at))
                } else {
                    if stopped_at < active.len() {
                        rejected.extend_from_slice(&active[stopped_at..]);
                    }
                    (placed, None)
                }
            }
            Strategy::SkylineFitnessWaste => {
                let mut engine = SkylinePacker::new(gw, gh, SkylineMode::Fitness, true);
                let mut placed = Vec::new();
                let mut stopped_at = active.len();
                for (pos, &idx) in active.iter().enumerate() {
                    if engine.is_full() || engine.remaining_area() < min_item_area {
                        stopped_at = pos;
                        break;
                    }
                    if let Some(p) = engine.try_place(&items[idx], idx) {
                        placed.push(p);
                    } else {
                        rejected.push(idx);
                    }
                }
                if rejected.is_empty() {
                    (placed, Some(stopped_at))
                } else {
                    if stopped_at < active.len() {
                        rejected.extend_from_slice(&active[stopped_at..]);
                    }
                    (placed, None)
                }
            }
            Strategy::GlobalSkylineFitness => {
                let (placed, rem) = pack_global_skyline_fitness(items, active, gw, gh);
                rejected = rem;
                (placed, None)
            }
            Strategy::MaxRects(rule) => {
                let mut engine = MaxRectsPacker::new(gw, gh, rule);
                let mut placed = Vec::new();
                let mut stopped_at = active.len();
                for (pos, &idx) in active.iter().enumerate() {
                    if engine.is_full() || engine.remaining_area() < min_item_area {
                        stopped_at = pos;
                        break;
                    }
                    if let Some(p) = engine.try_place(&items[idx], idx) {
                        placed.push(p);
                    } else {
                        rejected.push(idx);
                    }
                }
                if rejected.is_empty() {
                    (placed, Some(stopped_at))
                } else {
                    if stopped_at < active.len() {
                        rejected.extend_from_slice(&active[stopped_at..]);
                    }
                    (placed, None)
                }
            }
            Strategy::GlobalBestMaxRects(rule) => {
                let (placed, rem) = pack_global_best_maxrects(items, active, gw, gh, rule);
                rejected = rem;
                (placed, None)
            }
            Strategy::FilteredBeam {
                beam_width,
                branch_limit,
            } => {
                let (placed, rem) =
                    pack_filtered_beam_search(items, active, gw, gh, beam_width, branch_limit);
                rejected = rem;
                (placed, None)
            }
        };

        if placements.is_empty() {
            return None;
        }
        pages.push(placements);
        if let Some(consumed) = consumed_prefix {
            start_offset += consumed;
        } else {
            core::mem::swap(&mut remaining, &mut rejected);
            start_offset = 0;
        }
    }

    Some(pages)
}

/// Computes exact legal final page extents (`<= limit`, obeying `shape`) and evaluates `Objective`.
fn materialize_and_score(
    raw_pages: &[Vec<RawPlacement>],
    spacing: ValidatedSpacing,
    options: &LayoutOptions,
) -> Option<ScoredPages> {
    let mut out = Vec::with_capacity(raw_pages.len());
    let mut total_area = 0u128;

    for raw_list in raw_pages {
        let mut max_end_gx = 0u32;
        let mut max_end_gy = 0u32;
        for p in raw_list {
            max_end_gx = max_end_gx.max(p.end_gx());
            max_end_gy = max_end_gy.max(p.end_gy());
        }
        let max_end_px_x = spacing
            .origin_offset
            .checked_add(max_end_gx.checked_mul(spacing.align)?)?;
        let max_end_px_y = spacing
            .origin_offset
            .checked_add(max_end_gy.checked_mul(spacing.align)?)?;
        let (req_w, req_h) = spacing.required_page_extent(max_end_px_x, max_end_px_y)?;
        let final_size = options.page.fit_bounding_box(req_w, req_h)?;
        total_area = total_area.checked_add(final_size.area())?;
        out.push((final_size, raw_list.clone()));
    }

    let num_pages = out.len() as u128;
    let key = match options.objective {
        Objective::MinimizePages => ScoreKey {
            primary: num_pages,
            secondary: total_area,
            tertiary: 0,
        },
        Objective::MinimizeArea => ScoreKey {
            primary: total_area,
            secondary: num_pages,
            tertiary: 0,
        },
        Objective::MinimizeGpuBytes { bytes_per_pixel } => {
            let bpp = u128::from(bytes_per_pixel.max(1));
            ScoreKey {
                primary: total_area.saturating_mul(bpp),
                secondary: num_pages,
                tertiary: total_area,
            }
        }
    };

    Some((key, out))
}
