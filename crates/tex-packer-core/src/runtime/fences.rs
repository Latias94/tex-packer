use super::*;

pub(super) struct DeferredFree {
    pub(super) release_fence: u64,
    pub(super) page: PageHandle,
    pub(super) token: AllocToken,
    pub(super) allocation: Rect,
}

pub(super) struct RetiredPage {
    pub(super) release_fence: u64,
    pub(super) page: PageHandle,
}

impl RuntimeAtlas {
    /// Releases all deferred evictions whose `release_fence <= completed_fence` back to their
    /// underlying allocators and destroys any newly emptied trailing pages.
    pub fn advance_fence(&mut self, completed_fence: u64) -> usize {
        let mut reclaimed = 0usize;
        let mut i = 0;
        while i < self.deferred_frees.len() {
            if self.deferred_frees[i].release_fence <= completed_fence {
                let item = self.deferred_frees.swap_remove(i);
                self.reclaim_allocation(item.page, item.token, item.allocation, true);
                reclaimed += 1;
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < self.retired_pages.len() {
            if self.retired_pages[i].release_fence <= completed_fence {
                let retired = self.retired_pages.swap_remove(i);
                self.updates
                    .push(AtlasUpdate::DestroyPage { page: retired.page });
            } else {
                i += 1;
            }
        }
        self.prune_empty_pages();
        reclaimed
    }

    pub(super) fn reclaim_allocation(
        &mut self,
        page: PageHandle,
        token: AllocToken,
        allocation: Rect,
        from_deferred: bool,
    ) {
        if let Some(&p_idx) = self.page_index_by_handle.get(&page) {
            let live_page = &mut self.pages[p_idx];
            if from_deferred {
                live_page.deferred_refs = live_page.deferred_refs.saturating_sub(1);
            }
            live_page.allocator.deallocate(token);
            if self.options.clear_on_evict {
                for channel in 0..self.channels.len() {
                    self.clear_channel(p_idx, channel, allocation);
                }
            }
        }
    }
}
