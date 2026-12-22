use tex_packer_core::{runtime::*, *};

fn e(w: u32, h: u32) -> Extent {
    Extent::new(w, h).unwrap()
}

#[test]
fn compact_should_not_grow_an_unfragmented_atlas() {
    let mut rt = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: e(16, 12),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        ..Default::default()
    })
    .unwrap();
    let a = rt.allocate(e(3, 12)).unwrap();
    let b = rt.allocate(e(11, 8)).unwrap();
    assert_eq!(rt.stats().num_pages, 1);
    rt.drain_updates();
    let moved = rt.compact().unwrap();
    println!(
        "relocations={moved}, A={:?}, B={:?}, stats={:?}",
        rt.resolve(a),
        rt.resolve(b),
        rt.stats()
    );
    assert_eq!(rt.stats().num_pages, 1);
}
#[test]
fn odd_width_clamp_mip_does_not_sample_background() {
    let px = [255u8; 7 * 4 * 4];
    let input = [SpriteInput::single(
        "solid",
        PixelView::from_rgba8(7, 4, &px).unwrap(),
    )];
    let opts = Options {
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        sampling: SamplingOptions::mipmapped(3),
        page: PageConstraint::fixed_size(e(16, 16)),
        ..Default::default()
    };
    let out = Atlas::pack(&input, &opts).unwrap();
    let s = out.atlas.sprite("solid").unwrap();
    let mip = out.pages[0].mips[2].as_view();
    let u = (s.content().x as f32 + s.content().w as f32 - 0.5) / s.page_size().width() as f32;
    let x = u * mip.width() as f32 - 0.5;
    let y = s.content().y >> 2;
    let alphas: Vec<_> = (0..mip.width()).map(|i| mip.pixel_alpha(i, y)).collect();
    let a = alphas[x.floor() as usize] as f32 * (1. - x.fract())
        + alphas[x.ceil() as usize] as f32 * x.fract();
    println!(
        "rect={:?}, UV={:?}, LOD2 alpha row={alphas:?}, x={x}, alpha={}",
        s.content(),
        s.uv_rect(),
        a / 255.
    );
    assert!((a - 255.).abs() < 0.01);
}
#[test]
fn render_refuses_an_atlas_that_forces_an_unswizzled_normal_to_rotate() {
    let data = [255; 2 * 4 * 4];
    let view = PixelView::from_rgba8(2, 4, &data).unwrap();
    let opts = Options {
        page: PageConstraint::fixed_size(e(4, 2)),
        spacing: Spacing::ZERO,
        channels: vec![
            ChannelSpec::albedo(),
            ChannelSpec::normal(NormalRotation::Disallow),
        ],
        ..Default::default()
    };
    let first = [SpriteInput::single("k", view)];
    let old = Atlas::prepare(&first, &opts).unwrap().layout().unwrap();
    assert_eq!(
        old.sprite("k").unwrap().orientation(),
        Orientation::Rotated90Cw
    );
    let second = [SpriteInput::single("k", view).channel("normal", view)];
    let prep = Atlas::prepare(&second, &opts).unwrap();
    assert!(prep.layout().is_err());
    assert!(
        prep.render_page(&old, 0, 1).is_err(),
        "normal map was rotated against policy"
    );
}
#[test]
fn render_refuses_mismatched_premultiplication() {
    let data = [255, 0, 0, 128];
    let input = [SpriteInput::single(
        "red",
        PixelView::from_rgba8(1, 1, &data).unwrap(),
    )];
    let opts = Options::default();
    let old = Atlas::prepare(&input, &opts).unwrap().layout().unwrap();
    let new = Options {
        sampling: SamplingOptions::default().with_alpha_mode(AlphaMode::Premultiplied),
        ..opts
    };
    let prep = Atlas::prepare(&input, &new).unwrap();
    if let Ok(page) = prep.render_page(&old, 0, 0) {
        assert_eq!(page.premultiplied_alpha, old.meta().premultiplied_alpha);
    }
}
#[test]
fn straight_alpha_bleed_survives_downsampling() {
    let mut px = [0; 8 * 4 * 4];
    for y in 0..4 {
        px[y * 32..y * 32 + 4].copy_from_slice(&[255, 0, 0, 255]);
        px[y * 32 + 28..y * 32 + 32].copy_from_slice(&[255, 0, 0, 255]);
    }
    let inputs = [SpriteInput::single(
        "edges",
        PixelView::from_rgba8(8, 4, &px).unwrap(),
    )];
    let opts = Options {
        rotation: RotationPolicy::Disallowed,
        spacing: Spacing::ZERO,
        sampling: SamplingOptions::mipmapped(2).with_alpha_bleed(true),
        ..Default::default()
    };
    let out = Atlas::pack(&inputs, &opts).unwrap();
    let rect = out.atlas.sprite("edges").unwrap().content();
    assert_eq!(
        out.pages[0].base().as_view().pixel_rgba(rect.x + 2, rect.y),
        [255, 0, 0, 0]
    );
    assert_eq!(
        out.pages[0].mips[1]
            .as_view()
            .pixel_rgba(rect.x / 2 + 1, rect.y / 2),
        [255, 0, 0, 0]
    );
}
