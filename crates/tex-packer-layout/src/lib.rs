#![no_std]
#![forbid(unsafe_code)]

//! Pure `no_std + alloc` 2D rectangle layout kernel and dynamic 2D atlas allocators.
//!
//! Default features carry zero external runtime dependencies and no clock or
//! filesystem access, making this crate directly embeddable in game engines,
//! UI renderers, and `wasm32-unknown-unknown` targets.

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

mod algorithms;
pub mod dynamic;
pub mod error;
pub mod geometry;
pub mod options;
pub mod plan;

pub use algorithms::pack;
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
