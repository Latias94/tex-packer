pub mod config_panel;
pub mod inspector;
pub mod viewport;

use egui::{Color32, RichText};
use tex_packer_pipeline::AtlasPreset;

use crate::app::TexPackerApp;
use crate::worker::JobKind;

pub fn render_top_bar(app: &mut TexPackerApp, root_ui: &mut egui::Ui) {
    let ctx = root_ui.ctx().clone();
    egui::Panel::top("top_menu_bar").show(root_ui, |ui| {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Open Folder...").clicked() {
                    ui.close();
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        app.open_folder(&ctx, folder);
                    }
                }
                if ui.button("Open atlas.toml...").clicked() {
                    ui.close();
                    if let Some(file) = rfd::FileDialog::new()
                        .add_filter("Atlas Manifest", &["toml"])
                        .pick_file()
                    {
                        app.open_manifest(&ctx, file);
                    }
                }
                if ui
                    .add_enabled(app.has_project, egui::Button::new("Save atlas.toml..."))
                    .clicked()
                {
                    ui.close();
                    if let Some(file) = rfd::FileDialog::new()
                        .set_file_name("atlas.toml")
                        .add_filter("Atlas Manifest", &["toml"])
                        .save_file()
                    {
                        app.save_manifest(file);
                    }
                }
                ui.separator();
                if ui
                    .add_enabled(app.has_project, egui::Button::new("Reload Sources"))
                    .clicked()
                {
                    ui.close();
                    app.advisor_report = None;
                    app.trigger_job(&ctx, JobKind::Preview, false);
                }
                if ui
                    .add_enabled(app.has_project, egui::Button::new("Export Atlas..."))
                    .clicked()
                {
                    ui.close();
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        app.manifest.output.dir = dir;
                        // Always re-discover fresh files/sidecars/Aseprite tags on real Export!
                        app.trigger_job(&ctx, JobKind::Export, false);
                    }
                }
                if ui
                    .add_enabled(app.has_project, egui::Button::new("Clear Project"))
                    .clicked()
                {
                    ui.close();
                    app.clear_project();
                }
                ui.separator();
                if ui.button("Exit").clicked() {
                    ui.close();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });

            ui.menu_button("Presets", |ui| {
                for &preset in AtlasPreset::ALL {
                    if ui
                        .button(preset.label())
                        .on_hover_text(preset.contract_summary())
                        .clicked()
                    {
                        ui.close();
                        app.apply_preset(&ctx, preset);
                    }
                }
                ui.separator();
                if ui
                    .add_enabled(
                        app.advisor_report.is_some(),
                        egui::Button::new("Show Asset Advisor"),
                    )
                    .clicked()
                {
                    ui.close();
                    app.show_advisor = true;
                }
            });

            ui.menu_button("Overlays", |ui| {
                ui.checkbox(&mut app.overlays.show_checkerboard, "Checkerboard");
                ui.checkbox(&mut app.overlays.show_content_rects, "Content Bounds");
                ui.checkbox(
                    &mut app.overlays.show_allocation_rects,
                    "Allocation / Gutters",
                );
                ui.checkbox(&mut app.overlays.show_polygons, "Tight Polygons");
                ui.checkbox(
                    &mut app.overlays.highlight_aliases,
                    "Highlight Dedup Aliases",
                );
                ui.checkbox(
                    &mut app.overlays.highlight_page_groups,
                    "Highlight Co-page Groups",
                );
                ui.checkbox(&mut app.overlays.show_pivots, "Pivot Crosshairs");
                ui.checkbox(&mut app.overlays.show_nine_slice, "Nine-Slice Guides");
            });

            ui.separator();

            if ui.button("Open Folder").clicked()
                && let Some(folder) = rfd::FileDialog::new().pick_folder()
            {
                app.open_folder(&ctx, folder);
            }
            if ui
                .add_enabled(app.has_project, egui::Button::new("Export"))
                .clicked()
            {
                // Always re-discover fresh files/sidecars/Aseprite tags on real Export!
                app.trigger_job(&ctx, JobKind::Export, false);
            }

            if let Some(atlas) = &app.atlas {
                ui.separator();
                let num_pages = atlas.pages().len();
                if num_pages > 0 {
                    ui.label("Page:");
                    if ui.button("<").clicked() && app.current_page > 0 {
                        app.current_page -= 1;
                    }
                    ui.label(format!("{}/{}", app.current_page + 1, num_pages));
                    if ui.button(">").clicked() && app.current_page + 1 < num_pages {
                        app.current_page += 1;
                    }
                }

                if atlas.channels().len() > 1 {
                    ui.separator();
                    let ch_label = atlas
                        .channels()
                        .get(app.current_channel)
                        .map(|c| c.name.as_str())
                        .unwrap_or("albedo");
                    egui::ComboBox::from_id_salt("channel_selector")
                        .selected_text(format!("Ch: {ch_label}"))
                        .show_ui(ui, |ui| {
                            for (idx, ch) in atlas.channels().iter().enumerate() {
                                ui.selectable_value(&mut app.current_channel, idx, &ch.name);
                            }
                        });
                }

                let mips = atlas.meta().mip_levels.max(1) as usize;
                if mips > 1 {
                    ui.separator();
                    egui::ComboBox::from_id_salt("mip_selector")
                        .selected_text(format!("Mip {}", app.current_mip))
                        .show_ui(ui, |ui| {
                            for m in 0..mips {
                                ui.selectable_value(&mut app.current_mip, m, format!("Mip {m}"));
                            }
                        });
                }
            }

            ui.separator();
            if ui.button("Fit").clicked() {
                app.fit_requested = true;
            }
            if ui.button("1:1").clicked() {
                app.zoom = 1.0;
                app.pan = egui::Vec2::ZERO;
            }
            ui.label(format!("{:.0}%", app.zoom * 100.0));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if app.jobs.is_busy() {
                    ui.spinner();
                    let label = match app.jobs.busy_kind() {
                        Some(JobKind::Export) => "Exporting...",
                        _ => "Packing...",
                    };
                    ui.label(RichText::new(label).color(Color32::from_rgb(120, 200, 255)));
                } else if app.last_error.is_some() {
                    ui.label(RichText::new("Error").color(Color32::from_rgb(255, 110, 110)));
                } else {
                    ui.label(RichText::new(&app.status_message).weak());
                }
            });
        });
    });

    if let Some(err) = app.last_error.clone() {
        egui::Panel::bottom("error_banner").show(root_ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Error: {err}")).color(Color32::from_rgb(255, 120, 120)),
                );
                if ui.button("Dismiss").clicked() {
                    app.last_error = None;
                }
            });
        });
    }
}
