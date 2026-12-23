//! Offline packing options, atlas metadata and rendered textures. Resolve a logical
//! key with [`Atlas::sprite`] to join its source geometry with a physical region
//! and page. [`PackOutput`] also owns the pixel buffers for each channel.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use tex_packer_layout::{
    Extent, Objective, Orientation, PageConstraint, Rect, RotationPolicy, Search, Spacing,
};

use crate::channel::{ChannelSpec, SpriteInput};
use crate::error::{Result, TexPackerError};
use crate::pixel::{ColorSpace, DEFAULT_MAX_BUFFER_BYTES, PixelBuffer, PixelFormat};
use crate::polygon::{PolygonOptions, SpritePolygon};
use crate::prepare::PreparedAtlas;
use crate::sampling::SamplingOptions;

/// How fully transparent sprites are handled when alpha trimming is enabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EmptySpritePolicy {
    /// Keep the full original dimensions untrimmed.
    #[default]
    Keep,
    /// Collapse to a genuine 1×1 fully transparent pixel (`[0, 0, 0, 0]`).
    TransparentPixel,
    /// Omit the sprite from the packed atlas.
    Skip,
}

/// Alpha trimming configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TrimMode {
    /// Retain the entire original canvas.
    None,
    /// Crop to the bounding box of primary pixels above an alpha threshold.
    Alpha {
        /// Exclusive alpha cutoff on a 0–255 scale, zero by default.
        threshold: u8,
        /// Fallback when no pixel passes the cutoff. Defaults to keeping the canvas.
        empty: EmptySpritePolicy,
    },
}

impl Default for TrimMode {
    fn default() -> Self {
        Self::Alpha {
            threshold: 0,
            empty: EmptySpritePolicy::Keep,
        }
    }
}

/// Policy for duplicate sprite keys during offline packing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum DuplicateKeys {
    /// Reject duplicate sprite keys upfront (recommended for asset pipelines).
    #[default]
    Error,
    /// Preserve duplicate labels in input order (addressed by sprite index).
    Preserve,
}

/// Unified, directly-editable options for offline texture atlas packing.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// Page shape and hard limits, initially up to 2048 × 2048 pixels.
    pub page: PageConstraint,
    /// Base pixel reservations before sampling requirements increase alignment or gutters.
    pub spacing: Spacing,
    /// Global quarter-turn permission, enabled by default and subject to channel constraints.
    pub rotation: RotationPolicy,
    /// Candidate ranking, minimizing page count first by default.
    pub objective: Objective,
    /// Deterministic layout effort, initially [`Search::Balanced`].
    pub search: Search,
    /// Primary alpha crop policy. Defaults to trimming zero-alpha borders.
    pub trim: TrimMode,
    /// Filtering, mipmap and texture block settings applied across channels.
    pub sampling: SamplingOptions,
    /// Output channels to pack synchronously under one shared geometric layout.
    /// Defaults to a single sRGB RGBA8 `"albedo"` channel.
    pub channels: Vec<ChannelSpec>,
    /// How to handle repeated logical keys. Defaults to rejection.
    pub duplicate_keys: DuplicateKeys,
    /// Content-based deduplication across all configured channels.
    pub deduplicate: bool,
    /// Optional conservative convex-hull polygon extraction per sprite.
    pub extract_polygons: Option<PolygonOptions>,
    /// Maximum page count, or `None` for no limit (the default).
    pub max_pages: Option<u32>,
    /// Maximum single-buffer allocation ceiling in bytes (OOM safety guard).
    pub max_buffer_bytes: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            page: PageConstraint::default(),
            spacing: Spacing::default(),
            rotation: RotationPolicy::Allowed,
            objective: Objective::MinimizePages,
            search: Search::Balanced,
            trim: TrimMode::default(),
            sampling: SamplingOptions::default(),
            channels: vec![ChannelSpec::albedo()],
            duplicate_keys: DuplicateKeys::Error,
            deduplicate: true,
            extract_polygons: None,
            max_pages: None,
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES,
        }
    }
}

/// Source reconstruction geometry linking a cropped sprite back to its original canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceGeometry {
    /// Width and height of the untrimmed source in pixels.
    pub original: Extent,
    /// Half-open rectangle retained from the original canvas, before atlas rotation.
    pub crop: Rect,
}

impl SourceGeometry {
    /// Returns `true` ONLY when trimming actually removed at least one pixel from `original`.
    #[inline]
    pub const fn is_trimmed(self) -> bool {
        self.crop.x != 0
            || self.crop.y != 0
            || self.crop.w != self.original.width()
            || self.crop.h != self.original.height()
    }
}

/// One physical page in an [`Atlas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageInfo {
    /// Zero-based position in [`Atlas::pages`].
    pub index: u32,
    /// Full-resolution dimensions shared by every channel, in pixels.
    pub size: Extent,
    pub(crate) regions_range: Range<usize>,
}

impl PageInfo {
    /// Returns the half-open range of this page in [`Atlas::regions`].
    #[inline]
    pub fn region_range(&self) -> Range<usize> {
        self.regions_range.clone()
    }
}

/// One unique physical placement on a page (shared by all identical-content sprite aliases).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Region {
    /// Zero-based index of the containing page.
    pub page_index: u32,
    /// Oriented sprite pixels in page coordinates, excluding the gutter.
    pub content: Rect,
    /// Reserved page rectangle including extrusion, gap and alignment padding.
    pub allocation: Rect,
    /// Transform from the upright crop to the stored content.
    pub orientation: Orientation,
}

/// One logical sprite record preserving original input order and reconstruction metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct SpriteInfo {
    /// Logical name supplied by the caller.
    pub key: Box<str>,
    /// Zero-based position in [`Atlas::regions`], shared by aliases.
    pub region_index: u32,
    /// Unrotated canvas and crop for reconstructing the source sprite.
    pub source: SourceGeometry,
    /// Optional pivot normalized against the untrimmed canvas.
    pub pivot: Option<[f32; 2]>,
    /// Optional `[left, top, right, bottom]` insets in original source pixels.
    pub nine_slice: Option<[u32; 4]>,
    /// Optional hull in upright, crop-local pixel coordinates.
    pub polygon: Option<SpritePolygon>,
}

impl SpriteInfo {
    /// Borrows the logical sprite name.
    #[inline]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Returns whether the crop differs from the full source canvas.
    #[inline]
    pub const fn trimmed(&self) -> bool {
        self.source.is_trimmed()
    }
}

/// Texture V-axis origin convention for normalized UV helper methods.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum UvOrigin {
    /// `v = 0.0` at the top of the image (`wgpu`, Vulkan, DirectX, Metal).
    #[default]
    TopLeft,
    /// `v = 0.0` at the bottom of the image (OpenGL).
    BottomLeft,
}

/// One vertex of a ready-to-render tight sprite polygon mesh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpriteMeshVertex {
    /// Pivot-relative 2D position in original source pixels (Y-down image space).
    pub pos_px: [f32; 2],
    /// Normalized atlas texture coordinates `[u, v]`.
    pub uv: [f32; 2],
}

/// Ready-to-render triangle-fan mesh generated from a sprite's tight convex polygon (or quad fallback).
#[derive(Debug, Clone, PartialEq)]
pub struct SpritePolygonMesh {
    /// Boundary vertices with pivot-relative positions and normalized UVs.
    pub vertices: Vec<SpriteMeshVertex>,
    /// Zero-based vertex indices, three per triangle.
    pub indices: Vec<u16>,
}

/// Zero-cost resolved view joining a logical [`SpriteInfo`] with its physical [`Region`] and [`PageInfo`].
#[derive(Debug, Clone, Copy)]
pub struct SpriteView<'a> {
    /// Zero-based logical index in [`Atlas::sprite_infos`].
    pub index: usize,
    /// Logical record, including the source crop and pivot.
    pub sprite: &'a SpriteInfo,
    /// Physical placement, possibly shared with other sprites.
    pub region: &'a Region,
    /// Containing page, used to normalize texture coordinates.
    pub page: &'a PageInfo,
}

impl<'a> SpriteView<'a> {
    /// Returns the logical sprite name.
    #[inline]
    pub fn key(&self) -> &'a str {
        self.sprite.key()
    }

    /// Returns the zero-based page number for all channels.
    #[inline]
    pub const fn page_index(&self) -> u32 {
        self.page.index
    }

    /// Returns full-resolution page dimensions in pixels.
    #[inline]
    pub const fn page_size(&self) -> Extent {
        self.page.size
    }

    /// Returns the oriented page rectangle to sample, excluding padding.
    #[inline]
    pub const fn content(&self) -> Rect {
        self.region.content
    }

    /// Returns the entire reserved rectangle in page pixels.
    #[inline]
    pub const fn allocation(&self) -> Rect {
        self.region.allocation
    }

    /// Returns the rotation from upright source to page.
    #[inline]
    pub const fn orientation(&self) -> Orientation {
        self.region.orientation
    }

    /// Returns whether the source crop excludes any part of the canvas.
    #[inline]
    pub const fn trimmed(&self) -> bool {
        self.sprite.trimmed()
    }

    /// Returns original dimensions and the upright source-space crop.
    #[inline]
    pub const fn source(&self) -> SourceGeometry {
        self.sprite.source
    }

    /// Returns the optional pivot normalized to the original canvas.
    #[inline]
    pub const fn pivot(&self) -> Option<[f32; 2]> {
        self.sprite.pivot
    }

    /// Returns the original `[left, top, right, bottom]` pixel insets, if supplied.
    #[inline]
    pub const fn nine_slice(&self) -> Option<[u32; 4]> {
        self.sprite.nine_slice
    }

    /// Borrows the optional polygon in upright crop-local pixels.
    #[inline]
    pub fn polygon(&self) -> Option<&'a SpritePolygon> {
        self.sprite.polygon.as_ref()
    }

    /// Maps a continuous coordinate `(lx, ly)` in cropped unrotated sprite pixel space
    /// `[0..crop.w, 0..crop.h]` to normalized atlas UV `[u, v]`, automatically accounting for
    /// [`Orientation::Rotated90Cw`] and [`UvOrigin`].
    #[inline]
    pub fn local_px_to_uv(&self, lx: f32, ly: f32, origin: UvOrigin) -> [f32; 2] {
        let pw = self.page.size.width() as f32;
        let ph = self.page.size.height() as f32;
        let c = self.region.content;
        let (ax, ay) = match self.region.orientation {
            Orientation::Upright => (c.x as f32 + lx, c.y as f32 + ly),
            Orientation::Rotated90Cw => {
                // `dst(xx, yy) = src(yy, sh - 1 - xx)` => continuous `(lx, ly) -> (sh - ly, lx)`.
                let sh = self.sprite.source.crop.h as f32;
                (c.x as f32 + (sh - ly), c.y as f32 + lx)
            }
        };
        let u = ax / pw;
        let v = match origin {
            UvOrigin::TopLeft => ay / ph,
            UvOrigin::BottomLeft => 1.0 - ay / ph,
        };
        [u, v]
    }

    /// Returns normalized GPU UV bounds `[u0, v0, u1, v1]` in `[0.0, 1.0]` using [`UvOrigin::TopLeft`].
    #[inline]
    pub fn uv_rect(&self) -> [f32; 4] {
        self.uv_rect_with_origin(UvOrigin::TopLeft)
    }

    /// Returns normalized GPU UV bounds `[u0, v0, u1, v1]` with explicit [`UvOrigin`].
    ///
    /// Note that for [`UvOrigin::BottomLeft`], `v0` corresponds to the bottom edge of the
    /// placed atlas rectangle and `v1` to the top edge (`v0 <= v1`).
    #[inline]
    pub fn uv_rect_with_origin(&self, origin: UvOrigin) -> [f32; 4] {
        let pw = self.page.size.width() as f32;
        let ph = self.page.size.height() as f32;
        let c = self.region.content;
        let u0 = c.x as f32 / pw;
        let u1 = (c.x + c.w) as f32 / pw;
        match origin {
            UvOrigin::TopLeft => [u0, c.y as f32 / ph, u1, (c.y + c.h) as f32 / ph],
            UvOrigin::BottomLeft => [u0, 1.0 - (c.y + c.h) as f32 / ph, u1, 1.0 - c.y as f32 / ph],
        }
    }

    /// Returns the 4 corner UVs `[TopLeft, TopRight, BottomRight, BottomLeft]` in logical
    /// upright sprite order, automatically permuting corners for [`Orientation::Rotated90Cw`].
    #[inline]
    pub fn uv_quad(&self, origin: UvOrigin) -> [[f32; 2]; 4] {
        self.uv_quad_with_inset(origin, 0.0)
    }

    /// Like [`Self::uv_quad`], but contracts the UV quad inward by `inset_px` logical pixels
    /// on all four sides (clamped safely below half the shortest crop side) to prevent
    /// edge sampling bleed when no extrusion gutter is used.
    #[inline]
    pub fn uv_quad_with_inset(&self, origin: UvOrigin, inset_px: f32) -> [[f32; 2]; 4] {
        let cw = self.sprite.source.crop.w as f32;
        let ch = self.sprite.source.crop.h as f32;
        let max_inset = (cw.min(ch) * 0.5 - 1e-4).max(0.0);
        let inset = if inset_px.is_finite() {
            inset_px.clamp(0.0, max_inset)
        } else {
            0.0
        };
        let x0 = inset;
        let y0 = inset;
        let x1 = cw - inset;
        let y1 = ch - inset;
        [
            self.local_px_to_uv(x0, y0, origin),
            self.local_px_to_uv(x1, y0, origin),
            self.local_px_to_uv(x1, y1, origin),
            self.local_px_to_uv(x0, y1, origin),
        ]
    }

    /// Converts the sprite's normalized source pivot (or `fallback`, e.g. `[0.5, 0.5]`) into
    /// normalized coordinates relative to the trimmed `crop` rectangle.
    ///
    /// Values may lie outside `[0.0, 1.0]` when the original pivot falls inside trimmed
    /// transparent margins—preserving exact animation anchor stability.
    #[inline]
    pub fn trimmed_pivot(&self, fallback: [f32; 2]) -> [f32; 2] {
        let p = self.sprite.pivot.unwrap_or(fallback);
        let orig_w = self.sprite.source.original.width() as f32;
        let orig_h = self.sprite.source.original.height() as f32;
        let crop = self.sprite.source.crop;
        [
            (p[0] * orig_w - crop.x as f32) / crop.w as f32,
            (p[1] * orig_h - crop.y as f32) / crop.h as f32,
        ]
    }

    /// Returns the trimmed sprite bounding box `[min_x, min_y, max_x, max_y]` in source pixels
    /// relative to the sprite's pivot (Y-down image space), ready to build `Sprite3d` / 2D quads.
    #[inline]
    pub fn trimmed_bounds_px(&self, fallback_pivot: [f32; 2]) -> [f32; 4] {
        let p = self.sprite.pivot.unwrap_or(fallback_pivot);
        let px = p[0] * self.sprite.source.original.width() as f32;
        let py = p[1] * self.sprite.source.original.height() as f32;
        let crop = self.sprite.source.crop;
        let min_x = crop.x as f32 - px;
        let min_y = crop.y as f32 - py;
        [min_x, min_y, min_x + crop.w as f32, min_y + crop.h as f32]
    }

    /// Adjusts source-space 9-slice insets `[left, top, right, bottom]` into trimmed `crop`
    /// pixel coordinates, saturating at `0` and clamping so opposite edges never cross.
    #[inline]
    pub fn trimmed_nine_slice(&self) -> Option<[u32; 4]> {
        let [l, t, r, b] = self.sprite.nine_slice?;
        let orig_w = self.sprite.source.original.width();
        let orig_h = self.sprite.source.original.height();
        let crop = self.sprite.source.crop;
        let trim_l = crop.x;
        let trim_t = crop.y;
        let trim_r = orig_w.saturating_sub(crop.x.saturating_add(crop.w));
        let trim_b = orig_h.saturating_sub(crop.y.saturating_add(crop.h));

        let nl = l.saturating_sub(trim_l).min(crop.w);
        let nr = r.saturating_sub(trim_r).min(crop.w.saturating_sub(nl));
        let nt = t.saturating_sub(trim_t).min(crop.h);
        let nb = b.saturating_sub(trim_b).min(crop.h.saturating_sub(nt));
        Some([nl, nt, nr, nb])
    }

    /// Builds a ready-to-render triangle-fan mesh (`(pos_px, uv)` + `u16` indices) from the
    /// sprite's extracted [`SpritePolygon`], or from the exact trimmed quad when no polygon was
    /// extracted. Positions are in pivot-relative source pixels (Y-down), and UVs automatically
    /// handle [`Orientation::Rotated90Cw`] and [`UvOrigin`].
    pub fn polygon_mesh(&self, origin: UvOrigin, fallback_pivot: [f32; 2]) -> SpritePolygonMesh {
        let p = self.sprite.pivot.unwrap_or(fallback_pivot);
        let px = p[0] * self.sprite.source.original.width() as f32;
        let py = p[1] * self.sprite.source.original.height() as f32;
        let crop = self.sprite.source.crop;

        let local_pts: Vec<[f32; 2]> = match &self.sprite.polygon {
            Some(poly) if poly.vertices.len() >= 3 && poly.vertices.len() <= u16::MAX as usize => {
                poly.vertices.clone()
            }
            _ => {
                let cw = crop.w as f32;
                let ch = crop.h as f32;
                vec![[0.0, 0.0], [cw, 0.0], [cw, ch], [0.0, ch]]
            }
        };

        let n = local_pts.len();
        let mut vertices = Vec::with_capacity(n);
        for [lx, ly] in local_pts {
            vertices.push(SpriteMeshVertex {
                pos_px: [crop.x as f32 + lx - px, crop.y as f32 + ly - py],
                uv: self.local_px_to_uv(lx, ly, origin),
            });
        }

        let mut indices = Vec::with_capacity(n.saturating_sub(2) * 3);
        for i in 1..n.saturating_sub(1) {
            indices.push(0);
            indices.push(i as u16);
            indices.push((i + 1) as u16);
        }

        SpritePolygonMesh { vertices, indices }
    }
}

/// Descriptive run metadata preserved in native v4 atlas documents.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AtlasMeta {
    /// Name of the application that produced this atlas.
    pub app: String,
    /// Producer version, independent of the persistence schema version.
    pub version: String,
    /// Effective `[border, gap, extrude, align]` in pixels after sampling adjustments.
    pub spacing: [u32; 4], // [border, gap, extrude, align]
    /// Number of mip levels including the full-resolution base.
    pub mip_levels: u32,
    /// Whether to propagate colors into transparent texels.
    pub alpha_bleed: bool,
    /// Resolved alpha cutoff on a 0–255 scale for bleeding and masking.
    pub bleed_threshold: u8,
    /// Whether primary alpha guides secondary dilation and mip filtering.
    pub mask_secondary_channels: bool,
    /// Whether eligible color textures store premultiplied alpha.
    pub premultiplied_alpha: bool,
}

impl Default for AtlasMeta {
    fn default() -> Self {
        Self {
            app: "tex-packer".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            spacing: [0, 2, 0, 1],
            mip_levels: 1,
            alpha_bleed: false,
            bleed_threshold: 0,
            mask_secondary_channels: true,
            premultiplied_alpha: false,
        }
    }
}

/// Rich offline atlas metrics separating logical sprites, physical regions, and GPU memory.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AtlasStats {
    /// Physical page count, independent of channel count.
    pub num_pages: usize,
    /// Number of synchronized texture channels per page.
    pub num_channels: usize,
    /// Logical sprites retained after filtering.
    pub num_sprites: usize,
    /// Distinct physical placements after deduplication.
    pub num_regions: usize,
    /// Extra logical sprites sharing regions, equal to sprite count minus region count.
    pub num_aliases: usize,
    /// Physical placements stored with a clockwise quarter turn.
    pub num_rotated_regions: usize,
    /// Logical sprites whose crop differs from the original canvas.
    pub num_trimmed_sprites: usize,
    /// Base-level pixels across all pages, counted once per page.
    pub page_area: u128,
    /// Base-level content pixels, counted once per physical region.
    pub content_area: u128,
    /// Base-level pixels reserved by regions, including spacing.
    pub allocation_area: u128,
    /// Content area divided by page area, as a fraction.
    pub content_occupancy: f64,
    /// Reserved area divided by page area, as a fraction.
    pub allocation_occupancy: f64,
    /// Estimated GPU texture bytes across all pages, channels, and mip levels.
    ///
    /// Uses exact block-compressed byte sizes when [`Atlas::textures`] records concrete
    /// [`GpuTextureFormat`] bindings, falling back to uncompressed [`PixelFormat`] sizes
    /// for in-memory / unpublished atlases.
    pub estimated_gpu_bytes: u128,
}

/// Encoded texture container format written alongside an [`Atlas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum TextureContainer {
    /// PNG image for an individual page.
    Png,
    /// WebP image for an individual page.
    Webp,
    /// KTX 2 container for a page or texture array.
    Ktx2,
}

impl TextureContainer {
    /// Returns the lowercase container name used as a file extension.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Ktx2 => "ktx2",
        }
    }
}

/// Concrete GPU texture storage format for a published atlas channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum GpuTextureFormat {
    /// One 8-bit normalized red component.
    R8Unorm,
    /// One 8-bit component with sRGB encoding.
    R8Srgb,
    /// Two 8-bit normalized components in RG order.
    Rg8Unorm,
    /// Two 8-bit components in RG order with sRGB encoding.
    Rg8Srgb,
    /// Three 8-bit normalized RGB components.
    Rgb8Unorm,
    /// Three 8-bit sRGB components.
    Rgb8Srgb,
    /// Four 8-bit normalized components in RGBA order.
    Rgba8Unorm,
    /// 8-bit sRGB color with linear alpha in RGBA order.
    Rgba8Srgb,
    /// Four 8-bit normalized components in BGRA order.
    Bgra8Unorm,
    /// 8-bit sRGB color with linear alpha in BGRA order.
    Bgra8Srgb,
    /// One 16-bit normalized red component.
    R16Unorm,
    /// Four 16-bit normalized components in RGBA order.
    Rgba16Unorm,
    /// 16-bit sRGB color with linear alpha in RGBA order.
    Rgba16Srgb,
    /// Four linear binary16 components for HDR textures.
    Rgba16Float,
    /// BC4 single-channel normalized 4 × 4 blocks.
    Bc4Unorm,
    /// BC5 two-channel normalized 4 × 4 blocks, often used for normal maps.
    Bc5Unorm,
    /// BC6H unsigned floating-point RGB blocks for HDR color.
    Bc6hUfloat,
    /// BC7 linear RGBA blocks.
    Bc7Unorm,
    /// BC7 blocks with sRGB color and linear alpha.
    Bc7Srgb,
    /// Basis Universal UASTC 4 × 4 blocks for transcoding.
    Uastc,
    /// ASTC linear RGBA with a 4 × 4 footprint.
    Astc4x4Unorm,
    /// ASTC sRGB color with a 4 × 4 footprint.
    Astc4x4Srgb,
}

impl GpuTextureFormat {
    /// Maps an uncompressed `(PixelFormat, ColorSpace)` pair to its GPU texture format.
    #[inline]
    pub const fn from_uncompressed(format: PixelFormat, color_space: ColorSpace) -> Self {
        match (format, color_space) {
            (PixelFormat::R8, ColorSpace::Linear) => Self::R8Unorm,
            (PixelFormat::R8, ColorSpace::Srgb) => Self::R8Srgb,
            (PixelFormat::Rg8, ColorSpace::Linear) => Self::Rg8Unorm,
            (PixelFormat::Rg8, ColorSpace::Srgb) => Self::Rg8Srgb,
            (PixelFormat::Rgb8, ColorSpace::Linear) => Self::Rgb8Unorm,
            (PixelFormat::Rgb8, ColorSpace::Srgb) => Self::Rgb8Srgb,
            (PixelFormat::Rgba8, ColorSpace::Linear) => Self::Rgba8Unorm,
            (PixelFormat::Rgba8, ColorSpace::Srgb) => Self::Rgba8Srgb,
            (PixelFormat::Bgra8, ColorSpace::Linear) => Self::Bgra8Unorm,
            (PixelFormat::Bgra8, ColorSpace::Srgb) => Self::Bgra8Srgb,
            (PixelFormat::R16, _) => Self::R16Unorm,
            (PixelFormat::Rgba16, ColorSpace::Linear) => Self::Rgba16Unorm,
            (PixelFormat::Rgba16, ColorSpace::Srgb) => Self::Rgba16Srgb,
            (PixelFormat::Rgba16F, _) => Self::Rgba16Float,
        }
    }

    /// Returns whether storage is measured in compressed 4 × 4 blocks.
    #[inline]
    pub const fn is_block_compressed(self) -> bool {
        matches!(
            self,
            Self::Bc4Unorm
                | Self::Bc5Unorm
                | Self::Bc6hUfloat
                | Self::Bc7Unorm
                | Self::Bc7Srgb
                | Self::Uastc
                | Self::Astc4x4Unorm
                | Self::Astc4x4Srgb
        )
    }

    /// Texel block footprint `(width, height)` in pixels (`(4, 4)` for 4×4 block formats, `(1, 1)` otherwise).
    #[inline]
    pub const fn block_footprint(self) -> (u32, u32) {
        if self.is_block_compressed() {
            (4, 4)
        } else {
            (1, 1)
        }
    }

    /// Bytes occupied by one texel block (or one pixel for uncompressed formats).
    #[inline]
    pub const fn block_bytes(self) -> u128 {
        match self {
            Self::R8Unorm | Self::R8Srgb => 1,
            Self::Rg8Unorm | Self::Rg8Srgb | Self::R16Unorm => 2,
            Self::Rgb8Unorm | Self::Rgb8Srgb => 3,
            Self::Rgba8Unorm | Self::Rgba8Srgb | Self::Bgra8Unorm | Self::Bgra8Srgb => 4,
            Self::Rgba16Unorm | Self::Rgba16Srgb | Self::Rgba16Float | Self::Bc4Unorm => 8,
            Self::Bc5Unorm
            | Self::Bc6hUfloat
            | Self::Bc7Unorm
            | Self::Bc7Srgb
            | Self::Uastc
            | Self::Astc4x4Unorm
            | Self::Astc4x4Srgb => 16,
        }
    }

    /// Returns the uppercase format label for diagnostics, such as `BC7_SRGB`.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::R8Unorm => "R8_UNORM",
            Self::R8Srgb => "R8_SRGB",
            Self::Rg8Unorm => "RG8_UNORM",
            Self::Rg8Srgb => "RG8_SRGB",
            Self::Rgb8Unorm => "RGB8_UNORM",
            Self::Rgb8Srgb => "RGB8_SRGB",
            Self::Rgba8Unorm => "RGBA8_UNORM",
            Self::Rgba8Srgb => "RGBA8_SRGB",
            Self::Bgra8Unorm => "BGRA8_UNORM",
            Self::Bgra8Srgb => "BGRA8_SRGB",
            Self::R16Unorm => "R16_UNORM",
            Self::Rgba16Unorm => "RGBA16_UNORM",
            Self::Rgba16Srgb => "RGBA16_SRGB",
            Self::Rgba16Float => "RGBA16_FLOAT",
            Self::Bc4Unorm => "BC4_UNORM",
            Self::Bc5Unorm => "BC5_UNORM",
            Self::Bc6hUfloat => "BC6H_UFLOAT",
            Self::Bc7Unorm => "BC7_UNORM",
            Self::Bc7Srgb => "BC7_SRGB",
            Self::Uastc => "UASTC",
            Self::Astc4x4Unorm => "ASTC4X4_UNORM",
            Self::Astc4x4Srgb => "ASTC4X4_SRGB",
        }
    }

    /// Estimates exact GPU texture bytes for a 2D surface `(width × height)` across `mip_levels`,
    /// rounding each mip level up to [`Self::block_footprint`].
    #[inline]
    pub fn estimate_gpu_bytes(self, width: u32, height: u32, mip_levels: u32) -> u128 {
        let (bw, bh) = self.block_footprint();
        let bbytes = self.block_bytes();
        let mut mw = width.max(1);
        let mut mh = height.max(1);
        let mut total = 0u128;
        for _ in 0..mip_levels.max(1) {
            let bx = (mw as u128).div_ceil(bw as u128);
            let by = (mh as u128).div_ceil(bh as u128);
            total = total.saturating_add(bx.saturating_mul(by).saturating_mul(bbytes));
            mw = (mw / 2).max(1);
            mh = (mh / 2).max(1);
        }
        total
    }
}

/// Concrete published texture asset binding for one [`Atlas`] channel.
///
/// Allows game engines, `inspect`, `diff`, and `unpack` to discover exact filenames, container
/// type, `Texture2DArray` layout, and GPU storage format without directory guessing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct ChannelTextureBinding {
    /// Channel name matching an entry in [`Atlas::channels`].
    pub channel: String,
    /// Encoded container written on disk (`png`, `webp`, or `ktx2`).
    pub container: TextureContainer,
    /// Concrete GPU storage format (uncompressed or block-compressed).
    pub gpu_format: GpuTextureFormat,
    /// `true` when all pages are packed into a single KTX2 `Texture2DArray` file (`files.len() == 1`).
    pub is_array: bool,
    /// Relative texture filenames (1 file when `is_array == true`, otherwise 1 mip-0 file per page).
    pub files: Vec<String>,
}

/// Playback direction for an [`AnimationClip`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum AnimationDirection {
    /// Play frames in listed order (the default).
    #[default]
    Forward,
    /// Play from the last frame to the first.
    Reverse,
    /// Alternate forward and reverse playback, starting at the first frame.
    PingPong,
    /// Alternate reverse and forward playback, starting at the last frame.
    PingPongReverse,
}

/// One timed frame inside an [`AnimationClip`], indexing [`Atlas::sprite_infos`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AnimationFrame {
    /// Zero-based logical index in [`Atlas::sprite_infos`].
    pub sprite_index: u32,
    /// Display time of this frame in milliseconds.
    pub duration_ms: u32,
}

/// Named Flipbook / Aseprite / sprite-sheet animation clip stored in [`Atlas`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AnimationClip {
    /// Unique nonempty clip name for [`Atlas::animation`] lookup.
    pub name: Box<str>,
    /// Nonempty sequence of logical sprite references in forward playback order.
    pub frames: Vec<AnimationFrame>,
    /// How a player should traverse the frame list.
    #[cfg_attr(feature = "serde", serde(default))]
    pub direction: AnimationDirection,
    /// `None` means loop indefinitely; `Some(n)` repeats `n` times.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub repeat: Option<u32>,
}

/// Compact, validated, flat-array texture atlas model.
#[derive(Debug, Clone, PartialEq)]
pub struct Atlas {
    pub(crate) pages: Vec<PageInfo>,
    pub(crate) regions: Vec<Region>,
    pub(crate) sprites: Vec<SpriteInfo>,
    pub(crate) channels: Vec<ChannelSpec>,
    pub(crate) meta: AtlasMeta,
    pub(crate) animations: Vec<AnimationClip>,
    pub(crate) textures: Vec<ChannelTextureBinding>,
}

/// Borrowed lookup tables built by [`Atlas::build_index`]. Name lookups take
/// expected constant time and preserve logical input order for duplicate keys.
pub struct AtlasIndex<'a> {
    atlas: &'a Atlas,
    keys: HashMap<&'a str, Vec<usize>>,
    pages: Vec<Vec<usize>>,
    animations: HashMap<&'a str, &'a AnimationClip>,
    textures: HashMap<&'a str, &'a ChannelTextureBinding>,
}

impl<'a> AtlasIndex<'a> {
    /// Returns the first logical sprite with this key.
    pub fn sprite(&self, key: &str) -> Option<SpriteView<'a>> {
        self.atlas.sprite_at(*self.sprite_indices(key).first()?)
    }
    /// Returns every matching logical index in input order, or an empty slice.
    pub fn sprite_indices(&self, key: &str) -> &[usize] {
        self.keys.get(key).map_or(&[], Vec::as_slice)
    }
    /// Finds an animation by clip name.
    pub fn animation(&self, name: &str) -> Option<&'a AnimationClip> {
        self.animations.get(name).copied()
    }
    /// Finds the published texture binding by channel name.
    pub fn texture_binding(&self, channel_name: &str) -> Option<&'a ChannelTextureBinding> {
        self.textures.get(channel_name).copied()
    }
    /// Returns logical indices on a page, including aliases. Unknown pages yield an empty slice.
    pub fn page_sprite_indices(&self, page_index: u32) -> &[usize] {
        self.pages
            .get(page_index as usize)
            .map_or(&[], Vec::as_slice)
    }
}

impl Atlas {
    /// Step 1 of the streaming pipeline: analyzes sprites (trim, multi-channel dedup, polygons)
    /// while borrowing caller pixel buffers with zero full-image cloning.
    ///
    /// Call [`PreparedAtlas::layout`] to inspect placements before rendering. Both
    /// inputs must stay alive until the last use of the prepared data.
    ///
    /// # Errors
    ///
    /// Fails for empty or fully filtered inputs, invalid channel sets, inconsistent
    /// sprite metadata, forbidden duplicate keys or invalid sampling options.
    ///
    /// # Examples
    ///
    /// ```
    /// use tex_packer_core::{Atlas, Options, PixelView, SpriteInput};
    ///
    /// let pixels = PixelView::from_rgba8(1, 1, &[255; 4])?;
    /// let sprites = [SpriteInput::single("a", pixels), SpriteInput::single("b", pixels)];
    /// let options = Options::default();
    /// let prepared = Atlas::prepare(&sprites, &options)?;
    /// let atlas = prepared.layout()?;
    /// assert_eq!(atlas.stats().num_aliases, 1);
    /// let page = prepared.bind(&atlas)?.render_page(0, 0)?;
    /// assert_eq!(page.base().size(), atlas.pages()[0].size);
    /// # Ok::<(), tex_packer_core::TexPackerError>(())
    /// ```
    pub fn prepare<'a>(
        sprites: &'a [SpriteInput<'a>],
        options: &'a Options,
    ) -> Result<PreparedAtlas<'a>> {
        PreparedAtlas::build(sprites, options)
    }

    /// Convenience one-shot offline packing returning both the validated [`Atlas`] and all
    /// rendered channel/mip pages.
    ///
    /// # Errors
    ///
    /// Propagates preparation and layout errors. Rendering can also fail if a pixel
    /// buffer would exceed [`Options::max_buffer_bytes`].
    ///
    /// # Examples
    ///
    /// ```
    /// use tex_packer_core::{Atlas, ChannelSpec, Options, PixelView, SpriteInput};
    ///
    /// let options = Options {
    ///     channels: vec![ChannelSpec::albedo(), ChannelSpec::orm()],
    ///     ..Default::default()
    /// };
    /// let color = PixelView::from_rgba8(1, 1, &[255; 4])?;
    /// let output = Atlas::pack(&[SpriteInput::single("tile", color)], &options)?;
    /// let tile = output.atlas.sprite("tile").unwrap();
    /// let orm = output.page(tile.page_index(), "orm").unwrap();
    /// let rect = tile.content();
    /// // The omitted ORM map uses the channel's default material values.
    /// assert_eq!(orm.base().as_view().pixel_rgba(rect.x, rect.y), [255, 255, 0, 255]);
    /// # Ok::<(), tex_packer_core::TexPackerError>(())
    /// ```
    pub fn pack<'a>(sprites: &'a [SpriteInput<'a>], options: &'a Options) -> Result<PackOutput> {
        let prepared = Self::prepare(sprites, options)?;
        let atlas = prepared.layout()?;
        let rendered = prepared.render_all(&atlas)?;
        Ok(PackOutput {
            atlas,
            pages: rendered,
        })
    }

    /// Returns physical pages in index order.
    #[inline]
    pub fn pages(&self) -> &[PageInfo] {
        &self.pages
    }

    /// Returns unique placements grouped by page, with one entry per physical region.
    #[inline]
    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    /// Returns logical sprites in retained input order, including aliases.
    #[inline]
    pub fn sprite_infos(&self) -> &[SpriteInfo] {
        &self.sprites
    }

    /// Returns channel specifications in rendering order, primary first.
    #[inline]
    pub fn channels(&self) -> &[ChannelSpec] {
        &self.channels
    }

    /// Returns producer information and effective sampling settings.
    #[inline]
    pub fn meta(&self) -> &AtlasMeta {
        &self.meta
    }

    /// Returns all recorded animation clips, possibly empty.
    #[inline]
    pub fn animations(&self) -> &[AnimationClip] {
        &self.animations
    }

    /// Returns concrete published texture asset bindings per channel (empty for unpublished in-memory atlases).
    #[inline]
    pub fn textures(&self) -> &[ChannelTextureBinding] {
        &self.textures
    }

    /// Looks up the published [`ChannelTextureBinding`] for `channel_name`, if recorded.
    pub fn texture_binding(&self, channel_name: &str) -> Option<&ChannelTextureBinding> {
        self.textures.iter().find(|t| t.channel == channel_name)
    }

    /// Replaces the published texture bindings after validating channel membership, uniqueness,
    /// container/format compatibility, array uniformity, relative filename safety, and file-count invariants.
    pub fn set_textures(&mut self, textures: Vec<ChannelTextureBinding>) -> Result<()> {
        validate_textures(&textures, &self.channels, &self.pages)?;
        self.textures = textures;
        Ok(())
    }

    /// Clears recorded texture bindings (e.g. when reusing a cached layout for a dry-run preview).
    pub fn clear_textures(&mut self) {
        self.textures.clear();
    }

    /// Looks up an [`AnimationClip`] by name.
    pub fn animation(&self, name: &str) -> Option<&AnimationClip> {
        self.animations.iter().find(|c| c.name.as_ref() == name)
    }

    /// Replaces the atlas animation table after validating unique non-empty names and in-bounds
    /// frame sprite indices.
    pub fn set_animations(&mut self, clips: Vec<AnimationClip>) -> Result<()> {
        validate_animations(&clips, self.sprites.len())?;
        self.animations = clips;
        Ok(())
    }

    /// Returns `Some(page_index)` iff every frame of `clip` resides on the same atlas page
    /// (ideal for single-texture Flipbook batching).
    pub fn animation_page_index(&self, clip: &AnimationClip) -> Option<u32> {
        let first = clip.frames.first()?;
        let page = self
            .sprites
            .get(first.sprite_index as usize)
            .and_then(|s| self.regions.get(s.region_index as usize))?
            .page_index;
        for f in &clip.frames[1..] {
            let p = self
                .sprites
                .get(f.sprite_index as usize)
                .and_then(|s| self.regions.get(s.region_index as usize))?
                .page_index;
            if p != page {
                return None;
            }
        }
        Some(page)
    }

    /// Validates all geometric, reference, overlap, channel, animation, and texture-binding invariants
    /// and constructs an [`Atlas`]. Shared by both Native JSON v4 and Binary `TPAT` decoders.
    pub(crate) fn from_validated_parts(
        meta: AtlasMeta,
        channels: Vec<ChannelSpec>,
        pages: Vec<PageInfo>,
        regions: Vec<Region>,
        sprites: Vec<SpriteInfo>,
        animations: Vec<AnimationClip>,
        textures: Vec<ChannelTextureBinding>,
    ) -> Result<Self> {
        if channels.is_empty() {
            return Err(TexPackerError::InvalidDocument {
                reason: "channels must not be empty".into(),
            });
        }
        if meta.mip_levels == 0 || meta.mip_levels > 16 {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "meta.mip_levels {} out of valid range 1..=16",
                    meta.mip_levels
                ),
            });
        }
        if meta.spacing[3] == 0 {
            return Err(TexPackerError::InvalidDocument {
                reason: "meta.spacing[3] (align) must be >= 1".into(),
            });
        }
        let border = meta.spacing[0];
        let extrude = meta.spacing[2];
        if border.checked_mul(2).is_none() || extrude.checked_mul(2).is_none() {
            return Err(TexPackerError::InvalidDocument {
                reason: "meta.spacing border/extrude arithmetic overflow".into(),
            });
        }
        let mut seen_channels = HashSet::with_capacity(channels.len());
        for ch in &channels {
            if ch.name.trim().is_empty() {
                return Err(TexPackerError::InvalidDocument {
                    reason: "channel name must not be empty".into(),
                });
            }
            if !seen_channels.insert(ch.name.as_str()) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("duplicate channel '{}'", ch.name),
                });
            }
            if matches!(
                ch.semantic,
                crate::channel::ChannelSemantic::TangentNormal { .. }
            ) && matches!(
                ch.format,
                crate::pixel::PixelFormat::R8 | crate::pixel::PixelFormat::R16
            ) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "channel '{}' cannot use single-channel {:?} format for TangentNormal",
                        ch.name, ch.format
                    ),
                });
            }
        }

        let mut expected_region_cursor = 0usize;
        for (idx, p) in pages.iter().enumerate() {
            if p.index as usize != idx {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("page index {} does not match position {idx}", p.index),
                });
            }
            let max_mips = crate::sampling::SamplingOptions::max_mip_levels_for(p.size);
            if meta.mip_levels > max_mips {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "meta.mip_levels {} exceeds maximum full mip chain ({max_mips}) for page {idx} ({}x{})",
                        meta.mip_levels,
                        p.size.width(),
                        p.size.height()
                    ),
                });
            }
            if p.regions_range.start != expected_region_cursor
                || p.regions_range.start > p.regions_range.end
                || p.regions_range.end > regions.len()
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "page {idx} region range {:?} is non-contiguous or out of bounds (expected start {expected_region_cursor}, total {})",
                        p.regions_range,
                        regions.len()
                    ),
                });
            }
            expected_region_cursor = p.regions_range.end;
        }
        if expected_region_cursor != regions.len() {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "page region ranges end at {expected_region_cursor} but document has {} regions",
                    regions.len()
                ),
            });
        }

        let mut per_page_allocs: Vec<Vec<Rect>> = vec![Vec::new(); pages.len()];
        for (r_idx, r) in regions.iter().enumerate() {
            let Some(page) = pages.get(r.page_index as usize) else {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("region {r_idx} references missing page {}", r.page_index),
                });
            };
            if !page.regions_range.contains(&r_idx) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "region {r_idx} claims page {} whose range is {:?}",
                        r.page_index, page.regions_range
                    ),
                });
            }
            let page_bounds = Rect::from_extent(0, 0, page.size);
            if r.content.is_empty() || r.allocation.is_empty() {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("region {r_idx} has empty content or allocation rect"),
                });
            }
            if !r.allocation.contains(&r.content) || !page_bounds.contains(&r.allocation) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("region {r_idx} violates containment bounds"),
                });
            }
            let extrude_u64 = extrude as u64;
            let border_u64 = border as u64;
            if (r.content.x as u64) < (r.allocation.x as u64) + extrude_u64
                || (r.content.y as u64) < (r.allocation.y as u64) + extrude_u64
                || r.content.end_x() + extrude_u64 > r.allocation.end_x()
                || r.content.end_y() + extrude_u64 > r.allocation.end_y()
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "region {r_idx} allocation {:?} does not enclose content {:?} expanded by extrude {extrude}",
                        r.allocation, r.content
                    ),
                });
            }
            if (r.allocation.x as u64) < border_u64
                || (r.allocation.y as u64) < border_u64
                || r.allocation.end_x() + border_u64 > page.size.width() as u64
                || r.allocation.end_y() + border_u64 > page.size.height() as u64
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "region {r_idx} allocation {:?} violates page border {border}",
                        r.allocation
                    ),
                });
            }
            per_page_allocs[r.page_index as usize].push(r.allocation);
        }

        for (page_idx, allocs) in per_page_allocs.iter().enumerate() {
            if has_overlap(allocs) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("page {page_idx} contains overlapping region allocations"),
                });
            }
        }

        let mut ref_counts = vec![0usize; regions.len()];
        for (s_idx, s) in sprites.iter().enumerate() {
            if s.key.is_empty() {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("sprite {s_idx} has empty key"),
                });
            }
            if let Some(p) = s.pivot
                && (!p[0].is_finite() || !p[1].is_finite())
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("sprite '{}' has non-finite pivot", s.key),
                });
            }
            if let Some(ref poly) = s.polygon {
                let cw = s.source.crop.w as f32;
                let ch = s.source.crop.h as f32;
                let invalid_poly = poly.vertices.len() < 3
                    || poly.vertices.len() > u16::MAX as usize
                    || !poly.area.is_finite()
                    || poly.area <= 0.0
                    || !poly.area_savings.is_finite()
                    || !(0.0..=1.0).contains(&poly.area_savings)
                    || poly.vertices.iter().any(|&[vx, vy]| {
                        !vx.is_finite()
                            || !vy.is_finite()
                            || vx < 0.0
                            || vy < 0.0
                            || vx > cw
                            || vy > ch
                    });
                if invalid_poly {
                    return Err(TexPackerError::InvalidDocument {
                        reason: format!("sprite '{}' has invalid polygon geometry", s.key),
                    });
                }
            }
            let Some(region) = regions.get(s.region_index as usize) else {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "sprite {s_idx} ('{}') references missing region {}",
                        s.key, s.region_index
                    ),
                });
            };
            let crop = s.source.crop;
            if !Rect::from_extent(0, 0, s.source.original).contains(&crop) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("sprite '{}' crop escapes source_size", s.key),
                });
            }
            let expected = region
                .orientation
                .apply(Extent::new(crop.w, crop.h).map_err(|e| {
                    TexPackerError::InvalidDocument {
                        reason: e.to_string(),
                    }
                })?);
            if (region.content.w, region.content.h) != expected.as_tuple() {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "sprite '{}' crop {}x{} mismatches region {}x{} ({:?})",
                        s.key,
                        crop.w,
                        crop.h,
                        region.content.w,
                        region.content.h,
                        region.orientation
                    ),
                });
            }
            ref_counts[s.region_index as usize] += 1;
        }

        if let Some(orphan) = ref_counts.iter().position(|&c| c == 0) {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("region {orphan} is unreferenced by any sprite"),
            });
        }

        validate_animations(&animations, sprites.len())?;
        validate_textures(&textures, &channels, &pages)?;

        Ok(Self {
            pages,
            regions,
            sprites,
            channels,
            meta,
            animations,
            textures,
        })
    }

    /// Builds reusable lookup tables in linear time without copying names or payloads.
    pub fn build_index(&self) -> AtlasIndex<'_> {
        let mut keys = HashMap::<_, Vec<_>>::with_capacity(self.sprites.len());
        let mut pages = vec![Vec::new(); self.pages.len()];
        for (idx, sprite) in self.sprites.iter().enumerate() {
            keys.entry(sprite.key()).or_default().push(idx);
            pages[self.regions[sprite.region_index as usize].page_index as usize].push(idx);
        }
        AtlasIndex {
            atlas: self,
            keys,
            pages,
            animations: self
                .animations
                .iter()
                .map(|clip| (clip.name.as_ref(), clip))
                .collect(),
            textures: self
                .textures
                .iter()
                .map(|binding| (binding.channel.as_str(), binding))
                .collect(),
        }
    }

    /// Joins a logical sprite index to its region and page in constant time.
    pub fn sprite_at(&self, index: usize) -> Option<SpriteView<'_>> {
        Some(self.sprite_view(index, self.sprites.get(index)?))
    }

    fn sprite_view<'a>(&'a self, index: usize, sprite: &'a SpriteInfo) -> SpriteView<'a> {
        let region = &self.regions[sprite.region_index as usize];
        let page = &self.pages[region.page_index as usize];
        SpriteView {
            index,
            sprite,
            region,
            page,
        }
    }

    /// Iterates every logical sprite in original input order joined with its physical region.
    pub fn sprites(&self) -> impl ExactSizeIterator<Item = SpriteView<'_>> + '_ {
        self.sprites
            .iter()
            .enumerate()
            .map(|(index, sprite)| self.sprite_view(index, sprite))
    }
    /// Looks up the first sprite matching `key`.
    pub fn sprite(&self, key: &str) -> Option<SpriteView<'_>> {
        self.sprites().find(|v| v.key() == key)
    }

    /// Returns all logical sprites aliased to `region_index`.
    pub fn region_aliases(&self, region_index: usize) -> impl Iterator<Item = SpriteView<'_>> + '_ {
        self.sprites()
            .filter(move |v| v.sprite.region_index as usize == region_index)
    }

    /// Returns all logical sprites residing on `page_index`.
    pub fn page_sprites(&self, page_index: u32) -> impl Iterator<Item = SpriteView<'_>> + '_ {
        self.sprites().filter(move |v| v.page_index() == page_index)
    }

    /// Computes physical, logical, and estimated GPU-memory statistics.
    pub fn stats(&self) -> AtlasStats {
        let num_pages = self.pages.len();
        let num_channels = self.channels.len().max(1);
        let num_sprites = self.sprites.len();
        let num_regions = self.regions.len();
        let num_aliases = num_sprites.saturating_sub(num_regions);

        let page_area: u128 = self.pages.iter().map(|p| p.size.area()).sum();
        let mut content_area = 0u128;
        let mut allocation_area = 0u128;
        let mut num_rotated_regions = 0usize;
        for r in &self.regions {
            content_area += r.content.area();
            allocation_area += r.allocation.area();
            num_rotated_regions += usize::from(r.orientation.is_rotated());
        }
        let num_trimmed_sprites = self.sprites.iter().filter(|s| s.trimmed()).count();

        let mip_levels = self.meta.mip_levels.max(1);
        let mut estimated_gpu_bytes = 0u128;
        for ch in &self.channels {
            let gpu_fmt = self
                .texture_binding(&ch.name)
                .map(|b| b.gpu_format)
                .unwrap_or_else(|| {
                    GpuTextureFormat::from_uncompressed(ch.format, ch.semantic.color_space())
                });
            for page in &self.pages {
                estimated_gpu_bytes = estimated_gpu_bytes.saturating_add(
                    gpu_fmt.estimate_gpu_bytes(page.size.width(), page.size.height(), mip_levels),
                );
            }
        }

        let ratio = |num: u128, den: u128| {
            if den == 0 {
                0.0
            } else {
                num as f64 / den as f64
            }
        };

        AtlasStats {
            num_pages,
            num_channels,
            num_sprites,
            num_regions,
            num_aliases,
            num_rotated_regions,
            num_trimmed_sprites,
            page_area,
            content_area,
            allocation_area,
            content_occupancy: ratio(content_area, page_area),
            allocation_occupancy: ratio(allocation_area, page_area),
            estimated_gpu_bytes,
        }
    }
}

/// Rendered pixel payload for one `(page_index, channel)` including optional mipmap chain.
#[derive(Debug, Clone)]
pub struct RenderedPage {
    /// Index of the physical page in [`Atlas::pages`].
    pub page_index: u32,
    /// Index of the rendered channel in [`Atlas::channels`].
    pub channel_index: usize,
    /// Name of the channel represented by this mip chain.
    pub channel_name: String,
    /// True iff pixels in `mips` are stored in premultiplied-alpha form (only applies to `ColorSrgb` with alpha).
    pub premultiplied_alpha: bool,
    /// Mip chain where `mips[0]` is the base full-resolution page and `mips[k]` is mip level `k`.
    pub mips: Vec<PixelBuffer>,
}

impl RenderedPage {
    /// Returns the full-resolution buffer. Panics if `mips` is empty.
    #[inline]
    pub fn base(&self) -> &PixelBuffer {
        &self.mips[0]
    }

    /// Returns all levels starting with the full-resolution base.
    #[inline]
    pub fn mips(&self) -> &[PixelBuffer] {
        &self.mips
    }
}

/// Complete offline packing output owning the validated [`Atlas`] and rendered pages.
#[derive(Debug, Clone)]
pub struct PackOutput {
    /// Validated geometry and metadata shared across channels.
    pub atlas: Atlas,
    /// One mip chain for each page and channel pair.
    pub pages: Vec<RenderedPage>,
}

impl PackOutput {
    /// Finds a rendered mip chain by zero-based page index and exact channel name.
    pub fn page(&self, page_index: u32, channel_name: &str) -> Option<&RenderedPage> {
        self.pages
            .iter()
            .find(|p| p.page_index == page_index && p.channel_name == channel_name)
    }

    /// Returns layout and GPU storage statistics for the packed atlas.
    pub fn stats(&self) -> AtlasStats {
        self.atlas.stats()
    }
}

fn validate_textures(
    textures: &[ChannelTextureBinding],
    channels: &[ChannelSpec],
    pages: &[PageInfo],
) -> Result<()> {
    let page_count = pages.len();
    let valid_channels: HashSet<&str> = channels.iter().map(|c| c.name.as_str()).collect();
    let mut seen = HashSet::with_capacity(textures.len());
    for (idx, binding) in textures.iter().enumerate() {
        if !valid_channels.contains(binding.channel.as_str()) {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "texture binding {idx} references unknown channel '{}'",
                    binding.channel
                ),
            });
        }
        if !seen.insert(binding.channel.as_str()) {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "duplicate texture binding for channel '{}'",
                    binding.channel
                ),
            });
        }
        let format_supported = match binding.container {
            TextureContainer::Ktx2 => true,
            TextureContainer::Png => {
                !binding.gpu_format.is_block_compressed()
                    && binding.gpu_format != GpuTextureFormat::Rgba16Float
            }
            TextureContainer::Webp => {
                !binding.gpu_format.is_block_compressed()
                    && !matches!(
                        binding.gpu_format,
                        GpuTextureFormat::R16Unorm
                            | GpuTextureFormat::Rgba16Unorm
                            | GpuTextureFormat::Rgba16Srgb
                            | GpuTextureFormat::Rgba16Float
                    )
            }
        };
        if !format_supported {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "texture binding for channel '{}' pairs incompatible container {:?} with gpu_format {:?}",
                    binding.channel, binding.container, binding.gpu_format
                ),
            });
        }
        if binding.is_array && binding.container != TextureContainer::Ktx2 {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "texture binding for channel '{}' sets is_array=true with non-KTX2 container {:?}",
                    binding.channel, binding.container
                ),
            });
        }
        if binding.is_array
            && let Some(first_size) = pages.first().map(|p| p.size)
            && pages.iter().any(|p| p.size != first_size)
        {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "texture binding for channel '{}' sets is_array=true but pages have non-uniform dimensions",
                    binding.channel
                ),
            });
        }
        let expected_files = if page_count == 0 {
            0
        } else if binding.is_array {
            1
        } else {
            page_count
        };
        if binding.files.len() != expected_files {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "texture binding for channel '{}' lists {} file(s), expected {expected_files}",
                    binding.channel,
                    binding.files.len()
                ),
            });
        }
        for file in &binding.files {
            if !is_safe_relative_filename(file) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "texture binding for channel '{}' contains unsafe filename '{file}'",
                        binding.channel
                    ),
                });
            }
        }
    }
    Ok(())
}

fn is_safe_relative_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':' | '\0') || c.is_control())
}

fn validate_animations(clips: &[AnimationClip], sprite_count: usize) -> Result<()> {
    let mut seen = HashSet::with_capacity(clips.len());
    for (idx, clip) in clips.iter().enumerate() {
        if clip.name.trim().is_empty() {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("animation {idx} has empty name"),
            });
        }
        if !seen.insert(clip.name.as_ref()) {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("duplicate animation clip '{}'", clip.name),
            });
        }
        if clip.frames.is_empty() {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("animation clip '{}' has zero frames", clip.name),
            });
        }
        for (f_idx, frame) in clip.frames.iter().enumerate() {
            if frame.sprite_index as usize >= sprite_count {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "animation '{}' frame {f_idx} references out-of-bounds sprite_index {} (total {sprite_count})",
                        clip.name, frame.sprite_index
                    ),
                });
            }
        }
    }
    Ok(())
}

fn has_overlap(rects: &[Rect]) -> bool {
    if rects.len() < 2 {
        return false;
    }
    let mut events = Vec::with_capacity(rects.len() * 2);
    for (i, r) in rects.iter().enumerate() {
        events.push((r.x as u64, true, i));
        events.push((r.end_x(), false, i));
    }
    events.sort_unstable_by_key(|&(x, starts, i)| (x, starts, i));
    let mut active: BTreeMap<u32, usize> = BTreeMap::new();
    for (_, starts, i) in events {
        let r = rects[i];
        if !starts {
            active.remove(&r.y);
            continue;
        }
        if let Some((_, &prev)) = active.range(..=r.y).next_back()
            && r.intersects(&rects[prev])
        {
            return true;
        }
        if let Some((_, &next)) = active.range(r.y..).next()
            && r.intersects(&rects[next])
        {
            return true;
        }
        active.insert(r.y, i);
    }
    false
}
