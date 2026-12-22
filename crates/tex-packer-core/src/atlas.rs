use std::ops::Range;

use tex_packer_layout::{
    Extent, Objective, Orientation, PageConstraint, Rect, RotationPolicy, Search, Spacing,
};

use crate::channel::{ChannelSpec, SpriteInput};
use crate::error::Result;
use crate::pixel::{DEFAULT_MAX_BUFFER_BYTES, PixelBuffer};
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
    None,
    Alpha {
        threshold: u8,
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
    pub page: PageConstraint,
    pub spacing: Spacing,
    pub rotation: RotationPolicy,
    pub objective: Objective,
    pub search: Search,
    pub trim: TrimMode,
    pub sampling: SamplingOptions,
    /// Output channels to pack synchronously under one shared geometric layout.
    /// Defaults to a single sRGB RGBA8 `"albedo"` channel.
    pub channels: Vec<ChannelSpec>,
    pub duplicate_keys: DuplicateKeys,
    /// Content-based deduplication across all configured channels.
    pub deduplicate: bool,
    /// Optional conservative convex-hull polygon extraction per sprite.
    pub extract_polygons: Option<PolygonOptions>,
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
    pub original: Extent,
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
    pub index: u32,
    pub size: Extent,
    pub(crate) regions_range: Range<usize>,
}

impl PageInfo {
    #[inline]
    pub fn region_range(&self) -> Range<usize> {
        self.regions_range.clone()
    }
}

/// One unique physical placement on a page (shared by all identical-content sprite aliases).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Region {
    pub page_index: u32,
    pub content: Rect,
    pub allocation: Rect,
    pub orientation: Orientation,
}

/// One logical sprite record preserving original input order and reconstruction metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct SpriteInfo {
    pub key: Box<str>,
    pub region_index: u32,
    pub source: SourceGeometry,
    pub pivot: Option<[f32; 2]>,
    pub nine_slice: Option<[u32; 4]>,
    pub polygon: Option<SpritePolygon>,
}

impl SpriteInfo {
    #[inline]
    pub fn key(&self) -> &str {
        &self.key
    }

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
    pub vertices: Vec<SpriteMeshVertex>,
    pub indices: Vec<u16>,
}

/// Zero-cost resolved view joining a logical [`SpriteInfo`] with its physical [`Region`] and [`PageInfo`].
#[derive(Debug, Clone, Copy)]
pub struct SpriteView<'a> {
    pub index: usize,
    pub sprite: &'a SpriteInfo,
    pub region: &'a Region,
    pub page: &'a PageInfo,
}

impl<'a> SpriteView<'a> {
    #[inline]
    pub fn key(&self) -> &'a str {
        self.sprite.key()
    }

    #[inline]
    pub const fn page_index(&self) -> u32 {
        self.page.index
    }

    #[inline]
    pub const fn page_size(&self) -> Extent {
        self.page.size
    }

    #[inline]
    pub const fn content(&self) -> Rect {
        self.region.content
    }

    #[inline]
    pub const fn allocation(&self) -> Rect {
        self.region.allocation
    }

    #[inline]
    pub const fn orientation(&self) -> Orientation {
        self.region.orientation
    }

    #[inline]
    pub const fn trimmed(&self) -> bool {
        self.sprite.trimmed()
    }

    #[inline]
    pub const fn source(&self) -> SourceGeometry {
        self.sprite.source
    }

    #[inline]
    pub const fn pivot(&self) -> Option<[f32; 2]> {
        self.sprite.pivot
    }

    #[inline]
    pub const fn nine_slice(&self) -> Option<[u32; 4]> {
        self.sprite.nine_slice
    }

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

#[cfg(feature = "serde")]
fn default_meta_true() -> bool {
    true
}

/// Descriptive run metadata preserved in native v4 atlas documents.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AtlasMeta {
    pub app: String,
    pub version: String,
    pub spacing: [u32; 4], // [border, gap, extrude, align]
    pub mip_levels: u32,
    pub alpha_bleed: bool,
    #[cfg_attr(feature = "serde", serde(default))]
    pub bleed_threshold: u8,
    #[cfg_attr(feature = "serde", serde(default = "default_meta_true"))]
    pub mask_secondary_channels: bool,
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
    pub num_pages: usize,
    pub num_channels: usize,
    pub num_sprites: usize,
    pub num_regions: usize,
    pub num_aliases: usize,
    pub num_rotated_regions: usize,
    pub num_trimmed_sprites: usize,
    pub page_area: u128,
    pub content_area: u128,
    pub allocation_area: u128,
    pub content_occupancy: f64,
    pub allocation_occupancy: f64,
    /// Estimated uncompressed GPU texture bytes across all pages, channels, and mip levels.
    pub estimated_gpu_bytes: u128,
}

/// Compact, validated, flat-array texture atlas model.
#[derive(Debug, Clone, PartialEq)]
pub struct Atlas {
    pub(crate) pages: Vec<PageInfo>,
    pub(crate) regions: Vec<Region>,
    pub(crate) sprites: Vec<SpriteInfo>,
    pub(crate) channels: Vec<ChannelSpec>,
    pub(crate) meta: AtlasMeta,
}

impl Atlas {
    /// Step 1 of the streaming pipeline: analyzes sprites (trim, multi-channel dedup, polygons)
    /// while borrowing caller pixel buffers with zero full-image cloning.
    pub fn prepare<'a>(
        sprites: &'a [SpriteInput<'a>],
        options: &'a Options,
    ) -> Result<PreparedAtlas<'a>> {
        PreparedAtlas::build(sprites, options)
    }

    /// Convenience one-shot offline packing returning both the validated [`Atlas`] and all
    /// rendered channel/mip pages.
    pub fn pack<'a>(sprites: &'a [SpriteInput<'a>], options: &'a Options) -> Result<PackOutput> {
        let prepared = Self::prepare(sprites, options)?;
        let atlas = prepared.layout()?;
        let rendered = prepared.render_all(&atlas)?;
        Ok(PackOutput {
            atlas,
            pages: rendered,
        })
    }

    #[inline]
    pub fn pages(&self) -> &[PageInfo] {
        &self.pages
    }

    #[inline]
    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    #[inline]
    pub fn sprite_infos(&self) -> &[SpriteInfo] {
        &self.sprites
    }

    #[inline]
    pub fn channels(&self) -> &[ChannelSpec] {
        &self.channels
    }

    #[inline]
    pub fn meta(&self) -> &AtlasMeta {
        &self.meta
    }

    /// Iterates every logical sprite in original input order joined with its physical region.
    pub fn sprites(&self) -> impl ExactSizeIterator<Item = SpriteView<'_>> + '_ {
        self.sprites.iter().enumerate().map(|(index, sprite)| {
            let region = &self.regions[sprite.region_index as usize];
            let page = &self.pages[region.page_index as usize];
            SpriteView {
                index,
                sprite,
                region,
                page,
            }
        })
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

        let bytes_per_pixel_total: u128 = self
            .channels
            .iter()
            .map(|c| c.format.bytes_per_pixel() as u128)
            .sum();
        let mip_levels = self.meta.mip_levels.max(1);
        let mut estimated_gpu_bytes = 0u128;
        for page in &self.pages {
            let mut mw = page.size.width();
            let mut mh = page.size.height();
            for _ in 0..mip_levels {
                estimated_gpu_bytes += mw as u128 * mh as u128 * bytes_per_pixel_total;
                mw = (mw / 2).max(1);
                mh = (mh / 2).max(1);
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
    pub page_index: u32,
    pub channel_index: usize,
    pub channel_name: String,
    /// True iff pixels in `mips` are stored in premultiplied-alpha form (only applies to `ColorSrgb` with alpha).
    pub premultiplied_alpha: bool,
    /// Mip chain where `mips[0]` is the base full-resolution page and `mips[k]` is mip level `k`.
    pub mips: Vec<PixelBuffer>,
}

impl RenderedPage {
    #[inline]
    pub fn base(&self) -> &PixelBuffer {
        &self.mips[0]
    }

    #[inline]
    pub fn mips(&self) -> &[PixelBuffer] {
        &self.mips
    }
}

/// Complete offline packing output owning the validated [`Atlas`] and rendered pages.
#[derive(Debug, Clone)]
pub struct PackOutput {
    pub atlas: Atlas,
    pub pages: Vec<RenderedPage>,
}

impl PackOutput {
    pub fn page(&self, page_index: u32, channel_name: &str) -> Option<&RenderedPage> {
        self.pages
            .iter()
            .find(|p| p.page_index == page_index && p.channel_name == channel_name)
    }

    pub fn stats(&self) -> AtlasStats {
        self.atlas.stats()
    }
}
