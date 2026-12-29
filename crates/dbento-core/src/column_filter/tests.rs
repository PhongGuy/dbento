use super::CmpOp::{Eq, Ge, Gt, Le, Lt, Ne};
use super::*;

fn parsed(text: &str) -> Result<Option<ColumnTest>, FilterTextError> {
    parse_column_filter(text)
}
fn contains(text: &str) -> Result<Option<ColumnTest>, FilterTextError> {
    Ok(Some(ColumnTest::Contains(text.to_owned())))
}
fn cmp(op: CmpOp, text: &str) -> Result<Option<ColumnTest>, FilterTextError> {
    Ok(Some(ColumnTest::Cmp(op, text.to_owned())))
}

#[test]
fn plain_text_is_contained() {
    assert_eq!(parsed("  "), Ok(None));
    assert_eq!(parsed("ann"), contains("ann"));
    assert_eq!(parsed("  ann lee "), contains("ann lee"), "outer spaces go");
    assert_eq!(parsed("5\" pipe"), contains("5\" pipe"));
    assert_eq!(parsed("!ann"), contains("!ann"));
    assert_eq!(parsed("nullable"), contains("nullable"));
}

#[test]
fn operators_take_the_rest_as_the_value() {
    assert_eq!(parsed("=5"), cmp(Eq, "5"));
    assert_eq!(parsed("!= 5"), cmp(Ne, "5"));
    assert_eq!(parsed("<>5"), cmp(Ne, "5"));
    assert_eq!(parsed(">5"), cmp(Gt, "5"));
    assert_eq!(parsed(">=5"), cmp(Ge, "5"));
    assert_eq!(parsed("<5"), cmp(Lt, "5"));
    assert_eq!(parsed("<= -5"), cmp(Le, "-5"));
}

#[test]
fn null_is_a_test_in_any_case() {
    assert_eq!(parsed("null"), Ok(Some(ColumnTest::IsNull)));
    assert_eq!(parsed(" NULL "), Ok(Some(ColumnTest::IsNull)));
    assert_eq!(parsed("!Null"), Ok(Some(ColumnTest::NotNull)));
}

#[test]
fn quotes_make_the_text_literal() {
    assert_eq!(parsed("\"null\""), contains("null"));
    assert_eq!(parsed("\"=5\""), contains("=5"));
    assert_eq!(parsed("\" a \""), contains(" a "));
    assert_eq!(parsed("=\"null\""), cmp(Eq, "null"));
    assert_eq!(parsed("=\"\""), cmp(Eq, ""));
    assert_eq!(parsed("\"a\"b\""), contains("a\"b"), "one outer pair only");
}

#[test]
fn an_unfinished_text_is_no_filter() {
    for text in ["=", "!=", ">= ", "\"", "\"ann", "=\"ann", "\"\""] {
        assert_eq!(parsed(text), Err(FilterTextError::Unfinished), "{text}");
    }
}

#[test]
fn a_filter_text_is_bounded() {
    assert_eq!(parsed("a\0b"), Err(FilterTextError::Nul));
    let longest = "\u{f8}".repeat(MAX_FILTER_TEXT);
    assert_eq!(parsed(&longest), contains(&longest));
    assert_eq!(
        parsed(&format!("{longest}a")),
        Err(FilterTextError::TooLong)
    );
}
