use tex_packer_core::runtime::{AtlasUpdate, RuntimeAtlas, RuntimeAtlasOptions};
use tex_packer_core::{
    AlphaMode, Atlas, ChannelSpec, ColorSpace, DynamicAllocatorKind, EmptySpritePolicy, Extent,
    GutterMode, NormalRotation, Options, Orientation, PageConstraint, PixelBuffer, PixelFormat,
    PixelView, PolygonOptions, Rect, RotationPolicy, SamplingOptions, Spacing, SpriteInput,
    TexPackerError, TrimMode,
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

    // Safe normal mode (`NormalRotation::Disallow`): rotation must automatically be locked upright!
    let opts = Options {
        page: PageConstraint::fit_within(Extent::new(128, 128).unwrap()),
        channels: vec![
            ChannelSpec::albedo(),
            ChannelSpec::normal(NormalRotation::Disallow),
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
        channels: vec![
            ChannelSpec::albedo(),
            ChannelSpec::normal(NormalRotation::SwizzleDirectX),
        ],
        rotation: RotationPolicy::Allowed,
        trim: TrimMode::None,
        ..Default::default()
    };

    let out = Atlas::pack(&sprites, &opts).unwrap();
    let s = out.atlas.sprite("beam").unwrap();
    assert_eq!(s.orientation(), Orientation::Rotated90Cw);
    let n_page = out.page(s.page_index(), "normal").unwrap().base();
    let px = n_page.as_view().pixel_rgba(s.content().x, s.content().y);
    // DirectX (+Y down) around flat center 128: (nx=200, ny=100) -> (256 - 100 = 156, 200, 255, 255)
    assert_eq!(px, [156, 200, 255, 255]);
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
            inflate_px: 0.0,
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
    assert!(json.contains("\"schema_version\": 4"));

    let restored = Atlas::from_json(&json).unwrap();
    assert_eq!(restored, out.atlas);
    assert_eq!(restored.sprite("hero").unwrap().pivot(), Some([0.5, 1.0]));
    assert_eq!(
        restored.sprite("hero").unwrap().nine_slice(),
        Some([2, 2, 2, 2])
    );

    // Unknown fields must be rejected strictly.
    let bad = json.replacen(
        "\"schema_version\": 4",
        "\"schema_version\": 4, \"bogus\": 1",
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
            rotation: NormalRotation::Disallow,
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
            inflate_px: 0.0,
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

#[test]
fn secondary_pbr_channels_masked_dilation_and_weighted_mips_eliminate_silhouette_bleed() {
    // 16x16 sprite with opaque 8x8 center (4..12, 4..12) and transparent outer ring (alpha=0).
    // Artist-exported Normal/ORM/Emissive maps have alpha=255 everywhere outside the silhouette!
    let mut albedo = solid_rgba(16, 16, [0, 0, 0, 0]);
    let mut normal_rgb = vec![0u8; 16 * 16 * 3];
    let mut orm_rgb = vec![0u8; 16 * 16 * 3];
    let mut emissive = solid_rgba(16, 16, [0, 0, 0, 255]); // alpha=255 outside!

    for y in 0..16u32 {
        for x in 0..16u32 {
            let inside = (4..12).contains(&x) && (4..12).contains(&y);
            let idx = (y * 16 + x) as usize;
            let off4 = idx * 4;
            let off3 = idx * 3;
            if inside {
                albedo[off4..off4 + 4].copy_from_slice(&[200, 120, 80, 255]);
                // Strong right-tilted tangent normal inside silhouette.
                normal_rgb[off3..off3 + 3].copy_from_slice(&[235, 128, 195]);
                // High roughness + AO inside silhouette.
                orm_rgb[off3..off3 + 3].copy_from_slice(&[255, 220, 10]);
                // Bright cyan emissive inside silhouette.
                emissive[off4..off4 + 4].copy_from_slice(&[0, 240, 240, 255]);
            } else {
                // Flat normal outside, black ORM outside, black emissive outside.
                normal_rgb[off3..off3 + 3].copy_from_slice(&[128, 128, 255]);
                orm_rgb[off3..off3 + 3].copy_from_slice(&[0, 0, 0]);
            }
        }
    }

    let mut norm_spec = ChannelSpec::normal(NormalRotation::Disallow);
    norm_spec.format = PixelFormat::Rgb8;
    let mut orm_spec = ChannelSpec::orm();
    orm_spec.format = PixelFormat::Rgb8;

    let sprites = [SpriteInput::multi("hero")
        .channel("albedo", PixelView::from_rgba8(16, 16, &albedo).unwrap())
        .channel("normal", PixelView::from_rgb8(16, 16, &normal_rgb).unwrap())
        .channel("orm", PixelView::from_rgb8(16, 16, &orm_rgb).unwrap())
        .channel(
            "emissive",
            PixelView::from_rgba8(16, 16, &emissive).unwrap(),
        )];

    let opts = Options {
        page: PageConstraint::fit_within(Extent::new(128, 128).unwrap()).power_of_two(),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        channels: vec![
            ChannelSpec::albedo(),
            norm_spec,
            orm_spec,
            ChannelSpec::emissive(),
        ],
        sampling: SamplingOptions::mipmapped(3)
            .with_alpha_bleed(true)
            .with_mask_secondary_channels(true),
        ..Default::default()
    };

    let out = Atlas::pack(&sprites, &opts).unwrap();
    let s = out.atlas.sprite("hero").unwrap();

    // 1. Mip 0: pixel just outside silhouette at (3, 6) must carry dilated normal/ORM/emissive!
    let n_mip0 = out.page(0, "normal").unwrap().mips()[0]
        .as_view()
        .pixel_rgba(s.content().x + 3, s.content().y + 6);
    assert!(
        n_mip0[0] > 210,
        "masked normal dilation must propagate tilted X outside silhouette, got {n_mip0:?}"
    );
    let orm_mip0 = out.page(0, "orm").unwrap().mips()[0]
        .as_view()
        .pixel_rgba(s.content().x + 3, s.content().y + 6);
    assert!(
        orm_mip0[1] > 200,
        "masked ORM dilation must propagate roughness outside silhouette, got {orm_mip0:?}"
    );
    let em_mip0 = out.page(0, "emissive").unwrap().mips()[0]
        .as_view()
        .pixel_rgba(s.content().x + 3, s.content().y + 6);
    assert!(
        em_mip0[1] > 210 && em_mip0[2] > 210 && em_mip0[3] == 255,
        "masked emissive dilation must propagate cyan while preserving own alpha, got {em_mip0:?}"
    );

    // 2. Mip 1 (8x8): interior edge pixel at (2, 3) corresponds to (4..6, 6..8) and adjacent outside
    //    (1, 3) was dilated; verify mip 1 stays free of dark/flat background pull-down.
    let mx = s.content().x >> 1;
    let my = s.content().y >> 1;
    let orm_mip1 = out.page(0, "orm").unwrap().mips()[1]
        .as_view()
        .pixel_rgba(mx + 2, my + 3);
    assert!(
        orm_mip1[1] >= 215,
        "primary-alpha weighted ORM mip1 must not be pulled down by black background, got {orm_mip1:?}"
    );
    let n_mip1 = out.page(0, "normal").unwrap().mips()[1]
        .as_view()
        .pixel_rgba(mx + 2, my + 3);
    assert!(
        n_mip1[0] >= 230,
        "primary-alpha weighted normal mip1 must not flatten toward 128, got {n_mip1:?}"
    );
}

#[test]
fn normal_rotation_modes_directx_opengl_preserve_and_flat_center_exactness() {
    use tex_packer_core::compositing::swizzle_normal_90cw;

    // 1. Exact flat normal [128, 128, 255, 255] must stay bit-identical under DirectX & OpenGL!
    let flat = [128, 128, 255, 255];
    assert_eq!(
        swizzle_normal_90cw(flat, NormalRotation::SwizzleDirectX),
        flat
    );
    assert_eq!(
        swizzle_normal_90cw(flat, NormalRotation::SwizzleOpenGl),
        flat
    );

    // 2. 4 consecutive 90° CW rotations are an exact identity on all (1..=255, 1..=255)!
    for mode in [
        NormalRotation::SwizzleDirectX,
        NormalRotation::SwizzleOpenGl,
    ] {
        for nx in [1u8, 64, 127, 128, 129, 200, 255] {
            for ny in [1u8, 50, 127, 128, 129, 220, 255] {
                let start = [nx, ny, 255, 255];
                let mut cur = start;
                for _ in 0..4 {
                    cur = swizzle_normal_90cw(cur, mode);
                }
                assert_eq!(cur, start, "4x90° CW did not return identity for {mode:?}");
            }
        }
    }

    // 3. End-to-end Atlas::pack check for OpenGL and Preserve modes on a forced-rotated sprite.
    let albedo = solid_rgba(16, 4, [255, 255, 255, 255]);
    let normal = solid_rgba(16, 4, [200, 100, 255, 255]);
    let sprites = [SpriteInput::multi("bar")
        .channel("albedo", PixelView::from_rgba8(16, 4, &albedo).unwrap())
        .channel("normal", PixelView::from_rgba8(16, 4, &normal).unwrap())];

    let gl_opts = Options {
        page: PageConstraint::fit_within(Extent::new(6, 18).unwrap()),
        spacing: Spacing::ZERO,
        channels: vec![
            ChannelSpec::albedo(),
            ChannelSpec::normal(NormalRotation::SwizzleOpenGl),
        ],
        rotation: RotationPolicy::Allowed,
        trim: TrimMode::None,
        ..Default::default()
    };
    let gl_out = Atlas::pack(&sprites, &gl_opts).unwrap();
    let s_gl = gl_out.atlas.sprite("bar").unwrap();
    assert_eq!(s_gl.orientation(), Orientation::Rotated90Cw);
    // OpenGL (+Y up): (nx=200, ny=100) -> (+ny=100, -nx=256-200=56, 255, 255)
    assert_eq!(
        gl_out
            .page(0, "normal")
            .unwrap()
            .base()
            .as_view()
            .pixel_rgba(s_gl.content().x, s_gl.content().y),
        [100, 56, 255, 255]
    );

    let preserve_opts = Options {
        channels: vec![
            ChannelSpec::albedo(),
            ChannelSpec::normal(NormalRotation::Preserve),
        ],
        ..gl_opts
    };
    let pr_out = Atlas::pack(&sprites, &preserve_opts).unwrap();
    let s_pr = pr_out.atlas.sprite("bar").unwrap();
    assert_eq!(s_pr.orientation(), Orientation::Rotated90Cw);
    assert_eq!(
        pr_out
            .page(0, "normal")
            .unwrap()
            .base()
            .as_view()
            .pixel_rgba(s_pr.content().x, s_pr.content().y),
        [200, 100, 255, 255]
    );
}

#[test]
fn alpha_bleed_linear_space_threshold_and_empty_secondary_channel_safety() {
    use tex_packer_core::sampling::alpha_bleed_rgba;

    // 1. Linear-space average between pure white and pure black yields ~188 in sRGB (not 128!).
    let mut buf = PixelBuffer::new_zeroed(
        Extent::new(3, 1).unwrap(),
        PixelFormat::Rgba8,
        ColorSpace::Srgb,
        1024,
    )
    .unwrap();
    buf.bytes_mut().copy_from_slice(&[
        255, 255, 255, 255, // x=0 white opaque
        0, 0, 0, 0, // x=1 transparent center
        0, 0, 0, 255, // x=2 black opaque
    ]);
    alpha_bleed_rgba(&mut buf, 0);
    let mid = buf.as_view().pixel_rgba(1, 0);
    assert_eq!(mid[3], 0);
    assert!(
        (184..=192).contains(&mid[0]),
        "linear-space bleed between white & black should be ~188 sRGB, got {mid:?}"
    );

    // 2. Configurable bleed_threshold filters dirty dark alpha=3 fringe pixels!
    let mut dirty = PixelBuffer::new_zeroed(
        Extent::new(3, 1).unwrap(),
        PixelFormat::Rgba8,
        ColorSpace::Srgb,
        1024,
    )
    .unwrap();
    dirty.bytes_mut().copy_from_slice(&[
        240, 240, 240, 255, // clean bright opaque
        0, 0, 0, 3, // dirty dark anti-aliased fringe (alpha=3 <= threshold 4)
        0, 0, 0, 0, // fully transparent
    ]);
    alpha_bleed_rgba(&mut dirty, 4);
    let px1 = dirty.as_view().pixel_rgba(1, 0);
    let px2 = dirty.as_view().pixel_rgba(2, 0);
    assert_eq!(px1[3], 3, "original alpha=3 must be preserved");
    assert!(
        px1[0] > 230 && px2[0] > 230,
        "bright color must overwrite dirty fringe: {px1:?} {px2:?}"
    );

    // 3. EmptySpritePolicy::TransparentPixel writes flat normal [128,128,255,255] on normal channel!
    let empty_alb = solid_rgba(8, 8, [0, 0, 0, 0]);
    let empty_nrm = solid_rgba(8, 8, [128, 128, 255, 255]);
    let sprites = [SpriteInput::multi("blank")
        .channel("albedo", PixelView::from_rgba8(8, 8, &empty_alb).unwrap())
        .channel("normal", PixelView::from_rgba8(8, 8, &empty_nrm).unwrap())];
    let opts = Options {
        channels: vec![
            ChannelSpec::albedo(),
            ChannelSpec::normal(NormalRotation::Disallow),
        ],
        trim: TrimMode::Alpha {
            threshold: 0,
            empty: EmptySpritePolicy::TransparentPixel,
        },
        ..Default::default()
    };
    let out = Atlas::pack(&sprites, &opts).unwrap();
    let s = out.atlas.sprite("blank").unwrap();
    assert_eq!(
        out.page(0, "albedo")
            .unwrap()
            .base()
            .as_view()
            .pixel_rgba(s.content().x, s.content().y),
        [0, 0, 0, 0]
    );
    assert_eq!(
        out.page(0, "normal")
            .unwrap()
            .base()
            .as_view()
            .pixel_rgba(s.content().x, s.content().y),
        [128, 128, 255, 255]
    );
}

#[test]
fn pixel_view_r8_and_rg8_default_to_linear_color_space() {
    let r8 = [128u8; 4];
    let rg8 = [128u8; 8];
    let rgba8 = [128u8; 16];
    assert_eq!(
        PixelView::from_r8(2, 2, &r8).unwrap().color_space(),
        ColorSpace::Linear
    );
    assert_eq!(
        PixelView::from_rg8(2, 2, &rg8).unwrap().color_space(),
        ColorSpace::Linear
    );
    assert_eq!(
        PixelView::from_rgba8(2, 2, &rgba8).unwrap().color_space(),
        ColorSpace::Srgb
    );
}

#[test]
fn sprite_view_uv_quad_trimmed_pivot_nine_slice_and_polygon_mesh_match_rotated_pixels() {
    use tex_packer_core::UvOrigin;

    // 20x10 source with 2px left, 1px top, 2px right, 1px bottom transparent border -> 16x8 crop!
    // Paint the 4 logical crop corners with distinct colors:
    // TL = Red, TR = Green, BR = Blue, BL = Yellow.
    let mut img = solid_rgba(20, 10, [0, 0, 0, 0]);
    for y in 1..9u32 {
        for x in 2..18u32 {
            let color = match (x < 10, y < 5) {
                (true, true) => [255, 0, 0, 255],    // TL = Red
                (false, true) => [0, 255, 0, 255],   // TR = Green
                (false, false) => [0, 0, 255, 255],  // BR = Blue
                (true, false) => [255, 255, 0, 255], // BL = Yellow
            };
            let off = ((y * 20 + x) * 4) as usize;
            img[off..off + 4].copy_from_slice(&color);
        }
    }

    let sprites = [
        SpriteInput::single("card", PixelView::from_rgba8(20, 10, &img).unwrap())
            .pivot(0.5, 0.5)
            .nine_slice(4, 3, 5, 2),
    ];

    // Force 90° CW rotation on a 10x20 fixed page!
    let opts = Options {
        page: PageConstraint::fixed_size(Extent::new(10, 20).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Allowed,
        extract_polygons: Some(PolygonOptions {
            max_vertices: 8,
            alpha_threshold: 0,
            inflate_px: 0.5,
        }),
        ..Default::default()
    };

    let out = Atlas::pack(&sprites, &opts).unwrap();
    let view = out.atlas.sprite("card").unwrap();
    assert_eq!(view.orientation(), Orientation::Rotated90Cw);
    assert_eq!(view.source().crop, Rect::new(2, 1, 16, 8));

    // Trimmed pivot: source pivot (10, 5) -> crop-local (8, 4) -> normalized (0.5, 0.5).
    let tp = view.trimmed_pivot([0.5, 0.5]);
    assert!((tp[0] - 0.5).abs() < 1e-5 && (tp[1] - 0.5).abs() < 1e-5);
    assert_eq!(view.trimmed_bounds_px([0.5, 0.5]), [-8.0, -4.0, 8.0, 4.0]);

    // Trimmed 9-slice: [4-2, 3-1, 5-2, 2-1] = [2, 2, 3, 1].
    assert_eq!(view.trimmed_nine_slice(), Some([2, 2, 3, 1]));

    // Sample rendered atlas at inset uv_quad corners and verify exact logical corner colors!
    let base = out.page(0, "albedo").unwrap().base();
    let quad_tl = view.uv_quad_with_inset(UvOrigin::TopLeft, 0.5);
    let expected = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 0, 255],
    ];
    for (i, [u, v]) in quad_tl.iter().enumerate() {
        let px_x = (u * base.width() as f32).floor() as u32;
        let px_y = (v * base.height() as f32).floor() as u32;
        assert_eq!(
            base.as_view().pixel_rgba(px_x, px_y),
            expected[i],
            "TopLeft UV corner {i} sampled wrong rotated pixel"
        );
    }

    // BottomLeft UV must match `1.0 - v_tl`.
    let quad_bl = view.uv_quad(UvOrigin::BottomLeft);
    let quad_tl_exact = view.uv_quad(UvOrigin::TopLeft);
    for i in 0..4 {
        assert!((quad_bl[i][0] - quad_tl_exact[i][0]).abs() < 1e-6);
        assert!((quad_bl[i][1] - (1.0 - quad_tl_exact[i][1])).abs() < 1e-6);
    }

    // Polygon mesh sanity: valid triangle fan indices and UVs inside content rect.
    let mesh = view.polygon_mesh(UvOrigin::TopLeft, [0.5, 0.5]);
    assert!(mesh.vertices.len() >= 3);
    assert_eq!(mesh.indices.len(), (mesh.vertices.len() - 2) * 3);
    let [u0, v0, u1, v1] = view.uv_rect();
    for vtx in &mesh.vertices {
        assert!(vtx.uv[0] >= u0 - 1e-5 && vtx.uv[0] <= u1 + 1e-5);
        assert!(vtx.uv[1] >= v0 - 1e-5 && vtx.uv[1] <= v1 + 1e-5);
    }
}

#[test]
fn polygon_inflate_and_clipped_reduction_keep_tight_contour_near_corners() {
    use tex_packer_core::polygon::extract_tight_polygon;

    // 32x32 diamond touching all 4 sides at midpoints (diagonal edges near crop bounds).
    let mut img = solid_rgba(32, 32, [0, 0, 0, 0]);
    for y in 0..32i32 {
        for x in 0..32i32 {
            if (x - 16).abs() + (y - 16).abs() <= 14 {
                let off = ((y as u32 * 32 + x as u32) * 4) as usize;
                img[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
    }
    let view = PixelView::from_rgba8(32, 32, &img).unwrap();
    let poly_base = extract_tight_polygon(
        view,
        Rect::new(0, 0, 32, 32),
        PolygonOptions {
            max_vertices: 5,
            alpha_threshold: 0,
            inflate_px: 0.0,
        },
    )
    .unwrap();
    let poly_inflated = extract_tight_polygon(
        view,
        Rect::new(0, 0, 32, 32),
        PolygonOptions {
            max_vertices: 6,
            alpha_threshold: 0,
            inflate_px: 0.5,
        },
    )
    .unwrap();

    assert!(poly_base.vertices.len() <= 5);
    assert!(poly_inflated.vertices.len() <= 6);
    assert!(
        poly_base.area_savings > 0.25,
        "diamond should keep substantial savings instead of falling back to full rect, got {}",
        poly_base.area_savings
    );
    assert!(
        poly_inflated.area >= poly_base.area - 1e-2,
        "inflated polygon area ({}) should not shrink below base ({})",
        poly_inflated.area,
        poly_base.area
    );
    for &[x, y] in &poly_inflated.vertices {
        assert!((0.0..=32.0).contains(&x) && (0.0..=32.0).contains(&y));
    }
}

#[test]
fn co_page_group_prevents_cross_group_dedup_and_preserves_incremental_affinity() {
    // Two identical 40x40 sprites in group 1 (should dedup!) + identical 40x40 sprites in group 2
    // (must NOT alias group 1 across pages!).
    let px = solid_rgba(40, 40, [80, 160, 240, 255]);
    let view = PixelView::from_rgba8(40, 40, &px).unwrap();
    let px_b = solid_rgba(40, 40, [240, 160, 80, 255]);
    let view_b = PixelView::from_rgba8(40, 40, &px_b).unwrap();

    let sprites_v1 = [
        SpriteInput::single("g1_a", view).page_group(1),
        SpriteInput::single("g1_dup", view).page_group(1),
        SpriteInput::single("g1_b", view_b).page_group(1),
        SpriteInput::single("g2_a", view).page_group(2),
        SpriteInput::single("g2_b", view_b).page_group(2),
    ];

    // 84x44 page fits exactly 2 unique 40x40 sprites per page -> group 1 on page A, group 2 on page B!
    let opts = Options {
        page: PageConstraint::fixed_size(Extent::new(84, 44).unwrap()),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        deduplicate: true,
        ..Default::default()
    };

    let prep1 = Atlas::prepare(&sprites_v1, &opts).unwrap();
    let atlas1 = prep1.layout().unwrap();
    assert_eq!(atlas1.pages().len(), 2);

    let g1_a = atlas1.sprite("g1_a").unwrap();
    let g1_dup = atlas1.sprite("g1_dup").unwrap();
    let g1_b = atlas1.sprite("g1_b").unwrap();
    let g2_a = atlas1.sprite("g2_a").unwrap();
    let g2_b = atlas1.sprite("g2_b").unwrap();

    assert_eq!(
        g1_a.sprite.region_index, g1_dup.sprite.region_index,
        "intra-group dedup must still work"
    );
    assert_eq!(
        g1_a.page_index(),
        g1_b.page_index(),
        "group 1 must share one page"
    );
    assert_eq!(
        g2_a.page_index(),
        g2_b.page_index(),
        "group 2 must share one page"
    );
    assert_ne!(
        g1_a.page_index(),
        g2_a.page_index(),
        "groups must sit on separate pages"
    );
    assert_ne!(
        g1_a.sprite.region_index, g2_a.sprite.region_index,
        "cross-group identical sprites must not alias across pages"
    );

    // Incremental update: add a third 40x40 frame to group 1 on a 124x44 page limit?
    // Or on an 84x84 page with a new frame that doesn't fit on previous 84x44 -> must keep group 1 together!
    let px_c = solid_rgba(40, 40, [40, 220, 40, 255]);
    let sprites_v2 = [
        SpriteInput::single("g1_a", view).page_group(1),
        SpriteInput::single("g1_b", view_b).page_group(1),
        SpriteInput::single("g1_c", PixelView::from_rgba8(40, 40, &px_c).unwrap()).page_group(1),
        SpriteInput::single("g2_a", view).page_group(2),
    ];
    let opts2 = Options {
        page: PageConstraint::fit_within(Extent::new(128, 44).unwrap()),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        deduplicate: true,
        ..Default::default()
    };
    let prep2 = Atlas::prepare(&sprites_v2, &opts2).unwrap();
    let atlas2 = prep2.layout_incremental(&atlas1).unwrap();
    let p_a = atlas2.sprite("g1_a").unwrap().page_index();
    let p_b = atlas2.sprite("g1_b").unwrap().page_index();
    let p_c = atlas2.sprite("g1_c").unwrap().page_index();
    assert_eq!(p_a, p_b);
    assert_eq!(
        p_b, p_c,
        "incremental layout must keep all group 1 frames on the same page"
    );
}

#[test]
fn runtime_atlas_cjk_glyph_auto_grow_resize_page_and_in_place_update() {
    use tex_packer_core::UvOrigin;

    let mut opts = RuntimeAtlasOptions::glyph_atlas(
        Extent::new(64, 64).unwrap(),
        Extent::new(256, 256).unwrap(),
    );
    opts.cpu_mirror = true;
    let mut rt = RuntimeAtlas::new(opts).unwrap();

    // Insert enough 20x20 R8 glyphs to force 64x64 -> 128x128 -> 256x256 in-place growth!
    let mut handles = Vec::new();
    for i in 0..40u8 {
        let glyph = vec![i.wrapping_mul(5).wrapping_add(17); 20 * 20];
        let h = rt
            .insert_keyed(
                format!("char_{i}"),
                PixelView::from_r8(20, 20, &glyph).unwrap(),
            )
            .unwrap();
        let reg = rt.resolve(h).unwrap();
        handles.push((h, reg.content, i));
    }

    let cmds = rt.drain_updates();
    let resize_events: Vec<_> = cmds
        .iter()
        .filter_map(|c| match c {
            AtlasUpdate::ResizePage {
                page,
                old_size,
                new_size,
                ..
            } => Some((*page, *old_size, *new_size)),
            _ => None,
        })
        .collect();
    assert!(
        !resize_events.is_empty(),
        "CJK glyph atlas must emit ResizePage instead of creating extra pages"
    );
    assert_eq!(
        rt.stats().num_pages,
        1,
        "must stay on a single grown GPU texture page"
    );

    let page0 = rt.resolve(handles[0].0).unwrap().page;
    let final_size = rt.page_size(page0).unwrap();
    assert!(final_size.width() >= 128 && final_size.height() >= 128);
    assert!(rt.page_revision(page0).unwrap() >= 1);
    assert!(rt.layout_revision() >= 1);

    // Every single handle keeps its exact original pixel Rect AND exact pixels in cpu_mirror!
    let mirror = rt.page_pixels(page0).unwrap();
    for &(h, orig_content, i) in &handles {
        let reg = rt.resolve(h).unwrap();
        assert_eq!(
            reg.content, orig_content,
            "grow_page must never move existing rects"
        );
        assert_eq!(reg.page_size, final_size);
        let expected_u0 = orig_content.x as f32 / final_size.width() as f32;
        assert!((reg.uv[0] - expected_u0).abs() < 1e-6);
        let quad = reg.uv_quad(UvOrigin::TopLeft);
        assert_eq!(quad[0], [reg.uv[0], reg.uv[1]]);
        assert_eq!(quad[2], [reg.uv[2], reg.uv[3]]);

        let val = i.wrapping_mul(5).wrapping_add(17);
        assert_eq!(
            mirror.as_view().pixel_rgba(orig_content.x, orig_content.y)[0],
            val,
            "CPU mirror must preserve top-left glyph pixels across ResizePage"
        );
    }

    // In-place pixel update without moving slot!
    let updated = vec![250u8; 20 * 20];
    rt.update(handles[0].0, PixelView::from_r8(20, 20, &updated).unwrap())
        .unwrap();
    let upd_cmds = rt.drain_updates();
    assert_eq!(upd_cmds.len(), 1);
    assert!(matches!(upd_cmds[0], AtlasUpdate::Upload { .. }));
    assert_eq!(
        rt.page_pixels(page0)
            .unwrap()
            .as_view()
            .pixel_rgba(handles[0].1.x, handles[0].1.y)[0],
        250
    );

    // Explicit grow_page when max_page_size is None also allows subsequent larger allocations on `p`,
    // without silently widening future freshly created pages past `page_size` (32x32).
    let mut manual = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: Extent::new(32, 32).unwrap(),
        max_page_size: None,
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        ..Default::default()
    })
    .unwrap();
    let h_small = manual.allocate(Extent::new(16, 16).unwrap()).unwrap();
    let p = manual.resolve(h_small).unwrap().page;
    manual.grow_page(p, Extent::new(64, 64).unwrap()).unwrap();
    let h_big = manual.allocate(Extent::new(48, 48).unwrap()).unwrap();
    assert_eq!(manual.resolve(h_big).unwrap().page, p);
    // Page `p` cannot hold another 48x48, and fresh pages stay capped at 32x32.
    assert!(manual.allocate(Extent::new(48, 48).unwrap()).is_err());
    assert_eq!(manual.stats().num_pages, 1);
}

#[test]
fn runtime_atlas_audit_atomicity_buddy_fresh_page_and_compact_no_inflation() {
    use tex_packer_core::TexPackerError;
    use tex_packer_layout::DynamicAllocatorKind;

    // 1. Atomic rollback when auto-grow succeeds structurally but upload patch exceeds `max_buffer_bytes`.
    let mut rt = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: Extent::new(32, 32).unwrap(),
        max_page_size: Some(Extent::new(64, 64).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        cpu_mirror: false,
        max_buffer_bytes: 40 * 40 * 4 - 1,
        ..Default::default()
    })
    .unwrap();
    let small_px = solid_rgba(24, 24, [10, 20, 30, 255]);
    let h0 = rt
        .insert_keyed("small", PixelView::from_rgba8(24, 24, &small_px).unwrap())
        .unwrap();
    let p0 = rt.resolve(h0).unwrap().page;
    let _ = rt.drain_updates();

    let big_px = solid_rgba(40, 40, [40, 50, 60, 255]);
    let err = rt
        .insert_keyed("big", PixelView::from_rgba8(40, 40, &big_px).unwrap())
        .unwrap_err();
    assert!(matches!(
        err,
        TexPackerError::AllocationLimitExceeded { .. }
    ));
    assert_eq!(rt.page_size(p0), Some(Extent::new(32, 32).unwrap()));
    assert_eq!(rt.page_revision(p0), Some(0));
    assert_eq!(rt.layout_revision(), 0);
    assert!(
        rt.drain_updates().is_empty(),
        "failed insert must not leak ResizePage/CreatePage updates"
    );

    // 2. QuadtreeBuddy fresh-page candidate sizing steps past 48x48 to 96x96 for a 40x40 item.
    let mut buddy_rt = RuntimeAtlas::new(RuntimeAtlasOptions {
        allocator: DynamicAllocatorKind::QuadtreeBuddy { min_tile: 16 },
        page_size: Extent::new(48, 48).unwrap(),
        max_page_size: Some(Extent::new(96, 96).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        ..Default::default()
    })
    .unwrap();
    let hb = buddy_rt.allocate(Extent::new(40, 40).unwrap()).unwrap();
    let pb = buddy_rt.resolve(hb).unwrap().page;
    assert_eq!(buddy_rt.page_size(pb), Some(Extent::new(96, 96).unwrap()));

    // 3. `compact()` must not inflate total GPU area for orthogonal skinny grown pages.
    let mut ortho = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: Extent::new(16, 16).unwrap(),
        max_page_size: None,
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        ..Default::default()
    })
    .unwrap();
    let a = ortho.allocate(Extent::new(16, 16).unwrap()).unwrap();
    let pa = ortho.resolve(a).unwrap().page;
    ortho.grow_page(pa, Extent::new(128, 16).unwrap()).unwrap();
    let _wide = ortho.allocate(Extent::new(112, 16).unwrap()).unwrap();
    let b = ortho.allocate(Extent::new(16, 16).unwrap()).unwrap();
    let pb2 = ortho.resolve(b).unwrap().page;
    ortho.grow_page(pb2, Extent::new(16, 128).unwrap()).unwrap();
    let _tall = ortho.allocate(Extent::new(16, 112).unwrap()).unwrap();
    ortho.evict_immediate(a);
    ortho.evict_immediate(b);
    let area_before = ortho.stats().capacity_area;
    assert_eq!(area_before, 128 * 16 + 16 * 128);
    assert_eq!(
        ortho.compact().unwrap(),
        0,
        "compact must reject plans that inflate total page area (e.g. 4096 -> 16384)"
    );
    assert_eq!(ortho.stats().capacity_area, area_before);
}

#[test]
fn rotated_odd_height_mip_rg8_normal_z_bleed_threshold_and_schema_v4_guards() {
    use tex_packer_core::{
        ChannelSemantic, ChannelSpec, GutterMode, NormalRotation, PixelFormat, SamplingOptions,
        UvOrigin,
    };

    // 1. Rotated 1x3 [0, 0, 255] sprite with mip_levels=2 + ClampEdge:
    //    `mip_levels=2` enforces `extrude=2, align=2`, so rotated allocation is 8x6 (upright 6x8
    //    doesn't fit on fixed 8x6, forcing `Rotated90Cw`).
    //    Physical 90° CW orientation is 3x1 = [255, 0, 0].
    //    Mip 1 (2x1 physical) must average physical x=0,1 ([255, 0] -> ~188 sRGB) and clamp x=2 (0).
    let mut strip = vec![0u8; 3 * 4];
    strip[0..4].copy_from_slice(&[0, 0, 0, 255]);
    strip[4..8].copy_from_slice(&[0, 0, 0, 255]);
    strip[8..12].copy_from_slice(&[255, 255, 255, 255]);
    let opts_rot = Options {
        page: PageConstraint::fixed_size(Extent::new(8, 6).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Allowed,
        trim: TrimMode::None,
        sampling: SamplingOptions {
            mip_levels: 2,
            gutter_mode: GutterMode::ClampEdge,
            ..Default::default()
        },
        ..Default::default()
    };
    let rot_out = Atlas::pack(
        &[SpriteInput::single(
            "strip",
            PixelView::from_rgba8(1, 3, &strip).unwrap(),
        )],
        &opts_rot,
    )
    .unwrap();
    let sv = rot_out.atlas.sprite("strip").unwrap();
    assert_eq!(sv.orientation(), Orientation::Rotated90Cw);
    let mip1 = &rot_out.pages[0].mips[1];
    let mx = sv.content().x / 2;
    let my = sv.content().y / 2;
    let p0 = mip1.as_view().pixel_rgba(mx, my)[0];
    let p1 = mip1.as_view().pixel_rgba(mx + 1, my)[0];
    assert!(
        (170..=205).contains(&p0),
        "physical mip1 x=0 should average physical [255, 0] in linear sRGB (~188), got {p0}"
    );
    assert_eq!(p1, 0, "physical mip1 x=1 should sample physical x=2 (0)");

    // 2. Rg8 TangentNormal -> Rgba8 output must reconstruct +Z=255 (both upright and rotated).
    let alb_rg = solid_rgba(2, 4, [200, 100, 50, 255]);
    let nrm_rg = vec![128u8; 2 * 4 * 2]; // flat RG8 normal [128, 128]
    let opts_nrm = Options {
        page: PageConstraint::fixed_size(Extent::new(4, 2).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Allowed,
        trim: TrimMode::None,
        channels: vec![
            ChannelSpec::albedo(),
            ChannelSpec {
                name: "normal".into(),
                format: PixelFormat::Rgba8,
                semantic: ChannelSemantic::TangentNormal {
                    rotation: NormalRotation::SwizzleOpenGl,
                },
                default_fill: [128, 128, 255, 255],
            },
        ],
        ..Default::default()
    };
    let nrm_out = Atlas::pack(
        &[SpriteInput::multi("n")
            .channel("albedo", PixelView::from_rgba8(2, 4, &alb_rg).unwrap())
            .channel("normal", PixelView::from_rg8(2, 4, &nrm_rg).unwrap())],
        &opts_nrm,
    )
    .unwrap();
    let nrm_px = nrm_out.pages[1].mips[0].as_view().pixel_rgba(0, 0);
    assert_eq!(
        nrm_px,
        [128, 128, 255, 255],
        "Rg8 flat normal must reconstruct +Z=255 instead of 0"
    );

    // 3. `bleed_threshold` consistently zeroes fringe alpha when weighting secondary mips.
    //    2x2 sprite: top-left (a=255, orm=200), other 3 pixels (a=2 <= threshold=4, orm=0).
    let mut alb_fringe = vec![0u8; 2 * 2 * 4];
    alb_fringe[0..4].copy_from_slice(&[200, 200, 200, 255]);
    alb_fringe[4..8].copy_from_slice(&[10, 10, 10, 2]);
    alb_fringe[8..12].copy_from_slice(&[10, 10, 10, 2]);
    alb_fringe[12..16].copy_from_slice(&[10, 10, 10, 2]);
    let mut orm_fringe = vec![0u8; 2 * 2 * 4];
    orm_fringe[0..4].copy_from_slice(&[200, 200, 200, 255]);
    orm_fringe[4..8].copy_from_slice(&[0, 0, 0, 255]);
    orm_fringe[8..12].copy_from_slice(&[0, 0, 0, 255]);
    orm_fringe[12..16].copy_from_slice(&[0, 0, 0, 255]);
    let opts_thresh = Options {
        page: PageConstraint::fixed_size(Extent::new(8, 8).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        trim: TrimMode::None,
        channels: vec![ChannelSpec::albedo(), ChannelSpec::orm()],
        sampling: SamplingOptions {
            mip_levels: 2,
            alpha_bleed: true,
            bleed_threshold: Some(4),
            mask_secondary_channels: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let thr_out = Atlas::pack(
        &[SpriteInput::multi("f")
            .channel("albedo", PixelView::from_rgba8(2, 2, &alb_fringe).unwrap())
            .channel("orm", PixelView::from_rgba8(2, 2, &orm_fringe).unwrap())],
        &opts_thresh,
    )
    .unwrap();
    let f_sv = thr_out.atlas.sprite("f").unwrap();
    let orm_mip1 = thr_out.pages[1].mips[1]
        .as_view()
        .pixel_rgba(f_sv.content().x / 2, f_sv.content().y / 2);
    assert_eq!(
        orm_mip1[0], 200,
        "secondary mip must exclude fringe pixels with alpha <= bleed_threshold"
    );

    // 4. `PreparedAtlas::bind` rejects tampered atlas splitting a co-page group across pages.
    let p_a = solid_rgba(16, 16, [255, 0, 0, 255]);
    let p_b = solid_rgba(16, 16, [0, 255, 0, 255]);
    let ungrouped_opts = Options {
        page: PageConstraint::fixed_size(Extent::new(16, 16).unwrap()),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        ..Default::default()
    };
    let split_atlas = Atlas::pack(
        &[
            SpriteInput::single("a", PixelView::from_rgba8(16, 16, &p_a).unwrap()),
            SpriteInput::single("b", PixelView::from_rgba8(16, 16, &p_b).unwrap()),
        ],
        &ungrouped_opts,
    )
    .unwrap()
    .atlas;
    assert_eq!(split_atlas.pages().len(), 2);
    let grouped_inputs = [
        SpriteInput::single("a", PixelView::from_rgba8(16, 16, &p_a).unwrap()).page_group(7),
        SpriteInput::single("b", PixelView::from_rgba8(16, 16, &p_b).unwrap()).page_group(7),
    ];
    let grouped_prep = Atlas::prepare(&grouped_inputs, &ungrouped_opts).unwrap();
    assert!(
        grouped_prep.bind(&split_atlas).is_err(),
        "bind must reject an atlas whose regions violate PreparedAtlas co-page groups"
    );

    // 5. Legacy v3 JSON and unknown `swizzle_on_rotate` field must both be rejected cleanly.
    let v4_json = nrm_out.atlas.to_json_pretty().unwrap();
    let v3_json = v4_json.replacen("\"schema_version\": 4", "\"schema_version\": 3", 1);
    assert!(Atlas::from_json(&v3_json).is_err());
    let legacy_field = v4_json.replace(
        "\"rotation\": \"SwizzleOpenGl\"",
        "\"swizzle_on_rotate\": true",
    );
    assert!(Atlas::from_json(&legacy_field).is_err());

    // 6. High-coordinate polygon inflation (1024x1024, inflate_px=0.7071) emits clean non-degenerate vertices.
    let big_sq = solid_rgba(1024, 1024, [255, 255, 255, 255]);
    let poly_opts = Options {
        page: PageConstraint::fixed_size(Extent::new(1024, 1024).unwrap()),
        spacing: Spacing::ZERO,
        trim: TrimMode::None,
        extract_polygons: Some(PolygonOptions {
            max_vertices: 8,
            alpha_threshold: 1,
            inflate_px: std::f32::consts::FRAC_1_SQRT_2,
        }),
        ..Default::default()
    };
    let poly_out = Atlas::pack(
        &[SpriteInput::single(
            "sq",
            PixelView::from_rgba8(1024, 1024, &big_sq).unwrap(),
        )],
        &poly_opts,
    )
    .unwrap();
    let poly_sv = poly_out.atlas.sprite("sq").unwrap();
    let mesh = poly_sv.polygon_mesh(UvOrigin::TopLeft, [0.5, 0.5]);
    assert!(mesh.vertices.len() >= 3);
    for i in 0..mesh.vertices.len() {
        let a = mesh.vertices[i].pos_px;
        let b = mesh.vertices[(i + 1) % mesh.vertices.len()].pos_px;
        assert!(
            (a[0] - b[0]).abs() > 1e-4 || (a[1] - b[1]).abs() > 1e-4,
            "degenerate zero-length edge in polygon_mesh: {a:?} -> {b:?}"
        );
    }
}
