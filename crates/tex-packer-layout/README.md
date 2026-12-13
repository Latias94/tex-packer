# tex-packer-layout

Pure `#![no_std]` + `alloc` 2D rectangle packing and dynamic 2D atlas allocator kernel with **zero default runtime dependencies** and full `wasm32-unknown-unknown` compatibility.

## Highlights

- **Hard `PageConstraint::limit` invariant**: `Free`, `PowerOfTwo`, `Square`, `PowerOfTwoSquare`, and `MultipleOf(step)` sizing never expands past `limit`.
- **Monotonic deterministic offline tiers** (`Fast ⊂ Balanced ⊂ Thorough ⊂ Insane`):
  - `Fast`: `rectpack2D` reverse-stack empty spaces + Wei et al. `Skyline-Fitness`
  - `Balanced`: `Fast` + multi-sort true maximal `MaxRects` + repaired `Skyline+WasteMap` + discrete non-monotonic-safe page-size search
  - `Thorough`: `Balanced` + `GlobalBestMaxRects` + Filtered Beam Search (`FBS+COA`) + `ContactPoint`
  - `Insane`: `Thorough` + bounded fixed-seed ILS/BRKGA sequence optimization
- **Token-owned dynamic 2D allocators**: `BucketedShelf`, `SplitTreeGuillotine`, and `QuadtreeBuddy` returning instance-scoped opaque `AllocToken` handles consumed on `deallocate`.

## Example

```rust
use tex_packer_layout::{Extent, LayoutItem, LayoutOptions, PageConstraint, Search, pack};

let items = [
    LayoutItem::from_extent(0, Extent::new(128, 64)?),
    LayoutItem::from_extent(1, Extent::new(64, 64)?),
];
let opts = LayoutOptions {
    page: PageConstraint::fit_within(Extent::new(1024, 1024)?).power_of_two(),
    search: Search::Thorough,
    ..Default::default()
};
let plan = pack(&items, &opts)?;
assert_eq!(plan.pages().len(), 1);
```

## Cargo Features

- `default = []` (zero runtime dependencies, `#![no_std]` + `alloc`)
- `parallel`: Enables deterministic `rayon` parallel candidate search (requires `std`)
- `serde`: Enables serialization for layout geometry and constraint types
