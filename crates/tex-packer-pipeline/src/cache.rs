//! BLAKE3 cache keys, scoped layout snapshots, and staged file replacement.
//!
//! [`BuildCache`] scopes layout state to a normalized output directory and atlas
//! name. Encoded blobs can be shared across scopes. Their names identify the
//! render settings and inputs, while a separate digest checks the bytes on read.
//! Keep blob name components free of path separators. The low-level file helpers
//! expect callers to check input collisions and create parent directories.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tex_packer_core::Atlas;

use crate::discover::{DecodedAssetSet, DecodedSprite};
use crate::error::{PipelineError, Result};
use crate::manifest::{BuildMode, ProjectManifest};
use crate::paths::{PathKey, canonicalize_clean};

const CACHE_VERSION: u32 = 2;
const LOCK_FILENAME: &str = ".tex-packer.lock";
const TX_JOURNAL_FILENAME: &str = ".tex-packer-tx.json";
const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Computes a deterministic 16-hex scope tag isolating cache state per `(output_dir_key, atlas_name)`
/// so independent projects sharing a single `cache_dir` never evict each other's state.
pub(crate) fn state_scope_filename(output_dir_key: &str, atlas_name: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tex-packer-state-scope-v2\0");
    hasher.update(output_dir_key.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(atlas_name.as_bytes());
    let hex = hasher.finalize().to_hex();
    format!("state-v2-{}.json", &hex[..16])
}

/// Persistent BLAKE3 build cache stored in `build.cache_dir`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildCacheState {
    /// Cache schema revision. Readers ignore snapshots from incompatible versions.
    pub version: u32,
    /// Mode that produced this layout. Reproducible builds exclude incremental layouts.
    pub build_mode: BuildMode,
    /// Hex digest of the atlas, channels, sprite rules, and sampling settings.
    pub layout_options_hash: String,
    /// Hex digest of the decoded asset set, including grouping and animation metadata.
    pub input_fingerprint: String,
    /// Canonical normalized output directory key that owns `published_files` (prevents cross-dir deletion!).
    pub output_dir_key: String,
    /// Atlas base name that shares ownership of this snapshot with `output_dir_key`.
    pub atlas_name: String,
    /// Serialized native atlas used for layout reuse, incremental placement, and diffs.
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
    /// Select a cache root without creating it or loading any state.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Return the configured cache root for state files and the `blobs` directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the scoped state path for a specific `(output_dir_key, atlas_name)` build target.
    pub fn state_path_for(&self, output_dir_key: &str, atlas_name: &str) -> PathBuf {
        self.dir
            .join(state_scope_filename(output_dir_key, atlas_name))
    }

    /// Loads previous cache state for a specific `(output_dir_key, atlas_name)` if present and valid.
    /// Ignores corrupt or incompatible cache files cleanly.
    pub fn load_state_scoped(
        &self,
        output_dir_key: &str,
        atlas_name: &str,
    ) -> Option<BuildCacheState> {
        let path = self.state_path_for(output_dir_key, atlas_name);
        let state = Self::read_state_file(&path)?;
        if state.output_dir_key == output_dir_key && state.atlas_name == atlas_name {
            Some(state)
        } else {
            None
        }
    }

    fn read_state_file(path: &Path) -> Option<BuildCacheState> {
        let text = std::fs::read_to_string(path).ok()?;
        let state: BuildCacheState = serde_json::from_str(&text).ok()?;
        if state.version != CACHE_VERSION {
            return None;
        }
        Some(state)
    }

    /// Return the encoded payload without its digest. Missing, unreadable, empty,
    /// truncated, or corrupt blobs count as cache misses.
    pub fn load_page_blob(
        &self,
        render_hash_hex: &str,
        suffix: &str,
        ext: &str,
    ) -> Option<Vec<u8>> {
        let path = self.blob_path(render_hash_hex, suffix, ext);
        // The path identifies a render recipe. Check encoded bytes independently.
        let mut data = std::fs::read(path).ok()?;
        let n = data.len().checked_sub(32)?;
        if n == 0 || blake3::hash(&data[..n]).as_bytes() != &data[n..] {
            return None;
        }
        data.truncate(n);
        Some(data)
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
        let mut data = Vec::with_capacity(bytes.len() + 32);
        data.extend_from_slice(bytes);
        data.extend_from_slice(blake3::hash(bytes).as_bytes());
        write_immutable_atomic(&target, &data)
    }

    /// Saves the updated build cache state atomically under its `(output_dir_key, atlas_name)` scope.
    pub fn save_state(&self, state: &BuildCacheState) -> Result<()> {
        std::fs::create_dir_all(&self.dir).map_err(|source| PipelineError::Io {
            path: self.dir.clone(),
            source,
        })?;
        let target = self.state_path_for(&state.output_dir_key, &state.atlas_name);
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
///
/// # Panics
///
/// Panics if either index is outside the corresponding atlas table.
pub fn compute_page_render_hash(
    atlas: &Atlas,
    assets: &DecodedAssetSet,
    manifest: &ProjectManifest,
    page_index: u32,
    channel_index: usize,
) -> String {
    PageHashIndex::new(atlas, assets).compute(manifest, page_index, channel_index)
}

/// Pre-index the logical input and its representative physical region once per build.
pub(crate) struct PageHashIndex<'a> {
    atlas: &'a Atlas,
    region_canonical: HashMap<u32, (&'a tex_packer_core::SpriteInfo, Option<&'a DecodedSprite>)>,
}

impl<'a> PageHashIndex<'a> {
    pub(crate) fn new(atlas: &'a Atlas, assets: &'a DecodedAssetSet) -> Self {
        // Lookup decoded assets strictly by sprite key (never by positional index, since `EmptySpritePolicy::Skip`
        // can omit sprites between `assets.sprites` and `atlas.sprite_infos()`!).
        let asset_by_key: HashMap<&str, &DecodedSprite> =
            assets.sprites.iter().map(|s| (s.key.as_str(), s)).collect();

        let mut region_canonical: HashMap<
            u32,
            (&tex_packer_core::SpriteInfo, Option<&'a DecodedSprite>),
        > = HashMap::new();
        for info in atlas.sprite_infos() {
            region_canonical
                .entry(info.region_index)
                .or_insert_with(|| {
                    let sprite = asset_by_key.get(info.key()).copied();
                    (info, sprite)
                });
        }

        Self {
            atlas,
            region_canonical,
        }
    }

    pub(crate) fn compute(
        &self,
        manifest: &ProjectManifest,
        page_index: u32,
        channel_index: usize,
    ) -> String {
        self.compute_with_compression(
            manifest,
            page_index,
            channel_index,
            manifest.output.compression,
        )
    }

    pub(crate) fn compute_with_compression(
        &self,
        manifest: &ProjectManifest,
        page_index: u32,
        channel_index: usize,
        effective_compression: crate::manifest::GpuCompression,
    ) -> String {
        let atlas = self.atlas;
        let region_canonical = &self.region_canonical;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"tex-packer-page-render-v5\0");
        hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
        hasher.update(&[0u8]);

        let page = &atlas.pages()[page_index as usize];
        let ch = &atlas.channels()[channel_index];
        hasher.update(&(channel_index as u32).to_le_bytes());
        hasher.update(&[u8::from(channel_index == 0)]);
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
            manifest.output.texture_array,
            effective_compression,
            manifest.output.compression_effort,
            &manifest.output.png_compression,
        )) {
            hasher.update(&json);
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
            if let Some((info, sprite_opt)) = region_canonical.get(&(r_idx as u32)) {
                hasher.update(&info.source.original.width().to_le_bytes());
                hasher.update(&info.source.original.height().to_le_bytes());
                hasher.update(&info.source.crop.x.to_le_bytes());
                hasher.update(&info.source.crop.y.to_le_bytes());
                hasher.update(&info.source.crop.w.to_le_bytes());
                hasher.update(&info.source.crop.h.to_le_bytes());
                if let Some(sprite) = sprite_opt {
                    hasher.update(&sprite.content_hash);
                    match sprite.channel_hashes.get(channel_index).and_then(|x| *x) {
                        Some(ch_h) => {
                            hasher.update(&[1u8]);
                            hasher.update(&ch_h);
                        }
                        None => {
                            hasher.update(&[0u8]);
                        }
                    }
                    // Secondary channel rendering depends on primary channel alpha silhouette mask!
                    if channel_index > 0 {
                        match sprite.channel_hashes.first().and_then(|x| *x) {
                            Some(p_h) => {
                                hasher.update(&[1u8]);
                                hasher.update(&p_h);
                            }
                            None => {
                                hasher.update(&[0u8]);
                            }
                        }
                    }
                } else {
                    hasher.update(&[0u8; 32]);
                }
            }
        }

        hasher.finalize().to_hex().to_string()
    }
}

/// Format a 32-byte digest as 64 lowercase hexadecimal digits without hashing it again.
pub fn hex_encode(bytes: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*bytes).to_hex().to_string()
}

/// Hash the supplied bytes with BLAKE3 and return the lowercase hexadecimal digest.
pub fn bytes_blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(crate) fn check_target_type(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(()),
        Ok(_) => Err(PipelineError::InvalidManifest {
            reason: format!(
                "output '{}' exists and is not a regular file",
                path.display()
            ),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(PipelineError::Io {
            path: path.into(),
            source,
        }),
    }
}

/// Cross-process exclusive advisory lock over one or more build directories (e.g. `output.dir`
/// and `build.cache_dir`). Directories are deduplicated and locked in deterministic canonical
/// [`PathKey`] order so concurrent builds targeting the same pair can never AB-BA deadlock.
pub(crate) struct BuildLock {
    locks: Vec<File>,
}

impl BuildLock {
    /// Acquires exclusive OS file locks for `dirs` (creating directories as needed) with bounded
    /// backoff, deadline, and cooperative cancellation.
    pub(crate) fn acquire(
        dirs: &[&Path],
        timeout: Option<Duration>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self> {
        let mut unique: BTreeMap<PathKey, PathBuf> = BTreeMap::new();
        for &dir in dirs {
            let clean = canonicalize_clean(dir);
            unique.insert(PathKey::new(&clean), clean);
        }

        let deadline = Instant::now() + timeout.unwrap_or(DEFAULT_LOCK_TIMEOUT);
        let mut locks = Vec::with_capacity(unique.len());
        for (_, dir) in unique {
            std::fs::create_dir_all(&dir).map_err(|source| PipelineError::Io {
                path: dir.clone(),
                source,
            })?;
            let lock_path = dir.join(LOCK_FILENAME);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
                .map_err(|source| PipelineError::Io {
                    path: lock_path.clone(),
                    source,
                })?;

            let mut backoff = Duration::from_millis(5);
            loop {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(PipelineError::Cancelled);
                }
                match file.try_lock() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) => {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(PipelineError::Io {
                                path: lock_path,
                                source: std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "timed out waiting for exclusive build directory lock",
                                ),
                            });
                        }
                        let sleep_for = backoff.min(deadline.saturating_duration_since(now));
                        std::thread::sleep(sleep_for);
                        backoff = (backoff * 2).min(Duration::from_millis(50));
                    }
                    Err(std::fs::TryLockError::Error(source)) => {
                        return Err(PipelineError::Io {
                            path: lock_path,
                            source,
                        });
                    }
                }
            }
            locks.push(file);
        }

        Ok(Self { locks })
    }
}

impl Drop for BuildLock {
    fn drop(&mut self) {
        for f in self.locks.drain(..).rev() {
            let _ = f.unlock();
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TxJournal {
    backups: Vec<(PathBuf, PathBuf)>,
    newly_created: Vec<PathBuf>,
}

/// Recovers any incomplete multi-file publish journal in `dir` left behind by a killed process
/// and sweeps orphaned `.tex-packer-tmp-*` / stale `.tex-packer-bak-*` staging artifacts.
///
/// Must only be called while holding an exclusive [`BuildLock`] on `dir`.
pub(crate) fn recover_and_sweep_staging(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let journal_path = dir.join(TX_JOURNAL_FILENAME);
    if journal_path.is_file() {
        if let Ok(text) = std::fs::read_to_string(&journal_path)
            && let Ok(journal) = serde_json::from_str::<TxJournal>(&text)
        {
            // Presence of the WAL journal means the batch never reached its commit point
            // (Phase 3 deletes the journal before deleting backups). Roll back every staged
            // replacement unconditionally so the output directory stays consistent.
            for (bak, target) in journal.backups.iter().rev() {
                if bak.is_file() {
                    if target.exists() {
                        std::fs::remove_file(target).map_err(|source| PipelineError::Io {
                            path: target.clone(),
                            source,
                        })?;
                    }
                    std::fs::rename(bak, target).map_err(|source| PipelineError::Io {
                        path: target.clone(),
                        source,
                    })?;
                }
            }
            for created in &journal.newly_created {
                if created.is_file() {
                    let _ = std::fs::remove_file(created);
                }
            }
        }
        let _ = std::fs::remove_file(&journal_path);
    }

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            if name.starts_with(".tex-packer-tmp-") {
                let _ = std::fs::remove_file(&path);
            } else if let Some(rest) = name.strip_prefix(".tex-packer-bak-") {
                // Format: `.tex-packer-bak-<pid>-<seq>-<original_filename>`.
                // Only remove post-commit orphan `.bak` when its original target is safely live.
                let mut parts = rest.splitn(3, '-');
                let _pid = parts.next();
                let _seq = parts.next();
                if let Some(orig_name) = parts.next()
                    && !orig_name.is_empty()
                    && dir.join(orig_name).is_file()
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    Ok(())
}

/// Stage all payloads in sibling files before replacing any targets.
///
/// Supply distinct paths with existing parent directories. Existing targets
/// must be regular files. Writes a crash-recovery journal before swapping so an
/// interrupted batch can be recovered cleanly on the next build, and propagates
/// rollback failures explicitly rather than swallowing them.
pub fn publish_files_transactionally(files: &[(PathBuf, Vec<u8>)]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    for (target, _) in files {
        check_target_type(target)?;
    }
    if files.len() == 1 {
        return write_atomic(&files[0].0, &files[0].1);
    }

    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(files.len());

    // Phase 1: Stage & flush all payloads to temporary sibling files (close handles before rename).
    for (target, bytes) in files {
        let tmp = sibling_temp_path(target, "tmp", pid);
        if let Err(source) = write_and_sync_temp(&tmp, bytes) {
            let _ = std::fs::remove_file(&tmp);
            for (prev_tmp, _) in &staged {
                let _ = std::fs::remove_file(prev_tmp);
            }
            return Err(PipelineError::Io { path: tmp, source });
        }
        staged.push((tmp, target.clone()));
    }

    let journal_dir = files[0].0.parent().unwrap_or_else(|| Path::new("."));
    let journal_path = journal_dir.join(TX_JOURNAL_FILENAME);

    // Phase 2: Write-ahead journaled swap so any crash before Phase 3 rolls back cleanly.
    let mut backups: Vec<(PathBuf /* backup */, PathBuf /* target */)> = Vec::new();
    let mut newly_created: Vec<PathBuf> = Vec::new();

    for idx in 0..staged.len() {
        let (ref tmp, ref target) = staged[idx];
        let had_existing = target.exists();
        if had_existing {
            let bak = sibling_temp_path(target, "bak", pid);
            backups.push((bak.clone(), target.clone()));
            if let Err(err) = persist_tx_journal(&journal_path, &backups, &newly_created) {
                backups.pop();
                let _ = rollback_publish(&staged[idx..], &backups, &newly_created);
                let _ = std::fs::remove_file(&journal_path);
                return Err(err);
            }
            if let Err(source) = std::fs::rename(target, &bak) {
                backups.pop();
                let rb = rollback_publish(&staged[idx..], &backups, &newly_created);
                let _ = std::fs::remove_file(&journal_path);
                return Err(merge_rollback_error(target.clone(), source, rb));
            }
        } else {
            newly_created.push(target.clone());
            if let Err(err) = persist_tx_journal(&journal_path, &backups, &newly_created) {
                newly_created.pop();
                let _ = rollback_publish(&staged[idx..], &backups, &newly_created);
                let _ = std::fs::remove_file(&journal_path);
                return Err(err);
            }
        }

        if let Err(source) = std::fs::rename(tmp, target) {
            if !had_existing {
                newly_created.pop();
            }
            let rb = rollback_publish(&staged[idx..], &backups, &newly_created);
            let _ = std::fs::remove_file(&journal_path);
            return Err(merge_rollback_error(target.clone(), source, rb));
        }
    }

    // Phase 3: Commit complete -> remove journal and backups.
    let _ = std::fs::remove_file(&journal_path);
    for (bak, _) in backups {
        let _ = std::fs::remove_file(bak);
    }
    Ok(())
}

fn persist_tx_journal(
    journal_path: &Path,
    backups: &[(PathBuf, PathBuf)],
    newly_created: &[PathBuf],
) -> Result<()> {
    let journal = TxJournal {
        backups: backups.to_vec(),
        newly_created: newly_created.to_vec(),
    };
    let bytes = serde_json::to_vec(&journal)?;
    write_atomic(journal_path, &bytes)
}

fn rollback_publish(
    remaining_staged: &[(PathBuf, PathBuf)],
    backups: &[(PathBuf, PathBuf)],
    newly_created: &[PathBuf],
) -> std::result::Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for (tmp, _) in remaining_staged {
        if tmp.exists()
            && let Err(e) = std::fs::remove_file(tmp)
        {
            errors.push(format!("remove staged '{}': {e}", tmp.display()));
        }
    }
    for created in newly_created {
        if created.exists()
            && let Err(e) = std::fs::remove_file(created)
        {
            errors.push(format!("remove created '{}': {e}", created.display()));
        }
    }
    for (bak, target) in backups.iter().rev() {
        if target.exists()
            && let Err(e) = std::fs::remove_file(target)
        {
            errors.push(format!(
                "remove partial target '{}' during rollback: {e}",
                target.display()
            ));
        }
        if bak.exists()
            && let Err(e) = std::fs::rename(bak, target)
        {
            errors.push(format!(
                "restore backup '{}' -> '{}': {e}",
                bak.display(),
                target.display()
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn merge_rollback_error(
    target: PathBuf,
    source: std::io::Error,
    rollback: std::result::Result<(), Vec<String>>,
) -> PipelineError {
    match rollback {
        Ok(()) => PipelineError::Io {
            path: target,
            source,
        },
        Err(rb_errs) => PipelineError::Io {
            path: target,
            source: std::io::Error::new(
                source.kind(),
                format!("{source}; rollback also failed: {}", rb_errs.join("; ")),
            ),
        },
    }
}

fn write_and_sync_temp(tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(tmp)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    Ok(())
}

/// Atomically replaces one regular file without truncating an existing target on failure.
///
/// On Unix, renames the synced sibling temp file directly over `target` with zero missing-target
/// window. On Windows, attempts direct rename first and falls back to backup-and-swap when
/// replacing an existing file, propagating any rollback error explicitly.
pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    check_target_type(target)?;
    let pid = std::process::id();
    let tmp = sibling_temp_path(target, "tmp", pid);
    if let Err(source) = write_and_sync_temp(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PipelineError::Io { path: tmp, source });
    }

    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            #[cfg(windows)]
            {
                if target.exists() {
                    let bak = sibling_temp_path(target, "bak", pid);
                    if let Err(source) = std::fs::rename(target, &bak) {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(PipelineError::Io {
                            path: target.to_path_buf(),
                            source,
                        });
                    }
                    if let Err(source) = std::fs::rename(&tmp, target) {
                        let rb = rollback_publish(
                            &[(tmp, target.to_path_buf())],
                            &[(bak, target.to_path_buf())],
                            &[],
                        );
                        return Err(merge_rollback_error(target.to_path_buf(), source, rb));
                    }
                    let _ = std::fs::remove_file(&bak);
                    return Ok(());
                }
            }
            let _ = std::fs::remove_file(&tmp);
            Err(PipelineError::Io {
                path: target.to_path_buf(),
                source: first_err,
            })
        }
    }
}

/// Atomically writes an immutable content-addressed cache blob. If a peer process concurrently
/// materialized the identical blob at `target`, treats the race cleanly as success.
fn write_immutable_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    if target.is_file() {
        return Ok(());
    }
    let pid = std::process::id();
    let tmp = sibling_temp_path(target, "tmp", pid);
    if let Err(source) = write_and_sync_temp(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PipelineError::Io { path: tmp, source });
    }
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            if target.is_file() {
                Ok(())
            } else {
                Err(PipelineError::Io {
                    path: target.to_path_buf(),
                    source: err,
                })
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_lock_serializes_sorted_dirs_and_respects_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let guard = BuildLock::acquire(&[b.as_path(), a.as_path()], None, None).unwrap();

        let cancel = AtomicBool::new(true);
        let err = BuildLock::acquire(&[a.as_path()], Some(Duration::from_secs(2)), Some(&cancel));
        assert!(matches!(err, Err(PipelineError::Cancelled)));

        let err = BuildLock::acquire(&[a.as_path()], Some(Duration::from_millis(25)), None);
        assert!(matches!(err, Err(PipelineError::Io { .. })));

        drop(guard);
        let _reacquired = BuildLock::acquire(&[a.as_path(), b.as_path()], None, None).unwrap();
    }

    #[test]
    fn recover_and_sweep_rolls_back_wal_journal_and_cleans_post_commit_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Simulate a mid-batch crash:
        // - `a.png` was overwritten with v2 while its backup still holds v1
        // - `b.png` was moved to backup and missing when the process died
        // - `c.png` was newly created before the crash
        // - an orphan `.tex-packer-tmp-*` file was left behind
        let a = root.join("a.png");
        let bak_a = root.join(".tex-packer-bak-999-1-a.png");
        let b = root.join("b.png");
        let bak_b = root.join(".tex-packer-bak-999-2-b.png");
        let c = root.join("c.png");
        let tmp_orphan = root.join(".tex-packer-tmp-999-3-d.png");

        std::fs::write(&a, b"v2-partial").unwrap();
        std::fs::write(&bak_a, b"v1-a").unwrap();
        std::fs::write(&bak_b, b"v1-b").unwrap();
        std::fs::write(&c, b"v2-new").unwrap();
        std::fs::write(&tmp_orphan, b"junk").unwrap();

        let journal = TxJournal {
            backups: vec![(bak_a.clone(), a.clone()), (bak_b.clone(), b.clone())],
            newly_created: vec![c.clone()],
        };
        std::fs::write(
            root.join(TX_JOURNAL_FILENAME),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();

        recover_and_sweep_staging(root).unwrap();

        assert_eq!(std::fs::read(&a).unwrap(), b"v1-a");
        assert_eq!(std::fs::read(&b).unwrap(), b"v1-b");
        assert!(!c.exists(), "newly created file must be rolled back");
        assert!(!bak_a.exists() && !bak_b.exists());
        assert!(!tmp_orphan.exists());
        assert!(!root.join(TX_JOURNAL_FILENAME).exists());

        // Post-commit orphan `.bak`: journal is gone, original `a.png` is live -> sweep removes `.bak`.
        let post_bak = root.join(".tex-packer-bak-888-7-a.png");
        std::fs::write(&post_bak, b"old-backup").unwrap();
        recover_and_sweep_staging(root).unwrap();
        assert!(!post_bak.exists());
        assert_eq!(std::fs::read(&a).unwrap(), b"v1-a");
    }
}
