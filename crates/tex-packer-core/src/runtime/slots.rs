use super::*;

use std::collections::BTreeSet;

/// Only live unpinned slots participate. Slot order resolves frame ties.
pub(super) type Lru = BTreeSet<(u64, u32)>;

pub(super) struct EntrySlot {
    pub(super) generation: u32,
    pub(super) active: bool,
    pub(super) page: PageHandle,
    pub(super) token: AllocToken,
    pub(super) content: Rect,
    pub(super) allocation: Rect,
    pub(super) orientation: Orientation,
    pub(super) last_used_frame: u64,
    pub(super) pinned: bool,
    pub(super) key: Option<Box<str>>,
}

impl RuntimeAtlas {
    /// Advances the internal LRU frame clock (`frame` is monotonic).
    #[inline]
    pub fn begin_frame(&mut self, frame: u64) {
        self.current_frame = self.current_frame.max(frame);
    }

    /// Returns the current LRU frame clock.
    #[inline]
    pub const fn current_frame(&self) -> u64 {
        self.current_frame
    }

    /// Marks `handle` as used in the current frame (`current_frame`).
    #[inline]
    pub fn touch(&mut self, handle: Handle) -> bool {
        let frame = self.current_frame;
        self.touch_at(handle, frame)
    }

    /// Marks `handle` as used at `frame` (monotonic per entry).
    #[inline]
    pub fn touch_at(&mut self, handle: Handle, frame: u64) -> bool {
        if handle.owner != self.owner {
            return false;
        }
        let Some(entry) = self.entries.get_mut(handle.slot as usize) else {
            return false;
        };
        if !entry.active || entry.generation != handle.generation {
            return false;
        }

        if frame > entry.last_used_frame {
            if !entry.pinned {
                self.lru.remove(&(entry.last_used_frame, handle.slot));
                self.lru.insert((frame, handle.slot));
            }
            entry.last_used_frame = frame;
        }
        true
    }

    /// Returns the frame number when `handle` was last inserted or touched.
    #[inline]
    pub fn last_used_frame(&self, handle: Handle) -> Option<u64> {
        if handle.owner != self.owner {
            return None;
        }
        let entry = self.entries.get(handle.slot as usize)?;
        if !entry.active || entry.generation != handle.generation {
            return None;
        }
        Some(entry.last_used_frame)
    }

    /// Protects a live entry from LRU eviction. Explicit eviction still succeeds.
    /// Returns false for a stale or foreign handle. Repeated calls are idempotent.
    pub fn pin(&mut self, handle: Handle) -> bool {
        self.set_pinned(handle, true)
    }

    /// Restores LRU eligibility with the entry's latest touch time. Returns false
    /// for a stale or foreign handle.
    pub fn unpin(&mut self, handle: Handle) -> bool {
        self.set_pinned(handle, false)
    }

    /// Returns whether the handle addresses a live, pinned entry in this atlas.
    pub fn is_pinned(&self, handle: Handle) -> bool {
        self.last_used_frame(handle).is_some() && self.entries[handle.slot as usize].pinned
    }

    fn set_pinned(&mut self, handle: Handle, pinned: bool) -> bool {
        let Some(frame) = self.last_used_frame(handle) else {
            return false;
        };
        let entry = &mut self.entries[handle.slot as usize];
        if entry.pinned != pinned {
            entry.pinned = pinned;
            if pinned {
                self.lru.remove(&(frame, handle.slot));
            } else {
                self.lru.insert((frame, handle.slot));
            }
        }
        true
    }

    /// Evicts up to `max_count` least-recently-used unpinned entries that have been idle for at least
    /// `min_idle_frames` (`current_frame - last_used_frame >= min_idle_frames`), deferring GPU
    /// allocator reclamation until `advance_fence` reaches `release_fence`.
    pub fn evict_lru(
        &mut self,
        max_count: usize,
        min_idle_frames: u64,
        release_fence: u64,
    ) -> Vec<Handle> {
        self.evict_oldest(max_count, u128::MAX, min_idle_frames, Some(release_fence))
    }

    /// Immediate (non-fenced) variant of [`Self::evict_lru`], for callers that have already
    /// guaranteed GPU fences covering all `min_idle_frames`-old entries have completed.
    pub fn evict_lru_immediate(&mut self, max_count: usize, min_idle_frames: u64) -> Vec<Handle> {
        self.evict_oldest(max_count, u128::MAX, min_idle_frames, None)
    }

    /// Evicts the coldest unpinned idle entries until at least `target_area` pixels of allocation area
    /// have been scheduled for release at `release_fence`.
    pub fn evict_lru_for_area(
        &mut self,
        target_area: u128,
        min_idle_frames: u64,
        release_fence: u64,
    ) -> Vec<Handle> {
        self.evict_oldest(
            usize::MAX,
            target_area,
            min_idle_frames,
            Some(release_fence),
        )
    }

    fn evict_oldest(
        &mut self,
        limit: usize,
        mut area: u128,
        min_idle: u64,
        fence: Option<u64>,
    ) -> Vec<Handle> {
        let mut evicted = Vec::new();
        while evicted.len() < limit && area > 0 {
            let Some(&(frame, slot)) = self.lru.first() else {
                break;
            };
            if self.current_frame.saturating_sub(frame) < min_idle {
                break;
            }
            let entry = &self.entries[slot as usize];
            let handle = Handle {
                owner: self.owner,
                slot,
                generation: entry.generation,
            };
            area = area.saturating_sub(entry.allocation.area());
            if !self.evict_with_fence(handle, fence) {
                break;
            }
            evicted.push(handle);
        }
        evicted
    }
    /// O(1), zero-allocation lookup of a live entry by generational handle.
    #[inline]
    pub fn resolve(&self, handle: Handle) -> Option<LiveRegion> {
        if handle.owner != self.owner {
            return None;
        }
        let entry = self.entries.get(handle.slot as usize)?;
        if !entry.active || entry.generation != handle.generation {
            return None;
        }
        let &page_idx = self.page_index_by_handle.get(&entry.page)?;
        let live_page = &self.pages[page_idx];
        let pw = live_page.size.width() as f32;
        let ph = live_page.size.height() as f32;
        let c = entry.content;
        Some(LiveRegion {
            page: entry.page,
            page_size: live_page.size,
            page_revision: live_page.revision,
            content: c,
            allocation: entry.allocation,
            orientation: entry.orientation,
            uv: [
                c.x as f32 / pw,
                c.y as f32 / ph,
                (c.x + c.w) as f32 / pw,
                (c.y + c.h) as f32 / ph,
            ],
        })
    }

    /// Looks up the current [`Handle`] for a keyed entry.
    pub fn handle_for_key(&self, key: &str) -> Option<Handle> {
        self.key_to_handle.get(key).copied()
    }

    /// Evicts `handle` immediately (equivalent to `evict(handle, 0)` + `advance_fence(0)`).
    pub fn evict_immediate(&mut self, handle: Handle) -> bool {
        self.evict_with_fence(handle, None)
    }

    /// Evicts `handle` logically right away (invalidating the handle immediately so stale
    /// lookups fail), while deferring physical allocator reuse until `advance_fence(completed)`
    /// reaches `release_fence` (preventing GPU in-flight frame hazards).
    pub fn evict(&mut self, handle: Handle, release_fence: u64) -> bool {
        self.evict_with_fence(handle, Some(release_fence))
    }

    /// Evicts a keyed entry immediately.
    pub fn evict_by_key(&mut self, key: &str) -> bool {
        let Some(handle) = self.key_to_handle.get(key).copied() else {
            return false;
        };
        self.evict_immediate(handle)
    }

    pub(super) fn register(
        &mut self,
        page_handle: PageHandle,
        dyn_alloc: tex_packer_layout::DynamicAlloc,
        content: Rect,
        allocation: Rect,
        key: Option<Box<str>>,
    ) -> Handle {
        let now = self.current_frame;
        let handle = if let Some(slot_idx) = self.free_entries.pop() {
            let slot = &mut self.entries[slot_idx as usize];
            slot.active = true;
            slot.page = page_handle;
            slot.token = dyn_alloc.token;
            slot.content = content;
            slot.allocation = allocation;
            slot.orientation = dyn_alloc.orientation;
            slot.last_used_frame = now;
            slot.pinned = false;
            slot.key = key.clone();
            Handle {
                owner: self.owner,
                slot: slot_idx,
                generation: slot.generation,
            }
        } else {
            let slot_idx = self.entries.len() as u32;
            self.entries.push(EntrySlot {
                generation: 1,
                active: true,
                page: page_handle,
                token: dyn_alloc.token,
                content,
                allocation,
                orientation: dyn_alloc.orientation,
                last_used_frame: now,
                pinned: false,
                key: key.clone(),
            });
            Handle {
                owner: self.owner,
                slot: slot_idx,
                generation: 1,
            }
        };

        if let Some(k) = key {
            self.key_to_handle.insert(k, handle);
        }
        self.live_count += 1;
        self.lru.insert((now, handle.slot));
        handle
    }
    fn evict_with_fence(&mut self, handle: Handle, release_fence: Option<u64>) -> bool {
        if handle.owner != self.owner {
            return false;
        }
        let Some(slot) = self.entries.get_mut(handle.slot as usize) else {
            return false;
        };
        if !slot.active || slot.generation != handle.generation {
            return false;
        }
        let (page, token, allocation, key) =
            (slot.page, slot.token, slot.allocation, slot.key.take());
        if !slot.pinned {
            self.lru.remove(&(slot.last_used_frame, handle.slot));
        }
        slot.pinned = false;
        slot.active = false;
        // Retire a slot permanently rather than reissue its first generation.
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            self.free_entries.push(handle.slot);
        }
        self.live_count -= 1;

        if let Some(k) = key {
            self.key_to_handle.remove(&k);
        }

        if let Some(fence) = release_fence {
            if let Some(&p_idx) = self.page_index_by_handle.get(&page) {
                self.pages[p_idx].deferred_refs += 1;
            }
            self.deferred_frees.push(DeferredFree {
                release_fence: fence,
                page,
                token,
                allocation,
            });
        } else {
            self.reclaim_allocation(page, token, allocation, false);
            self.prune_page(page);
        }
        true
    }
}
