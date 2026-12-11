use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_pngquant"))
}

fn write_tga(path: &std::path::Path, width: u16, height: u16) {
    let mut body = Vec::new();
    for y in 0..height {
        for x in 0..width {
            body.extend_from_slice(&[
                (x / 8) as u8,
                (y % 256) as u8,
                40,
            ]);
        }
    }
    let mut file = Vec::new();
    file.extend_from_slice(&[0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    file.extend_from_slice(&width.to_le_bytes());
    file.extend_from_slice(&height.to_le_bytes());
    file.extend_from_slice(&[24, 0x20]);
    file.extend_from_slice(&body);
    std::fs::write(path, file).unwrap();
}

#[test]
fn help_lists_multiformat_options() {
    let output = bin().arg("--help").output().unwrap();
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("usage:"));
    assert!(text.contains("--format"));
    assert!(text.contains("--lossless"));
    assert!(text.contains("--effort"));
    assert!(text.contains("--tiff-compression"));
}

#[test]
fn classic_png_still_quantizes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let input = root.join("test/img/test.png");
    let dir = std::env::temp_dir().join(format!("pngquant-classic-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("out.png");
    let status = bin()
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .arg("--force")
        .arg("--speed")
        .arg("4")
        .status()
        .unwrap();
    assert!(status.success(), "classic pngquant failed");
    let bytes = std::fs::read(&output).unwrap();
    assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    assert!(bytes.len() < std::fs::metadata(&input).unwrap().len() as usize);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tga_lossless_and_png_conversion() {
    let dir = std::env::temp_dir().join(format!("pngquant-tga-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("flat.tga");
    write_tga(&input, 32, 24);
    let tga_out = dir.join("flat-opt.tga");
    let png_out = dir.join("flat.png");
    let tga_status = bin()
        .arg("--lossless")
        .arg("--effort")
        .arg("2")
        .arg(&input)
        .arg("-o")
        .arg(&tga_out)
        .arg("--force")
        .status()
        .unwrap();
    assert!(tga_status.success());
    let compressed = std::fs::read(&tga_out).unwrap();
    assert!(compressed.len() < std::fs::metadata(&input).unwrap().len() as usize);

    let png_status = bin()
        .arg("--format")
        .arg("png")
        .arg("--lossless")
        .arg(&input)
        .arg("-o")
        .arg(&png_out)
        .arg("--force")
        .status()
        .unwrap();
    assert!(png_status.success());
    assert!(std::fs::read(&png_out).unwrap().starts_with(&[0x89, b'P', b'N', b'G']));
    let _ = std::fs::remove_dir_all(&dir);
}