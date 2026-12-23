#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! Build GPU texture atlases from borrowed pixels, or manage a live texture cache.
//!
//! # Pack sprites
//!
//! [`PixelView`] borrows packed or strided rows. It supports 8-bit R, RG, RGB,
//! RGBA and BGRA, 16-bit normalized `R16` and `Rgba16`, and linear HDR `Rgba16F`.
//! [`f32_to_f16`] and [`f16_to_f32`] convert IEEE-754 `f16` bit patterns.
//!
//! ```
//! use tex_packer_core::{Atlas, Options, PixelView, SpriteInput, UvOrigin};
//!
//! // A transparent margin followed by a red pixel.
//! let pixels = PixelView::from_rgba8(2, 1, &[0, 0, 0, 0, 255, 0, 0, 255])?;
//! let sprites = [SpriteInput::single("spark", pixels).pivot(0.5, 0.5)];
//! let output = Atlas::pack(&sprites, &Options::default())?;
//! let spark = output.atlas.sprite("spark").unwrap();
//! assert_eq!(spark.source().crop.x, 1);
//! assert_eq!(spark.trimmed_pivot([0.5, 0.5]), [0.0, 0.5]);
//! let corners = spark.uv_quad(UvOrigin::TopLeft);
//! assert_eq!(corners[0], spark.local_px_to_uv(0.0, 0.0, UvOrigin::TopLeft));
//! # Ok::<(), tex_packer_core::TexPackerError>(())
//! ```
//!
//! [`Atlas::pack`] renders all pages. For large batches, [`Atlas::prepare`]
//! separates trimming and deduplication from layout, incremental placement
//! and rendering one page at a time. [`SpriteInfo`] stores each logical sprite's
//! source geometry. Identical sprites can share one physical [`Region`].
//!
//! # Materials and sampling
//!
//! Define synchronized PBR channels in [`Options::channels`]. Albedo, normals,
//! ORM and emissive maps share a crop and placement. By default the primary
//! alpha mask weights secondary mip samples and guides secondary-channel
//! dilation when alpha bleeding is enabled. [`SamplingOptions`] also controls
//! premultiplication, mip gutters and compression block alignment.
//!
//! Choose [`NormalRotation`] to match your tangent frame. `Disallow` keeps
//! the sprite upright, `SwizzleDirectX` and `SwizzleOpenGl` transform normal
//! components for opposite Y conventions, and `Preserve` rotates the image
//! with no component change.
//!
//! # Use and store the result
//!
//! [`SpriteView`] maps upright corners to UVs, adjusts pivots and nine-slice
//! insets after trimming, and builds a polygon mesh from an extracted convex
//! hull or a fallback quad. [`AnimationClip`] sequences timed sprite indices.
//! [`ChannelTextureBinding`] records files, array layout and [`GpuTextureFormat`].
//!
//! Store the atlas metadata separately from the textures. [`Atlas::to_bytes`]
//! and [`Atlas::from_bytes`] use the compact, zero-dependency `TPAT` v1 codec.
//! The default `serde` feature adds Native Schema v4 JSON, and `image` adds
//! image adapters. Optional `parallel` enables Rayon and `polygon-jagua` adds
//! irregular polygon nesting.
//!
//! # Update a live atlas
//!
//! [`runtime::RuntimeAtlas`] tracks synchronized channels with generational
//! handles, frame-based LRU eviction, deferred reuse and in-place growth.
//! Execute [`runtime::AtlasUpdate`] commands in order. For `wgpu` buffer-to-texture
//! copies use [`runtime::align_upload_rows`] with a 256-byte row alignment.

pub mod atlas;
pub mod binary;
pub mod channel;
pub mod compositing;
#[cfg(feature = "serde")]
pub mod document;
pub mod error;
pub mod pixel;
pub mod polygon;
pub mod prepare;
pub mod runtime;
pub mod sampling;

pub use atlas::{
    AnimationClip, AnimationDirection, AnimationFrame, Atlas, AtlasIndex, AtlasMeta, AtlasStats,
    ChannelTextureBinding, DuplicateKeys, EmptySpritePolicy, GpuTextureFormat, Options, PackOutput,
    PageInfo, Region, RenderedPage, SourceGeometry, SpriteInfo, SpriteMeshVertex,
    SpritePolygonMesh, SpriteView, TextureContainer, TrimMode, UvOrigin,
};
pub use binary::{BINARY_MAGIC, BINARY_VERSION};
pub use channel::{ChannelSemantic, ChannelSpec, NormalRotation, SpriteInput};
pub use compositing::NormalSwizzleDirection;
pub use error::{Result, TexPackerError};
pub use pixel::{ColorSpace, PixelBuffer, PixelFormat, PixelView, f16_to_f32, f32_to_f16};
pub use polygon::{PolygonOptions, SpritePolygon};
pub use prepare::{PreparedAtlas, RenderPlan};
pub use sampling::{AlphaMode, BleedScratch, GutterMode, SamplingOptions};
pub use tex_packer_layout::{
    AllocToken, DynamicAllocatorKind, Extent, Objective, Orientation, PageConstraint, PageShape,
    Rect, RotationPolicy, Search, Spacing,
};
