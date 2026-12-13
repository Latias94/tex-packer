use criterion::{Criterion, criterion_group, criterion_main};
use tex_packer_layout::{
    Extent, LayoutItem, LayoutOptions, PageConstraint, Search,
    dynamic::{DynamicAllocator, DynamicAllocatorKind},
    pack,
};

fn synthetic_items(count: usize) -> Vec<LayoutItem> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next_u32 = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 32) as u32
    };
    (0..count)
        .map(|i| {
            let w = 12 + (next_u32() % 116);
            let h = 12 + (next_u32() % 116);
            LayoutItem::from_extent(i as u32, Extent::new(w, h).unwrap())
        })
        .collect()
}

fn bench_offline_tiers(c: &mut Criterion) {
    let items_200 = synthetic_items(200);
    let base = LayoutOptions {
        page: PageConstraint::fit_within(Extent::new(2048, 2048).unwrap()).power_of_two(),
        ..Default::default()
    };

    let mut group = c.benchmark_group("offline_200");
    for (name, search) in [
        ("fast", Search::Fast),
        ("balanced", Search::Balanced),
        ("thorough", Search::Thorough),
    ] {
        let opts = LayoutOptions { search, ..base };
        group.bench_function(name, |b| b.iter(|| pack(&items_200, &opts).unwrap()));
    }
    group.finish();
}

fn bench_dynamic_allocators(c: &mut Criterion) {
    let page = Extent::new(2048, 2048).unwrap();
    let req = Extent::new(32, 32).unwrap();

    let mut group = c.benchmark_group("dynamic_alloc_dealloc_512");
    for (name, kind) in [
        ("bucketed_shelf", DynamicAllocatorKind::BucketedShelf),
        (
            "split_tree_guillotine",
            DynamicAllocatorKind::SplitTreeGuillotine,
        ),
        (
            "quadtree_buddy",
            DynamicAllocatorKind::QuadtreeBuddy { min_tile: 16 },
        ),
    ] {
        group.bench_function(name, |b| {
            b.iter(|| {
                let mut alloc = DynamicAllocator::new(kind, page).unwrap();
                let mut toks = Vec::with_capacity(512);
                for _ in 0..512 {
                    if let Some(a) = alloc.allocate(req, false) {
                        toks.push(a.token);
                    }
                }
                for t in toks {
                    assert!(alloc.deallocate(t));
                }
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_offline_tiers, bench_dynamic_allocators);
criterion_main!(benches);
