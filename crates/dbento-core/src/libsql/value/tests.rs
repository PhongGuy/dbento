use super::{Cell, HValue, INFINITE, ValueError, cell};
use crate::Secret;
use crate::libsql::client::Client;
use crate::libsql::cursor::Entry;
use crate::libsql::fake::conn;
use crate::session::ExecuteError;

fn v(json: &str) -> HValue {
    serde_json::from_str(json).unwrap()
}

fn num(s: &str) -> Cell {
    Cell::Number(s.to_owned())
}

#[test]
fn every_hrana_value_maps_to_its_cell() {
    assert_eq!(cell(&v(r#"{"type":"null"}"#)), Ok(Cell::Null));
    assert_eq!(
        cell(&v(r#"{"type":"integer","value":"9223372036854775807"}"#)),
        Ok(num("9223372036854775807"))
    );
    assert_eq!(
        cell(&v(r#"{"type":"integer","value":"-9223372036854775808"}"#)),
        Ok(num("-9223372036854775808"))
    );
    for (raw, shown) in [
        ("1e308", "1e308"),
        ("0.1", "0.1"),
        ("-0.0", "-0.0"),
        ("4.35", "4.35"),
        ("1.0", "1.0"),
        ("1e-320", "1e-320"),
        ("123456789.12345679", "123456789.12345679"),
    ] {
        assert_eq!(
            cell(&v(&format!(r#"{{"type":"float","value":{raw}}}"#))),
            Ok(num(shown)),
            "{raw}"
        );
    }
    assert_eq!(
        cell(&v(r#"{"type":"text","value":""}"#)),
        Ok(Cell::Text(String::new()))
    );
    assert_eq!(
        cell(&v(r#"{"type":"text","value":"é"}"#)),
        Ok(Cell::Text("é".into()))
    );
    assert_eq!(
        cell(&v(r#"{"type":"blob","base64":"AP8"}"#)),
        Ok(Cell::Bytes(vec![0, 255]))
    );
    assert_eq!(
        cell(&v(r#"{"type":"blob","base64":"AP8="}"#)),
        Ok(Cell::Bytes(vec![0, 255])),
        "padding is optional"
    );
    assert_eq!(
        cell(&v(r#"{"type":"blob","base64":""}"#)),
        Ok(Cell::Bytes(Vec::new()))
    );
}

#[test]
fn what_a_cell_cannot_hold_is_an_error_never_null() {
    assert_eq!(
        cell(&v(r#"{"type":"float","value":null}"#)),
        Err(ValueError::Infinite)
    );
    for bad in [
        r#"{"type":"integer","value":"9223372036854775808"}"#,
        r#"{"type":"integer","value":5}"#,
        r#"{"type":"text"}"#,
        r#"{"type":"blob","base64":"@@"}"#,
        r#"{"type":"decimal","value":"1.5"}"#,
    ] {
        assert!(
            matches!(cell(&v(bad)), Err(ValueError::Malformed(_))),
            "{bad}"
        );
    }
    let err = ExecuteError::from(ValueError::Infinite);
    let ExecuteError::Unreadable { reason, .. } = &err else {
        panic!("{err:?}")
    };
    assert_eq!(reason, INFINITE);
}

#[tokio::test]
async fn sqld_values_round_trip_and_an_infinite_float_is_refused() {
    let server = dbento_testkit::libsql_server().await;
    let token = Secret::new(server.mint(&serde_json::json!({})));
    let client = Client::new(&conn(server.url()), Some(&token), None).unwrap();
    let sql = "SELECT 9223372036854775807, -9223372036854775808, 1e308, 0.1, -0.0, 4.35, x'00ff', x'', \
               '', NULL, 'é', 1.0, 1e-320, 123456789.12345679, 1e999";
    let mut c = client.cursor(None, sql).await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    let Ok(Some(Entry::Row(row))) = c.next().await else {
        panic!("one row")
    };
    let cells: Vec<Result<Cell, ValueError>> = row.iter().map(cell).collect();
    assert_eq!(
        cells,
        [
            Ok(num("9223372036854775807")),
            Ok(num("-9223372036854775808")),
            Ok(num("1e308")),
            Ok(num("0.1")),
            Ok(num("-0.0")),
            Ok(num("4.35")),
            Ok(Cell::Bytes(vec![0, 255])),
            Ok(Cell::Bytes(Vec::new())),
            Ok(Cell::Text(String::new())),
            Ok(Cell::Null),
            Ok(Cell::Text("é".into())),
            Ok(num("1.0")),
            Ok(num("1e-320")),
            Ok(num("123456789.12345679")),
            Err(ValueError::Infinite),
        ]
    );
}

#[test]
fn a_float_token_that_overflows_to_infinity_is_refused() {
    for raw in ["1e999", "-1e999"] {
        assert_eq!(
            cell(&v(&format!(r#"{{"type":"float","value":{raw}}}"#))),
            Err(ValueError::Infinite),
            "{raw}"
        );
    }
}

#[test]
fn an_unknown_type_name_is_cut_to_200_chars_in_the_reason() {
    let long = "é".repeat(300);
    let Err(ValueError::Malformed(what)) = cell(&v(&format!(r#"{{"type":"{long}"}}"#))) else {
        panic!("an unknown type is malformed")
    };
    let kept = what.chars().filter(|&c| c == 'é').count();
    assert_eq!(kept, 200, "{what}");
}
