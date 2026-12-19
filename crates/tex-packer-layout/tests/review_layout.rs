use tex_packer_layout::*;

#[test]
fn enabling_rotation_should_not_discard_a_known_fit() {
    let items = [
        LayoutItem::new(1, 3, 4).unwrap(),
        LayoutItem::new(2, 2, 2).unwrap(),
    ];
    let mut bad = Vec::new();
    for search in [
        Search::Fast,
        Search::Balanced,
        Search::Thorough,
        Search::Insane {
            iterations: 24,
            seed: 42,
        },
    ] {
        let mut opts = LayoutOptions {
            page: PageConstraint::fixed_size(Extent::new(5, 4).unwrap()),
            rotation: RotationPolicy::Disallowed,
            spacing: Spacing::ZERO,
            max_pages: Some(1),
            search,
            ..Default::default()
        };
        assert_eq!(pack(&items, &opts).unwrap().pages().len(), 1);
        opts.rotation = RotationPolicy::Allowed;
        let result = pack(&items, &opts);
        opts.max_pages = None;
        let pages = pack(&items, &opts).unwrap().pages().len();
        println!(
            "{search:?} cap=1: {:?}, uncapped pages={pages}",
            result.as_ref().map(|p| p.pages().len())
        );
        if result.is_err() || pages != 1 {
            bad.push(search);
        }
    }
    assert!(bad.is_empty(), "lost valid placements: {bad:?}");
}

#[test]
fn forked_allocators_must_reject_each_others_new_allocations() {
    let size = Extent::new(8, 8).unwrap();
    let mut failures = vec![];
    for kind in [
        DynamicAllocatorKind::BucketedShelf,
        DynamicAllocatorKind::SplitTreeGuillotine,
        DynamicAllocatorKind::QuadtreeBuddy { min_tile: 1 },
    ] {
        let mut a = DynamicAllocator::new(kind, size).unwrap();
        let mut b = a.clone();
        let x = a.allocate(size, false).unwrap();
        let y = b.allocate(size, false).unwrap();
        if b.deallocate(x.token) {
            let z = b.allocate(size, false).unwrap();
            assert_eq!(z.rect, y.rect);
            failures.push(kind);
        }
    }
    assert!(
        failures.is_empty(),
        "foreign free returned true, enabling reuse of a live rect: {failures:?}"
    );
}

#[test]
fn allocator_ids_do_not_alias_after_65536_instances() {
    let s = Extent::new(1, 1).unwrap();
    let mut a = BucketedShelfAllocator::new(s);
    let x = a.allocate(s, false).unwrap();
    for i in 1..=65536 {
        let mut b = BucketedShelfAllocator::new(s);
        let y = b.allocate(s, false).unwrap();
        assert!(
            !b.deallocate(x.token),
            "foreign token accepted after {i} constructors, identical={}",
            x.token == y.token
        );
    }
}

#[test]
fn finite_domain_two_item_pair_oracle_has_zero_missed_fits() {
    for search in [Search::Fast, Search::Balanced, Search::Thorough] {
        for w in 1..=6u32 {
            for h in 1..=6u32 {
                let opts = LayoutOptions {
                    page: PageConstraint::fixed_size(Extent::new(w, h).unwrap()),
                    rotation: RotationPolicy::Allowed,
                    spacing: Spacing::ZERO,
                    max_pages: Some(1),
                    search,
                    ..Default::default()
                };
                for a in 1..=w {
                    for b in 1..=h {
                        for c in 1..=w {
                            for d in 1..=h {
                                let exact = [(a, b), (b, a)].iter().any(|&(x, y)| {
                                    [(c, d), (d, c)].iter().any(|&(z, t)| {
                                        x <= w
                                            && y <= h
                                            && z <= w
                                            && t <= h
                                            && (x + z <= w || y + t <= h)
                                    })
                                });
                                let items = [
                                    LayoutItem::new(1, a, b).unwrap(),
                                    LayoutItem::new(2, c, d).unwrap(),
                                ];
                                let packed = pack(&items, &opts).is_ok();
                                assert_eq!(
                                    packed, exact,
                                    "search={search:?} page={w}x{h} a={a}x{b} b={c}x{d}: packed={packed} exact={exact}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn failed_dynamic_allocations_do_not_corrupt_subsequent_tokens() {
    let page = Extent::new(8, 8).unwrap();
    let too_big = Extent::new(16, 16).unwrap();
    for kind in [
        DynamicAllocatorKind::BucketedShelf,
        DynamicAllocatorKind::SplitTreeGuillotine,
        DynamicAllocatorKind::QuadtreeBuddy { min_tile: 2 },
    ] {
        let mut alloc = DynamicAllocator::new(kind, page).unwrap();
        assert!(alloc.allocate(too_big, true).is_none());
        assert!(alloc.allocate(too_big, false).is_none());
        let first = alloc.allocate(Extent::new(4, 4).unwrap(), false).unwrap();
        assert!(alloc.deallocate(first.token));
        assert!(!alloc.deallocate(first.token));
    }
}
