use egui::{CentralPanel, Color32, Pos2, Rect as EguiRect, Sense, Stroke, StrokeKind, Vec2};
use tex_packer_core::Orientation;

use crate::app::TexPackerApp;

pub fn render_viewport(app: &mut TexPackerApp, root_ui: &mut egui::Ui) {
    let ctx = root_ui.ctx().clone();
    CentralPanel::default().show(root_ui, |ui| {
        let avail = ui.available_rect_before_wrap();
        let response = ui.allocate_rect(avail, Sense::click_and_drag());

        // Cheap Arc clone (zero deep copy of Atlas!).
        let Some(atlas) = app.atlas.clone() else {
            ui.painter().text(
                avail.center(),
                egui::Align2::CENTER_CENTER,
                "Open a folder or atlas.toml to inspect your texture atlas",
                egui::FontId::proportional(16.0),
                Color32::from_gray(150),
            );
            return;
        };
        let aliases_map = app.region_aliases.clone();
        let groups_map = app.region_page_groups.clone();

        let Some(page) = atlas.pages().get(app.current_page).cloned() else {
            return;
        };
        let page_index = page.index;
        let ch_index = app.current_channel;
        let mip_level = app.current_mip;

        let Some(tex) = app.get_or_upload_page_texture(&ctx, page_index, ch_index, mip_level)
        else {
            return;
        };

        let (mip_w, mip_h) = app
            .mip_dimensions(page_index, ch_index, mip_level)
            .unwrap_or((page.size.width(), page.size.height()));
        let page_w = mip_w.max(1) as f32;
        let page_h = mip_h.max(1) as f32;
        let mip_scale = (1u32 << mip_level) as f32;

        // Handle fit-to-view request.
        if app.fit_requested {
            let margin = 32.0;
            let zx = ((avail.width() - margin).max(16.0)) / page_w;
            let zy = ((avail.height() - margin).max(16.0)) / page_h;
            app.zoom = zx.min(zy).clamp(0.05, 32.0);
            app.pan = Vec2::ZERO;
            app.fit_requested = false;
        }

        // Pan & zoom controls.
        if response.dragged() {
            app.pan += response.drag_delta();
        }
        if response.hovered() {
            let scroll = ctx.input(|i| i.smooth_scroll_delta.y);
            if scroll.abs() > 0.01 {
                let factor = (1.0 + scroll * 0.002).clamp(0.5, 2.0);
                let prev_zoom = app.zoom;
                app.zoom = (app.zoom * factor).clamp(0.05, 64.0);
                if let Some(pointer) = response.hover_pos() {
                    let center = avail.center() + app.pan;
                    let rel = pointer - center;
                    let ratio = app.zoom / prev_zoom;
                    app.pan -= rel * (ratio - 1.0);
                }
            }
        }

        let draw_size = Vec2::new(page_w * app.zoom, page_h * app.zoom);
        let top_left = avail.center() + app.pan - draw_size * 0.5;
        let page_rect = EguiRect::from_min_size(top_left, draw_size);

        let painter = ui.painter_at(avail);

        // O(1) GPU tiled checkerboard quad (zero per-tile quad loop!).
        if app.overlays.show_checkerboard {
            let checker_id = app.ensure_checker_texture(&ctx).id();
            let tile_px = 16.0;
            let uv_max_x = (page_rect.width() / tile_px).max(1.0);
            let uv_max_y = (page_rect.height() / tile_px).max(1.0);
            painter.image(
                checker_id,
                page_rect,
                EguiRect::from_min_max(Pos2::ZERO, Pos2::new(uv_max_x, uv_max_y)),
                Color32::WHITE,
            );
        }

        // Draw packed atlas texture.
        painter.image(
            tex.id(),
            page_rect,
            EguiRect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );

        // Outer page border outline.
        painter.rect_stroke(
            page_rect,
            0.0,
            Stroke::new(1.5, Color32::from_rgb(130, 130, 145)),
            StrokeKind::Outside,
        );

        let to_screen_px = |px: u32, py: u32| -> Pos2 {
            Pos2::new(
                top_left.x + (px >> mip_level) as f32 * app.zoom,
                top_left.y + (py >> mip_level) as f32 * app.zoom,
            )
        };
        let to_screen_f = |px: f32, py: f32| -> Pos2 {
            Pos2::new(
                top_left.x + (px / mip_scale) * app.zoom,
                top_left.y + (py / mip_scale) * app.zoom,
            )
        };

        // Click hit-test against regions on this page.
        if response.clicked()
            && let Some(click_pos) = response.interact_pointer_pos()
        {
            let mut hit = None;
            for r_idx in page.region_range() {
                let reg = atlas.regions()[r_idx];
                let r_min = to_screen_px(reg.content.x, reg.content.y);
                let rw = (reg.content.w >> mip_level).max(1) as f32;
                let rh = (reg.content.h >> mip_level).max(1) as f32;
                let r_max = Pos2::new(r_min.x + rw * app.zoom, r_min.y + rh * app.zoom);
                if EguiRect::from_min_max(r_min, r_max).contains(click_pos) {
                    hit = Some(r_idx);
                    break;
                }
            }
            app.selected_region = hit;
            app.selected_sprite_key = hit.and_then(|ri| {
                aliases_map
                    .get(ri)
                    .and_then(|v| v.first())
                    .map(|&si| atlas.sprite_infos()[si].key().to_string())
            });
        }

        // Diagnostic Overlays (O(1) alias lookup via precomputed `aliases_map`).
        for r_idx in page.region_range() {
            let reg = atlas.regions()[r_idx];
            let is_selected = app.selected_region == Some(r_idx);
            let alias_slice = aliases_map.get(r_idx).map(Vec::as_slice).unwrap_or(&[]);
            let alias_count = alias_slice.len();

            if app.overlays.show_allocation_rects {
                let a_min = to_screen_px(reg.allocation.x, reg.allocation.y);
                let aw = (reg.allocation.w >> mip_level).max(1) as f32;
                let ah = (reg.allocation.h >> mip_level).max(1) as f32;
                let a_max = Pos2::new(a_min.x + aw * app.zoom, a_min.y + ah * app.zoom);
                painter.rect_stroke(
                    EguiRect::from_min_max(a_min, a_max),
                    0.0,
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(240, 180, 50, 150)),
                    StrokeKind::Inside,
                );
            }

            if app.overlays.show_content_rects || is_selected {
                let c_min = to_screen_px(reg.content.x, reg.content.y);
                let cw = (reg.content.w >> mip_level).max(1) as f32;
                let ch = (reg.content.h >> mip_level).max(1) as f32;
                let c_max = Pos2::new(c_min.x + cw * app.zoom, c_min.y + ch * app.zoom);
                let c_rect = EguiRect::from_min_max(c_min, c_max);
                let color = if is_selected {
                    Color32::from_rgb(255, 220, 60)
                } else if app.overlays.highlight_aliases && alias_count > 1 {
                    Color32::from_rgb(190, 120, 255)
                } else if app.overlays.highlight_page_groups
                    && let Some(Some(pg)) = groups_map.get(r_idx)
                {
                    page_group_color(*pg)
                } else {
                    Color32::from_rgba_unmultiplied(60, 220, 190, 185)
                };
                let width = if is_selected { 2.5 } else { 1.0 };
                painter.rect_stroke(c_rect, 0.0, Stroke::new(width, color), StrokeKind::Inside);
                if is_selected {
                    painter.rect_filled(
                        c_rect,
                        0.0,
                        Color32::from_rgba_unmultiplied(255, 220, 60, 35),
                    );
                }
            }

            // Prefer the explicitly selected logical alias when inspecting deduplicated regions!
            let display_si = app
                .selected_sprite_key
                .as_deref()
                .and_then(|sel_key| {
                    alias_slice
                        .iter()
                        .copied()
                        .find(|&si| atlas.sprite_infos()[si].key() == sel_key)
                })
                .or_else(|| alias_slice.first().copied());
            if let Some(first_si) = display_si {
                let info = &atlas.sprite_infos()[first_si];
                let crop = info.source.crop;
                let crop_h = crop.h as f32;
                let map_local = |lx: f32, ly: f32| -> Pos2 {
                    let (ax, ay) = match reg.orientation {
                        Orientation::Upright => (lx, ly),
                        Orientation::Rotated90Cw => (crop_h - ly, lx),
                    };
                    to_screen_f(reg.content.x as f32 + ax, reg.content.y as f32 + ay)
                };

                if app.overlays.show_polygons
                    && let Some(poly) = info.polygon.as_ref()
                    && poly.vertices.len() >= 3
                {
                    let pts: Vec<Pos2> = poly
                        .vertices
                        .iter()
                        .map(|&[vx, vy]| map_local(vx, vy))
                        .collect();
                    painter.add(egui::Shape::closed_line(
                        pts,
                        Stroke::new(1.5, Color32::from_rgb(220, 110, 255)),
                    ));
                }

                if app.overlays.show_nine_slice
                    && let Some([l, t, r, b]) = info.nine_slice
                {
                    let orig_w = info.source.original.width();
                    let orig_h = info.source.original.height();
                    let trim_l = crop.x;
                    let trim_t = crop.y;
                    let trim_r = orig_w.saturating_sub(crop.x.saturating_add(crop.w));
                    let trim_b = orig_h.saturating_sub(crop.y.saturating_add(crop.h));
                    let nl = l.saturating_sub(trim_l).min(crop.w) as f32;
                    let nr =
                        (crop.w.saturating_sub(r.saturating_sub(trim_r))).max(nl as u32) as f32;
                    let nt = t.saturating_sub(trim_t).min(crop.h) as f32;
                    let nb =
                        (crop.h.saturating_sub(b.saturating_sub(trim_b))).max(nt as u32) as f32;
                    let cw = crop.w as f32;
                    let ch = crop.h as f32;
                    let stroke =
                        Stroke::new(1.0, Color32::from_rgba_unmultiplied(110, 210, 255, 200));
                    painter.line_segment([map_local(nl, 0.0), map_local(nl, ch)], stroke);
                    painter.line_segment([map_local(nr, 0.0), map_local(nr, ch)], stroke);
                    painter.line_segment([map_local(0.0, nt), map_local(cw, nt)], stroke);
                    painter.line_segment([map_local(0.0, nb), map_local(cw, nb)], stroke);
                }

                if app.overlays.show_pivots
                    && let Some([px, py]) = info.pivot
                {
                    let lx = px * info.source.original.width() as f32 - crop.x as f32;
                    let ly = py * info.source.original.height() as f32 - crop.y as f32;
                    let center = map_local(lx, ly);
                    let r = 5.0;
                    let stroke = Stroke::new(1.5, Color32::from_rgb(255, 110, 80));
                    painter.line_segment(
                        [
                            Pos2::new(center.x - r, center.y),
                            Pos2::new(center.x + r, center.y),
                        ],
                        stroke,
                    );
                    painter.line_segment(
                        [
                            Pos2::new(center.x, center.y - r),
                            Pos2::new(center.x, center.y + r),
                        ],
                        stroke,
                    );
                    painter.circle_stroke(center, 2.5, stroke);
                }
            }
        }
    });
}

fn page_group_color(group_id: u32) -> Color32 {
    const PALETTE: [Color32; 8] = [
        Color32::from_rgb(80, 220, 140),
        Color32::from_rgb(255, 165, 70),
        Color32::from_rgb(90, 185, 255),
        Color32::from_rgb(255, 110, 165),
        Color32::from_rgb(175, 235, 75),
        Color32::from_rgb(245, 210, 85),
        Color32::from_rgb(120, 240, 230),
        Color32::from_rgb(255, 130, 95),
    ];
    PALETTE[(group_id as usize) % PALETTE.len()]
}
