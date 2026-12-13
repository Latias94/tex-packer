use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tex_packer_core::Atlas;

use crate::discover::{DecodedAssetSet, DecodedSprite};
use crate::error::{PipelineError, Result};
use crate::manifest::{BuildMode, ProjectManifest};

const CACHE_VERSION: u32 = 2;
const CACHE_STATE_FILE: &str = "state-v2.json";

/// Persistent BLAKE3 build cache stored in `build.cache_dir`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildCacheState {
    pub version: u32,
    pub build_mode: BuildMode,
    pub layout_options_hash: String,
    pub input_fingerprint: String,
    /// Canonical normalized output directory key that owns `published_files` (prevents cross-dir deletion!).
    pub output_dir_key: String,
    pub atlas_name: String,
    pub atlas_json: String,
    /// Per-sprite BLAKE3 content hashes from the previous build (enables accurate incremental alias preservation).
    pub sprite_hashes: BTreeMap<String, String>,
    /// Relative filename -> BLAKE3 hex of bytes written during the last publish (verified before stale cleanup).
    pub published_files: BTreeMap<String, String>,
}

/// Content-addressed build cache managing layout reuse, incremental UV seeding, and encoded page artifacts.
pub struct BuildCache {
    dir: PathBuf,
}

impl BuildCache {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Loads previous cache state if present and valid; ignores corrupt/incompatible cache files cleanly.
    pub fn load_state(&self) -> Option<BuildCacheState> {
        let path = self.dir.join(CACHE_STATE_FILE);
        let text = std::fs::read_to_string(path).ok()?;
        let state: BuildCacheState = serde_json::from_str(&text).ok()?;
        if state.version != CACHE_VERSION {
            return None;
        }
        Some(state)
    }

    /// Reads a cached encoded texture blob if its BLAKE3 page render key exists on disk.
    pub fn load_page_blob(
        &self,
        render_hash_hex: &str,
        suffix: &str,
        ext: &str,
    ) -> Option<Vec<u8>> {
        let path = self.blob_path(render_hash_hex, suffix, ext);
        std::fs::read(path).ok()
    }

    /// Writes a cached encoded texture blob atomically.
    pub fn store_page_blob(
        &self,
        render_hash_hex: &str,
        suffix: &str,
        ext: &str,
        bytes: &[u8],
    ) -> Result<()> {
        let blobs_dir = self.dir.join("blobs");
        std::fs::create_dir_all(&blobs_dir).map_err(|source| PipelineError::Io {
            path: blobs_dir.clone(),
            source,
        })?;
        let target = self.blob_path(render_hash_hex, suffix, ext);
        write_atomic(&target, bytes)
    }

    /// Saves the updated build cache state atomically.
    pub fn save_state(&self, state: &BuildCacheState) -> Result<()> {
        std::fs::create_dir_all(&self.dir).map_err(|source| PipelineError::Io {
            path: self.dir.clone(),
            source,
        })?;
        let target = self.dir.join(CACHE_STATE_FILE);
        let bytes = serde_json::to_vec_pretty(state)?;
        write_atomic(&target, &bytes)
    }

    fn blob_path(&self, render_hash_hex: &str, suffix: &str, ext: &str) -> PathBuf {
        self.dir
            .join("blobs")
            .join(format!("{render_hash_hex}{suffix}.{ext}.blob"))
    }
}

/// Computes a complete deterministic BLAKE3 hex key for rendering and encoding one `(page_index, channel_index)`.
///
/// Includes full `ChannelSpec` (semantic, format, default_fill), trim/empty policy, sampling/encoding
/// options, encoder version, AND per-region canonical sprite key-matched content hash + source geometry.
pub fn compute_page_render_hash(
    atlas: &Atlas,
    assets: &DecodedAssetSet,
    manifest: &ProjectManifest,
    page_index: u32,
    channel_index: usize,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tex-packer-page-render-v2\0");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(&[0u8]);

    let page = &atlas.pages()[page_index as usize];
    let ch = &atlas.channels()[channel_index];
    hasher.update(&page.size.width().to_le_bytes());
    hasher.update(&page.size.height().to_le_bytes());
    if let Ok(json) = serde_json::to_vec(&(
        ch,
        atlas.meta(),
        manifest.atlas.trim,
        manifest.atlas.trim_threshold,
        manifest.atlas.empty_sprite,
        &manifest.sampling,
        &manifest.output.texture,
        &manifest.output.png_compression,
    )) {
        hasher.update(&json);
    }

    // Lookup decoded assets strictly by sprite key (never by positional index, since `EmptySpritePolicy::Skip`
    // can omit sprites between `assets.sprites` and `atlas.sprite_infos()`!).
    let asset_by_key: HashMap<&str, &DecodedSprite> =
        assets.sprites.iter().map(|s| (s.key.as_str(), s)).collect();

    let mut region_canonical: HashMap<u32, (&tex_packer_core::SpriteInfo, [u8; 32])> =
        HashMap::new();
    for info in atlas.sprite_infos() {
        region_canonical
            .entry(info.region_index)
            .or_insert_with(|| {
                let h = asset_by_key
                    .get(info.key())
                    .map(|s| s.content_hash)
                    .unwrap_or([0u8; 32]);
                (info, h)
            });
    }

    for r_idx in page.region_range() {
        let reg = atlas.regions()[r_idx];
        hasher.update(&reg.content.x.to_le_bytes());
        hasher.update(&reg.content.y.to_le_bytes());
        hasher.update(&reg.content.w.to_le_bytes());
        hasher.update(&reg.content.h.to_le_bytes());
        hasher.update(&reg.allocation.x.to_le_bytes());
        hasher.update(&reg.allocation.y.to_le_bytes());
        hasher.update(&reg.allocation.w.to_le_bytes());
        hasher.update(&reg.allocation.h.to_le_bytes());
        hasher.update(&[reg.orientation as u8]);
        if let Some((info, chash)) = region_canonical.get(&(r_idx as u32)) {
            hasher.update(&info.source.original.width().to_le_bytes());
            hasher.update(&info.source.original.height().to_le_bytes());
            hasher.update(&info.source.crop.x.to_le_bytes());
            hasher.update(&info.source.crop.y.to_le_bytes());
            hasher.update(&info.source.crop.w.to_le_bytes());
            hasher.update(&info.source.crop.h.to_le_bytes());
            hasher.update(chash);
        }
    }

    hasher.finalize().to_hex().to_string()
}

pub fn hex_encode(bytes: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*bytes).to_hex().to_string()
}

pub fn bytes_blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Publishes a batch of `(target_path, bytes)` files transactionally:
/// 1. Stages EVERY file to a sibling temporary path first (if any write fails, zero targets are modified).
/// 2. Moves existing live targets aside to sibling `.bak` paths before renaming staged files into place.
/// 3. If ANY rename fails mid-commit, rolls back all replaced targets from their backups and removes all staged temps.
/// 4. Deletes backup files only after every file in the batch is live.
pub fn publish_files_transactionally(files: &[(PathBuf, Vec<u8>)]) -> Result<()> {
    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(files.len());

    // Phase 1: Stage all payloads to temporary sibling files.
    for (target, bytes) in files {
        let tmp = sibling_temp_path(target, "tmp", pid);
        if let Err(source) = std::fs::write(&tmp, bytes) {
            let _ = std::fs::remove_file(&tmp);
            for (prev_tmp, _) in &staged {
                let _ = std::fs::remove_file(prev_tmp);
            }
            return Err(PipelineError::Io { path: tmp, source });
        }
        staged.push((tmp, target.clone()));
    }

    // Phase 2: Transactional swap with rollback backups.
    let mut backups: Vec<(PathBuf /* backup */, PathBuf /* target */)> = Vec::new();
    let mut newly_created: Vec<PathBuf> = Vec::new();

    for idx in 0..staged.len() {
        let (ref tmp, ref target) = staged[idx];
        let had_existing = target.exists();
        if had_existing {
            let bak = sibling_temp_path(target, "bak", pid);
            if let Err(source) = std::fs::rename(target, &bak) {
                rollback_publish(&staged[idx..], &backups, &newly_created);
                return Err(PipelineError::Io {
                    path: target.clone(),
                    source,
                });
            }
            backups.push((bak, target.clone()));
        }

        if let Err(source) = std::fs::rename(tmp, target) {
            rollback_publish(&staged[idx..], &backups, &newly_created);
            return Err(PipelineError::Io {
                path: target.clone(),
                source,
            });
        }

        if !had_existing {
            newly_created.push(target.clone());
        }
    }

    // Phase 3: Commit complete -> clean up backups.
    for (bak, _) in backups {
        let _ = std::fs::remove_file(bak);
    }
    Ok(())
}

fn rollback_publish(
    remaining_staged: &[(PathBuf, PathBuf)],
    backups: &[(PathBuf, PathBuf)],
    newly_created: &[PathBuf],
) {
    for (tmp, _) in remaining_staged {
        let _ = std::fs::remove_file(tmp);
    }
    for created in newly_created {
        let _ = std::fs::remove_file(created);
    }
    for (bak, target) in backups.iter().rev() {
        let _ = std::fs::remove_file(target);
        let _ = std::fs::rename(bak, target);
    }
}

/// Writes a single file atomically via transactional backup+rename (zero data-loss window on Windows).
pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    publish_files_transactionally(&[(target.to_path_buf(), bytes.to_vec())])
}

fn sibling_temp_path(target: &Path, tag: &str, pid: u32) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    parent.join(format!(".tex-packer-{tag}-{pid}-{seq}-{file_name}"))
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
