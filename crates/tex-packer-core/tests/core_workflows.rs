use tex_packer_core::runtime::{AtlasUpdate, RuntimeAtlas, RuntimeAtlasOptions};
use tex_packer_core::{
    AlphaMode, Atlas, ChannelSpec, ColorSpace, DynamicAllocatorKind, EmptySpritePolicy, Extent,
    GutterMode, Options, Orientation, PageConstraint, PixelBuffer, PixelFormat, PixelView,
    PolygonOptions, Rect, RotationPolicy, SamplingOptions, Spacing, SpriteInput, TexPackerError,
    TrimMode,
};

fn solid_rgba(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        out.extend_from_slice(&color);
    }
    out
}

#[test]
fn true_trimmed_semantics_and_transparent_pixel_policy() {
    // 1. Fully opaque sprite -> trimmed() MUST be false!
    let opaque = solid_rgba(16, 16, [200, 100, 50, 255]);
    // 2. Bordered sprite (2px transparent border around 4x4 center) -> trimmed() MUST be true!
    let mut bordered = solid_rgba(8, 8, [0, 0, 0, 0]);
    for y in 2..6 {
        for x in 2..6 {
            let off = ((y * 8 + x) * 4) as usize;
            bordered[off..off + 4].copy_from_slice(&[10, 220, 30, 255]);
        }
    }
    // 3. Sub-threshold transparent sprite with non-zero alpha=5 at (0,0) -> TransparentPixel MUST render [0,0,0,0]!
    let faint = solid_rgba(8, 8, [255, 0, 0, 5]);

    let sprites = [
        SpriteInput::single("opaque", PixelView::from_rgba8(16, 16, &opaque).unwrap()),
        SpriteInput::single("bordered", PixelView::from_rgba8(8, 8, &bordered).unwrap()),
        SpriteInput::single("faint", PixelView::from_rgba8(8, 8, &faint).unwrap()),
    ];
    let opts = Options {
        page: PageConstraint::fit_within(Extent::new(128, 128).unwrap()),
        trim: TrimMode::Alpha {
            threshold: 10,
            empty: EmptySpritePolicy::TransparentPixel,
        },
        ..Default::default()
    };

    let out = Atlas::pack(&sprites, &opts).unwrap();
    let s_opaque = out.atlas.sprite("opaque").unwrap();
    let s_bordered = out.atlas.sprite("bordered").unwrap();
    let s_faint = out.atlas.sprite("faint").unwrap();

    assert!(
        !s_opaque.trimmed(),
        "fully opaque sprite must NOT be marked trimmed"
    );
    assert!(
        s_bordered.trimmed(),
        "bordered sprite must be marked trimmed"
    );
    assert_eq!(s_bordered.source().crop, Rect::new(2, 2, 4, 4));
    assert!(s_faint.trimmed());
    assert_eq!(s_faint.content().w, 1);
    assert_eq!(s_faint.content().h, 1);

    // Verify rendered pixel for `faint` is genuine [0, 0, 0, 0] rather than leaking [255, 0, 0, 5]!
    let page = out.page(s_faint.page_index(), "albedo").unwrap().base();
    let px = page
        .as_view()
        .pixel_rgba(s_faint.content().x, s_faint.content().y);
    assert_eq!(px, [0, 0, 0, 0]);
}

#[test]
fn multichannel_pbr_shared_layout_dedup_and_normal_rotation_safety() {
    let albedo = solid_rgba(16, 8, [180, 90, 40, 255]);
    // Distinct normal maps for sprites with IDENTICAL albedo!
    let normal_a = solid_rgba(16, 8, [200, 128, 255, 255]);
    let normal_b = solid_rgba(16, 8, [60, 128, 255, 255]);
    let orm_rgb8 = [255u8, 120, 0].repeat(16 * 8); // Zero-copy RGB8!

    let sprites = [
        SpriteInput::multi("wall_a")
            .channel("albedo", PixelView::from_rgba8(16, 8, &albedo).unwrap())
            .channel("normal", PixelView::from_rgba8(16, 8, &normal_a).unwrap())
            .channel("orm", PixelView::from_rgb8(16, 8, &orm_rgb8).unwrap()),
        // Same albedo + DIFFERENT normal -> MUST NOT deduplicate!
        SpriteInput::multi("wall_b")
            .channel("albedo", PixelView::from_rgba8(16, 8, &albedo).unwrap())
            .channel("normal", PixelView::from_rgba8(16, 8, &normal_b).unwrap()),
        // Exact same albedo + same normal + same orm -> MUST deduplicate with wall_a!
        SpriteInput::multi("wall_a_alias")
            .channel("albedo", PixelView::from_rgba8(16, 8, &albedo).unwrap())
            .channel("normal", PixelView::from_rgba8(16, 8, &normal_a).unwrap())
            .channel("orm", PixelView::from_rgb8(16, 8, &orm_rgb8).unwrap()),
    ];

    // Safe normal mode (`swizzle_on_rotate = false`): rotation must automatically be locked upright!
    let opts = Options {
        page: PageConstraint::fit_within(Extent::new(128, 128).unwrap()),
        channels: vec![
            ChannelSpec::albedo(),
            ChannelSpec::normal(false),
            ChannelSpec::orm(),
        ],
        rotation: RotationPolicy::Allowed,
        ..Default::default()
    };

    let out = Atlas::pack(&sprites, &opts).unwrap();
    let st = out.stats();
    assert_eq!(st.num_channels, 3);
    assert_eq!(st.num_sprites, 3);
    assert_eq!(
        st.num_regions, 2,
        "wall_a and wall_b must NOT deduplicate across differing normals"
    );
    assert_eq!(st.num_aliases, 1, "wall_a_alias must share wall_a's region");

    // Normal maps with swizzle=false must stay Upright!
    for view in out.atlas.sprites() {
        assert_eq!(view.orientation(), Orientation::Upright);
    }

    // Missing optional `orm` channel on `wall_b` must render ChannelSpec::orm().default_fill = [255, 255, 0, 255]!
    let wall_b = out.atlas.sprite("wall_b").unwrap();
    let orm_page = out.page(wall_b.page_index(), "orm").unwrap().base();
    assert_eq!(
        orm_page
            .as_view()
            .pixel_rgba(wall_b.content().x, wall_b.content().y),
        [255, 255, 0, 255]
    );
}

#[test]
fn normal_swizzle_on_rotate_transforms_tangent_xy_when_enabled() {
    // Force 90° CW rotation on a 16x4 sprite inside a 6x18 page.
    let albedo = solid_rgba(16, 4, [255, 255, 255, 255]);
    let normal = solid_rgba(16, 4, [200, 100, 255, 255]);
    let sprites = [SpriteInput::multi("beam")
        .channel("albedo", PixelView::from_rgba8(16, 4, &albedo).unwrap())
        .channel("normal", PixelView::from_rgba8(16, 4, &normal).unwrap())];

    let opts = Options {
        page: PageConstraint::fit_within(Extent::new(6, 18).unwrap()),
        spacing: Spacing::ZERO,
        channels: vec![ChannelSpec::albedo(), ChannelSpec::normal(true)],
        rotation: RotationPolicy::Allowed,
        trim: TrimMode::None,
        ..Default::default()
    };

    let out = Atlas::pack(&sprites, &opts).unwrap();
    let s = out.atlas.sprite("beam").unwrap();
    assert_eq!(s.orientation(), Orientation::Rotated90Cw);
    let n_page = out.page(s.page_index(), "normal").unwrap().base();
    let px = n_page.as_view().pixel_rgba(s.content().x, s.content().y);
    // (nx=200, ny=100) -> (255 - 100 = 155, 200, 255, 255)
    assert_eq!(px, [155, 200, 255, 255]);
}

#[test]
fn alpha_bleed_and_per_sprite_mipmaps_prevent_edge_artifacts() {
    // 16x16 sprite with bright red opaque center (4..12, 4..12) and black transparent halo (alpha=0).
    let mut img = solid_rgba(16, 16, [0, 0, 0, 0]);
    for y in 4..12 {
        for x in 4..12 {
            let off = ((y * 16 + x) * 4) as usize;
            img[off..off + 4].copy_from_slice(&[240, 20, 10, 255]);
        }
    }
    let sprites = [SpriteInput::single(
        "dot",
        PixelView::from_rgba8(16, 16, &img).unwrap(),
    )];
    let opts = Options {
        page: PageConstraint::fit_within(Extent::new(64, 64).unwrap()).power_of_two(),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        sampling: SamplingOptions::mipmapped(4)
            .with_alpha_bleed(true)
            .with_alpha_mode(AlphaMode::Straight)
            .with_block_align(4)
            .with_gutter_mode(GutterMode::ClampEdge),
        ..Default::default()
    };

    let out = Atlas::pack(&sprites, &opts).unwrap();
    let rendered = out.page(0, "albedo").unwrap();
    assert_eq!(rendered.mips().len(), 4);

    // Adjacent transparent pixel at (3, 4) inside sprite MUST now carry bled red RGB while keeping alpha == 0!
    let s = out.atlas.sprite("dot").unwrap();
    let px = rendered
        .base()
        .as_view()
        .pixel_rgba(s.content().x + 3, s.content().y + 4);
    assert_eq!(
        px[3], 0,
        "alpha bleed must not make transparent pixels opaque"
    );
    assert!(
        px[0] > 200,
        "alpha bleed must propagate red RGB into transparent neighbor, got {px:?}"
    );
}

#[test]
fn tight_polygon_extraction_saves_area_on_diagonal_sprite() {
    // 32x32 thin diagonal slash (transparent corners > 50%).
    let mut img = solid_rgba(32, 32, [0, 0, 0, 0]);
    for i in 0..32u32 {
        for d in 0..4u32 {
            let x = (i + d).min(31);
            let off = ((i * 32 + x) * 4) as usize;
            img[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    let sprites = [SpriteInput::single(
        "slash",
        PixelView::from_rgba8(32, 32, &img).unwrap(),
    )];
    let opts = Options {
        extract_polygons: Some(PolygonOptions {
            max_vertices: 8,
            alpha_threshold: 0,
        }),
        ..Default::default()
    };
    let out = Atlas::pack(&sprites, &opts).unwrap();
    let poly = out
        .atlas
        .sprite("slash")
        .unwrap()
        .polygon()
        .expect("polygon extracted");
    assert!(poly.vertices.len() >= 3 && poly.vertices.len() <= 8);
    assert!(
        poly.area_savings > 0.4,
        "diagonal slash should save >40% area, got {:.2}%",
        poly.area_savings * 100.0
    );
}

#[cfg(feature = "polygon-jagua")]
#[test]
fn jagua_irregular_polygon_nesting_packs_triangles_tightly() {
    use tex_packer_core::polygon::SpritePolygon;
    use tex_packer_core::polygon::jagua::{JaguaPolygonItem, pack_polygons_jagua};

    // Two right triangles of legs 20x20: bounding boxes take 20x20 each (total 800),
    // but nested in a 24x24 container (area 576) with 180° rotation they interlock cleanly!
    let tri = SpritePolygon {
        vertices: vec![[0.0, 0.0], [20.0, 0.0], [0.0, 20.0]],
        area: 200.0,
        area_savings: 0.5,
    };
    let items = vec![
        JaguaPolygonItem {
            id: 1,
            polygon: tri.clone(),
            allowed_angles_deg: vec![0.0, 90.0, 180.0, 270.0],
        },
        JaguaPolygonItem {
            id: 2,
            polygon: tri,
            allowed_angles_deg: vec![0.0, 90.0, 180.0, 270.0],
        },
    ];
    let placements = pack_polygons_jagua(&items, Extent::new(24, 24).unwrap(), 1.0).unwrap();
    assert_eq!(placements.len(), 2);
    assert!(
        placements.iter().all(|p| p.page_index == 0),
        "interlocking triangles must fit on a single 24x24 page!"
    );
}

#[cfg(feature = "serde")]
#[test]
fn native_v3_document_round_trip_and_typed_texturepacker_exports() {
    use tex_packer_core::DuplicateKeys;
    use tex_packer_core::document::{export_texturepacker_array, export_texturepacker_hash};

    let a = solid_rgba(12, 12, [255, 0, 0, 255]);
    let b = solid_rgba(12, 12, [0, 255, 0, 255]);
    let sprites = [
        SpriteInput::single("hero", PixelView::from_rgba8(12, 12, &a).unwrap())
            .pivot(0.5, 1.0)
            .nine_slice(2, 2, 2, 2),
        SpriteInput::single("enemy", PixelView::from_rgba8(12, 12, &b).unwrap()),
    ];
    let opts = Options {
        duplicate_keys: DuplicateKeys::Error,
        ..Default::default()
    };
    let out = Atlas::pack(&sprites, &opts).unwrap();
    let json = out.atlas.to_json_pretty().unwrap();
    assert!(json.contains("\"schema_version\": 3"));

    let restored = Atlas::from_json(&json).unwrap();
    assert_eq!(restored, out.atlas);
    assert_eq!(restored.sprite("hero").unwrap().pivot(), Some([0.5, 1.0]));
    assert_eq!(
        restored.sprite("hero").unwrap().nine_slice(),
        Some([2, 2, 2, 2])
    );

    // Unknown fields must be rejected strictly.
    let bad = json.replacen(
        "\"schema_version\": 3",
        "\"schema_version\": 3, \"bogus\": 1",
        1,
    );
    assert!(Atlas::from_json(&bad).is_err());

    let tp_hash = export_texturepacker_hash(&out.atlas, &["atlas.png".into()], false).unwrap();
    let tp_arr = export_texturepacker_array(&out.atlas, &["atlas.png".into()]).unwrap();
    assert!(tp_hash.contains("\"hero\"") && tp_hash.contains("\"enemy\""));
    assert!(tp_arr.contains("\"textures\""));
}

#[test]
fn incremental_layout_preserves_existing_uvs_and_packs_new_sprites_in_gaps() {
    let a = solid_rgba(32, 32, [255, 0, 0, 255]);
    let b = solid_rgba(32, 32, [0, 255, 0, 255]);
    let c = solid_rgba(16, 16, [0, 0, 255, 255]);
    let opts = Options {
        page: PageConstraint::fixed_size(Extent::new(128, 128).unwrap()),
        spacing: Spacing {
            border: 2,
            gap: 2,
            extrude: 1,
            align: 4,
        },
        trim: TrimMode::None,
        ..Options::default()
    };

    let initial_inputs = vec![
        SpriteInput::single("hero", PixelView::from_rgba8(32, 32, &a).unwrap()),
        SpriteInput::single("enemy", PixelView::from_rgba8(32, 32, &b).unwrap()),
    ];
    let prev = Atlas::prepare(&initial_inputs, &opts)
        .unwrap()
        .layout()
        .unwrap();
    let prev_hero = *prev.sprite("hero").unwrap().region;

    // Remove `enemy` and add `coin`: `hero` must keep its EXACT physical coordinates & page!
    let next_inputs = vec![
        SpriteInput::single("hero", PixelView::from_rgba8(32, 32, &a).unwrap()),
        SpriteInput::single("coin", PixelView::from_rgba8(16, 16, &c).unwrap()),
    ];
    let prepared = Atlas::prepare(&next_inputs, &opts).unwrap();
    let next = prepared.layout_incremental(&prev).unwrap();
    let next_hero = *next.sprite("hero").unwrap().region;
    let next_coin = *next.sprite("coin").unwrap().region;

    assert_eq!(next.pages().len(), 1);
    assert_eq!(
        next_hero, prev_hero,
        "existing sprite UV must stay identical"
    );
    assert!(!next_hero.allocation.intersects(&next_coin.allocation));

    // Verify rendering works cleanly on incrementally laid-out atlas.
    let rendered = prepared.render_page(&next, 0, 0).unwrap();
    assert_eq!(
        rendered
            .base()
            .as_view()
            .pixel_rgba(next_hero.content.x, next_hero.content.y),
        [255, 0, 0, 255]
    );
    assert_eq!(
        rendered
            .base()
            .as_view()
            .pixel_rgba(next_coin.content.x, next_coin.content.y),
        [0, 0, 255, 255]
    );
}

#[test]
fn allocation_limit_guard_prevents_oom_panic() {
    let huge = Extent::new(100_000, 100_000).unwrap();
    let err = PixelBuffer::new_zeroed(huge, PixelFormat::Rgba8, ColorSpace::Srgb, 1024 * 1024)
        .unwrap_err();
    assert!(matches!(
        err,
        TexPackerError::AllocationLimitExceeded { .. }
    ));
}

#[test]
fn runtime_atlas_handles_deferred_fences_and_compaction_preserve_pixels() {
    let mut rt = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: Extent::new(64, 64).unwrap(),
        allocator: DynamicAllocatorKind::SplitTreeGuillotine,
        spacing: Spacing {
            border: 0,
            gap: 2,
            extrude: 1,
            align: 1,
        },
        rotation: RotationPolicy::Disallowed,
        cpu_mirror: true,
        clear_on_evict: true,
        ..Default::default()
    })
    .unwrap();

    let red = solid_rgba(24, 24, [255, 10, 20, 255]);
    let green = solid_rgba(24, 24, [10, 255, 20, 255]);
    let blue = solid_rgba(24, 24, [10, 20, 255, 255]);

    let h_red = rt
        .insert_keyed("red", PixelView::from_rgba8(24, 24, &red).unwrap())
        .unwrap();
    let h_green = rt
        .insert_keyed("green", PixelView::from_rgba8(24, 24, &green).unwrap())
        .unwrap();
    let h_blue = rt
        .insert_keyed("blue", PixelView::from_rgba8(24, 24, &blue).unwrap())
        .unwrap();

    let cmds = rt.drain_updates();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AtlasUpdate::CreatePage { .. }))
    );
    assert_eq!(
        cmds.iter()
            .filter(|c| matches!(c, AtlasUpdate::Upload { .. }))
            .count(),
        3
    );

    // Deferred fence eviction: handle is invalidated immediately, allocator space waits for fence=5!
    assert!(rt.evict(h_green, 5));
    assert!(
        rt.resolve(h_green).is_none(),
        "evicted handle must immediately invalidate"
    );
    assert_eq!(rt.stats().deferred_evictions, 1);
    assert_eq!(rt.advance_fence(4), 0);
    assert_eq!(rt.advance_fence(5), 1);
    assert_eq!(rt.stats().deferred_evictions, 0);

    // Compact remaining live entries (red + blue) into fresh pages; handles MUST remain valid and pixels intact!
    let relocated = rt.compact().unwrap();
    assert_eq!(relocated, 2);
    let compact_cmds = rt.drain_updates();
    assert!(
        compact_cmds
            .iter()
            .any(|c| matches!(c, AtlasUpdate::Copy { .. }))
    );
    assert!(
        compact_cmds
            .iter()
            .any(|c| matches!(c, AtlasUpdate::DestroyPage { .. }))
    );

    let r_red = rt.resolve(h_red).expect("red handle survives compaction");
    let r_blue = rt.resolve(h_blue).expect("blue handle survives compaction");
    assert_eq!(
        rt.page_pixels(r_red.page)
            .unwrap()
            .as_view()
            .pixel_rgba(r_red.content.x, r_red.content.y),
        [255, 10, 20, 255]
    );
    assert_eq!(
        rt.page_pixels(r_blue.page)
            .unwrap()
            .as_view()
            .pixel_rgba(r_blue.content.x, r_blue.content.y),
        [10, 20, 255, 255]
    );
}

#[test]
fn block_align_uses_lcm_and_rejects_excessive_mips() {
    let eff = SamplingOptions::default()
        .with_block_align(4)
        .effective_spacing(Spacing {
            border: 0,
            gap: 0,
            extrude: 0,
            align: 6,
        })
        .unwrap();
    assert_eq!(eff.align, 12, "LCM(6, 4) must be 12");

    // mip_levels = 33 must fail immediately!
    assert!(
        SamplingOptions::mipmapped(33)
            .effective_spacing(Spacing::ZERO)
            .is_err()
    );

    // 64x64 page supports at most 7 mip levels (64,32,16,8,4,2,1); 8 must fail!
    let px = solid_rgba(1, 1, [255, 0, 0, 255]);
    let inputs = [SpriteInput::single(
        "dot",
        PixelView::from_rgba8(1, 1, &px).unwrap(),
    )];
    let opts = Options {
        page: PageConstraint::fixed_size(Extent::new(64, 64).unwrap()),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        sampling: SamplingOptions::mipmapped(8),
        ..Default::default()
    };
    assert!(
        Atlas::prepare(&inputs, &opts)
            .and_then(|p| p.layout())
            .is_err()
    );
}

#[test]
fn odd_mip_linear_data_and_rg8_normal_preserve_signal() {
    use tex_packer_core::channel::ChannelSemantic;
    use tex_packer_core::sampling::downsample_mip;

    // 1. Odd 3x1 RGB: [red, red, blue] -> 1x1 MUST include blue contribution (not drop column 2!).
    let strip = vec![
        255, 0, 0, 255, // x=0
        255, 0, 0, 255, // x=1
        0, 0, 255, 255, // x=2
    ];
    let down = downsample_mip(
        PixelView::from_rgba8(3, 1, &strip).unwrap(),
        ChannelSemantic::ColorSrgb,
        AlphaMode::Straight,
        1024,
    )
    .unwrap();
    let px = down.as_view().pixel_rgba(0, 0);
    assert!(
        px[2] > 100,
        "trailing blue pixel must contribute to 3x1->1x1 mip, got {px:?}"
    );

    // 2. LinearData (ORM) with alpha=0 MUST preserve exact RGB values under alpha_bleed + mip!
    let mut orm = solid_rgba(8, 8, [100, 150, 200, 0]);
    orm[0..4].copy_from_slice(&[100, 150, 200, 255]);
    let alb = solid_rgba(8, 8, [255, 255, 255, 255]);
    let inputs = [SpriteInput::multi("mat")
        .channel("albedo", PixelView::from_rgba8(8, 8, &alb).unwrap())
        .channel("orm", PixelView::from_rgba8(8, 8, &orm).unwrap())];
    let opts = Options {
        channels: vec![ChannelSpec::albedo(), ChannelSpec::orm()],
        sampling: SamplingOptions::mipmapped(2).with_alpha_bleed(true),
        trim: TrimMode::None,
        ..Default::default()
    };
    let out = Atlas::pack(&inputs, &opts).unwrap();
    let orm_page = out.page(0, "orm").unwrap();
    assert!(!orm_page.premultiplied_alpha);
    let s = out.atlas.sprite("mat").unwrap();
    // Base pixel at (1, 0) had alpha=0; LinearData must keep [100, 150, 200, 0] untouched!
    assert_eq!(
        orm_page
            .base()
            .as_view()
            .pixel_rgba(s.content().x + 1, s.content().y),
        [100, 150, 200, 0]
    );

    // 3. Constant RG8 normal (nx=255 -> +1, ny=128 -> ~0, implicit nz=0) must remain constant across mips!
    let mut rg8 = Vec::with_capacity(4 * 4 * 2);
    for _ in 0..16 {
        rg8.extend_from_slice(&[255, 128]);
    }
    let rg_view = PixelView::from_packed(4, 4, PixelFormat::Rg8, &rg8).unwrap();
    let rg_down = downsample_mip(
        rg_view,
        ChannelSemantic::TangentNormal {
            swizzle_on_rotate: false,
        },
        AlphaMode::Straight,
        1024,
    )
    .unwrap();
    let rg_px = rg_down.as_view().pixel_rgba(0, 0);
    assert!(
        rg_px[0] >= 253,
        "constant RG8 normal X must stay ~255 instead of decaying via B=0->Z=-1, got {rg_px:?}"
    );
}

#[test]
fn polygon_3x2_counterexample_never_clips_opaque_pixels() {
    use tex_packer_core::polygon::extract_tight_polygon;

    // 3x2 image with opaque pixels at (0,1), (2,0), (2,1).
    let mut img = solid_rgba(3, 2, [0, 0, 0, 0]);
    for &(x, y) in &[(0u32, 1u32), (2, 0), (2, 1)] {
        let off = ((y * 3 + x) * 4) as usize;
        img[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
    }
    let poly = extract_tight_polygon(
        PixelView::from_rgba8(3, 2, &img).unwrap(),
        Rect::new(0, 0, 3, 2),
        PolygonOptions {
            max_vertices: 4,
            alpha_threshold: 0,
        },
    )
    .unwrap();
    assert!(poly.vertices.len() <= 4);

    // Verify EVERY opaque pixel corner is on the interior/left side of every CCW edge!
    let opaque_corners = [
        [0.0f32, 1.0],
        [1.0, 1.0],
        [0.0, 2.0],
        [1.0, 2.0],
        [2.0, 0.0],
        [3.0, 0.0],
        [2.0, 1.0],
        [3.0, 1.0],
        [2.0, 2.0],
        [3.0, 2.0],
    ];
    let n = poly.vertices.len();
    for &pt in &opaque_corners {
        for i in 0..n {
            let a = poly.vertices[i];
            let b = poly.vertices[(i + 1) % n];
            let cross = (b[0] - a[0]) * (pt[1] - a[1]) - (b[1] - a[1]) * (pt[0] - a[0]);
            assert!(
                cross >= -1e-3,
                "polygon clipped opaque corner {pt:?} against edge {a:?}->{b:?} (cross={cross})"
            );
        }
    }
}

#[cfg(feature = "polygon-jagua")]
#[test]
fn jagua_external_transform_maps_original_vertices_inside_page() {
    use tex_packer_core::polygon::SpritePolygon;
    use tex_packer_core::polygon::jagua::{JaguaPolygonItem, pack_polygons_jagua};

    let square = SpritePolygon {
        vertices: vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]],
        area: 400.0,
        area_savings: 0.0,
    };
    let items = vec![JaguaPolygonItem {
        id: 1,
        polygon: square.clone(),
        allowed_angles_deg: vec![0.0],
    }];
    let placements = pack_polygons_jagua(&items, Extent::new(24, 24).unwrap(), 1.0).unwrap();
    assert_eq!(placements.len(), 1);
    let p = placements[0];
    let (sin_r, cos_r) = p.rotation_radians.sin_cos();
    for &[vx, vy] in &square.vertices {
        let tx = vx * cos_r - vy * sin_r + p.translation[0];
        let ty = vx * sin_r + vy * cos_r + p.translation[1];
        assert!(
            (-1e-3..=24.001).contains(&tx) && (-1e-3..=24.001).contains(&ty),
            "transformed original vertex ({tx}, {ty}) escaped 24x24 page! placement={p:?}"
        );
    }
}

#[test]
fn incremental_preserves_interior_empty_page_and_unchanged_dedup_alias() {
    use std::collections::HashSet;

    let red = solid_rgba(40, 40, [255, 0, 0, 255]);
    let green = solid_rgba(40, 40, [0, 255, 0, 255]);
    let blue = solid_rgba(40, 40, [0, 0, 255, 255]);
    let opts = Options {
        page: PageConstraint::fixed_size(Extent::new(64, 64).unwrap()),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        deduplicate: true,
        ..Default::default()
    };

    // 1. Page 0 holds `a`, Page 1 holds `b`. Delete `a`: `b` MUST stay on page 1 (never shift to page 0!).
    let init1 = [
        SpriteInput::single("a", PixelView::from_rgba8(40, 40, &red).unwrap()),
        SpriteInput::single("b", PixelView::from_rgba8(40, 40, &green).unwrap()),
    ];
    let prev1 = Atlas::prepare(&init1, &opts).unwrap().layout().unwrap();
    let prev_b = *prev1.sprite("b").unwrap().region;
    assert_eq!(prev_b.page_index, 1);

    let next1_in = [SpriteInput::single(
        "b",
        PixelView::from_rgba8(40, 40, &green).unwrap(),
    )];
    let next1 = Atlas::prepare(&next1_in, &opts)
        .unwrap()
        .layout_incremental(&prev1)
        .unwrap();
    assert_eq!(
        *next1.sprite("b").unwrap().region,
        prev_b,
        "b must retain page_index=1 when earlier page 0 empties"
    );

    // 2. Dedup split: `a` and `b` shared one region; now modify `a` (same size, blue), keep `b` unchanged (red).
    // Passing `unchanged_keys = {"b"}` MUST let unchanged `b` keep the original region!
    let init2 = [
        SpriteInput::single("a", PixelView::from_rgba8(40, 40, &red).unwrap()),
        SpriteInput::single("b", PixelView::from_rgba8(40, 40, &red).unwrap()),
    ];
    let prev2 = Atlas::prepare(&init2, &opts).unwrap().layout().unwrap();
    let shared_reg = *prev2.sprite("b").unwrap().region;

    let next2_in = [
        SpriteInput::single("a", PixelView::from_rgba8(40, 40, &blue).unwrap()),
        SpriteInput::single("b", PixelView::from_rgba8(40, 40, &red).unwrap()),
    ];
    let unchanged: HashSet<&str> = ["b"].into_iter().collect();
    let next2 = Atlas::prepare(&next2_in, &opts)
        .unwrap()
        .layout_incremental_with_unchanged(&prev2, Some(&unchanged))
        .unwrap();
    assert_eq!(
        *next2.sprite("b").unwrap().region,
        shared_reg,
        "unchanged alias `b` must keep original shared region over modified `a`"
    );
}

#[test]
fn render_page_rejects_mismatched_atlas_sprite_order() {
    let red = solid_rgba(16, 16, [255, 0, 0, 255]);
    let green = solid_rgba(16, 16, [0, 255, 0, 255]);
    let opts = Options::default();

    let in_ab = [
        SpriteInput::single("a", PixelView::from_rgba8(16, 16, &red).unwrap()),
        SpriteInput::single("b", PixelView::from_rgba8(16, 16, &green).unwrap()),
    ];
    let in_ba = [
        SpriteInput::single("b", PixelView::from_rgba8(16, 16, &green).unwrap()),
        SpriteInput::single("a", PixelView::from_rgba8(16, 16, &red).unwrap()),
    ];
    let atlas_ab = Atlas::prepare(&in_ab, &opts).unwrap().layout().unwrap();
    let prep_ba = Atlas::prepare(&in_ba, &opts).unwrap();
    assert!(
        prep_ba.render_page(&atlas_ab, 0, 0).is_err(),
        "render_page must reject mismatched sprite order instead of swapping pixels"
    );
}

#[test]
fn runtime_compact_retires_fenced_pages_safely_and_rolls_back_on_max_pages() {
    // 1. Fence safety during compact():
    let mut rt = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: Extent::new(64, 64).unwrap(),
        allocator: DynamicAllocatorKind::BucketedShelf,
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        ..Default::default()
    })
    .unwrap();
    let a = solid_rgba(16, 16, [255, 0, 0, 255]);
    let b = solid_rgba(16, 16, [0, 255, 0, 255]);
    let ha = rt
        .insert(PixelView::from_rgba8(16, 16, &a).unwrap())
        .unwrap();
    let _hb = rt
        .insert(PixelView::from_rgba8(16, 16, &b).unwrap())
        .unwrap();
    let _ = rt.drain_updates();

    assert!(rt.evict(ha, 5));
    assert_eq!(rt.advance_fence(4), 0);
    rt.compact().unwrap();
    let cmds = rt.drain_updates();
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, AtlasUpdate::DestroyPage { .. })),
        "compact must NOT destroy old page while fence 5 is still pending"
    );
    rt.advance_fence(5);
    let cmds2 = rt.drain_updates();
    assert!(
        cmds2
            .iter()
            .any(|c| matches!(c, AtlasUpdate::DestroyPage { .. })),
        "advance_fence(5) must emit deferred DestroyPage for retired page"
    );

    // 2. Rollback when compact exceeds max_pages:
    let mut rt2 = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: Extent::new(16, 12).unwrap(),
        allocator: DynamicAllocatorKind::BucketedShelf,
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        max_pages: Some(1),
        ..Default::default()
    })
    .unwrap();
    let s1 = solid_rgba(3, 12, [10, 20, 30, 255]);
    let s2 = solid_rgba(11, 8, [40, 50, 60, 255]);
    let h1 = rt2
        .insert(PixelView::from_rgba8(3, 12, &s1).unwrap())
        .unwrap();
    let h2 = rt2
        .insert(PixelView::from_rgba8(11, 8, &s2).unwrap())
        .unwrap();
    let before1 = rt2.resolve(h1).unwrap();
    let before2 = rt2.resolve(h2).unwrap();
    let _ = rt2.drain_updates();

    // If compact fails due to max_pages=1, state and handles must stay 100% intact!
    if rt2.compact().is_err() {
        assert_eq!(rt2.stats().num_pages, 1);
        assert_eq!(rt2.resolve(h1).unwrap(), before1);
        assert_eq!(rt2.resolve(h2).unwrap(), before2);
        assert!(rt2.drain_updates().is_empty());
    } else {
        assert!(rt2.stats().num_pages <= 1);
    }
}

#[cfg(feature = "serde")]
#[test]
fn texturepacker_rotated_frame_uses_unrotated_dimensions_for_pixijs() {
    use tex_packer_core::document::export_texturepacker_hash;

    // 10x20 sprite placed into a 24x12 fixed page MUST rotate 90° CW!
    let px = solid_rgba(10, 20, [255, 128, 0, 255]);
    let inputs = [SpriteInput::single(
        "tall",
        PixelView::from_rgba8(10, 20, &px).unwrap(),
    )];
    let opts = Options {
        page: PageConstraint::fixed_size(Extent::new(24, 12).unwrap()),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        rotation: RotationPolicy::Allowed,
        ..Default::default()
    };
    let out = Atlas::pack(&inputs, &opts).unwrap();
    let s = out.atlas.sprite("tall").unwrap();
    assert_eq!(s.orientation(), Orientation::Rotated90Cw);
    assert_eq!((s.content().w, s.content().h), (20, 10));

    let json = export_texturepacker_hash(&out.atlas, &["atlas_0.png".into()], false).unwrap();
    let val: serde_json::Value = serde_json::from_str(&json).unwrap();
    let frame = &val["frames"]["tall"]["frame"];
    assert_eq!(val["frames"]["tall"]["rotated"], true);
    // Standard TexturePacker / PixiJS format writes unrotated crop.w/h (`10x20`), and PixiJS swaps to `20x10`!
    assert_eq!(frame["w"], 10);
    assert_eq!(frame["h"], 20);
}
