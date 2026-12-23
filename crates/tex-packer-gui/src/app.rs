use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{ColorImage, TextureHandle, TextureOptions, TextureWrapMode, Vec2};
use tex_packer_core::{Atlas, RenderedPage};
use tex_packer_pipeline::{AdvisorReport, AtlasPreset, DecodedAssetSet, ProjectManifest};

use crate::ui;
use crate::worker::{JobKind, JobManager, JobStatus};

/// Overlay visibility switches (strictly visual; never mutates output pixels).
#[derive(Debug, Clone)]
pub struct OverlayOptions {
    pub show_checkerboard: bool,
    pub show_content_rects: bool,
    pub show_allocation_rects: bool,
    pub show_polygons: bool,
    pub highlight_aliases: bool,
    pub highlight_page_groups: bool,
    pub show_pivots: bool,
    pub show_nine_slice: bool,
}

impl Default for OverlayOptions {
    fn default() -> Self {
        Self {
            show_checkerboard: true,
            show_content_rects: true,
            show_allocation_rects: false,
            show_polygons: true,
            highlight_aliases: true,
            highlight_page_groups: true,
            show_pivots: true,
            show_nine_slice: true,
        }
    }
}

pub struct TexPackerApp {
    pub manifest: ProjectManifest,
    pub manifest_path: Option<PathBuf>,
    pub base_dir: PathBuf,
    pub has_project: bool,

    /// Shared decoded sprites (`Arc`), reused across parameter tweaks without pixel clones.
    pub assets: Option<Arc<DecodedAssetSet>>,
    /// Arc-shared immutable atlas (zero per-frame clones!).
    pub atlas: Option<Arc<Atlas>>,
    /// Precomputed O(1) map `region_index -> vec of logical sprite indices`.
    pub region_aliases: Arc<Vec<Vec<usize>>>,
    /// Precomputed O(1) map `region_index -> optional co-page group ID`.
    pub region_page_groups: Arc<Vec<Option<u32>>>,
    pub rendered_pages: Vec<RenderedPage>,

    /// Cached GPU textures keyed by `(page_index, channel_index, mip_level)`.
    pub gpu_textures: HashMap<(u32, usize, usize), TextureHandle>,
    pub checker_texture: Option<TextureHandle>,

    /// Viewport & inspector selection state.
    pub current_page: usize,
    pub current_channel: usize,
    pub current_mip: usize,
    pub zoom: f32,
    pub pan: Vec2,
    pub fit_requested: bool,
    pub overlays: OverlayOptions,

    pub sprite_filter: String,
    pub selected_region: Option<usize>,
    pub selected_sprite_key: Option<String>,

    /// Selected scene preset and instant deterministic asset advisor feedback.
    pub active_preset: Option<AtlasPreset>,
    pub advisor_report: Option<AdvisorReport>,
    pub show_advisor: bool,

    /// Background build coordinator & status feedback.
    pub jobs: JobManager,
    pub dirty_repack: bool,
    pub pending_force_reload: bool,
    pub dirty_since: Option<Instant>,
    pub last_elapsed_ms: Option<u64>,
    pub status_message: String,
    pub last_error: Option<String>,
}

impl TexPackerApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial_path: Option<PathBuf>) -> Self {
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        let mut app = Self {
            manifest: ProjectManifest::default(),
            manifest_path: None,
            base_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            has_project: false,
            assets: None,
            atlas: None,
            region_aliases: Arc::new(Vec::new()),
            region_page_groups: Arc::new(Vec::new()),
            rendered_pages: Vec::new(),
            gpu_textures: HashMap::new(),
            checker_texture: None,
            current_page: 0,
            current_channel: 0,
            current_mip: 0,
            zoom: 1.0,
            pan: Vec2::ZERO,
            fit_requested: true,
            overlays: OverlayOptions::default(),
            sprite_filter: String::new(),
            selected_region: None,
            selected_sprite_key: None,
            active_preset: None,
            advisor_report: None,
            show_advisor: true,
            jobs: JobManager::default(),
            dirty_repack: false,
            pending_force_reload: false,
            dirty_since: None,
            last_elapsed_ms: None,
            status_message: "Open a folder or atlas.toml to start.".into(),
            last_error: None,
        };
        if let Some(path) = initial_path {
            if path.is_file() {
                app.open_manifest(&cc.egui_ctx, path);
            } else if path.is_dir() {
                app.open_folder(&cc.egui_ctx, path);
            }
        }
        app
    }

    pub fn ensure_checker_texture(&mut self, ctx: &egui::Context) -> &TextureHandle {
        self.checker_texture.get_or_insert_with(|| {
            let light = [56u8, 56, 62, 255];
            let dark = [40u8, 40, 45, 255];
            let mut rgba = Vec::with_capacity(16);
            rgba.extend_from_slice(&light);
            rgba.extend_from_slice(&dark);
            rgba.extend_from_slice(&dark);
            rgba.extend_from_slice(&light);
            let img = ColorImage::from_rgba_unmultiplied([2, 2], &rgba);
            ctx.load_texture(
                "tex_packer_checker_2x2",
                img,
                TextureOptions {
                    wrap_mode: TextureWrapMode::Repeat,
                    ..TextureOptions::NEAREST
                },
            )
        })
    }

    /// Loads an `atlas.toml` project file and triggers initial preview.
    pub fn open_manifest(&mut self, ctx: &egui::Context, path: PathBuf) {
        match ProjectManifest::from_file(&path) {
            Ok(manifest) => {
                let base_dir = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                self.reset_preview_state();
                self.manifest = manifest;
                self.manifest_path = Some(path.clone());
                self.base_dir = base_dir;
                self.has_project = true;
                self.fit_requested = true;
                self.last_error = None;
                self.status_message = format!("Loaded {}", path.display());
                self.trigger_job(ctx, JobKind::Preview, false);
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Opens an ad-hoc image directory using the exact same `ProjectManifest::ad_hoc` path as CLI.
    pub fn open_folder(&mut self, ctx: &egui::Context, folder: PathBuf) {
        let resolved = if folder.is_absolute() {
            folder
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&folder))
                .unwrap_or(folder)
        };
        self.reset_preview_state();
        self.manifest = ProjectManifest::ad_hoc(PathBuf::from("."), PathBuf::from("atlas_out"));
        self.manifest_path = None;
        self.base_dir = resolved.clone();
        self.has_project = true;
        self.fit_requested = true;
        self.last_error = None;
        self.status_message = format!("Scanning {}...", resolved.display());
        self.trigger_job(ctx, JobKind::Preview, false);
    }

    fn reset_preview_state(&mut self) {
        self.jobs.cancel_all();
        self.assets = None;
        self.atlas = None;
        self.region_aliases = Arc::new(Vec::new());
        self.region_page_groups = Arc::new(Vec::new());
        self.rendered_pages.clear();
        self.gpu_textures.clear();
        self.current_page = 0;
        self.current_channel = 0;
        self.current_mip = 0;
        self.selected_region = None;
        self.selected_sprite_key = None;
        self.active_preset = None;
        self.advisor_report = None;
        self.show_advisor = true;
        self.dirty_repack = false;
        self.pending_force_reload = false;
        self.dirty_since = None;
    }

    /// Saves the current configuration atomically as a reusable `atlas.toml` manifest, rebasing
    /// relative paths cleanly to the saved file's parent directory (never truncating an existing
    /// file on I/O failure or overwriting a loaded source asset).
    pub fn save_manifest(&mut self, path: PathBuf) {
        let target_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let rebased = self.manifest.rebase_paths(&self.base_dir, &target_dir);
        let protected: Vec<PathBuf> = self
            .assets
            .as_ref()
            .map(|a| a.input_files.clone())
            .unwrap_or_default();
        match rebased.save_atomic(&path, &protected) {
            Ok(()) => {
                self.manifest = rebased;
                self.base_dir = target_dir;
                self.manifest_path = Some(path.clone());
                self.last_error = None;
                self.status_message = format!("Saved manifest to {}", path.display());
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Resets all loaded project, asset, atlas, GPU texture, and selection state cleanly.
    pub fn clear_project(&mut self) {
        self.reset_preview_state();
        self.manifest = ProjectManifest::default();
        self.manifest_path = None;
        self.has_project = false;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.fit_requested = true;
        self.sprite_filter.clear();
        self.last_elapsed_ms = None;
        self.last_error = None;
        self.status_message = "Cleared project.".into();
    }

    /// Applies a named engine-contract preset without discarding loaded sources or output dir.
    pub fn apply_preset(&mut self, ctx: &egui::Context, preset: AtlasPreset) {
        let prev_channels = self.manifest.channels.clone();
        preset.apply_to(&mut self.manifest);
        if preset == AtlasPreset::PbrMulti
            && let Some(ref adv) = self.advisor_report
            && adv.metrics.detected_pbr_channels.len() > 1
        {
            self.manifest.channels = adv.metrics.detected_pbr_channels.clone();
        }
        self.manifest.normalize_output_constraints();
        self.active_preset = Some(preset);
        if self.has_project {
            if self.manifest.channels != prev_channels {
                self.assets = None;
                self.trigger_job(ctx, JobKind::Preview, false);
            } else {
                self.mark_dirty();
            }
        }
    }

    /// Applies the asset advisor's evidence-backed recommendation in one click.
    pub fn apply_advisor_recommendation(&mut self, ctx: &egui::Context) {
        let Some(report) = self.advisor_report.clone() else {
            return;
        };
        let prev_channels = self.manifest.channels.clone();
        let rec = report.recommended_manifest;
        // Preserve user project identity, sources, and output dir while applying recommended settings.
        let saved_name = self.manifest.atlas.name.clone();
        let saved_sources = self.manifest.sources.clone();
        let saved_out_dir = self.manifest.output.dir.clone();
        self.manifest = rec;
        self.manifest.atlas.name = saved_name;
        self.manifest.sources = saved_sources;
        self.manifest.output.dir = saved_out_dir;

        self.active_preset = Some(report.recommended_preset);
        self.show_advisor = false;
        if self.has_project {
            let reuse = self.manifest.channels == prev_channels;
            if !reuse {
                self.assets = None;
            }
            self.trigger_job(ctx, JobKind::Preview, reuse);
        }
    }

    pub fn mark_dirty(&mut self) {
        if self.has_project {
            self.dirty_repack = true;
            self.dirty_since = Some(Instant::now());
        }
    }

    pub fn trigger_job(&mut self, ctx: &egui::Context, kind: JobKind, reuse_assets: bool) {
        if !self.has_project {
            return;
        }
        // Never let an auto-preview cancel or hide an explicit in-flight Export; defer it and
        // preserve explicit `ForceReload` (`reuse_assets == false`) intent across merges!
        if kind == JobKind::Preview && self.jobs.busy_kind() == Some(JobKind::Export) {
            self.dirty_repack = true;
            if !reuse_assets {
                self.pending_force_reload = true;
            }
            self.dirty_since = Some(Instant::now());
            return;
        }
        self.dirty_repack = false;
        self.pending_force_reload = false;
        self.dirty_since = None;
        self.last_error = None;
        let preloaded = if reuse_assets {
            self.assets.clone()
        } else {
            None
        };
        self.status_message = match kind {
            JobKind::Preview => "Packing preview...".into(),
            JobKind::Export => format!("Exporting to {}...", self.manifest.output.dir.display()),
        };
        let compute_advisor = self.advisor_report.is_none();
        self.jobs.spawn(
            ctx,
            kind,
            self.manifest.clone(),
            self.base_dir.clone(),
            preloaded,
            compute_advisor,
        );
    }

    pub fn get_or_upload_page_texture(
        &mut self,
        ctx: &egui::Context,
        page_index: u32,
        channel_index: usize,
        mip_level: usize,
    ) -> Option<TextureHandle> {
        let key = (page_index, channel_index, mip_level);
        if let Some(handle) = self.gpu_textures.get(&key) {
            return Some(handle.clone());
        }
        let rp = self
            .rendered_pages
            .iter()
            .find(|p| p.page_index == page_index && p.channel_index == channel_index)?;
        let mip = rp.mips.get(mip_level)?;
        let rgba_img = mip.to_rgba_image();
        let size = [mip.width() as usize, mip.height() as usize];
        let color_image = if rp.premultiplied_alpha {
            ColorImage::from_rgba_premultiplied(size, rgba_img.as_raw())
        } else {
            ColorImage::from_rgba_unmultiplied(size, rgba_img.as_raw())
        };
        const MAX_CACHED_GPU_TEXTURES: usize = 16;
        if self.gpu_textures.len() >= MAX_CACHED_GPU_TEXTURES {
            self.gpu_textures.clear();
        }
        let handle = ctx.load_texture(
            format!("atlas_p{page_index}_c{channel_index}_m{mip_level}"),
            color_image,
            TextureOptions::NEAREST,
        );
        self.gpu_textures.insert(key, handle.clone());
        Some(handle)
    }

    pub fn mip_dimensions(
        &self,
        page_index: u32,
        channel_index: usize,
        mip_level: usize,
    ) -> Option<(u32, u32)> {
        let rp = self
            .rendered_pages
            .iter()
            .find(|p| p.page_index == page_index && p.channel_index == channel_index)?;
        let mip = rp.mips.get(mip_level)?;
        Some((mip.width(), mip.height()))
    }

    fn handle_worker_results(&mut self) {
        if let Some(outcome) = self.jobs.poll() {
            match outcome.status {
                JobStatus::Completed(report) => {
                    let report = *report;
                    self.assets = Some(report.assets.clone());
                    if let Some(adv) = outcome.advisor {
                        self.advisor_report = Some(adv);
                    }
                    self.last_elapsed_ms = Some(report.elapsed_ms);
                    // Exports skip retaining rendered pages so BLAKE3 blob caching stays active;
                    // preserve the current preview textures until a Preview job refreshes them.
                    if !report.rendered_pages.is_empty() || report.dry_run {
                        self.rendered_pages = report.rendered_pages;
                        self.gpu_textures.clear();
                    }

                    let num_pages = report.atlas.pages().len();
                    let num_channels = report.atlas.channels().len();
                    let num_mips = report.atlas.meta().mip_levels.max(1) as usize;
                    if self.current_page >= num_pages {
                        self.current_page = 0;
                    }
                    if self.current_channel >= num_channels {
                        self.current_channel = 0;
                    }
                    if self.current_mip >= num_mips {
                        self.current_mip = 0;
                    }

                    // Precompute O(1) region -> aliases and region -> page_group indices once on repack!
                    let group_by_key: HashMap<&str, Option<u32>> = report
                        .assets
                        .sprites
                        .iter()
                        .map(|s| (s.key.as_str(), s.page_group))
                        .collect();
                    let mut aliases = vec![Vec::new(); report.atlas.regions().len()];
                    let mut page_groups = vec![None; report.atlas.regions().len()];
                    for (s_idx, info) in report.atlas.sprite_infos().iter().enumerate() {
                        let r_idx = info.region_index as usize;
                        if let Some(bucket) = aliases.get_mut(r_idx) {
                            bucket.push(s_idx);
                        }
                        if page_groups.get(r_idx).is_some_and(Option::is_none)
                            && let Some(&pg) = group_by_key.get(info.key())
                        {
                            page_groups[r_idx] = pg;
                        }
                    }
                    self.region_aliases = Arc::new(aliases);
                    self.region_page_groups = Arc::new(page_groups);

                    // Re-resolve selection by stable sprite key across repacks.
                    if let Some(ref key) = self.selected_sprite_key {
                        if let Some(sv) = report.atlas.sprite(key) {
                            self.selected_region = Some(sv.sprite.region_index as usize);
                        } else {
                            self.selected_region = None;
                            self.selected_sprite_key = None;
                        }
                    } else if let Some(sel_reg) = self.selected_region
                        && sel_reg >= report.atlas.regions().len()
                    {
                        self.selected_region = None;
                    }

                    self.status_message = match outcome.kind {
                        JobKind::Preview => format!(
                            "Preview ready: {} page(s), {} sprites ({} unique) in {} ms",
                            num_pages,
                            report.atlas.sprite_infos().len(),
                            report.atlas.regions().len(),
                            report.elapsed_ms
                        ),
                        JobKind::Export => format!(
                            "Exported {} file(s) to {} in {} ms",
                            report.written_files.len(),
                            report.output_dir.display(),
                            report.elapsed_ms
                        ),
                    };
                    self.atlas = Some(Arc::new(report.atlas));
                    self.last_error = None;
                }
                JobStatus::Cancelled => {}
                JobStatus::Failed(err) => {
                    self.last_error = Some(err);
                    self.status_message = "Build failed.".into();
                }
            }
        }
    }
}

impl eframe::App for TexPackerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_worker_results();

        // Debounced preview repack (100 ms settle while dragging numeric sliders) using Arc-cached assets.
        // Wait for any explicit Export to complete before launching a deferred preview, honoring
        // any queued `Reload Sources` (`pending_force_reload`) request.
        if self.dirty_repack && self.has_project && self.jobs.busy_kind() != Some(JobKind::Export) {
            let ready = self
                .dirty_since
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(100));
            if ready {
                let reuse = !self.pending_force_reload;
                self.trigger_job(&ctx, JobKind::Preview, reuse);
            } else {
                ctx.request_repaint_after(Duration::from_millis(40));
            }
        }

        ui::render_top_bar(self, ui);
        ui::config_panel::render_config_panel(self, ui);
        ui::inspector::render_inspector_panel(self, ui);
        ui::viewport::render_viewport(self, ui);
    }
}
