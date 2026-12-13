mod buddy;
mod guillotine;
mod shelf;

pub use buddy::QuadtreeBuddyAllocator;
pub use guillotine::SplitTreeGuillotineAllocator;
pub use shelf::BucketedShelfAllocator;

use core::sync::atomic::{AtomicU32, Ordering};

use crate::error::Result;
use crate::geometry::{Extent, Orientation, Rect};

static NEXT_INSTANCE_ID: AtomicU32 = AtomicU32::new(1);

#[inline]
pub(crate) fn next_allocator_instance_id() -> u16 {
    let raw = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
    let id = (raw as u16).wrapping_add(u16::from(raw as u16 == 0));
    if id == 0 { 1 } else { id }
}

#[inline]
pub(crate) const fn bump_generation(g: u32) -> u32 {
    let next = g.wrapping_add(1) & 0x00FF_FFFF;
    if next == 0 { 1 } else { next }
}

/// Opaque generational token returned by dynamic 2D allocators.
///
/// Encodes the allocator instance identity, internal slot, and 24-bit generation so
/// deallocation never guesses ownership from geometric coordinates, rejects cross-instance
/// misuse, and safely returns `false` for stale tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AllocToken(pub(crate) u64);

impl AllocToken {
    #[inline]
    pub(crate) const fn pack(instance: u16, slot: u32, generation: u32) -> Self {
        let s = (slot & 0x00FF_FFFF) as u64;
        let g = (generation & 0x00FF_FFFF) as u64;
        let inst = instance as u64;
        Self((inst << 48) | (g << 24) | s)
    }

    #[inline]
    pub(crate) const fn slot(self) -> u32 {
        (self.0 & 0x00FF_FFFF) as u32
    }

    #[inline]
    pub(crate) const fn generation(self) -> u32 {
        ((self.0 >> 24) & 0x00FF_FFFF) as u32
    }

    #[inline]
    pub(crate) const fn instance(self) -> u16 {
        (self.0 >> 48) as u16
    }

    /// Raw opaque representation for serialization or FFI storage.
    #[inline]
    pub const fn to_raw(self) -> u64 {
        self.0
    }
}

/// Successful allocation from a dynamic 2D allocator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DynamicAlloc {
    pub token: AllocToken,
    pub rect: Rect,
    pub orientation: Orientation,
}

/// Live occupancy and fragmentation telemetry for a dynamic 2D allocator.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DynamicStats {
    pub capacity_area: u128,
    pub allocated_area: u128,
    pub free_area: u128,
    pub free_blocks: usize,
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
    QuadtreeBuddy { min_tile: u32 },
}

/// Unified enum facade over the three `no_std` dynamic 2D allocators.
#[derive(Debug, Clone)]
pub enum DynamicAllocator {
    BucketedShelf(BucketedShelfAllocator),
    SplitTreeGuillotine(SplitTreeGuillotineAllocator),
    QuadtreeBuddy(QuadtreeBuddyAllocator),
}

impl DynamicAllocator {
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

    pub fn size(&self) -> Extent {
        match self {
            Self::BucketedShelf(a) => a.size(),
            Self::SplitTreeGuillotine(a) => a.size(),
            Self::QuadtreeBuddy(a) => a.size(),
        }
    }

    pub fn allocate(&mut self, size: Extent, allow_rotation: bool) -> Option<DynamicAlloc> {
        match self {
            Self::BucketedShelf(a) => a.allocate(size, allow_rotation),
            Self::SplitTreeGuillotine(a) => a.allocate(size, allow_rotation),
            Self::QuadtreeBuddy(a) => a.allocate(size, allow_rotation),
        }
    }

    pub fn deallocate(&mut self, token: AllocToken) -> bool {
        match self {
            Self::BucketedShelf(a) => a.deallocate(token),
            Self::SplitTreeGuillotine(a) => a.deallocate(token),
            Self::QuadtreeBuddy(a) => a.deallocate(token),
        }
    }

    pub fn clear(&mut self) {
        match self {
            Self::BucketedShelf(a) => a.clear(),
            Self::SplitTreeGuillotine(a) => a.clear(),
            Self::QuadtreeBuddy(a) => a.clear(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.stats().live_count == 0
    }

    pub fn stats(&self) -> DynamicStats {
        match self {
            Self::BucketedShelf(a) => a.stats(),
            Self::SplitTreeGuillotine(a) => a.stats(),
            Self::QuadtreeBuddy(a) => a.stats(),
        }
    }
}
