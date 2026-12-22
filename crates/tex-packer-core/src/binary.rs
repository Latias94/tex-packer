//! Compact, zero-dependency binary persistence (`TPAT` v1) for [`Atlas`].
//!
//! Designed for fast runtime game loading without `serde` or `serde_json` overhead
//! (available even under `--no-default-features` and `wasm32-unknown-unknown`).
//! All deserialized bytes undergo strict bounds, allocation-cap, and full geometric
//! invariant verification before constructing an [`Atlas`] via [`Atlas::from_bytes`].

use tex_packer_layout::{Extent, Orientation, Rect};

use crate::atlas::{
    AnimationClip, AnimationDirection, AnimationFrame, Atlas, AtlasMeta, ChannelTextureBinding,
    GpuTextureFormat, PageInfo, Region, SourceGeometry, SpriteInfo, TextureContainer,
};
use crate::channel::{ChannelSemantic, ChannelSpec, NormalRotation};
use crate::error::{Result, TexPackerError};
use crate::pixel::PixelFormat;
use crate::polygon::SpritePolygon;

/// 4-byte file signature for `tex-packer` compact binary atlases.
pub const BINARY_MAGIC: [u8; 4] = *b"TPAT";
/// Current binary atlas format version.
pub const BINARY_VERSION: u16 = 1;

const MAX_STRING_BYTES: usize = 64 * 1024;
const MAX_TABLE_ENTRIES: usize = 1 << 22; // 4M entries cap against malformed length prefixes
const MAX_DECODE_ALLOC_BYTES: usize = 256 * 1024 * 1024; // 256 MiB cumulative decode allocation cap

impl Atlas {
    /// Serializes this [`Atlas`] into the compact little-endian `TPAT` v1 binary format.
    ///
    /// Verifies the same cumulative decode allocation budget (`256 MiB`) enforced by
    /// [`Self::from_bytes`] so emitted binaries are guaranteed to decode cleanly.
    ///
    /// The bytes describe the layout and metadata. Store the rendered texture data separately.
    ///
    /// ```
    /// use tex_packer_core::{Atlas, Options, PixelView, SpriteInput};
    ///
    /// let view = PixelView::from_rgba8(1, 1, &[255, 255, 255, 255])?;
    /// let sprites = [SpriteInput::single("dot", view)];
    /// let options = Options::default();
    /// let atlas = Atlas::prepare(&sprites, &options)?.layout()?;
    /// let bytes = atlas.to_bytes()?;
    /// assert!(bytes.starts_with(b"TPAT"));
    /// let loaded = Atlas::from_bytes(&bytes)?;
    /// assert_eq!(loaded.sprite("dot").unwrap().content(), atlas.regions()[0].content);
    /// # Ok::<(), tex_packer_core::TexPackerError>(())
    /// ```
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        self.check_binary_decode_budget()?;
        let mut out = Vec::with_capacity(
            64 + self.pages.len() * 20 + self.regions.len() * 37 + self.sprites.len() * 48,
        );

        // Header: magic (4) + version (2) + flags (2).
        out.extend_from_slice(&BINARY_MAGIC);
        write_u16(&mut out, BINARY_VERSION);
        write_u16(&mut out, 0);

        // Meta section.
        write_str(&mut out, &self.meta.app)?;
        write_str(&mut out, &self.meta.version)?;
        for s in self.meta.spacing {
            write_u32(&mut out, s);
        }
        write_u32(&mut out, self.meta.mip_levels);
        let meta_flags = u8::from(self.meta.alpha_bleed)
            | (u8::from(self.meta.mask_secondary_channels) << 1)
            | (u8::from(self.meta.premultiplied_alpha) << 2);
        out.push(meta_flags);
        out.push(self.meta.bleed_threshold);

        // Channels section.
        write_table_len(&mut out, self.channels.len())?;
        for ch in &self.channels {
            write_str(&mut out, &ch.name)?;
            out.push(encode_format(ch.format));
            let (sem_tag, rot_tag) = encode_semantic(ch.semantic);
            out.push(sem_tag);
            out.push(rot_tag);
            out.extend_from_slice(&ch.default_fill);
        }

        // Pages section.
        write_table_len(&mut out, self.pages.len())?;
        for p in &self.pages {
            write_u32(&mut out, p.index);
            write_u32(&mut out, p.size.width());
            write_u32(&mut out, p.size.height());
            write_len(&mut out, p.regions_range.start)?;
            write_len(&mut out, p.regions_range.end)?;
        }

        // Regions section.
        write_table_len(&mut out, self.regions.len())?;
        for r in &self.regions {
            write_u32(&mut out, r.page_index);
            write_rect(&mut out, r.content);
            write_rect(&mut out, r.allocation);
            out.push(match r.orientation {
                Orientation::Upright => 0,
                Orientation::Rotated90Cw => 1,
            });
        }

        // Sprites section.
        write_table_len(&mut out, self.sprites.len())?;
        for s in &self.sprites {
            write_str(&mut out, &s.key)?;
            write_u32(&mut out, s.region_index);
            write_u32(&mut out, s.source.original.width());
            write_u32(&mut out, s.source.original.height());
            write_rect(&mut out, s.source.crop);
            let flags = u8::from(s.pivot.is_some())
                | (u8::from(s.nine_slice.is_some()) << 1)
                | (u8::from(s.polygon.is_some()) << 2);
            out.push(flags);
            if let Some(p) = s.pivot {
                write_f32(&mut out, p[0]);
                write_f32(&mut out, p[1]);
            }
            if let Some(ns) = s.nine_slice {
                for v in ns {
                    write_u32(&mut out, v);
                }
            }
            if let Some(ref poly) = s.polygon {
                write_f32(&mut out, poly.area);
                write_f32(&mut out, poly.area_savings);
                let vlen = u16::try_from(poly.vertices.len()).map_err(|_| {
                    TexPackerError::InvalidDocument {
                        reason: "sprite polygon vertex count exceeds u16::MAX".into(),
                    }
                })?;
                write_u16(&mut out, vlen);
                for &[vx, vy] in &poly.vertices {
                    write_f32(&mut out, vx);
                    write_f32(&mut out, vy);
                }
            }
        }

        // Animations section.
        write_table_len(&mut out, self.animations.len())?;
        for clip in &self.animations {
            write_str(&mut out, &clip.name)?;
            out.push(encode_direction(clip.direction));
            match clip.repeat {
                Some(r) => {
                    out.push(1);
                    write_u32(&mut out, r);
                }
                None => out.push(0),
            }
            write_table_len(&mut out, clip.frames.len())?;
            for f in &clip.frames {
                write_u32(&mut out, f.sprite_index);
                write_u32(&mut out, f.duration_ms);
            }
        }

        // Published texture bindings section.
        write_table_len(&mut out, self.textures.len())?;
        for tex in &self.textures {
            write_str(&mut out, &tex.channel)?;
            out.push(encode_container(tex.container));
            out.push(encode_gpu_format(tex.gpu_format));
            out.push(u8::from(tex.is_array));
            write_table_len(&mut out, tex.files.len())?;
            for f in &tex.files {
                write_str(&mut out, f)?;
            }
        }

        Ok(out)
    }

    /// Deserializes and strictly validates an [`Atlas`] from compact `TPAT` v1 binary bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut rd = Reader::new(bytes);

        let magic = rd.read_array::<4>()?;
        if magic != BINARY_MAGIC {
            return Err(TexPackerError::InvalidDocument {
                reason: "invalid binary atlas magic header (expected 'TPAT')".into(),
            });
        }
        let version = rd.read_u16()?;
        if version != BINARY_VERSION {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "unsupported binary atlas version {version}; expected {BINARY_VERSION}"
                ),
            });
        }
        let flags = rd.read_u16()?;
        if flags != 0 {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("unsupported binary atlas header flags 0x{flags:04x}"),
            });
        }

        // Meta.
        let app = rd.read_string()?;
        let ver_str = rd.read_string()?;
        let spacing = [
            rd.read_u32()?,
            rd.read_u32()?,
            rd.read_u32()?,
            rd.read_u32()?,
        ];
        let mip_levels = rd.read_u32()?;
        let meta_flags = rd.read_u8()?;
        if (meta_flags & !0x07) != 0 {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("unknown binary meta flags 0x{meta_flags:02x}"),
            });
        }
        let bleed_threshold = rd.read_u8()?;
        let meta = AtlasMeta {
            app,
            version: ver_str,
            spacing,
            mip_levels,
            alpha_bleed: (meta_flags & 1) != 0,
            bleed_threshold,
            mask_secondary_channels: (meta_flags & 2) != 0,
            premultiplied_alpha: (meta_flags & 4) != 0,
        };

        // Channels (minimum 11 bytes each: 4-byte len + 3 tags + 4 default_fill).
        let ch_count = rd.read_count(11, core::mem::size_of::<ChannelSpec>())?;
        let mut channels = try_vec_with_capacity::<ChannelSpec>(ch_count)?;
        for _ in 0..ch_count {
            let name = rd.read_string()?;
            let format = decode_format(rd.read_u8()?)?;
            let semantic = decode_semantic(rd.read_u8()?, rd.read_u8()?)?;
            let default_fill = rd.read_array::<4>()?;
            channels.push(ChannelSpec {
                name,
                format,
                semantic,
                default_fill,
            });
        }

        // Pages (20 bytes each).
        let page_count = rd.read_count(20, core::mem::size_of::<PageInfo>())?;
        let mut pages = try_vec_with_capacity::<PageInfo>(page_count)?;
        for _ in 0..page_count {
            let index = rd.read_u32()?;
            let width = rd.read_u32()?;
            let height = rd.read_u32()?;
            let r_start = rd.read_u32()? as usize;
            let r_end = rd.read_u32()? as usize;
            let size = Extent::new(width, height).map_err(|e| TexPackerError::InvalidDocument {
                reason: e.to_string(),
            })?;
            pages.push(PageInfo {
                index,
                size,
                regions_range: r_start..r_end,
            });
        }

        // Regions (37 bytes each).
        let reg_count = rd.read_count(37, core::mem::size_of::<Region>())?;
        let mut regions = try_vec_with_capacity::<Region>(reg_count)?;
        for _ in 0..reg_count {
            let page_index = rd.read_u32()?;
            let content = rd.read_rect()?;
            let allocation = rd.read_rect()?;
            let orientation = match rd.read_u8()? {
                0 => Orientation::Upright,
                1 => Orientation::Rotated90Cw,
                other => {
                    return Err(TexPackerError::InvalidDocument {
                        reason: format!("unknown region orientation tag {other}"),
                    });
                }
            };
            regions.push(Region {
                page_index,
                content,
                allocation,
                orientation,
            });
        }

        // Sprites (minimum 33 bytes each).
        let sprite_count = rd.read_count(33, core::mem::size_of::<SpriteInfo>())?;
        let mut sprites = try_vec_with_capacity::<SpriteInfo>(sprite_count)?;
        for _ in 0..sprite_count {
            let key = rd.read_string()?.into_boxed_str();
            let region_index = rd.read_u32()?;
            let orig_w = rd.read_u32()?;
            let orig_h = rd.read_u32()?;
            let original =
                Extent::new(orig_w, orig_h).map_err(|e| TexPackerError::InvalidDocument {
                    reason: e.to_string(),
                })?;
            let crop = rd.read_rect()?;
            let sflags = rd.read_u8()?;
            if (sflags & !0x07) != 0 {
                return Err(TexPackerError::InvalidDocument {
                    reason: format!("unknown sprite flags 0x{sflags:02x}"),
                });
            }
            let pivot = if (sflags & 1) != 0 {
                Some([rd.read_f32()?, rd.read_f32()?])
            } else {
                None
            };
            let nine_slice = if (sflags & 2) != 0 {
                Some([
                    rd.read_u32()?,
                    rd.read_u32()?,
                    rd.read_u32()?,
                    rd.read_u32()?,
                ])
            } else {
                None
            };
            let polygon = if (sflags & 4) != 0 {
                let area = rd.read_f32()?;
                let area_savings = rd.read_f32()?;
                let vlen = rd.read_u16()? as usize;
                if rd.remaining() < vlen * 8 {
                    return Err(TexPackerError::InvalidDocument {
                        reason: "truncated binary polygon vertex table".into(),
                    });
                }
                rd.charge_alloc(vlen, core::mem::size_of::<[f32; 2]>())?;
                let mut vertices = try_vec_with_capacity::<[f32; 2]>(vlen)?;
                for _ in 0..vlen {
                    vertices.push([rd.read_f32()?, rd.read_f32()?]);
                }
                Some(SpritePolygon {
                    vertices,
                    area,
                    area_savings,
                })
            } else {
                None
            };
            sprites.push(SpriteInfo {
                key,
                region_index,
                source: SourceGeometry { original, crop },
                pivot,
                nine_slice,
                polygon,
            });
        }

        // Animations (minimum 10 bytes each).
        let anim_count = rd.read_count(10, core::mem::size_of::<AnimationClip>())?;
        let mut animations = try_vec_with_capacity::<AnimationClip>(anim_count)?;
        for _ in 0..anim_count {
            let name = rd.read_string()?.into_boxed_str();
            let direction = decode_direction(rd.read_u8()?)?;
            let repeat = match rd.read_u8()? {
                0 => None,
                1 => Some(rd.read_u32()?),
                other => {
                    return Err(TexPackerError::InvalidDocument {
                        reason: format!("invalid animation repeat flag {other}"),
                    });
                }
            };
            let frame_count = rd.read_count(8, core::mem::size_of::<AnimationFrame>())?;
            let mut frames = try_vec_with_capacity::<AnimationFrame>(frame_count)?;
            for _ in 0..frame_count {
                frames.push(AnimationFrame {
                    sprite_index: rd.read_u32()?,
                    duration_ms: rd.read_u32()?,
                });
            }
            animations.push(AnimationClip {
                name,
                frames,
                direction,
                repeat,
            });
        }

        // Published texture bindings (minimum 11 bytes each: 4 channel len + 3 tags + 4 files len).
        let tex_count = rd.read_count(11, core::mem::size_of::<ChannelTextureBinding>())?;
        let mut textures = try_vec_with_capacity::<ChannelTextureBinding>(tex_count)?;
        for _ in 0..tex_count {
            let channel = rd.read_string()?;
            let container = decode_container(rd.read_u8()?)?;
            let gpu_format = decode_gpu_format(rd.read_u8()?)?;
            let is_array = match rd.read_u8()? {
                0 => false,
                1 => true,
                other => {
                    return Err(TexPackerError::InvalidDocument {
                        reason: format!("invalid texture binding is_array flag {other}"),
                    });
                }
            };
            let file_count = rd.read_count(4, core::mem::size_of::<String>())?;
            let mut files = try_vec_with_capacity::<String>(file_count)?;
            for _ in 0..file_count {
                files.push(rd.read_string()?);
            }
            textures.push(ChannelTextureBinding {
                channel,
                container,
                gpu_format,
                is_array,
                files,
            });
        }

        if rd.remaining() != 0 {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "binary atlas has {} trailing unexpected byte(s)",
                    rd.remaining()
                ),
            });
        }

        Atlas::from_validated_parts(
            meta, channels, pages, regions, sprites, animations, textures,
        )
    }

    fn check_binary_decode_budget(&self) -> Result<()> {
        let mut total = 0usize;
        let mut charge = |count: usize, elem_size: usize| -> Result<()> {
            let bytes =
                count
                    .checked_mul(elem_size)
                    .ok_or_else(|| TexPackerError::InvalidDocument {
                        reason: "binary encode allocation budget overflow".into(),
                    })?;
            let next = total
                .checked_add(bytes)
                .ok_or_else(|| TexPackerError::InvalidDocument {
                    reason: "binary encode allocation budget overflow".into(),
                })?;
            if next > MAX_DECODE_ALLOC_BYTES {
                return Err(TexPackerError::AllocationLimitExceeded {
                    requested: next as u128,
                    limit: MAX_DECODE_ALLOC_BYTES,
                });
            }
            total = next;
            Ok(())
        };

        charge(self.meta.app.len(), 1)?;
        charge(self.meta.version.len(), 1)?;
        charge(self.channels.len(), core::mem::size_of::<ChannelSpec>())?;
        for ch in &self.channels {
            charge(ch.name.len(), 1)?;
        }
        charge(self.pages.len(), core::mem::size_of::<PageInfo>())?;
        charge(self.regions.len(), core::mem::size_of::<Region>())?;
        charge(self.sprites.len(), core::mem::size_of::<SpriteInfo>())?;
        for s in &self.sprites {
            charge(s.key.len(), 1)?;
            if let Some(ref poly) = s.polygon {
                charge(poly.vertices.len(), core::mem::size_of::<[f32; 2]>())?;
            }
        }
        charge(self.animations.len(), core::mem::size_of::<AnimationClip>())?;
        for clip in &self.animations {
            charge(clip.name.len(), 1)?;
            charge(clip.frames.len(), core::mem::size_of::<AnimationFrame>())?;
        }
        charge(
            self.textures.len(),
            core::mem::size_of::<ChannelTextureBinding>(),
        )?;
        for tex in &self.textures {
            charge(tex.channel.len(), 1)?;
            charge(tex.files.len(), core::mem::size_of::<String>())?;
            for f in &tex.files {
                charge(f.len(), 1)?;
            }
        }
        Ok(())
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    alloc_bytes: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            alloc_bytes: 0,
        }
    }

    fn charge_alloc(&mut self, count: usize, elem_size: usize) -> Result<()> {
        let bytes =
            count
                .checked_mul(elem_size)
                .ok_or_else(|| TexPackerError::InvalidDocument {
                    reason: "binary decode allocation overflow".into(),
                })?;
        let next =
            self.alloc_bytes
                .checked_add(bytes)
                .ok_or_else(|| TexPackerError::InvalidDocument {
                    reason: "binary decode allocation budget overflow".into(),
                })?;
        if next > MAX_DECODE_ALLOC_BYTES {
            return Err(TexPackerError::AllocationLimitExceeded {
                requested: next as u128,
                limit: MAX_DECODE_ALLOC_BYTES,
            });
        }
        self.alloc_bytes = next;
        Ok(())
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| TexPackerError::InvalidDocument {
                reason: "binary atlas offset overflow".into(),
            })?;
        if end > self.bytes.len() {
            return Err(TexPackerError::InvalidDocument {
                reason: "unexpected EOF while decoding binary atlas".into(),
            });
        }
        let s = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let s = self.read_slice(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(s);
        Ok(arr)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_rect(&mut self) -> Result<Rect> {
        Ok(Rect::new(
            self.read_u32()?,
            self.read_u32()?,
            self.read_u32()?,
            self.read_u32()?,
        ))
    }

    fn read_count(&mut self, min_bytes_per_entry: usize, elem_size: usize) -> Result<usize> {
        let count = self.read_u32()? as usize;
        if count > MAX_TABLE_ENTRIES {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("binary table entry count {count} exceeds limit"),
            });
        }
        let min_bytes = count.checked_mul(min_bytes_per_entry).ok_or_else(|| {
            TexPackerError::InvalidDocument {
                reason: "binary table byte size overflow".into(),
            }
        })?;
        if min_bytes > self.remaining() {
            return Err(TexPackerError::InvalidDocument {
                reason: format!(
                    "binary table claims {count} entries requiring at least {min_bytes} bytes, only {} remain",
                    self.remaining()
                ),
            });
        }
        self.charge_alloc(count, elem_size)?;
        Ok(count)
    }

    fn read_string(&mut self) -> Result<String> {
        let len = self.read_u32()? as usize;
        if len > MAX_STRING_BYTES || len > self.remaining() {
            return Err(TexPackerError::InvalidDocument {
                reason: format!("invalid binary string length {len}"),
            });
        }
        self.charge_alloc(len, 1)?;
        let raw = self.read_slice(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| TexPackerError::InvalidDocument {
                reason: "binary atlas string is not valid UTF-8".into(),
            })
    }
}

fn try_vec_with_capacity<T>(cap: usize) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(cap)
        .map_err(|_| TexPackerError::AllocationLimitExceeded {
            requested: (cap as u128).saturating_mul(core::mem::size_of::<T>() as u128),
            limit: MAX_DECODE_ALLOC_BYTES,
        })?;
    Ok(v)
}

#[inline]
fn write_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_f32(out: &mut Vec<u8>, v: f32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_rect(out: &mut Vec<u8>, r: Rect) {
    write_u32(out, r.x);
    write_u32(out, r.y);
    write_u32(out, r.w);
    write_u32(out, r.h);
}

fn write_len(out: &mut Vec<u8>, len: usize) -> Result<()> {
    let n = u32::try_from(len).map_err(|_| TexPackerError::InvalidDocument {
        reason: "binary atlas index/length exceeds u32::MAX".into(),
    })?;
    write_u32(out, n);
    Ok(())
}

fn write_table_len(out: &mut Vec<u8>, len: usize) -> Result<()> {
    if len > MAX_TABLE_ENTRIES {
        return Err(TexPackerError::InvalidDocument {
            reason: format!("binary atlas table length {len} exceeds limit {MAX_TABLE_ENTRIES}"),
        });
    }
    write_len(out, len)
}

fn write_str(out: &mut Vec<u8>, s: &str) -> Result<()> {
    if s.len() > MAX_STRING_BYTES {
        return Err(TexPackerError::InvalidDocument {
            reason: format!("binary atlas string length {} exceeds limit", s.len()),
        });
    }
    write_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

const fn encode_format(fmt: PixelFormat) -> u8 {
    match fmt {
        PixelFormat::R8 => 0,
        PixelFormat::Rg8 => 1,
        PixelFormat::Rgb8 => 2,
        PixelFormat::Rgba8 => 3,
        PixelFormat::Bgra8 => 4,
        PixelFormat::R16 => 5,
        PixelFormat::Rgba16 => 6,
        PixelFormat::Rgba16F => 7,
    }
}

fn decode_format(tag: u8) -> Result<PixelFormat> {
    match tag {
        0 => Ok(PixelFormat::R8),
        1 => Ok(PixelFormat::Rg8),
        2 => Ok(PixelFormat::Rgb8),
        3 => Ok(PixelFormat::Rgba8),
        4 => Ok(PixelFormat::Bgra8),
        5 => Ok(PixelFormat::R16),
        6 => Ok(PixelFormat::Rgba16),
        7 => Ok(PixelFormat::Rgba16F),
        other => Err(TexPackerError::InvalidDocument {
            reason: format!("unknown binary pixel format tag {other}"),
        }),
    }
}

const fn encode_semantic(sem: ChannelSemantic) -> (u8, u8) {
    match sem {
        ChannelSemantic::ColorSrgb => (0, 0),
        ChannelSemantic::LinearData => (1, 0),
        ChannelSemantic::TangentNormal { rotation } => (
            2,
            match rotation {
                NormalRotation::Disallow => 0,
                NormalRotation::SwizzleDirectX => 1,
                NormalRotation::SwizzleOpenGl => 2,
                NormalRotation::Preserve => 3,
            },
        ),
    }
}

fn decode_semantic(sem_tag: u8, rot_tag: u8) -> Result<ChannelSemantic> {
    match sem_tag {
        0 if rot_tag == 0 => Ok(ChannelSemantic::ColorSrgb),
        1 if rot_tag == 0 => Ok(ChannelSemantic::LinearData),
        2 => {
            let rotation = match rot_tag {
                0 => NormalRotation::Disallow,
                1 => NormalRotation::SwizzleDirectX,
                2 => NormalRotation::SwizzleOpenGl,
                3 => NormalRotation::Preserve,
                other => {
                    return Err(TexPackerError::InvalidDocument {
                        reason: format!("unknown normal rotation tag {other}"),
                    });
                }
            };
            Ok(ChannelSemantic::TangentNormal { rotation })
        }
        _ => Err(TexPackerError::InvalidDocument {
            reason: format!("unknown channel semantic ({sem_tag}, {rot_tag})"),
        }),
    }
}

const fn encode_direction(dir: AnimationDirection) -> u8 {
    match dir {
        AnimationDirection::Forward => 0,
        AnimationDirection::Reverse => 1,
        AnimationDirection::PingPong => 2,
        AnimationDirection::PingPongReverse => 3,
    }
}

fn decode_direction(tag: u8) -> Result<AnimationDirection> {
    match tag {
        0 => Ok(AnimationDirection::Forward),
        1 => Ok(AnimationDirection::Reverse),
        2 => Ok(AnimationDirection::PingPong),
        3 => Ok(AnimationDirection::PingPongReverse),
        other => Err(TexPackerError::InvalidDocument {
            reason: format!("unknown animation direction tag {other}"),
        }),
    }
}

const fn encode_container(c: TextureContainer) -> u8 {
    match c {
        TextureContainer::Png => 0,
        TextureContainer::Webp => 1,
        TextureContainer::Ktx2 => 2,
    }
}

fn decode_container(tag: u8) -> Result<TextureContainer> {
    match tag {
        0 => Ok(TextureContainer::Png),
        1 => Ok(TextureContainer::Webp),
        2 => Ok(TextureContainer::Ktx2),
        other => Err(TexPackerError::InvalidDocument {
            reason: format!("unknown texture container tag {other}"),
        }),
    }
}

const fn encode_gpu_format(fmt: GpuTextureFormat) -> u8 {
    match fmt {
        GpuTextureFormat::R8Unorm => 0,
        GpuTextureFormat::R8Srgb => 1,
        GpuTextureFormat::Rg8Unorm => 2,
        GpuTextureFormat::Rg8Srgb => 3,
        GpuTextureFormat::Rgb8Unorm => 4,
        GpuTextureFormat::Rgb8Srgb => 5,
        GpuTextureFormat::Rgba8Unorm => 6,
        GpuTextureFormat::Rgba8Srgb => 7,
        GpuTextureFormat::Bgra8Unorm => 8,
        GpuTextureFormat::Bgra8Srgb => 9,
        GpuTextureFormat::R16Unorm => 10,
        GpuTextureFormat::Rgba16Unorm => 11,
        GpuTextureFormat::Rgba16Srgb => 12,
        GpuTextureFormat::Rgba16Float => 13,
        GpuTextureFormat::Bc4Unorm => 14,
        GpuTextureFormat::Bc5Unorm => 15,
        GpuTextureFormat::Bc6hUfloat => 16,
        GpuTextureFormat::Bc7Unorm => 17,
        GpuTextureFormat::Bc7Srgb => 18,
        GpuTextureFormat::Uastc => 19,
        GpuTextureFormat::Astc4x4Unorm => 20,
        GpuTextureFormat::Astc4x4Srgb => 21,
    }
}

fn decode_gpu_format(tag: u8) -> Result<GpuTextureFormat> {
    match tag {
        0 => Ok(GpuTextureFormat::R8Unorm),
        1 => Ok(GpuTextureFormat::R8Srgb),
        2 => Ok(GpuTextureFormat::Rg8Unorm),
        3 => Ok(GpuTextureFormat::Rg8Srgb),
        4 => Ok(GpuTextureFormat::Rgb8Unorm),
        5 => Ok(GpuTextureFormat::Rgb8Srgb),
        6 => Ok(GpuTextureFormat::Rgba8Unorm),
        7 => Ok(GpuTextureFormat::Rgba8Srgb),
        8 => Ok(GpuTextureFormat::Bgra8Unorm),
        9 => Ok(GpuTextureFormat::Bgra8Srgb),
        10 => Ok(GpuTextureFormat::R16Unorm),
        11 => Ok(GpuTextureFormat::Rgba16Unorm),
        12 => Ok(GpuTextureFormat::Rgba16Srgb),
        13 => Ok(GpuTextureFormat::Rgba16Float),
        14 => Ok(GpuTextureFormat::Bc4Unorm),
        15 => Ok(GpuTextureFormat::Bc5Unorm),
        16 => Ok(GpuTextureFormat::Bc6hUfloat),
        17 => Ok(GpuTextureFormat::Bc7Unorm),
        18 => Ok(GpuTextureFormat::Bc7Srgb),
        19 => Ok(GpuTextureFormat::Uastc),
        20 => Ok(GpuTextureFormat::Astc4x4Unorm),
        21 => Ok(GpuTextureFormat::Astc4x4Srgb),
        other => Err(TexPackerError::InvalidDocument {
            reason: format!("unknown gpu texture format tag {other}"),
        }),
    }
}
