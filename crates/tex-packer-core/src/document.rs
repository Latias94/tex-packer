//! Native Schema v4 JSON and TexturePacker exports, available with `serde`.
//! Use [`Atlas::to_json_pretty`] and [`Atlas::from_json`] for round trips. A parsed
//! [`AtlasDocument`] still needs [`AtlasDocument::try_into_atlas`] to validate page
//! ranges, geometry and references. Texture pixels are stored separately.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use tex_packer_layout::{Extent, Orientation, Rect};

use crate::atlas::{
    AnimationClip, Atlas, AtlasMeta, ChannelTextureBinding, PageInfo, Region, SourceGeometry,
    SpriteInfo,
};
use crate::channel::ChannelSpec;
use crate::error::{Result, TexPackerError};
use crate::polygon::SpritePolygon;

/// Native reversible persistence schema version (`4` for `v0.6.x` architecture).
pub const NATIVE_SCHEMA_VERSION: u32 = 4;

/// Borrowed zero-copy serialization view for an [`Atlas`] (no String cloning on export).
#[derive(Debug, Serialize)]
pub struct AtlasDocumentRef<'a> {
    /// Wire format revision, which must equal [`NATIVE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Producer identity and effective sampling settings.
    pub meta: &'a AtlasMeta,
    /// Synchronized channel descriptions in primary-first order.
    pub channels: &'a [ChannelSpec],
    /// Page dimensions and ranges into the region table.
    pub pages: Vec<PageDocRef>,
    /// Physical placements grouped by page.
    pub regions: Vec<RegionDoc>,
    /// Logical sprites in atlas order, including aliases.
    pub sprites: Vec<SpriteDocRef<'a>>,
    /// Optional clips referencing the logical sprite table.
    #[serde(skip_serializing_if = "slice_is_empty")]
    pub animations: &'a [AnimationClip],
    /// Optional published file and GPU format bindings by channel.
    #[serde(skip_serializing_if = "slice_is_empty")]
    pub textures: &'a [ChannelTextureBinding],
}

fn slice_is_empty<T>(s: &[T]) -> bool {
    s.is_empty()
}

/// Page record for export, indexing the flat region array.
#[derive(Debug, Serialize)]
pub struct PageDocRef {
    /// Zero-based position in the page table.
    pub index: u32,
    /// Full-resolution page width in pixels.
    pub width: u32,
    /// Full-resolution page height in pixels.
    pub height: u32,
    /// Inclusive index of the first region on this page.
    pub region_start: usize,
    /// Exclusive end of this page’s range in the region table.
    pub region_end: usize,
}

/// Half-open pixel rectangle, relative to the page or source canvas containing it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RectDoc {
    /// Inclusive left edge in pixels.
    pub x: u32,
    /// Inclusive top edge in pixels.
    pub y: u32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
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

/// Serialized rotation from the source crop to the atlas content.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OrientationDoc {
    /// Source axes are unchanged.
    Upright,
    /// The crop is stored a quarter turn clockwise.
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

/// Physical page placement referenced by one or more logical sprites.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RegionDoc {
    /// Zero-based index into the page table.
    pub page_index: u32,
    /// Oriented content in page pixels, excluding gutters.
    pub content: RectDoc,
    /// Full reservation in page pixels, including spacing and alignment.
    pub allocation: RectDoc,
    /// Rotation applied to the crop on this page.
    pub orientation: OrientationDoc,
}

/// Export record borrowing the sprite key and optional polygon.
#[derive(Debug, Serialize)]
pub struct SpriteDocRef<'a> {
    /// Logical name used for lookup.
    pub key: &'a str,
    /// Zero-based index into the shared physical region table.
    pub region_index: u32,
    /// Original `[width, height]` in pixels before trimming.
    pub source_size: [u32; 2],
    /// Retained rectangle in the unrotated source canvas.
    pub crop: RectDoc,
    /// Pivot normalized against the full source dimensions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pivot: Option<[f32; 2]>,
    /// Original `[left, top, right, bottom]` border insets in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nine_slice: Option<[u32; 4]>,
    /// Optional outline in unrotated crop-local pixel coordinates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polygon: Option<&'a SpritePolygon>,
}

/// Owned strict wire document for native schema v4 deserialization & validation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AtlasDocument {
    /// Wire format revision, which must equal [`NATIVE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Producer identity and effective sampling settings.
    pub meta: AtlasMeta,
    /// Synchronized channel descriptions in primary-first order.
    pub channels: Vec<ChannelSpec>,
    /// Page dimensions and ranges into the region table.
    pub pages: Vec<PageDoc>,
    /// Physical placements grouped by page.
    pub regions: Vec<RegionDoc>,
    /// Logical sprites in atlas order, including aliases.
    pub sprites: Vec<SpriteDoc>,
    /// Optional clips referencing the logical sprite table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub animations: Vec<AnimationClip>,
    /// Optional published file and GPU format bindings by channel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub textures: Vec<ChannelTextureBinding>,
}

/// Page dimensions and region range read from a native document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PageDoc {
    /// Zero-based position in the page table.
    pub index: u32,
    /// Full-resolution page width in pixels.
    pub width: u32,
    /// Full-resolution page height in pixels.
    pub height: u32,
    /// Inclusive index of the first region on this page.
    pub region_start: usize,
    /// Exclusive end of this page’s range in the region table.
    pub region_end: usize,
}

/// Owned reconstruction data for a logical sprite in a native document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SpriteDoc {
    /// Logical name used for lookup.
    pub key: String,
    /// Zero-based index into the shared physical region table.
    pub region_index: u32,
    /// Original `[width, height]` in pixels before trimming.
    pub source_size: [u32; 2],
    /// Retained rectangle in the unrotated source canvas.
    pub crop: RectDoc,
    /// Pivot normalized against the full source dimensions.
    #[serde(default)]
    pub pivot: Option<[f32; 2]>,
    /// Original `[left, top, right, bottom]` border insets in pixels.
    #[serde(default)]
    pub nine_slice: Option<[u32; 4]>,
    /// Optional outline in unrotated crop-local pixel coordinates.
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
            animations: &self.animations,
            textures: &self.textures,
        }
    }

    /// Serializes atlas metadata as indented Native Schema v4 JSON.
    /// Serialization failures are reported as [`TexPackerError::InvalidDocument`].
    pub fn to_json_pretty(&self) -> Result<String> {
        serde_json::to_string_pretty(&self.as_document()).map_err(|e| {
            TexPackerError::InvalidDocument {
                reason: e.to_string(),
            }
        })
    }

    /// Parses a native JSON document and validates it before returning an atlas.
    /// Rejects malformed JSON, unsupported versions and inconsistent atlas records.
    pub fn from_json(json: &str) -> Result<Self> {
        let doc: AtlasDocument =
            serde_json::from_str(json).map_err(|e| TexPackerError::InvalidDocument {
                reason: e.to_string(),
            })?;
        doc.try_into_atlas()
    }
}

impl AtlasDocument {
    /// Validates every geometric, reference, overlap, channel, and animation invariant in a single pass.
    pub fn try_into_atlas(self) -> Result<Atlas> {
        if self.schema_version != NATIVE_SCHEMA_VERSION {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "unsupported schema_version {}; expected {NATIVE_SCHEMA_VERSION}",
                    self.schema_version
                ),
            });
        }

        let mut pages = Vec::with_capacity(self.pages.len());
        for p in self.pages {
            let size =
                Extent::new(p.width, p.height).map_err(|e| TexPackerError::InvalidDocument {
                    reason: e.to_string(),
                })?;
            pages.push(PageInfo {
                index: p.index,
                size,
                regions_range: p.region_start..p.region_end,
            });
        }

        let regions: Vec<Region> = self
            .regions
            .into_iter()
            .map(|r| Region {
                page_index: r.page_index,
                content: r.content.into(),
                allocation: r.allocation.into(),
                orientation: r.orientation.into(),
            })
            .collect();

        let mut sprites = Vec::with_capacity(self.sprites.len());
        for s in self.sprites {
            let original = Extent::new(s.source_size[0], s.source_size[1]).map_err(|e| {
                TexPackerError::InvalidDocument {
                    reason: e.to_string(),
                }
            })?;
            sprites.push(SpriteInfo {
                key: s.key.into_boxed_str(),
                region_index: s.region_index,
                source: SourceGeometry {
                    original,
                    crop: s.crop.into(),
                },
                pivot: s.pivot,
                nine_slice: s.nine_slice,
                polygon: s.polygon,
            });
        }

        Atlas::from_validated_parts(
            self.meta,
            self.channels,
            pages,
            regions,
            sprites,
            self.animations,
            self.textures,
        )
    }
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
