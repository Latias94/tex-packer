#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! Deterministic rectangle packing and dynamic allocation for 2D texture pages.
//!
//! This `#![no_std]` crate uses `alloc` and has zero third-party runtime dependencies
//! by default. It requires Rust 1.96 and supports `wasm32-unknown-unknown`. The
//! optional `parallel` feature enables Rayon and `std` for offline search.
//!
//! # Pack a batch
//!
//! Give each [`LayoutItem`] a unique ID and its unpadded pixel dimensions. Use
//! [`LayoutItem::with_page_group`] to keep related items on one page. Even when
//! rounding to a square, power of two or block multiple, [`pack`] treats each
//! dimension of [`PageConstraint::limit`] as a hard upper bound.
//!
//! ```
//! use tex_packer_layout::{pack, Extent, LayoutItem, LayoutOptions, PageConstraint};
//!
//! let frames = [
//!     LayoutItem::new(0, 24, 16)?.with_page_group(7),
//!     LayoutItem::new(1, 20, 16)?.with_page_group(7),
//! ];
//! let options = LayoutOptions {
//!     page: PageConstraint::fit_within(Extent::new(100, 80)?).power_of_two(),
//!     ..Default::default()
//! };
//! let plan = pack(&frames, &options)?;
//! assert_eq!(plan.page_placements(0).len(), 2);
//! assert!(options.page.is_valid_page_size(plan.pages()[0].size()));
//! # Ok::<(), tex_packer_layout::LayoutError>(())
//! ```
//!
//! [`Search`] tiers nest as `Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`. Increasing
//! effort cannot worsen the score for the same [`Objective`]. Identical inputs
//! and settings, including the seed, give identical layouts across thread counts.
//!
//! # Allocate as items arrive
//!
//! Choose [`BucketedShelfAllocator`] for glyphs, [`SplitTreeGuillotineAllocator`]
//! for mixed sizes or [`QuadtreeBuddyAllocator`] for square tiles. Keep each
//! [`AllocToken`] to free its allocation. [`DynamicAllocator::grow`] expands the
//! page in place, preserving all live tokens and pixel coordinates.

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

mod algorithms;
pub mod dynamic;
pub mod error;
pub mod geometry;
pub mod options;
pub mod plan;

pub use algorithms::{MaxRectsFreeSpace, pack};
pub use dynamic::{
    AllocToken, BucketedShelfAllocator, DynamicAlloc, DynamicAllocator, DynamicAllocatorKind,
    DynamicStats, QuadtreeBuddyAllocator, SplitTreeGuillotineAllocator,
};
pub use error::{LayoutError, Result};
pub use geometry::{Extent, Orientation, Rect, Spacing};
pub use options::{
    LayoutItem, LayoutOptions, Objective, PageConstraint, PageShape, RotationPolicy, Search,
};
pub use plan::{LayoutPage, LayoutPlan, LayoutStats, Placement};
