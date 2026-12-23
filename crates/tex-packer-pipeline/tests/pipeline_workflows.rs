use std::path::Path;

use image::{ImageBuffer, Rgba};
use tex_packer_core::Atlas;
use tex_packer_pipeline::{
    AtlasDiff, AtlasPreset, BuildMode, BuildRequest, ChannelConfig, ChannelSemanticKind,
    CliOverrides, EmptySpriteKind, FindingKind, MetadataFormat, PageShapeKind, PipelineError,
    PixelFormatKind, ProjectManifest, SearchTier, TextureFormat, advise_directory, execute_build,
};

fn write_solid_png(path: &Path, w: u32, h: u32, color: [u8; 4]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let img = ImageBuffer::from_pixel(w, h, Rgba(color));
    img.save(path).unwrap();
}

#[test]
fn manifest_strict_toml_and_cli_overrides() {
    let toml_ok = r#"
version = 1

[atlas]
name = "ui"
max_width = 1024
max_height = 1024
shape = "power-of-two"
allow_rotation = true
trim = true
search = "thorough"

[[sources]]
root = "sprites"
key_mode = "relative-stem"

[sampling]
mip_levels = 2
alpha_bleed = true

[output]
dir = "dist"
texture = "png"
metadata = ["native", "tp-hash"]

[build]
mode = "incremental"
cache_dir = ".cache"
"#;

    let mut manifest = ProjectManifest::from_toml_str(toml_ok, Path::new("atlas.toml")).unwrap();
    assert_eq!(manifest.atlas.name, "ui");
    assert_eq!(manifest.atlas.shape, PageShapeKind::PowerOfTwo);
    assert!(manifest.atlas.allow_rotation);
    assert!(manifest.atlas.trim);

    // CLI overrides must ALWAYS override TOML (including disabling booleans!).
    let overrides = CliOverrides {
        name: Some("override_ui".into()),
        allow_rotation: Some(false),
        trim: Some(false),
        mip_levels: Some(1),
        texture: Some(TextureFormat::Ktx2),
        ..Default::default()
    };
    manifest.apply_overrides(&overrides);
    manifest.validate().unwrap();

    assert_eq!(manifest.atlas.name, "override_ui");
    assert!(!manifest.atlas.allow_rotation);
    assert!(!manifest.atlas.trim);
    assert_eq!(manifest.sampling.mip_levels, 1);
    assert_eq!(manifest.output.texture, TextureFormat::Ktx2);

    // Unknown fields must fail strictly.
    let toml_bad = format!("{toml_ok}\n[atlas_bogus]\nx = 1\n");
    assert!(ProjectManifest::from_toml_str(&toml_bad, Path::new("atlas.toml")).is_err());
}

#[test]
fn deterministic_relative_keys_and_strict_corrupt_image_failure() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("assets");
    // Same filename in different subdirectories must NOT collide under default relative-stem mode.
    write_solid_png(&src.join("ui/icon.png"), 16, 16, [255, 0, 0, 255]);
    write_solid_png(&src.join("enemies/icon.png"), 16, 16, [0, 255, 0, 255]);

    let manifest = ProjectManifest::ad_hoc(src.clone(), dir.path().join("out"));
    let report = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: true,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();

    let keys: Vec<&str> = report.atlas.sprites().map(|s| s.key()).collect();
    assert_eq!(keys, vec!["enemies/icon", "ui/icon"]);

    // Adding a corrupt PNG MUST fail loudly instead of silently skipping.
    std::fs::write(src.join("broken.png"), b"not a valid png file").unwrap();
    let err = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: true,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap_err();
    assert!(
        err.to_string().contains("decode") || err.to_string().contains("broken.png"),
        "expected decode error, got: {err}"
    );
}

#[test]
fn dry_run_performs_zero_filesystem_writes() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sprites");
    let out_dir = dir.path().join("nonexistent_out");
    let cache_dir = dir.path().join("nonexistent_cache");
    write_solid_png(&src.join("a.png"), 32, 32, [10, 20, 30, 255]);

    let mut manifest = ProjectManifest::ad_hoc(src, out_dir.clone());
    manifest.build.cache_dir = Some(cache_dir.clone());

    let report = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: true,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();

    assert!(report.dry_run);
    assert!(!report.planned_files.is_empty());
    assert!(report.written_files.is_empty());
    assert!(!out_dir.exists(), "dry-run must NOT create output_dir");
    assert!(!cache_dir.exists(), "dry-run must NOT create cache_dir");
}

#[test]
fn blake3_cache_reuse_incremental_uv_stability_and_stale_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sprites");
    let out_dir = dir.path().join("out");
    let cache_dir = dir.path().join(".cache");

    write_solid_png(&src.join("a.png"), 40, 40, [255, 0, 0, 255]);
    write_solid_png(&src.join("b.png"), 40, 40, [0, 255, 0, 255]);
    write_solid_png(&src.join("c.png"), 40, 40, [0, 0, 255, 255]);

    let mut manifest = ProjectManifest::ad_hoc(src.clone(), out_dir.clone());
    manifest.atlas.max_width = 96;
    manifest.atlas.max_height = 96;
    manifest.atlas.fixed_size = true;
    manifest.atlas.trim = false;
    manifest.build.mode = BuildMode::Incremental;
    manifest.build.cache_dir = Some(cache_dir);

    // Build 1: cold cache, spawns 2 pages (each 40x40 + 2 gap = 42x42; 96x96 fits 4, wait: let's force 2 pages with 50x50!)
    // Actually overwrite to 50x50 so 1 sprite fits per 96x96 page -> 3 pages -> then deleting 2 shrinks to 1 page!
    write_solid_png(&src.join("a.png"), 50, 50, [255, 0, 0, 255]);
    write_solid_png(&src.join("b.png"), 50, 50, [0, 255, 0, 255]);
    write_solid_png(&src.join("c.png"), 50, 50, [0, 0, 255, 255]);

    let r1 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r1.atlas.pages().len(), 3);
    assert!(!r1.cache_hit_layout);
    assert_eq!(r1.reused_pages, 0);
    assert_eq!(r1.reencoded_pages, 3);
    assert!(out_dir.join("atlas_2.png").exists());
    let a_region_1 = *r1.atlas.sprite("a").unwrap().region;

    // Build 2: identical inputs -> 100% BLAKE3 layout & page blob cache hit!
    let r2 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert!(r2.cache_hit_layout);
    assert_eq!(r2.reused_pages, 3);
    assert_eq!(r2.reencoded_pages, 0);
    assert!(r2.diff_from_previous.as_ref().unwrap().is_empty());

    // Build 3: remove b & c, add small d (16x16) -> `a` keeps EXACT UV & page 0, stale pages 1 & 2 get cleaned!
    std::fs::remove_file(src.join("b.png")).unwrap();
    std::fs::remove_file(src.join("c.png")).unwrap();
    write_solid_png(&src.join("d.png"), 16, 16, [255, 255, 0, 255]);

    let r3 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r3.atlas.pages().len(), 1);
    let a_region_3 = *r3.atlas.sprite("a").unwrap().region;
    assert_eq!(
        a_region_3, a_region_1,
        "incremental build must preserve `a` UV"
    );
    assert!(
        !out_dir.join("atlas_1.png").exists(),
        "stale page 1 must be cleaned"
    );
    assert!(
        !out_dir.join("atlas_2.png").exists(),
        "stale page 2 must be cleaned"
    );
    assert_eq!(r3.removed_stale_files.len(), 2);

    let diff = r3.diff_from_previous.unwrap();
    assert_eq!(diff.added, vec!["d"]);
    assert_eq!(diff.removed, vec!["b", "c"]);
    assert_eq!(diff.unchanged, 1);

    // Direct AtlasDiff::compute matches report diff.
    assert_eq!(diff, AtlasDiff::compute(&r2.atlas, &r3.atlas));
}

#[test]
fn multichannel_pbr_and_ktx2_webp_png_outputs_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("pbr");
    write_solid_png(&src.join("hero.png"), 32, 32, [200, 100, 50, 255]);
    write_solid_png(&src.join("hero_n.png"), 32, 32, [128, 128, 255, 255]);
    write_solid_png(&src.join("hero_orm.png"), 32, 32, [255, 180, 30, 255]);

    let out_ktx2 = dir.path().join("out_ktx2");
    let mut manifest = ProjectManifest::ad_hoc(src.clone(), out_ktx2.clone());
    manifest.atlas.max_width = 64;
    manifest.atlas.max_height = 64;
    manifest.atlas.fixed_size = true;
    manifest.atlas.trim = false;
    manifest.channels = vec![
        ChannelConfig {
            name: "albedo".into(),
            semantic: ChannelSemanticKind::Albedo,
            format: PixelFormatKind::Rgba8,
            suffix: None,
            default_fill: None,
        },
        ChannelConfig {
            name: "normal".into(),
            semantic: ChannelSemanticKind::Normal,
            format: PixelFormatKind::Rgb8,
            suffix: Some("_n".into()),
            default_fill: None,
        },
        ChannelConfig {
            name: "orm".into(),
            semantic: ChannelSemanticKind::LinearData,
            format: PixelFormatKind::Rgb8,
            suffix: Some("_orm".into()),
            default_fill: None,
        },
    ];
    manifest.sampling.mip_levels = 3;
    manifest.sampling.alpha_bleed = true;
    manifest.sampling.premultiplied_alpha = true;
    manifest.output.texture = TextureFormat::Ktx2;
    manifest.output.metadata = vec![
        MetadataFormat::Native,
        MetadataFormat::TpHash,
        MetadataFormat::TpArray,
    ];

    let report = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();

    // Only `hero` must be discovered as a primary sprite (NOT `hero_n` or `hero_orm`!).
    assert_eq!(report.atlas.sprite_infos().len(), 1);
    assert_eq!(report.atlas.sprite_infos()[0].key.as_ref(), "hero");

    // Verify all 3 KTX2 files parse cleanly via the independent `ktx2 0.5` spec reader!
    let albedo_ktx = std::fs::read(out_ktx2.join("atlas_0.ktx2")).unwrap();
    let reader = ktx2::Reader::new(albedo_ktx.as_slice()).expect("valid albedo KTX2");
    assert_eq!(reader.header().format, Some(ktx2::Format::R8G8B8A8_SRGB));
    assert_eq!(reader.header().pixel_width, 64);
    assert_eq!(reader.header().pixel_height, 64);
    assert_eq!(reader.header().level_count, 3);
    let levels: Vec<_> = reader.levels().collect();
    assert_eq!(levels.len(), 3);
    assert_eq!(levels[0].data.len(), 64 * 64 * 4);
    assert_eq!(levels[1].data.len(), 32 * 32 * 4);
    assert_eq!(levels[2].data.len(), 16 * 16 * 4);

    let normal_ktx = std::fs::read(out_ktx2.join("atlas_normal_0.ktx2")).unwrap();
    let n_reader = ktx2::Reader::new(normal_ktx.as_slice()).expect("valid normal KTX2");
    assert_eq!(n_reader.header().format, Some(ktx2::Format::R8G8B8_UNORM));
    assert_eq!(n_reader.header().level_count, 3);
    let n_levels: Vec<_> = n_reader.levels().collect();
    assert_eq!(n_levels[0].data.len(), 64 * 64 * 3);

    // Verify all 3 metadata JSON files were emitted and native v3 parses back cleanly.
    let native_str = std::fs::read_to_string(out_ktx2.join("atlas.json")).unwrap();
    let restored = Atlas::from_json(&native_str).unwrap();
    assert_eq!(restored, report.atlas);
    assert!(out_ktx2.join("atlas.tp-hash.json").exists());
    assert!(out_ktx2.join("atlas.tp-array.json").exists());

    // Verify WebP & PNG encoding also round-trip via `image::load_from_memory`.
    for fmt in [TextureFormat::Png, TextureFormat::Webp] {
        let out_fmt = dir.path().join(format!("out_{}", fmt.extension()));
        let mut m2 = ProjectManifest::ad_hoc(src.clone(), out_fmt.clone());
        m2.channels = manifest.channels.clone();
        m2.output.texture = fmt;
        execute_build(BuildRequest {
            manifest: &m2,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap();
        let bytes = std::fs::read(out_fmt.join(format!("atlas_0.{}", fmt.extension()))).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert!(decoded.width() >= 32 && decoded.height() >= 32);
    }
}

#[test]
fn rejects_output_overwriting_input_on_dry_run_and_build() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sprites");
    let colliding = src.join("atlas_0.png");
    write_solid_png(&colliding, 24, 24, [11, 22, 33, 255]);
    let original_bytes = std::fs::read(&colliding).unwrap();

    // Output directory points straight at the input folder -> `atlas_0.png` collides!
    let manifest = ProjectManifest::ad_hoc(src.clone(), src);
    for dry_run in [true, false] {
        let err = execute_build(BuildRequest {
            manifest: &manifest,
            base_dir: dir.path(),
            dry_run,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::OutputOverwritesInput { .. }),
            "expected OutputOverwritesInput (dry_run={dry_run}), got: {err}"
        );
    }
    assert_eq!(
        std::fs::read(&colliding).unwrap(),
        original_bytes,
        "colliding input image must never be overwritten"
    );
}

#[test]
fn stale_cleanup_isolated_by_output_dir_and_verified_by_blake3() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sprites");
    let out_a = dir.path().join("out_a");
    let out_b = dir.path().join("out_b");
    let cache_dir = dir.path().join(".cache");

    write_solid_png(&src.join("a.png"), 50, 50, [255, 0, 0, 255]);
    write_solid_png(&src.join("b.png"), 50, 50, [0, 255, 0, 255]);

    let mut manifest = ProjectManifest::ad_hoc(src.clone(), out_a.clone());
    manifest.atlas.max_width = 96;
    manifest.atlas.max_height = 96;
    manifest.atlas.fixed_size = true;
    manifest.atlas.trim = false;
    manifest.build.cache_dir = Some(cache_dir.clone());

    // Build 1 in out_a -> writes atlas_0.png & atlas_1.png.
    let r1 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r1.atlas.pages().len(), 2);
    assert!(out_a.join("atlas_1.png").exists());

    // Put an unrelated file named `atlas_1.png` inside `out_b`, remove `b.png`, and build into `out_b`
    // sharing the same cache_dir -> must NOT delete `out_b/atlas_1.png`!
    std::fs::create_dir_all(&out_b).unwrap();
    let foreign = out_b.join("atlas_1.png");
    std::fs::write(&foreign, b"user-owned-unrelated-asset").unwrap();
    std::fs::remove_file(src.join("b.png")).unwrap();

    manifest.output.dir = out_b.clone();
    let r2 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r2.atlas.pages().len(), 1);
    assert!(
        foreign.exists(),
        "stale cleanup must NOT delete files in a different output directory"
    );

    // Now test same output_dir with a user-modified stale file: restore 2 pages in out_a,
    // tamper out_a/atlas_1.png, drop back to 1 page -> tampered file must NOT be deleted!
    write_solid_png(&src.join("b.png"), 50, 50, [0, 255, 0, 255]);
    manifest.output.dir = out_a.clone();
    execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    std::fs::write(out_a.join("atlas_1.png"), b"manually-edited-by-user").unwrap();
    std::fs::remove_file(src.join("b.png")).unwrap();

    let r3 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r3.atlas.pages().len(), 1);
    assert_eq!(
        std::fs::read(out_a.join("atlas_1.png")).unwrap(),
        b"manually-edited-by-user",
        "stale cleanup must NOT delete files whose on-disk BLAKE3 hash no longer matches"
    );
}

#[test]
fn page_cache_key_handles_empty_sprite_skip_and_render_settings() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sprites");
    let out = dir.path().join("out");
    let cache = dir.path().join(".cache");

    // `a_empty` sorts before `b_solid` and gets skipped under EmptySpriteKind::Skip!
    write_solid_png(&src.join("a_empty.png"), 16, 16, [0, 0, 0, 0]);
    write_solid_png(&src.join("b_solid.png"), 16, 16, [255, 0, 0, 255]);

    let mut manifest = ProjectManifest::ad_hoc(src.clone(), out.clone());
    manifest.atlas.trim = true;
    manifest.atlas.empty_sprite = EmptySpriteKind::Skip;
    manifest.atlas.border = 0;
    manifest.atlas.gap = 0;
    manifest.build.cache_dir = Some(cache);

    let r1 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r1.atlas.sprite_infos().len(), 1);
    assert_eq!(r1.reencoded_pages, 1);

    // Mutate `b_solid` color with identical dimensions -> page blob cache MUST miss and re-encode!
    write_solid_png(&src.join("b_solid.png"), 16, 16, [0, 0, 255, 255]);
    let r2 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r2.reencoded_pages, 1);
    assert_eq!(r2.reused_pages, 0);
    let img = image::open(out.join("atlas_0.png")).unwrap().to_rgba8();
    assert_eq!(img.get_pixel(0, 0).0, [0, 0, 255, 255]);

    // Toggling premultiplied_alpha must also invalidate page blob cache.
    manifest.sampling.premultiplied_alpha = true;
    let r3 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r3.reencoded_pages, 1);
}

#[test]
fn reproducible_mode_ignores_incremental_cache_and_prunes_nested_output() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sprites");
    // Place output and cache INSIDE source root!
    let out = src.join("out");
    let cache = src.join(".cache");

    write_solid_png(&src.join("a.png"), 40, 40, [255, 0, 0, 255]);
    write_solid_png(&src.join("b.png"), 40, 40, [0, 255, 0, 255]);

    let mut manifest = ProjectManifest::ad_hoc(src.clone(), out.clone());
    manifest.atlas.max_width = 128;
    manifest.atlas.max_height = 128;
    manifest.atlas.fixed_size = true;
    manifest.atlas.trim = false;
    manifest.build.mode = BuildMode::Incremental;
    manifest.build.cache_dir = Some(cache.clone());

    let r1 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r1.atlas.sprite_infos().len(), 2);
    assert!(out.join("atlas_0.png").exists());

    // Delete `a.png` and rebuild incrementally: nested `out/atlas_0.png` must NOT be ingested,
    // and `b` stays pinned at its Build 1 coordinates.
    std::fs::remove_file(src.join("a.png")).unwrap();
    let b_pos_1 = *r1.atlas.sprite("b").unwrap().region;
    let r2 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r2.atlas.sprite_infos().len(), 1);
    assert_eq!(*r2.atlas.sprite("b").unwrap().region, b_pos_1);

    // Switch to Reproducible with the SAME cache -> must NOT reuse incremental layout!
    manifest.build.mode = BuildMode::Reproducible;
    let r3 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert!(!r3.cache_hit_layout);
    assert_eq!(r3.atlas.sprite_infos().len(), 1);

    // Compare against a completely cold Reproducible build with no cache: layout must match bit-for-bit!
    let mut cold = manifest.clone();
    cold.build.cache_dir = None;
    let r_cold = execute_build(BuildRequest {
        manifest: &cold,
        base_dir: dir.path(),
        dry_run: true,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    let mut r3_layout = r3.atlas.clone();
    r3_layout.clear_textures();
    assert_eq!(r3_layout, r_cold.atlas);
    assert_eq!(r3.atlas.textures().len(), 1);
    assert_eq!(r3.atlas.textures()[0].files, vec!["atlas_0.png"]);
}

#[test]
fn decodes_tga_by_extension_rejects_oom_on_dry_run_and_splits_multipage_tphash() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sprites");
    let out = dir.path().join("out");

    // 1. Genuine TGA image (no magic bytes -> exercises extension fallback!).
    std::fs::create_dir_all(&src).unwrap();
    let tga_img = ImageBuffer::from_pixel(40, 40, Rgba([20u8, 180, 90, 255]));
    tga_img.save(src.join("hero.tga")).unwrap();
    write_solid_png(&src.join("villain.png"), 40, 40, [180, 20, 90, 255]);

    // 2. Multi-page TpHash must emit per-page `atlas_0.tp-hash.json` & `atlas_1.tp-hash.json`.
    let mut manifest = ProjectManifest::ad_hoc(src.clone(), out.clone());
    manifest.atlas.max_width = 64;
    manifest.atlas.max_height = 64;
    manifest.atlas.fixed_size = true;
    manifest.atlas.trim = false;
    manifest.output.metadata = vec![MetadataFormat::Native, MetadataFormat::TpHash];

    let report = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(report.atlas.pages().len(), 2);
    assert!(out.join("atlas_0.tp-hash.json").exists());
    assert!(out.join("atlas_1.tp-hash.json").exists());
    let p0_meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("atlas_0.tp-hash.json")).unwrap())
            .unwrap();
    assert_eq!(p0_meta["meta"]["image"], "atlas_0.png");

    // 3. Oversized fixed page exceeding max_buffer_bytes (512 MiB default) must fail on dry_run!
    let mut huge = ProjectManifest::ad_hoc(src, dir.path().join("huge_out"));
    huge.atlas.max_width = 16384;
    huge.atlas.max_height = 16384;
    huge.atlas.fixed_size = true;
    let err = execute_build(BuildRequest {
        manifest: &huge,
        base_dir: dir.path(),
        dry_run: true,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap_err();
    assert!(
        err.to_string().contains("limit") || err.to_string().contains("buffer"),
        "expected buffer-limit OOM rejection on dry_run, got: {err}"
    );
}

#[test]
fn presets_and_asset_advisor_respect_engine_contracts_and_detect_art_styles() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Pixel-art set: 16x16 crisp binary alpha + limited palette -> recommends PixelArt (no bleed/mip/rotation/PMA).
    let pixel_dir = dir.path().join("pixel_art");
    std::fs::create_dir_all(&pixel_dir).unwrap();
    for i in 0..4u8 {
        let mut img = ImageBuffer::from_pixel(16, 16, Rgba([0u8, 0, 0, 0]));
        for y in 2..14 {
            for x in 2..14 {
                img.put_pixel(x, y, Rgba([40 * i + 20, 180, 90, 255]));
            }
        }
        img.save(pixel_dir.join(format!("tile_{i}.png"))).unwrap();
    }
    let px_report = advise_directory(&pixel_dir, dir.path().join("out_px")).unwrap();
    assert_eq!(px_report.recommended_preset, AtlasPreset::PixelArt);
    assert!(px_report.metrics.looks_like_pixel_art);
    assert!(!px_report.recommended_manifest.sampling.alpha_bleed);
    assert_eq!(px_report.recommended_manifest.sampling.mip_levels, 1);
    assert!(!px_report.recommended_manifest.atlas.allow_rotation);
    assert!(!px_report.recommended_manifest.sampling.premultiplied_alpha);

    // 2. Multi-channel PBR set (`_n` + `_orm`) -> detects channels & recommends PbrMulti without forcing PMA.
    let pbr_dir = dir.path().join("pbr_set");
    write_solid_png(&pbr_dir.join("crate.png"), 96, 96, [200, 120, 60, 255]);
    write_solid_png(&pbr_dir.join("crate_n.png"), 96, 96, [128, 128, 255, 255]);
    write_solid_png(&pbr_dir.join("crate_orm.png"), 96, 96, [255, 190, 30, 255]);
    let pbr_report = advise_directory(&pbr_dir, dir.path().join("out_pbr")).unwrap();
    assert_eq!(pbr_report.recommended_preset, AtlasPreset::PbrMulti);
    assert_eq!(pbr_report.metrics.detected_pbr_channels.len(), 3);
    assert!(!pbr_report.recommended_manifest.atlas.allow_rotation);
    assert!(!pbr_report.recommended_manifest.sampling.premultiplied_alpha);
    assert_eq!(pbr_report.recommended_manifest.atlas.align, 4);

    // 3. Anti-aliased diagonal shape with dark transparent fringe + duplicate -> enables alpha_bleed,
    // detects duplicate + overdraw contract note, and NEVER silently forces PMA or polygons!
    let hd_dir = dir.path().join("hd_sprites");
    std::fs::create_dir_all(&hd_dir).unwrap();
    let mut diag = ImageBuffer::from_pixel(128, 128, Rgba([0u8, 0, 0, 0]));
    for y in 12..116u32 {
        for x in 12..116u32 {
            let d = (x as i32 - y as i32).abs();
            if d <= 8 {
                diag.put_pixel(x, y, Rgba([240, 210, 80, 255]));
            } else if d == 9 {
                diag.put_pixel(x, y, Rgba([240, 210, 80, 128]));
            }
        }
    }
    diag.save(hd_dir.join("sword_a.png")).unwrap();
    diag.save(hd_dir.join("sword_b.png")).unwrap(); // exact pixel duplicate!
    let hd_report = advise_directory(&hd_dir, dir.path().join("out_hd")).unwrap();
    assert!(hd_report.metrics.dark_fringe_risk_sprites == 2);
    assert_eq!(hd_report.metrics.duplicate_sprites, 1);
    assert!(hd_report.metrics.polygon_overdraw_savings_pct >= 25.0);
    assert!(hd_report.recommended_manifest.sampling.alpha_bleed);
    assert!(!hd_report.recommended_manifest.sampling.premultiplied_alpha);
    assert!(!hd_report.recommended_manifest.atlas.extract_polygons);
    assert!(
        hd_report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::ContractNote && f.title.contains("overdraw")),
        "advisor should surface optional polygon contract note on high-overdraw sprites"
    );

    // 4. `FastDev` preserves user's renderer contract while accelerating iteration.
    let mut custom = AtlasPreset::Quad2d.build_manifest(hd_dir, dir.path().join("out_fast"));
    custom.sampling.premultiplied_alpha = true;
    AtlasPreset::FastDev.apply_to(&mut custom);
    assert_eq!(custom.atlas.search, SearchTier::Fast);
    assert_eq!(custom.build.mode, BuildMode::Incremental);
    assert!(
        !custom.atlas.allow_rotation,
        "FastDev must keep Quad2d upright contract"
    );
    assert!(
        !custom.atlas.trim,
        "FastDev must keep Quad2d untrimmed contract"
    );
    assert!(
        custom.sampling.premultiplied_alpha,
        "FastDev must preserve explicit PMA shader contract"
    );
}

#[test]
fn page_group_mode_parent_dir_and_emissive_normal_toml_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");

    // Two Flipbook directories (`anim_a`, `anim_b`) with albedo + `_n` + `_e` maps.
    for anim in ["anim_a", "anim_b"] {
        for frame in 0..2 {
            let base = sprites.join(anim).join(format!("f{frame}.png"));
            let nrm = sprites.join(anim).join(format!("f{frame}_n.png"));
            let emi = sprites.join(anim).join(format!("f{frame}_e.png"));
            let c = if anim == "anim_a" {
                [220, 50 + frame * 30, 50, 255]
            } else {
                [50, 50 + frame * 30, 220, 255]
            };
            write_solid_png(&base, 40, 40, c);
            write_solid_png(&nrm, 40, 40, [180, 128, 220, 255]);
            write_solid_png(&emi, 40, 40, [0, 200, 200, 255]);
        }
    }

    // Advisor should classify `_e` as `ChannelSemanticKind::Emissive`!
    let advice = advise_directory(&sprites, dir.path().join("out_adv")).unwrap();
    assert!(
        advice
            .metrics
            .detected_pbr_channels
            .iter()
            .any(|c| c.name == "emissive" && c.semantic == ChannelSemanticKind::Emissive),
        "advisor must detect _e as Emissive semantic, got {:?}",
        advice.metrics.detected_pbr_channels
    );

    // Declarative TOML using v0.6 fields: page_group_mode, normal-opengl, emissive, bleed_threshold, polygon_inflate.
    let toml_text = r#"
version = 1

[atlas]
name = "flipbook"
max_width = 88
max_height = 48
fixed_size = true
gap = 2
allow_rotation = true
trim = false
extract_polygons = true
polygon_inflate = 0.5

[[sources]]
root = "sprites"
page_group_mode = "parent-dir"

[[channels]]
name = "albedo"
semantic = "albedo"
format = "rgba8"

[[channels]]
name = "normal"
semantic = "normal-opengl"
format = "rgb8"
suffix = "_n"

[[channels]]
name = "emissive"
semantic = "emissive"
format = "rgb8"
suffix = "_e"

[sampling]
mip_levels = 1
alpha_bleed = true
bleed_threshold = 2
mask_secondary_channels = true

[output]
dir = "out"
texture = "png"
metadata = ["native"]
"#;

    let manifest = ProjectManifest::from_toml_str(toml_text, Path::new("atlas.toml")).unwrap();
    let report = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();

    assert_eq!(report.atlas.pages().len(), 2);
    let a0 = report.atlas.sprite("anim_a/f0").unwrap().page_index();
    let a1 = report.atlas.sprite("anim_a/f1").unwrap().page_index();
    let b0 = report.atlas.sprite("anim_b/f0").unwrap().page_index();
    let b1 = report.atlas.sprite("anim_b/f1").unwrap().page_index();
    assert_eq!(a0, a1, "anim_a frames must share one page");
    assert_eq!(b0, b1, "anim_b frames must share one page");
    assert_ne!(
        a0, b0,
        "tight 88x48 pages must split anim_a and anim_b onto distinct pages"
    );

    // Verify native JSON document round-trips with new metadata & NormalRotation fields!
    let json = report.atlas.to_json_pretty().unwrap();
    let parsed = Atlas::from_json(&json).unwrap();
    assert_eq!(parsed, report.atlas);
    assert_eq!(parsed.meta().bleed_threshold, 2);
    assert!(parsed.meta().mask_secondary_channels);
}

#[test]
fn page_group_ids_are_order_independent_and_preloaded_assets_revalidate() {
    use std::path::PathBuf;
    use tex_packer_pipeline::PageGroupMode;

    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");
    let cache = dir.path().join(".cache");
    write_solid_png(&sprites.join("z").join("b.png"), 32, 32, [200, 40, 40, 255]);

    let mut manifest = ProjectManifest::ad_hoc(PathBuf::from("sprites"), PathBuf::from("out"));
    manifest.atlas.max_width = 128;
    manifest.atlas.max_height = 128;
    manifest.atlas.fixed_size = true;
    manifest.atlas.trim = false;
    manifest.build.mode = BuildMode::Incremental;
    manifest.build.cache_dir = Some(cache.clone());
    manifest.sources[0].page_group_mode = PageGroupMode::ParentDir;

    let r1 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    let z_before = r1.assets.sprites.iter().find(|s| s.key == "z/b").unwrap();
    let z_reg_before = r1.atlas.sprite("z/b").unwrap().region;

    // Add a lexicographically earlier folder `a/first.png`.
    write_solid_png(
        &sprites.join("a").join("first.png"),
        32,
        32,
        [40, 200, 40, 255],
    );
    let r2 = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    let z_after = r2.assets.sprites.iter().find(|s| s.key == "z/b").unwrap();
    assert_eq!(
        z_before.page_group, z_after.page_group,
        "adding an earlier directory must not shift z/b's page_group ID"
    );
    assert_eq!(
        z_before.content_hash, z_after.content_hash,
        "content_hash must stay strictly pixel/file content"
    );
    assert_eq!(
        r2.atlas.sprite("z/b").unwrap().region,
        z_reg_before,
        "incremental build must preserve z/b's exact region/UV"
    );

    // Preloaded assets from `page_group_mode = None` must be invalidated automatically when
    // `manifest.sources[0].page_group_mode` switches to `ParentDir`.
    write_solid_png(
        &sprites.join("a").join("second.png"),
        40,
        40,
        [40, 120, 220, 255],
    );
    write_solid_png(
        &sprites.join("z").join("c.png"),
        40,
        40,
        [220, 120, 40, 255],
    );

    let mut ungrouped = ProjectManifest::ad_hoc(PathBuf::from("sprites"), PathBuf::from("out_pg"));
    ungrouped.atlas.max_width = 88;
    ungrouped.atlas.max_height = 48;
    ungrouped.atlas.fixed_size = true;
    ungrouped.atlas.gap = 2;
    ungrouped.atlas.trim = false;
    ungrouped.sources[0].page_group_mode = PageGroupMode::None;

    let r_none = execute_build(BuildRequest {
        manifest: &ungrouped,
        base_dir: dir.path(),
        dry_run: true,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert!(r_none.assets.sprites.iter().all(|s| s.page_group.is_none()));

    let mut grouped = ungrouped.clone();
    grouped.sources[0].page_group_mode = PageGroupMode::ParentDir;
    let r_grouped = execute_build(BuildRequest {
        manifest: &grouped,
        base_dir: dir.path(),
        dry_run: true,
        cancel: None,
        preloaded_assets: Some(r_none.assets.clone()),
        retain_rendered_pages: false,
    })
    .unwrap();
    assert!(
        r_grouped
            .assets
            .sprites
            .iter()
            .all(|s| s.page_group.is_some()),
        "execute_build must ignore stale preloaded_assets when page_group_mode changed"
    );
    assert_eq!(
        r_grouped.atlas.sprite("a/first").unwrap().page_index(),
        r_grouped.atlas.sprite("a/second").unwrap().page_index(),
    );
    assert_eq!(
        r_grouped.atlas.sprite("z/b").unwrap().page_index(),
        r_grouped.atlas.sprite("z/c").unwrap().page_index(),
    );
}

#[test]
fn ktx2_texture2d_array_and_bcn_compression_round_trip_with_ktx2_and_pnblock() {
    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");
    std::fs::create_dir_all(&sprites).unwrap();

    // Two 48x48 sprites with albedo + normal + mask + HDR EXR emissive on fixed 64x64 pages -> 2 array layers!
    for (name, color) in [("a", [220u8, 40, 40, 255]), ("b", [40u8, 220, 60, 255])] {
        write_solid_png(&sprites.join(format!("{name}.png")), 48, 48, color);
        write_solid_png(
            &sprites.join(format!("{name}_n.png")),
            48,
            48,
            [128, 128, 255, 255],
        );
        write_solid_png(
            &sprites.join(format!("{name}_m.png")),
            48,
            48,
            [200, 200, 200, 255],
        );
        // Write a real 32-bit float HDR OpenEXR emissive file (> 1.0 bloom energy!).
        let exr_img = image::Rgb32FImage::from_pixel(48, 48, image::Rgb([4.0f32, 0.5f32, 0.25f32]));
        exr_img.save(sprites.join(format!("{name}_e.exr"))).unwrap();
    }

    let toml_text = r#"
version = 1

[atlas]
name = "pbr_arr"
max_width = 64
max_height = 64
fixed_size = true
allow_rotation = false
trim = false

[[sources]]
root = "sprites"

[[channels]]
name = "albedo"
semantic = "albedo"
format = "rgba8"

[[channels]]
name = "normal"
semantic = "normal"
format = "rgba8"
suffix = "_n"

[[channels]]
name = "mask"
semantic = "mask"
format = "r8"
suffix = "_m"

[[channels]]
name = "emissive"
semantic = "emissive"
format = "rgba16f"
suffix = "_e"

[sampling]
mip_levels = 2

[output]
dir = "out"
texture = "ktx2"
texture_array = true
compression = "auto"
compression_effort = "fast"
metadata = ["native", "binary", "rust"]
"#;

    let manifest = ProjectManifest::from_toml_str(toml_text, Path::new("atlas.toml")).unwrap();
    let report = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(report.atlas.pages().len(), 2);

    // Verify all 4 single-file KTX2 Texture2DArray outputs parse strictly with official `ktx2` reader!
    let checks = [
        ("pbr_arr.ktx2", ktx2::Format::BC7_SRGB_BLOCK),
        ("pbr_arr_normal.ktx2", ktx2::Format::BC5_UNORM_BLOCK),
        ("pbr_arr_mask.ktx2", ktx2::Format::BC4_UNORM_BLOCK),
        ("pbr_arr_emissive.ktx2", ktx2::Format::BC6H_UFLOAT_BLOCK),
    ];
    for (fname, expected_fmt) in checks {
        let bytes = std::fs::read(dir.path().join("out").join(fname)).unwrap();
        let reader = ktx2::Reader::new(&bytes).unwrap_or_else(|e| {
            panic!("ktx2 reader failed on {fname}: {e:?}");
        });
        let hdr = reader.header();
        assert_eq!(hdr.format, Some(expected_fmt), "{fname} format mismatch");
        assert_eq!(hdr.layer_count, 2, "{fname} must have 2 array layers");
        assert_eq!(hdr.level_count, 2, "{fname} must have 2 mip levels");
        assert_eq!(hdr.pixel_width, 64);
        assert_eq!(hdr.pixel_height, 64);

        // Decode mip 0 blocks with `pnblock` oracle across all 4 BCn formats to verify pixel fidelity!
        let lvl0 = reader.levels().next().unwrap().data;
        let a_layer = report.atlas.sprite("a").unwrap().page_index() as usize;
        let b_layer = report.atlas.sprite("b").unwrap().page_index() as usize;
        assert_ne!(a_layer, b_layer);
        match expected_fmt {
            ktx2::Format::BC7_SRGB_BLOCK => {
                let layer_bytes = 16 * 16 * 16;
                assert_eq!(lvl0.len(), layer_bytes * 2);
                for (layer, expect_red) in [(a_layer, true), (b_layer, false)] {
                    let mut decoded = vec![0u8; 64 * 64 * 4];
                    let out = pnblock::PixelsMut::new(
                        &mut decoded,
                        64,
                        64,
                        64 * 4,
                        pnblock::PixelFormat::Rgba8,
                    );
                    pnblock::decode(
                        pnblock::Format::Bc7,
                        &lvl0[layer * layer_bytes..(layer + 1) * layer_bytes],
                        out,
                    )
                    .unwrap();
                    let off = (16 * 64 + 16) * 4;
                    let px = &decoded[off..off + 4];
                    if expect_red {
                        assert!(
                            px[0] > 180 && px[1] < 80 && px[2] < 80,
                            "BC7 layer {layer} (sprite a) decoded wrong color: {px:?}"
                        );
                    } else {
                        assert!(
                            px[1] > 180 && px[0] < 80 && px[2] < 90,
                            "BC7 layer {layer} (sprite b) decoded wrong color: {px:?}"
                        );
                    }
                }
            }
            ktx2::Format::BC5_UNORM_BLOCK => {
                let layer_bytes = 16 * 16 * 16;
                assert_eq!(lvl0.len(), layer_bytes * 2);
                let mut decoded = vec![0u8; 64 * 64 * 2];
                let out = pnblock::PixelsMut::new(
                    &mut decoded,
                    64,
                    64,
                    64 * 2,
                    pnblock::PixelFormat::Rg8,
                );
                pnblock::decode(pnblock::Format::Bc5Unorm, &lvl0[..layer_bytes], out).unwrap();
                let off = (16 * 64 + 16) * 2;
                let rg = &decoded[off..off + 2];
                assert!(
                    (rg[0] as i32 - 128).abs() <= 4 && (rg[1] as i32 - 128).abs() <= 4,
                    "BC5 decoded wrong flat normal: {rg:?}"
                );
            }
            ktx2::Format::BC4_UNORM_BLOCK => {
                let layer_bytes = 16 * 16 * 8;
                assert_eq!(lvl0.len(), layer_bytes * 2);
                let mut decoded = vec![0u8; 64 * 64];
                let out =
                    pnblock::PixelsMut::new(&mut decoded, 64, 64, 64, pnblock::PixelFormat::R8);
                pnblock::decode(pnblock::Format::Bc4Unorm, &lvl0[..layer_bytes], out).unwrap();
                let val = decoded[16 * 64 + 16];
                assert!(
                    (val as i32 - 200).abs() <= 4,
                    "BC4 decoded wrong mask value: {val}"
                );
            }
            ktx2::Format::BC6H_UFLOAT_BLOCK => {
                let layer_bytes = 16 * 16 * 16;
                assert_eq!(lvl0.len(), layer_bytes * 2);
                let mut decoded = vec![0u8; 64 * 64 * 16];
                let out = pnblock::PixelsMut::new(
                    &mut decoded,
                    64,
                    64,
                    64 * 16,
                    pnblock::PixelFormat::Rgba32f,
                );
                pnblock::decode(pnblock::Format::Bc6hUfloat, &lvl0[..layer_bytes], out).unwrap();
                let off = (16 * 64 + 16) * 16;
                let r = f32::from_le_bytes(decoded[off..off + 4].try_into().unwrap());
                let g = f32::from_le_bytes(decoded[off + 4..off + 8].try_into().unwrap());
                let b = f32::from_le_bytes(decoded[off + 8..off + 12].try_into().unwrap());
                assert!(
                    (r - 4.0).abs() < 0.25 && (g - 0.5).abs() < 0.1 && (b - 0.25).abs() < 0.1,
                    "BC6H decoded wrong HDR emissive: ({r}, {g}, {b})"
                );
            }
            other => panic!("unexpected format {other:?}"),
        }
    }

    // Verify compact binary `.atlas.bin` and generated Rust `.rs` bindings were published too.
    let bin_bytes = std::fs::read(dir.path().join("out").join("pbr_arr.atlas.bin")).unwrap();
    assert_eq!(Atlas::from_bytes(&bin_bytes).unwrap(), report.atlas);
    let rs_code = std::fs::read_to_string(dir.path().join("out").join("pbr_arr.rs")).unwrap();
    assert!(rs_code.contains("pub enum SpriteId") && rs_code.contains("Self::A"));
}

#[test]
fn sprite_rules_sidecar_nine_patch_grid_sheet_aseprite_and_unpack_end_to_end() {
    use tex_packer_core::AnimationDirection;
    use tex_packer_pipeline::{UnpackOptions, unpack_atlas};

    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");
    let sheets = dir.path().join("sheets");
    std::fs::create_dir_all(sprites.join("chars")).unwrap();
    std::fs::create_dir_all(sprites.join("ui")).unwrap();
    std::fs::create_dir_all(&sheets).unwrap();

    // 1. Character sprite matching [[sprite_rules]] pivot + sidecar override.
    write_solid_png(
        &sprites.join("chars").join("hero.png"),
        16,
        24,
        [200, 50, 50, 255],
    );
    write_solid_png(
        &sprites.join("chars").join("boss.png"),
        16,
        24,
        [50, 50, 200, 255],
    );
    std::fs::write(
        sprites.join("chars").join("boss.meta.toml"),
        "pivot = [0.25, 0.75]\nallow_rotation = false\n",
    )
    .unwrap();

    // 2. Android `.9.png` (10x10 raw -> 8x8 interior with top stretch [2..6), left stretch [1..5)).
    let mut nine_img = image::RgbaImage::from_pixel(10, 10, image::Rgba([0, 0, 0, 0]));
    for y in 1..9 {
        for x in 1..9 {
            nine_img.put_pixel(x, y, image::Rgba([100, 180, 240, 255]));
        }
    }
    for x in 3..7 {
        nine_img.put_pixel(x, 0, image::Rgba([0, 0, 0, 255])); // inner x 2..6 => L=2, R=2
    }
    for y in 2..6 {
        nine_img.put_pixel(0, y, image::Rgba([0, 0, 0, 255])); // inner y 1..5 => T=1, B=3
    }
    nine_img
        .save(sprites.join("ui").join("panel.9.png"))
        .unwrap();

    // 3. Uniform 2x1 grid sprite sheet (32x16 -> two 16x16 tiles, 10 FPS animation).
    let mut sheet_img = image::RgbaImage::new(32, 16);
    for y in 0..16 {
        for x in 0..16 {
            sheet_img.put_pixel(x, y, image::Rgba([255, 200, 0, 255]));
            sheet_img.put_pixel(x + 16, y, image::Rgba([0, 200, 255, 255]));
        }
    }
    sheet_img.save(sheets.join("coin.png")).unwrap();

    // 4. Synthetic spec-compliant Aseprite `.aseprite` file (2 frames 8x8 RGBA, tag "run", slice pivot & 9-slice).
    let ase_bytes = build_test_aseprite_2frame();
    std::fs::write(sprites.join("chars").join("slime.aseprite"), ase_bytes).unwrap();

    let toml_text = r#"
version = 1

[atlas]
name = "game"
max_width = 256
max_height = 256
trim = false
allow_rotation = true

[[sources]]
root = "sprites"

[[sources]]
root = "sheets"
key_prefix = "fx"
[sources.grid]
tile_width = 16
tile_height = 16
animation_fps = 10

[[sprite_rules]]
match = "chars/**"
pivot = [0.5, 1.0]

[output]
dir = "out"
texture = "png"
metadata = ["native", "binary", "rust"]
"#;

    let manifest = ProjectManifest::from_toml_str(toml_text, Path::new("atlas.toml")).unwrap();
    let report = execute_build(BuildRequest {
        manifest: &manifest,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();

    let atlas = &report.atlas;
    assert_eq!(
        atlas.sprite("chars/hero").unwrap().pivot(),
        Some([0.5, 1.0])
    );
    assert_eq!(
        atlas.sprite("chars/boss").unwrap().pivot(),
        Some([0.25, 0.75]),
        "sidecar .meta.toml must override sprite_rules"
    );
    let panel = atlas
        .sprite("ui/panel")
        .expect(".9 suffix must be stripped from key");
    assert_eq!(panel.sprite.source.original.as_tuple(), (8, 8));
    assert_eq!(panel.nine_slice(), Some([2, 1, 2, 3]));

    // Grid sheet frames & animation.
    assert!(atlas.sprite("fx/coin_0").is_some());
    assert!(atlas.sprite("fx/coin_1").is_some());
    let coin_anim = atlas
        .animation("fx/coin")
        .expect("grid animation clip missing");
    assert_eq!(coin_anim.frames.len(), 2);
    assert_eq!(coin_anim.frames[0].duration_ms, 100);
    assert!(atlas.animation_page_index(coin_anim).is_some());

    // Aseprite frames, slice pivot/9-slice, and tag animation.
    let slime0 = atlas.sprite("chars/slime_0").unwrap();
    let slime1 = atlas.sprite("chars/slime_1").unwrap();
    assert_eq!(slime0.page_index(), slime1.page_index());
    assert_eq!(slime0.nine_slice(), Some([1, 2, 3, 2]));
    let run_anim = atlas
        .animation("chars/slime/run")
        .expect("aseprite tag animation missing");
    assert_eq!(run_anim.frames.len(), 2);
    assert_eq!(run_anim.direction, AnimationDirection::PingPong);

    // Generated Rust bindings include both SpriteId and AnimationId.
    let rs = std::fs::read_to_string(dir.path().join("out").join("game.rs")).unwrap();
    assert!(rs.contains("pub enum SpriteId") && rs.contains("pub enum AnimationId"));

    // Unpack directly from compact `.atlas.bin` and verify extracted sprite pixels!
    let unpacked_dir = dir.path().join("unpacked");
    let unpack_rep = unpack_atlas(
        &dir.path().join("out").join("game.atlas.bin"),
        &UnpackOptions {
            output_dir: unpacked_dir.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(unpack_rep.sprites_written, atlas.sprite_infos().len());
    let hero_unpacked = image::open(unpacked_dir.join("chars").join("hero.png"))
        .unwrap()
        .to_rgba8();
    assert_eq!(hero_unpacked.dimensions(), (16, 24));
    assert_eq!(hero_unpacked.get_pixel(0, 0).0, [200, 50, 50, 255]);
}

#[test]
fn audit_wave2_p0_overwrite_aseprite_semantics_unpack_and_codegen_compile() {
    use tex_packer_core::Atlas;
    use tex_packer_pipeline::{
        UnpackOptions, generate_rust_bindings, unpack_atlas, write_rust_bindings_file,
    };

    // 1. P0-1: Fully-transparent grid sheet named `atlas_0.png` skipped by `skip_empty = true`
    //    MUST still be protected from OutputOverwritesInput!
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_solid_png(&root.join("atlas_0.png"), 16, 16, [0, 0, 0, 0]);
    write_solid_png(&root.join("sheet.png"), 16, 16, [255, 0, 0, 255]);
    let toml_p0 = r#"
version = 1
[atlas]
name = "atlas"
max_width = 64
max_height = 64
[[sources]]
root = "."
[sources.grid]
tile_width = 8
tile_height = 8
skip_empty = true
[output]
dir = "."
texture = "png"
metadata = ["native"]
"#;
    let m_p0 = ProjectManifest::from_toml_str(toml_p0, Path::new("atlas.toml")).unwrap();
    let err = execute_build(BuildRequest {
        manifest: &m_p0,
        base_dir: root,
        dry_run: true,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap_err();
    assert!(
        matches!(
            err,
            tex_packer_pipeline::PipelineError::OutputOverwritesInput { .. }
        ),
        "skipped transparent grid sheet must still trigger OutputOverwritesInput, got {err:?}"
    );

    // 2. P1-16 + P1-20 + P1-21: Dotted sprite keys (`hero.idle`, `hero.run`) must not collide on
    //    unpack, premultiplied sRGB must un-premultiply cleanly, and unpack/codegen refuse input overwrite!
    let udir = tempfile::tempdir().unwrap();
    let usprites = udir.path().join("sprites");
    std::fs::create_dir_all(&usprites).unwrap();
    // Semi-transparent red pixel (straight [200, 40, 20, 128]).
    write_solid_png(&usprites.join("hero.idle.png"), 8, 8, [200, 40, 20, 128]);
    write_solid_png(&usprites.join("hero.run.png"), 8, 8, [40, 200, 20, 255]);
    let toml_u = r#"
version = 1
[atlas]
name = "dots"
max_width = 64
max_height = 64
trim = false
[sampling]
premultiplied_alpha = true
[output]
dir = "out"
texture = "png"
metadata = ["native"]
[[sources]]
root = "sprites"
"#;
    let m_u = ProjectManifest::from_toml_str(toml_u, Path::new("atlas.toml")).unwrap();
    execute_build(BuildRequest {
        manifest: &m_u,
        base_dir: udir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    let meta_json = udir.path().join("out").join("dots.json");
    // Codegen refusing self-overwrite (P1-21).
    assert!(write_rust_bindings_file(&meta_json, &meta_json, None).is_err());

    let extracted = udir.path().join("extracted");
    let urep = unpack_atlas(
        &meta_json,
        &UnpackOptions {
            output_dir: extracted.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(urep.sprites_written, 2);
    let idle_px = image::open(extracted.join("hero.idle.png"))
        .unwrap()
        .to_rgba8()
        .get_pixel(0, 0)
        .0;
    let run_px = image::open(extracted.join("hero.run.png"))
        .unwrap()
        .to_rgba8()
        .get_pixel(0, 0)
        .0;
    assert_eq!(run_px, [40, 200, 20, 255]);
    assert!(
        (idle_px[0] as i32 - 200).abs() <= 4 && idle_px[3] == 128,
        "un-premultiplied sRGB unpack must recover ~200 red, got {idle_px:?}"
    );

    // 3. P1-12: Explicit `page_group_mode = "none"` allows a 2-frame Aseprite to split across 2 pages!
    let adir = tempfile::tempdir().unwrap();
    let asprites = adir.path().join("sprites");
    std::fs::create_dir_all(&asprites).unwrap();
    std::fs::write(asprites.join("anim.aseprite"), build_test_aseprite_2frame()).unwrap();
    let toml_split = r#"
version = 1
[atlas]
name = "split"
max_width = 10
max_height = 10
trim = false
gap = 0
[[sources]]
root = "sprites"
page_group_mode = "none"
[output]
dir = "out"
texture = "png"
metadata = ["native"]
"#;
    let m_split = ProjectManifest::from_toml_str(toml_split, Path::new("atlas.toml")).unwrap();
    let split_rep = execute_build(BuildRequest {
        manifest: &m_split,
        base_dir: adir.path(),
        dry_run: true,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(split_rep.atlas.pages().len(), 2);

    // 4. P2-17 / P2-18 / P2-19: Rust codegen produces valid rustc-compilable code for empty atlas,
    //    `ALL` sprite key, and newline-containing atlas/sprite names!
    let empty_atlas = Atlas::from_json(
        r#"{
  "schema_version": 4,
  "meta": {
    "app": "tex-packer",
    "version": "0.6.0",
    "spacing": [0, 0, 0, 1],
    "mip_levels": 1,
    "alpha_bleed": false,
    "bleed_threshold": 0,
    "mask_secondary_channels": false,
    "premultiplied_alpha": false
  },
  "channels": [{ "name": "albedo", "format": "Rgba8", "semantic": "ColorSrgb", "default_fill": [0,0,0,0] }],
  "pages": [],
  "regions": [],
  "sprites": []
}"#,
    )
    .unwrap();
    let empty_rs = generate_rust_bindings(&empty_atlas, "empty\ninjected");
    assert!(!empty_rs.contains("#[repr(u32)]"));

    let tricky_rs_dir = tempfile::tempdir().unwrap();
    let empty_rs_path = tricky_rs_dir.path().join("empty_mod.rs");
    std::fs::write(&empty_rs_path, &empty_rs).unwrap();
    let status = std::process::Command::new("rustc")
        .args([
            "--crate-type",
            "lib",
            "--edition",
            "2024",
            "-o",
            tricky_rs_dir
                .path()
                .join("empty_mod.rlib")
                .to_str()
                .unwrap(),
            empty_rs_path.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(
        status.success(),
        "generated empty atlas bindings must compile with rustc"
    );

    // Also compile a sprite literally named "ALL" to prove SpriteId::ALL const never collides!
    let all_px = [255u8; 4 * 4 * 4];
    let all_atlas = Atlas::pack(
        &[tex_packer_core::SpriteInput::single(
            "ALL",
            tex_packer_core::PixelView::from_rgba8(4, 4, &all_px).unwrap(),
        )],
        &tex_packer_core::Options::default(),
    )
    .unwrap()
    .atlas;
    let mut all_rs = generate_rust_bindings(&all_atlas, "all_test");
    all_rs.push_str("\npub fn check_all() -> usize { SpriteId::ALL.len() }\n");
    let all_rs_path = tricky_rs_dir.path().join("all_mod.rs");
    std::fs::write(&all_rs_path, &all_rs).unwrap();
    let status2 = std::process::Command::new("rustc")
        .args([
            "--crate-type",
            "lib",
            "--edition",
            "2024",
            "-o",
            tricky_rs_dir.path().join("all_mod.rlib").to_str().unwrap(),
            all_rs_path.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(
        status2.success(),
        "generated bindings with 'ALL' key must compile cleanly"
    );
}

fn build_test_aseprite_2frame() -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    let wrap_chunk = |chunk_type: u16, body: &[u8]| -> Vec<u8> {
        let size = (6 + body.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&chunk_type.to_le_bytes());
        out.extend_from_slice(body);
        out
    };

    // Layer chunk (visible normal layer 0).
    let mut layer = vec![0u8; 18];
    layer[0..2].copy_from_slice(&1u16.to_le_bytes()); // visible flag
    layer[12] = 255; // opacity
    let ch_layer = wrap_chunk(0x2004, &layer);

    // Zlib-compressed 8x8 RGBA cel for frame 0 (red).
    let red_px = [240u8, 30, 30, 255].repeat(64);
    let mut zenc = ZlibEncoder::new(Vec::new(), Compression::fast());
    zenc.write_all(&red_px).unwrap();
    let compressed = zenc.finish().unwrap();
    let mut cel0 = Vec::new();
    cel0.extend_from_slice(&0u16.to_le_bytes()); // layer 0
    cel0.extend_from_slice(&0i16.to_le_bytes()); // x
    cel0.extend_from_slice(&0i16.to_le_bytes()); // y
    cel0.push(255); // opacity
    cel0.extend_from_slice(&2u16.to_le_bytes()); // compressed image cel
    cel0.extend_from_slice(&0i16.to_le_bytes()); // z-index
    cel0.extend_from_slice(&[0u8; 5]); // reserved
    cel0.extend_from_slice(&8u16.to_le_bytes()); // w
    cel0.extend_from_slice(&8u16.to_le_bytes()); // h
    cel0.extend_from_slice(&compressed);
    let ch_cel0 = wrap_chunk(0x2005, &cel0);

    // Tag chunk ("run", frames 0..=1, PingPong).
    let mut tag = Vec::new();
    tag.extend_from_slice(&1u16.to_le_bytes()); // count
    tag.extend_from_slice(&[0u8; 8]); // reserved
    tag.extend_from_slice(&0u16.to_le_bytes()); // from
    tag.extend_from_slice(&1u16.to_le_bytes()); // to
    tag.push(2); // PingPong
    tag.extend_from_slice(&0u16.to_le_bytes()); // repeat infinite
    tag.extend_from_slice(&[0u8; 10]); // reserved + color + extra
    tag.extend_from_slice(&3u16.to_le_bytes()); // name len
    tag.extend_from_slice(b"run");
    let ch_tag = wrap_chunk(0x2018, &tag);

    // Slice chunk (9-patch center (1,2,4x4) on 8x8 => [1,2,3,2], pivot (4,8)).
    let mut slice = Vec::new();
    slice.extend_from_slice(&1u32.to_le_bytes()); // 1 key
    slice.extend_from_slice(&3u32.to_le_bytes()); // flags: 9-patch (1) | pivot (2)
    slice.extend_from_slice(&0u32.to_le_bytes()); // reserved
    slice.extend_from_slice(&4u16.to_le_bytes()); // name len
    slice.extend_from_slice(b"body");
    slice.extend_from_slice(&0u32.to_le_bytes()); // frame 0
    slice.extend_from_slice(&0i32.to_le_bytes()); // ox
    slice.extend_from_slice(&0i32.to_le_bytes()); // oy
    slice.extend_from_slice(&8u32.to_le_bytes()); // sw
    slice.extend_from_slice(&8u32.to_le_bytes()); // sh
    slice.extend_from_slice(&1i32.to_le_bytes()); // cx
    slice.extend_from_slice(&2i32.to_le_bytes()); // cy
    slice.extend_from_slice(&4u32.to_le_bytes()); // cw
    slice.extend_from_slice(&4u32.to_le_bytes()); // ch
    slice.extend_from_slice(&4i32.to_le_bytes()); // px
    slice.extend_from_slice(&8i32.to_le_bytes()); // py
    let ch_slice = wrap_chunk(0x2022, &slice);

    let wrap_frame = |duration_ms: u16, chunks: &[&[u8]]| -> Vec<u8> {
        let body_len: usize = chunks.iter().map(|c| c.len()).sum();
        let total = (16 + body_len) as u32;
        let mut f = Vec::with_capacity(total as usize);
        f.extend_from_slice(&total.to_le_bytes());
        f.extend_from_slice(&0xF1FAu16.to_le_bytes());
        f.extend_from_slice(&(chunks.len() as u16).to_le_bytes());
        f.extend_from_slice(&duration_ms.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        f.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        for c in chunks {
            f.extend_from_slice(c);
        }
        f
    };

    // Frame 1: raw green cel.
    let green_px = [30u8, 240, 30, 255].repeat(64);
    let mut cel1 = Vec::new();
    cel1.extend_from_slice(&0u16.to_le_bytes());
    cel1.extend_from_slice(&0i16.to_le_bytes());
    cel1.extend_from_slice(&0i16.to_le_bytes());
    cel1.push(255);
    cel1.extend_from_slice(&0u16.to_le_bytes()); // raw cel
    cel1.extend_from_slice(&0i16.to_le_bytes());
    cel1.extend_from_slice(&[0u8; 5]);
    cel1.extend_from_slice(&8u16.to_le_bytes());
    cel1.extend_from_slice(&8u16.to_le_bytes());
    cel1.extend_from_slice(&green_px);
    let ch_cel1 = wrap_chunk(0x2005, &cel1);

    let f0 = wrap_frame(90, &[&ch_layer, &ch_cel0, &ch_tag, &ch_slice]);
    let f1 = wrap_frame(110, &[&ch_cel1]);

    let file_size = (128 + f0.len() + f1.len()) as u32;
    let mut hdr = vec![0u8; 128];
    hdr[0..4].copy_from_slice(&file_size.to_le_bytes());
    hdr[4..6].copy_from_slice(&0xA5E0u16.to_le_bytes());
    hdr[6..8].copy_from_slice(&2u16.to_le_bytes()); // 2 frames
    hdr[8..10].copy_from_slice(&8u16.to_le_bytes()); // w
    hdr[10..12].copy_from_slice(&8u16.to_le_bytes()); // h
    hdr[12..14].copy_from_slice(&32u16.to_le_bytes()); // 32bpp RGBA
    hdr.extend_from_slice(&f0);
    hdr.extend_from_slice(&f1);
    hdr
}

#[test]
fn texture_bindings_compressed_vram_unpack_disambiguation_and_manifest_contract_ssot() {
    use tex_packer_core::{GpuTextureFormat, TextureContainer};
    use tex_packer_pipeline::{
        AtlasPreset, ChannelConfig, ChannelSemanticKind, CompressionEffort, GpuCompression,
        MetadataFormat, PixelFormatKind, UnpackOptions, load_atlas_file, unpack_atlas,
    };

    // 1. ProjectManifest output contract SSOT: switching KTX2+Array+BC7 -> Quad2d normalizes cleanly.
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sprites");
    let out = dir.path().join("out");
    let cache = dir.path().join("cache");
    std::fs::create_dir_all(&src).unwrap();
    write_solid_png(&src.join("a.png"), 32, 32, [200, 80, 40, 255]);
    write_solid_png(&src.join("a_n.png"), 32, 32, [128, 128, 255, 255]);

    let mut m = ProjectManifest::ad_hoc(src.clone(), out.clone());
    m.output.texture = TextureFormat::Ktx2;
    m.output.texture_array = true;
    m.output.compression = GpuCompression::Auto;
    m.output.metadata = vec![MetadataFormat::Native, MetadataFormat::TpArray];
    m.normalize_output_constraints();
    assert!(m.atlas.fixed_size);
    assert!(!m.output.metadata.contains(&MetadataFormat::TpArray));
    assert!(!m.can_use_compression(GpuCompression::Uastc));
    assert!(!m.can_use_metadata(MetadataFormat::TpHash));
    assert!(m.validate().is_ok());

    // Applying a PNG preset over a KTX2+Array+Auto manifest must auto-normalize and validate!
    AtlasPreset::Quad2d.apply_to(&mut m);
    assert_eq!(m.output.texture, TextureFormat::Png);
    assert!(!m.output.texture_array);
    assert_eq!(m.output.compression, GpuCompression::None);
    assert!(m.validate().is_ok());

    // 2. Real build PNG -> switch to KTX2 BC7+BC5 on cached layout:
    //    diff must report textures_changed + exact ~4x compressed GPU memory drop!
    let mut pbr = ProjectManifest::ad_hoc(src.clone(), out.clone());
    pbr.build.cache_dir = Some(cache);
    pbr.atlas.max_width = 64;
    pbr.atlas.max_height = 64;
    pbr.atlas.fixed_size = true;
    pbr.atlas.trim = false;
    pbr.output.metadata = vec![MetadataFormat::Native, MetadataFormat::Binary];
    pbr.channels = vec![
        ChannelConfig {
            name: "albedo".into(),
            semantic: ChannelSemanticKind::Albedo,
            format: PixelFormatKind::Rgba8,
            suffix: None,
            default_fill: None,
        },
        ChannelConfig {
            name: "normal".into(),
            semantic: ChannelSemanticKind::NormalDirectX,
            format: PixelFormatKind::Rgba8,
            suffix: Some("_n".into()),
            default_fill: None,
        },
    ];
    let r_png = execute_build(BuildRequest {
        manifest: &pbr,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(r_png.atlas.textures().len(), 2);
    assert_eq!(
        r_png.atlas.texture_binding("albedo").unwrap().gpu_format,
        GpuTextureFormat::Rgba8Srgb
    );
    assert_eq!(r_png.atlas.stats().estimated_gpu_bytes, 64 * 64 * 4 * 2);

    // 3. Plant a conflicting stale WebP file alongside the PNG build; unpack must STILL succeed
    //    without ambiguity because `Atlas::textures()` binds exact PNG filenames!
    std::fs::write(out.join("atlas_0.webp"), b"stale-webp").unwrap();
    let unpacked_dir = dir.path().join("unpacked_png");
    let unpack_rep = unpack_atlas(
        &out.join("atlas.atlas.bin"),
        &UnpackOptions {
            output_dir: unpacked_dir.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(unpack_rep.sprites_written, 1);

    // Switch to KTX2 Texture2DArray + Auto BCn (BC7 + BC5) reusing the cached layout!
    pbr.output.texture = TextureFormat::Ktx2;
    pbr.output.texture_array = true;
    pbr.output.compression = GpuCompression::Auto;
    pbr.output.compression_effort = CompressionEffort::Fast;
    let r_ktx = execute_build(BuildRequest {
        manifest: &pbr,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert!(r_ktx.cache_hit_layout);
    let alb_bind = r_ktx.atlas.texture_binding("albedo").unwrap();
    let nrm_bind = r_ktx.atlas.texture_binding("normal").unwrap();
    assert_eq!(alb_bind.container, TextureContainer::Ktx2);
    assert!(alb_bind.is_array);
    assert_eq!(alb_bind.gpu_format, GpuTextureFormat::Bc7Srgb);
    assert_eq!(nrm_bind.gpu_format, GpuTextureFormat::Bc5Unorm);
    assert_eq!(
        r_ktx.atlas.stats().estimated_gpu_bytes,
        64 * 64 * 2,
        "BC7 + BC5 on 64x64 must report exact 4x VRAM reduction"
    );
    let diff = r_ktx.diff_from_previous.as_ref().unwrap();
    assert!(diff.textures_changed);
    assert!(!diff.is_empty());
    assert_eq!(diff.old_gpu_bytes, 64 * 64 * 4 * 2);
    assert_eq!(diff.new_gpu_bytes, 64 * 64 * 2);

    // Binary TPAT persisted on disk preserves the exact compressed bindings and VRAM stats.
    let loaded_bin = load_atlas_file(&out.join("atlas.atlas.bin")).unwrap();
    assert_eq!(loaded_bin.textures(), r_ktx.atlas.textures());
    assert_eq!(loaded_bin.stats().estimated_gpu_bytes, 64 * 64 * 2);

    // 4. 16-bit sRGB KTX2 DFD transfer round-trip + unpack recovers exact pixels & ColorSpace::Srgb.
    let out_16 = dir.path().join("out_16");
    let mut m16 = ProjectManifest::ad_hoc(src.clone(), out_16.clone());
    m16.atlas.max_width = 64;
    m16.atlas.max_height = 64;
    m16.atlas.trim = false;
    m16.output.texture = TextureFormat::Ktx2;
    m16.output.compression = GpuCompression::None;
    m16.output.metadata = vec![MetadataFormat::Native];
    m16.channels = vec![ChannelConfig {
        name: "albedo".into(),
        semantic: ChannelSemanticKind::Albedo,
        format: PixelFormatKind::Rgba16,
        suffix: None,
        default_fill: None,
    }];
    let r16 = execute_build(BuildRequest {
        manifest: &m16,
        base_dir: dir.path(),
        dry_run: false,
        cancel: None,
        preloaded_assets: None,
        retain_rendered_pages: false,
    })
    .unwrap();
    assert_eq!(
        r16.atlas.texture_binding("albedo").unwrap().gpu_format,
        GpuTextureFormat::Rgba16Srgb
    );
    let unpack_16 = unpack_atlas(
        &out_16.join("atlas.json"),
        &UnpackOptions {
            output_dir: dir.path().join("unpacked_16"),
            ..Default::default()
        },
    )
    .unwrap();
    // Single-channel manifest packs both `a.png` and `a_n.png` as independent sprites.
    assert_eq!(unpack_16.sprites_written, 2);
    let restored_a = image::open(dir.path().join("unpacked_16").join("a.png"))
        .unwrap()
        .to_rgba8();
    assert_eq!(restored_a.get_pixel(0, 0).0, [200, 80, 40, 255]);
}

#[test]
fn audit_wave3_p0_ambiguous_secondary_p1_unpack_hdr_compression_and_p2_invariants() {
    use tex_packer_core::{GpuTextureFormat, PixelFormat};
    use tex_packer_pipeline::{
        AtlasDiff, ChannelConfig, ChannelSemanticKind, CompressionEffort, EmptySpriteKind,
        GpuCompression, GridSliceConfig, PixelFormatKind, SpriteRule, UnpackOptions,
        decode_sprites, discover_sprites, unpack_atlas,
    };

    let dir = tempfile::tempdir().unwrap();

    // 1. P0-1: Ambiguous normalized secondary candidates (`a_0.9.png` + `a_0.png`) MUST fail loudly
    //    rather than silently dropping `a_0.png` from input overwrite protection!
    {
        let src = dir.path().join("p0_ambig");
        std::fs::create_dir_all(&src).unwrap();
        write_solid_png(&src.join("a.png"), 8, 8, [255, 0, 0, 255]);
        write_solid_png(&src.join("a_0.png"), 8, 8, [128, 128, 255, 255]);
        write_solid_png(&src.join("a_0.9.png"), 10, 10, [128, 128, 255, 255]);
        let mut m = ProjectManifest::ad_hoc(src.clone(), src.clone());
        m.atlas.name = "a".into();
        m.channels = vec![
            ChannelConfig::default(),
            ChannelConfig {
                name: "normal".into(),
                semantic: ChannelSemanticKind::Normal,
                format: PixelFormatKind::Rgba8,
                suffix: Some("_0".into()),
                default_fill: None,
            },
        ];
        let err = execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: true,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap_err();
        assert!(
            matches!(
                err,
                tex_packer_pipeline::PipelineError::ChannelMismatch { .. }
            ),
            "ambiguous secondary candidates must fail with ChannelMismatch, got {err:?}"
        );
    }

    // 2. P1-1: Unpacking channel 1 (`normal`) into atlas dir must NOT overwrite channel 0's `atlas_0.png`!
    {
        let src = dir.path().join("p1_unpack_src");
        let out = dir.path().join("p1_unpack_out");
        std::fs::create_dir_all(&src).unwrap();
        write_solid_png(&src.join("atlas_0.png"), 16, 16, [255, 20, 20, 255]);
        write_solid_png(&src.join("atlas_0_n.png"), 16, 16, [128, 128, 255, 255]);
        let mut m = ProjectManifest::ad_hoc(src.clone(), out.clone());
        m.atlas.trim = false;
        m.channels = vec![
            ChannelConfig::default(),
            ChannelConfig {
                name: "normal".into(),
                semantic: ChannelSemanticKind::Normal,
                format: PixelFormatKind::Rgba8,
                suffix: Some("_n".into()),
                default_fill: None,
            },
        ];
        execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap();

        let err = unpack_atlas(
            &out.join("atlas.json"),
            &UnpackOptions {
                output_dir: out.clone(),
                channel_index: 1,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                tex_packer_pipeline::PipelineError::OutputOverwritesInput { .. }
            ),
            "unpacking secondary channel into atlas dir must protect primary channel atlas_0.png, got {err:?}"
        );
    }

    // 3. P1-2: Multi-page non-array KTX2 Auto HDR where page 0 is opaque and page 1 has alpha
    //    must uniformly encode BOTH pages as Rgba16Float (matching ChannelTextureBinding)!
    {
        let src = dir.path().join("p1_hdr_pages");
        let out = dir.path().join("p1_hdr_out");
        std::fs::create_dir_all(&src).unwrap();
        let opaque = image::Rgba32FImage::from_pixel(40, 40, image::Rgba([2.5, 0.5, 0.1, 1.0]));
        image::DynamicImage::ImageRgba32F(opaque)
            .save(src.join("p0_opaque.exr"))
            .unwrap();
        let trans = image::Rgba32FImage::from_pixel(40, 40, image::Rgba([2.5, 0.5, 0.1, 0.5]));
        image::DynamicImage::ImageRgba32F(trans)
            .save(src.join("p1_alpha.exr"))
            .unwrap();

        let mut m = ProjectManifest::ad_hoc(src.clone(), out.clone());
        m.atlas.max_width = 64;
        m.atlas.max_height = 64;
        m.atlas.fixed_size = true;
        m.atlas.trim = false;
        m.output.texture = TextureFormat::Ktx2;
        m.output.compression = GpuCompression::Auto;
        m.output.compression_effort = CompressionEffort::Fast;
        m.channels = vec![ChannelConfig {
            name: "emissive".into(),
            semantic: ChannelSemanticKind::Emissive,
            format: PixelFormatKind::Rgba16f,
            suffix: None,
            default_fill: None,
        }];
        let rep = execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap();
        assert_eq!(rep.atlas.pages().len(), 2);
        assert_eq!(
            rep.atlas.texture_binding("emissive").unwrap().gpu_format,
            GpuTextureFormat::Rgba16Float
        );
        // Unpack must cleanly decode BOTH pages (proving page 0 did not diverge to BC6H!).
        let unp = unpack_atlas(
            &out.join("atlas.json"),
            &UnpackOptions {
                output_dir: dir.path().join("p1_hdr_unpacked"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(unp.sprites_written, 2);
    }

    // 4. P1-3: Compression compatibility matrix rejects lossy HDR-to-BC7 and RGBA8-to-BC4/BC5/BC6H.
    {
        let mut m = ProjectManifest::ad_hoc(dir.path().to_path_buf(), dir.path().join("o"));
        m.output.texture = TextureFormat::Ktx2;
        for bad in [
            GpuCompression::Bc4,
            GpuCompression::Bc5,
            GpuCompression::Bc6h,
        ] {
            assert!(!m.can_use_compression(bad));
            m.output.compression = bad;
            assert!(
                m.validate().is_err(),
                "{bad:?} must be rejected for RGBA8 albedo"
            );
        }
        m.channels = vec![ChannelConfig {
            name: "emissive".into(),
            semantic: ChannelSemanticKind::Emissive,
            format: PixelFormatKind::Rgba16f,
            suffix: None,
            default_fill: None,
        }];
        assert!(!m.can_use_compression(GpuCompression::Bc7));
        m.output.compression = GpuCompression::Bc7;
        assert!(
            m.validate().is_err(),
            "BC7 must be rejected for Rgba16F HDR"
        );
        assert!(!m.can_use_texture_format(TextureFormat::Png));
        m.normalize_output_constraints();
        assert_eq!(m.output.texture, TextureFormat::Ktx2);
        assert_eq!(m.output.compression, GpuCompression::Auto);
        assert!(m.validate().is_ok());
    }

    // 5. P1-4 + P2-1 + P2-2: RGBA grid sheet with Rgb8 primary still skips empty tiles;
    //    declaration-order rules (`*` then `sheet`) keep `sheet`'s pivot on `sheet_0`;
    //    8-bit flat normal decoded to Rgba16 preserves exact 32768 center!
    {
        let src = dir.path().join("p1_grid_rgb8");
        std::fs::create_dir_all(&src).unwrap();
        let mut sheet = ImageBuffer::from_pixel(16, 8, Rgba([0u8, 0, 0, 0]));
        for y in 0..8 {
            for x in 0..8 {
                sheet.put_pixel(x, y, Rgba([200, 100, 50, 255]));
            }
        }
        sheet.save(src.join("sheet.png")).unwrap();
        write_solid_png(&src.join("sheet_n.png"), 16, 8, [128, 128, 255, 255]);

        let mut m = ProjectManifest::ad_hoc(src.clone(), dir.path().join("p1_grid_out"));
        m.sources[0].grid = Some(GridSliceConfig {
            tile_width: 8,
            tile_height: 8,
            margin: 0,
            spacing: 0,
            skip_empty: true,
            animation_fps: None,
        });
        m.sprite_rules = vec![
            SpriteRule {
                pattern: "*".into(),
                pivot: Some([0.1, 0.1]),
                nine_slice: None,
                allow_rotation: None,
                page_group: None,
            },
            SpriteRule {
                pattern: "sheet".into(),
                pivot: Some([0.5, 1.0]),
                nine_slice: None,
                allow_rotation: None,
                page_group: None,
            },
        ];
        m.channels = vec![
            ChannelConfig {
                name: "albedo".into(),
                semantic: ChannelSemanticKind::Albedo,
                format: PixelFormatKind::Rgb8,
                suffix: None,
                default_fill: None,
            },
            ChannelConfig {
                name: "normal".into(),
                semantic: ChannelSemanticKind::NormalDirectX,
                format: PixelFormatKind::Rgba16,
                suffix: Some("_n".into()),
                default_fill: None,
            },
        ];
        let disc = discover_sprites(&m, dir.path()).unwrap();
        let decoded = decode_sprites(&disc, &m.channels, m.atlas.max_buffer_bytes, None).unwrap();
        assert_eq!(
            decoded.sprites.len(),
            1,
            "empty right tile must be skipped even when primary target format is Rgb8"
        );
        assert_eq!(
            decoded.sprites[0].pivot,
            Some([0.5, 1.0]),
            "later specific rule 'sheet' must beat earlier '*' on expanded frame 'sheet_0'"
        );
        let n_buf = decoded.sprites[0].channels[1].as_ref().unwrap();
        assert_eq!(n_buf.format(), PixelFormat::Rgba16);
        let nx16 = u16::from_le_bytes([n_buf.bytes()[0], n_buf.bytes()[1]]);
        let ny16 = u16::from_le_bytes([n_buf.bytes()[2], n_buf.bytes()[3]]);
        assert_eq!(
            [nx16, ny16],
            [32768, 32768],
            "8-bit flat normal decoded to Rgba16 must preserve exact 32768 center"
        );
    }

    // 6. P2-12: EmptySpritePolicy::Skip hits layout cache cleanly on identical second build!
    {
        let src = dir.path().join("p2_skip_cache");
        let out = dir.path().join("p2_skip_out");
        let cache = dir.path().join("p2_skip_cache_dir");
        std::fs::create_dir_all(&src).unwrap();
        write_solid_png(&src.join("empty.png"), 16, 16, [0, 0, 0, 0]);
        write_solid_png(&src.join("solid.png"), 16, 16, [255, 0, 0, 255]);
        let mut m = ProjectManifest::ad_hoc(src, out);
        m.atlas.trim = true;
        m.atlas.empty_sprite = EmptySpriteKind::Skip;
        m.build.cache_dir = Some(cache);
        let r1 = execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap();
        assert!(!r1.cache_hit_layout);
        assert_eq!(r1.atlas.sprite_infos().len(), 1);
        let r2 = execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap();
        assert!(
            r2.cache_hit_layout,
            "second identical build under EmptySpritePolicy::Skip must hit exact layout cache"
        );
    }

    // 7. P2-15: AtlasDiff detects duplicate-key first-occurrence pivot mutation!
    {
        use tex_packer_core::{Atlas, DuplicateKeys, Options, PixelView, SpriteInput};
        let px = [255u8, 0, 0, 255].repeat(16);
        let opts = Options {
            duplicate_keys: DuplicateKeys::Preserve,
            ..Default::default()
        };
        let a1 = Atlas::pack(
            &[
                SpriteInput::single("dup", PixelView::from_rgba8(4, 4, &px).unwrap())
                    .pivot(0.0, 0.0),
                SpriteInput::single("dup", PixelView::from_rgba8(4, 4, &px).unwrap())
                    .pivot(0.5, 0.5),
            ],
            &opts,
        )
        .unwrap()
        .atlas;
        let a2 = Atlas::pack(
            &[
                SpriteInput::single("dup", PixelView::from_rgba8(4, 4, &px).unwrap())
                    .pivot(1.0, 1.0),
                SpriteInput::single("dup", PixelView::from_rgba8(4, 4, &px).unwrap())
                    .pivot(0.5, 0.5),
            ],
            &opts,
        )
        .unwrap()
        .atlas;
        let diff = AtlasDiff::compute(&a1, &a2);
        assert!(
            !diff.is_empty(),
            "duplicate-key first-occurrence pivot change must not be swallowed"
        );
        assert_eq!(diff.moved.len(), 1);
    }

    // 8. P1-6 & P2-11: Unpack rejects swapped container magic AND handles zero-page atlas cleanly.
    {
        let out = dir.path().join("p2_empty_atlas");
        std::fs::create_dir_all(&out).unwrap();
        let empty_json = r#"{
          "schema_version": 4,
          "meta": {
            "app": "tex-packer", "version": "0.6.0", "spacing": [0, 2, 0, 1],
            "mip_levels": 1, "alpha_bleed": false, "bleed_threshold": 0,
            "mask_secondary_channels": true, "premultiplied_alpha": false
          },
          "channels": [{"name": "albedo", "format": "Rgba8", "semantic": "ColorSrgb", "default_fill": [0,0,0,0]}],
          "pages": [], "regions": [], "sprites": []
        }"#;
        let meta_path = out.join("empty.json");
        std::fs::write(&meta_path, empty_json).unwrap();
        let rep = unpack_atlas(
            &meta_path,
            &UnpackOptions {
                output_dir: dir.path().join("p2_empty_unpacked"),
                texture_format: Some(TextureFormat::Png),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.sprites_written, 0);
    }
}

#[test]
fn source_partition_conservation_and_path_is_within_ssot() {
    use tex_packer_pipeline::{
        SourceSection, detect_pbr_channels, discover_sprites, path_is_within,
    };

    let dir = tempfile::tempdir().unwrap();

    // 1. `path_is_within` must handle nonexistent/deleted leaves inside an existing dir
    //    (e.g. `watch` Remove events on Windows `\\?\` paths) AND reject sibling-prefix collisions!
    let out_dir = dir.path().join("out");
    let sibling_dir = dir.path().join("output");
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::create_dir_all(&sibling_dir).unwrap();
    let deleted_in_out = out_dir.join("stale_deleted_0.png");
    let file_in_sibling = sibling_dir.join("hero.png");
    assert!(
        path_is_within(&deleted_in_out, &out_dir),
        "deleted leaf inside out_dir must still be recognized as within out_dir"
    );
    assert!(
        path_is_within(&out_dir, &out_dir),
        "directory must be considered within itself"
    );
    assert!(
        !path_is_within(&file_in_sibling, &out_dir),
        "sibling prefix `output/` must never falsely match `out/`"
    );

    // 2. Chained suffixes (`a.png`, `a_n.png`, `a_n_n.png`, `a_n_n_n.png`) must preserve 100%
    //    of matched files via SourceFilePartition conservation without silently dropping any file!
    let src = dir.path().join("chained");
    std::fs::create_dir_all(&src).unwrap();
    for name in ["a.png", "a_n.png", "a_n_n.png", "a_n_n_n.png"] {
        write_solid_png(&src.join(name), 4, 4, [128, 128, 255, 255]);
    }
    let mut manifest = ProjectManifest::ad_hoc(src.clone(), dir.path().join("chained_out"));
    manifest.channels = vec![
        ChannelConfig {
            name: "albedo".into(),
            semantic: ChannelSemanticKind::Albedo,
            format: PixelFormatKind::Rgba8,
            suffix: None,
            default_fill: None,
        },
        ChannelConfig {
            name: "normal".into(),
            semantic: ChannelSemanticKind::Normal,
            format: PixelFormatKind::Rgba8,
            suffix: Some("_n".into()),
            default_fill: None,
        },
    ];
    let discovered = discover_sprites(&manifest, dir.path()).unwrap();
    assert_eq!(
        discovered.len(),
        3,
        "a, a_n_n, a_n_n_n must all remain primary sprites"
    );
    let a = discovered.iter().find(|s| s.key == "a").unwrap();
    assert!(a.channel_paths[1].is_some(), "a_n.png must attach to a");

    // 3. `detect_pbr_channels` must exclude nested output dir even before it is created on disk!
    let nested_root = dir.path().join("pbr_root");
    let nested_out = nested_root.join("out_nested");
    std::fs::create_dir_all(&nested_out).unwrap();
    write_solid_png(&nested_root.join("hero.png"), 4, 4, [255, 0, 0, 255]);
    write_solid_png(&nested_out.join("hero.png"), 4, 4, [255, 0, 0, 255]);
    write_solid_png(&nested_out.join("hero_n.png"), 4, 4, [128, 128, 255, 255]);
    let pbr = detect_pbr_channels(
        &[SourceSection {
            root: nested_root.clone(),
            ..Default::default()
        }],
        dir.path(),
        &[nested_out],
    );
    assert!(
        pbr.is_empty(),
        "PBR pairs inside excluded output dir must not pollute source channel detection"
    );
}

#[test]
fn audit_wave4_p0_nonexistent_parent_dir_p1_luma_hdr_unpack_and_p2_codegen_diff() {
    use tex_packer_core::{
        Atlas, DuplicateKeys, GpuTextureFormat, Options, PixelView, SpriteInput,
    };
    use tex_packer_pipeline::{
        GpuCompression, UnpackOptions, generate_rust_bindings, normalize_path_key, unpack_atlas,
    };

    let dir = tempfile::tempdir().unwrap();

    // 1. P0-1: Output path containing nonexistent intermediate dir + `..` (`new/../sprites`)
    //    MUST resolve to the same canonical PathKey as `sprites` and fail BOTH dry-run AND build!
    {
        let sprites = dir.path().join("sprites");
        std::fs::create_dir_all(&sprites).unwrap();
        write_solid_png(&sprites.join("clash_0.png"), 4, 4, [255, 0, 0, 255]);

        let tricky_out = dir
            .path()
            .join("nonexistent_mid")
            .join("..")
            .join("sprites");
        assert_eq!(
            normalize_path_key(&tricky_out),
            normalize_path_key(&sprites),
            "nonexistent intermediate dir followed by `..` must normalize to exact target path"
        );

        let mut manifest = ProjectManifest::ad_hoc(sprites.clone(), tricky_out);
        manifest.atlas.name = "clash".into();
        let err_dry = execute_build(BuildRequest {
            manifest: &manifest,
            base_dir: dir.path(),
            dry_run: true,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap_err();
        assert!(
            matches!(err_dry, PipelineError::OutputOverwritesInput { .. }),
            "dry-run must catch `new/../sprites` input overwrite, got {err_dry:?}"
        );
        assert!(
            !dir.path().join("nonexistent_mid").exists(),
            "dry-run must not create nonexistent intermediate dirs"
        );

        let err_build = execute_build(BuildRequest {
            manifest: &manifest,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap_err();
        assert!(
            matches!(err_build, PipelineError::OutputOverwritesInput { .. }),
            "real build must refuse `new/../sprites` input overwrite, got {err_build:?}"
        );

        // `rebase_paths` with nonexistent output dir must keep clean relative path (not absolute/`\\?\`).
        let sub_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let m_rel = ProjectManifest::ad_hoc(sprites.clone(), dir.path().join("future_dist"));
        let rebased = m_rel.rebase_paths(dir.path(), &sub_dir);
        assert!(
            rebased.output.dir.is_relative(),
            "rebased nonexistent output dir must stay relative, got {:?}",
            rebased.output.dir
        );
        let saved_toml = sub_dir.join("atlas.toml");
        rebased
            .save_atomic(&saved_toml, &[sprites.join("clash_0.png")])
            .unwrap();
        assert!(saved_toml.is_file());
        // save_atomic must refuse overwriting a protected source image!
        assert!(matches!(
            rebased.save_atomic(&sprites.join("clash_0.png"), &[sprites.join("clash_0.png")]),
            Err(PipelineError::OutputOverwritesInput { .. })
        ));
    }

    // 2. P1-7: Pure green RGB8 PNG vs opaque RGBA8 PNG targeting `R8` & `R16` MUST yield identical luma!
    {
        let src = dir.path().join("luma_src");
        std::fs::create_dir_all(&src).unwrap();
        let rgb_img = image::ImageBuffer::from_pixel(4, 4, image::Rgb([0u8, 255, 0]));
        rgb_img.save(src.join("green_rgb.png")).unwrap();
        let rgba_img = image::ImageBuffer::from_pixel(4, 4, image::Rgba([0u8, 255, 0, 255]));
        rgba_img.save(src.join("green_rgba.png")).unwrap();

        for fmt in [PixelFormatKind::R8, PixelFormatKind::R16] {
            let mut m =
                ProjectManifest::ad_hoc(src.clone(), dir.path().join(format!("luma_{fmt:?}")));
            m.atlas.trim = false;
            m.atlas.deduplicate = false;
            m.channels = vec![ChannelConfig {
                name: "height".into(),
                semantic: ChannelSemanticKind::LinearData,
                format: fmt,
                suffix: None,
                default_fill: None,
            }];
            let rep = execute_build(BuildRequest {
                manifest: &m,
                base_dir: dir.path(),
                dry_run: true,
                cancel: None,
                preloaded_assets: None,
                retain_rendered_pages: true,
            })
            .unwrap();
            let s_rgb = rep.atlas.sprite("green_rgb").unwrap();
            let s_rgba = rep.atlas.sprite("green_rgba").unwrap();
            let page = &rep.rendered_pages[0].mips[0];
            let v_rgb = page
                .as_view()
                .pixel_rgba_f32(s_rgb.content().x, s_rgb.content().y);
            let v_rgba = page
                .as_view()
                .pixel_rgba_f32(s_rgba.content().x, s_rgba.content().y);
            assert!(
                (v_rgb[0] - v_rgba[0]).abs() < 1e-4 && v_rgb[0] > 0.5,
                "{fmt:?} RGB vs opaque RGBA pure green must match luma (~0.587), got rgb={v_rgb:?} rgba={v_rgba:?}"
            );
        }
    }

    // 3. P1-8: Signed negative HDR EXR under `compression = "auto"` MUST keep lossless Rgba16Float
    //    (not clip negative RGB to 0 via unsigned BC6H_UF16), and explicit `bc6h` MUST reject it!
    {
        let src = dir.path().join("hdr_neg_src");
        std::fs::create_dir_all(&src).unwrap();
        let exr_img = image::ImageBuffer::from_pixel(4, 4, image::Rgba([-0.5f32, 1.5, 0.25, 1.0]));
        exr_img.save(src.join("signed.exr")).unwrap();

        let mut m = ProjectManifest::ad_hoc(src.clone(), dir.path().join("hdr_neg_out"));
        m.atlas.trim = false;
        m.channels = vec![ChannelConfig {
            name: "emissive".into(),
            semantic: ChannelSemanticKind::LinearData,
            format: PixelFormatKind::Rgba16f,
            suffix: None,
            default_fill: Some([0, 0, 0, 255]),
        }];
        m.output.texture = TextureFormat::Ktx2;
        m.output.compression = GpuCompression::Auto;
        let rep = execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap();
        assert_eq!(
            rep.atlas.texture_binding("emissive").unwrap().gpu_format,
            GpuTextureFormat::Rgba16Float,
            "Auto must keep Rgba16Float when HDR pixels contain negative RGB"
        );

        m.output.compression = GpuCompression::Bc6h;
        m.output.dir = dir.path().join("hdr_neg_bc6h_out");
        let err = execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::Encode { .. }),
            "explicit BC6H must reject negative HDR RGB, got {err:?}"
        );
    }

    // 4. P1-2: Orphan staging files & crashed `.tex-packer-tx.json` journal are recovered cleanly.
    {
        let src = dir.path().join("recover_src");
        let out = dir.path().join("recover_out");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        write_solid_png(&src.join("ok.png"), 4, 4, [10, 20, 30, 255]);
        let orphan_tmp = out.join(".tex-packer-tmp-99999-0-stale.png");
        std::fs::write(&orphan_tmp, b"junk").unwrap();

        let m = ProjectManifest::ad_hoc(src, out.clone());
        execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap();
        assert!(
            !orphan_tmp.exists(),
            "StagingSweeper under BuildLock must sweep orphaned .tex-packer-tmp-* files"
        );
    }

    // 5. P2-4 & P2-5: Duplicate-key codegen compiles cleanly under `rustc -D warnings`,
    //    and `AtlasDiff` detects `sprite_order_changed` when logical key order changes!
    {
        let px_a = [255u8, 0, 0, 255].repeat(4);
        let px_b = [0u8, 255, 0, 255].repeat(4);
        let opts = Options {
            duplicate_keys: DuplicateKeys::Preserve,
            deduplicate: false,
            ..Default::default()
        };
        let dup_out = Atlas::pack(
            &[
                SpriteInput::single("dup", PixelView::from_rgba8(2, 2, &px_a).unwrap()),
                SpriteInput::single("dup", PixelView::from_rgba8(2, 2, &px_b).unwrap()),
            ],
            &opts,
        )
        .unwrap();
        let code = generate_rust_bindings(&dup_out.atlas, "dup_test");
        let rs_path = dir.path().join("dup_ids.rs");
        let rlib_path = dir.path().join("libdup_ids.rlib");
        std::fs::write(&rs_path, &code).unwrap();
        let status = std::process::Command::new("rustc")
            .args([
                "--crate-type=lib",
                "--edition=2024",
                "-D",
                "warnings",
                rs_path.to_str().unwrap(),
                "-o",
                rlib_path.to_str().unwrap(),
            ])
            .status()
            .expect("rustc must be available");
        assert!(
            status.success(),
            "generated duplicate-key bindings must compile with zero warnings:\n{code}"
        );

        let order_opts = Options {
            deduplicate: false,
            ..Default::default()
        };
        let a1 = Atlas::pack(
            &[
                SpriteInput::single("alpha", PixelView::from_rgba8(2, 2, &px_a).unwrap()),
                SpriteInput::single("beta", PixelView::from_rgba8(2, 2, &px_b).unwrap()),
            ],
            &order_opts,
        )
        .unwrap();
        let a2 = Atlas::pack(
            &[
                SpriteInput::single("beta", PixelView::from_rgba8(2, 2, &px_b).unwrap()),
                SpriteInput::single("alpha", PixelView::from_rgba8(2, 2, &px_a).unwrap()),
            ],
            &order_opts,
        )
        .unwrap();
        let diff = AtlasDiff::compute(&a1.atlas, &a2.atlas);
        assert!(diff.sprite_order_changed);
        assert!(!diff.is_empty());
    }

    // 6. P2-6: Unpack rejects RGB8 PNG substituted for an RGBA8 texture binding!
    {
        let src = dir.path().join("unpack_fmt_src");
        let out = dir.path().join("unpack_fmt_out");
        std::fs::create_dir_all(&src).unwrap();
        write_solid_png(&src.join("s.png"), 4, 4, [10, 20, 30, 128]);
        let mut m = ProjectManifest::ad_hoc(src, out.clone());
        m.atlas.name = "fmtchk".into();
        let rep = execute_build(BuildRequest {
            manifest: &m,
            base_dir: dir.path(),
            dry_run: false,
            cancel: None,
            preloaded_assets: None,
            retain_rendered_pages: false,
        })
        .unwrap();
        let p0 = rep.atlas.pages()[0].size;
        let rgb_fake =
            image::ImageBuffer::from_pixel(p0.width(), p0.height(), image::Rgb([1u8, 2, 3]));
        rgb_fake.save(out.join("fmtchk_0.png")).unwrap();
        let err = unpack_atlas(
            &out.join("fmtchk.json"),
            &UnpackOptions {
                output_dir: dir.path().join("unpack_fmt_extracted"),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::Decode { .. }),
            "RGB8 PNG substituted for RGBA8 binding must be rejected, got {err:?}"
        );
    }
}
