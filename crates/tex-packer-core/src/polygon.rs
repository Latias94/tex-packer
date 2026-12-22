//! Convex outlines in unrotated crop-local pixels. Use [`extract_tight_polygon`] to
//! build geometry for [`crate::SpriteView::polygon_mesh`]. The optional `polygon-jagua`
//! feature also supports packing polygon shapes directly.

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
    /// Optional outward safety inflation in pixels (e.g. `0.5` to guard bilinear edge filtering),
    /// clipped cleanly back to `[0..crop.w, 0..crop.h]`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub inflate_px: f32,
}

impl Default for PolygonOptions {
    fn default() -> Self {
        Self {
            max_vertices: 8,
            alpha_threshold: 0,
            inflate_px: 0.0,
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
/// Returns `None` for an empty or out-of-bounds crop. If no pixels pass the
/// threshold, the full crop rectangle serves as the fallback hull.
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
            if view.alpha_exceeds_threshold(crop.x + dx, sy, opts.alpha_threshold) {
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
    let mut enclose_hull = orig_hull.clone();
    let bounds = [crop.w as f64, crop.h as f64];

    // Optional outward safety inflation (e.g. +0.5px for bilinear filtering) clipped to crop bounds.
    if opts.inflate_px.is_finite() && opts.inflate_px > 0.0 {
        let inflated = inflate_convex_polygon(&enclose_hull, opts.inflate_px as f64);
        let clipped = clip_convex_to_rect(&inflated, bounds);
        if clipped.len() >= 3 {
            enclose_hull = clipped;
        }
    }

    let mut hull = enclose_hull.clone();

    // Conservatively simplify down to `<= max_v` vertices by intersecting adjacent edges outward
    // (minimum added-triangle-area merge) while strictly verifying every original/inflated hull
    // vertex stays enclosed and within `[0, crop.w] x [0, crop.h]`.
    // When an edge merge intersects slightly outside crop bounds, clip against the crop rectangle
    // instead of abandoning the entire contour for a full rectangle.
    let mut step_budget = hull.len().saturating_mul(2).max(16);
    while hull.len() > max_v && step_budget > 0 {
        step_budget -= 1;
        if reduce_one_edge_conservatively(&mut hull, &enclose_hull, bounds) {
            continue;
        }
        if reduce_one_edge_clipped(&mut hull, &enclose_hull, bounds) {
            continue;
        }
        if max_v >= 4 {
            return Some(rect_polygon(crop.w as f32, crop.h as f32));
        }
        break;
    }

    if hull.len() > max_v && max_v >= 4 {
        return Some(rect_polygon(crop.w as f32, crop.h as f32));
    }

    // Finalize at f32 precision: eliminate any vertices that collapsed together under f64->f32
    // rounding, re-verify convexity and full containment of the original opaque hull, and fall
    // back cleanly to the exact crop rectangle if rounding made the contour degenerate.
    let f32_verts = clean_convex_vertices_f32(
        hull.into_iter()
            .map(|[x, y]| [x as f32, y as f32])
            .collect(),
    );
    let f32_as_f64: Vec<[f64; 2]> = f32_verts
        .iter()
        .map(|&[x, y]| [x as f64, y as f64])
        .collect();
    let bbox_area = (crop.w as f64 * crop.h as f64).max(1.0);
    let area = polygon_area_f64(&f32_as_f64).clamp(0.0, bbox_area);

    if f32_verts.len() < 3
        || area <= 1e-4
        || !is_strictly_ccw_convex(&f32_as_f64)
        || !convex_encloses(&f32_as_f64, &orig_hull)
    {
        return Some(rect_polygon(crop.w as f32, crop.h as f32));
    }

    let savings = ((bbox_area - area) / bbox_area).clamp(0.0, 1.0) as f32;

    Some(SpritePolygon {
        vertices: f32_verts,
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

/// Checks that every vertex of `inner` lies on or inside the convex CCW polygon `outer`.
fn convex_encloses(outer: &[[f64; 2]], inner: &[[f64; 2]]) -> bool {
    if outer.len() < 3 {
        return false;
    }
    for i in 0..outer.len() {
        let a = outer[i];
        let b = outer[(i + 1) % outer.len()];
        if !all_points_on_left(inner, a, b) {
            return false;
        }
    }
    true
}

/// Parallel outward half-plane inflation of a CCW convex polygon by `inflate_px`.
fn inflate_convex_polygon(hull: &[[f64; 2]], inflate_px: f64) -> Vec<[f64; 2]> {
    let n = hull.len();
    if n < 3 || inflate_px <= 0.0 {
        return hull.to_vec();
    }
    // Precompute shifted edge lines: `(point_on_line, unit_dir, outward_normal)`.
    let mut lines: Vec<([f64; 2], [f64; 2], [f64; 2])> = Vec::with_capacity(n);
    for i in 0..n {
        let a = hull[i];
        let b = hull[(i + 1) % n];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-9 {
            continue;
        }
        let dir = [dx / len, dy / len];
        let norm = [dy / len, -dx / len]; // right-hand outward normal for CCW
        let pt = [a[0] + norm[0] * inflate_px, a[1] + norm[1] * inflate_px];
        lines.push((pt, dir, norm));
    }
    let m = lines.len();
    if m < 3 {
        return hull.to_vec();
    }
    let max_miter_sq = (inflate_px * 4.0) * (inflate_px * 4.0);
    let mut out = Vec::with_capacity(m);
    for i in 0..m {
        let (p1, d1, n1) = lines[(i + m - 1) % m];
        let (p2, d2, n2) = lines[i];
        let denom = d1[0] * d2[1] - d1[1] * d2[0];
        let v = hull[i.min(n - 1)];
        if denom.abs() > 1e-6 {
            let diff = [p2[0] - p1[0], p2[1] - p1[1]];
            let t = (diff[0] * d2[1] - diff[1] * d2[0]) / denom;
            let cand = [p1[0] + t * d1[0], p1[1] + t * d1[1]];
            let dist_sq = (cand[0] - v[0]).powi(2) + (cand[1] - v[1]).powi(2);
            if dist_sq <= max_miter_sq {
                out.push(cand);
                continue;
            }
        }
        // Fallback bevel for near-parallel or ultra-acute corners (prevents miter spikes).
        out.push([v[0] + n1[0] * inflate_px, v[1] + n1[1] * inflate_px]);
        out.push([v[0] + n2[0] * inflate_px, v[1] + n2[1] * inflate_px]);
    }
    clean_convex_vertices(out)
}

/// Sutherland–Hodgman convex clipping against `[0, bounds[0]] × [0, bounds[1]]`.
fn clip_convex_to_rect(poly: &[[f64; 2]], bounds: [f64; 2]) -> Vec<[f64; 2]> {
    let mut pts = poly.to_vec();
    // 4 half-planes in order: x >= 0, x <= w, y >= 0, y <= h.
    pts = clip_half_plane(&pts, |p| p[0] >= 0.0, |a, b| intersect_x(a, b, 0.0));
    pts = clip_half_plane(
        &pts,
        |p| p[0] <= bounds[0],
        |a, b| intersect_x(a, b, bounds[0]),
    );
    pts = clip_half_plane(&pts, |p| p[1] >= 0.0, |a, b| intersect_y(a, b, 0.0));
    pts = clip_half_plane(
        &pts,
        |p| p[1] <= bounds[1],
        |a, b| intersect_y(a, b, bounds[1]),
    );
    for p in &mut pts {
        p[0] = p[0].clamp(0.0, bounds[0]);
        p[1] = p[1].clamp(0.0, bounds[1]);
    }
    clean_convex_vertices(pts)
}

fn clip_half_plane(
    pts: &[[f64; 2]],
    inside: impl Fn([f64; 2]) -> bool,
    intersect: impl Fn([f64; 2], [f64; 2]) -> [f64; 2],
) -> Vec<[f64; 2]> {
    if pts.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(pts.len() + 1);
    let mut prev = *pts.last().expect("non-empty");
    let mut prev_in = inside(prev);
    for &cur in pts {
        let cur_in = inside(cur);
        if cur_in {
            if !prev_in {
                out.push(intersect(prev, cur));
            }
            out.push(cur);
        } else if prev_in {
            out.push(intersect(prev, cur));
        }
        prev = cur;
        prev_in = cur_in;
    }
    out
}

#[inline]
fn intersect_x(a: [f64; 2], b: [f64; 2], x: f64) -> [f64; 2] {
    let dx = b[0] - a[0];
    if dx.abs() < 1e-12 {
        [x, a[1]]
    } else {
        let t = ((x - a[0]) / dx).clamp(0.0, 1.0);
        [x, a[1] + t * (b[1] - a[1])]
    }
}

#[inline]
fn intersect_y(a: [f64; 2], b: [f64; 2], y: f64) -> [f64; 2] {
    let dy = b[1] - a[1];
    if dy.abs() < 1e-12 {
        [a[0], y]
    } else {
        let t = ((y - a[1]) / dy).clamp(0.0, 1.0);
        [a[0] + t * (b[0] - a[0]), y]
    }
}

/// Removes near-duplicate and collinear vertices from a CCW convex polygon.
fn clean_convex_vertices(pts: Vec<[f64; 2]>) -> Vec<[f64; 2]> {
    let mut dedup: Vec<[f64; 2]> = Vec::with_capacity(pts.len());
    for p in pts {
        if let Some(&last) = dedup.last()
            && (p[0] - last[0]).abs() < 1e-6
            && (p[1] - last[1]).abs() < 1e-6
        {
            continue;
        }
        dedup.push(p);
    }
    if dedup.len() >= 2 {
        let first = dedup[0];
        if let Some(&last) = dedup.last()
            && (first[0] - last[0]).abs() < 1e-6
            && (first[1] - last[1]).abs() < 1e-6
        {
            dedup.pop();
        }
    }
    let mut changed = true;
    while changed && dedup.len() > 3 {
        changed = false;
        let n = dedup.len();
        for i in 0..n {
            let prev = dedup[(i + n - 1) % n];
            let cur = dedup[i];
            let next = dedup[(i + 1) % n];
            let cross =
                (cur[0] - prev[0]) * (next[1] - cur[1]) - (cur[1] - prev[1]) * (next[0] - cur[0]);
            if cross.abs() < 1e-6 {
                dedup.remove(i);
                changed = true;
                break;
            }
        }
    }
    dedup
}

/// Removes exact/near-duplicate and collinear vertices at final `f32` precision so downstream
/// GPU mesh triangulation never sees zero-length edges or degenerate triangles.
fn clean_convex_vertices_f32(pts: Vec<[f32; 2]>) -> Vec<[f32; 2]> {
    let mut dedup: Vec<[f32; 2]> = Vec::with_capacity(pts.len());
    for p in pts {
        if !p[0].is_finite() || !p[1].is_finite() {
            continue;
        }
        if let Some(&last) = dedup.last()
            && (p[0] - last[0]).abs() <= 1e-5
            && (p[1] - last[1]).abs() <= 1e-5
        {
            continue;
        }
        dedup.push(p);
    }
    if dedup.len() >= 2 {
        let first = dedup[0];
        if let Some(&last) = dedup.last()
            && (first[0] - last[0]).abs() <= 1e-5
            && (first[1] - last[1]).abs() <= 1e-5
        {
            dedup.pop();
        }
    }
    let mut changed = true;
    while changed && dedup.len() > 3 {
        changed = false;
        let n = dedup.len();
        for i in 0..n {
            let prev = dedup[(i + n - 1) % n];
            let cur = dedup[i];
            let next = dedup[(i + 1) % n];
            let cross = (cur[0] as f64 - prev[0] as f64) * (next[1] as f64 - cur[1] as f64)
                - (cur[1] as f64 - prev[1] as f64) * (next[0] as f64 - cur[0] as f64);
            if cross.abs() <= 1e-5 {
                dedup.remove(i);
                changed = true;
                break;
            }
        }
    }
    dedup
}

fn is_strictly_ccw_convex(pts: &[[f64; 2]]) -> bool {
    let n = pts.len();
    if n < 3 {
        return false;
    }
    for i in 0..n {
        let prev = pts[(i + n - 1) % n];
        let cur = pts[i];
        let next = pts[(i + 1) % n];
        let cross =
            (cur[0] - prev[0]) * (next[1] - cur[1]) - (cur[1] - prev[1]) * (next[0] - cur[0]);
        if cross <= 1e-7 {
            return false;
        }
    }
    true
}

/// Fallback conservative edge merge that allows an out-of-bounds outward intersection and clips
/// the resulting convex hull back into `[0, bounds[0]] × [0, bounds[1]]`, accepting only merges
/// that strictly reduce vertex count while enclosing every vertex of `enclose_hull`.
fn reduce_one_edge_clipped(
    hull: &mut Vec<[f64; 2]>,
    enclose_hull: &[[f64; 2]],
    bounds: [f64; 2],
) -> bool {
    let n = hull.len();
    if n <= 4 {
        return false;
    }
    let cur_area = polygon_area_f64(hull);
    let mut best: Option<(f64, Vec<[f64; 2]>)> = None;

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
        let diff = [b[0] - a[0], b[1] - a[1]];
        let t = (diff[0] * d2[1] - diff[1] * d2[0]) / denom;
        let u = (diff[0] * d1[1] - diff[1] * d1[0]) / denom;
        if t < -1e-6 || u < -1e-6 {
            continue;
        }
        let p = [a[0] + t * d1[0], a[1] + t * d1[1]];
        if !p[0].is_finite() || !p[1].is_finite() {
            continue;
        }
        let mut trial = hull.clone();
        let j = (i + 1) % n;
        trial[i] = p;
        trial.remove(j);
        let clipped = clip_convex_to_rect(&trial, bounds);
        if clipped.len() >= n || clipped.len() < 3 {
            continue;
        }
        if !convex_encloses(&clipped, enclose_hull) {
            continue;
        }
        let added_area = (polygon_area_f64(&clipped) - cur_area).max(0.0);
        if best.as_ref().is_none_or(|(ba, _)| added_area < *ba) {
            best = Some((added_area, clipped));
        }
    }

    if let Some((_, next_hull)) = best {
        *hull = next_hull;
        true
    } else {
        false
    }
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

#[cfg(feature = "polygon-jagua")]
pub mod jagua {
    //! Nest simple polygons in rectangular pages using `jagua-rs` (feature `polygon-jagua`).
    //! Input angles are in degrees, while placement transforms report counter-clockwise radians.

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
        /// Caller-assigned ID of the polygon placed here.
        pub item_id: u32,
        /// Zero-based index of the destination page.
        pub page_index: u32,
        /// Translation `(x, y)` in container coordinates.
        pub translation: [f32; 2],
        /// Counter-clockwise rotation angle in radians.
        pub rotation_radians: f32,
    }

    /// Input polygon item for `jagua-rs` irregular nesting.
    #[derive(Debug, Clone)]
    pub struct JaguaPolygonItem {
        /// Caller-assigned identifier preserved in the placement.
        pub id: u32,
        /// Boundary in local pixel coordinates before rotation or translation.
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
