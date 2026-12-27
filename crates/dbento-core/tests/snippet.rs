//! Snippet bodies and the session that tracks their stops while the text is edited.
use dbento_core::snippet::{SnippetBody, SnippetSession, SnippetSyntaxError as E, Step};

fn body(source: &str) -> SnippetBody {
    SnippetBody::parse(source).unwrap_or_else(|e| panic!("{source:?}: {e}"))
}
fn session(at: usize, source: &str) -> SnippetSession {
    SnippetSession::start(at, &body(source)).expect("a numbered stop")
}

#[test]
fn everything_but_a_stop_is_literal() {
    let source = r"SELECT $1, $$x$$, $tag$y$tag$, $match, a\b, \$, \\, {x}, $ {1}, C:\dir";
    let b = body(source);
    assert_eq!(b.text(), source);
    let end = source.len();
    assert_eq!(
        b.stops(),
        std::slice::from_ref(&(end..end)),
        "only the final stop"
    );
}

#[test]
fn stops_are_visited_in_number_order_with_the_final_one_last() {
    let b = body("a ${2:xy} b ${1} c");
    assert_eq!(b.text(), "a xy b  c");
    assert_eq!(b.stops(), [7..7, 2..4, 9..9]);
    let b = body("${1:é} ${0:end} x");
    assert_eq!(b.text(), "é end x");
    assert_eq!(b.stops(), [0..2, 3..6]);
    let b = body("${70}${3}");
    assert_eq!((b.text(), b.stops()), ("", &[0..0, 0..0, 0..0][..]));
}

#[test]
fn escapes_work_outside_and_inside_a_default() {
    let b = body(r"\${1} ${1:a\}b\\c\d}");
    assert_eq!(b.text(), r"${1} a}b\c\d");
    assert_eq!(b.stops(), [5..12, 12..12]);
    let b = body(r"${1:a\${b}");
    assert_eq!((b.text(), b.stops()), ("a${b", &[0..4, 4..4][..]));
    let b = body("${1:a:b}${2:}");
    assert_eq!((b.text(), b.stops()), ("a:b", &[0..3, 3..3, 3..3][..]));
    // Outside a default a double backslash is two, and the second still escapes the stop.
    assert_eq!(body(r"\\${1}").text(), r"\${1}");
}

#[test]
fn line_endings_are_normalised_and_trailing_spaces_kept() {
    let b = body("a\r\nb${1}\r\n\r\n");
    assert_eq!((b.text(), b.stops()), ("a\nb", &[3..3, 3..3][..]));
    let b = body("a\r\r\nb${1}c");
    assert_eq!((b.text(), b.stops()), ("a\nbc", &[3..3, 4..4][..]));
    let b = body("WHERE ${1}\n");
    assert_eq!((b.text(), b.stops()), ("WHERE ", &[6..6, 6..6][..]));
    for (source, want) in [
        ("a\r\r\nb", "a\nb"),
        ("a\r\r\r\n\r\nb", "a\n\nb"),
        ("a -- c\rb", "a -- c\nb"),
        ("a\r\rb", "a\n\nb"),
        ("a\n\rb", "a\n\nb"),
        ("a\r", "a"),
    ] {
        assert_eq!(body(source).text(), want, "{source:?}");
    }
}

#[test]
fn malformed_bodies_are_refused_with_a_place() {
    let not = |line, column| E::NotAStop { line, column };
    let open = |line, column| E::Unclosed { line, column };
    for (source, want) in [
        ("", E::Empty),
        ("\n\r\n", E::Empty),
        ("${", open(1, 1)),
        ("a ${1", open(1, 3)),
        ("a\n ${1:b", open(2, 2)),
        ("a\r\n${1:b", open(2, 1)),
        ("é${1:b", open(1, 2)),
        (r"${1:b\}", open(1, 1)),
        ("${}", not(1, 1)),
        ("${name}", not(1, 1)),
        ("${1|a,b|}", not(1, 1)),
        ("${1 }", not(1, 1)),
        ("${01}", not(1, 1)),
        ("${00}", not(1, 1)),
        ("x ${1000}", not(1, 3)),
        ("${1:a ${2} b}", E::Nested { line: 1, column: 7 }),
        (
            "${1} ${1:x}",
            E::Repeated {
                number: 1,
                line: 1,
                column: 6,
            },
        ),
        (
            "${0}${0}",
            E::Repeated {
                number: 0,
                line: 1,
                column: 5,
            },
        ),
    ] {
        assert_eq!(SnippetBody::parse(source), Err(want), "{source:?}");
    }
}

#[test]
fn the_final_stop_counts_toward_the_fifty() {
    let numbered = |n: u32| (1..=n).map(|i| format!("${{{i}}}")).collect::<String>();
    assert_eq!(body(&numbered(49)).stops().len(), 50);
    assert_eq!(body(&format!("${{0}}{}", numbered(49))).stops().len(), 50);
    // 9 stops of 4 characters and 40 of 5 stand before the fiftieth.
    let want = E::TooMany {
        line: 1,
        column: 237,
    };
    assert_eq!(SnippetBody::parse(&numbered(50)), Err(want));
}

#[test]
fn indenting_moves_the_stops_with_their_lines() {
    let b = body("SELECT ${1:a\nb}\nFROM ${2}\n${3}");
    let i = b.indented("  ");
    assert_eq!(i.text(), "SELECT a\n  b\n  FROM \n  ");
    assert_eq!(i.stops(), [7..12, 20..20, 23..23, 23..23]);
    assert_eq!(b.indented(""), b);
}

#[test]
fn a_body_with_only_a_final_stop_starts_no_session() {
    assert!(SnippetSession::start(0, &body("EXPLAIN ")).is_none());
    assert!(SnippetSession::start(0, &body("a${0:b}")).is_none());
}

#[test]
fn edits_inside_the_stop_resize_it_and_shift_the_later_ones() {
    let mut s = session(10, "${1:ab} ${2:c}");
    assert_eq!(s.current(), 10..12);
    assert!(s.edited(12, 12, 13), "at the right edge");
    assert_eq!(s.current(), 10..13);
    assert!(s.edited(10, 10, 11), "at the left edge");
    assert_eq!(s.current(), 10..14);
    assert!(s.edited(10, 14, 11), "the whole stop replaced");
    assert_eq!(s.current(), 10..11);
    assert_eq!(s.advance(), Step::Stop(12..13));
    assert_eq!(s.back(), 10..11);
    assert_eq!(s.back(), 10..11, "back stays on the first stop");
    assert_eq!(s.advance(), Step::Stop(12..13));
    assert_eq!(s.advance(), Step::Final(13..13));
}

#[test]
fn an_edit_reaching_outside_the_stop_ends_the_session() {
    for (start, old_end, new_end) in [
        (9, 9, 10),
        (13, 13, 14),
        (11, 13, 11),
        (9, 11, 9),
        (0, 14, 4),
    ] {
        let mut s = session(10, "${1:ab} ${2:c}");
        assert!(
            !s.edited(start, old_end, new_end),
            "{start}..{old_end} to {new_end}"
        );
    }
}

#[test]
fn later_means_later_in_the_text_not_in_number_order() {
    let mut s = session(0, "${2:b} ${1:a}");
    assert_eq!(s.current(), 2..3);
    assert!(s.edited(3, 3, 4));
    assert_eq!(s.advance(), Step::Stop(0..1));
    assert!(s.edited(0, 1, 3));
    assert_eq!(s.current(), 0..3);
    assert_eq!(s.back(), 4..6);
    s.advance();
    assert_eq!(s.advance(), Step::Final(6..6));
}

#[test]
fn touching_stops_never_take_each_others_text() {
    let mut s = session(0, "${1}${2}");
    assert!(s.edited(0, 0, 1));
    assert_eq!(s.advance(), Step::Stop(1..1));
    assert!(s.edited(1, 1, 3));
    assert_eq!(s.back(), 0..1);
    s.advance();
    assert_eq!(s.advance(), Step::Final(3..3));

    let mut s = session(0, "${2}${1}");
    assert!(s.edited(0, 0, 2));
    assert_eq!(s.current(), 0..2);
    assert_eq!(
        s.advance(),
        Step::Stop(0..0),
        "the second stop is before it"
    );
    assert!(s.edited(0, 0, 1));
    assert_eq!(s.back(), 1..3);
}

#[test]
fn a_final_stop_inside_the_text_moves_with_it() {
    let mut s = session(0, "${1:a} ${0} z");
    assert!(s.edited(0, 1, 3));
    assert_eq!(s.advance(), Step::Final(4..4));
}
