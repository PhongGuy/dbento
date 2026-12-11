//! The value panel's pure rules: detection, the JSON check, caps, preparation and image decode.
use dbento_app::record::pretty_json;
use dbento_app::value_view::{
    Declared, ImageFormat, JsonCheck, ValueKind, ViewCap, check_json, detect, sniff_image,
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
