use egui::{Color32, ComboBox, DragValue, Panel, RichText, ScrollArea, Stroke};
use tex_packer_pipeline::{
    AtlasPreset, BuildMode, ChannelSemanticKind, CompressionEffort, EmptySpriteKind, FindingKind,
    GpuCompression, GutterModeKind, MetadataFormat, ObjectiveKind, PageGroupMode, PageShapeKind,
    PngCompression, SearchTier, TextureFormat,
};

use crate::app::TexPackerApp;

pub fn render_config_panel(app: &mut TexPackerApp, root_ui: &mut egui::Ui) {
    let ctx = root_ui.ctx().clone();
    Panel::left("config_panel")
        .default_size(305.0)
        .min_size(250.0)
        .show(root_ui, |ui| {
            ui.heading("Atlas Setup");
            ui.separator();

            let mut changed = false;
            let mut preset_to_apply: Option<AtlasPreset> = None;
            let mut apply_advisor = false;

            ScrollArea::vertical().show(ui, |ui| {
                // 0. Live Asset Advisor Card (computed in <5ms from Arc-cached decoded assets)
                if app.show_advisor
                    && let Some(report) = app.advisor_report.clone()
                {
                    egui::Frame::group(ui.style())
                        .fill(Color32::from_rgb(28, 36, 48))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(72, 128, 196)))
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Asset Advisor")
                                        .strong()
                                        .color(Color32::from_rgb(135, 198, 255)),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("×").on_hover_text("Dismiss").clicked() {
                                            app.show_advisor = false;
                                        }
                                    },
                                );
                            });

                            ui.label(
                                RichText::new(format!(
                                    "Suggested: {}",
                                    report.recommended_preset.label()
                                ))
                                .strong(),
                            );

                            // Show up to 3 concise asset-backed findings (recommendations & info).
                            for f in report
                                .findings
                                .iter()
                                .filter(|f| f.kind != FindingKind::ContractNote)
                                .take(3)
                            {
                                ui.label(RichText::new(format!("• {}", f.title)).small())
                                    .on_hover_text(&f.detail);
                            }

                            if let Some(note) = report
                                .findings
                                .iter()
                                .find(|f| f.kind == FindingKind::ContractNote)
                            {
                                ui.label(
                                    RichText::new(format!("Note: {}", note.title))
                                        .small()
                                        .color(Color32::from_rgb(220, 190, 115)),
                                )
                                .on_hover_text(&note.detail);
                            }

                            ui.add_space(4.0);
                            if ui
                                .button("Apply Recommended")
                                .on_hover_text("Apply suggested preset, page cap, and detected channels")
                                .clicked()
                            {
                                apply_advisor = true;
                            }
                        });
                    ui.add_space(6.0);
                }

                // 1. Quick Setup (Progressive Disclosure: the 4 decisions 90% of users actually need)
                egui::CollapsingHeader::new("Quick Setup")
                    .default_open(true)
                    .show(ui, |ui| {
                        egui::Grid::new("quick_grid").num_columns(2).show(ui, |ui| {
                            ui.label("Preset");
                            let selected_label = app
                                .active_preset
                                .map(AtlasPreset::label)
                                .unwrap_or("Custom");
                            ComboBox::from_id_salt("preset_combo")
                                .selected_text(selected_label)
                                .width(180.0)
                                .show_ui(ui, |ui| {
                                    for &preset in AtlasPreset::ALL {
                                        let is_sel = app.active_preset == Some(preset);
                                        if ui
                                            .selectable_label(is_sel, preset.label())
                                            .on_hover_text(preset.contract_summary())
                                            .clicked()
                                        {
                                            preset_to_apply = Some(preset);
                                        }
                                    }
                                });
                            ui.end_row();

                            ui.label("Max Page");
                            ui.horizontal(|ui| {
                                for dim in [512u32, 1024, 2048, 4096] {
                                    let active = app.manifest.atlas.max_width == dim
                                        && app.manifest.atlas.max_height == dim;
                                    let label = if dim >= 1024 {
                                        format!("{}K", dim / 1024)
                                    } else {
                                        format!("{dim}")
                                    };
                                    if ui.selectable_label(active, label).clicked() {
                                        app.manifest.atlas.max_width = dim;
                                        app.manifest.atlas.max_height = dim;
                                        changed = true;
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("Quality");
                            ComboBox::from_id_salt("search_combo")
                                .selected_text(format!("{:?}", app.manifest.atlas.search))
                                .show_ui(ui, |ui| {
                                    for tier in [
                                        SearchTier::Fast,
                                        SearchTier::Balanced,
                                        SearchTier::Thorough,
                                        SearchTier::Insane,
                                    ] {
                                        changed |= ui
                                            .selectable_value(
                                                &mut app.manifest.atlas.search,
                                                tier,
                                                format!("{tier:?}"),
                                            )
                                            .changed();
                                    }
                                });
                            ui.end_row();

                            ui.label("Format");
                            ComboBox::from_id_salt("quick_tex_fmt")
                                .selected_text(format!("{:?}", app.manifest.output.texture))
                                .show_ui(ui, |ui| {
                                    for (tf, tip) in [
                                        (TextureFormat::Png, "Lossless universal 2D PNG"),
                                        (TextureFormat::Webp, "Compact lossless WebP for web/mobile"),
                                        (
                                            TextureFormat::Ktx2,
                                            "Uncompressed KTX2 v2.0 with pre-baked per-sprite mip chains (direct GPU upload or toktx input)",
                                        ),
                                    ] {
                                        let fmt_ok = app.manifest.can_use_texture_format(tf);
                                        if ui
                                            .add_enabled(
                                                fmt_ok,
                                                egui::Button::selectable(
                                                    app.manifest.output.texture == tf,
                                                    format!("{tf:?}"),
                                                ),
                                            )
                                            .on_hover_text(tip)
                                            .on_disabled_hover_text(
                                                "Current channel precision requires KTX2 (or PNG for 16-bit UNORM)",
                                            )
                                            .clicked()
                                            && app.manifest.output.texture != tf
                                        {
                                            app.manifest.output.texture = tf;
                                            app.manifest.normalize_output_constraints();
                                            changed = true;
                                        }
                                    }
                                });
                            ui.end_row();
                        });

                        if let Some(preset) = app.active_preset {
                            ui.add_space(2.0);
                            ui.label(RichText::new(preset.contract_summary()).small().weak());
                        }
                    });

                // 2. Advanced: Page Constraints & Packing (collapsed by default)
                egui::CollapsingHeader::new("Advanced: Packing & Layout")
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::Grid::new("pack_grid").num_columns(2).show(ui, |ui| {
                            ui.label("Atlas Name");
                            changed |= ui
                                .text_edit_singleline(&mut app.manifest.atlas.name)
                                .changed();
                            ui.end_row();

                            ui.label("Max Width");
                            changed |= ui
                                .add(
                                    DragValue::new(&mut app.manifest.atlas.max_width)
                                        .range(16..=16384)
                                        .clamp_existing_to_range(false)
                                        .speed(16),
                                )
                                .changed();
                            ui.end_row();

                            ui.label("Max Height");
                            changed |= ui
                                .add(
                                    DragValue::new(&mut app.manifest.atlas.max_height)
                                        .range(16..=16384)
                                        .clamp_existing_to_range(false)
                                        .speed(16),
                                )
                                .changed();
                            ui.end_row();

                            ui.label("Page Shape");
                            ComboBox::from_id_salt("shape_combo")
                                .selected_text(format!("{:?}", app.manifest.atlas.shape))
                                .show_ui(ui, |ui| {
                                    for shape in [
                                        PageShapeKind::Free,
                                        PageShapeKind::PowerOfTwo,
                                        PageShapeKind::Square,
                                        PageShapeKind::PowerOfTwoSquare,
                                        PageShapeKind::MultipleOf,
                                    ] {
                                        if ui
                                            .selectable_value(
                                                &mut app.manifest.atlas.shape,
                                                shape,
                                                format!("{shape:?}"),
                                            )
                                            .changed()
                                        {
                                            if shape == PageShapeKind::MultipleOf {
                                                app.manifest.normalize_output_constraints();
                                            }
                                            changed = true;
                                        }
                                    }
                                });
                            ui.end_row();

                            if app.manifest.atlas.shape == PageShapeKind::MultipleOf {
                                let mut mult = *app.manifest.atlas.multiple_of.get_or_insert(4);
                                ui.label("Multiple Step");
                                if ui
                                    .add(
                                        DragValue::new(&mut mult)
                                            .range(1..=256)
                                            .clamp_existing_to_range(false),
                                    )
                                    .changed()
                                {
                                    app.manifest.atlas.multiple_of = Some(mult);
                                    changed = true;
                                }
                                ui.end_row();
                            }

                            ui.label("Fixed Size");
                            changed |= ui
                                .add_enabled(
                                    !app.manifest.output.texture_array,
                                    egui::Checkbox::new(&mut app.manifest.atlas.fixed_size, ""),
                                )
                                .on_disabled_hover_text(
                                    "Required by KTX2 Texture2DArray so all layers share identical dimensions",
                                )
                                .changed();
                            ui.end_row();

                            ui.label("Objective");
                            ComboBox::from_id_salt("obj_combo")
                                .selected_text(format!("{:?}", app.manifest.atlas.objective))
                                .show_ui(ui, |ui| {
                                    for obj in [
                                        ObjectiveKind::MinimizePages,
                                        ObjectiveKind::MinimizeArea,
                                        ObjectiveKind::MinimizeGpuBytes,
                                    ] {
                                        changed |= ui
                                            .selectable_value(
                                                &mut app.manifest.atlas.objective,
                                                obj,
                                                format!("{obj:?}"),
                                            )
                                            .changed();
                                    }
                                });
                            ui.end_row();

                            ui.label("Allow Rotation");
                            changed |= ui
                                .checkbox(&mut app.manifest.atlas.allow_rotation, "90° CW")
                                .on_hover_text(
                                    "Engine contract: disable for stock Bevy TextureAtlasLayout or Godot AtlasTexture",
                                )
                                .changed();
                            ui.end_row();

                            ui.label("Trim Alpha");
                            changed |= ui
                                .checkbox(&mut app.manifest.atlas.trim, "")
                                .on_hover_text(
                                    "Removes transparent margins and records crop offsets in metadata",
                                )
                                .changed();
                            ui.end_row();

                            if app.manifest.atlas.trim {
                                ui.label("Trim Threshold");
                                changed |= ui
                                    .add(
                                        DragValue::new(&mut app.manifest.atlas.trim_threshold)
                                            .range(0..=254)
                                            .clamp_existing_to_range(false),
                                    )
                                    .changed();
                                ui.end_row();

                                ui.label("Empty Sprite");
                                ComboBox::from_id_salt("empty_combo")
                                    .selected_text(format!("{:?}", app.manifest.atlas.empty_sprite))
                                    .show_ui(ui, |ui| {
                                        for pol in [
                                            EmptySpriteKind::TransparentPixel,
                                            EmptySpriteKind::Keep,
                                            EmptySpriteKind::Skip,
                                        ] {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut app.manifest.atlas.empty_sprite,
                                                    pol,
                                                    format!("{pol:?}"),
                                                )
                                                .changed();
                                        }
                                    });
                                ui.end_row();
                            }

                            ui.label("Deduplicate");
                            changed |= ui
                                .checkbox(&mut app.manifest.atlas.deduplicate, "Pixel-exact")
                                .changed();
                            ui.end_row();

                            if !app.manifest.sources.is_empty() {
                                ui.label("Co-page Group");
                                let first_mode = app.manifest.sources[0].page_group_mode;
                                let all_same = app
                                    .manifest
                                    .sources
                                    .iter()
                                    .all(|s| s.page_group_mode == first_mode);
                                let selected_label = if all_same {
                                    format!("{first_mode:?}")
                                } else {
                                    "Mixed".to_string()
                                };
                                ComboBox::from_id_salt("pg_mode_combo")
                                    .selected_text(selected_label)
                                    .show_ui(ui, |ui| {
                                        for m in [
                                            PageGroupMode::Auto,
                                            PageGroupMode::None,
                                            PageGroupMode::ParentDir,
                                            PageGroupMode::TopDir,
                                            PageGroupMode::Source,
                                        ] {
                                            let is_selected = all_same && first_mode == m;
                                            if ui.selectable_label(is_selected, format!("{m:?}")).clicked()
                                                && (!all_same || first_mode != m)
                                            {
                                                for s in &mut app.manifest.sources {
                                                    s.page_group_mode = m;
                                                }
                                                changed = true;
                                            }
                                        }
                                    });
                                ui.end_row();
                            }

                            ui.label("Tight Polygons");
                            changed |= ui
                                .checkbox(&mut app.manifest.atlas.extract_polygons, "Convex hull")
                                .on_hover_text(
                                    "For polygon mesh renderers (saves overdraw); keep off for quad UI / 9-slice",
                                )
                                .changed();
                            ui.end_row();

                            if app.manifest.atlas.extract_polygons {
                                ui.label("Polygon Inflate");
                                changed |= ui
                                    .add(
                                        DragValue::new(&mut app.manifest.atlas.polygon_inflate)
                                            .range(0.0..=8.0)
                                            .speed(0.1)
                                            .suffix(" px"),
                                    )
                                    .on_hover_text(
                                        "Outward margin (e.g. 0.5 px) to guard bilinear filtering against polygon clipping",
                                    )
                                    .changed();
                                ui.end_row();
                            }
                        });
                    });

                // 3. Advanced: Spacing & GPU Sampling (collapsed by default)
                egui::CollapsingHeader::new("Advanced: GPU Sampling")
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::Grid::new("sampling_grid")
                            .num_columns(2)
                            .show(ui, |ui| {
                                ui.label("Border");
                                changed |= ui
                                    .add(
                                        DragValue::new(&mut app.manifest.atlas.border)
                                            .range(0..=64)
                                            .clamp_existing_to_range(false),
                                    )
                                    .changed();
                                ui.end_row();

                                ui.label("Gap");
                                changed |= ui
                                    .add(
                                        DragValue::new(&mut app.manifest.atlas.gap)
                                            .range(0..=64)
                                            .clamp_existing_to_range(false),
                                    )
                                    .changed();
                                ui.end_row();

                                ui.label("Extrude");
                                changed |= ui
                                    .add(
                                        DragValue::new(&mut app.manifest.atlas.extrude)
                                            .range(0..=32)
                                            .clamp_existing_to_range(false),
                                    )
                                    .changed();
                                ui.end_row();

                                ui.label("Block Align");
                                let mut align = app.manifest.atlas.align;
                                ComboBox::from_id_salt("align_combo")
                                    .selected_text(format!("{align} px"))
                                    .show_ui(ui, |ui| {
                                        for v in [1u32, 2, 4, 8, 16] {
                                            if ui
                                                .selectable_value(&mut align, v, format!("{v} px"))
                                                .changed()
                                            {
                                                app.manifest.atlas.align = align;
                                                changed = true;
                                            }
                                        }
                                    });
                                ui.end_row();

                                ui.label("Mip Levels");
                                changed |= ui
                                    .add(
                                        DragValue::new(&mut app.manifest.sampling.mip_levels)
                                            .range(1..=8)
                                            .clamp_existing_to_range(false),
                                    )
                                    .on_hover_text(
                                        "Keep 1 for fixed-scale 2D/UI; use 2..8 only for zoomed 2D/2.5D/PBR",
                                    )
                                    .changed();
                                ui.end_row();

                                ui.label("Alpha Bleed");
                                changed |= ui
                                    .checkbox(&mut app.manifest.sampling.alpha_bleed, "Anti-fringe")
                                    .on_hover_text(
                                        "Safe for both Straight and Premultiplied Alpha; disable for Nearest pixel art",
                                    )
                                    .changed();
                                ui.end_row();

                                if app.manifest.sampling.alpha_bleed {
                                    ui.label("Bleed Threshold");
                                    let mut bt = app.manifest.effective_bleed_threshold();
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add(
                                                DragValue::new(&mut bt)
                                                    .range(0..=254)
                                                    .clamp_existing_to_range(false),
                                            )
                                            .on_hover_text(
                                                "Alpha <= threshold treated as background during bleed and secondary PBR masking",
                                            )
                                            .changed()
                                        {
                                            app.manifest.sampling.bleed_threshold = Some(bt);
                                            changed = true;
                                        }
                                        if app.manifest.sampling.bleed_threshold.is_some()
                                            && ui.small_button("Auto").clicked()
                                        {
                                            app.manifest.sampling.bleed_threshold = None;
                                            changed = true;
                                        }
                                    });
                                    ui.end_row();
                                }

                                if let Some(norm_ch) = app
                                    .manifest
                                    .channels
                                    .iter_mut()
                                    .find(|c| c.semantic.is_normal())
                                {
                                    ui.label("Normal Rotation");
                                    ComboBox::from_id_salt("normal_rot_combo")
                                        .selected_text(format!("{:?}", norm_ch.semantic))
                                        .show_ui(ui, |ui| {
                                            for sem in [
                                                ChannelSemanticKind::Normal,
                                                ChannelSemanticKind::NormalDirectX,
                                                ChannelSemanticKind::NormalOpenGl,
                                                ChannelSemanticKind::NormalPreserve,
                                            ] {
                                                changed |= ui
                                                    .selectable_value(
                                                        &mut norm_ch.semantic,
                                                        sem,
                                                        format!("{sem:?}"),
                                                    )
                                                    .changed();
                                            }
                                        });
                                    ui.end_row();
                                }

                                if app.manifest.sampling.alpha_bleed
                                    || app.manifest.sampling.mip_levels > 1
                                {
                                    ui.label("Mask Secondary");
                                    changed |= ui
                                        .checkbox(
                                            &mut app.manifest.sampling.mask_secondary_channels,
                                            "By albedo alpha",
                                        )
                                        .on_hover_text(
                                            "Dilate & mip-weight Normal/ORM/Emissive channels using the primary albedo silhouette",
                                        )
                                        .changed();
                                    ui.end_row();
                                }

                                ui.label("Premultiplied");
                                changed |= ui
                                    .checkbox(
                                        &mut app.manifest.sampling.premultiplied_alpha,
                                        "sRGB * A",
                                    )
                                    .on_hover_text(
                                        "Shader contract: enable ONLY if your renderer blends with ONE, ONE_MINUS_SRC_ALPHA",
                                    )
                                    .changed();
                                ui.end_row();

                                ui.label("Gutter Mode");
                                ComboBox::from_id_salt("gutter_combo")
                                    .selected_text(format!(
                                        "{:?}",
                                        app.manifest.sampling.gutter_mode
                                    ))
                                    .show_ui(ui, |ui| {
                                        for gm in [
                                            GutterModeKind::Clamp,
                                            GutterModeKind::Transparent,
                                            GutterModeKind::Mirror,
                                        ] {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut app.manifest.sampling.gutter_mode,
                                                    gm,
                                                    format!("{gm:?}"),
                                                )
                                                .changed();
                                        }
                                    });
                                ui.end_row();
                            });
                    });

                // 4. Advanced: Output & Build Mode (collapsed by default)
                egui::CollapsingHeader::new("Advanced: Output & Build")
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::Grid::new("output_grid")
                            .num_columns(2)
                            .show(ui, |ui| {
                                if app.manifest.output.texture == TextureFormat::Png {
                                    ui.label("PNG Level");
                                    ComboBox::from_id_salt("png_comp_combo")
                                        .selected_text(format!(
                                            "{:?}",
                                            app.manifest.output.png_compression
                                        ))
                                        .show_ui(ui, |ui| {
                                            for c in [
                                                PngCompression::Fast,
                                                PngCompression::Default,
                                                PngCompression::Best,
                                            ] {
                                                changed |= ui
                                                    .selectable_value(
                                                        &mut app.manifest.output.png_compression,
                                                        c,
                                                        format!("{c:?}"),
                                                    )
                                                    .changed();
                                            }
                                        });
                                    ui.end_row();
                                }

                                if app.manifest.output.texture == TextureFormat::Ktx2 {
                                    ui.label("Texture2DArray");
                                    if ui
                                        .checkbox(
                                            &mut app.manifest.output.texture_array,
                                            "Single KTX2",
                                        )
                                        .on_hover_text(
                                            "Pack all pages into one Texture2DArray file (auto-enables Fixed Size)",
                                        )
                                        .changed()
                                    {
                                        app.manifest.normalize_output_constraints();
                                        changed = true;
                                    }
                                    ui.end_row();

                                    ui.label("GPU Compress");
                                    ComboBox::from_id_salt("gpu_comp_combo")
                                        .selected_text(format!(
                                            "{:?}",
                                            app.manifest.output.compression
                                        ))
                                        .show_ui(ui, |ui| {
                                            for c in [
                                                GpuCompression::None,
                                                GpuCompression::Auto,
                                                GpuCompression::Bc7,
                                                GpuCompression::Bc5,
                                                GpuCompression::Bc4,
                                                GpuCompression::Bc6h,
                                                GpuCompression::Uastc,
                                                GpuCompression::Astc4x4,
                                            ] {
                                                let enabled = app.manifest.can_use_compression(c);
                                                changed |= ui
                                                    .add_enabled(
                                                        enabled,
                                                        egui::Button::selectable(
                                                            app.manifest.output.compression == c,
                                                            format!("{c:?}"),
                                                        ),
                                                    )
                                                    .clicked()
                                                    && {
                                                        let diff =
                                                            app.manifest.output.compression != c;
                                                        app.manifest.output.compression = c;
                                                        diff
                                                    };
                                            }
                                        });
                                    ui.end_row();

                                    if !matches!(
                                        app.manifest.output.compression,
                                        GpuCompression::None
                                            | GpuCompression::Uastc
                                            | GpuCompression::Astc4x4
                                    ) {
                                        ui.label("BCn Effort");
                                        ComboBox::from_id_salt("bc_effort_combo")
                                            .selected_text(format!(
                                                "{:?}",
                                                app.manifest.output.compression_effort
                                            ))
                                            .show_ui(ui, |ui| {
                                                for ef in [
                                                    CompressionEffort::Fast,
                                                    CompressionEffort::Balanced,
                                                    CompressionEffort::Quality,
                                                ] {
                                                    changed |= ui
                                                        .selectable_value(
                                                            &mut app
                                                                .manifest
                                                                .output
                                                                .compression_effort,
                                                            ef,
                                                            format!("{ef:?}"),
                                                        )
                                                        .changed();
                                                }
                                            });
                                        ui.end_row();
                                    }
                                }

                                ui.label("Build Mode");
                                ComboBox::from_id_salt("build_mode_combo")
                                    .selected_text(format!("{:?}", app.manifest.build.mode))
                                    .show_ui(ui, |ui| {
                                        for bm in [BuildMode::Reproducible, BuildMode::Incremental]
                                        {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut app.manifest.build.mode,
                                                    bm,
                                                    format!("{bm:?}"),
                                                )
                                                .changed();
                                        }
                                    });
                                ui.end_row();
                            });

                        ui.separator();
                        ui.label("Metadata Outputs:");
                        let mut has_native = app
                            .manifest
                            .output
                            .metadata
                            .contains(&MetadataFormat::Native);
                        let mut has_binary = app
                            .manifest
                            .output
                            .metadata
                            .contains(&MetadataFormat::Binary);
                        let mut has_rust = app
                            .manifest
                            .output
                            .metadata
                            .contains(&MetadataFormat::Rust);
                        let mut has_tph = app
                            .manifest
                            .output
                            .metadata
                            .contains(&MetadataFormat::TpHash);
                        let mut has_tpa = app
                            .manifest
                            .output
                            .metadata
                            .contains(&MetadataFormat::TpArray);

                        let mut meta_changed = false;
                        meta_changed |= ui.checkbox(&mut has_native, "Native v4 JSON").changed();
                        meta_changed |= ui
                            .checkbox(&mut has_binary, "Compact Binary (.atlas.bin)")
                            .changed();
                        meta_changed |= ui
                            .checkbox(&mut has_rust, "Typed Rust Bindings (.rs)")
                            .changed();
                        let allow_tph = app.manifest.can_use_metadata(MetadataFormat::TpHash);
                        let allow_tpa = app.manifest.can_use_metadata(MetadataFormat::TpArray);
                        meta_changed |= ui
                            .add_enabled(
                                allow_tph,
                                egui::Checkbox::new(&mut has_tph, "TexturePacker JSON Hash"),
                            )
                            .on_disabled_hover_text(
                                "TexturePacker JSON is incompatible with KTX2 Texture2DArray",
                            )
                            .changed();
                        meta_changed |= ui
                            .add_enabled(
                                allow_tpa,
                                egui::Checkbox::new(&mut has_tpa, "TexturePacker JSON Array"),
                            )
                            .on_disabled_hover_text(
                                "TexturePacker JSON is incompatible with KTX2 Texture2DArray",
                            )
                            .changed();

                        if meta_changed {
                            let mut next = Vec::new();
                            if has_native {
                                next.push(MetadataFormat::Native);
                            }
                            if has_binary {
                                next.push(MetadataFormat::Binary);
                            }
                            if has_rust {
                                next.push(MetadataFormat::Rust);
                            }
                            if has_tph {
                                next.push(MetadataFormat::TpHash);
                            }
                            if has_tpa {
                                next.push(MetadataFormat::TpArray);
                            }
                            if next.is_empty() {
                                next.push(MetadataFormat::Native);
                            }
                            app.manifest.output.metadata = next;
                        }
                    });
            });

            if apply_advisor {
                app.apply_advisor_recommendation(&ctx);
            } else if let Some(preset) = preset_to_apply {
                app.apply_preset(&ctx, preset);
            } else if changed {
                app.active_preset = None;
                app.mark_dirty();
            }
        });
}
