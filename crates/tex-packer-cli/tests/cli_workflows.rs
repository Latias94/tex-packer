use std::path::Path;
use std::process::Command;

use image::{ImageBuffer, Rgba};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tex-packer"))
}

fn write_png(path: &Path, w: u32, h: u32, color: [u8; 4]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    ImageBuffer::from_pixel(w, h, Rgba(color))
        .save(path)
        .unwrap();
}

#[test]
fn pack_dry_run_and_check_perform_zero_disk_writes() {
    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");
    let out = dir.path().join("should_not_exist");
    write_png(&sprites.join("a.png"), 24, 12, [255, 0, 0, 255]);
    write_png(&sprites.join("b.png"), 12, 24, [0, 255, 0, 255]);

    // 1. `pack --dry-run --no-rotation --trim false`
    let status = bin()
        .args([
            "pack",
            sprites.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--dry-run",
            "--no-rotation",
            "--trim",
            "false",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(!out.exists(), "pack --dry-run must NOT create output dir");

    // 2. `init` + `check`
    let manifest = dir.path().join("atlas.toml");
    let init = bin()
        .args([
            "init",
            manifest.to_str().unwrap(),
            "--sprites",
            "sprites",
            "--output",
            "check_out",
        ])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "init stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let check = bin()
        .args([
            "check",
            manifest.to_str().unwrap(),
            "--allow-rotation",
            "false",
        ])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "check stderr: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(
        !dir.path().join("check_out").exists(),
        "check must NOT create output dir"
    );
    assert!(
        !dir.path().join(".tex-packer-cache").exists(),
        "check must NOT create cache dir"
    );
}

#[test]
fn build_inspect_diff_and_bench_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");
    write_png(&sprites.join("ui/btn.png"), 32, 16, [200, 50, 50, 255]);
    write_png(&sprites.join("hero.png"), 20, 40, [50, 200, 50, 255]);

    let out1 = dir.path().join("out1");
    let p1 = bin()
        .args([
            "pack",
            sprites.to_str().unwrap(),
            "-o",
            out1.to_str().unwrap(),
            "--allow-rotation",
            "false",
            "--metadata",
            "native,tp-hash",
        ])
        .output()
        .unwrap();
    assert!(
        p1.status.success(),
        "pack1 stderr: {}",
        String::from_utf8_lossy(&p1.stderr)
    );
    let json1 = out1.join("atlas.json");
    assert!(json1.exists());
    assert!(out1.join("atlas.tp-hash.json").exists());

    // Inspect verifies `--allow-rotation false` was respected.
    let inspect = bin()
        .args(["inspect", json1.to_str().unwrap(), "--sprites"])
        .output()
        .unwrap();
    assert!(inspect.status.success());
    let inspect_stdout = String::from_utf8_lossy(&inspect.stdout);
    assert!(inspect_stdout.contains("ui/btn"));
    assert!(!inspect_stdout.contains("Rotated90Cw"));

    // Add a sprite, pack to out2, and verify `diff --fail-on-change` returns exit code 2.
    write_png(&sprites.join("coin.png"), 16, 16, [255, 220, 0, 255]);
    let out2 = dir.path().join("out2");
    let p2 = bin()
        .args([
            "pack",
            sprites.to_str().unwrap(),
            "-o",
            out2.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(p2.status.success());

    let diff = bin()
        .args([
            "diff",
            json1.to_str().unwrap(),
            out2.join("atlas.json").to_str().unwrap(),
            "--fail-on-change",
        ])
        .output()
        .unwrap();
    assert_eq!(diff.status.code(), Some(2));
    let diff_stdout = String::from_utf8_lossy(&diff.stdout);
    assert!(diff_stdout.contains("+ coin"));

    // Bench isolates decode vs layout across Fast/Balanced/Thorough.
    let bench = bin()
        .args(["bench", sprites.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        bench.status.success(),
        "bench stderr: {}",
        String::from_utf8_lossy(&bench.stderr)
    );
    let bench_stdout = String::from_utf8_lossy(&bench.stdout);
    assert!(bench_stdout.contains("\"fast\"") && bench_stdout.contains("\"thorough\""));
}

#[test]
fn cli_overrides_fix_partial_manifest_save_manifest_rebases_and_bench_handles_large_pages() {
    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");
    write_png(&sprites.join("hero.png"), 32, 32, [255, 80, 40, 255]);

    // 1. Incomplete manifest (`shape = "multiple-of"` without `multiple_of`) must succeed when CLI provides `--multiple-of 4`.
    let partial_toml = dir.path().join("partial.toml");
    std::fs::write(
        &partial_toml,
        r#"
version = 1
[atlas]
name = "partial"
shape = "multiple-of"
[[sources]]
root = "sprites"
[output]
dir = "out_partial"
"#,
    )
    .unwrap();
    let check_partial = bin()
        .args([
            "check",
            partial_toml.to_str().unwrap(),
            "--multiple-of",
            "4",
        ])
        .output()
        .unwrap();
    assert!(
        check_partial.status.success(),
        "partial manifest + CLI override should succeed, stderr: {}",
        String::from_utf8_lossy(&check_partial.stderr)
    );

    // 2. `--save-manifest nested/sub/atlas.toml` must rebase paths so `check` works from anywhere.
    let saved_manifest = dir.path().join("nested/sub/atlas.toml");
    let out_dir = dir.path().join("out_saved");
    let pack_save = bin()
        .args([
            "pack",
            sprites.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--save-manifest",
            saved_manifest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        pack_save.status.success(),
        "pack --save-manifest stderr: {}",
        String::from_utf8_lossy(&pack_save.stderr)
    );
    assert!(saved_manifest.exists());

    let check_saved = bin()
        .args(["check", saved_manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        check_saved.status.success(),
        "rebased saved manifest should pass `check`, stderr: {}",
        String::from_utf8_lossy(&check_saved.stderr)
    );

    // 3. Large fixed page (65536x65536) in `bench` must not overflow u64 GPU byte calculation.
    let bench_huge = bin()
        .args([
            "bench",
            sprites.to_str().unwrap(),
            "--max-width",
            "65536",
            "--max-height",
            "65536",
            "--fixed-size",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        bench_huge.status.success(),
        "bench large page stderr: {}",
        String::from_utf8_lossy(&bench_huge.stderr)
    );
    let json_val: serde_json::Value = serde_json::from_slice(&bench_huge.stdout).unwrap();
    let results = json_val["results"].as_array().expect("bench results array");
    assert_eq!(results.len(), 3);
    assert_eq!(
        results[0]["estimated_gpu_bytes"].as_u64(),
        Some(65536u64 * 65536u64 * 4)
    );
}

#[test]
fn advise_and_preset_workflows_generate_valid_manifests_and_zero_write_auto_pack() {
    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");
    write_png(&sprites.join("hero.png"), 64, 64, [220, 80, 50, 255]);
    write_png(&sprites.join("hero_n.png"), 64, 64, [128, 128, 255, 255]);

    // 1. `advise --write nested/atlas.toml --json` detects PBR channels and rebases paths cleanly.
    let advised_manifest = dir.path().join("nested/atlas.toml");
    let adv = bin()
        .args([
            "advise",
            sprites.to_str().unwrap(),
            "--write",
            advised_manifest.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        adv.status.success(),
        "advise stderr: {}",
        String::from_utf8_lossy(&adv.stderr)
    );
    let adv_json: serde_json::Value = serde_json::from_slice(&adv.stdout).unwrap();
    assert_eq!(adv_json["recommended_preset"], "pbr-multi");
    assert!(advised_manifest.exists());

    // The generated manifest must immediately pass `tex-packer check`.
    let check_advised = bin()
        .args(["check", advised_manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        check_advised.status.success(),
        "check advised stderr: {}",
        String::from_utf8_lossy(&check_advised.stderr)
    );

    // 2. `init --preset quad-2d` writes a Bevy/Godot-safe upright untrimmed manifest.
    let quad_toml = dir.path().join("quad.toml");
    let init_quad = bin()
        .args([
            "init",
            quad_toml.to_str().unwrap(),
            "--sprites",
            "sprites",
            "--preset",
            "quad-2d",
        ])
        .output()
        .unwrap();
    assert!(
        init_quad.status.success(),
        "init --preset quad-2d stderr: {}",
        String::from_utf8_lossy(&init_quad.stderr)
    );
    let quad_txt = std::fs::read_to_string(&quad_toml).unwrap();
    assert!(quad_txt.contains("allow_rotation = false"));
    assert!(quad_txt.contains("trim = false"));

    // 3. `pack --auto --dry-run` validates without writing anything to disk.
    let auto_out = dir.path().join("auto_should_not_exist");
    let pack_auto = bin()
        .args([
            "pack",
            sprites.to_str().unwrap(),
            "-o",
            auto_out.to_str().unwrap(),
            "--auto",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        pack_auto.status.success(),
        "pack --auto --dry-run stderr: {}",
        String::from_utf8_lossy(&pack_auto.stderr)
    );
    assert!(!auto_out.exists());
}

#[test]
fn cli_binary_metadata_codegen_unpack_and_ktx2_array_bcn_workflow() {
    let dir = tempfile::tempdir().unwrap();
    let sprites = dir.path().join("sprites");
    write_png(&sprites.join("hero.png"), 32, 32, [220, 60, 40, 255]);
    write_png(&sprites.join("coin.png"), 32, 32, [240, 200, 40, 255]);

    // 1. Pack PNG with native + binary + rust bindings.
    let out_dir = dir.path().join("dist");
    let pack = bin()
        .args([
            "pack",
            sprites.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--metadata",
            "native,binary,rust",
            "--no-trim",
        ])
        .output()
        .unwrap();
    assert!(
        pack.status.success(),
        "pack stderr: {}",
        String::from_utf8_lossy(&pack.stderr)
    );
    let bin_path = out_dir.join("atlas.atlas.bin");
    assert!(bin_path.exists());
    assert!(out_dir.join("atlas.rs").exists());

    // 2. Inspect binary `.atlas.bin` directly via CLI.
    let inspect = bin()
        .args(["inspect", bin_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(inspect.status.success());
    let inspect_json: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(inspect_json["sprites"].as_u64(), Some(2));

    // 3. `codegen` subcommand emits valid Rust bindings from `.atlas.bin`.
    let gen_rs = dir.path().join("generated_ids.rs");
    let cg = bin()
        .args([
            "codegen",
            bin_path.to_str().unwrap(),
            "-o",
            gen_rs.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(cg.status.success());
    let rs_text = std::fs::read_to_string(&gen_rs).unwrap();
    assert!(
        rs_text.contains("pub enum SpriteId")
            && rs_text.contains("Hero")
            && rs_text.contains("Coin")
    );

    // 4. `unpack` subcommand extracts sprites cleanly from `.atlas.bin`.
    let unpacked = dir.path().join("extracted");
    let up = bin()
        .args([
            "unpack",
            bin_path.to_str().unwrap(),
            "-o",
            unpacked.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "unpack stderr: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    assert!(unpacked.join("hero.png").exists());
    assert!(unpacked.join("coin.png").exists());

    // 5. `pack --texture ktx2 --texture-array --fixed-size --compression auto` succeeds!
    let ktx_out = dir.path().join("ktx_dist");
    let ktx = bin()
        .args([
            "pack",
            sprites.to_str().unwrap(),
            "-o",
            ktx_out.to_str().unwrap(),
            "--max-width",
            "64",
            "--max-height",
            "64",
            "--fixed-size",
            "--texture",
            "ktx2",
            "--texture-array",
            "--compression",
            "auto",
            "--compression-effort",
            "fast",
        ])
        .output()
        .unwrap();
    assert!(
        ktx.status.success(),
        "ktx2 array pack stderr: {}",
        String::from_utf8_lossy(&ktx.stderr)
    );
    assert!(ktx_out.join("atlas.ktx2").exists());
}
