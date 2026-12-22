use alloc::vec::Vec;

use crate::error::{LayoutError, Result};
use crate::geometry::{Extent, Spacing, align_up_checked};

/// Allowed output page shape constraint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PageShape {
    /// Any integer dimensions up to `limit`.
    #[default]
    Free,
    /// Width and height are powers of two (`<= limit`).
    PowerOfTwo,
    /// Width equals height (`<= min(limit.w, limit.h)`).
    Square,
    /// Width equals height and is a power of two (`<= min(limit.w, limit.h)`).
    PowerOfTwoSquare,
    /// Width and height are multiples of `step` (`step >= 1`, `<= limit`).
    MultipleOf(u32),
}

/// Hard page sizing contract. `limit` is never exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PageConstraint {
    /// Strict upper bound for every page dimension.
    pub limit: Extent,
    /// When `true`, every page uses the largest legal size under `limit` and `shape`.
    pub fixed: bool,
    /// Shape constraint enforced on every page.
    pub shape: PageShape,
}

impl Default for PageConstraint {
    fn default() -> Self {
        Self {
            limit: Extent::new(2048, 2048).expect("2048x2048 is positive"),
            fixed: false,
            shape: PageShape::Free,
        }
    }
}

impl PageConstraint {
    #[inline]
    pub const fn fit_within(limit: Extent) -> Self {
        Self {
            limit,
            fixed: false,
            shape: PageShape::Free,
        }
    }

    #[inline]
    pub const fn fixed_size(size: Extent) -> Self {
        Self {
            limit: size,
            fixed: true,
            shape: PageShape::Free,
        }
    }

    #[inline]
    pub const fn with_fixed(mut self, fixed: bool) -> Self {
        self.fixed = fixed;
        self
    }

    #[inline]
    pub const fn with_shape(mut self, shape: PageShape) -> Self {
        self.shape = shape;
        self
    }

    #[inline]
    pub const fn power_of_two(self) -> Self {
        self.with_shape(PageShape::PowerOfTwo)
    }

    #[inline]
    pub const fn square(self) -> Self {
        self.with_shape(PageShape::Square)
    }

    #[inline]
    pub const fn power_of_two_square(self) -> Self {
        self.with_shape(PageShape::PowerOfTwoSquare)
    }

    #[inline]
    pub const fn multiple_of(self, step: u32) -> Self {
        self.with_shape(PageShape::MultipleOf(step))
    }

    /// Returns the largest legal page size that satisfies `shape` and does not exceed `limit`.
    pub fn max_valid_size(&self) -> Result<Extent> {
        let lw = self.limit.width();
        let lh = self.limit.height();
        let (w, h) = match self.shape {
            PageShape::Free => (lw, lh),
            PageShape::PowerOfTwo => (prev_power_of_two(lw), prev_power_of_two(lh)),
            PageShape::Square => {
                let s = lw.min(lh);
                (s, s)
            }
            PageShape::PowerOfTwoSquare => {
                let s = prev_power_of_two(lw.min(lh));
                (s, s)
            }
            PageShape::MultipleOf(step) => {
                if step == 0 {
                    return Err(LayoutError::InvalidPageConstraint {
                        reason: "MultipleOf step must be >= 1",
                    });
                }
                let w = (lw / step) * step;
                let h = (lh / step) * step;
                if w == 0 || h == 0 {
                    return Err(LayoutError::InvalidPageConstraint {
                        reason: "limit is smaller than MultipleOf step",
                    });
                }
                (w, h)
            }
        };
        Extent::new(w, h)
    }

    /// Returns `true` if `size` obeys both `limit` and `shape`.
    pub fn is_valid_page_size(&self, size: Extent) -> bool {
        let w = size.width();
        let h = size.height();
        if w > self.limit.width() || h > self.limit.height() {
            return false;
        }
        match self.shape {
            PageShape::Free => true,
            PageShape::PowerOfTwo => w.is_power_of_two() && h.is_power_of_two(),
            PageShape::Square => w == h,
            PageShape::PowerOfTwoSquare => w == h && w.is_power_of_two(),
            PageShape::MultipleOf(step) => {
                step > 0 && w.is_multiple_of(step) && h.is_multiple_of(step)
            }
        }
    }

    /// Rounds a tight required bounding box `(req_w, req_h)` up to the smallest legal page size
    /// that still fits within `limit`. Returns `None` if rounding would exceed `limit`.
    pub fn fit_bounding_box(&self, req_w: u32, req_h: u32) -> Option<Extent> {
        if self.fixed {
            let max_valid = self.max_valid_size().ok()?;
            return (req_w <= max_valid.width() && req_h <= max_valid.height())
                .then_some(max_valid);
        }
        let max_valid = self.max_valid_size().ok()?;
        let req_w = req_w.max(1);
        let req_h = req_h.max(1);
        let (w, h) = match self.shape {
            PageShape::Free => (req_w, req_h),
            PageShape::PowerOfTwo => (
                req_w.checked_next_power_of_two()?,
                req_h.checked_next_power_of_two()?,
            ),
            PageShape::Square => {
                let s = req_w.max(req_h);
                (s, s)
            }
            PageShape::PowerOfTwoSquare => {
                let s = req_w.max(req_h).checked_next_power_of_two()?;
                (s, s)
            }
            PageShape::MultipleOf(step) => {
                if step == 0 {
                    return None;
                }
                (
                    align_up_checked(req_w, step)?,
                    align_up_checked(req_h, step)?,
                )
            }
        };
        if w > max_valid.width() || h > max_valid.height() {
            return None;
        }
        Extent::new(w, h).ok()
    }

    /// Generates deduplicated legal candidate page sizes (`<= max_valid_size`) ordered by area
    /// ascending, always including `max_valid_size` so single/multi-page feasibility is preserved.
    ///
    /// Strictly monotone: `candidate_page_sizes(..., false) ⊆ candidate_page_sizes(..., true)`.
    pub(crate) fn candidate_page_sizes(
        &self,
        min_w: u32,
        min_h: u32,
        total_reserved_area: u128,
        exhaustive: bool,
    ) -> Result<Vec<Extent>> {
        let max_valid = self.max_valid_size()?;
        if self.fixed {
            return Ok(alloc::vec![max_valid]);
        }

        let mut base: Vec<Extent> = Vec::new();
        let mut extras: Vec<Extent> = Vec::new();

        let push_unique = |dst: &mut Vec<Extent>, other: &[Extent], w: u32, h: u32| {
            if let Some(ext) = self.fit_bounding_box(w.max(min_w), h.max(min_h))
                && ext.area() >= total_reserved_area
                && !dst.contains(&ext)
                && !other.contains(&ext)
            {
                dst.push(ext);
            }
        };

        match self.shape {
            PageShape::PowerOfTwo => {
                let mut w = min_w
                    .max(1)
                    .checked_next_power_of_two()
                    .unwrap_or(max_valid.width());
                while w <= max_valid.width() {
                    let mut h = min_h
                        .max(1)
                        .checked_next_power_of_two()
                        .unwrap_or(max_valid.height());
                    while h <= max_valid.height() {
                        push_unique(&mut base, &[], w, h);
                        match h.checked_mul(2) {
                            Some(next) if next > h => h = next,
                            _ => break,
                        }
                    }
                    match w.checked_mul(2) {
                        Some(next) if next > w => w = next,
                        _ => break,
                    }
                }
            }
            PageShape::PowerOfTwoSquare => {
                let mut s = min_w
                    .max(min_h)
                    .max(1)
                    .checked_next_power_of_two()
                    .unwrap_or(max_valid.width());
                while s <= max_valid.width() {
                    push_unique(&mut base, &[], s, s);
                    match s.checked_mul(2) {
                        Some(next) if next > s => s = next,
                        _ => break,
                    }
                }
            }
            PageShape::Square => {
                let side_lb = isqrt_ceil_u128(total_reserved_area)
                    .max(min_w as u128)
                    .max(min_h as u128)
                    .min(max_valid.width() as u128) as u32;
                for &m in &[100u32, 105, 112, 125] {
                    let s =
                        ((side_lb as u64 * m as u64) / 100).min(max_valid.width() as u64) as u32;
                    push_unique(&mut base, &[], s, s);
                }
                if let Some(p2) = side_lb.checked_next_power_of_two() {
                    push_unique(
                        &mut base,
                        &[],
                        p2.min(max_valid.width()),
                        p2.min(max_valid.height()),
                    );
                }
            }
            PageShape::Free | PageShape::MultipleOf(_) => {
                let side_lb =
                    isqrt_ceil_u128(total_reserved_area).min(max_valid.max_side() as u128) as u32;
                for &(rw, rh) in &[(105u32, 105u32), (120, 120), (145, 85), (85, 145)] {
                    let w = ((side_lb as u64 * rw as u64) / 100)
                        .max(min_w as u64)
                        .min(max_valid.width() as u64) as u32;
                    let h = ((side_lb as u64 * rh as u64) / 100)
                        .max(min_h as u64)
                        .min(max_valid.height() as u64) as u32;
                    push_unique(&mut base, &[], w, h);
                    push_unique(&mut base, &[], w, max_valid.height());
                }
                if let Some(p2) = side_lb.checked_next_power_of_two() {
                    push_unique(
                        &mut base,
                        &[],
                        p2.min(max_valid.width()),
                        p2.min(max_valid.height()),
                    );
                }
            }
        }

        if !base.contains(&max_valid) {
            base.push(max_valid);
        }
        base.sort_unstable_by_key(|e| (e.area(), e.max_side(), e.width()));
        let base_cap = 6usize;
        if base.len() > base_cap {
            let last = *base.last().expect("non-empty");
            base.truncate(base_cap - 1);
            if !base.contains(&last) {
                base.push(last);
            }
        }

        if !exhaustive {
            return Ok(base);
        }

        // Thorough / Insane strictly preserve EVERY `base` candidate and append additional ratios!
        match self.shape {
            PageShape::Square => {
                let side_lb = isqrt_ceil_u128(total_reserved_area)
                    .max(min_w as u128)
                    .max(min_h as u128)
                    .min(max_valid.width() as u128) as u32;
                for &m in &[102u32, 108, 118, 135, 150] {
                    let s =
                        ((side_lb as u64 * m as u64) / 100).min(max_valid.width() as u64) as u32;
                    push_unique(&mut extras, &base, s, s);
                }
            }
            PageShape::Free | PageShape::MultipleOf(_) => {
                let side_lb =
                    isqrt_ceil_u128(total_reserved_area).min(max_valid.max_side() as u128) as u32;
                for &(rw, rh) in &[
                    (100u32, 100u32),
                    (112, 112),
                    (125, 125),
                    (140, 80),
                    (80, 140),
                    (200, 60),
                    (60, 200),
                ] {
                    let w = ((side_lb as u64 * rw as u64) / 100)
                        .max(min_w as u64)
                        .min(max_valid.width() as u64) as u32;
                    let h = ((side_lb as u64 * rh as u64) / 100)
                        .max(min_h as u64)
                        .min(max_valid.height() as u64) as u32;
                    push_unique(&mut extras, &base, w, h);
                    push_unique(&mut extras, &base, w, max_valid.height());
                }
            }
            PageShape::PowerOfTwo | PageShape::PowerOfTwoSquare => {}
        }

        extras.sort_unstable_by_key(|e| (e.area(), e.max_side(), e.width()));
        extras.truncate(8);
        base.extend(extras);
        base.sort_unstable_by_key(|e| (e.area(), e.max_side(), e.width()));
        Ok(base)
    }
}

/// Global rotation policy for a layout run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum RotationPolicy {
    Disallowed,
    #[default]
    Allowed,
}

/// Optimization objective for candidate selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Objective {
    /// Minimize page count first, then total final page pixel area.
    #[default]
    MinimizePages,
    /// Minimize total final page pixel area first, then page count.
    MinimizeArea,
    /// Minimize estimated GPU bytes (`sum(page_area * bytes_per_pixel)`), then page count.
    MinimizeGpuBytes { bytes_per_pixel: u32 },
}

/// Deterministic offline search effort tiers.
///
/// Higher tiers strictly nest lower tiers (`Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`)
/// so increasing effort never produces a worse result on the same objective.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Search {
    /// Sub-millisecond to few-millisecond deterministic packing (`rectpack2D` + `SkylineFitness`).
    Fast,
    /// Default production balance: `Fast` + multi-sort `MaxRects` + `Skyline+WasteMap` + page-size search.
    #[default]
    Balanced,
    /// High-density offline packing: `Balanced` + `GlobalBestMaxRects` + `FilteredBeamSearch (FBS+COA)` + `ContactPoint`.
    Thorough,
    /// Maximum deterministic density: `Thorough` + fixed-seed ILS/BRKGA sequence optimization.
    Insane { iterations: u32, seed: u64 },
}

/// One rectangular input item for offline layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayoutItem {
    /// Caller-assigned unique identifier preserved in output placements.
    pub id: u32,
    /// Visible content dimensions (before spacing/extrusion/alignment).
    pub size: Extent,
    /// Per-item rotation permission (intersected with `LayoutOptions::rotation`).
    pub allow_rotation: bool,
    /// Optional co-page affinity group. All items sharing `Some(group)` are strictly
    /// guaranteed to be placed on the exact same output page (e.g. Flipbook animations).
    pub page_group: Option<u32>,
}

impl LayoutItem {
    #[inline]
    pub const fn new(id: u32, width: u32, height: u32) -> Result<Self> {
        match Extent::new(width, height) {
            Ok(size) => Ok(Self {
                id,
                size,
                allow_rotation: true,
                page_group: None,
            }),
            Err(err) => Err(err),
        }
    }

    #[inline]
    pub const fn from_extent(id: u32, size: Extent) -> Self {
        Self {
            id,
            size,
            allow_rotation: true,
            page_group: None,
        }
    }

    #[inline]
    pub const fn with_rotation(mut self, allow_rotation: bool) -> Self {
        self.allow_rotation = allow_rotation;
        self
    }

    #[inline]
    pub const fn with_page_group(mut self, group: u32) -> Self {
        self.page_group = Some(group);
        self
    }

    #[inline]
    pub const fn with_optional_page_group(mut self, group: Option<u32>) -> Self {
        self.page_group = group;
        self
    }
}

/// Unified options for offline 2D rectangle layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct LayoutOptions {
    pub page: PageConstraint,
    pub spacing: Spacing,
    pub rotation: RotationPolicy,
    pub objective: Objective,
    pub search: Search,
    pub max_pages: Option<u32>,
}

#[inline]
pub(crate) fn prev_power_of_two(n: u32) -> u32 {
    if n == 0 {
        0
    } else {
        1u32 << (31 - n.leading_zeros())
    }
}

#[inline]
fn isqrt_ceil_u128(n: u128) -> u128 {
    if n <= 1 {
        return n;
    }
    let mut x = 1u128 << ((128 - n.leading_zeros()).div_ceil(2));
    loop {
        let next = (x + n / x) >> 1;
        if next >= x {
            return if x * x < n { x + 1 } else { x };
        }
        x = next;
    }
}
