# tex-packer-layout

[![crates.io](https://img.shields.io/crates/v/tex-packer-layout.svg)](https://crates.io/crates/tex-packer-layout)
[![docs.rs](https://docs.rs/tex-packer-layout/badge.svg)](https://docs.rs/tex-packer-layout)

Pure `#![no_std]` + `alloc` 2D rectangle packing and dynamic 2D atlas allocator kernel with **zero default runtime dependencies**, MSRV Rust `1.96`, and full `wasm32-unknown-unknown` compatibility.

## Highlights

- **Hard `PageConstraint::limit` invariant**: `Free`, `PowerOfTwo`, `Square`, `PowerOfTwoSquare`, and `MultipleOf(step)` sizing never expands past `limit`.
- **Co-page affinity groups**: `LayoutItem::with_page_group(u32)` keeps flipbook animation sets together on one atlas page, returning `LayoutError::GroupTooLarge` if a single group cannot fit within page capacity.
- **Monotonic deterministic offline tiers** (`Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`):
  - `Fast`: `rectpack2D` reverse-stack empty spaces + Wei et al. `Skyline-Fitness`
  - `Balanced`: `Fast` + multi-sort true maximal `MaxRects` + repaired `Skyline+WasteMap` + discrete non-monotonic-safe page-size search
  - `Thorough`: `Balanced` + `GlobalBestMaxRects` + Filtered Beam Search (`FBS+COA`) + `ContactPoint`
  - `Insane`: `Thorough` + bounded fixed-seed parallel ILS sequence optimization
- **Token-owned dynamic 2D allocators with in-place `grow()` & seeded `MaxRects`**: `BucketedShelfAllocator`, `SplitTreeGuillotineAllocator`, and `QuadtreeBuddyAllocator` returning instance-scoped opaque `AllocToken` handles consumed on `deallocate`, zero-invalidation `grow(new_size)` for lazy GPU glyph atlases, and `MaxRectsFreeSpace` for incremental page packing around pre-placed obstacles.

## Example

```rust
use tex_packer_layout::{
    BucketedShelfAllocator, DynamicAllocator, Extent, LayoutItem, LayoutOptions, PageConstraint,
    Search, pack,
};

let items = [
    LayoutItem::from_extent(0, Extent::new(128, 64)?).with_page_group(1),
    LayoutItem::from_extent(1, Extent::new(64, 64)?).with_page_group(1),
];
let opts = LayoutOptions {
    page: PageConstraint::fit_within(Extent::new(1024, 1024)?).power_of_two(),
    search: Search::Thorough,
    ..Default::default()
};
let plan = pack(&items, &opts)?;
assert_eq!(plan.pages().len(), 1);

// Dynamic allocator with zero-invalidation in-place growth
let mut alloc = BucketedShelfAllocator::new(Extent::new(256, 256)?);
let first = alloc.allocate(Extent::new(64, 64)?).unwrap();
alloc.grow(Extent::new(512, 512)?)?; // `first.token` and `first.rect` stay valid
assert!(alloc.deallocate(first.token));
```

## Cargo Features

- `default = []` (zero runtime dependencies, `#![no_std]` + `alloc`)
- `std`: Enables `std::error::Error` integration
- `parallel`: Enables deterministic `rayon` parallel candidate search (implies `std`)
