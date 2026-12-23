mod beam;
mod maxrects;
mod metaheuristic;
mod rectpack2d;
mod search;
mod skyline;

use alloc::vec::Vec;

use crate::geometry::Extent;

pub use maxrects::MaxRectsFreeSpace;
pub use search::pack;

/// Compact internal item representation in aligned grid units.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkItem {
    pub(crate) id: u32,
    pub(crate) content_size: Extent,
    /// Reserved width in grid units (`ceil((w + extra) / align)`).
    pub(crate) rw: u32,
    /// Reserved height in grid units (`ceil((h + extra) / align)`).
    pub(crate) rh: u32,
    pub(crate) allow_rot: bool,
    pub(crate) page_group: Option<u32>,
}

impl WorkItem {
    /// A page can be reserved without searching only if *every* feasible
    /// orientation leaves too little space along both axes for a second item.
    fn exclusive_size(self, gw: u32, gh: u32, min_side: u32) -> Option<(u32, u32, bool)> {
        let upright = self.rw <= gw && self.rh <= gh;
        let rotated = self.allow_rot && self.rh <= gw && self.rw <= gh;
        let exclusive = |w, h| gw - w < min_side && gh - h < min_side;
        if (upright && !exclusive(self.rw, self.rh)) || (rotated && !exclusive(self.rh, self.rw)) {
            return None;
        }
        if upright {
            Some((self.rw, self.rh, false))
        } else if rotated {
            Some((self.rh, self.rw, true))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn grid_area(self) -> u64 {
        self.rw as u64 * self.rh as u64
    }

    #[inline]
    pub(crate) fn max_side(self) -> u32 {
        self.rw.max(self.rh)
    }

    #[inline]
    pub(crate) fn min_side(self) -> u32 {
        self.rw.min(self.rh)
    }

    #[inline]
    pub(crate) fn perimeter(self) -> u64 {
        self.rw as u64 + self.rh as u64
    }
}

/// Raw placement in aligned grid coordinates `(0..gw, 0..gh)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawPlacement {
    pub(crate) work_idx: usize,
    pub(crate) gx: u32,
    pub(crate) gy: u32,
    pub(crate) gw: u32,
    pub(crate) gh: u32,
    pub(crate) rotated: bool,
}

impl RawPlacement {
    #[inline]
    pub(crate) fn end_gx(self) -> u32 {
        self.gx + self.gw
    }

    #[inline]
    pub(crate) fn end_gy(self) -> u32 {
        self.gy + self.gh
    }
}

/// Deterministic descending input orderings explored by the portfolio search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SortOrder {
    Area,
    MaxSide,
    Perimeter,
    Height,
    Width,
    ShortSide,
    DiffSide,
}

pub(crate) fn sorted_indices(items: &[WorkItem], order: SortOrder) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..items.len()).collect();
    match order {
        SortOrder::Area => indices.sort_unstable_by(|&a, &b| {
            items[b]
                .grid_area()
                .cmp(&items[a].grid_area())
                .then_with(|| items[b].max_side().cmp(&items[a].max_side()))
                .then_with(|| items[a].id.cmp(&items[b].id))
        }),
        SortOrder::MaxSide => indices.sort_unstable_by(|&a, &b| {
            items[b]
                .max_side()
                .cmp(&items[a].max_side())
                .then_with(|| items[b].min_side().cmp(&items[a].min_side()))
                .then_with(|| items[a].id.cmp(&items[b].id))
        }),
        SortOrder::Perimeter => indices.sort_unstable_by(|&a, &b| {
            items[b]
                .perimeter()
                .cmp(&items[a].perimeter())
                .then_with(|| items[b].grid_area().cmp(&items[a].grid_area()))
                .then_with(|| items[a].id.cmp(&items[b].id))
        }),
        SortOrder::Height => indices.sort_unstable_by(|&a, &b| {
            items[b]
                .rh
                .cmp(&items[a].rh)
                .then_with(|| items[b].rw.cmp(&items[a].rw))
                .then_with(|| items[a].id.cmp(&items[b].id))
        }),
        SortOrder::Width => indices.sort_unstable_by(|&a, &b| {
            items[b]
                .rw
                .cmp(&items[a].rw)
                .then_with(|| items[b].rh.cmp(&items[a].rh))
                .then_with(|| items[a].id.cmp(&items[b].id))
        }),
        SortOrder::ShortSide => indices.sort_unstable_by(|&a, &b| {
            items[b]
                .min_side()
                .cmp(&items[a].min_side())
                .then_with(|| items[b].max_side().cmp(&items[a].max_side()))
                .then_with(|| items[a].id.cmp(&items[b].id))
        }),
        SortOrder::DiffSide => indices.sort_unstable_by(|&a, &b| {
            let da = items[a].rw.abs_diff(items[a].rh);
            let db = items[b].rw.abs_diff(items[b].rh);
            db.cmp(&da)
                .then_with(|| items[b].grid_area().cmp(&items[a].grid_area()))
                .then_with(|| items[a].id.cmp(&items[b].id))
        }),
    }
    indices
}
