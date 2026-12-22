#![forbid(unsafe_code)]

//! GPU-aware texture atlas engine built on top of [`tex_packer_layout`].
//!
//! Capabilities:
//! - Zero-copy borrowed [`PixelView`] (`R8`, `Rg8`, `Rgb8`, `Rgba8`, `Bgra8`) with optional `image` adapters.
//! - Multi-channel PBR [`SpriteInput`] packing (e.g. Albedo + Normal + ORM) under one shared layout with
//!   automatic tangent-space normal rotation safety.
//! - GPU sampling safety: alpha bleeding, premultiplied alpha, per-sprite mipmap chains, and block alignment.
//! - Tight convex-hull sprite polygon extraction (plus optional `polygon-jagua` irregular nesting via `jagua-rs`).
//! - Independent generational-handle [`runtime::RuntimeAtlas`] emitting GPU [`runtime::AtlasUpdate`] command streams.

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
    AnimationClip, AnimationDirection, AnimationFrame, Atlas, AtlasMeta, AtlasStats,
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
