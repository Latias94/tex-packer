//! Online allocation within a single pixel page. Keep each [`DynamicAlloc::token`]
//! for deallocation. A rectangle can be reused after release, so coordinates alone
//! cannot identify its current owner.

mod buddy;
mod guillotine;
mod shelf;

pub use buddy::QuadtreeBuddyAllocator;
pub use guillotine::SplitTreeGuillotineAllocator;
pub use shelf::BucketedShelfAllocator;

use core::sync::atomic::{AtomicU32, Ordering};

use crate::error::Result;
use crate::geometry::{Extent, Orientation, Rect};

// Allocate ranges lazily so most allocation requests touch no global state.
// Prefix exhaustion returns None instead of issuing a previously used ticket.
static NEXT_RANGE: AtomicU32 = AtomicU32::new(1);

#[derive(Debug, Default)]
struct TicketSource {
    next: u64,
}

impl Clone for TicketSource {
    fn clone(&self) -> Self {
        // Live slots are part of the snapshot, future allocations must diverge.
        Self::default()
    }
}

impl TicketSource {
    fn issue(&mut self) -> Option<u64> {
        if self.next as u32 == 0 {
            let mut range = NEXT_RANGE.load(Ordering::Relaxed);
            loop {
                match NEXT_RANGE.compare_exchange_weak(
                    range,
                    range.checked_add(1)?,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(observed) => range = observed,
                }
            }
            self.next = u64::from(range) << 32;
        }
        let ticket = self.next;
        self.next += 1;
        Some(ticket)
    }
}

/// Identity for one dynamic allocation. A clone inherits all live allocations
/// and their tokens. Allocations issued after cloning have independent identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AllocToken {
    slot: u32,
    generation: u64,
}

impl AllocToken {
    #[inline]
    const fn pack(slot: u32, generation: u64) -> Self {
        Self { slot, generation }
    }

    #[inline]
    const fn slot(self) -> u32 {
        self.slot
    }

    #[inline]
    const fn generation(self) -> u64 {
        self.generation
    }

    /// Process-local representation. Never persist it across runs.
    #[inline]
    pub const fn to_raw(self) -> u128 {
        ((self.generation as u128) << 32) | self.slot as u128
    }
}

/// Successful allocation from a dynamic 2D allocator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DynamicAlloc {
    /// Opaque identity to pass back when freeing this allocation.
    pub token: AllocToken,
    /// Allocated page pixels. Buddy tiles may exceed the requested dimensions.
    pub rect: Rect,
    /// How to orient the requested content inside the rectangle.
    pub orientation: Orientation,
}

/// Live occupancy and fragmentation telemetry for a dynamic 2D allocator.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DynamicStats {
    /// Usable page area in pixels, excluding untileable buddy margins.
    pub capacity_area: u128,
    /// Pixels in live rectangles, including any buddy tile rounding.
    pub allocated_area: u128,
    /// Pixels in free blocks. Fragmentation can prevent a request of this area from fitting.
    pub free_area: u128,
    /// Number of free bands, spans or tree blocks tracked by the strategy.
    pub free_blocks: usize,
    /// Number of outstanding allocations.
    pub live_count: usize,
}

/// Strategy selector for [`DynamicAllocator`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DynamicAllocatorKind {
    /// Height-bucketed shelves with empty-shelf vertical band reclamation.
    /// Best for glyphs, UI icons, and high-churn similarly sized sprites.
    #[default]
    BucketedShelf,
    /// Intrusive binary split-tree guillotine with `O(depth)` sibling coalescing.
    /// Best for mixed-size general dynamic textures.
    SplitTreeGuillotine,
    /// `O(log N)` 2D quadtree binary buddy allocator with instant 4-way coalescing.
    /// Best for power-of-two/quantized tiles (shadow maps, virtual texturing, decals).
    QuadtreeBuddy {
        /// Minimum square side in pixels. Use a power of two. Zero selects one pixel.
        min_tile: u32,
    },
}

/// Unified enum facade over the three `no_std` dynamic 2D allocators.
///
/// ```
/// use tex_packer_layout::{DynamicAllocator, DynamicAllocatorKind, Extent};
///
/// let mut page = DynamicAllocator::new(
///     DynamicAllocatorKind::BucketedShelf, Extent::new(32, 32)?,
/// )?;
/// let glyph = page.allocate(Extent::new(8, 12)?, false).unwrap();
/// page.grow(Extent::new(64, 32)?)?;
/// assert!(page.deallocate(glyph.token));
/// assert!(!page.deallocate(glyph.token)); // Already freed.
/// assert!(page.is_empty());
/// # Ok::<(), tex_packer_layout::LayoutError>(())
/// ```
#[derive(Debug, Clone)]
pub enum DynamicAllocator {
    /// Height buckets for similarly sized items.
    BucketedShelf(BucketedShelfAllocator),
    /// Binary splits for mixed rectangular sizes.
    SplitTreeGuillotine(SplitTreeGuillotineAllocator),
    /// Power-of-two square tiles with four-way merging.
    QuadtreeBuddy(QuadtreeBuddyAllocator),
}

impl DynamicAllocator {
    /// Creates an empty page. Invalid buddy tile sizes or excessive root counts fail.
    pub fn new(kind: DynamicAllocatorKind, size: Extent) -> Result<Self> {
        Ok(match kind {
            DynamicAllocatorKind::BucketedShelf => {
                Self::BucketedShelf(BucketedShelfAllocator::new(size))
            }
            DynamicAllocatorKind::SplitTreeGuillotine => {
                Self::SplitTreeGuillotine(SplitTreeGuillotineAllocator::new(size))
            }
            DynamicAllocatorKind::QuadtreeBuddy { min_tile } => {
                Self::QuadtreeBuddy(QuadtreeBuddyAllocator::new(size, min_tile)?)
            }
        })
    }

    /// Returns the current page dimensions in pixels.
    pub fn size(&self) -> Extent {
        match self {
            Self::BucketedShelf(a) => a.size(),
            Self::SplitTreeGuillotine(a) => a.size(),
            Self::QuadtreeBuddy(a) => a.size(),
        }
    }

    /// Expands the allocator in-place to `new_size` (`new_size.w >= old.w && new_size.h >= old.h`)
    /// without invalidating or moving any existing [`AllocToken`] or allocated [`Rect`].
    /// Returns an error on shrinkage or if a buddy expansion exceeds its root budget.
    pub fn grow(&mut self, new_size: Extent) -> Result<()> {
        match self {
            Self::BucketedShelf(a) => a.grow(new_size),
            Self::SplitTreeGuillotine(a) => a.grow(new_size),
            Self::QuadtreeBuddy(a) => a.grow(new_size),
        }
    }

    /// Reserves space or returns `None` if allocation fails. When permitted, shelf
    /// and guillotine strategies may swap the requested dimensions.
    pub fn allocate(&mut self, size: Extent, allow_rotation: bool) -> Option<DynamicAlloc> {
        match self {
            Self::BucketedShelf(a) => a.allocate(size, allow_rotation),
            Self::SplitTreeGuillotine(a) => a.allocate(size, allow_rotation),
            Self::QuadtreeBuddy(a) => a.allocate(size, allow_rotation),
        }
    }

    /// Releases a live allocation. Returns `false` for a stale or unrelated token.
    pub fn deallocate(&mut self, token: AllocToken) -> bool {
        match self {
            Self::BucketedShelf(a) => a.deallocate(token),
            Self::SplitTreeGuillotine(a) => a.deallocate(token),
            Self::QuadtreeBuddy(a) => a.deallocate(token),
        }
    }

    /// Releases all allocations and invalidates their tokens, retaining the page size.
    pub fn clear(&mut self) {
        match self {
            Self::BucketedShelf(a) => a.clear(),
            Self::SplitTreeGuillotine(a) => a.clear(),
            Self::QuadtreeBuddy(a) => a.clear(),
        }
    }

    /// Returns whether the page has no live allocations.
    pub fn is_empty(&self) -> bool {
        self.stats().live_count == 0
    }

    /// Reports live allocations, capacity and free space in pixels.
    pub fn stats(&self) -> DynamicStats {
        match self {
            Self::BucketedShelf(a) => a.stats(),
            Self::SplitTreeGuillotine(a) => a.stats(),
            Self::QuadtreeBuddy(a) => a.stats(),
        }
    }
}
