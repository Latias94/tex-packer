//! Compiled RuntimeAtlas example (mirrors the root README snippet under CI clippy/test gates).

use tex_packer_core::runtime::{AtlasUpdate, RuntimeAtlas, RuntimeAtlasOptions};
use tex_packer_core::{DynamicAllocatorKind, Extent, PixelView};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut rt = RuntimeAtlas::new(RuntimeAtlasOptions {
        page_size: Extent::new(1024, 1024)?,
        allocator: DynamicAllocatorKind::BucketedShelf,
        ..Default::default()
    })?;

    let rgba = [255u8; 32 * 32 * 4];
    let handle = rt.insert_keyed("glyph_A", PixelView::from_rgba8(32, 32, &rgba)?)?;
    for cmd in rt.drain_updates() {
        match cmd {
            AtlasUpdate::CreatePage { page, size, .. } => println!("create {page:?} {size:?}"),
            AtlasUpdate::ResizePage {
                page,
                old_size,
                new_size,
                ..
            } => println!("resize {page:?} {old_size:?} -> {new_size:?}"),
            AtlasUpdate::Upload {
                page,
                channel_index,
                rect,
                pixels,
            } => {
                println!(
                    "upload {page:?} ch={channel_index} {rect:?} {:?}",
                    pixels.size()
                );
            }
            AtlasUpdate::Copy { .. }
            | AtlasUpdate::Clear { .. }
            | AtlasUpdate::DestroyPage { .. } => {
                // A GPU backend should apply these in order too.
            }
        }
    }

    // Simulate a GPU submission that reads this entry and completes at fence 7.
    assert!(rt.evict(handle, 7));
    assert!(rt.resolve(handle).is_none());
    assert_eq!(rt.advance_fence(6), 0);
    assert_eq!(rt.advance_fence(7), 1);
    Ok(())
}
