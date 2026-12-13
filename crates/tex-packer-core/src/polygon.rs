use tex_packer_layout::Rect;

use crate::pixel::PixelView;

/// Controls tight sprite contour extraction for fill-rate reduction and polygon packing.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PolygonOptions {
    /// Maximum number of vertices in the simplified convex hull (`>= 3`, typically `4..=12`).
    pub max_vertices: usize,
    /// Alpha threshold above which a pixel is considered opaque.
    pub alpha_threshold: u8,
}

impl Default for PolygonOptions {
    fn default() -> Self {
        Self {
            max_vertices: 8,
            alpha_threshold: 0,
        }
    }
}

/// Tight conservative bounding polygon extracted in sprite-cropped local coordinates `[0..w, 0..h]`.
///
/// Vertices are stored in counter-clockwise order and guaranteed to enclose all opaque pixels.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct SpritePolygon {
    /// Counter-clockwise vertices in cropped sprite pixel coordinates `(0.0..=crop.w, 0.0..=crop.h)`.
    pub vertices: Vec<[f32; 2]>,
    /// Polygon area in square pixels.
    pub area: f32,
    /// Fraction of cropped bounding-box area saved (`0.0..1.0`, higher means tighter trim).
    pub area_savings: f32,
}

/// Extracts a conservative tight convex hull enclosing all pixels with `alpha > threshold`
/// inside `crop` of `view`. Simplifies the hull down to `opts.max_vertices` by iteratively
/// expanding adjacent edges (guaranteeing no opaque pixel is ever clipped!).
pub fn extract_tight_polygon(
    view: PixelView<'_>,
    crop: Rect,
    opts: PolygonOptions,
) -> Option<SpritePolygon> {
    if crop.is_empty() || !Rect::from_extent(0, 0, view.size()).contains(&crop) {
        return None;
    }
    let max_v = opts.max_vertices.max(3);
    let mut boundary_pts: Vec<[i64; 2]> = Vec::new();

    // Collect the four outer pixel corners of the leftmost and rightmost opaque pixels per row.
    for dy in 0..crop.h {
        let sy = crop.y + dy;
        let mut min_x: Option<u32> = None;
        let mut max_x: Option<u32> = None;
        for dx in 0..crop.w {
            if view.pixel_alpha(crop.x + dx, sy) > opts.alpha_threshold {
                if min_x.is_none() {
                    min_x = Some(dx);
                }
                max_x = Some(dx);
            }
        }
        if let (Some(lx), Some(rx)) = (min_x, max_x) {
            let y0 = dy as i64;
            let y1 = y0 + 1;
            let x0 = lx as i64;
            let x1 = rx as i64 + 1;
            boundary_pts.push([x0, y0]);
            boundary_pts.push([x0, y1]);
            boundary_pts.push([x1, y0]);
            boundary_pts.push([x1, y1]);
        }
    }

    if boundary_pts.len() < 3 {
        // Fallback to exact crop rectangle.
        return Some(rect_polygon(crop.w as f32, crop.h as f32));
    }

    let hull_i64 = convex_hull_ccw(boundary_pts);
    if hull_i64.len() < 3 {
        return Some(rect_polygon(crop.w as f32, crop.h as f32));
    }

    let orig_hull: Vec<[f64; 2]> = hull_i64
        .into_iter()
        .map(|[x, y]| [x as f64, y as f64])
        .collect();
    let mut hull = orig_hull.clone();

    // Conservatively simplify down to `<= max_v` vertices by intersecting adjacent edges outward
    // (minimum added-triangle-area merge) while strictly verifying every original opaque hull vertex
    // stays enclosed and within `[0, crop.w] x [0, crop.h]`.
    let bounds = [crop.w as f64, crop.h as f64];
    while hull.len() > max_v {
        if !reduce_one_edge_conservatively(&mut hull, &orig_hull, bounds) {
            // If no conservative in-bounds merge exists and caller accepts at least a quad (`max_v >= 4`),
            // fall back cleanly to the exact conservative bounding box.
            if max_v >= 4 {
                return Some(rect_polygon(crop.w as f32, crop.h as f32));
            }
            break;
        }
    }

    let bbox_area = (crop.w as f64 * crop.h as f64).max(1.0);
    let area = polygon_area_f64(&hull).clamp(0.0, bbox_area);
    let savings = ((bbox_area - area) / bbox_area).clamp(0.0, 1.0) as f32;

    Some(SpritePolygon {
        vertices: hull
            .into_iter()
            .map(|[x, y]| [x as f32, y as f32])
            .collect(),
        area: area as f32,
        area_savings: savings,
    })
}

fn rect_polygon(w: f32, h: f32) -> SpritePolygon {
    SpritePolygon {
        vertices: vec![[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]],
        area: w * h,
        area_savings: 0.0,
    }
}

/// Andrew's monotone chain producing a strictly convex counter-clockwise hull.
fn convex_hull_ccw(mut pts: Vec<[i64; 2]>) -> Vec<[i64; 2]> {
    pts.sort_unstable();
    pts.dedup();
    if pts.len() < 3 {
        return pts;
    }

    let mut lower: Vec<[i64; 2]> = Vec::new();
    for &p in &pts {
        while lower.len() >= 2 && cross_i64(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0
        {
            lower.pop();
        }
        lower.push(p);
    }

    let mut upper: Vec<[i64; 2]> = Vec::new();
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross_i64(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0
        {
            upper.pop();
        }
        upper.push(p);
    }

    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

#[inline]
fn cross_i64(o: [i64; 2], a: [i64; 2], b: [i64; 2]) -> i128 {
    (a[0] - o[0]) as i128 * (b[1] - o[1]) as i128 - (a[1] - o[1]) as i128 * (b[0] - o[0]) as i128
}

/// Replaces edge `(v_i, v_{i+1})` with the outward intersection of its two adjacent edges
/// `(v_{i-1} -> v_i)` and `(v_{i+2} -> v_{i+1})`, rejecting any candidate that escapes `[0..bounds]`
/// or fails to strictly enclose every original hull vertex (preventing inward clipping).
fn reduce_one_edge_conservatively(
    hull: &mut Vec<[f64; 2]>,
    orig_hull: &[[f64; 2]],
    bounds: [f64; 2],
) -> bool {
    let n = hull.len();
    if n <= 3 {
        return false;
    }
    let mut best: Option<(f64, usize, [f64; 2])> = None;

    for i in 0..n {
        let prev = hull[(i + n - 1) % n];
        let a = hull[i];
        let b = hull[(i + 1) % n];
        let next = hull[(i + 2) % n];

        let d1 = [a[0] - prev[0], a[1] - prev[1]];
        let d2 = [b[0] - next[0], b[1] - next[1]];
        let denom = d1[0] * d2[1] - d1[1] * d2[0];
        if denom.abs() < 1e-9 {
            continue;
        }
        // Solve a + t * d1 = b + u * d2 with t >= 0, u >= 0 (outward extension).
        let diff = [b[0] - a[0], b[1] - a[1]];
        let t = (diff[0] * d2[1] - diff[1] * d2[0]) / denom;
        let u = (diff[0] * d1[1] - diff[1] * d1[0]) / denom;
        if t < -1e-6 || u < -1e-6 {
            continue;
        }
        let p = [a[0] + t * d1[0], a[1] + t * d1[1]];
        // Strictly reject out-of-bounds intersections instead of clamping inward (clamping can clip pixels!).
        let eps = 1e-6;
        if p[0] < -eps || p[1] < -eps || p[0] > bounds[0] + eps || p[1] > bounds[1] + eps {
            continue;
        }
        let cand = [p[0].clamp(0.0, bounds[0]), p[1].clamp(0.0, bounds[1])];
        // Verify candidate edges `(prev -> cand)` and `(cand -> next)` keep ALL original hull vertices
        // on the interior (CCW left) side!
        if !all_points_on_left(orig_hull, prev, cand) || !all_points_on_left(orig_hull, cand, next)
        {
            continue;
        }
        let tri_area =
            0.5 * ((b[0] - a[0]) * (cand[1] - a[1]) - (b[1] - a[1]) * (cand[0] - a[0])).abs();
        if best.is_none_or(|(ba, ..)| tri_area < ba) {
            best = Some((tri_area, i, cand));
        }
    }

    let Some((_, i, new_pt)) = best else {
        return false;
    };
    let j = (i + 1) % n;
    hull[i] = new_pt;
    hull.remove(j);
    true
}

fn all_points_on_left(pts: &[[f64; 2]], a: [f64; 2], b: [f64; 2]) -> bool {
    let abx = b[0] - a[0];
    let aby = b[1] - a[1];
    pts.iter()
        .all(|&p| abx * (p[1] - a[1]) - aby * (p[0] - a[0]) >= -1e-4)
}

fn polygon_area_f64(pts: &[[f64; 2]]) -> f64 {
    if pts.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        sum += a[0] * b[1] - b[0] * a[1];
    }
    0.5 * sum.abs()
}

/// Opt-in irregular 2D polygon nesting backed by `jagua-rs` (`--features polygon-jagua`).
#[cfg(feature = "polygon-jagua")]
pub mod jagua {
    use jagua_rs::collision_detection::CDEConfig;
    use jagua_rs::collision_detection::hazards::filter::NoFilter;
    use jagua_rs::entities::Layout;
    use jagua_rs::geometry::DTransformation;
    use jagua_rs::geometry::fail_fast::SPSurrogateConfig;
    use jagua_rs::geometry::geo_traits::Transformable;
    use jagua_rs::io::export::int_to_ext_transformation;
    use jagua_rs::io::ext_repr::{
        ExtContainer, ExtItem, ExtOrientation, ExtRotation, ExtSPolygon, ExtShape,
    };
    use jagua_rs::io::import::Importer;
    use tex_packer_layout::Extent;

    use crate::error::{Result, TexPackerError};
    use crate::polygon::SpritePolygon;

    /// One polygon placement computed by the `jagua-rs` collision detection engine.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct JaguaPlacement {
        pub item_id: u32,
        pub page_index: u32,
        /// Translation `(x, y)` in container coordinates.
        pub translation: [f32; 2],
        /// Counter-clockwise rotation angle in radians.
        pub rotation_radians: f32,
    }

    /// Input polygon item for `jagua-rs` irregular nesting.
    #[derive(Debug, Clone)]
    pub struct JaguaPolygonItem {
        pub id: u32,
        pub polygon: SpritePolygon,
        /// Discrete allowed rotation angles in degrees (e.g. `[0.0, 90.0, 180.0, 270.0]`).
        pub allowed_angles_deg: Vec<f32>,
    }

    /// Packs arbitrary simple polygons into rectangular atlas pages using `jagua-rs 2.0`'s
    /// exact Collision Detection Engine (`CDEngine`), guaranteeing zero polygon overlap.
    pub fn pack_polygons_jagua(
        items: &[JaguaPolygonItem],
        page_size: Extent,
        grid_step: f32,
    ) -> Result<Vec<JaguaPlacement>> {
        if items.is_empty() {
            return Err(TexPackerError::EmptyInput);
        }
        let step = grid_step.max(1.0);
        let importer = Importer::new(
            CDEConfig {
                item_surrogate_config: SPSurrogateConfig::none(),
            },
            None,
            None,
        );

        let container_proto = ExtContainer {
            id: 0,
            shape: ExtShape::Rectangle {
                x_min: 0.0,
                y_min: 0.0,
                width: page_size.width() as f32,
                height: page_size.height() as f32,
            },
            zones: vec![],
        };

        // Import and sort items descending by polygon area for tight nesting.
        let mut imported = Vec::with_capacity(items.len());
        for (idx, it) in items.iter().enumerate() {
            let pts: Vec<(f32, f32)> = it.polygon.vertices.iter().map(|&[x, y]| (x, y)).collect();
            let angles = if it.allowed_angles_deg.is_empty() {
                vec![0.0]
            } else {
                it.allowed_angles_deg.clone()
            };
            let angles_rad: Vec<f32> = angles.iter().map(|d| d.to_radians()).collect();
            let ext_item = ExtItem {
                id: it.id as u64,
                shape: ExtShape::SimplePolygon(ExtSPolygon(pts)),
                orientation: ExtOrientation {
                    rotation: ExtRotation::Discrete { angles },
                    reflection_axes: vec![],
                },
                min_quality: None,
            };
            let jagua_item = importer.import_item(&ext_item, idx).map_err(|e| {
                TexPackerError::InvalidPolygon {
                    reason: format!("jagua import item {}: {e}", it.id),
                }
            })?;
            imported.push((it.id, it.polygon.area, angles_rad, jagua_item));
        }
        imported.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut pages: Vec<Layout> = Vec::new();
        let mut placements: Vec<JaguaPlacement> = Vec::with_capacity(imported.len());
        let pw = page_size.width() as f32;
        let ph = page_size.height() as f32;

        for (item_id, _, angles_rad, jagua_item) in &imported {
            let mut placed = None;

            // Try existing pages first, then open a new page.
            for (page_idx, layout) in pages.iter_mut().enumerate() {
                if let Some((tx, ty, rad)) =
                    find_pose_in_layout(layout, jagua_item, angles_rad, pw, ph, step)
                {
                    let int_transf = DTransformation::new(rad, (tx, ty));
                    layout.place_item(jagua_item, int_transf);
                    // Convert jagua's centroid-centered internal transform back to caller's external vertex coordinates!
                    let ext_transf = int_to_ext_transformation(
                        &int_transf,
                        &jagua_item.shape_orig().pre_transform,
                    );
                    let (etx, ety) = ext_transf.translation();
                    placed = Some(JaguaPlacement {
                        item_id: *item_id,
                        page_index: page_idx as u32,
                        translation: [etx, ety],
                        rotation_radians: ext_transf.rotation(),
                    });
                    break;
                }
            }

            if placed.is_none() {
                let container = importer.import_container(&container_proto).map_err(|e| {
                    TexPackerError::InvalidPolygon {
                        reason: format!("jagua import container: {e}"),
                    }
                })?;
                let mut layout = Layout::new(container);
                let Some((tx, ty, rad)) =
                    find_pose_in_layout(&layout, jagua_item, angles_rad, pw, ph, step)
                else {
                    return Err(TexPackerError::InvalidPolygon {
                        reason: format!(
                            "polygon item {item_id} could not fit inside {}x{} page",
                            page_size.width(),
                            page_size.height()
                        ),
                    });
                };
                let int_transf = DTransformation::new(rad, (tx, ty));
                layout.place_item(jagua_item, int_transf);
                let ext_transf =
                    int_to_ext_transformation(&int_transf, &jagua_item.shape_orig().pre_transform);
                let (etx, ety) = ext_transf.translation();
                let page_idx = pages.len() as u32;
                pages.push(layout);
                placed = Some(JaguaPlacement {
                    item_id: *item_id,
                    page_index: page_idx,
                    translation: [etx, ety],
                    rotation_radians: ext_transf.rotation(),
                });
            }

            placements.push(placed.expect("placed"));
        }

        debug_assert!(pages.iter().all(Layout::is_collision_free));
        Ok(placements)
    }

    fn find_pose_in_layout(
        layout: &Layout,
        item: &jagua_rs::entities::Item,
        angles: &[f32],
        pw: f32,
        ph: f32,
        step: f32,
    ) -> Option<(f32, f32, f32)> {
        let cde = layout.cde();

        // Bottom-left grid search over feasible polygon bounding positions.
        let mut best: Option<((i64, i64), f32, f32, f32)> = None;
        for &rad in angles {
            let rotated_shape = item
                .shape_cd()
                .transform_clone(&DTransformation::new(rad, (0.0, 0.0)).compose());
            let bbox = rotated_shape.bbox();
            let min_tx = -bbox.x_min;
            let max_tx = pw - bbox.x_max;
            let min_ty = -bbox.y_min;
            let max_ty = ph - bbox.y_max;
            if min_tx > max_tx || min_ty > max_ty {
                continue;
            }

            let mut ty = min_ty;
            while ty <= max_ty + 1e-4 {
                let mut tx = min_tx;
                while tx <= max_tx + 1e-4 {
                    let pose = DTransformation::new(rad, (tx, ty));
                    let cand = item.shape_cd().transform_clone(&pose.compose());
                    if !cde.detect_poly_collision(&cand, &NoFilter) {
                        let score = ((ty * 100.0) as i64, (tx * 100.0) as i64);
                        if best.is_none_or(|(bs, ..)| score < bs) {
                            best = Some((score, tx, ty, rad));
                        }
                        break; // Leftmost feasible x on this row found
                    }
                    tx += step;
                }
                if best.is_some() {
                    break; // Lowest feasible y for this angle found
                }
                ty += step;
            }
        }
        best.map(|(_, tx, ty, rad)| (tx, ty, rad))
    }
}
