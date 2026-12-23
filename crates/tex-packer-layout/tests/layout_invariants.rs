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

#[test]
fn co_page_groups_stay_strictly_on_one_page_and_preserve_tier_monotonicity() {
    use std::collections::BTreeMap;

    // 3 Flipbook groups (6 frames each) + 12 ungrouped gap-fillers across 256x256 pages.
    let mut items = Vec::new();
    let mut id = 0u32;
    for grp in 1..=3u32 {
        for f in 0..6u32 {
            items.push(
                LayoutItem::new(id, 44 + (f % 3) * 12, 40 + (grp % 2) * 16)
                    .unwrap()
                    .with_page_group(grp),
            );
            id += 1;
        }
    }
    for k in 0..12u32 {
        items.push(LayoutItem::new(id, 24 + (k % 4) * 8, 24 + (k % 3) * 10).unwrap());
        id += 1;
    }

    let mut scores = Vec::new();
    for search in [
        Search::Fast,
        Search::Balanced,
        Search::Thorough,
        Search::Insane {
            iterations: 24,
            seed: 0xC09A_6E55,
        },
    ] {
        let opts = LayoutOptions {
            page: PageConstraint::fit_within(Extent::new(256, 256).unwrap()).power_of_two(),
            spacing: Spacing {
                border: 2,
                gap: 2,
                extrude: 0,
                align: 1,
            },
            objective: Objective::MinimizePages,
            search,
            ..Default::default()
        };
        let plan = pack(&items, &opts).unwrap();
        plan.validate_items(&items, &opts).unwrap();

        let mut grp_page: BTreeMap<u32, u32> = BTreeMap::new();
        for p in plan.placements() {
            let item = items.iter().find(|it| it.id == p.item_id).unwrap();
            if let Some(g) = item.page_group {
                let expected = *grp_page.entry(g).or_insert(p.page_index);
                assert_eq!(
                    p.page_index, expected,
                    "group {g} split across pages under {search:?}"
                );
            }
        }
        let st = plan.stats();
        scores.push((st.num_pages as u128, st.page_area));
    }

    for win in scores.windows(2) {
        assert!(
            win[1] <= win[0],
            "higher search tier regressed on grouped layout: {scores:?}"
        );
    }
}

#[test]
fn co_page_group_exceeding_single_page_returns_group_too_large() {
    // 5 items of 60x60 in one group cannot fit onto a single 128x128 page.
    let items: Vec<LayoutItem> = (0..5u32)
        .map(|id| LayoutItem::new(id, 60, 60).unwrap().with_page_group(7))
        .collect();
    let opts = LayoutOptions {
        page: PageConstraint::fixed_size(Extent::new(128, 128).unwrap()),
        spacing: Spacing::ZERO,
        ..Default::default()
    };
    let err = pack(&items, &opts).unwrap_err();
    assert!(
        matches!(
            err,
            LayoutError::GroupTooLarge {
                group: 7,
                item_count: 5,
                max_width: 128,
                max_height: 128
            }
        ),
        "expected GroupTooLarge, got {err:?}"
    );
}

#[test]
fn dynamic_allocators_grow_in_place_preserves_tokens_and_coalesces_oracle() {
    for kind in [
        DynamicAllocatorKind::BucketedShelf,
        DynamicAllocatorKind::SplitTreeGuillotine,
        DynamicAllocatorKind::QuadtreeBuddy { min_tile: 16 },
    ] {
        let mut alloc = DynamicAllocator::new(kind, Extent::new(64, 64).unwrap()).unwrap();

        // Shrinking must fail cleanly without mutating state.
        assert!(matches!(
            alloc.grow(Extent::new(32, 64).unwrap()),
            Err(LayoutError::InvalidGrow { .. })
        ));
        assert!(matches!(
            alloc.grow(Extent::new(64, 32).unwrap()),
            Err(LayoutError::InvalidGrow { .. })
        ));
        assert_eq!(alloc.size(), Extent::new(64, 64).unwrap());

        let mut live: Vec<(tex_packer_layout::AllocToken, Rect)> = Vec::new();
        for _ in 0..8 {
            if let Some(a) = alloc.allocate(Extent::new(16, 16).unwrap(), false) {
                live.push((a.token, a.rect));
            }
        }
        assert!(!live.is_empty());

        // Grow 64x64 -> 128x128 -> 256x256 in place!
        for target in [
            Extent::new(128, 128).unwrap(),
            Extent::new(256, 256).unwrap(),
        ] {
            alloc.grow(target).unwrap();
            assert_eq!(alloc.size(), target);

            // Allocate additional blocks inside the newly exposed region.
            for _ in 0..12 {
                if let Some(a) = alloc.allocate(Extent::new(24, 24).unwrap(), false) {
                    live.push((a.token, a.rect));
                }
            }

            // Bitmap overlap oracle across all old + new live allocations.
            let w = target.width() as usize;
            let h = target.height() as usize;
            let mut grid = vec![false; w * h];
            for &(_, r) in &live {
                assert!(
                    r.end_x() <= target.width() as u64 && r.end_y() <= target.height() as u64,
                    "{kind:?}: rect {r:?} escapes {target:?}"
                );
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        let idx = y as usize * w + x as usize;
                        assert!(!grid[idx], "{kind:?}: overlap at ({x},{y}) after grow");
                        grid[idx] = true;
                    }
                }
            }
        }

        // Every single original & post-grow token must remain valid for deallocation!
        for (tok, _) in live.drain(..) {
            assert!(alloc.deallocate(tok), "{kind:?}: token lost after grow");
        }
        let st = alloc.stats();
        assert_eq!(st.live_count, 0);
        assert_eq!(st.allocated_area, 0);
        assert_eq!(st.free_area, st.capacity_area);

        // Full 256x256 coalescing check after freeing all legacy + new allocations.
        let full = alloc
            .allocate(Extent::new(256, 256).unwrap(), false)
            .unwrap_or_else(|| panic!("{kind:?} failed to coalesce full 256x256 after grow"));
        assert_eq!(full.rect, Rect::new(0, 0, 256, 256));
        assert!(alloc.deallocate(full.token));

        // Non-square / non-POT grow + clear round-trip check.
        alloc.grow(Extent::new(300, 272).unwrap()).unwrap();
        let extra = alloc
            .allocate(Extent::new(16, 16).unwrap(), false)
            .expect("allocate after non-square grow");
        assert!(alloc.deallocate(extra.token));
        alloc.clear();
        assert_eq!(alloc.size(), Extent::new(300, 272).unwrap());
        assert_eq!(alloc.stats().live_count, 0);
        assert_eq!(alloc.stats().free_area, alloc.stats().capacity_area);
    }
}

#[test]
fn co_page_group_solves_tight_height_and_input_order_puzzles() {
    let fixed_4x4 = LayoutOptions {
        page: PageConstraint::fixed_size(Extent::new(4, 4).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        ..Default::default()
    };

    // Counterexample 1: fits in 4x4 under Height sort order.
    let height_puzzle = [
        LayoutItem::new(0, 2, 3).unwrap().with_page_group(1),
        LayoutItem::new(1, 2, 2).unwrap().with_page_group(1),
        LayoutItem::new(2, 2, 1).unwrap().with_page_group(1),
        LayoutItem::new(3, 1, 2).unwrap().with_page_group(1),
    ];
    // Counterexample 2: fits in 4x4 under original input order (3x1, 1x3, 1x3, 3x1).
    let pinwheel_puzzle = [
        LayoutItem::new(0, 3, 1).unwrap().with_page_group(2),
        LayoutItem::new(1, 1, 3).unwrap().with_page_group(2),
        LayoutItem::new(2, 1, 3).unwrap().with_page_group(2),
        LayoutItem::new(3, 3, 1).unwrap().with_page_group(2),
    ];

    for items in [&height_puzzle[..], &pinwheel_puzzle[..]] {
        for search in [
            Search::Fast,
            Search::Balanced,
            Search::Thorough,
            Search::Insane {
                iterations: 8,
                seed: 7,
            },
        ] {
            let opts = LayoutOptions {
                search,
                ..fixed_4x4
            };
            let plan = pack(items, &opts)
                .unwrap_or_else(|e| panic!("expected 4x4 group fit under {search:?}, got {e:?}"));
            assert_eq!(plan.pages().len(), 1);
            plan.validate_items(items, &opts).unwrap();
        }
    }
}

#[test]
fn co_page_group_area_u128_and_error_classification() {
    // 2 items of u32::MAX x 1 exceed u32::MAX x 1 without u64 area overflow.
    let huge = [
        LayoutItem::new(0, u32::MAX, 1).unwrap().with_page_group(9),
        LayoutItem::new(1, u32::MAX, 1).unwrap().with_page_group(9),
    ];
    let huge_opts = LayoutOptions {
        page: PageConstraint::fixed_size(Extent::new(u32::MAX, 1).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        ..Default::default()
    };
    assert!(matches!(
        pack(&huge, &huge_opts),
        Err(LayoutError::GroupTooLarge { group: 9, .. })
    ));

    // Geometrically impossible 4x4 group whose total area <= 16 (three 3x2 = 18? Use two 3x2 + one 2x2 = 16 -> cannot fit without overlap on 4x4? Two 3x2 need width 3 or height 3; on 4x4 two 3x2 fit side by side? 3+3=6>4, stacked 2+2=4 fits leaving 1x4; add a 2x2 (area 4, total 16) cannot fit in 1x4!).
    let geom_impossible = [
        LayoutItem::new(0, 3, 2).unwrap().with_page_group(5),
        LayoutItem::new(1, 3, 2).unwrap().with_page_group(5),
        LayoutItem::new(2, 2, 2).unwrap().with_page_group(5),
    ];
    let small_opts = LayoutOptions {
        page: PageConstraint::fixed_size(Extent::new(4, 4).unwrap()),
        spacing: Spacing::ZERO,
        rotation: RotationPolicy::Disallowed,
        max_pages: None,
        ..Default::default()
    };
    let err = pack(&geom_impossible, &small_opts).unwrap_err();
    assert!(
        matches!(err, LayoutError::GroupTooLarge { group: 5, .. }),
        "must report GroupTooLarge instead of PageLimitExceeded(0), got {err:?}"
    );
}

#[test]
fn single_group_insane_and_full_page_grouped_linear() {
    // Single group + ungrouped items should run Insane optimization cleanly and monotonically.
    let mut mixed = vec![
        LayoutItem::new(0, 40, 20).unwrap().with_page_group(1),
        LayoutItem::new(1, 20, 40).unwrap().with_page_group(1),
        LayoutItem::new(2, 30, 30).unwrap().with_page_group(1),
    ];
    for id in 3..10u32 {
        mixed.push(LayoutItem::new(id, 18 + (id % 3) * 6, 16 + (id % 4) * 5).unwrap());
    }
    let base = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(128, 128).unwrap()),
        spacing: Spacing::ZERO,
        ..Default::default()
    };
    let thorough = pack(
        &mixed,
        &LayoutOptions {
            search: Search::Thorough,
            ..base
        },
    )
    .unwrap();
    let insane = pack(
        &mixed,
        &LayoutOptions {
            search: Search::Insane {
                iterations: 16,
                seed: 42,
            },
            ..base
        },
    )
    .unwrap();
    insane.validate_items(&mixed, &base).unwrap();
    assert!(insane.stats().page_area <= thorough.stats().page_area);

    // Many full-page grouped items must remain O(N), not O(N^2).
    let full_groups: Vec<LayoutItem> = (0..1000u32)
        .map(|i| LayoutItem::new(i, 64, 64).unwrap().with_page_group(i + 1))
        .collect();
    let opts = LayoutOptions {
        page: PageConstraint::fixed_size(Extent::new(64, 64).unwrap()),
        spacing: Spacing::ZERO,
        search: Search::Balanced,
        ..Default::default()
    };
    let plan = pack(&full_groups, &opts).unwrap();
    assert_eq!(plan.pages().len(), 1000);
}

#[test]
fn buddy_allocator_extreme_grow_rejects_atomically() {
    let mut alloc = DynamicAllocator::new(
        DynamicAllocatorKind::QuadtreeBuddy { min_tile: 1 },
        Extent::new(3, 3).unwrap(),
    )
    .unwrap();
    let kept = alloc.allocate(Extent::new(1, 1).unwrap(), false).unwrap();
    let err = alloc.grow(Extent::new(3, u32::MAX).unwrap()).unwrap_err();
    assert!(matches!(err, LayoutError::InvalidGrow { .. }));
    assert_eq!(alloc.size(), Extent::new(3, 3).unwrap());
    assert!(alloc.deallocate(kept.token));
}

#[test]
fn seeded_maxrects_preserves_obstacles_and_failed_inserts() {
    use tex_packer_layout::{MaxRectsFreeSpace, Orientation};
    let size = Extent::new(8, 6).unwrap();
    let fixed = [Rect::new(0, 0, 5, 6), Rect::new(5, 4, 3, 2)];
    let mut free = MaxRectsFreeSpace::new(size, &fixed).unwrap();
    let request = Extent::new(4, 3).unwrap();
    assert!(free.insert(request, false).is_none());
    assert_eq!(
        free.insert(request, true),
        Some((Rect::new(5, 0, 3, 4), Orientation::Rotated90Cw))
    );
    assert!(free.insert(Extent::new(1, 1).unwrap(), false).is_none());
    for invalid in [
        fixed[0],
        Rect::new(7, 0, 2, 1),
        Rect::new(u32::MAX, 0, 2, 1),
        Rect::new(5, 0, 0, 1),
    ] {
        assert!(MaxRectsFreeSpace::new(size, &[fixed[0], invalid]).is_none());
    }
    let middle = Rect::new(2, 2, 4, 2);
    let mut free = MaxRectsFreeSpace::new(size, &[middle]).unwrap();
    let mut occupied = vec![middle];
    while let Some((rect, _)) = free.insert(Extent::new(1, 1).unwrap(), false) {
        assert!(Rect::from_extent(0, 0, size).contains(&rect));
        assert!(occupied.iter().all(|r| !r.intersects(&rect)));
        occupied.push(rect);
    }
    assert_eq!(occupied.len(), 41);
}

#[test]
fn borrowed_scoring_is_deterministic_for_multipage_objectives() {
    let items: Vec<_> = (0..19)
        .map(|i| LayoutItem::new(i, 4 + i % 7, 6 + i % 5).unwrap())
        .collect();
    #[cfg(feature = "parallel")]
    let pools = [1, 4].map(|n| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .build()
            .unwrap()
    });
    for objective in [
        Objective::MinimizePages,
        Objective::MinimizeArea,
        Objective::MinimizeGpuBytes { bytes_per_pixel: 8 },
    ] {
        let mut previous = None;
        for search in [
            Search::Fast,
            Search::Balanced,
            Search::Thorough,
            Search::Insane {
                iterations: 35,
                seed: 33,
            },
        ] {
            let opts = LayoutOptions {
                page: PageConstraint::fit_within(Extent::new(20, 20).unwrap()),
                objective,
                search,
                spacing: Spacing::ZERO,
                ..Default::default()
            };
            let run = || pack(&items, &opts).unwrap();
            #[cfg(feature = "parallel")]
            let (a, b) = (pools[0].install(run), pools[1].install(run));
            #[cfg(not(feature = "parallel"))]
            let (a, b) = (run(), run());
            assert_eq!(a, b);
            let count = a.pages().len() as u128;
            assert!(count > 1);
            let area = a.pages().iter().map(|p| p.size.area()).sum::<u128>();
            let score = if objective == Objective::MinimizePages {
                (count, area)
            } else {
                (area, count)
            };
            assert!(previous.is_none_or(|old| score <= old));
            previous = Some(score);
        }
    }
}
