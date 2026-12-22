use egui::{Color32, Panel, RichText, ScrollArea};
use tex_packer_core::Orientation;

use crate::app::TexPackerApp;

pub fn render_inspector_panel(app: &mut TexPackerApp, root_ui: &mut egui::Ui) {
    Panel::right("inspector_panel")
        .default_size(300.0)
        .min_size(240.0)
        .show(root_ui, |ui| {
            ui.heading("Inspector");
            ui.separator();

            let Some(atlas) = app.atlas.clone() else {
                ui.label(RichText::new("No atlas loaded.").weak());
                return;
            };
            let aliases_map = app.region_aliases.clone();

            // 1. Summary Metrics (u128-safe via Atlas::stats())
            let stats = atlas.stats();
            let fill_pct = stats.allocation_occupancy * 100.0;
            let gpu_kib = stats.estimated_gpu_bytes as f64 / 1024.0;
            let sprites = stats.num_sprites;
            let regions = stats.num_regions;
            let deduped = stats.num_aliases;

            egui::Grid::new("metrics_grid")
                .num_columns(2)
                .show(ui, |ui| {
                    ui.label("Pages");
                    ui.label(format!("{}", stats.num_pages));
                    ui.end_row();

                    ui.label("Sprites / Regions");
                    ui.label(format!(
                        "{sprites} logical / {regions} physical ({deduped} deduped)"
                    ));
                    ui.end_row();

                    ui.label("Fill Efficiency");
                    ui.label(format!("{fill_pct:.2}%"));
                    ui.end_row();

                    let has_compressed = atlas
                        .textures()
                        .iter()
                        .any(|t| t.gpu_format.is_block_compressed());
                    let gpu_label = if has_compressed {
                        "Est. GPU (compressed)"
                    } else if !atlas.textures().is_empty() {
                        "Est. GPU"
                    } else {
                        "Est. GPU (uncomp.)"
                    };
                    ui.label(gpu_label)
                        .on_hover_text("Estimated GPU texture memory across pages, channels, and mip levels (reflects exact BCn/ASTC block sizes after export)");
                    if gpu_kib >= 1024.0 {
                        ui.label(format!("{:.2} MiB", gpu_kib / 1024.0));
                    } else {
                        ui.label(format!("{gpu_kib:.1} KiB"));
                    }
                    ui.end_row();

                    if !atlas.textures().is_empty() {
                        ui.label("GPU Formats");
                        let fmt_summary = atlas
                            .textures()
                            .iter()
                            .map(|t| format!("{}: {}", t.channel, t.gpu_format.as_str()))
                            .collect::<Vec<_>>()
                            .join(", ");
                        ui.label(fmt_summary);
                        ui.end_row();
                    }

                    if let Some(ms) = app.last_elapsed_ms {
                        ui.label("Build Time");
                        ui.label(format!("{ms} ms"));
                        ui.end_row();
                    }
                });

            // 2. Selected Region & Dedup Aliases Detail
            ui.separator();
            ui.strong("Selected Physical Region");
            if let Some(r_idx) = app.selected_region
                && let Some(reg) = atlas.regions().get(r_idx)
            {
                let alias_indices = aliases_map.get(r_idx).map(Vec::as_slice).unwrap_or(&[]);
                egui::Grid::new("sel_grid").num_columns(2).show(ui, |ui| {
                    ui.label("Page");
                    ui.label(format!("#{}", reg.page_index));
                    ui.end_row();

                    ui.label("Content");
                    ui.label(format!(
                        "({}, {}) {}×{}",
                        reg.content.x, reg.content.y, reg.content.w, reg.content.h
                    ));
                    ui.end_row();

                    ui.label("Allocation");
                    ui.label(format!(
                        "({}, {}) {}×{}",
                        reg.allocation.x, reg.allocation.y, reg.allocation.w, reg.allocation.h
                    ));
                    ui.end_row();

                    ui.label("Rotated");
                    ui.label(if reg.orientation == Orientation::Rotated90Cw {
                        "90° CW"
                    } else {
                        "Upright"
                    });
                    ui.end_row();
                });

                // Prefer the currently selected logical sprite's own metadata rather than alias[0].
                let selected_sprite = app
                    .selected_sprite_key
                    .as_deref()
                    .and_then(|key| {
                        alias_indices.iter().copied().find_map(|s_idx| {
                            atlas.sprite_infos().get(s_idx).filter(|s| s.key() == key)
                        })
                    })
                    .or_else(|| {
                        alias_indices
                            .first()
                            .and_then(|&s_idx| atlas.sprite_infos().get(s_idx))
                    });

                if let Some(info) = selected_sprite {
                    let src = info.source;
                    ui.label(format!("Key: {}", info.key()));
                    ui.label(format!(
                        "Source: {}×{} | Crop: ({},{},{}×{}) | Trimmed: {}",
                        src.original.width(),
                        src.original.height(),
                        src.crop.x,
                        src.crop.y,
                        src.crop.w,
                        src.crop.h,
                        info.trimmed()
                    ));
                    if let Some(pivot) = info.pivot {
                        ui.label(format!("Pivot: ({:.3}, {:.3})", pivot[0], pivot[1]));
                    }
                    if let Some(ns) = info.nine_slice {
                        ui.label(format!(
                            "Nine-Slice: L={} T={} R={} B={}",
                            ns[0], ns[1], ns[2], ns[3]
                        ));
                    }
                    if let Some(Some(pg)) = app.region_page_groups.get(r_idx) {
                        ui.label(format!("Co-page Group: #{pg}"));
                    }
                    if let Some(poly) = &info.polygon {
                        ui.label(format!(
                            "Polygon: {} verts ({:.1}% fill-rate saved)",
                            poly.vertices.len(),
                            poly.area_savings * 100.0
                        ));
                    }
                }

                if alias_indices.len() > 1 {
                    ui.label(
                        RichText::new(format!("Deduplicated Aliases ({}):", alias_indices.len()))
                            .color(Color32::from_rgb(190, 120, 255)),
                    );
                    for &s_idx in alias_indices {
                        if let Some(info) = atlas.sprite_infos().get(s_idx) {
                            let is_current = app.selected_sprite_key.as_deref() == Some(info.key());
                            if ui
                                .selectable_label(is_current, format!("  • {}", info.key()))
                                .clicked()
                            {
                                app.selected_sprite_key = Some(info.key().to_string());
                            }
                        }
                    }
                }
            } else {
                ui.label(RichText::new("Click any sprite on the canvas or list below.").weak());
            }

            // 2.5 Animations summary (when Aseprite tags or sliced sheets emitted clips)
            if !atlas.animations().is_empty() {
                ui.separator();
                egui::CollapsingHeader::new(format!("Animations ({})", atlas.animations().len()))
                    .default_open(false)
                    .show(ui, |ui| {
                        for clip in atlas.animations() {
                            let total_ms: u32 = clip.frames.iter().map(|f| f.duration_ms).sum();
                            let page_tag = match atlas.animation_page_index(clip) {
                                Some(p) => format!("p{p}"),
                                None => "multi-page".into(),
                            };
                            ui.label(format!(
                                "• {} ({}f, {}ms, {:?}, {page_tag})",
                                clip.name,
                                clip.frames.len(),
                                total_ms,
                                clip.direction
                            ));
                        }
                    });
            }

            // 3. Searchable Virtualized Sprite List (O(visible) layout even for 10,000+ sprites)
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Filter:");
                ui.text_edit_singleline(&mut app.sprite_filter);
            });

            let filter_lower = app.sprite_filter.to_ascii_lowercase();
            let filtered_indices: Vec<usize> = atlas
                .sprite_infos()
                .iter()
                .enumerate()
                .filter_map(|(idx, info)| {
                    if filter_lower.is_empty()
                        || info.key().to_ascii_lowercase().contains(&filter_lower)
                    {
                        Some(idx)
                    } else {
                        None
                    }
                })
                .collect();

            let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
            ScrollArea::vertical().id_salt("sprite_list").show_rows(
                ui,
                row_height,
                filtered_indices.len(),
                |ui, row_range| {
                    for &s_idx in &filtered_indices[row_range] {
                        let info = &atlas.sprite_infos()[s_idx];
                        let r_idx = info.region_index as usize;
                        let Some(region) = atlas.regions().get(r_idx) else {
                            continue;
                        };
                        let key = info.key();
                        let is_selected = app.selected_region == Some(r_idx)
                            && app.selected_sprite_key.as_deref() == Some(key);
                        let label = format!(
                            "{key}  [p{} {}×{}]",
                            region.page_index, region.content.w, region.content.h
                        );
                        if ui.selectable_label(is_selected, label).clicked() {
                            app.selected_region = Some(r_idx);
                            app.selected_sprite_key = Some(key.to_string());
                            app.current_page = region.page_index as usize;
                        }
                    }
                },
            );
        });
}
