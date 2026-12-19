use alloc::vec;
use alloc::vec::Vec;

use super::{AllocToken, DynamicAlloc, DynamicStats, TicketSource};
use crate::error::{LayoutError, Result};
use crate::geometry::{Extent, Orientation, Rect};
use crate::options::prev_power_of_two;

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
        tile_power_of_two_squares(0, 0, size.width(), size.height(), min_tile, &mut root_rects);
        if root_rects.is_empty() {
            return Err(LayoutError::InvalidPageConstraint {
                reason: "unable to form any quadtree tile inside page",
            });
        }

        if root_rects.len() > u32::MAX as usize {
            return Err(LayoutError::InvalidPageConstraint {
                reason: "too many buddy roots",
            });
        }
        let max_side = root_rects.iter().map(|r| r.w).max().unwrap_or(min_tile);
        let max_level = (max_side / min_tile).trailing_zeros() as u8;
        let mut free_by_level = vec![Vec::new(); max_level as usize + 1];
        let mut nodes = Vec::with_capacity(root_rects.len() * 4);
        let mut capacity_area = 0u128;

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

    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    #[inline]
    pub const fn min_tile(&self) -> u32 {
        self.min_tile
    }

    #[inline]
    const fn tile_size(&self, level: u8) -> u32 {
        self.min_tile << level
    }

    pub fn clear(&mut self) {
        let mut root_rects = Vec::new();
        tile_power_of_two_squares(
            0,
            0,
            self.size.width(),
            self.size.height(),
            self.min_tile,
            &mut root_rects,
        );
        for bucket in &mut self.free_by_level {
            bucket.clear();
        }
        self.recycled.clear();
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
            } else {
                node.state = QuadState::Recycled;
                node.parent = None;
                node.children = [u32::MAX; 4];
                node.free_pos = u32::MAX;
                self.recycled.push(idx as u32);
            }
        }
        self.allocated_area = 0;
        self.free_area = self.capacity_area;
        self.live_count = 0;
    }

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

/// Iteratively decomposes a rectangle `[x, x+w) × [y, y+h)` into disjoint maximal power-of-two
/// squares `>= min_tile` using an explicit stack and batched strip emission (zero recursion depth).
fn tile_power_of_two_squares(x: u32, y: u32, w: u32, h: u32, min_tile: u32, out: &mut Vec<Rect>) {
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
}
