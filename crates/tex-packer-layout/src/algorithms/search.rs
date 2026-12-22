use alloc::collections::{BTreeMap, BTreeSet};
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
///
/// The result groups placements by page. Use the item ID to recover the source
/// and the content rectangle for sampling. The allocation includes all spacing.
///
/// # Errors
///
/// Returns an error for empty input, duplicate IDs, invalid constraints or spacing,
/// or if an item, co-page group or the full batch cannot fit the page budget.
///
/// # Examples
///
/// ```
/// use tex_packer_layout::{pack, LayoutItem, LayoutOptions, Spacing};
///
/// let items = [LayoutItem::new(42, 9, 5)?.with_rotation(false)];
/// let options = LayoutOptions {
///     spacing: Spacing { align: 4, ..Spacing::ZERO },
///     ..Default::default()
/// };
/// let plan = pack(&items, &options)?;
/// let p = &plan.placements()[0];
/// assert_eq!((p.content.w, p.content.h), (9, 5));
/// assert_eq!((p.allocation.w, p.allocation.h), (12, 8));
/// # Ok::<(), tex_packer_layout::LayoutError>(())
/// ```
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
            page_group: item.page_group,
        });
    }

    if let Some(0) = options.max_pages {
        return Err(LayoutError::PageLimitExceeded {
            max_pages: 0,
            placed: 0,
            total: work_items.len(),
        });
    }

    // Partition co-page groups (if any) and reject only provably impossible area overflows upfront.
    let has_groups = work_items.iter().any(|w| w.page_group.is_some());
    let (group_specs, ungrouped_indices) = if has_groups {
        let mut by_group: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        let mut ungrouped = Vec::new();
        for (idx, w) in work_items.iter().enumerate() {
            if let Some(gid) = w.page_group {
                by_group.entry(gid).or_default().push(idx);
            } else {
                ungrouped.push(idx);
            }
        }
        let max_grid_area = max_gw as u128 * max_gh as u128;
        let mut specs = Vec::with_capacity(by_group.len());
        for (gid, members) in by_group {
            let total_area: u128 = members
                .iter()
                .map(|&i| work_items[i].grid_area() as u128)
                .sum();
            let max_side: u32 = members
                .iter()
                .map(|&i| work_items[i].max_side())
                .max()
                .unwrap_or(0);
            if total_area > max_grid_area {
                return Err(LayoutError::GroupTooLarge {
                    group: gid,
                    item_count: members.len(),
                    max_width: max_valid_page.width(),
                    max_height: max_valid_page.height(),
                });
            }
            specs.push(GroupSpec {
                group_id: gid,
                members,
                total_area,
                max_side,
            });
        }
        // Deterministic descending group priority: largest total area first, then largest item, then group_id.
        specs.sort_unstable_by(|a, b| {
            b.total_area
                .cmp(&a.total_area)
                .then_with(|| b.max_side.cmp(&a.max_side))
                .then_with(|| a.group_id.cmp(&b.group_id))
        });
        (specs, ungrouped)
    } else {
        (Vec::new(), Vec::new())
    };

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
        let raw_pages = if has_groups {
            run_grouped_strategy(
                &work_items,
                &group_specs,
                &ungrouped_indices,
                order,
                gw,
                gh,
                job.strategy,
                options.max_pages,
            )?
        } else {
            run_strategy(&work_items, order, gw, gh, job.strategy, options.max_pages)?
        };
        materialize_and_score(&raw_pages, spacing, options)
    };

    // Evaluate deterministic portfolio (parallelized with deterministic index-ordered reduction when enabled).
    #[cfg(feature = "parallel")]
    let mut best: Option<BestCandidate> = {
        use rayon::prelude::*;
        jobs.par_iter()
            .enumerate()
            .filter_map(|(idx, job)| eval_job(job).map(|(score, pages)| (score, idx, pages)))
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
            if has_groups {
                if let Some((_, raw_pages)) = optimize_grouped_sequences(
                    &work_items,
                    &group_specs,
                    &ungrouped_indices,
                    &orders[0],
                    gw,
                    gh,
                    per_size_iters,
                    seed.wrapping_add((t_idx as u64).wrapping_mul(0x9E37_79B9)),
                    options.max_pages,
                    |pages| materialize_and_score(pages, spacing, options).map(|(k, _)| k),
                ) && let Some((score, pages)) =
                    materialize_and_score(&raw_pages, spacing, options)
                {
                    let cand_id = jobs.len() + t_idx;
                    if best
                        .as_ref()
                        .is_none_or(|(bs, bi, _)| (score, cand_id) < (*bs, *bi))
                    {
                        best = Some((score, cand_id, pages));
                    }
                }
            } else if let Some((_, raw_pages)) = optimize_sequences(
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
            ) && let Some((score, pages)) =
                materialize_and_score(&raw_pages, spacing, options)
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
        if has_groups {
            for spec in &group_specs {
                if try_fresh_page_for_group(
                    &work_items,
                    &spec.members,
                    &spec.members,
                    spec.total_area,
                    max_gw,
                    max_gh,
                    Strategy::RectPack2D,
                )
                .is_none()
                {
                    return Err(LayoutError::GroupTooLarge {
                        group: spec.group_id,
                        item_count: spec.members.len(),
                        max_width: max_valid_page.width(),
                        max_height: max_valid_page.height(),
                    });
                }
            }
        }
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
    plan.validate_items(items, options)?;
    Ok(plan)
}

#[derive(Debug, Clone)]
struct GroupSpec {
    group_id: u32,
    members: Vec<usize>,
    total_area: u128,
    max_side: u32,
}

#[derive(Clone)]
enum PagePacker {
    RectPack2D(RectPack2D),
    Skyline(SkylinePacker),
    MaxRects(MaxRectsPacker),
}

impl PagePacker {
    fn from_strategy(strategy: Strategy, gw: u32, gh: u32) -> Self {
        match strategy {
            Strategy::RectPack2D => Self::RectPack2D(RectPack2D::new(gw, gh)),
            Strategy::SkylineBottomLeft => {
                Self::Skyline(SkylinePacker::new(gw, gh, SkylineMode::BottomLeft, false))
            }
            Strategy::SkylineFitness => {
                Self::Skyline(SkylinePacker::new(gw, gh, SkylineMode::Fitness, false))
            }
            Strategy::SkylineFitnessWaste | Strategy::GlobalSkylineFitness => {
                Self::Skyline(SkylinePacker::new(gw, gh, SkylineMode::Fitness, true))
            }
            Strategy::MaxRects(rule) | Strategy::GlobalBestMaxRects(rule) => {
                Self::MaxRects(MaxRectsPacker::new(gw, gh, rule))
            }
            Strategy::FilteredBeam { .. } => {
                Self::MaxRects(MaxRectsPacker::new(gw, gh, MaxRectsRule::BestShortSideFit))
            }
        }
    }

    #[inline]
    fn remaining_area(&self) -> u64 {
        match self {
            Self::RectPack2D(p) => p.remaining_area(),
            Self::Skyline(p) => p.remaining_area(),
            Self::MaxRects(p) => p.remaining_area(),
        }
    }

    #[inline]
    fn try_place(&mut self, item: &WorkItem, work_idx: usize) -> Option<RawPlacement> {
        match self {
            Self::RectPack2D(p) => p.try_place(item, work_idx),
            Self::Skyline(p) => p.try_place(item, work_idx),
            Self::MaxRects(p) => p.try_place(item, work_idx),
        }
    }

    /// Atomically attempts to place all `members` into a clone of this page; returns updated
    /// packer and placements only if EVERY member fits on this page.
    fn try_place_group(
        &self,
        items: &[WorkItem],
        members: &[usize],
        group_area: u128,
    ) -> Option<(Self, Vec<RawPlacement>)> {
        if (self.remaining_area() as u128) < group_area {
            return None;
        }
        let mut trial = self.clone();
        let mut placed = Vec::with_capacity(members.len());
        for &idx in members {
            let p = trial.try_place(&items[idx], idx)?;
            placed.push(p);
        }
        Some((trial, placed))
    }
}

fn order_subset(subset: &[usize], rank: &[usize]) -> Vec<usize> {
    let mut out = subset.to_vec();
    out.sort_unstable_by_key(|&idx| rank[idx]);
    out
}

fn try_fresh_page_for_group(
    items: &[WorkItem],
    ordered_members: &[usize],
    original_members: &[usize],
    group_area: u128,
    gw: u32,
    gh: u32,
    primary_strategy: Strategy,
) -> Option<(PagePacker, Vec<RawPlacement>)> {
    if group_area > gw as u128 * gh as u128 {
        return None;
    }
    let primary = PagePacker::from_strategy(primary_strategy, gw, gh);
    if let Some(res) = primary.try_place_group(items, ordered_members, group_area) {
        return Some(res);
    }
    // Fallback deterministic cascade on an empty page covering original input order and key
    // geometric orders (Area, MaxSide, Height, Width) so feasible tight groups never falsely fail.
    let fallbacks = [
        PagePacker::MaxRects(MaxRectsPacker::new(gw, gh, MaxRectsRule::BestShortSideFit)),
        PagePacker::MaxRects(MaxRectsPacker::new(gw, gh, MaxRectsRule::BestAreaFit)),
        PagePacker::MaxRects(MaxRectsPacker::new(gw, gh, MaxRectsRule::BottomLeft)),
        PagePacker::Skyline(SkylinePacker::new(gw, gh, SkylineMode::Fitness, true)),
        PagePacker::RectPack2D(RectPack2D::new(gw, gh)),
    ];
    let mut area_order = original_members.to_vec();
    area_order.sort_unstable_by(|&a, &b| {
        items[b]
            .grid_area()
            .cmp(&items[a].grid_area())
            .then_with(|| items[b].max_side().cmp(&items[a].max_side()))
            .then_with(|| items[a].id.cmp(&items[b].id))
    });
    let mut side_order = original_members.to_vec();
    side_order.sort_unstable_by(|&a, &b| {
        items[b]
            .max_side()
            .cmp(&items[a].max_side())
            .then_with(|| items[b].min_side().cmp(&items[a].min_side()))
            .then_with(|| items[a].id.cmp(&items[b].id))
    });
    let mut height_order = original_members.to_vec();
    height_order.sort_unstable_by(|&a, &b| {
        items[b]
            .rh
            .cmp(&items[a].rh)
            .then_with(|| items[b].rw.cmp(&items[a].rw))
            .then_with(|| items[a].id.cmp(&items[b].id))
    });
    let mut width_order = original_members.to_vec();
    width_order.sort_unstable_by(|&a, &b| {
        items[b]
            .rw
            .cmp(&items[a].rw)
            .then_with(|| items[b].rh.cmp(&items[a].rh))
            .then_with(|| items[a].id.cmp(&items[b].id))
    });
    for fb in &fallbacks {
        for seq in [
            ordered_members,
            original_members,
            &area_order,
            &side_order,
            &height_order,
            &width_order,
        ] {
            if let Some(res) = fb.try_place_group(items, seq, group_area) {
                return Some(res);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn run_grouped_strategy(
    items: &[WorkItem],
    group_specs: &[GroupSpec],
    ungrouped: &[usize],
    order: &[usize],
    gw: u32,
    gh: u32,
    strategy: Strategy,
    max_pages: Option<u32>,
) -> Option<Vec<Vec<RawPlacement>>> {
    let group_order: Vec<usize> = (0..group_specs.len()).collect();
    run_grouped_with_order(
        items,
        group_specs,
        &group_order,
        ungrouped,
        order,
        gw,
        gh,
        strategy,
        max_pages,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_grouped_with_order(
    items: &[WorkItem],
    group_specs: &[GroupSpec],
    group_order: &[usize],
    ungrouped: &[usize],
    item_order: &[usize],
    gw: u32,
    gh: u32,
    strategy: Strategy,
    max_pages: Option<u32>,
) -> Option<Vec<Vec<RawPlacement>>> {
    let mut rank = vec![0usize; items.len()];
    for (r, &idx) in item_order.iter().enumerate() {
        rank[idx] = r;
    }

    let min_item_area = items
        .iter()
        .map(|i| i.grid_area() as u128)
        .min()
        .unwrap_or(1);
    let min_item_side = items.iter().map(|i| i.min_side()).min().unwrap_or(1);

    let mut pages: Vec<(Option<PagePacker>, Vec<RawPlacement>)> = Vec::new();
    // Only pages with `remaining_area >= min_item_area` stay in `open_pages` (O(1) skip of full pages).
    let mut open_pages: Vec<usize> = Vec::new();

    // Phase 1: Atomically pack every co-page group onto one page.
    for &g_idx in group_order {
        let spec = &group_specs[g_idx];
        // O(1) linear fast path for single-item groups that monopolize a full page.
        if spec.members.len() == 1 {
            let idx = spec.members[0];
            if let Some((pw, ph, rot)) = items[idx].exclusive_size(gw, gh, min_item_side) {
                if let Some(cap) = max_pages
                    && pages.len() >= cap as usize
                {
                    return None;
                }
                pages.push((
                    None,
                    vec![RawPlacement {
                        work_idx: idx,
                        gx: 0,
                        gy: 0,
                        gw: pw,
                        gh: ph,
                        rotated: rot,
                    }],
                ));
                continue;
            }
        }

        let ordered_members = order_subset(&spec.members, &rank);
        let mut placed_page: Option<usize> = None;
        for &p_idx in &open_pages {
            let Some(packer) = pages[p_idx].0.as_ref() else {
                continue;
            };
            if let Some((next_packer, mut group_placed)) =
                packer.try_place_group(items, &ordered_members, spec.total_area)
            {
                pages[p_idx].0 = Some(next_packer);
                pages[p_idx].1.append(&mut group_placed);
                placed_page = Some(p_idx);
                break;
            }
        }
        if let Some(p_idx) = placed_page {
            if pages[p_idx]
                .0
                .as_ref()
                .is_none_or(|pk| (pk.remaining_area() as u128) < min_item_area)
            {
                pages[p_idx].0 = None;
                if let Some(pos) = open_pages.iter().position(|&id| id == p_idx) {
                    open_pages.remove(pos);
                }
            }
        } else {
            if let Some(cap) = max_pages
                && pages.len() >= cap as usize
            {
                return None;
            }
            let (fresh_packer, fresh_placed) = try_fresh_page_for_group(
                items,
                &ordered_members,
                &spec.members,
                spec.total_area,
                gw,
                gh,
                strategy,
            )?;
            let new_idx = pages.len();
            let keep_open = (fresh_packer.remaining_area() as u128) >= min_item_area;
            pages.push((keep_open.then_some(fresh_packer), fresh_placed));
            if keep_open {
                open_pages.push(new_idx);
            }
        }
    }

    // Phase 2: Gap-fill ungrouped items into open pages first, with O(1) fast path for full-page items.
    let ordered_ungrouped = order_subset(ungrouped, &rank);
    for idx in ordered_ungrouped {
        let item = &items[idx];
        if let Some((pw, ph, rot)) = item.exclusive_size(gw, gh, min_item_side) {
            if let Some(cap) = max_pages
                && pages.len() >= cap as usize
            {
                return None;
            }
            pages.push((
                None,
                vec![RawPlacement {
                    work_idx: idx,
                    gx: 0,
                    gy: 0,
                    gw: pw,
                    gh: ph,
                    rotated: rot,
                }],
            ));
            continue;
        }
        let mut placed_page: Option<usize> = None;
        for &p_idx in &open_pages {
            let Some(packer) = pages[p_idx].0.as_mut() else {
                continue;
            };
            if let Some(p) = packer.try_place(item, idx) {
                pages[p_idx].1.push(p);
                placed_page = Some(p_idx);
                break;
            }
        }
        if let Some(p_idx) = placed_page {
            if pages[p_idx]
                .0
                .as_ref()
                .is_none_or(|pk| (pk.remaining_area() as u128) < min_item_area)
            {
                pages[p_idx].0 = None;
                if let Some(pos) = open_pages.iter().position(|&id| id == p_idx) {
                    open_pages.remove(pos);
                }
            }
        } else {
            if let Some(cap) = max_pages
                && pages.len() >= cap as usize
            {
                return None;
            }
            let mut packer = PagePacker::from_strategy(strategy, gw, gh);
            let p = packer.try_place(item, idx)?;
            let new_idx = pages.len();
            let keep_open = (packer.remaining_area() as u128) >= min_item_area;
            pages.push((keep_open.then_some(packer), vec![p]));
            if keep_open {
                open_pages.push(new_idx);
            }
        }
    }

    Some(pages.into_iter().map(|(_, p)| p).collect())
}

#[allow(clippy::too_many_arguments)]
fn optimize_grouped_sequences<F, K>(
    items: &[WorkItem],
    group_specs: &[GroupSpec],
    ungrouped: &[usize],
    base_item_order: &[usize],
    gw: u32,
    gh: u32,
    iterations: u32,
    seed: u64,
    max_pages: Option<u32>,
    score_pages: F,
) -> Option<(K, Vec<Vec<RawPlacement>>)>
where
    F: Fn(&[Vec<RawPlacement>]) -> Option<K>,
    K: Ord + Copy,
{
    if iterations == 0 || items.len() < 2 {
        return None;
    }
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    let base_groups: Vec<usize> = (0..group_specs.len()).collect();
    let mut elite_groups = base_groups.clone();
    let mut elite_items = base_item_order.to_vec();
    let mut best: Option<(K, Vec<Vec<RawPlacement>>)> = None;

    for iter in 0..iterations {
        let mut g_perm = if iter & 1 == 1 {
            elite_groups.clone()
        } else {
            base_groups.clone()
        };
        let mut i_perm = if iter & 1 == 1 {
            elite_items.clone()
        } else {
            base_item_order.to_vec()
        };

        // Perturb group order (when >= 2 groups) and/or item order (within-group + ungrouped).
        let mode = next_u64() % 3;
        if g_perm.len() >= 2 && mode != 1 {
            let gn = g_perm.len();
            let swaps = 1 + (next_u64() % 3) as usize;
            for _ in 0..swaps {
                let a = (next_u64() % gn as u64) as usize;
                let b = (next_u64() % gn as u64) as usize;
                g_perm.swap(a, b);
            }
        }
        if i_perm.len() >= 2 && (g_perm.len() < 2 || mode != 0) {
            let n = i_perm.len();
            let swaps = 1 + (next_u64() % 4) as usize;
            for _ in 0..swaps {
                let a = (next_u64() % n as u64) as usize;
                let b = (next_u64() % n as u64) as usize;
                i_perm.swap(a, b);
            }
        }

        let strategy = match iter % 3 {
            0 => Strategy::MaxRects(MaxRectsRule::BestShortSideFit),
            1 => Strategy::SkylineFitnessWaste,
            _ => Strategy::RectPack2D,
        };
        if let Some(raw_pages) = run_grouped_with_order(
            items,
            group_specs,
            &g_perm,
            ungrouped,
            &i_perm,
            gw,
            gh,
            strategy,
            max_pages,
        ) && let Some(score) = score_pages(&raw_pages)
            && best.as_ref().is_none_or(|(bs, _)| score < *bs)
        {
            elite_groups = g_perm;
            elite_items = i_perm;
            best = Some((score, raw_pages));
        }
    }
    best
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

        // Keep the full-page case linear even when rotations are allowed.
        let first_idx = active[0];
        if let Some((pw, ph, rot)) = items[first_idx].exclusive_size(gw, gh, min_item_side) {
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
