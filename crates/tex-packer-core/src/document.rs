use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use tex_packer_layout::{Extent, Orientation, Rect};

use crate::atlas::{Atlas, AtlasMeta, PageInfo, Region, SourceGeometry, SpriteInfo};
use crate::channel::ChannelSpec;
use crate::error::{Result, TexPackerError};
use crate::polygon::SpritePolygon;

/// Native reversible persistence schema version (`4` for `v0.6.x` architecture).
pub const NATIVE_SCHEMA_VERSION: u32 = 4;

/// Borrowed zero-copy serialization view for an [`Atlas`] (no String cloning on export).
#[derive(Debug, Serialize)]
pub struct AtlasDocumentRef<'a> {
    pub schema_version: u32,
    pub meta: &'a AtlasMeta,
    pub channels: &'a [ChannelSpec],
    pub pages: Vec<PageDocRef>,
    pub regions: Vec<RegionDoc>,
    pub sprites: Vec<SpriteDocRef<'a>>,
}

#[derive(Debug, Serialize)]
pub struct PageDocRef {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub region_start: usize,
    pub region_end: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RectDoc {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl From<Rect> for RectDoc {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

impl From<RectDoc> for Rect {
    fn from(r: RectDoc) -> Self {
        Self::new(r.x, r.y, r.w, r.h)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OrientationDoc {
    Upright,
    Rotated90Cw,
}

impl From<Orientation> for OrientationDoc {
    fn from(o: Orientation) -> Self {
        match o {
            Orientation::Upright => Self::Upright,
            Orientation::Rotated90Cw => Self::Rotated90Cw,
        }
    }
}

impl From<OrientationDoc> for Orientation {
    fn from(o: OrientationDoc) -> Self {
        match o {
            OrientationDoc::Upright => Self::Upright,
            OrientationDoc::Rotated90Cw => Self::Rotated90Cw,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RegionDoc {
    pub page_index: u32,
    pub content: RectDoc,
    pub allocation: RectDoc,
    pub orientation: OrientationDoc,
}

#[derive(Debug, Serialize)]
pub struct SpriteDocRef<'a> {
    pub key: &'a str,
    pub region_index: u32,
    pub source_size: [u32; 2],
    pub crop: RectDoc,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pivot: Option<[f32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nine_slice: Option<[u32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polygon: Option<&'a SpritePolygon>,
}

/// Owned strict wire document for native schema v3 deserialization & validation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AtlasDocument {
    pub schema_version: u32,
    pub meta: AtlasMeta,
    pub channels: Vec<ChannelSpec>,
    pub pages: Vec<PageDoc>,
    pub regions: Vec<RegionDoc>,
    pub sprites: Vec<SpriteDoc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PageDoc {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub region_start: usize,
    pub region_end: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SpriteDoc {
    pub key: String,
    pub region_index: u32,
    pub source_size: [u32; 2],
    pub crop: RectDoc,
    #[serde(default)]
    pub pivot: Option<[f32; 2]>,
    #[serde(default)]
    pub nine_slice: Option<[u32; 4]>,
    #[serde(default)]
    pub polygon: Option<SpritePolygon>,
}

impl Atlas {
    /// Creates a zero-copy borrowed native v4 document view ready for serialization.
    pub fn as_document(&self) -> AtlasDocumentRef<'_> {
        AtlasDocumentRef {
            schema_version: NATIVE_SCHEMA_VERSION,
            meta: &self.meta,
            channels: &self.channels,
            pages: self
                .pages
                .iter()
                .map(|p| PageDocRef {
                    index: p.index,
                    width: p.size.width(),
                    height: p.size.height(),
                    region_start: p.regions_range.start,
                    region_end: p.regions_range.end,
                })
                .collect(),
            regions: self
                .regions
                .iter()
                .map(|r| RegionDoc {
                    page_index: r.page_index,
                    content: r.content.into(),
                    allocation: r.allocation.into(),
                    orientation: r.orientation.into(),
                })
                .collect(),
            sprites: self
                .sprites
                .iter()
                .map(|s| SpriteDocRef {
                    key: s.key(),
                    region_index: s.region_index,
                    source_size: [s.source.original.width(), s.source.original.height()],
                    crop: s.source.crop.into(),
                    pivot: s.pivot,
                    nine_slice: s.nine_slice,
                    polygon: s.polygon.as_ref(),
                })
                .collect(),
        }
    }

    pub fn to_json_pretty(&self) -> Result<String> {
        serde_json::to_string_pretty(&self.as_document()).map_err(|e| {
            TexPackerError::InvalidDocument {
                reason: e.to_string(),
            }
        })
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let doc: AtlasDocument =
            serde_json::from_str(json).map_err(|e| TexPackerError::InvalidDocument {
                reason: e.to_string(),
            })?;
        doc.try_into_atlas()
    }
}

impl AtlasDocument {
    /// Validates every geometric, reference, overlap, and channel invariant in a single pass.
    pub fn try_into_atlas(self) -> Result<Atlas> {
        if self.schema_version != NATIVE_SCHEMA_VERSION {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "unsupported schema_version {}; expected {NATIVE_SCHEMA_VERSION}",
                    self.schema_version
                ),
            });
        }
        if self.channels.is_empty() {
            return Err(TexPackerError::InvalidDocument {
                reason: "channels must not be empty".into(),
            });
        }
        if self.meta.mip_levels == 0 || self.meta.mip_levels > 16 {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "meta.mip_levels {} out of valid range 1..=16",
                    self.meta.mip_levels
                ),
            });
        }
        if self.meta.spacing[3] == 0 {
            return Err(TexPackerError::InvalidDocument {
                reason: "meta.spacing[3] (align) must be >= 1".into(),
            });
        }
        let mut seen_channels = HashSet::with_capacity(self.channels.len());
        for ch in &self.channels {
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
            ) && ch.format == crate::pixel::PixelFormat::R8
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "channel '{}' cannot use R8 format for TangentNormal",
                        ch.name
                    ),
                });
            }
        }

        let mut pages = Vec::with_capacity(self.pages.len());
        let mut expected_region_cursor = 0usize;
        for (idx, p) in self.pages.into_iter().enumerate() {
            if p.index as usize != idx {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("page index {} does not match position {idx}", p.index),
                });
            }
            let size =
                Extent::new(p.width, p.height).map_err(|e| TexPackerError::InvalidDocument {
                    reason: e.to_string(),
                })?;
            if p.region_start != expected_region_cursor
                || p.region_start > p.region_end
                || p.region_end > self.regions.len()
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "page {idx} region range {}..{} is non-contiguous or out of bounds (expected start {expected_region_cursor}, total {})",
                        p.region_start,
                        p.region_end,
                        self.regions.len()
                    ),
                });
            }
            expected_region_cursor = p.region_end;
            pages.push(PageInfo {
                index: p.index,
                size,
                regions_range: p.region_start..p.region_end,
            });
        }
        if expected_region_cursor != self.regions.len() {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "page region ranges end at {expected_region_cursor} but document has {} regions",
                    self.regions.len()
                ),
            });
        }

        let mut regions = Vec::with_capacity(self.regions.len());
        let mut per_page_allocs: Vec<Vec<Rect>> = vec![Vec::new(); pages.len()];
        for (r_idx, r) in self.regions.into_iter().enumerate() {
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
            let content: Rect = r.content.into();
            let allocation: Rect = r.allocation.into();
            let page_bounds = Rect::from_extent(0, 0, page.size);
            if content.is_empty() || allocation.is_empty() {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("region {r_idx} has empty content or allocation rect"),
                });
            }
            if !allocation.contains(&content) || !page_bounds.contains(&allocation) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("region {r_idx} violates containment bounds"),
                });
            }
            per_page_allocs[r.page_index as usize].push(allocation);
            regions.push(Region {
                page_index: r.page_index,
                content,
                allocation,
                orientation: r.orientation.into(),
            });
        }

        // Sweep-line overlap verification per page.
        for (page_idx, allocs) in per_page_allocs.iter().enumerate() {
            if has_overlap(allocs) {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("page {page_idx} contains overlapping region allocations"),
                });
            }
        }

        let mut ref_counts = vec![0usize; regions.len()];
        let mut sprites = Vec::with_capacity(self.sprites.len());
        for (s_idx, s) in self.sprites.into_iter().enumerate() {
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
            if let Some(ref poly) = s.polygon
                && (poly.vertices.len() < 3
                    || poly.vertices.len() > u16::MAX as usize
                    || !poly.area.is_finite()
                    || poly.area < 0.0
                    || !poly.area_savings.is_finite()
                    || !(0.0..=1.0).contains(&poly.area_savings)
                    || poly
                        .vertices
                        .iter()
                        .any(|&[vx, vy]| !vx.is_finite() || !vy.is_finite()))
            {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("sprite '{}' has invalid polygon geometry", s.key),
                });
            }
            let Some(region) = regions.get(s.region_index as usize) else {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!(
                        "sprite {s_idx} ('{}') references missing region {}",
                        s.key, s.region_index
                    ),
                });
            };
            let original = Extent::new(s.source_size[0], s.source_size[1]).map_err(|e| {
                TexPackerError::InvalidDocument {
                    reason: e.to_string(),
                }
            })?;
            let crop: Rect = s.crop.into();
            if !Rect::from_extent(0, 0, original).contains(&crop) {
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
            sprites.push(SpriteInfo {
                key: s.key.into_boxed_str(),
                region_index: s.region_index,
                source: SourceGeometry { original, crop },
                pivot: s.pivot,
                nine_slice: s.nine_slice,
                polygon: s.polygon,
            });
        }

        if let Some(orphan) = ref_counts.iter().position(|&c| c == 0) {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("region {orphan} is unreferenced by any sprite"),
            });
        }

        Ok(Atlas {
            pages,
            regions,
            sprites,
            channels: self.channels,
            meta: self.meta,
        })
    }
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

// --- Typed Standard TexturePacker JSON Exporters (zero serde_json::Value bloat) ---

#[derive(Debug, Serialize)]
struct TpSize {
    w: u32,
    h: u32,
}

#[derive(Debug, Serialize)]
struct TpRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Debug, Serialize)]
struct TpPivot {
    x: f32,
    y: f32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TpFrameEntry {
    frame: TpRect,
    rotated: bool,
    trimmed: bool,
    sprite_source_size: TpRect,
    source_size: TpSize,
    pivot: TpPivot,
    page: u32,
    page_size: TpSize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TpArrayFrame<'a> {
    filename: &'a str,
    frame: TpRect,
    rotated: bool,
    trimmed: bool,
    sprite_source_size: TpRect,
    source_size: TpSize,
    pivot: TpPivot,
}

#[derive(Debug, Serialize)]
struct TpMeta<'a> {
    app: &'a str,
    version: &'a str,
    format: &'a str,
    scale: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<TpSize>,
}

#[derive(Debug, Serialize)]
struct TpHashDocument<'a> {
    frames: BTreeMap<&'a str, TpFrameEntry>,
    meta: TpMeta<'a>,
}

#[derive(Debug, Serialize)]
struct TpPageArray<'a> {
    image: String,
    format: &'a str,
    size: TpSize,
    scale: f32,
    frames: Vec<TpArrayFrame<'a>>,
}

#[derive(Debug, Serialize)]
struct TpMultiArrayDocument<'a> {
    textures: Vec<TpPageArray<'a>>,
    meta: TpMeta<'a>,
}

/// Exports standard TexturePacker JSON-Hash using strongly typed structs (zero dynamic JSON tree).
///
/// Rejects duplicate keys unless `allow_lossy_duplicates` is explicitly `true`.
pub fn export_texturepacker_hash(
    atlas: &Atlas,
    page_names: &[String],
    allow_lossy_duplicates: bool,
) -> Result<String> {
    let mut frames = BTreeMap::new();
    let mut seen = HashSet::with_capacity(atlas.sprites.len());
    for view in atlas.sprites() {
        if !allow_lossy_duplicates && !seen.insert(view.key()) {
            return Err(TexPackerError::DuplicateKey {
                key: view.key().to_owned(),
            });
        }
        let c = view.content();
        let src = view.source();
        let pivot = view.pivot().unwrap_or([0.5, 0.5]);
        frames.insert(
            view.key(),
            TpFrameEntry {
                // Standard TexturePacker JSON (PixiJS / Phaser / Godot importers):
                // `frame.{x, y}` is the physical top-left in the atlas page while `frame.{w, h}`
                // stores the UNROTATED cropped dimensions; consumers swap w/h when `rotated: true`.
                frame: TpRect {
                    x: c.x,
                    y: c.y,
                    w: src.crop.w,
                    h: src.crop.h,
                },
                rotated: view.orientation().is_rotated(),
                trimmed: view.trimmed(),
                sprite_source_size: TpRect {
                    x: src.crop.x,
                    y: src.crop.y,
                    w: src.crop.w,
                    h: src.crop.h,
                },
                source_size: TpSize {
                    w: src.original.width(),
                    h: src.original.height(),
                },
                pivot: TpPivot {
                    x: pivot[0],
                    y: pivot[1],
                },
                page: view.page_index(),
                page_size: TpSize {
                    w: view.page_size().width(),
                    h: view.page_size().height(),
                },
            },
        );
    }

    let primary_fmt = atlas
        .channels
        .first()
        .map_or("RGBA8", |c| c.format.as_str());
    let doc = TpHashDocument {
        frames,
        meta: TpMeta {
            app: &atlas.meta.app,
            version: &atlas.meta.version,
            format: primary_fmt,
            scale: 1.0,
            image: (atlas.pages.len() == 1)
                .then(|| page_names.first().map(String::as_str))
                .flatten(),
            size: (atlas.pages.len() == 1).then(|| TpSize {
                w: atlas.pages[0].size.width(),
                h: atlas.pages[0].size.height(),
            }),
        },
    };
    serde_json::to_string_pretty(&doc).map_err(|e| TexPackerError::InvalidDocument {
        reason: e.to_string(),
    })
}

/// Exports a single page of an [`Atlas`] as standard TexturePacker JSON-Hash with complete
/// `meta.image` and `meta.size` (eliminating missing image mappings on multi-page atlases).
pub fn export_texturepacker_hash_page(
    atlas: &Atlas,
    page_index: u32,
    image_name: &str,
    allow_lossy_duplicates: bool,
) -> Result<String> {
    let page =
        atlas
            .pages
            .get(page_index as usize)
            .ok_or_else(|| TexPackerError::InvalidDocument {
                reason: format!("page index {page_index} out of bounds"),
            })?;
    let mut frames = BTreeMap::new();
    let mut seen = HashSet::new();
    for view in atlas.page_sprites(page_index) {
        if !allow_lossy_duplicates && !seen.insert(view.key()) {
            return Err(TexPackerError::DuplicateKey {
                key: view.key().to_owned(),
            });
        }
        let c = view.content();
        let src = view.source();
        let pivot = view.pivot().unwrap_or([0.5, 0.5]);
        frames.insert(
            view.key(),
            TpFrameEntry {
                frame: TpRect {
                    x: c.x,
                    y: c.y,
                    w: src.crop.w,
                    h: src.crop.h,
                },
                rotated: view.orientation().is_rotated(),
                trimmed: view.trimmed(),
                sprite_source_size: TpRect {
                    x: src.crop.x,
                    y: src.crop.y,
                    w: src.crop.w,
                    h: src.crop.h,
                },
                source_size: TpSize {
                    w: src.original.width(),
                    h: src.original.height(),
                },
                pivot: TpPivot {
                    x: pivot[0],
                    y: pivot[1],
                },
                page: page_index,
                page_size: TpSize {
                    w: page.size.width(),
                    h: page.size.height(),
                },
            },
        );
    }
    let primary_fmt = atlas
        .channels
        .first()
        .map_or("RGBA8", |c| c.format.as_str());
    let doc = TpHashDocument {
        frames,
        meta: TpMeta {
            app: &atlas.meta.app,
            version: &atlas.meta.version,
            format: primary_fmt,
            scale: 1.0,
            image: Some(image_name),
            size: Some(TpSize {
                w: page.size.width(),
                h: page.size.height(),
            }),
        },
    };
    serde_json::to_string_pretty(&doc).map_err(|e| TexPackerError::InvalidDocument {
        reason: e.to_string(),
    })
}

/// Exports lossless multi-page TexturePacker JSON-Array preserving all duplicate keys and order.
pub fn export_texturepacker_array(atlas: &Atlas, page_names: &[String]) -> Result<String> {
    let primary_fmt = atlas
        .channels
        .first()
        .map_or("RGBA8", |c| c.format.as_str());
    let mut textures = Vec::with_capacity(atlas.pages.len());

    for page in &atlas.pages {
        let image = page_names
            .get(page.index as usize)
            .cloned()
            .unwrap_or_else(|| format!("page_{}.png", page.index));
        let frames: Vec<TpArrayFrame<'_>> = atlas
            .page_sprites(page.index)
            .map(|view| {
                let c = view.content();
                let src = view.source();
                let pivot = view.pivot().unwrap_or([0.5, 0.5]);
                TpArrayFrame {
                    filename: view.key(),
                    frame: TpRect {
                        x: c.x,
                        y: c.y,
                        w: src.crop.w,
                        h: src.crop.h,
                    },
                    rotated: view.orientation().is_rotated(),
                    trimmed: view.trimmed(),
                    sprite_source_size: TpRect {
                        x: src.crop.x,
                        y: src.crop.y,
                        w: src.crop.w,
                        h: src.crop.h,
                    },
                    source_size: TpSize {
                        w: src.original.width(),
                        h: src.original.height(),
                    },
                    pivot: TpPivot {
                        x: pivot[0],
                        y: pivot[1],
                    },
                }
            })
            .collect();

        textures.push(TpPageArray {
            image,
            format: primary_fmt,
            size: TpSize {
                w: page.size.width(),
                h: page.size.height(),
            },
            scale: 1.0,
            frames,
        });
    }

    let doc = TpMultiArrayDocument {
        textures,
        meta: TpMeta {
            app: &atlas.meta.app,
            version: &atlas.meta.version,
            format: primary_fmt,
            scale: 1.0,
            image: None,
            size: None,
        },
    };
    serde_json::to_string_pretty(&doc).map_err(|e| TexPackerError::InvalidDocument {
        reason: e.to_string(),
    })
}
