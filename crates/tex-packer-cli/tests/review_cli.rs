use std::{fs, process::Command};

#[test]
fn save_manifest_should_protect_a_source_image() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("hero.png");
    image::RgbaImage::from_pixel(4, 4, image::Rgba([123u8, 45, 67, 255]))
        .save(&src)
        .unwrap();
    let before = fs::read(&src).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_tex-packer"))
        .current_dir(dir.path())
        .args(["pack", "hero.png", "--save-manifest", "hero.png"])
        .output()
        .unwrap();
    let after = fs::read(&src).unwrap();
    println!(
        "exit={:?}, original PNG preserved={}, current prefix={:?}",
        result.status.code(),
        before == after,
        &after[..after.len().min(12)]
    );
    assert!(after == before);
    assert!(!result.status.success());
    assert!(!dir.path().join("out/atlas.json").exists());
}
