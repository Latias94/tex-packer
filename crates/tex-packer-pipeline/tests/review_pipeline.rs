use std::{fs, path::Path};
use tex_packer_core::{Atlas, Options, PixelView, SpriteInput};
use tex_packer_pipeline::*;

fn pic(path: &Path, w: u32, h: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    image::RgbaImage::from_pixel(w, h, image::Rgba([123u8, 45, 67, 255]))
        .save(path)
        .unwrap();
}
fn project() -> ProjectManifest {
    let mut m = ProjectManifest::ad_hoc("src".into(), "out".into());
    m.build.cache_dir = Some("cache".into());
    m
}
fn build(m: &ProjectManifest, base: &Path, dry: bool) -> Result<BuildReport> {
    execute_build(BuildRequest {
        manifest: m,
        base_dir: base,
        dry_run: dry,
        preloaded_assets: None,
        cancel: None,
        retain_rendered_pages: false,
    })
}
#[test]
fn previous_output_reclassified_as_input_must_survive_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    pic(&base.join("src/x.png"), 8, 8);
    let mut m = project();
    build(&m, base, false).unwrap();
    let original = base.join("out/atlas_0.png");
    let before = fs::read(&original).unwrap();
    m.sources[0].root = "out/atlas_0.png".into();
    m.output.texture = TextureFormat::Webp;
    println!("check success={}", build(&m, base, true).is_ok());
    let result = build(&m, base, false);
    println!(
        "build success={}, removed={:?}",
        result.is_ok(),
        result.as_ref().ok().map(|r| &r.removed_stale_files)
    );
    assert!(
        original.is_file(),
        "stale cleanup deleted this build's input"
    );
    assert_eq!(fs::read(original).unwrap(), before);
}
#[test]
fn publishing_should_not_move_an_existing_directory() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    pic(&base.join("src/x.png"), 8, 8);
    let dir = base.join("out/atlas.json");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("keep.txt"), b"keep").unwrap();
    let m = project();
    let check = build(&m, base, true);
    let write = build(&m, base, false);
    println!(
        "check success={}, write success={}, directory still there={}",
        check.is_ok(),
        write.is_ok(),
        dir.is_dir()
    );
    assert!(dir.join("keep.txt").is_file());
    assert!(check.is_err() && write.is_err());
}
#[test]
fn corrupt_blob_should_not_replace_a_valid_png() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    pic(&base.join("src/x.png"), 8, 8);
    let m = project();
    build(&m, base, false).unwrap();
    let out = base.join("out/atlas_0.png");
    let before = fs::read(&out).unwrap();
    let blob = fs::read_dir(base.join("cache/blobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(blob, b"").unwrap();
    let result = build(&m, base, false).unwrap();
    let after = fs::read(out).unwrap();
    println!(
        "reused={}, PNG bytes {} -> {}",
        result.reused_pages,
        before.len(),
        after.len()
    );
    assert!(after == before);
}
#[test]
fn automatic_advice_must_include_reserved_spacing() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    pic(&base.join("src/banner.png"), 512, 32);
    let rec = advise_directory(&base.join("src"), base.join("out")).unwrap();
    println!(
        "preset={:?}, max_dim={}",
        rec.recommended_preset, rec.metrics.recommended_max_dim
    );
    build(&rec.recommended_manifest, base, true).unwrap();
}
#[test]
fn diff_detects_nine_slice_only() {
    let data = [255; 8 * 8 * 4];
    let input = SpriteInput::single("panel", PixelView::from_rgba8(8, 8, &data).unwrap());
    let opts = Options::default();
    let old = Atlas::prepare(&[input.clone().nine_slice(1, 1, 1, 1)], &opts)
        .unwrap()
        .layout()
        .unwrap();
    let new = Atlas::prepare(&[input.nine_slice(2, 2, 2, 2)], &opts)
        .unwrap()
        .layout()
        .unwrap();
    let d = AtlasDiff::compute(&old, &new);
    println!("{d}");
    assert!(!d.is_empty());
}
#[test]
fn diff_detects_polygon_only() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    pic(&base.join("src/x.png"), 8, 8);
    let mut m = project();
    let a = build(&m, base, true).unwrap();
    m.atlas.extract_polygons = true;
    let b = build(&m, base, true).unwrap();
    assert!(a.atlas.sprite("x").unwrap().polygon().is_none());
    assert!(b.atlas.sprite("x").unwrap().polygon().is_some());
    assert!(!AtlasDiff::compute(&a.atlas, &b.atlas).is_empty());
}
#[test]
fn independent_outputs_must_not_seed_each_others_incremental_layout() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    pic(&base.join("src/x.png"), 8, 8);
    let mut m = project();
    m.atlas.fixed_size = true;
    m.atlas.max_width = 128;
    m.atlas.max_height = 128;
    build(&m, base, false).unwrap();
    m.build.mode = BuildMode::Incremental;
    m.atlas.name = "different".into();
    m.output.dir = "other".into();
    m.atlas.fixed_size = false;
    let warm = build(&m, base, true).unwrap();
    m.build.cache_dir = Some("unused".into());
    let cold = build(&m, base, true).unwrap();
    println!(
        "shared cache={:?}, isolated cache={:?}",
        warm.atlas.pages()[0].size,
        cold.atlas.pages()[0].size
    );
    assert_eq!(warm.atlas.pages()[0].size, cold.atlas.pages()[0].size);
}

#[test]
fn alternating_projects_sharing_one_cache_dir_retain_independent_state() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    pic(&base.join("src_a/a.png"), 16, 16);
    pic(&base.join("src_b/b.png"), 24, 24);

    let mut proj_a = ProjectManifest::ad_hoc("src_a".into(), "out_a".into());
    proj_a.atlas.name = "atlas_a".into();
    proj_a.build.cache_dir = Some("shared_cache".into());

    let mut proj_b = ProjectManifest::ad_hoc("src_b".into(), "out_b".into());
    proj_b.atlas.name = "atlas_b".into();
    proj_b.build.cache_dir = Some("shared_cache".into());

    // Build A, then B, then A again -> A MUST still hit its scoped layout & page cache!
    let a1 = build(&proj_a, base, false).unwrap();
    assert!(!a1.cache_hit_layout);
    let b1 = build(&proj_b, base, false).unwrap();
    assert!(!b1.cache_hit_layout);

    let a2 = build(&proj_a, base, false).unwrap();
    assert!(
        a2.cache_hit_layout,
        "project B must not evict project A's scoped cache state"
    );
    let b2 = build(&proj_b, base, false).unwrap();
    assert!(
        b2.cache_hit_layout,
        "project A must not evict project B's scoped cache state"
    );
}
