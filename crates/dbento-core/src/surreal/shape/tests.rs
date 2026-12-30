use super::*;
use crate::Engine;
use crate::column_filter::{CellTest, parse_column_filter};

fn row(fields: &[(&str, Wire)]) -> Wire {
    Wire::Object(
        fields
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect(),
    )
}

fn names(columns: &[ColumnInfo]) -> Vec<&str> {
    columns.iter().map(ColumnInfo::name).collect()
}

fn types(columns: &[ColumnInfo]) -> Vec<&str> {
    columns.iter().map(ColumnInfo::type_name).collect()
}

#[test]
fn no_rows_means_no_columns() {
    let (shape, columns) = Shape::of(&[], false, true);
    assert!(columns.is_empty());
    assert_eq!(shape.width(), 0);
}

#[test]
fn id_comes_first_then_the_sorted_union() {
    let rows = [
        row(&[("b", Wire::Int(1)), ("id", Wire::Int(1))]),
        row(&[("a", Wire::Int(1)), ("id", Wire::Int(2))]),
    ];
    let (_, columns) = Shape::of(&rows, false, true);
    assert_eq!(names(&columns), ["id", "a", "b"]);
}

#[test]
fn a_type_is_the_common_one_ignoring_nulls_or_mixed() {
    let rows = [
        row(&[("a", Wire::Int(1)), ("b", Wire::Int(1)), ("c", Wire::None)]),
        row(&[
            ("a", Wire::None),
            ("b", Wire::Text("x".to_owned())),
            ("c", Wire::Null),
        ]),
    ];
    let (_, columns) = Shape::of(&rows, false, true);
    assert_eq!(types(&columns), ["int", "mixed", "any"]);
}

#[test]
fn an_unfinished_stream_keeps_a_trailing_column_for_later_fields() {
    let rows = [row(&[("a", Wire::Int(1))])];
    let (shape, columns) = Shape::of(&rows, false, false);
    assert_eq!(names(&columns), ["a", MORE_FIELDS]);
    assert!(!columns[0].is_overflow() && columns[1].is_overflow());
    assert_eq!(shape.width(), 2);
    let plain = shape.cells(&rows[0]);
    assert_eq!(plain[1], Cell::Null);
    let later = row(&[("a", Wire::Int(2)), ("z", Wire::Int(3))]);
    let cells = shape.cells(&later);
    assert_eq!(cells[1], Cell::Text(Cow::Borrowed("{z: 3}")));
    let scalar = Wire::Int(7);
    let cells = shape.cells(&scalar);
    assert_eq!(cells[0], Cell::Null, "a later row that is not an object");
    assert_eq!(cells[1], Cell::Text(Cow::Borrowed("7")));
}

#[test]
fn a_row_that_is_not_an_object_or_a_single_statement_is_one_value_column() {
    let rows = [row(&[("a", Wire::Int(1))]), Wire::Int(2)];
    let (shape, columns) = Shape::of(&rows, false, false);
    assert_eq!(names(&columns), [VALUE]);
    assert_eq!(types(&columns), ["mixed"]);
    assert_eq!(shape.width(), 1);
    let (_, columns) = Shape::of(&rows[..1], true, true);
    assert_eq!(names(&columns), [VALUE]);
    assert_eq!(types(&columns), ["object"]);
}

#[test]
fn a_missing_field_is_null_and_a_present_one_keeps_its_number_bit() {
    let rows = [
        row(&[("a", Wire::Int(1))]),
        row(&[("b", Wire::Text("x".to_owned()))]),
    ];
    let (shape, _) = Shape::of(&rows, false, true);
    let cells = shape.cells(&rows[0]);
    assert!(cells[0].is_number());
    assert_eq!(cells[1], Cell::Null);
}

/// The values that pass `text` in a column holding all of them, written as the driver does.
fn passing(values: &[Wire], text: &str) -> Vec<usize> {
    let rows: Vec<Wire> = values.iter().map(|v| row(&[("v", v.clone())])).collect();
    let (shape, columns) = Shape::of(&rows, false, true);
    assert_eq!(types(&columns), ["mixed"]);
    let test = parse_column_filter(text).unwrap().unwrap();
    let test = CellTest::new(&test, &columns[0], Some(Engine::Surrealdb)).unwrap();
    let passes = |row: &Wire| {
        let cells = shape.cells(row);
        test.passes(cells[0].as_ref(), cells[0].is_number())
    };
    (0..rows.len()).filter(|&ix| passes(&rows[ix])).collect()
}

#[test]
fn an_order_passes_no_wrapped_value_of_a_mixed_column() {
    let text = |t: &str| Wire::Text(t.to_owned());
    let record = |table: &str, key: Wire| Wire::Record {
        table: table.to_owned(),
        key: Box::new(key),
    };
    let wrapped = [
        Wire::Array(vec![Wire::Int(1), text("y")]),
        Wire::Array(Vec::new()),
        row(&[("a", Wire::Int(1))]),
        row(&[]),
        Wire::Set(vec![Wire::Int(1)]),
        Wire::Set(vec![record("person", Wire::Int(1))]),
        Wire::Geometry {
            tag: 88,
            items: vec![Wire::Float(1.5), Wire::Float(2.5)],
        },
        Wire::Geometry {
            tag: 89,
            items: Vec::new(),
        },
        Wire::File {
            bucket: "b".to_owned(),
            path: "/x".to_owned(),
        },
        record("person", Wire::Int(-1)),
        record("person", text("ann")),
        record("person", text("a b")),
        record("my table", text("ann")),
        record("a\u{27e9}b", text("c\\d")),
        record("person", Wire::Array(vec![Wire::Int(1)])),
        record("person", row(&[("a", Wire::Int(1))])),
        record("person", Wire::Uuid([0xa0; 16])),
    ];
    let texts = ["m", "note: hello", "https://x.dev", "10:30", "a:", "[x"];
    let first = wrapped.len();
    let mut values = wrapped.to_vec();
    values.extend(texts.map(text));
    let date = values.len();
    values.push(Wire::Datetime { secs: 0, nanos: 0 });
    values.push(Wire::Int(7));
    let others: Vec<usize> = (first..=date).collect();
    // Both ends of the alphabet, so each wrapped text would pass one of them.
    assert_eq!(passing(&values, ">!"), others, "the number sorts before");
    assert_eq!(passing(&values, ">=!"), others);
    let with_number: Vec<usize> = (first..=date + 1).collect();
    assert_eq!(passing(&values, "<\u{10ffff}"), with_number);
    assert_eq!(passing(&values, "<=\u{10ffff}"), with_number);
    assert_eq!(passing(&values, "=[]"), [1]);
    assert_eq!(passing(&values, "=person:ann"), [10]);
    assert_eq!(passing(&values, "!=m").len(), values.len() - 1);
}
