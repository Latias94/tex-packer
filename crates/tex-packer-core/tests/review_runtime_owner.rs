use tex_packer_core::{Extent, runtime::*};

#[test]
fn two_live_atlases_must_not_accept_each_others_handles() {
    let mut a = RuntimeAtlas::new(RuntimeAtlasOptions::default()).unwrap();
    let mut b = RuntimeAtlas::new(RuntimeAtlasOptions::default()).unwrap();
    let first = a.allocate(Extent::new(4, 4).unwrap()).unwrap();
    let second = b.allocate(Extent::new(7, 3).unwrap()).unwrap();
    let lookup = b.resolve(first);
    let evicted = b.evict_immediate(first);
    println!(
        "equal={} lookup={lookup:?} evicted={evicted} second_alive={}",
        first == second,
        b.resolve(second).is_some()
    );
    assert!(lookup.is_none());
    assert!(!evicted);
    assert!(!b.evict(first, 7));
    assert!(a.resolve(first).is_some());
    assert!(b.resolve(second).is_some());
    assert_ne!(first, second);
}
