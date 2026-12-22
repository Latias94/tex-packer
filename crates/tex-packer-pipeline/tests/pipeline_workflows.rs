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

    // Compare against a completely cold Reproducible build with no cache: must match bit-for-bit!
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
    assert_eq!(r3.atlas, r_cold.atlas);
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
