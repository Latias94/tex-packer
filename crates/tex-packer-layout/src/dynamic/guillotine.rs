use alloc::vec;
use alloc::vec::Vec;

use super::{AllocToken, DynamicAlloc, DynamicStats, TicketSource};
use crate::error::{LayoutError, Result};
use crate::geometry::{Extent, Orientation, Rect};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeState {
    Free,
    Split,
    Occupied,
    Recycled,
}

#[derive(Debug, Clone, Copy)]
struct TreeNode {
    rect: Rect,
    parent: Option<u32>,
    left: Option<u32>,
    right: Option<u32>,
    state: NodeState,
    generation: u64,
    /// Position inside `free_leaves` when `state == NodeState::Free`, enabling O(1) swap-remove.
    free_list_pos: u32,
}

/// Intrusive binary split-tree Guillotine allocator with `O(depth)` sibling coalescing.
///
/// Every split internal node owns exactly two disjoint child rectangles whose union equals
/// the parent rectangle. Freeing a leaf node walks up the parent chain and immediately merges
/// free sibling pairs in `O(tree_depth)` without any global `O(F²)` or `O(F³)` scanning.
#[derive(Debug, Clone)]
pub struct SplitTreeGuillotineAllocator {
    tickets: TicketSource,
    size: Extent,
    root: u32,
    nodes: Vec<TreeNode>,
    free_leaves: Vec<u32>,
    recycled_nodes: Vec<u32>,
    allocated_area: u128,
    free_area: u128,
    live_count: usize,
}

type GuillotineFit = ((u128, u32, u32, u32), u32, u32, u32, bool);

impl SplitTreeGuillotineAllocator {
    /// Creates a single free root covering the page.
    pub fn new(size: Extent) -> Self {
        let root_rect = Rect::from_extent(0, 0, size);
        let root = TreeNode {
            rect: root_rect,
            parent: None,
            left: None,
            right: None,
            state: NodeState::Free,
            generation: 1,
            free_list_pos: 0,
        };
        Self {
            tickets: TicketSource::default(),
            size,
            root: 0,
            nodes: vec![root],
            free_leaves: vec![0],
            recycled_nodes: Vec::new(),
            allocated_area: 0,
            free_area: size.area(),
            live_count: 0,
        }
    }

    /// Returns the current page dimensions in pixels.
    #[inline]
    pub const fn size(&self) -> Extent {
        self.size
    }

    /// Expands the split-tree guillotine allocator in-place to `new_size` by wrapping the
    /// current root with newly available right/bottom free strips. All existing [`AllocToken`]s
    /// and coordinates remain valid, and freeing all legacy blocks coalesces back to a single
    /// full-size root.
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
        let dw = new_w - old_w;
        let dh = new_h - old_h;
        let needed_nodes = (usize::from(dw > 0) + usize::from(dh > 0)) * 2;
        if self.nodes.len() > u32::MAX as usize - needed_nodes {
            return Err(LayoutError::InvariantViolation {
                reason: "split-tree guillotine node index space exhausted during grow",
            });
        }

        let old_area = self.size.area();
        let new_area = new_size.area();
        let root_idx = self.root as usize;

        if self.live_count == 0 && self.nodes[root_idx].state == NodeState::Free {
            self.nodes[root_idx].rect = Rect::from_extent(0, 0, new_size);
            self.size = new_size;
            self.free_area = new_area;
            return Ok(());
        }

        let mut cur_root = self.root;
        if dw > 0 {
            let new_root = self.alloc_node(Rect::new(0, 0, new_w, old_h), None, NodeState::Split);
            let right = self.alloc_node(
                Rect::new(old_w, 0, dw, old_h),
                Some(new_root),
                NodeState::Free,
            );
            self.nodes[cur_root as usize].parent = Some(new_root);
            self.attach_children(new_root, cur_root, right);
            self.add_to_free_list(right);
            cur_root = new_root;
        }
        if dh > 0 {
            let new_root = self.alloc_node(Rect::new(0, 0, new_w, new_h), None, NodeState::Split);
            let bottom = self.alloc_node(
                Rect::new(0, old_h, new_w, dh),
                Some(new_root),
                NodeState::Free,
            );
            self.nodes[cur_root as usize].parent = Some(new_root);
            self.attach_children(new_root, cur_root, bottom);
            self.add_to_free_list(bottom);
            cur_root = new_root;
        }

        self.root = cur_root;
        self.size = new_size;
        self.free_area += new_area - old_area;
        Ok(())
    }

    /// Releases all allocations and invalidates their tokens, retaining the page size.
    pub fn clear(&mut self) {
        self.root = 0;
        self.free_leaves.clear();
        self.recycled_nodes.clear();
        for (idx, node) in self.nodes.iter_mut().enumerate() {
            if idx == 0 {
                node.rect = Rect::from_extent(0, 0, self.size);
                node.parent = None;
                node.left = None;
                node.right = None;
                node.state = NodeState::Free;
                node.free_list_pos = 0;
            } else {
                node.parent = None;
                node.left = None;
                node.right = None;
                node.state = NodeState::Recycled;
                self.recycled_nodes.push(idx as u32);
            }
        }
        self.free_leaves.push(0);
        self.allocated_area = 0;
        self.free_area = self.size.area();
        self.live_count = 0;
    }

    /// Splits a free rectangle to fit the request, optionally rotated, or returns `None` on failure.
    pub fn allocate(&mut self, req: Extent, allow_rotation: bool) -> Option<DynamicAlloc> {
        // A two-axis split creates at most four new nodes.
        if self.nodes.len() > u32::MAX as usize - 4 {
            return None;
        }
        let rw = req.width();
        let rh = req.height();
        let req_area = req.area();
        if req_area > self.free_area {
            return None;
        }

        // Best-Area-Fit with Best-Short-Side tie-break.
        let mut best: Option<GuillotineFit> = None;
        for &node_id in &self.free_leaves {
            let fr = self.nodes[node_id as usize].rect;
            if fr.w >= rw && fr.h >= rh {
                let area_fit = fr.area() - req_area;
                let short_fit = (fr.w - rw).min(fr.h - rh);
                let key = (area_fit, short_fit, fr.y, fr.x);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((key, node_id, rw, rh, false));
                }
            }
            if allow_rotation && rw != rh && fr.w >= rh && fr.h >= rw {
                let area_fit = fr.area() - req_area;
                let short_fit = (fr.w - rh).min(fr.h - rw);
                let key = (area_fit, short_fit, fr.y, fr.x);
                if best.is_none_or(|(bk, ..)| key < bk) {
                    best = Some((key, node_id, rh, rw, true));
                }
            }
        }

        let (_, chosen_id, pw, ph, rot) = best?;
        let ticket = self.tickets.issue()?;
        self.remove_from_free_list(chosen_id);

        let fr = self.nodes[chosen_id as usize].rect;
        let dw = fr.w - pw;
        let dh = fr.h - ph;

        let occupied_id = match (dw > 0, dh > 0) {
            (false, false) => {
                // Exact fit!
                self.nodes[chosen_id as usize].state = NodeState::Occupied;
                chosen_id
            }
            (true, false) => {
                // Vertical split: [occupied | right_free]
                let occ = self.alloc_node(
                    Rect::new(fr.x, fr.y, pw, ph),
                    Some(chosen_id),
                    NodeState::Occupied,
                );
                let right = self.alloc_node(
                    Rect::new(fr.x + pw, fr.y, dw, fr.h),
                    Some(chosen_id),
                    NodeState::Free,
                );
                self.attach_children(chosen_id, occ, right);
                self.add_to_free_list(right);
                occ
            }
            (false, true) => {
                // Horizontal split: [occupied / bottom_free]
                let occ = self.alloc_node(
                    Rect::new(fr.x, fr.y, pw, ph),
                    Some(chosen_id),
                    NodeState::Occupied,
                );
                let bottom = self.alloc_node(
                    Rect::new(fr.x, fr.y + ph, fr.w, dh),
                    Some(chosen_id),
                    NodeState::Free,
                );
                self.attach_children(chosen_id, occ, bottom);
                self.add_to_free_list(bottom);
                occ
            }
            (true, true) => {
                // Split along shorter leftover axis (SLAS): keeps larger contiguous rectangle intact.
                if dh < dw {
                    // Horizontal cut first: top strip `fr.w x ph`, bottom strip `fr.w x dh`
                    let top_strip = self.alloc_node(
                        Rect::new(fr.x, fr.y, fr.w, ph),
                        Some(chosen_id),
                        NodeState::Split,
                    );
                    let bottom = self.alloc_node(
                        Rect::new(fr.x, fr.y + ph, fr.w, dh),
                        Some(chosen_id),
                        NodeState::Free,
                    );
                    self.attach_children(chosen_id, top_strip, bottom);
                    self.add_to_free_list(bottom);

                    let occ = self.alloc_node(
                        Rect::new(fr.x, fr.y, pw, ph),
                        Some(top_strip),
                        NodeState::Occupied,
                    );
                    let right = self.alloc_node(
                        Rect::new(fr.x + pw, fr.y, dw, ph),
                        Some(top_strip),
                        NodeState::Free,
                    );
                    self.attach_children(top_strip, occ, right);
                    self.add_to_free_list(right);
                    occ
                } else {
                    // Vertical cut first: left strip `pw x fr.h`, right strip `dw x fr.h`
                    let left_strip = self.alloc_node(
                        Rect::new(fr.x, fr.y, pw, fr.h),
                        Some(chosen_id),
                        NodeState::Split,
                    );
                    let right = self.alloc_node(
                        Rect::new(fr.x + pw, fr.y, dw, fr.h),
                        Some(chosen_id),
                        NodeState::Free,
                    );
                    self.attach_children(chosen_id, left_strip, right);
                    self.add_to_free_list(right);

                    let occ = self.alloc_node(
                        Rect::new(fr.x, fr.y, pw, ph),
                        Some(left_strip),
                        NodeState::Occupied,
                    );
                    let bottom = self.alloc_node(
                        Rect::new(fr.x, fr.y + ph, pw, dh),
                        Some(left_strip),
                        NodeState::Free,
                    );
                    self.attach_children(left_strip, occ, bottom);
                    self.add_to_free_list(bottom);
                    occ
                }
            }
        };

        let occ_node = &mut self.nodes[occupied_id as usize];
        occ_node.generation = ticket;
        let token = AllocToken::pack(occupied_id, ticket);
        let rect = occ_node.rect;
        self.allocated_area += req_area;
        self.free_area -= req_area;
        self.live_count += 1;

        Some(DynamicAlloc {
            token,
            rect,
            orientation: if rot {
                Orientation::Rotated90Cw
            } else {
                Orientation::Upright
            },
        })
    }

    /// Releases a live allocation. Returns `false` for a stale or unrelated token.
    pub fn deallocate(&mut self, token: AllocToken) -> bool {
        let node_id = token.slot();
        let Some(node) = self.nodes.get_mut(node_id as usize) else {
            return false;
        };
        if node.state != NodeState::Occupied || node.generation != token.generation() {
            return false;
        }
        let area = node.rect.area();
        node.state = NodeState::Free;
        self.allocated_area -= area;
        self.free_area += area;
        self.live_count -= 1;

        self.add_to_free_list(node_id);
        self.coalesce_upwards(node_id);
        true
    }

    fn coalesce_upwards(&mut self, mut cur: u32) {
        while let Some(parent_id) = self.nodes[cur as usize].parent {
            let parent = self.nodes[parent_id as usize];
            debug_assert_eq!(parent.state, NodeState::Split);
            let (Some(left), Some(right)) = (parent.left, parent.right) else {
                break;
            };
            if self.nodes[left as usize].state == NodeState::Free
                && self.nodes[right as usize].state == NodeState::Free
            {
                self.remove_from_free_list(left);
                self.remove_from_free_list(right);
                self.recycle_node(left);
                self.recycle_node(right);

                let p = &mut self.nodes[parent_id as usize];
                p.left = None;
                p.right = None;
                p.state = NodeState::Free;
                self.add_to_free_list(parent_id);
                cur = parent_id;
            } else {
                break;
            }
        }
    }

    fn alloc_node(&mut self, rect: Rect, parent: Option<u32>, state: NodeState) -> u32 {
        if let Some(id) = self.recycled_nodes.pop() {
            let node = &mut self.nodes[id as usize];
            node.rect = rect;
            node.parent = parent;
            node.left = None;
            node.right = None;
            node.state = state;
            node.free_list_pos = u32::MAX;
            id
        } else {
            let id = self.nodes.len() as u32;
            self.nodes.push(TreeNode {
                rect,
                parent,
                left: None,
                right: None,
                state,
                generation: 1,
                free_list_pos: u32::MAX,
            });
            id
        }
    }

    fn attach_children(&mut self, parent: u32, left: u32, right: u32) {
        let p = &mut self.nodes[parent as usize];
        p.state = NodeState::Split;
        p.left = Some(left);
        p.right = Some(right);
    }

    fn recycle_node(&mut self, id: u32) {
        let node = &mut self.nodes[id as usize];
        node.parent = None;
        node.left = None;
        node.right = None;
        node.state = NodeState::Recycled;
        node.free_list_pos = u32::MAX;
        self.recycled_nodes.push(id);
    }

    #[inline]
    fn add_to_free_list(&mut self, id: u32) {
        let pos = self.free_leaves.len() as u32;
        self.free_leaves.push(id);
        self.nodes[id as usize].free_list_pos = pos;
    }

    #[inline]
    fn remove_from_free_list(&mut self, id: u32) {
        let pos = self.nodes[id as usize].free_list_pos as usize;
        debug_assert!(pos < self.free_leaves.len() && self.free_leaves[pos] == id);
        let last = self.free_leaves.pop().expect("non-empty free_leaves");
        if pos < self.free_leaves.len() {
            self.free_leaves[pos] = last;
            self.nodes[last as usize].free_list_pos = pos as u32;
        }
        self.nodes[id as usize].free_list_pos = u32::MAX;
    }

    /// Reports live allocations, capacity and free space in pixels.
    pub fn stats(&self) -> DynamicStats {
        DynamicStats {
            capacity_area: self.size.area(),
            allocated_area: self.allocated_area,
            free_area: self.free_area,
            free_blocks: self.free_leaves.len(),
            live_count: self.live_count,
        }
    }
}
