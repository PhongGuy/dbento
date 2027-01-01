//! The value panel's pure rules: detection, the JSON check, caps, preparation and image decode.
#[cfg(unix)]
use crate::file_locks::{in_a_child_with_small_files, told};
use crate::support::png;
use dbento_app::object_view::{MAX_HEX_ROWS, hex_line};
use dbento_app::record::pretty_json;
use dbento_app::value_view::{
    BINARY_NOT_TEXT, CellCopy, Copied, Declared, DraftCheck, EDIT_TEXT_CAP, IMAGE_LIMITS,
    ImageFormat, JsonCheck, NULL_NOT_TEXT, Prepared, PreviewError, PreviewLimits, REPLACE_FILE_CAP,
    ReadCapped, TOO_DEEP_TO_FORMAT, TOO_LARGE_TO_EDIT, VIEW_INPUT_CAP, ValueKind, ValueTab,
    ViewCap, check_draft, check_json, copy_cell, count_label, decode_preview, default_tab, detect,
    edit_offer, file_bytes, format_draft, has_hidden, hex_row, hex_row_count, image_caption,
    prepare, read_bounded, read_capped, save_bytes, sniff_image, suggested_name, tabs_for,
    whole_copy,
};
use dbento_core::{CellRef, LandError};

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

fn prepared(cell: CellRef<'_>, declared: &Declared) -> Prepared {
    prepare(
        copy_cell(cell, declared, IMAGE_LIMITS.max_encoded),
        declared,
        IMAGE_LIMITS,
    )
}

#[test]
fn a_long_text_is_cut_on_a_char_boundary() {
    let s = format!("a{}", "\u{e9}".repeat(VIEW_INPUT_CAP / 2));
    let c = copy_cell(CellRef::Text(&s), &named("text"), IMAGE_LIMITS.max_encoded);
    assert_eq!(
        c.cap,
        ViewCap {
            shown: VIEW_INPUT_CAP - 1,
            total: VIEW_INPUT_CAP + 1
        }
    );
    assert!(matches!(&c.value, CellCopy::Text(t) if t.len() == VIEW_INPUT_CAP - 1));
}

#[test]
fn bytes_are_capped_unless_they_are_an_image() {
    let plain = vec![7u8; VIEW_INPUT_CAP + 5];
    let c = copy_cell(
        CellRef::Bytes(&plain),
        &named("BLOB"),
        IMAGE_LIMITS.max_encoded,
    );
    assert_eq!(
        c.cap,
        ViewCap {
            shown: VIEW_INPUT_CAP,
            total: VIEW_INPUT_CAP + 5
        }
    );
    let mut img = PNG_MAGIC.to_vec();
    img.resize(VIEW_INPUT_CAP + 5, 0);
    let c = copy_cell(
        CellRef::Bytes(&img),
        &named("BLOB"),
        IMAGE_LIMITS.max_encoded,
    );
    assert!(c.cap.is_whole(), "an image is copied up to the image cap");
    let c = copy_cell(CellRef::Bytes(&img[..40]), &named("BLOB"), 32);
    assert_eq!(
        c.cap,
        ViewCap {
            shown: 32,
            total: 40
        }
    );
}

#[test]
fn a_capped_bytea_text_decodes_its_prefix() {
    let text = format!("\\x{}", "00".repeat(VIEW_INPUT_CAP + 10));
    let p = prepared(CellRef::Text(&text), &pg("bytea", 17));
    assert_eq!(p.kind, ValueKind::Binary);
    assert_eq!(
        p.cap,
        ViewCap {
            shown: VIEW_INPUT_CAP,
            total: VIEW_INPUT_CAP + 10
        }
    );
    assert_eq!(p.bytes.as_ref().map(Vec::len), Some(VIEW_INPUT_CAP));
}

#[test]
fn a_capped_bytea_text_that_is_not_hex_stays_text() {
    // The first 34 chars decode, and the 2 + 2 * cap cut lands inside an `é`.
    let text = format!("\\x{}{}", "0".repeat(33), "\u{e9}".repeat(VIEW_INPUT_CAP));
    let p = prepared(CellRef::Text(&text), &pg("bytea", 17));
    assert_eq!(p.kind, ValueKind::Text);
    assert!(!p.cap.is_whole());
    let early = format!("\\x{}", "\u{e9}".repeat(VIEW_INPUT_CAP + 1));
    let p = prepared(CellRef::Text(&early), &pg("bytea", 17));
    assert_eq!(p.kind, ValueKind::Text);
    assert!(p.cap.shown <= VIEW_INPUT_CAP, "{:?}", p.cap);
}

#[test]
fn a_capped_declared_json_value_is_a_text_prefix() {
    let text = format!("[{}1]", "1,".repeat(VIEW_INPUT_CAP / 2));
    let p = prepared(CellRef::Text(&text), &pg("jsonb", 3802));
    assert_eq!(p.kind, ValueKind::Text);
    assert_eq!(p.pretty, None);
    assert_eq!(p.cap.shown, VIEW_INPUT_CAP);
}

#[test]
fn whole_json_is_pretty_and_counted() {
    let p = prepared(CellRef::Text("{\"a\":1}"), &pg("json", 114));
    assert_eq!(p.kind, ValueKind::Json);
    assert_eq!(p.pretty.as_deref(), Some("{\n  \"a\": 1\n}"));
    assert_eq!(p.text.as_deref(), Some("{\"a\":1}"));
    assert_eq!(p.chars, Some(7));
    assert_eq!(count_label(&p).as_deref(), Some("7 chars \u{b7} 7 bytes"));
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let p = prepared(CellRef::Text(&deep), &named("TEXT"));
    assert_eq!((p.kind, p.pretty), (ValueKind::Json, None));
}

#[test]
fn shown_text_is_made_safe_but_hex_shows_the_raw_bytes() {
    let p = prepared(CellRef::Text("a\u{202e}b"), &named("TEXT"));
    assert_eq!(p.text.as_deref(), Some("a\\u{202e}b"));
    assert_eq!(p.bytes.as_deref(), Some("a\u{202e}b".as_bytes()));
    assert_eq!(p.chars, Some(3));
}

#[test]
fn bytes_show_as_lossy_text_and_hex() {
    let p = prepared(CellRef::Bytes(&[0x68, 0x69, 0xff]), &named("BLOB"));
    assert_eq!(p.kind, ValueKind::Binary);
    assert_eq!(p.text.as_deref(), Some("hi\u{fffd}"));
    assert_eq!(p.chars, None);
    assert_eq!(count_label(&p).as_deref(), Some("3 bytes"));
}

#[test]
fn an_image_is_previewed_and_a_capped_one_is_refused() {
    let img = png(4, 3);
    let p = prepared(CellRef::Bytes(&img), &named("BLOB"));
    assert_eq!(p.kind, ValueKind::Image(ImageFormat::Png));
    assert!(matches!(&p.preview, Some(Ok(r)) if (r.width, r.height) == (4, 3)));
    let copy = copy_cell(CellRef::Bytes(&img), &named("BLOB"), 16);
    let p = prepare(copy, &named("BLOB"), IMAGE_LIMITS);
    assert_eq!(
        p.preview,
        Some(Err(PreviewError::EncodedTooLarge(img.len())))
    );
}

#[test]
fn null_and_capped_values_label_as_the_spec_says() {
    let p = prepared(CellRef::Null, &named("TEXT"));
    assert_eq!((p.kind.clone(), count_label(&p)), (ValueKind::Null, None));
    assert_eq!(tabs_for(&p.kind), Vec::<ValueTab>::new());
    let big = "x".repeat(VIEW_INPUT_CAP + (1 << 20));
    let p = prepared(CellRef::Text(&big), &named("TEXT"));
    assert_eq!(count_label(&p).as_deref(), Some("First 4.0 MiB of 5.0 MiB"));
    let one = prepared(CellRef::Text("x"), &named("TEXT"));
    assert_eq!(count_label(&one).as_deref(), Some("1 char \u{b7} 1 byte"));
}

#[test]
fn each_kind_offers_its_tabs_and_opens_on_one() {
    use ValueTab::{Hex, Image, Json, Text};
    let png_kind = ValueKind::Image(ImageFormat::Png);
    assert_eq!(tabs_for(&ValueKind::Json), vec![Text, Json, Hex]);
    assert_eq!(tabs_for(&png_kind), vec![Text, Hex, Image]);
    assert_eq!(tabs_for(&ValueKind::Binary), vec![Text, Hex]);
    assert_eq!(default_tab(&ValueKind::Json), Some(Json));
    assert_eq!(default_tab(&png_kind), Some(Image));
    assert_eq!(default_tab(&ValueKind::Binary), Some(Hex));
    assert_eq!(default_tab(&ValueKind::Text), Some(Text));
    assert_eq!(default_tab(&ValueKind::Null), None);
    assert_eq!((Hex.id(), Hex.label()), ("value-panel-tab-hex", "Hex"));
    assert_eq!(
        image_caption(ImageFormat::Webp, 4, 3),
        "WebP \u{b7} 4 \u{d7} 3"
    );
}

#[test]
fn hex_rows_are_counted_and_capped() {
    assert_eq!(
        (hex_row_count(0), hex_row_count(16), hex_row_count(17)),
        (0, 1, 2)
    );
    assert_eq!(hex_row_count(usize::MAX / 2), MAX_HEX_ROWS);
    let bytes = [0u8, 0xff, 0x10];
    assert_eq!(hex_row(&bytes, 0), Some(hex_line(&bytes, 0)));
    assert_eq!(hex_row(&bytes, 1), None);
    let long = [1u8; 20];
    assert_eq!(hex_row(&long, 1), Some(hex_line(&long[16..], 16)));
}

#[test]
fn copying_never_changes_what_was_copied() {
    let c = copy_cell(CellRef::Text("{\"a\": 1}"), &named("TEXT"), 64);
    assert_eq!(
        c,
        Copied {
            value: CellCopy::Text("{\"a\": 1}".into()),
            cap: ViewCap::whole(8)
        }
    );
}

// Decodes `encoded` once and prints the process's peak RSS before and after, for the caps note.
fn print_peak_rss(label: &str, encoded: &[u8], format: ImageFormat) {
    let hwm = || {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find(|l| l.starts_with("VmHWM:"))
            .map(str::to_owned)
            .unwrap()
    };
    // Writing 5 resets the peak, so building the input does not count.
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = hwm();
    let started = std::time::Instant::now();
    let p = decode_preview(encoded, format, IMAGE_LIMITS).unwrap();
    eprintln!(
        "{label} ({} bytes) to {}x{} in {:?}; {before} then {}",
        encoded.len(),
        p.width,
        p.height,
        started.elapsed(),
        hwm()
    );
}

// Prints the peak RSS of one 40 MP decode for the caps note; run by hand on a release build.
#[test]
#[ignore = "measurement for the value panel caps note"]
fn peak_rss_decoding_a_40_mp_png() {
    let big = image::RgbImage::from_fn(8000, 5000, |x, y| image::Rgb([x as u8, y as u8, 128]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(big)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    print_peak_rss("40 MP PNG", &out.into_inner(), ImageFormat::Png);
}

// The same for an image file named by DBENTO_RSS_FIXTURE, such as an animated WebP or a
// progressive JPEG that no crate here can encode; run by hand on a release build.
#[test]
#[ignore = "measurement for the value panel caps note"]
fn peak_rss_decoding_a_fixture() {
    let path = std::env::var("DBENTO_RSS_FIXTURE").unwrap();
    let encoded = std::fs::read(&path).unwrap();
    let format = sniff_image(&encoded).unwrap();
    print_peak_rss(&format!("{path} as {}", format.name()), &encoded, format);
}

#[test]
fn text_and_json_edit_only_when_whole_and_small() {
    let text = named("text");
    assert_eq!(
        edit_offer(&ValueKind::Text, ViewCap::whole(10), &text).text,
        Ok(())
    );
    assert_eq!(
        edit_offer(&ValueKind::Json, ViewCap::whole(EDIT_TEXT_CAP), &text).text,
        Ok(())
    );
    assert_eq!(
        edit_offer(&ValueKind::Text, ViewCap::whole(EDIT_TEXT_CAP + 1), &text).text,
        Err(TOO_LARGE_TO_EDIT)
    );
    assert_eq!(
        edit_offer(
            &ValueKind::Json,
            ViewCap {
                shown: 4,
                total: 10
            },
            &text
        )
        .text,
        Err(TOO_LARGE_TO_EDIT)
    );
}

#[test]
fn a_bytea_that_failed_to_decode_is_not_edited_as_text() {
    let o = edit_offer(&ValueKind::Text, ViewCap::whole(4), &pg("bytea", 17));
    assert_eq!(o.text, Err(BINARY_NOT_TEXT));
    assert!(o.replace && o.set_null);
}

#[test]
fn replace_and_set_null_never_need_the_whole_value() {
    let capped = ViewCap {
        shown: 4,
        total: 1 << 30,
    };
    let o = edit_offer(&ValueKind::Binary, capped, &named("BLOB"));
    assert!(o.replace && o.set_null);
    assert_eq!(o.text, Err(BINARY_NOT_TEXT));
    let o = edit_offer(&ValueKind::Text, capped, &named("text"));
    assert!(o.set_null && !o.replace);
}

#[test]
fn a_null_offers_replace_only_on_a_binary_column() {
    assert!(edit_offer(&ValueKind::Null, ViewCap::whole(0), &pg("bytea", 17)).replace);
    assert!(edit_offer(&ValueKind::Null, ViewCap::whole(0), &named("blob")).replace);
    let o = edit_offer(&ValueKind::Null, ViewCap::whole(0), &named("text"));
    assert!(!o.replace && !o.set_null);
    assert_eq!(o.text, Err(NULL_NOT_TEXT));
    assert!(
        edit_offer(
            &ValueKind::Image(ImageFormat::Png),
            ViewCap::whole(9),
            &named("")
        )
        .replace
    );
}

#[test]
fn a_null_offers_replace_on_every_binary_string_type() {
    let null = |name: &str| edit_offer(&ValueKind::Null, ViewCap::whole(0), &named(name)).replace;
    // MySQL and MariaDB name these on the wire; SQL Server adds a length.
    for name in [
        "BINARY",
        "VARBINARY",
        "TINYBLOB",
        "MEDIUMBLOB",
        "LONGBLOB",
        "VARBINARY(MAX)",
        "BINARY(16)",
    ] {
        assert!(null(name), "{name}");
    }
    for name in ["VARCHAR", "CHAR(4)", "TEXT", "BLOBBY"] {
        assert!(!null(name), "{name}");
    }
}

#[test]
fn hidden_characters_are_bidi_and_controls_but_not_line_breaks_or_tabs() {
    assert!(!has_hidden("a\r\nb\tc\n"));
    assert!(has_hidden("a\u{202e}b"));
    assert!(has_hidden("a\u{0}b"));
    assert!(has_hidden("a\u{2066}"));
}

#[test]
fn invalid_json_blocks_on_a_declared_json_column_and_warns_on_text() {
    let JsonCheck::Invalid {
        line,
        column,
        message,
    } = check_json("[1,")
    else {
        panic!("[1, parsed");
    };
    let at = format!("line {line}, column {column}: {message}");
    let blocks = DraftCheck::Blocks(format!("Invalid JSON at {at}"));
    assert_eq!(
        check_draft("[1,", &ValueKind::Json, &pg("jsonb", 3802)),
        blocks
    );
    assert_eq!(
        check_draft("[1,", &ValueKind::Json, &named("JSON")),
        blocks,
        "SQLite declared JSON"
    );
    assert_eq!(
        check_draft("[1,", &ValueKind::Json, &named("text")),
        DraftCheck::Warns(format!("Not valid JSON at {at}; the column takes any text"))
    );
    assert_eq!(
        check_draft("[1,", &ValueKind::Text, &named("text")),
        DraftCheck::Fine
    );
    assert_eq!(
        check_draft("[1]", &ValueKind::Json, &pg("json", 114)),
        DraftCheck::Fine
    );
}

#[test]
fn deep_json_passes_the_draft_check_but_does_not_format() {
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    assert_eq!(
        check_draft(&deep, &ValueKind::Json, &pg("jsonb", 3802)),
        DraftCheck::Fine
    );
    assert_eq!(format_draft(&deep), Err(TOO_DEEP_TO_FORMAT.to_owned()));
}

#[test]
fn format_re_indents_and_names_an_invalid_position() {
    let doc = "{\"a\": [1, 2], \"n\": 123456789012345678901234567890}";
    assert_eq!(format_draft(doc), Ok(pretty_json(doc).unwrap()));
    let JsonCheck::Invalid {
        line,
        column,
        message,
    } = check_json("{\"a\":")
    else {
        panic!("parsed");
    };
    assert_eq!(
        format_draft("{\"a\":"),
        Err(format!(
            "Invalid JSON at line {line}, column {column}: {message}"
        ))
    );
}

#[test]
fn suggested_names_are_fixed() {
    assert_eq!(
        suggested_name(&ValueKind::Json, &named("text")),
        Some("value.json")
    );
    assert_eq!(
        suggested_name(&ValueKind::Text, &pg("jsonb", 3802)),
        Some("value.json")
    );
    assert_eq!(
        suggested_name(&ValueKind::Text, &named("text")),
        Some("value.txt")
    );
    assert_eq!(
        suggested_name(&ValueKind::Binary, &named("blob")),
        Some("value.bin")
    );
    for (format, name) in [
        (ImageFormat::Png, "value.png"),
        (ImageFormat::Jpeg, "value.jpg"),
        (ImageFormat::Gif, "value.gif"),
        (ImageFormat::Webp, "value.webp"),
    ] {
        assert_eq!(
            suggested_name(&ValueKind::Image(format), &named("blob")),
            Some(name)
        );
    }
    assert_eq!(suggested_name(&ValueKind::Null, &named("text")), None);
    assert_eq!(suggested_name(&ValueKind::Unsupported, &named("x")), None);
}

#[test]
fn file_bytes_decode_bytea_and_keep_text_as_utf8() {
    assert_eq!(
        file_bytes(whole_copy(CellRef::Text("\\x00ff")), &pg("bytea", 17)),
        Some(vec![0, 0xff])
    );
    assert_eq!(
        file_bytes(whole_copy(CellRef::Text("h\u{e9}")), &named("text")),
        Some("h\u{e9}".as_bytes().to_vec())
    );
    assert_eq!(
        file_bytes(whole_copy(CellRef::Bytes(&[1u8, 2])), &named("blob")),
        Some(vec![1, 2])
    );
    assert_eq!(file_bytes(whole_copy(CellRef::Null), &named("blob")), None);
    let big = "x".repeat(VIEW_INPUT_CAP + 10);
    assert_eq!(
        file_bytes(whole_copy(CellRef::Text(&big)), &named("text")).map(|b| b.len()),
        Some(VIEW_INPUT_CAP + 10),
        "never the capped prefix"
    );
}

#[test]
fn a_file_over_the_cap_is_refused_before_reading() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("f");
    std::fs::write(&at, [7u8; 10]).unwrap();
    assert_eq!(read_capped(&at, 10).unwrap(), vec![7; 10]);
    assert!(matches!(
        read_capped(&at, 9),
        Err(ReadCapped::TooLarge { cap: 9 })
    ));
    assert!(matches!(
        read_capped(&dir.path().join("missing"), 9),
        Err(ReadCapped::Io(_))
    ));
    assert_eq!(
        ReadCapped::TooLarge {
            cap: REPLACE_FILE_CAP
        }
        .to_string(),
        "The file is larger than 32.0 MiB"
    );
}

#[test]
fn a_read_stops_one_byte_past_the_cap() {
    // A file that grew after its size was checked yields more than the cap.
    assert!(matches!(
        read_bounded(std::io::repeat(1), 10),
        Err(ReadCapped::TooLarge { cap: 10 })
    ));
    assert_eq!(read_bounded(&[1u8, 2, 3][..], 10).unwrap(), vec![1, 2, 3]);
}

#[cfg(unix)]
#[test]
fn a_fifo_is_refused_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("pipe");
    let made = std::process::Command::new("mkfifo")
        .arg(&at)
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo made the pipe");
    // Opening a FIFO without a writer blocks, so the read runs on its own thread with a deadline.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(read_capped(&at, 10)).ok());
    let read = rx.recv_timeout(std::time::Duration::from_secs(5));
    assert!(
        matches!(read, Ok(Err(ReadCapped::Io(_)))),
        "refused, not blocked: {read:?}"
    );
}

/// The modes a saved value leaves: an old file's own, and the umask's for a new one.
#[cfg(unix)]
#[test]
fn a_saved_value_keeps_the_old_files_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let (old, new) = (dir.path().join("old.bin"), dir.path().join("new.bin"));
    std::fs::write(&old, "old").unwrap();
    for keeps in [0o640, 0o600] {
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(keeps)).unwrap();
        save_bytes(&old, b"new", None).unwrap();
        assert_eq!(std::fs::read(&old).unwrap(), b"new");
        assert_eq!(mode(&old), keeps, "{keeps:o}");
    }
    save_bytes(&new, b"new", None).unwrap();
    let plain = dir.path().join("plain.bin");
    std::fs::write(&plain, "").unwrap();
    assert_eq!(mode(&new), mode(&plain), "as any new file");
}

#[cfg(unix)]
#[test]
fn a_value_saved_in_a_folder_that_takes_no_file_names_the_folder() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("value.bin");
    std::fs::write(&p, "old").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let probe = std::fs::write(dir.path().join("probe"), "");
    let saved = save_bytes(&p, b"new", None);
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(probe.is_err(), "run this as a user, not root");
    let says = saved.unwrap_err().to_string();
    let starts = format!(
        "no file can be created in {}, so choose another folder",
        dir.path().display()
    );
    assert!(says.starts_with(&starts), "{says}");
    assert_eq!(std::fs::read(&p).unwrap(), b"old");
}

/// A full disk, as a limit on the size of a file in a process of its own.
#[cfg(unix)]
#[test]
fn a_value_that_fails_halfway_leaves_the_old_file_whole() {
    use std::os::unix::fs::PermissionsExt as _;
    const NAME: &str = "value_view::a_value_that_fails_halfway_leaves_the_old_file_whole";
    if let Some(p) = told() {
        let says = save_bytes(&p, &vec![7; 1 << 20], None)
            .unwrap_err()
            .to_string();
        assert!(says.starts_with("cannot write value.bin: "), "{says}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("value.bin");
    std::fs::write(&p, "old").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
    in_a_child_with_small_files(NAME, &p);
    assert_eq!(std::fs::read(&p).unwrap(), b"old");
    let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o640, "got {mode:o}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn two_values_saved_to_one_file_leave_one_of_them_whole() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("value.bin");
    let values = [vec![1; 1 << 20], vec![2; 1 << 20]];
    for _ in 0..20 {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for v in &values {
                s.spawn(|| {
                    barrier.wait();
                    // Windows may deny the rename while the other save has the file open.
                    match save_bytes(&p, v, None) {
                        Err(LandError::Io { source, .. })
                            if cfg!(windows)
                                && source.kind() == std::io::ErrorKind::PermissionDenied => {}
                        ended => ended.unwrap(),
                    }
                });
            }
        });
        assert!(values.contains(&std::fs::read(&p).unwrap()), "torn");
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
