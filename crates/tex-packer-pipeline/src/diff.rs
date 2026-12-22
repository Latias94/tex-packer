use std::collections::BTreeMap;
use std::fmt;

use serde::Serialize;
use tex_packer_core::{Atlas, Orientation, Rect};

/// Detailed comparison between two `Atlas` snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AtlasDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub moved: Vec<MovedSprite>,
    pub resized: Vec<ResizedSprite>,
    pub sprite_metadata_changed: Vec<String>,
    pub unchanged: usize,
    pub pages_changed: bool,
    pub channels_changed: bool,
    pub meta_changed: bool,
    pub animations_changed: bool,
    pub textures_changed: bool,
    pub old_pages: usize,
    pub new_pages: usize,
    pub old_area_px: u128,
    pub new_area_px: u128,
    pub old_gpu_bytes: u128,
    pub new_gpu_bytes: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MovedSprite {
    pub key: String,
    pub old_page: u32,
    pub new_page: u32,
    pub old_content: [u32; 4],
    pub new_content: [u32; 4],
    pub old_rotated: bool,
    pub new_rotated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResizedSprite {
    pub key: String,
    pub old_crop: [u32; 4],
    pub new_crop: [u32; 4],
}

impl AtlasDiff {
    /// Computes a deterministic diff from `old` to `new`.
    pub fn compute(old: &Atlas, new: &Atlas) -> Self {
        let mut old_occ: BTreeMap<&str, usize> = BTreeMap::new();
        let mut old_map = BTreeMap::new();
        for s in old.sprites() {
            let occ = {
                let c = old_occ.entry(s.key()).or_insert(0);
                let idx = *c;
                *c += 1;
                idx
            };
            old_map.insert(
                (s.key(), occ),
                (
                    s.sprite.source,
                    s.sprite.pivot,
                    *s.region,
                    s.nine_slice(),
                    s.polygon(),
                ),
            );
        }

        let mut new_occ: BTreeMap<&str, usize> = BTreeMap::new();
        let mut new_map = BTreeMap::new();
        for s in new.sprites() {
            let occ = {
                let c = new_occ.entry(s.key()).or_insert(0);
                let idx = *c;
                *c += 1;
                idx
            };
            new_map.insert(
                (s.key(), occ),
                (
                    s.sprite.source,
                    s.sprite.pivot,
                    *s.region,
                    s.nine_slice(),
                    s.polygon(),
                ),
            );
        }

        let mut added = Vec::new();
        let mut removed = Vec::new();
        let mut moved = Vec::new();
        let mut resized = Vec::new();
        let mut sprite_metadata_changed = Vec::new();
        let mut unchanged = 0usize;

        for &(key, occ) in old_map.keys() {
            if !new_map.contains_key(&(key, occ)) {
                removed.push(key.to_string());
            }
        }

        for (&(key, occ), &(new_src, new_pivot, new_reg, new_insets, new_polygon)) in &new_map {
            match old_map.get(&(key, occ)) {
                None => added.push(key.to_string()),
                Some(&(old_src, old_pivot, old_reg, old_insets, old_polygon)) => {
                    let is_resized = old_src != new_src;
                    let is_moved = old_reg.page_index != new_reg.page_index
                        || old_reg.content != new_reg.content
                        || old_reg.orientation != new_reg.orientation
                        || old_pivot != new_pivot;
                    if is_resized {
                        resized.push(ResizedSprite {
                            key: key.to_string(),
                            old_crop: rect_arr(old_src.crop),
                            new_crop: rect_arr(new_src.crop),
                        });
                    }
                    if is_moved {
                        moved.push(MovedSprite {
                            key: key.to_string(),
                            old_page: old_reg.page_index,
                            new_page: new_reg.page_index,
                            old_content: rect_arr(old_reg.content),
                            new_content: rect_arr(new_reg.content),
                            old_rotated: old_reg.orientation == Orientation::Rotated90Cw,
                            new_rotated: new_reg.orientation == Orientation::Rotated90Cw,
                        });
                    }
                    if new_insets != old_insets || new_polygon != old_polygon {
                        sprite_metadata_changed.push(key.to_string());
                    } else if !is_resized && !is_moved {
                        unchanged += 1;
                    }
                }
            }
        }

        let old_page_sizes: Vec<(u32, u32)> =
            old.pages().iter().map(|p| p.size.as_tuple()).collect();
        let new_page_sizes: Vec<(u32, u32)> =
            new.pages().iter().map(|p| p.size.as_tuple()).collect();
        let pages_changed = old_page_sizes != new_page_sizes;
        let channels_changed = old.channels() != new.channels();
        let meta_changed = old.meta().spacing != new.meta().spacing
            || old.meta().mip_levels != new.meta().mip_levels
            || old.meta().alpha_bleed != new.meta().alpha_bleed
            || old.meta().bleed_threshold != new.meta().bleed_threshold
            || old.meta().mask_secondary_channels != new.meta().mask_secondary_channels
            || old.meta().premultiplied_alpha != new.meta().premultiplied_alpha;
        let animations_changed = old.animations() != new.animations()
            || old
                .animations()
                .iter()
                .zip(new.animations().iter())
                .any(|(a, b)| {
                    a.frames.iter().zip(b.frames.iter()).any(|(fa, fb)| {
                        old.sprite_infos()
                            .get(fa.sprite_index as usize)
                            .map(|s| s.key())
                            != new
                                .sprite_infos()
                                .get(fb.sprite_index as usize)
                                .map(|s| s.key())
                    })
                });
        let textures_changed = old.textures() != new.textures();

        Self {
            added,
            removed,
            moved,
            resized,
            sprite_metadata_changed,
            unchanged,
            pages_changed,
            channels_changed,
            meta_changed,
            animations_changed,
            textures_changed,
            old_pages: old.pages().len(),
            new_pages: new.pages().len(),
            old_area_px: old.stats().page_area,
            new_area_px: new.stats().page_area,
            old_gpu_bytes: estimate_gpu_bytes(old),
            new_gpu_bytes: estimate_gpu_bytes(new),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.moved.is_empty()
            && self.resized.is_empty()
            && self.sprite_metadata_changed.is_empty()
            && !self.pages_changed
            && !self.channels_changed
            && !self.meta_changed
            && !self.animations_changed
            && !self.textures_changed
            && self.old_pages == self.new_pages
            && self.old_area_px == self.new_area_px
    }
}

impl fmt::Display for AtlasDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Pages: {} -> {} | Area: {} -> {} px | Est. GPU: {} -> {} bytes",
            self.old_pages,
            self.new_pages,
            self.old_area_px,
            self.new_area_px,
            self.old_gpu_bytes,
            self.new_gpu_bytes
        )?;
        writeln!(
            f,
            "Sprites: +{} added, -{} removed, ~{} moved, #{} resized, ={} unchanged",
            self.added.len(),
            self.removed.len(),
            self.moved.len(),
            self.resized.len(),
            self.unchanged
        )?;
        if self.pages_changed {
            writeln!(f, "  ! Page dimensions changed")?;
        }
        if self.channels_changed {
            writeln!(f, "  ! Channel definitions changed")?;
        }
        if self.meta_changed {
            writeln!(f, "  ! Atlas sampling/spacing metadata changed")?;
        }
        if self.animations_changed {
            writeln!(f, "  ! Animation clips changed")?;
        }
        if self.textures_changed {
            writeln!(f, "  ! Published texture bindings/formats changed")?;
        }
        for k in &self.sprite_metadata_changed {
            writeln!(f, "  * {k} (nine-slice or polygon changed)")?;
        }
        for k in &self.added {
            writeln!(f, "  + {k}")?;
        }
        for k in &self.removed {
            writeln!(f, "  - {k}")?;
        }
        for m in &self.moved {
            writeln!(
                f,
                "  ~ {} (p{}:{:?} -> p{}:{:?})",
                m.key, m.old_page, m.old_content, m.new_page, m.new_content
            )?;
        }
        for r in &self.resized {
            writeln!(f, "  # {} ({:?} -> {:?})", r.key, r.old_crop, r.new_crop)?;
        }
        Ok(())
    }
}

fn rect_arr(r: Rect) -> [u32; 4] {
    [r.x, r.y, r.w, r.h]
}

pub fn estimate_gpu_bytes(atlas: &Atlas) -> u128 {
    atlas.stats().estimated_gpu_bytes
}
