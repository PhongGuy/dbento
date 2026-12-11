//! The value panel's pure rules: detection, the JSON check, caps, preparation and image decode.
use dbento_app::record::pretty_json;
use dbento_app::value_view::{
    Declared, IMAGE_LIMITS, ImageFormat, JsonCheck, PreviewError, PreviewLimits, ValueKind,
    ViewCap, check_json, decode_preview, detect, sniff_image,
};
use dbento_core::CellRef;

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
const JPEG_MAGIC: &[u8] = b"\xff\xd8\xff\xe0\0\x10JFIF";
const GIF_MAGIC: &[u8] = b"GIF89a\x01\0\x01\0";
const WEBP_MAGIC: &[u8] = b"RIFF\x24\0\0\0WEBPVP8 ";

fn pg(name: &str, oid: u32) -> Declared {
    Declared::new(name, Some(oid))
}
fn named(name: &str) -> Declared {
    Declared::new(name, None)
}
fn kind(cell: CellRef<'_>, declared: &Declared) -> ValueKind {
    detect(cell, declared).kind
}

#[test]
fn null_is_null() {
    assert_eq!(kind(CellRef::Null, &pg("jsonb", 3802)), ValueKind::Null);
}

#[test]
fn bytea_hex_text_decodes_to_bytes() {
    let d = detect(CellRef::Text("\\x00ff10"), &pg("bytea", 17));
    assert_eq!(d.kind, ValueKind::Binary);
    assert_eq!(d.bytes.as_deref(), Some(&[0u8, 0xff, 0x10][..]));
    let by_name = detect(CellRef::Text("\\x00ff10"), &named("bytea"));
    assert_eq!(by_name.kind, ValueKind::Binary);
}

#[test]
fn bytea_hex_text_holding_an_image_is_an_image() {
    let hex: String = PNG_MAGIC.iter().map(|b| format!("{b:02x}")).collect();
    let text = format!("\\x{hex}");
    assert_eq!(
        kind(CellRef::Text(&text), &pg("bytea", 17)),
        ValueKind::Image(ImageFormat::Png)
    );
}

#[test]
fn bytea_text_that_does_not_decode_stays_text() {
    let d = detect(CellRef::Text("\\x0g"), &pg("bytea", 17));
    assert_eq!(d.kind, ValueKind::Text);
    assert_eq!(d.bytes, None);
}

#[test]
fn declared_json_types_are_json_without_parsing() {
    assert_eq!(
        kind(CellRef::Text("not json"), &pg("json", 114)),
        ValueKind::Json
    );
    assert_eq!(
        kind(CellRef::Text("{}"), &pg("jsonb", 3802)),
        ValueKind::Json
    );
    assert_eq!(kind(CellRef::Text("{}"), &named("jsonb")), ValueKind::Json);
    assert_eq!(
        kind(CellRef::Text("[1]"), &named("JSON")),
        ValueKind::Json,
        "MySQL"
    );
    assert_eq!(
        kind(CellRef::Text("x"), &pg("public.json_like", 16_401)),
        ValueKind::Text,
        "an OID that is not json wins over the name"
    );
}

#[test]
fn text_is_sniffed_as_json_only_when_it_parses() {
    let text = named("TEXT");
    assert_eq!(kind(CellRef::Text("  {\"a\": 1}"), &text), ValueKind::Json);
    assert_eq!(kind(CellRef::Text("[1, 2]"), &named("")), ValueKind::Json);
    assert_eq!(kind(CellRef::Text("{not json}"), &text), ValueKind::Text);
    assert_eq!(kind(CellRef::Text("[1,"), &text), ValueKind::Text);
    assert_eq!(
        kind(CellRef::Text("42"), &text),
        ValueKind::Text,
        "a scalar is not sniffed"
    );
    assert_eq!(
        kind(CellRef::Text("hello"), &named("geometry")),
        ValueKind::Text
    );
}

#[test]
fn bytes_that_are_utf8_json_are_binary() {
    let d = detect(CellRef::Bytes(b"{\"a\":1}"), &named("BLOB"));
    assert_eq!(d.kind, ValueKind::Binary);
    assert_eq!(d.bytes.as_deref(), Some(&b"{\"a\":1}"[..]));
}

#[test]
fn each_image_magic_is_sniffed() {
    assert_eq!(sniff_image(PNG_MAGIC), Some(ImageFormat::Png));
    assert_eq!(sniff_image(JPEG_MAGIC), Some(ImageFormat::Jpeg));
    assert_eq!(sniff_image(GIF_MAGIC), Some(ImageFormat::Gif));
    assert_eq!(sniff_image(b"GIF87a\x01\0"), Some(ImageFormat::Gif));
    assert_eq!(sniff_image(WEBP_MAGIC), Some(ImageFormat::Webp));
    assert_eq!(sniff_image(b"RIFF\x24\0\0\0WAVEfmt "), None);
    assert_eq!(sniff_image(b"\x89PN"), None);
    assert_eq!(sniff_image(b""), None);
    assert_eq!(
        kind(CellRef::Bytes(GIF_MAGIC), &named("BLOB")),
        ValueKind::Image(ImageFormat::Gif)
    );
}

#[test]
fn deep_json_is_valid_but_too_deep_to_pretty_print() {
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    assert_eq!(check_json(&deep), JsonCheck::Valid);
    assert_eq!(pretty_json(&deep), None);
}

#[test]
fn an_invalid_document_names_its_position() {
    assert_eq!(
        check_json("{\n  \"a\": 1,\n}"),
        JsonCheck::Invalid {
            line: 3,
            column: 1,
            message: "key must be a string".into()
        }
    );
    assert_eq!(
        check_json("{} x"),
        JsonCheck::Invalid {
            line: 1,
            column: 4,
            message: "trailing characters".into()
        }
    );
}

#[test]
fn a_thirty_digit_number_is_kept() {
    let text = "[123456789012345678901234567890]";
    assert_eq!(check_json(text), JsonCheck::Valid);
    assert!(
        pretty_json(text)
            .unwrap()
            .contains("123456789012345678901234567890")
    );
}

#[test]
fn only_a_whole_view_counts_as_whole() {
    assert!(ViewCap::whole(10).is_whole());
    assert!(
        ViewCap {
            shown: 10,
            total: 10
        }
        .is_whole()
    );
    assert!(
        !ViewCap {
            shown: 4,
            total: 10
        }
        .is_whole()
    );
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba([10, 20, 30, 255]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut summed = kind.to_vec();
    summed.extend_from_slice(data);
    out.extend_from_slice(&crc32(&summed).to_be_bytes());
    out
}
/// A PNG whose header claims `w` by `h` RGBA pixels and which carries no pixel data.
fn png_claiming(w: u32, h: u32) -> Vec<u8> {
    let mut ihdr = w.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend(chunk(b"IHDR", &ihdr));
    out.extend(chunk(b"IDAT", &[]));
    out.extend(chunk(b"IEND", &[]));
    out
}

#[test]
fn a_png_decodes_to_bgra() {
    let p = decode_preview(&png(4, 3), ImageFormat::Png, IMAGE_LIMITS).unwrap();
    assert_eq!(
        (p.width, p.height, p.source_width, p.source_height),
        (4, 3, 4, 3)
    );
    assert_eq!(p.bgra.len(), 4 * 3 * 4);
    assert_eq!(&p.bgra[..4], &[30, 20, 10, 255]);
}

#[test]
fn a_header_claiming_ten_billion_pixels_is_refused_before_decoding() {
    let bomb = png_claiming(100_000, 100_000);
    assert_eq!(
        decode_preview(&bomb, ImageFormat::Png, IMAGE_LIMITS),
        Err(PreviewError::TooLarge {
            width: 100_000,
            height: 100_000
        })
    );
}

#[test]
fn the_pixel_and_encoded_caps_hold() {
    let small = png(4, 3);
    let few_pixels = PreviewLimits {
        max_pixels: 11,
        ..IMAGE_LIMITS
    };
    assert_eq!(
        decode_preview(&small, ImageFormat::Png, few_pixels),
        Err(PreviewError::TooLarge {
            width: 4,
            height: 3
        })
    );
    let few_bytes = PreviewLimits {
        max_encoded: 10,
        ..IMAGE_LIMITS
    };
    assert_eq!(
        decode_preview(&small, ImageFormat::Png, few_bytes),
        Err(PreviewError::EncodedTooLarge(small.len()))
    );
}

#[test]
fn a_truncated_png_is_a_decode_error() {
    let whole = png(4, 3);
    let cut = &whole[..whole.len() / 2];
    assert!(matches!(
        decode_preview(cut, ImageFormat::Png, IMAGE_LIMITS),
        Err(PreviewError::Decode(_))
    ));
}

#[test]
fn a_three_frame_gif_previews_its_first_frame() {
    let frame =
        |rgba: [u8; 4]| image::Frame::new(image::RgbaImage::from_pixel(2, 2, image::Rgba(rgba)));
    let mut gif = Vec::new();
    {
        let mut enc = image::codecs::gif::GifEncoder::new(&mut gif);
        enc.encode_frames(vec![
            frame([255, 0, 0, 255]),
            frame([0, 0, 255, 255]),
            frame([0, 0, 255, 255]),
        ])
        .unwrap();
    }
    let p = decode_preview(&gif, ImageFormat::Gif, IMAGE_LIMITS).unwrap();
    assert_eq!((p.width, p.height), (2, 2));
    // BGRA: red is the third byte; quantisation may move it slightly.
    assert!(p.bgra[2] > 200 && p.bgra[0] < 50, "{:?}", &p.bgra[..4]);
}

#[test]
fn a_wide_image_is_downscaled_to_the_long_edge() {
    let limits = PreviewLimits {
        max_edge: 200,
        ..IMAGE_LIMITS
    };
    let p = decode_preview(&png(400, 100), ImageFormat::Png, limits).unwrap();
    assert_eq!(
        (p.width, p.height, p.source_width, p.source_height),
        (200, 50, 400, 100)
    );
    assert_eq!(p.bgra.len(), 200 * 50 * 4);
}

#[test]
fn preview_errors_read_as_sentences() {
    assert_eq!(
        PreviewError::TooLarge {
            width: 9000,
            height: 9000
        }
        .message(),
        "Image too large to preview: 9000 \u{d7} 9000"
    );
    assert_eq!(
        PreviewError::EncodedTooLarge(40 << 20).message(),
        "Image too large to preview: 40.0 MiB"
    );
    assert_eq!(
        PreviewError::Decode("bad".into()).message(),
        "Cannot decode the image: bad"
    );
    assert_eq!(PreviewError::Panicked.message(), "Cannot decode the image");
}
