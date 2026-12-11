//! The icon exports: which SVG each size uses, what is exported, and the staleness check.
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use xtask::icons::{
    Export, ICO_SIZES, PNG_SIZES, icon_dir, render_exports, run_in, source_for, stale,
    stale_message, write,
};

/// Rendering is slow in a debug build, so the tests share one set.
fn exports() -> &'static [Export] {
    static EXPORTS: OnceLock<Vec<Export>> = OnceLock::new();
    EXPORTS.get_or_init(|| render_exports(&icon_dir()).expect("icons render"))
}

fn export(path: &str) -> &'static Export {
    exports()
        .iter()
        .find(|e| e.path == Path::new(path))
        .expect(path)
}

#[test]
fn each_size_uses_the_svg_the_spec_assigns() {
    assert_eq!(source_for(16), "dbento-16.svg");
    for size in [24, 32, 48] {
        assert_eq!(source_for(size), "dbento-32.svg", "{size}");
    }
    for size in [64, 128, 256, 512, 1024] {
        assert_eq!(source_for(size), "dbento.svg", "{size}");
    }
}

#[test]
fn exports_are_the_png_set_ico_and_icns() {
    let mut want: Vec<PathBuf> = PNG_SIZES
        .iter()
        .map(|s| PathBuf::from(format!("png/{s}x{s}.png")))
        .collect();
    want.push("dbento.ico".into());
    want.push("dbento.icns".into());
    let got: Vec<PathBuf> = exports().iter().map(|e| e.path.clone()).collect();
    assert_eq!(got, want);
}

#[test]
fn pngs_have_their_size_and_visible_pixels() {
    for size in PNG_SIZES {
        let e = export(&format!("png/{size}x{size}.png"));
        let pixmap = resvg::tiny_skia::Pixmap::decode_png(&e.bytes).expect("valid png");
        assert_eq!((pixmap.width(), pixmap.height()), (size, size));
        assert!(
            pixmap.pixels().iter().any(|p| p.alpha() == 255),
            "{size} has no opaque pixel"
        );
    }
}

#[test]
fn ico_holds_every_ico_size() {
    let dir = ico::IconDir::read(std::io::Cursor::new(&export("dbento.ico").bytes)).unwrap();
    let widths: Vec<u32> = dir.entries().iter().map(|e| e.width()).collect();
    assert_eq!(widths, ICO_SIZES);
    for entry in dir.entries() {
        entry.decode().expect("entry decodes");
    }
}

#[test]
fn icns_holds_ten_slots_up_to_1024() {
    let family =
        icns::IconFamily::read(std::io::Cursor::new(&export("dbento.icns").bytes)).unwrap();
    assert_eq!(family.available_icons().len(), 10);
    let big = family
        .get_icon_with_type(icns::IconType::RGBA32_512x512_2x)
        .unwrap();
    assert_eq!((big.width(), big.height()), (1024, 1024));
    let small = family
        .get_icon_with_type(icns::IconType::RGBA32_16x16)
        .unwrap();
    assert_eq!((small.width(), small.height()), (16, 16));
}

#[test]
fn rendering_is_deterministic() {
    assert_eq!(render_exports(&icon_dir()).unwrap(), exports());
}

#[test]
fn stale_reports_changed_missing_and_extra_files() {
    let dir = tempfile::tempdir().unwrap();
    let generated = dir.path().join("generated");
    write(&generated, exports()).unwrap();
    assert!(stale(&generated, exports()).unwrap().is_empty());

    std::fs::write(generated.join("dbento.ico"), b"hand edit").unwrap();
    std::fs::remove_file(generated.join("png/16x16.png")).unwrap();
    std::fs::write(generated.join("png/stray.png"), b"x").unwrap();
    assert_eq!(
        stale(&generated, exports()).unwrap(),
        [
            PathBuf::from("dbento.ico"),
            "png/16x16.png".into(),
            "png/stray.png".into()
        ]
    );

    write(&generated, exports()).unwrap();
    assert!(
        stale(&generated, exports()).unwrap().is_empty(),
        "write removes strays"
    );
}

#[test]
fn the_check_message_names_each_file_and_the_fix() {
    let msg = stale_message(&[
        PathBuf::from("dbento.ico"),
        PathBuf::from("png").join("16x16.png"),
    ]);
    assert_eq!(
        msg,
        "stale: assets/icon/generated/dbento.ico\n\
         stale: assets/icon/generated/png/16x16.png\n\
         run `cargo xtask icons` and commit the result"
    );
}

#[test]
fn run_in_writes_then_check_passes_until_a_hand_edit() {
    let dir = tempfile::tempdir().unwrap();
    for svg in [
        "dbento.svg",
        "dbento-16.svg",
        "dbento-32.svg",
        "dbento-macos.svg",
    ] {
        std::fs::copy(icon_dir().join(svg), dir.path().join(svg)).unwrap();
    }
    assert_eq!(
        run_in(dir.path(), true).unwrap(),
        1,
        "nothing generated yet"
    );
    assert_eq!(run_in(dir.path(), false).unwrap(), 0);
    assert_eq!(run_in(dir.path(), true).unwrap(), 0);
    std::fs::write(dir.path().join("generated/dbento.ico"), b"hand edit").unwrap();
    assert_eq!(run_in(dir.path(), true).unwrap(), 1);
}

#[test]
fn a_missing_svg_is_an_error_naming_it() {
    let dir = tempfile::tempdir().unwrap();
    let err = run_in(dir.path(), true).unwrap_err();
    assert!(format!("{err:#}").contains("dbento-16.svg"), "{err:#}");
}

// Raster output is pinned for the platform CI checks on; other targets may round differently.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn committed_exports_are_current() {
    let stale = stale(&icon_dir().join("generated"), exports()).unwrap();
    assert!(
        stale.is_empty(),
        "run `cargo xtask icons` and commit: {stale:?}"
    );
}

/// Writes the exports to a fresh `generated` folder, then replaces `path` there with `bytes`.
fn generated_with(path: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let generated = dir.path().join("generated");
    write(&generated, exports()).unwrap();
    std::fs::write(generated.join(path), bytes).unwrap();
    (dir, generated)
}

/// Encodes 8-bit pixels as an uncompressed PNG, so its bytes differ from any deflate backend.
fn png_uncompressed(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::NoCompression);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(data).unwrap();
    writer.finish().unwrap();
    out
}

fn rgba_of(png_bytes: &[u8]) -> ico::IconImage {
    ico::IconImage::read_png(std::io::Cursor::new(png_bytes)).unwrap()
}

fn icns_family() -> icns::IconFamily {
    icns::IconFamily::read(std::io::Cursor::new(&export("dbento.icns").bytes)).unwrap()
}

fn icns_bytes(family: &icns::IconFamily) -> Vec<u8> {
    let mut out = Vec::new();
    family.write(&mut out).unwrap();
    out
}

#[test]
fn a_png_with_other_compression_but_the_same_pixels_is_current() {
    let image = rgba_of(&export("png/32x32.png").bytes);
    let recoded = png_uncompressed(32, 32, png::ColorType::Rgba, image.rgba_data());
    assert_ne!(
        recoded,
        export("png/32x32.png").bytes,
        "the bytes must differ"
    );
    let (_dir, generated) = generated_with("png/32x32.png", &recoded);
    assert!(
        stale(&generated, exports()).unwrap().is_empty(),
        "only the compression changed"
    );
}

#[test]
fn a_png_with_one_changed_pixel_is_stale() {
    let mut data = rgba_of(&export("png/32x32.png").bytes).rgba_data().to_vec();
    data[0] ^= 1;
    let recoded = png_uncompressed(32, 32, png::ColorType::Rgba, &data);
    let (_dir, generated) = generated_with("png/32x32.png", &recoded);
    assert_eq!(
        stale(&generated, exports()).unwrap(),
        [PathBuf::from("png/32x32.png")],
        "a pixel changed"
    );
}

#[test]
fn a_png_with_another_header_is_stale_even_when_it_decodes_alike() {
    // An opaque image saved as RGB decodes to the same RGBA, but its header differs.
    let opaque: Vec<u8> = [10u8, 20, 30].repeat(16 * 16);
    let rgba: Vec<u8> = [10u8, 20, 30, 255].repeat(16 * 16);
    let as_rgba = png_uncompressed(16, 16, png::ColorType::Rgba, &rgba);
    let as_rgb = png_uncompressed(16, 16, png::ColorType::Rgb, &opaque);
    assert_eq!(
        rgba_of(&as_rgba).rgba_data(),
        rgba_of(&as_rgb).rgba_data(),
        "same pixels"
    );
    let fresh = [Export {
        path: "png/16x16.png".into(),
        bytes: as_rgba,
    }];
    let dir = tempfile::tempdir().unwrap();
    let generated = dir.path().join("generated");
    write(&generated, &fresh).unwrap();
    std::fs::write(generated.join("png/16x16.png"), as_rgb).unwrap();
    assert_eq!(
        stale(&generated, &fresh).unwrap(),
        [PathBuf::from("png/16x16.png")],
        "RGB is not RGBA"
    );
}

#[test]
fn an_ico_missing_an_entry_or_with_a_changed_pixel_is_stale() {
    let dir = ico::IconDir::read(std::io::Cursor::new(&export("dbento.ico").bytes)).unwrap();

    let mut dropped = ico::IconDir::new(ico::ResourceType::Icon);
    for entry in &dir.entries()[1..] {
        dropped.add_entry(entry.clone());
    }
    let mut bytes = Vec::new();
    dropped.write(&mut bytes).unwrap();
    let (_a, generated) = generated_with("dbento.ico", &bytes);
    assert_eq!(
        stale(&generated, exports()).unwrap(),
        [PathBuf::from("dbento.ico")],
        "an entry is missing"
    );

    let mut changed = ico::IconDir::new(ico::ResourceType::Icon);
    for (i, entry) in dir.entries().iter().enumerate() {
        if i == 2 {
            let mut image = entry.decode().unwrap();
            image.rgba_data_mut()[3] ^= 1;
            changed.add_entry(ico::IconDirEntry::encode(&image).unwrap());
        } else {
            changed.add_entry(entry.clone());
        }
    }
    let mut bytes = Vec::new();
    changed.write(&mut bytes).unwrap();
    let (_b, generated) = generated_with("dbento.ico", &bytes);
    assert_eq!(
        stale(&generated, exports()).unwrap(),
        [PathBuf::from("dbento.ico")],
        "a pixel changed"
    );
}

#[test]
fn an_icns_is_current_after_recompression_and_stale_after_a_change() {
    // Every slot holds a PNG, so recompressing each one keeps the pixels.
    let mut recoded = icns::IconFamily::new();
    for element in &icns_family().elements {
        assert!(element.data.starts_with(b"\x89PNG"), "{}", element.ostype);
        let image = rgba_of(&element.data);
        let png = png_uncompressed(
            image.width(),
            image.height(),
            png::ColorType::Rgba,
            image.rgba_data(),
        );
        recoded
            .elements
            .push(icns::IconElement::new(element.ostype, png));
    }
    let bytes = icns_bytes(&recoded);
    assert_ne!(bytes, export("dbento.icns").bytes, "the bytes must differ");
    let (_a, generated) = generated_with("dbento.icns", &bytes);
    assert!(
        stale(&generated, exports()).unwrap().is_empty(),
        "only the compression changed"
    );

    let mut dropped = icns_family();
    dropped.elements.remove(3);
    let (_b, generated) = generated_with("dbento.icns", &icns_bytes(&dropped));
    assert_eq!(
        stale(&generated, exports()).unwrap(),
        [PathBuf::from("dbento.icns")],
        "a slot is missing"
    );

    let mut changed = icns_family();
    let element = &mut changed.elements[0];
    let image = rgba_of(&element.data);
    let mut data = image.rgba_data().to_vec();
    data[7] ^= 1;
    element.data = png_uncompressed(image.width(), image.height(), png::ColorType::Rgba, &data);
    let (_c, generated) = generated_with("dbento.icns", &icns_bytes(&changed));
    assert_eq!(
        stale(&generated, exports()).unwrap(),
        [PathBuf::from("dbento.icns")],
        "a pixel changed"
    );
}

#[test]
fn an_export_that_does_not_decode_is_stale() {
    for path in ["png/64x64.png", "dbento.ico", "dbento.icns"] {
        let (_dir, generated) = generated_with(path, b"\x89PNG not really");
        assert_eq!(
            stale(&generated, exports()).unwrap(),
            [PathBuf::from(path)],
            "{path}"
        );
    }
}
