use alloc::vec;
use alloc::vec::Vec;

use super::{AllocToken, DynamicAlloc, DynamicStats, TicketSource};
use crate::error::{LayoutError, Result};
use crate::geometry::{Extent, Orientation, Rect};
use crate::options::prev_power_of_two;

/// Upper bound on initial/grown root tiles to prevent pathological extreme-aspect dimensions
/// (e.g. `3 × u32::MAX` with `min_tile = 1`) from allocating gigabytes of root nodes while
/// still comfortably supporting `65537 × 65536` strips (`65_537` roots).
const MAX_BUDDY_ROOTS: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuadState {
    Free,
    Split,
    Occupied,
    Recycled,
}

#[derive(Debug, Clone, Copy)]
struct QuadNode {
    x: u32,
    y: u32,
    level: u8,
    state: QuadState,
    parent: Option<u32>,
    children: [u32; 4],
    generation: u64,
    free_pos: u32,
}

/// `O(log N)` 2D Quadtree / Binary Buddy allocator for power-of-two and quantized GPU tiles.
///
/// Ideal for shadow-map atlases, virtual texturing physical pages, lightmaps, and decals:
/// - Zero external fragmentation across power-of-two size classes.
/// - Natural block alignment (`min_tile`, e.g. 4, 16, 32, or 64).
/// - Instant `O(log N)` 4-way buddy coalescing on deallocation.
/// - Non-square or non-power-of-two page dimensions are tiled cleanly into maximal
///   power-of-two square quadtree roots inside `size`.
#[derive(Debug, Clone)]
pub struct QuadtreeBuddyAllocator {
    tickets: TicketSource,
    size: Extent,
    min_tile: u32,
    tiled_w: u32,
    tiled_h: u32,
    /// Present when the entire tiled region is backed by a single power-of-two square root at `(0, 0)`.
    single_root: Option<u32>,
    max_level: u8,
    nodes: Vec<QuadNode>,
    /// Free leaf buckets indexed by `level` (`0..=max_level`).
    free_by_level: Vec<Vec<u32>>,
    recycled: Vec<u32>,
    capacity_area: u128,
    allocated_area: u128,
    free_area: u128,
    live_count: usize,
}

impl QuadtreeBuddyAllocator {
    /// Tiles a page with power-of-two squares. Zero `min_tile` selects one pixel.
    /// Returns an error if the minimum is not a power of two after normalization,
    /// exceeds either page dimension, or the partition needs too many roots.
    pub fn new(size: Extent, min_tile: u32) -> Result<Self> {
        let min_tile = min_tile.max(1);
        if !min_tile.is_power_of_two() {
            return Err(LayoutError::InvalidSpacing {
                reason: "QuadtreeBuddyAllocator min_tile must be a power of two",
            });
        }
        if size.width() < min_tile || size.height() < min_tile {
            return Err(LayoutError::InvalidPageConstraint {
                reason: "page size is smaller than QuadtreeBuddyAllocator min_tile",
            });
        }

        // Partition `size` into disjoint maximal power-of-two square roots (`>= min_tile`).
        let mut root_rects = Vec::new();
        tile_power_of_two_squares(
            0,
            0,
            size.width(),
            size.height(),
            min_tile,
            MAX_BUDDY_ROOTS,
            &mut root_rects,
        )
        .map_err(|_| LayoutError::InvalidPageConstraint {
            reason: "too many buddy roots",
        })?;
        if root_rects.is_empty() {
            return Err(LayoutError::InvalidPageConstraint {
                reason: "unable to form any quadtree tile inside page",
            });
        }
        let max_side = root_rects.iter().map(|r| r.w).max().unwrap_or(min_tile);
        let max_level = (max_side / min_tile).trailing_zeros() as u8;
        let mut free_by_level = vec![Vec::new(); max_level as usize + 1];
        let mut nodes = Vec::with_capacity(root_rects.len() * 4);
        let mut capacity_area = 0u128;

        let tiled_w = (size.width() / min_tile) * min_tile;
        let tiled_h = (size.height() / min_tile) * min_tile;
        let single_root = (root_rects.len() == 1
            && root_rects[0].x == 0
            && root_rects[0].y == 0
            && root_rects[0].w == tiled_w
            && root_rects[0].h == tiled_h)
            .then_some(0);

        for r in root_rects {
            let level = (r.w / min_tile).trailing_zeros() as u8;
            let id = nodes.len() as u32;
            let free_pos = free_by_level[level as usize].len() as u32;
            free_by_level[level as usize].push(id);
            nodes.push(QuadNode {
                x: r.x,
                y: r.y,
                level,
                state: QuadState::Free,
                parent: None,
                children: [u32::MAX; 4],
                generation: 1,
                free_pos,
            });
            capacity_area += r.area();
        }

        Ok(Self {
            tickets: TicketSource::default(),
            size,
            min_tile,
            tiled_w,
            tiled_h,
            single_root,
            max_level,
            nodes,
            free_by_level,
            recycled: Vec::new(),
            capacity_area,
            allocated_area: 0,
            free_area: capacity_area,
            live_count: 0,
        })
    }

    /// Returns the current page dimensions in pixels.
    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    /// Returns the smallest allocatable square side in pixels.
    #[inline]
    pub const fn min_tile(&self) -> u32 {
        self.min_tile
    }

    #[inline]
    const fn tile_size(&self, level: u8) -> u32 {
        self.min_tile << level
    }

    /// Expands the quadtree buddy allocator in-place to `new_size` while keeping every
    /// existing [`AllocToken`] and allocated [`Rect`] valid at its original coordinates.
    ///
    /// Power-of-two square doublings (e.g. `512×512 -> 1024×1024 -> 2048×2048`) wrap the
    /// existing root into the top-left quadrant of a larger parent so future deallocations
    /// coalesce 4-way all the way up to `new_size`. Non-square or non-power-of-two expansions
    /// tile the newly exposed L-shaped region into maximal power-of-two roots.
    pub fn grow(&mut self, new_size: Extent) -> Result<()> {
        let old_w = self.size.width();
        let old_h = self.size.height();
        let new_w = new_size.width();
        let new_h = new_size.height();
        if new_w < old_w || new_h < old_h {
            return Err(LayoutError::InvalidGrow {
                old_width: old_w,
                old_height: old_h,
                new_width: new_w,
                new_height: new_h,
            });
        }
        if new_w == old_w && new_h == old_h {
            return Ok(());
        }

        let new_tiled_w = (new_w / self.min_tile) * self.min_tile;
        let new_tiled_h = (new_h / self.min_tile) * self.min_tile;

        // Plan exact doubling steps + extra L-region tiles upfront so node capacity can be
        // checked atomically before mutating any state.
        let mut sim_w = self.tiled_w;
        let mut sim_h = self.tiled_h;
        let mut doublings = 0u8;
        if self.single_root.is_some() && sim_w == sim_h {
            while let Some(next_side) = sim_w.checked_mul(2)
                && next_side <= new_tiled_w
                && next_side <= new_tiled_h
            {
                sim_w = next_side;
                sim_h = next_side;
                doublings += 1;
            }
        }

        let doubling_nodes = usize::from(doublings) * 4;
        let max_extra = (u32::MAX as usize)
            .checked_sub(self.nodes.len())
            .and_then(|rem| rem.checked_sub(doubling_nodes))
            .map(|rem| rem.min(MAX_BUDDY_ROOTS))
            .ok_or(LayoutError::InvalidGrow {
                old_width: old_w,
                old_height: old_h,
                new_width: new_w,
                new_height: new_h,
            })?;

        let mut extra_rects = Vec::new();
        let grow_err = |_| LayoutError::InvalidGrow {
            old_width: old_w,
            old_height: old_h,
            new_width: new_w,
            new_height: new_h,
        };
        if new_tiled_w > sim_w && sim_h >= self.min_tile {
            tile_power_of_two_squares(
                sim_w,
                0,
                new_tiled_w - sim_w,
                sim_h,
                self.min_tile,
                max_extra,
                &mut extra_rects,
            )
            .map_err(grow_err)?;
        }
        if new_tiled_h > sim_h && new_tiled_w >= self.min_tile {
            tile_power_of_two_squares(
                0,
                sim_h,
                new_tiled_w,
                new_tiled_h - sim_h,
                self.min_tile,
                max_extra,
                &mut extra_rects,
            )
            .map_err(grow_err)?;
        }

        let mut needed_max_level = self.max_level;
        if let Some(root_id) = self.single_root
            && doublings > 0
        {
            let target_root_lvl = self.nodes[root_id as usize].level + doublings;
            needed_max_level = needed_max_level.max(target_root_lvl);
        }
        for r in &extra_rects {
            let lvl = (r.w / self.min_tile).trailing_zeros() as u8;
            needed_max_level = needed_max_level.max(lvl);
        }
        if needed_max_level > self.max_level {
            self.max_level = needed_max_level;
            self.free_by_level
                .resize_with(self.max_level as usize + 1, Vec::new);
        }

        // Apply power-of-two upward doublings on single root.
        for _ in 0..doublings {
            let old_root = self.single_root.expect("single root verified");
            let child_level = self.nodes[old_root as usize].level;
            let parent_level = child_level + 1;
            let half = self.tile_size(child_level);
            let parent_id = self.alloc_node(0, 0, parent_level, None);
            let tr = self.alloc_node(half, 0, child_level, Some(parent_id));
            let bl = self.alloc_node(0, half, child_level, Some(parent_id));
            let br = self.alloc_node(half, half, child_level, Some(parent_id));

            self.nodes[old_root as usize].parent = Some(parent_id);
            let parent = &mut self.nodes[parent_id as usize];
            parent.state = QuadState::Split;
            parent.children = [old_root, tr, bl, br];

            for &sib in &[br, bl, tr] {
                self.push_free(sib, child_level);
            }

            let added_area = 3u128 * (half as u128 * half as u128);
            self.capacity_area += added_area;
            self.free_area += added_area;
            self.single_root = Some(parent_id);

            // If the old root itself was completely free, collapse immediately into `parent_id`.
            if self.nodes[old_root as usize].state == QuadState::Free {
                self.coalesce_upwards(old_root);
            }
        }

        // Add any remaining L-shaped maximal POT roots.
        if !extra_rects.is_empty() {
            self.single_root = None;
            for r in extra_rects {
                let lvl = (r.w / self.min_tile).trailing_zeros() as u8;
                let id = self.alloc_node(r.x, r.y, lvl, None);
                self.push_free(id, lvl);
                let area = r.area();
                self.capacity_area += area;
                self.free_area += area;
            }
        }

        self.size = new_size;
        self.tiled_w = new_tiled_w;
        self.tiled_h = new_tiled_h;
        Ok(())
    }

    /// Releases all allocations and invalidates their tokens, retaining the page size.
    pub fn clear(&mut self) {
        let mut root_rects = Vec::new();
        let _ = tile_power_of_two_squares(
            0,
            0,
            self.size.width(),
            self.size.height(),
            self.min_tile,
            u32::MAX as usize,
            &mut root_rects,
        );
        let max_side = root_rects
            .iter()
            .map(|r| r.w)
            .max()
            .unwrap_or(self.min_tile);
        self.max_level = (max_side / self.min_tile).trailing_zeros() as u8;
        self.free_by_level
            .resize_with(self.max_level as usize + 1, Vec::new);
        for bucket in &mut self.free_by_level {
            bucket.clear();
        }
        self.recycled.clear();

        if self.nodes.len() < root_rects.len() {
            let missing = root_rects.len() - self.nodes.len();
            self.nodes.reserve(missing);
            for _ in 0..missing {
                self.nodes.push(QuadNode {
                    x: 0,
                    y: 0,
                    level: 0,
                    state: QuadState::Free,
                    parent: None,
                    children: [u32::MAX; 4],
                    generation: 1,
                    free_pos: u32::MAX,
                });
            }
        }

        let mut capacity_area = 0u128;
        for (idx, node) in self.nodes.iter_mut().enumerate() {
            if idx < root_rects.len() {
                let r = root_rects[idx];
                let level = (r.w / self.min_tile).trailing_zeros() as u8;
                let free_pos = self.free_by_level[level as usize].len() as u32;
                self.free_by_level[level as usize].push(idx as u32);
                node.x = r.x;
                node.y = r.y;
                node.level = level;
                node.state = QuadState::Free;
                node.parent = None;
                node.children = [u32::MAX; 4];
                node.free_pos = free_pos;
                capacity_area += r.area();
            } else {
                node.state = QuadState::Recycled;
                node.parent = None;
                node.children = [u32::MAX; 4];
                node.free_pos = u32::MAX;
                self.recycled.push(idx as u32);
            }
        }

        self.tiled_w = (self.size.width() / self.min_tile) * self.min_tile;
        self.tiled_h = (self.size.height() / self.min_tile) * self.min_tile;
        self.single_root = (root_rects.len() == 1
            && root_rects[0].x == 0
            && root_rects[0].y == 0
            && root_rects[0].w == self.tiled_w
            && root_rects[0].h == self.tiled_h)
            .then_some(0);
        self.capacity_area = capacity_area;
        self.allocated_area = 0;
        self.free_area = capacity_area;
        self.live_count = 0;
    }

    /// Reserves a power-of-two square covering both dimensions, or `None` on failure.
    /// Square tiles always keep the content upright, regardless of rotation permission.
    pub fn allocate(&mut self, req: Extent, _allow_rotation: bool) -> Option<DynamicAlloc> {
        // Quadtree cells are squares of side `min_tile << level`.
        let needed_side = req
            .max_side()
            .max(self.min_tile)
            .checked_next_power_of_two()?;
        let ratio = needed_side / self.min_tile;
        let target_level = ratio.trailing_zeros() as u8;
        if target_level > self.max_level {
            return None;
        }

        // Find smallest level >= target_level with an available free node.
        let mut found_level = None;
        for lvl in target_level..=self.max_level {
            if !self.free_by_level[lvl as usize].is_empty() {
                found_level = Some(lvl);
                break;
            }
        }
        let mut cur_level = found_level?;
        let additional = 4 * usize::from(cur_level - target_level);
        if self.nodes.len() > u32::MAX as usize - additional {
            return None;
        }
        let ticket = self.tickets.issue()?;
        let mut cur_id = self.pop_free(cur_level);

        // Split down to `target_level` in O(log N).
        while cur_level > target_level {
            let child_level = cur_level - 1;
            let half = self.tile_size(child_level);
            let (px, py) = (self.nodes[cur_id as usize].x, self.nodes[cur_id as usize].y);
            let offsets = [(0, 0), (half, 0), (0, half), (half, half)];
            let mut kids = [0u32; 4];
            for (k, &(ox, oy)) in offsets.iter().enumerate() {
                kids[k] = self.alloc_node(px + ox, py + oy, child_level, Some(cur_id));
            }
            let parent = &mut self.nodes[cur_id as usize];
            parent.state = QuadState::Split;
            parent.children = kids;

            // Push 3 siblings into free bucket (in reverse so top-left/top-right order stays tidy).
            for &sib in kids[1..].iter().rev() {
                self.push_free(sib, child_level);
            }
            cur_id = kids[0];
            cur_level = child_level;
        }

        let side = self.tile_size(target_level);
        let node = &mut self.nodes[cur_id as usize];
        node.state = QuadState::Occupied;
        let rect = Rect::new(node.x, node.y, side, side);
        node.generation = ticket;
        let token = AllocToken::pack(cur_id, ticket);

        let block_area = rect.area();
        self.allocated_area += block_area;
        self.free_area -= block_area;
        self.live_count += 1;

        Some(DynamicAlloc {
            token,
            rect,
            orientation: Orientation::Upright,
        })
    }

    /// Releases a live allocation. Returns `false` for a stale or unrelated token.
    pub fn deallocate(&mut self, token: AllocToken) -> bool {
        let id = token.slot();
        let Some(node) = self.nodes.get_mut(id as usize) else {
            return false;
        };
        if node.state != QuadState::Occupied || node.generation != token.generation() {
            return false;
        }
        let lvl = node.level;
        let side = self.min_tile << lvl;
        let block_area = side as u128 * side as u128;

        node.state = QuadState::Free;
        self.allocated_area -= block_area;
        self.free_area += block_area;
        self.live_count -= 1;

        self.push_free(id, lvl);
        self.coalesce_upwards(id);
        true
    }

    fn coalesce_upwards(&mut self, mut cur: u32) {
        while let Some(parent_id) = self.nodes[cur as usize].parent {
            let parent = self.nodes[parent_id as usize];
            debug_assert_eq!(parent.state, QuadState::Split);
            let kids = parent.children;
            if kids
                .iter()
                .all(|&k| self.nodes[k as usize].state == QuadState::Free)
            {
                let child_level = self.nodes[kids[0] as usize].level;
                for &k in &kids {
                    self.remove_free(k, child_level);
                    self.recycle_node(k);
                }
                let p = &mut self.nodes[parent_id as usize];
                let p_lvl = p.level;
                p.state = QuadState::Free;
                p.children = [u32::MAX; 4];
                self.push_free(parent_id, p_lvl);
                cur = parent_id;
            } else {
                break;
            }
        }
    }

    fn alloc_node(&mut self, x: u32, y: u32, level: u8, parent: Option<u32>) -> u32 {
        if let Some(id) = self.recycled.pop() {
            let node = &mut self.nodes[id as usize];
            node.x = x;
            node.y = y;
            node.level = level;
            node.state = QuadState::Free;
            node.parent = parent;
            node.children = [u32::MAX; 4];
            node.free_pos = u32::MAX;
            id
        } else {
            let id = self.nodes.len() as u32;
            self.nodes.push(QuadNode {
                x,
                y,
                level,
                state: QuadState::Free,
                parent,
                children: [u32::MAX; 4],
                generation: 1,
                free_pos: u32::MAX,
            });
            id
        }
    }

    fn recycle_node(&mut self, id: u32) {
        let node = &mut self.nodes[id as usize];
        node.state = QuadState::Recycled;
        node.parent = None;
        node.children = [u32::MAX; 4];
        node.free_pos = u32::MAX;
        self.recycled.push(id);
    }

    fn push_free(&mut self, id: u32, level: u8) {
        let bucket = &mut self.free_by_level[level as usize];
        let pos = bucket.len() as u32;
        bucket.push(id);
        self.nodes[id as usize].free_pos = pos;
    }

    fn pop_free(&mut self, level: u8) -> u32 {
        let id = self.free_by_level[level as usize]
            .pop()
            .expect("non-empty free bucket");
        self.nodes[id as usize].free_pos = u32::MAX;
        id
    }

    fn remove_free(&mut self, id: u32, level: u8) {
        let pos = self.nodes[id as usize].free_pos as usize;
        let bucket = &mut self.free_by_level[level as usize];
        debug_assert!(pos < bucket.len() && bucket[pos] == id);
        let last = bucket.pop().expect("non-empty bucket");
        if pos < bucket.len() {
            bucket[pos] = last;
            self.nodes[last as usize].free_pos = pos as u32;
        }
        self.nodes[id as usize].free_pos = u32::MAX;
    }

    /// Reports live allocations, capacity and free space in pixels.
    pub fn stats(&self) -> DynamicStats {
        let free_blocks = self.free_by_level.iter().map(Vec::len).sum();
        DynamicStats {
            capacity_area: self.capacity_area,
            allocated_area: self.allocated_area,
            free_area: self.free_area,
            free_blocks,
            live_count: self.live_count,
        }
    }
}

/// Counts how many maximal power-of-two squares `tile_power_of_two_squares` would emit without
/// allocating, returning `Err` immediately once the running count exceeds `limit`.
fn count_power_of_two_squares(w: u32, h: u32, min_tile: u32, limit: usize) -> Result<usize> {
    let mut stack = vec![(w, h)];
    let mut total = 0usize;
    while let Some((rw, rh)) = stack.pop() {
        if rw < min_tile || rh < min_tile {
            continue;
        }
        let side = prev_power_of_two(rw.min(rh));
        if side < min_tile {
            continue;
        }
        if rw >= rh {
            let count = (rw / side) as usize;
            total = total.saturating_add(count);
            if total > limit {
                return Err(LayoutError::InvariantViolation {
                    reason: "quadtree buddy root count exceeds node capacity",
                });
            }
            let span_w = (rw / side) * side;
            if rw > span_w {
                stack.push((rw - span_w, side));
            }
            if rh > side {
                stack.push((rw, rh - side));
            }
        } else {
            let count = (rh / side) as usize;
            total = total.saturating_add(count);
            if total > limit {
                return Err(LayoutError::InvariantViolation {
                    reason: "quadtree buddy root count exceeds node capacity",
                });
            }
            let span_h = (rh / side) * side;
            if rh > span_h {
                stack.push((side, rh - span_h));
            }
            if rw > side {
                stack.push((rw - side, rh));
            }
        }
    }
    Ok(total)
}

/// Iteratively decomposes a rectangle `[x, x+w) × [y, y+h)` into disjoint maximal power-of-two
/// squares `>= min_tile` using an explicit stack and batched strip emission (zero recursion depth),
/// pre-counting in O(log max(w, h)) before allocating so extreme inputs fail instantaneously.
fn tile_power_of_two_squares(
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    min_tile: u32,
    max_rects: usize,
    out: &mut Vec<Rect>,
) -> Result<()> {
    let rem = max_rects.saturating_sub(out.len());
    let needed = count_power_of_two_squares(w, h, min_tile, rem)?;
    if needed == 0 {
        return Ok(());
    }
    out.try_reserve(needed)
        .map_err(|_| LayoutError::InvariantViolation {
            reason: "quadtree buddy allocation capacity exceeded",
        })?;

    let mut stack = vec![(x, y, w, h)];
    while let Some((rx, ry, rw, rh)) = stack.pop() {
        if rw < min_tile || rh < min_tile {
            continue;
        }
        let side = prev_power_of_two(rw.min(rh));
        if side < min_tile {
            continue;
        }
        if rw >= rh {
            let count = rw / side;
            let span_w = count * side;
            for i in 0..count {
                out.push(Rect::new(rx + i * side, ry, side, side));
            }
            if rw > span_w {
                stack.push((rx + span_w, ry, rw - span_w, side));
            }
            if rh > side {
                stack.push((rx, ry + side, rw, rh - side));
            }
        } else {
            let count = rh / side;
            let span_h = count * side;
            for i in 0..count {
                out.push(Rect::new(rx, ry + i * side, side, side));
            }
            if rh > span_h {
                stack.push((rx, ry + span_h, side, rh - span_h));
            }
            if rw > side {
                stack.push((rx + side, ry, rw - side, rh));
            }
        }
    }
    Ok(())
}
