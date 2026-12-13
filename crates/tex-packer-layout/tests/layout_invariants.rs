use tex_packer_layout::{
    AllocToken, DynamicAllocator, DynamicAllocatorKind, Extent, LayoutError, LayoutItem,
    LayoutOptions, Objective, PageConstraint, PageShape, Rect, RotationPolicy, Search, Spacing,
    pack,
};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: u32, hi: u32) -> u32 {
        lo + (self.next_u64() as u32) % (hi - lo + 1)
    }
}

/// Independent pixel-level bitmap oracle proving ZERO overlap at every step.
struct BitmapOracle {
    w: usize,
    h: usize,
    pixels: Vec<u32>,
}

impl BitmapOracle {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w: w as usize,
            h: h as usize,
            pixels: vec![0; w as usize * h as usize],
        }
    }

    fn mark(&mut self, rect: Rect, tag: u32) {
        assert!(
            rect.end_x() <= self.w as u64,
            "rect escapes width: {rect:?}"
        );
        assert!(
            rect.end_y() <= self.h as u64,
            "rect escapes height: {rect:?}"
        );
        for y in rect.y..rect.y + rect.h {
            for x in rect.x..rect.x + rect.w {
                let idx = y as usize * self.w + x as usize;
                assert_eq!(
                    self.pixels[idx], 0,
                    "OVERLAP detected at ({x},{y}): existing tag {}, new tag {tag}, rect={rect:?}",
                    self.pixels[idx]
                );
                self.pixels[idx] = tag;
            }
        }
    }

    fn unmark(&mut self, rect: Rect, tag: u32) {
        for y in rect.y..rect.y + rect.h {
            for x in rect.x..rect.x + rect.w {
                let idx = y as usize * self.w + x as usize;
                assert_eq!(
                    self.pixels[idx], tag,
                    "corrupted pixel tag at ({x},{y}) during free"
                );
                self.pixels[idx] = 0;
            }
        }
    }

    fn assert_empty(&self) {
        assert!(
            self.pixels.iter().all(|&p| p == 0),
            "bitmap not empty after freeing all allocations"
        );
    }
}

#[test]
fn p0_mixed_height_shelf_regression_never_overlaps() {
    let page = Extent::new(8, 8).unwrap();
    for kind in [
        DynamicAllocatorKind::BucketedShelf,
        DynamicAllocatorKind::SplitTreeGuillotine,
        DynamicAllocatorKind::QuadtreeBuddy { min_tile: 4 },
    ] {
        let mut alloc = DynamicAllocator::new(kind, page).unwrap();
        let mut oracle = BitmapOracle::new(8, 8);

        let a = alloc.allocate(Extent::new(4, 8).unwrap(), false);
        if let Some(a) = a {
            oracle.mark(a.rect, 1);
            if let Some(b) = alloc.allocate(Extent::new(4, 4).unwrap(), false) {
                oracle.mark(b.rect, 2);
                assert!(alloc.deallocate(b.token));
                oracle.unmark(b.rect, 2);
                // Double free must safely return false.
                assert!(!alloc.deallocate(b.token));

                if let Some(c) = alloc.allocate(Extent::new(4, 4).unwrap(), false) {
                    oracle.mark(c.rect, 3);
                    if let Some(d) = alloc.allocate(Extent::new(4, 4).unwrap(), false) {
                        oracle.mark(d.rect, 4);
                        assert!(alloc.deallocate(d.token));
                        oracle.unmark(d.rect, 4);
                    }
                    assert!(alloc.deallocate(c.token));
                    oracle.unmark(c.rect, 3);
                }
            }
            assert!(alloc.deallocate(a.token));
            oracle.unmark(a.rect, 1);
        }
        oracle.assert_empty();
        assert!(alloc.is_empty());
    }
}

#[test]
fn dynamic_allocators_bitmap_oracle_fuzz_all_strategies() {
    let configs = [
        (
            DynamicAllocatorKind::BucketedShelf,
            Extent::new(64, 64).unwrap(),
        ),
        (
            DynamicAllocatorKind::BucketedShelf,
            Extent::new(96, 48).unwrap(),
        ),
        (
            DynamicAllocatorKind::SplitTreeGuillotine,
            Extent::new(64, 64).unwrap(),
        ),
        (
            DynamicAllocatorKind::SplitTreeGuillotine,
            Extent::new(96, 48).unwrap(),
        ),
        (
            DynamicAllocatorKind::QuadtreeBuddy { min_tile: 4 },
            Extent::new(64, 64).unwrap(),
        ),
        (
            DynamicAllocatorKind::QuadtreeBuddy { min_tile: 4 },
            Extent::new(96, 48).unwrap(),
        ),
    ];

    for (kind, size) in configs {
        for seed in 0u64..16 {
            let mut rng = Rng::new(seed * 1009 + 7);
            let mut alloc = DynamicAllocator::new(kind, size).unwrap();
            let mut oracle = BitmapOracle::new(size.width(), size.height());
            let mut live: Vec<(AllocToken, Rect, u32)> = Vec::new();
            let mut stale: Vec<AllocToken> = Vec::new();
            let mut next_tag = 1u32;

            for _step in 0..800 {
                let op = rng.range(0, 99);
                if op < 58 || live.is_empty() {
                    let w = rng.range(1, 24);
                    let h = rng.range(1, 24);
                    let rot = rng.range(0, 1) == 1;
                    if let Some(a) = alloc.allocate(Extent::new(w, h).unwrap(), rot) {
                        let tag = next_tag;
                        next_tag += 1;
                        oracle.mark(a.rect, tag);
                        live.push((a.token, a.rect, tag));
                    }
                } else if op < 95 {
                    let pick = rng.range(0, (live.len() - 1) as u32) as usize;
                    let (token, rect, tag) = live.swap_remove(pick);
                    assert!(alloc.deallocate(token), "valid token failed to deallocate");
                    oracle.unmark(rect, tag);
                    stale.push(token);
                } else if !stale.is_empty() {
                    // Verify stale token rejection.
                    let pick = rng.range(0, (stale.len() - 1) as u32) as usize;
                    assert!(
                        !alloc.deallocate(stale[pick]),
                        "stale token must be rejected"
                    );
                }
                assert_eq!(alloc.stats().live_count, live.len());
            }

            // Free all live entries and verify full reclamation & zero residual pixels.
            for (token, rect, tag) in live.drain(..) {
                assert!(alloc.deallocate(token));
                oracle.unmark(rect, tag);
            }
            oracle.assert_empty();
            assert!(alloc.is_empty());

            // Must be able to allocate a large fresh block proving coalescing succeeded.
            let probe = Extent::new(32, 32).unwrap();
            let check = alloc
                .allocate(probe, false)
                .expect("coalesced empty allocator must fit 32x32");
            assert!(alloc.deallocate(check.token));
        }
    }
}

#[test]
fn true_maxrects_packs_cross_split_counterexample_on_one_page() {
    // 10x10 page, no rotation, zero spacing: [7x7, 3x10] MUST fit on 1 page!
    let items = [
        LayoutItem::new(0, 7, 7).unwrap(),
        LayoutItem::new(1, 3, 10).unwrap(),
    ];
    let opts = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(10, 10).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        search: Search::Balanced,
        ..Default::default()
    };
    let plan = pack(&items, &opts).unwrap();
    assert_eq!(plan.pages().len(), 1);
    assert_eq!(plan.pages()[0].size(), Extent::new(10, 10).unwrap());
}

#[test]
fn skyline_wastemap_and_portfolio_pack_hole_counterexample_on_one_page() {
    // 6x6 page, no rotation, zero spacing: [3x4, 6x2, 3x4] MUST fit on 1 page!
    let items = [
        LayoutItem::new(0, 3, 4).unwrap(),
        LayoutItem::new(1, 6, 2).unwrap(),
        LayoutItem::new(2, 3, 4).unwrap(),
    ];
    let opts = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(6, 6).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        search: Search::Balanced,
        ..Default::default()
    };
    let plan = pack(&items, &opts).unwrap();
    assert_eq!(plan.pages().len(), 1);
}

#[test]
fn higher_search_tiers_never_regress_below_lower_tiers() {
    // Includes the exact 4-rect Astra counterexample where v0.3 Quality scored 2 pages vs Fast's 1 page!
    let four_rect = vec![
        LayoutItem::new(0, 3, 4).unwrap(),
        LayoutItem::new(1, 2, 3).unwrap(),
        LayoutItem::new(2, 3, 2).unwrap(),
        LayoutItem::new(3, 6, 1).unwrap(),
    ];
    let base = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(6, 6).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        objective: Objective::MinimizePages,
        ..Default::default()
    };
    let p_fast = pack(
        &four_rect,
        &LayoutOptions {
            search: Search::Fast,
            ..base
        },
    )
    .unwrap();
    let p_bal = pack(
        &four_rect,
        &LayoutOptions {
            search: Search::Balanced,
            ..base
        },
    )
    .unwrap();
    let p_tho = pack(
        &four_rect,
        &LayoutOptions {
            search: Search::Thorough,
            ..base
        },
    )
    .unwrap();
    let p_ins = pack(
        &four_rect,
        &LayoutOptions {
            search: Search::Insane {
                iterations: 32,
                seed: 42,
            },
            ..base
        },
    )
    .unwrap();

    assert_eq!(p_fast.pages().len(), 1);
    assert!(p_bal.pages().len() <= p_fast.pages().len());
    assert!(p_tho.pages().len() <= p_bal.pages().len());
    assert!(p_ins.pages().len() <= p_tho.pages().len());

    // Randomized monotonicity check across 10 seeds.
    for seed in 1u64..=10 {
        let mut rng = Rng::new(seed * 7919);
        let items: Vec<LayoutItem> = (0..45)
            .map(|id| LayoutItem::new(id, rng.range(8, 96), rng.range(8, 96)).unwrap())
            .collect();
        let opts_base = LayoutOptions {
            page: PageConstraint::fit_within(Extent::new(512, 512).unwrap()).power_of_two(),
            spacing: Spacing {
                border: 2,
                gap: 2,
                extrude: 1,
                align: 1,
            },
            rotation: RotationPolicy::Allowed,
            objective: Objective::MinimizePages,
            ..Default::default()
        };
        let score = |s: Search| {
            let plan = pack(
                &items,
                &LayoutOptions {
                    search: s,
                    ..opts_base
                },
            )
            .unwrap();
            let st = plan.stats();
            (st.num_pages, st.page_area)
        };
        let sf = score(Search::Fast);
        let sb = score(Search::Balanced);
        let st = score(Search::Thorough);
        let si = score(Search::Insane {
            iterations: 24,
            seed: 99,
        });
        assert!(
            sb <= sf,
            "seed {seed}: Balanced {sb:?} regressed vs Fast {sf:?}"
        );
        assert!(
            st <= sb,
            "seed {seed}: Thorough {st:?} regressed vs Balanced {sb:?}"
        );
        assert!(
            si <= st,
            "seed {seed}: Insane {si:?} regressed vs Thorough {st:?}"
        );
    }
}

#[test]
fn hard_page_limit_is_never_breached_under_pot_or_square() {
    let items: Vec<LayoutItem> = (0..25)
        .map(|id| LayoutItem::new(id, 40, 30).unwrap())
        .collect();
    let limit = Extent::new(300, 180).unwrap();

    for shape in [
        PageShape::Free,
        PageShape::PowerOfTwo,
        PageShape::Square,
        PageShape::PowerOfTwoSquare,
        PageShape::MultipleOf(16),
    ] {
        let opts = LayoutOptions {
            page: PageConstraint::fit_within(limit).with_shape(shape),
            spacing: Spacing::ZERO,
            search: Search::Balanced,
            ..Default::default()
        };
        let plan = pack(&items, &opts).unwrap();
        for page in plan.pages() {
            assert!(
                page.size().width() <= limit.width(),
                "{shape:?} breached width"
            );
            assert!(
                page.size().height() <= limit.height(),
                "{shape:?} breached height"
            );
            assert!(opts.page.is_valid_page_size(page.size()));
        }
    }
}

#[test]
fn block_alignment_guarantees_exact_multiples_and_containment() {
    let items: Vec<LayoutItem> = (0..60)
        .map(|id| LayoutItem::new(id, 13 + (id % 19), 9 + (id % 23)).unwrap())
        .collect();
    let opts = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(512, 512).unwrap()).multiple_of(4),
        spacing: Spacing {
            border: 3,
            gap: 2,
            extrude: 1,
            align: 4,
        },
        rotation: RotationPolicy::Allowed,
        search: Search::Balanced,
        ..Default::default()
    };
    let plan = pack(&items, &opts).unwrap();
    for p in plan.placements() {
        assert_eq!(p.allocation.x % 4, 0);
        assert_eq!(p.allocation.y % 4, 0);
        assert_eq!(p.allocation.w % 4, 0);
        assert_eq!(p.allocation.h % 4, 0);
        assert!(p.allocation.contains(&p.content));
    }
}

#[test]
fn non_monotonic_size_search_finds_compact_4x4() {
    let items = [
        LayoutItem::new(0, 2, 2).unwrap(),
        LayoutItem::new(1, 3, 2).unwrap(),
        LayoutItem::new(2, 1, 4).unwrap(),
    ];
    let opts = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(5, 5).unwrap()).square(),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        search: Search::Balanced,
        ..Default::default()
    };
    let plan = pack(&items, &opts).unwrap();
    assert_eq!(plan.pages().len(), 1);
    assert_eq!(plan.pages()[0].size(), Extent::new(4, 4).unwrap());
}

#[test]
fn oversized_item_reports_structured_item_too_large() {
    let items = [LayoutItem::new(77, 300, 100).unwrap()];
    let opts = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(300, 300).unwrap()).power_of_two(),
        spacing: Spacing::ZERO,
        ..Default::default()
    };
    // Max legal PoT size inside 300x300 is 256x256!
    let err = pack(&items, &opts).unwrap_err();
    assert!(matches!(
        err,
        LayoutError::ItemTooLarge {
            id: 77,
            max_width: 256,
            max_height: 256,
            ..
        }
    ));
}

#[test]
fn degenerate_full_page_multipage_is_fast_linear() {
    let items: Vec<LayoutItem> = (0..1500)
        .map(|id| LayoutItem::new(id, 64, 64).unwrap())
        .collect();
    let opts = LayoutOptions {
        page: PageConstraint::fixed_size(Extent::new(64, 64).unwrap()),
        spacing: Spacing::ZERO,
        search: Search::Fast,
        ..Default::default()
    };
    let plan = pack(&items, &opts).unwrap();
    assert_eq!(plan.pages().len(), 1500);
    assert_eq!(plan.placements().len(), 1500);
}

#[test]
fn deterministic_across_repeated_runs_all_tiers() {
    let mut rng = Rng::new(0xCAFE_BABE);
    let items: Vec<LayoutItem> = (0..80)
        .map(|id| LayoutItem::new(id, rng.range(6, 70), rng.range(6, 70)).unwrap())
        .collect();

    for search in [
        Search::Fast,
        Search::Balanced,
        Search::Thorough,
        Search::Insane {
            iterations: 40,
            seed: 12345,
        },
    ] {
        let opts = LayoutOptions {
            page: PageConstraint::fit_within(Extent::new(512, 512).unwrap()).power_of_two(),
            search,
            ..Default::default()
        };
        let a = pack(&items, &opts).unwrap();
        let b = pack(&items, &opts).unwrap();
        assert_eq!(a, b, "non-deterministic output for {search:?}");
    }
}

#[test]
fn shelf_u32_max_quantization_never_wraps_or_overlaps() {
    let page = Extent::new(1, u32::MAX).unwrap();
    let mut alloc = tex_packer_layout::dynamic::BucketedShelfAllocator::new(page);
    let first = alloc
        .allocate(Extent::new(1, u32::MAX).unwrap(), false)
        .expect("full height must fit");
    assert_eq!(first.rect, Rect::new(0, 0, 1, u32::MAX));
    // Must NEVER wrap shelf height to 0 and grant a second overlapping allocation!
    assert!(
        alloc.allocate(Extent::new(1, 1).unwrap(), false).is_none(),
        "allocator must be full after occupying 1 x u32::MAX"
    );
    assert!(alloc.deallocate(first.token));
    assert!(alloc.allocate(Extent::new(1, 1).unwrap(), false).is_some());
}

#[test]
fn alloc_token_rejects_cross_instance_deallocate() {
    let page = Extent::new(128, 128).unwrap();
    for kind in [
        DynamicAllocatorKind::BucketedShelf,
        DynamicAllocatorKind::SplitTreeGuillotine,
        DynamicAllocatorKind::QuadtreeBuddy { min_tile: 16 },
    ] {
        let mut a = DynamicAllocator::new(kind, page).unwrap();
        let mut b = DynamicAllocator::new(kind, page).unwrap();
        let ta = a.allocate(Extent::new(32, 32).unwrap(), false).unwrap();
        let tb = b.allocate(Extent::new(32, 32).unwrap(), false).unwrap();
        assert!(!b.deallocate(ta.token), "{kind:?} accepted foreign token A");
        assert!(!a.deallocate(tb.token), "{kind:?} accepted foreign token B");
        assert!(a.deallocate(ta.token));
        assert!(b.deallocate(tb.token));
    }
}

#[test]
fn quadtree_buddy_extreme_strip_never_overflows_stack() {
    let page = Extent::new(65537, 65536).unwrap();
    let mut alloc = tex_packer_layout::dynamic::QuadtreeBuddyAllocator::new(page, 1).unwrap();
    let a = alloc.allocate(Extent::new(1, 1).unwrap(), false).unwrap();
    assert!(alloc.deallocate(a.token));
    alloc.clear();
    assert_eq!(alloc.stats().live_count, 0);
}

#[test]
fn free_and_multiple_of_monotonicity_never_regresses_on_thin_rects() {
    let mut rng = Rng::new(0x7468_696E_u64);
    let items: Vec<LayoutItem> = (0..60)
        .map(|id| {
            let long = rng.range(60, 220);
            let short = rng.range(4, 18);
            if id % 2 == 0 {
                LayoutItem::new(id, long, short).unwrap()
            } else {
                LayoutItem::new(id, short, long).unwrap()
            }
        })
        .collect();

    for shape in [
        PageConstraint::fit_within(Extent::new(2048, 2048).unwrap()),
        PageConstraint::fit_within(Extent::new(2048, 2048).unwrap()).multiple_of(8),
        PageConstraint::fit_within(Extent::new(2048, 2048).unwrap()).square(),
    ] {
        for objective in [
            Objective::MinimizePages,
            Objective::MinimizeArea,
            Objective::MinimizeGpuBytes { bytes_per_pixel: 4 },
        ] {
            let eval = |search| {
                let opts = LayoutOptions {
                    page: shape,
                    spacing: Spacing {
                        border: 0,
                        gap: 4,
                        extrude: 0,
                        align: 1,
                    },
                    objective,
                    search,
                    ..Default::default()
                };
                let plan = pack(&items, &opts).unwrap();
                let st = plan.stats();
                match objective {
                    Objective::MinimizePages => (st.num_pages as u128, st.page_area),
                    Objective::MinimizeArea => (st.page_area, st.num_pages as u128),
                    Objective::MinimizeGpuBytes { bytes_per_pixel } => {
                        (st.page_area * bytes_per_pixel as u128, st.num_pages as u128)
                    }
                }
            };
            let s_fast = eval(Search::Fast);
            let s_bal = eval(Search::Balanced);
            let s_tho = eval(Search::Thorough);
            let s_ins = eval(Search::Insane {
                iterations: 16,
                seed: 7,
            });
            assert!(
                s_bal <= s_fast,
                "Balanced regressed vs Fast: {s_bal:?} > {s_fast:?}"
            );
            assert!(
                s_tho <= s_bal,
                "Thorough regressed vs Balanced: {s_tho:?} > {s_bal:?}"
            );
            assert!(
                s_ins <= s_tho,
                "Insane regressed vs Thorough: {s_ins:?} > {s_tho:?}"
            );
        }
    }
}

#[test]
fn balanced_full_page_and_half_page_plus_one_are_linear() {
    for dim in [64u32, 33u32] {
        let items: Vec<LayoutItem> = (0..2500)
            .map(|id| LayoutItem::new(id, dim, dim).unwrap())
            .collect();
        let opts = LayoutOptions {
            page: PageConstraint::fixed_size(Extent::new(64, 64).unwrap()),
            spacing: Spacing::ZERO,
            search: Search::Balanced,
            ..Default::default()
        };
        let plan = pack(&items, &opts).unwrap();
        assert_eq!(plan.pages().len(), 2500);
        assert_eq!(plan.placements().len(), 2500);
    }
}

#[test]
fn layout_plan_validate_rejects_mismatched_constraints() {
    let items = [LayoutItem::new(0, 8, 8).unwrap()];
    let loose = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(64, 64).unwrap()),
        spacing: Spacing::ZERO,
        ..Default::default()
    };
    let plan = pack(&items, &loose).unwrap();

    // Must fail when validated against fixed 64x64 or tighter max_pages=0 or extra border.
    let fixed_opts = LayoutOptions {
        page: PageConstraint::fixed_size(Extent::new(64, 64).unwrap()),
        ..loose
    };
    assert!(plan.validate(&fixed_opts).is_err());

    let zero_pages = LayoutOptions {
        max_pages: Some(0),
        ..loose
    };
    assert!(plan.validate(&zero_pages).is_err());

    let bordered = LayoutOptions {
        spacing: Spacing {
            border: 4,
            ..Spacing::ZERO
        },
        ..loose
    };
    assert!(plan.validate(&bordered).is_err());
}
