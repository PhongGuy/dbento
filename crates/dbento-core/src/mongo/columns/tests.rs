use bson::{Document, RawDocumentBuf, doc};

use super::*;
use crate::Engine;
use crate::column_filter::{CellTest, FilterTextError, parse_column_filter};
use crate::value::{BatchBuilder, CellRef};

fn raws(docs: &[Document]) -> Vec<RawDocumentBuf> {
    docs.iter()
        .map(|d| RawDocumentBuf::try_from(d).unwrap())
        .collect()
}

fn described(columns: &[ColumnInfo]) -> Vec<(&str, &str)> {
    columns.iter().map(|c| (c.name(), c.type_name())).collect()
}

#[test]
fn id_comes_first_then_fields_in_the_order_seen() {
    let buffer = raws(&[
        doc! { "b": 1, "_id": 1 },
        doc! { "_id": 2, "a": "x", "b": 2 },
    ]);
    let (_, columns) = ColumnModel::of(&buffer, true).unwrap();
    assert_eq!(
        described(&columns),
        [("_id", "int"), ("b", "int"), ("a", "string")]
    );
}

#[test]
fn a_column_of_several_types_is_mixed_and_absent_fields_do_not_count() {
    let buffer = raws(&[
        doc! { "a": 1, "b": 1 },
        doc! { "a": "x" },
        doc! { "a": Bson::Null },
    ]);
    let (_, columns) = ColumnModel::of(&buffer, true).unwrap();
    assert_eq!(described(&columns), [("a", "mixed"), ("b", "int")]);
}

#[test]
fn a_null_leaves_a_column_its_one_type() {
    let buffer = raws(&[
        doc! { "first": Bson::Null, "last": id(1), "none": Bson::Null },
        doc! { "first": id(1), "last": Bson::Null, "none": Bson::Null },
        doc! { "first": Bson::Null },
    ]);
    let (_, columns) = ColumnModel::of(&buffer, true).unwrap();
    assert_eq!(
        described(&columns),
        [
            ("first", "objectId"),
            ("last", "objectId"),
            ("none", "null")
        ]
    );
}

fn id(byte: u8) -> Bson {
    Bson::ObjectId(bson::oid::ObjectId::from_bytes([byte; 12]))
}

fn uuid() -> Bson {
    Bson::from(bson::Uuid::from_bytes([0xa0; 16]))
}

/// The rows whose `v` passes `text`, their cells and column written as the driver does.
fn passing(values: &[Bson], text: &str) -> Result<Vec<usize>, FilterTextError> {
    let docs: Vec<Document> = values.iter().map(|v| doc! { "v": v.clone() }).collect();
    let buffer = raws(&docs);
    let (model, columns) = ColumnModel::of(&buffer, true).unwrap();
    let mut builder = BatchBuilder::new(columns.len());
    for raw in &buffer {
        assert!(model.push(&mut builder, raw).unwrap().is_none());
    }
    let batch = builder.finish();
    let test = parse_column_filter(text).unwrap().unwrap();
    let test = CellTest::new(&test, &columns[0], Some(Engine::Mongodb))?;
    Ok((0..values.len())
        .filter(|&row| test.passes(batch.cell(row, 0), batch.is_number(row, 0)))
        .collect())
}

#[test]
fn a_nullable_column_is_filtered_as_one_without_nulls() {
    let date = |ms| Bson::DateTime(bson::DateTime::from_millis(ms));
    let list = Bson::from(vec![1, 2]);
    for (value, refusal) in [
        (id(1), FilterTextError::OnlyEquals),
        (list, FilterTextError::OnlyEquals),
        (Bson::from(doc! { "a": 1 }), FilterTextError::OnlyEquals),
        (uuid(), FilterTextError::OnlyEquals),
    ] {
        let values = [Bson::Null, value.clone()];
        for text in [">507f", ">=507f", "<z", "<=z"] {
            assert_eq!(passing(&values, text), Err(refusal), "{value} {text}");
        }
        assert_eq!(passing(&values, "null"), Ok(vec![0]), "{value}");
        assert_eq!(passing(&values, "!null"), Ok(vec![1]), "{value}");
    }
    let dates = [date(0), Bson::Null, date(1_767_225_600_000)];
    assert_eq!(passing(&dates, ">2020-01-01"), Ok(vec![2]));
    assert_eq!(passing(&dates, "<2020-01-01"), Ok(vec![0]));
}

#[test]
fn a_binary_column_is_searched_by_the_text_it_shows() {
    let bytes = Bson::Binary(bson::Binary {
        subtype: bson::spec::BinarySubtype::Generic,
        bytes: vec![1, 2, 3],
    });
    let values = [uuid(), bytes, Bson::Null];
    for (text, rows) in [
        ("A0A0a0a0-a0a0", vec![0]),
        ("aqid", vec![1]),
        ("=UUID('a0a0a0a0-a0a0-a0a0-a0a0-a0a0a0a0a0a0')", vec![0]),
        ("!=UUID('a0a0a0a0-a0a0-a0a0-a0a0-a0a0a0a0a0a0')", vec![1]),
        ("=Binary.createFromBase64('AQID', 0)", vec![1]),
        ("null", vec![2]),
        ("!null", vec![0, 1]),
    ] {
        assert_eq!(passing(&values, text), Ok(rows), "{text}");
    }
    for text in [">a", ">=a", "<a", "<=a"] {
        let refused = Err(FilterTextError::OnlyEquals);
        assert_eq!(passing(&values, text), refused, "{text}");
    }
}

#[test]
fn an_order_passes_no_wrapped_value_of_a_mixed_column() {
    let values = [
        id(1),
        uuid(),
        Bson::from(vec![1, 2]),
        Bson::Array(Vec::new()),
        Bson::from(doc! { "a": 1 }),
        Bson::from(doc! {}),
        Bson::DateTime(bson::DateTime::from_millis(1_767_225_600_000)),
        Bson::Int32(7),
        Bson::from("m"),
        Bson::Null,
    ];
    // Both ends of the alphabet, so each wrapped text would pass one of them. The
    // number sorts before any text.
    assert_eq!(passing(&values, ">!"), Ok(vec![6, 8]));
    assert_eq!(passing(&values, ">=!"), Ok(vec![6, 8]));
    assert_eq!(passing(&values, "<~"), Ok(vec![6, 7, 8]));
    assert_eq!(passing(&values, "<=~"), Ok(vec![6, 7, 8]));
    assert_eq!(passing(&values, ">5"), Ok(vec![7, 8]));
    assert_eq!(passing(&values, "=[]"), Ok(vec![3]));
    let shown = "=ObjectId('010101010101010101010101')";
    assert_eq!(passing(&values, shown), Ok(vec![0]));
    assert_eq!(
        passing(&values, "!=m"),
        Ok(vec![0, 1, 2, 3, 4, 5, 6, 7]),
        "equality still reads every value"
    );
    // A later row can hold any value under a type read off the first ones.
    let numbers = [Bson::Int32(7), id(1), Bson::Null];
    assert_eq!(passing(&numbers, ">5"), Ok(vec![0]));
}

#[test]
fn more_fields_exists_only_when_the_cursor_can_still_differ() {
    let buffer = raws(&[doc! { "_id": 1 }]);
    let (_, ended) = ColumnModel::of(&buffer, true).unwrap();
    assert_eq!(ended.len(), 1);
    let (_, open) = ColumnModel::of(&buffer, false).unwrap();
    assert_eq!(described(&open), [("_id", "int"), (MORE_FIELDS, "object")]);
}

#[test]
fn no_documents_is_one_id_column_with_no_type() {
    let (_, columns) = ColumnModel::of(&[], true).unwrap();
    assert_eq!(described(&columns), [("_id", "")]);
}

#[test]
fn documents_with_no_fields_still_fill_a_row() {
    let buffer = raws(&[doc! {}]);
    let (model, columns) = ColumnModel::of(&buffer, true).unwrap();
    assert_eq!(described(&columns), [("_id", "")]);
    let mut builder = BatchBuilder::new(columns.len());
    assert!(model.push(&mut builder, &buffer[0]).unwrap().is_none());
    assert_eq!(builder.finish().cell(0, 0), CellRef::Null);
}

#[test]
fn a_row_fills_its_columns_marks_numbers_and_gathers_the_rest() {
    let buffer = raws(&[doc! { "_id": 1, "a": "x" }]);
    let (model, _) = ColumnModel::of(&buffer, false).unwrap();
    let mut builder = BatchBuilder::new(3);
    let later = raws(&[doc! { "_id": 2, "z": 9, "y": [1] }]);
    for raw in buffer.iter().chain(&later) {
        assert!(model.push(&mut builder, raw).unwrap().is_none());
    }
    let batch = builder.finish();
    assert_eq!(batch.cell(0, 0), CellRef::Text("1"));
    assert!(batch.is_number(0, 0));
    assert_eq!(batch.cell(0, 1), CellRef::Text("x"));
    assert!(!batch.is_number(0, 1));
    assert_eq!(batch.cell(0, 2), CellRef::Null);
    assert_eq!(batch.cell(1, 1), CellRef::Null);
    assert_eq!(batch.cell(1, 2), CellRef::Text("{ z: 9, y: [ 1 ] }"));
    let back = batch.document(1).unwrap().to_extended_json(false);
    assert_eq!(back, r#"{"_id":2,"z":9,"y":[1]}"#);
}

#[test]
fn a_field_named_like_the_gathering_column_keeps_its_own_cell() {
    let buffer = raws(&[doc! { MORE_FIELDS: 1 }]);
    let (model, columns) = ColumnModel::of(&buffer, false).unwrap();
    assert_eq!(
        described(&columns),
        [(MORE_FIELDS, "int"), (MORE_FIELDS, "object")]
    );
    let later = raws(&[doc! { MORE_FIELDS: 2, "z": 9 }]);
    let mut builder = BatchBuilder::new(2);
    assert!(model.push(&mut builder, &later[0]).unwrap().is_none());
    let batch = builder.finish();
    assert_eq!(batch.cell(0, 0), CellRef::Text("2"));
    assert_eq!(batch.cell(0, 1), CellRef::Text("{ z: 9 }"));
    // Only the gathering column says it gathers; the real field of that name is a field.
    let gathers: Vec<bool> = columns.iter().map(ColumnInfo::is_overflow).collect();
    assert_eq!(gathers, [false, true]);
}

#[test]
fn a_rows_document_names_its_fields_in_order() {
    let buffer = raws(&[doc! { "_id": 1, "z": 9, "a": { "b": 1 } }]);
    let (model, columns) = ColumnModel::of(&buffer, true).unwrap();
    let mut builder = BatchBuilder::new(columns.len());
    assert!(model.push(&mut builder, &buffer[0]).unwrap().is_none());
    let batch = builder.finish();
    assert_eq!(batch.document(0).unwrap().field_names(), ["_id", "z", "a"]);
}

#[test]
fn an_undecodable_document_is_an_error_not_a_blank_row() {
    // A sound frame around an element type BSON lacks.
    let bytes = [8, 0, 0, 0, 0x42, b'a', 0, 0];
    let raw = bson::RawDocument::from_bytes(&bytes).unwrap();
    let buffer = [raw.to_owned()];
    assert!(matches!(
        ColumnModel::of(&buffer, true),
        Err(ExecuteError::Database { code, .. }) if code == "driver"
    ));
    let (model, columns) = ColumnModel::of(&[], false).unwrap();
    let mut builder = BatchBuilder::new(columns.len());
    assert!(matches!(
        model.push(&mut builder, raw),
        Err(ExecuteError::Database { code, .. }) if code == "driver"
    ));
    assert!(builder.is_empty());
}
