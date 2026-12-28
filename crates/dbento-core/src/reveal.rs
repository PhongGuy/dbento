//! Showing SQL so that every character in it is visible to the person approving it.
//!
//! Display only: the SQL that runs, is stored or is hashed is never changed by this module.

use std::fmt::Write as _;

use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

/// Whether `c` is hidden or can disguise text: controls other than tab and LF (a CR counts),
/// format characters, spaces other than U+0020, line and paragraph separators, private-use and
/// unassigned code points, and the letters, marks and symbols that draw nothing: every
/// default-ignorable code point, and the blank ones Unicode does not list as ignorable (the blank
/// braille pattern, the Khitan filler, the null notehead, the Egyptian blanks).
pub fn is_hidden_sql_char(c: char) -> bool {
    let hidden_category = match c.general_category() {
        GeneralCategory::Control => !matches!(c, '\t' | '\n'),
        GeneralCategory::SpaceSeparator => c != ' ',
        GeneralCategory::Format
        | GeneralCategory::LineSeparator
        | GeneralCategory::ParagraphSeparator
        | GeneralCategory::PrivateUse
        | GeneralCategory::Unassigned => true,
        GeneralCategory::UppercaseLetter
        | GeneralCategory::LowercaseLetter
        | GeneralCategory::TitlecaseLetter
        | GeneralCategory::ModifierLetter
        | GeneralCategory::OtherLetter
        | GeneralCategory::NonspacingMark
        | GeneralCategory::SpacingMark
        | GeneralCategory::EnclosingMark
        | GeneralCategory::DecimalNumber
        | GeneralCategory::LetterNumber
        | GeneralCategory::OtherNumber
        | GeneralCategory::ConnectorPunctuation
        | GeneralCategory::DashPunctuation
        | GeneralCategory::OpenPunctuation
        | GeneralCategory::ClosePunctuation
        | GeneralCategory::InitialPunctuation
        | GeneralCategory::FinalPunctuation
        | GeneralCategory::OtherPunctuation
        | GeneralCategory::MathSymbol
        | GeneralCategory::CurrencySymbol
        | GeneralCategory::ModifierSymbol
        | GeneralCategory::OtherSymbol
        | GeneralCategory::Surrogate => false,
    };
    // Letters, marks and symbols that draw nothing, which their category alone would let through.
    hidden_category
        || matches!(
            c,
            '\u{FE00}'..='\u{FE0F}'
                | '\u{E0100}'..='\u{E01EF}'
                | '\u{034F}'
                | '\u{115F}'
                | '\u{1160}'
                | '\u{3164}'
                | '\u{FFA0}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180B}'..='\u{180D}'
                | '\u{180F}'
                | '\u{2800}'
                | '\u{16FE4}'
                | '\u{1D159}'
                | '\u{13441}'..='\u{13442}'
        )
}

/// `sql` safe to show: each hidden character (see [`is_hidden_sql_char`]) as `\u{hex}`, except a
/// CR that ends a CRLF line break. A run of backslashes directly before `u{` or before a
/// character shown as an escape is doubled, so no two different SQL texts ever show alike.
pub fn display_sql(sql: &str) -> String {
    let mut shown = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        if c == '\\' {
            // Take the whole backslash run at once: only a run that leads into `u{` or into an
            // escape could be misread, so only that run is doubled.
            let tail = rest.trim_start_matches('\\');
            let run = &rest[..rest.len() - tail.len()];
            shown.push_str(run);
            let escape_next = tail
                .chars()
                .next()
                .is_some_and(|n| is_escaped(n, &tail[n.len_utf8()..]));
            if tail.starts_with("u{") || escape_next {
                shown.push_str(run);
            }
            rest = tail;
            continue;
        }
        let after = &rest[c.len_utf8()..];
        if is_escaped(c, after) {
            let _ = write!(shown, "\\u{{{:x}}}", u32::from(c));
        } else {
            shown.push(c);
        }
        rest = after;
    }
    shown
}

/// Whether [`display_sql`] would escape at least one character of `sql`.
pub fn has_hidden_sql_chars(sql: &str) -> bool {
    sql.char_indices()
        .any(|(at, c)| is_escaped(c, &sql[at + c.len_utf8()..]))
}

/// Whether `c`, followed by the text `after`, is shown as an escape; a CR before LF is a line break.
fn is_escaped(c: char, after: &str) -> bool {
    is_hidden_sql_char(c) && !(c == '\r' && after.starts_with('\n'))
}

#[cfg(test)]
mod tests {
    use super::{display_sql, has_hidden_sql_chars, is_hidden_sql_char};

    /// Asserts that `c` inside SQL shows as the escape `\u{hex}`.
    fn assert_escaped(c: char) {
        let sql = format!("a{c}b");
        let want = format!("a\\u{{{:x}}}b", u32::from(c));
        assert_eq!(
            display_sql(&sql),
            want,
            "U+{:04X} must be escaped",
            u32::from(c)
        );
        assert!(
            has_hidden_sql_chars(&sql),
            "U+{:04X} must count as hidden",
            u32::from(c)
        );
    }

    #[test]
    fn bidi_overrides_and_embeddings_are_escaped() {
        assert_eq!(
            display_sql("SELECT 1\u{202E}--"),
            "SELECT 1\\u{202e}--",
            "RLO shows as its escape"
        );
        for c in ['\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}'] {
            assert_escaped(c);
        }
    }

    #[test]
    fn isolates_and_direction_marks_are_escaped() {
        for c in ['\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}'] {
            assert_escaped(c);
        }
        for c in ['\u{200E}', '\u{200F}', '\u{061C}'] {
            assert_escaped(c);
        }
    }

    #[test]
    fn zero_width_and_format_characters_are_escaped() {
        for c in [
            '\u{200B}', '\u{200C}', '\u{200D}', '\u{2060}', '\u{2064}', '\u{FEFF}', '\u{00AD}',
        ] {
            assert_escaped(c);
        }
    }

    #[test]
    fn tag_characters_are_escaped() {
        assert_eq!(
            display_sql("\u{E0041}"),
            "\\u{e0041}",
            "a tag character shows as its escape"
        );
    }

    #[test]
    fn unusual_spaces_and_separators_are_escaped() {
        assert_eq!(display_sql("\u{A0}"), "\\u{a0}", "NBSP shows as its escape");
        for c in [
            '\u{3000}', '\u{2002}', '\u{202F}', '\u{205F}', '\u{2028}', '\u{2029}',
        ] {
            assert_escaped(c);
        }
    }

    #[test]
    fn lone_carriage_return_is_escaped_but_crlf_is_kept() {
        assert_eq!(
            display_sql("a\rb"),
            "a\\u{d}b",
            "a lone CR mid-text is escaped"
        );
        assert_eq!(
            display_sql("a\r"),
            "a\\u{d}",
            "a trailing lone CR is escaped"
        );
        assert_eq!(display_sql("a\r\nb"), "a\r\nb", "CRLF stays a line break");
    }

    #[test]
    fn c0_c1_and_delete_controls_are_escaped() {
        for c in ['\u{0000}', '\u{001B}', '\u{007F}', '\u{0085}', '\u{009B}'] {
            assert_escaped(c);
        }
    }

    #[test]
    fn private_use_and_unassigned_code_points_are_escaped() {
        for c in ['\u{E000}', '\u{F0000}', '\u{0378}', '\u{FFFF}'] {
            assert_escaped(c);
        }
    }

    #[test]
    fn invisible_letters_and_marks_are_escaped() {
        for c in [
            '\u{FE0F}',
            '\u{E0100}',
            '\u{034F}',
            '\u{3164}',
            '\u{115F}',
            '\u{1160}',
            '\u{FFA0}',
            '\u{2800}',
        ] {
            assert_escaped(c);
        }
    }

    #[test]
    fn tab_and_line_feed_are_kept() {
        assert_eq!(
            display_sql("a\tb\nc"),
            "a\tb\nc",
            "tab and LF stay as they are"
        );
    }

    #[test]
    fn ordinary_non_ascii_is_unchanged() {
        let text = "café ñ Ünïcödé 日本語 한국어 😀 🎉";
        assert_eq!(
            display_sql(text),
            text,
            "accents, CJK and emoji stay as they are"
        );
        assert!(
            !has_hidden_sql_chars(text),
            "ordinary non-ASCII is not hidden"
        );
    }

    #[test]
    fn backslashes_before_an_escape_shape_are_doubled() {
        assert_eq!(
            display_sql(r"x\u{202e}y"),
            r"x\\u{202e}y",
            "a typed escape cannot pass for a real one"
        );
        assert_eq!(
            display_sql(r"x\\u{1}"),
            r"x\\\\u{1}",
            "every backslash in the run is doubled"
        );
        assert_eq!(
            display_sql(r"E'\n'"),
            r"E'\n'",
            "string escapes stay as they are"
        );
        assert_eq!(
            display_sql(r"a\b"),
            r"a\b",
            "a lone backslash stays as it is"
        );
        assert_eq!(
            display_sql(r"a\u"),
            r"a\u",
            "a backslash-u without a brace stays"
        );
    }

    #[test]
    fn a_backslash_before_a_hidden_character_differs_from_a_typed_escape() {
        let before_hidden = display_sql("\\\u{202E}");
        assert_eq!(
            before_hidden, "\\\\\\u{202e}",
            "the backslash run is doubled before the escape"
        );
        assert_ne!(
            before_hidden,
            display_sql(r"\u{202e}"),
            "a real hidden character never shows like a typed escape"
        );
        assert_eq!(
            display_sql("\\\r\n"),
            "\\\r\n",
            "a CR that starts a line break does not double the run"
        );
    }

    #[test]
    fn hidden_detection_matches_what_display_escapes() {
        assert!(has_hidden_sql_chars("SELECT 1\u{202E}--"), "RLO is hidden");
        assert!(!has_hidden_sql_chars("SELECT 1"), "plain SQL is not hidden");
        assert!(
            !has_hidden_sql_chars("SELECT 1;\r\nSELECT 2"),
            "CRLF is not hidden"
        );
        assert!(
            !has_hidden_sql_chars(r"x\u{202e}y"),
            "a doubled backslash is not a hidden character"
        );
    }

    #[test]
    fn visible_characters_are_not_hidden() {
        for c in [' ', '\t', '\n', 'a', 'é', '日'] {
            assert!(!is_hidden_sql_char(c), "{c:?} is visible");
        }
        assert!(is_hidden_sql_char('\r'), "CR on its own counts as hidden");
    }

    /// Every `Default_Ignorable_Code_Point` range of Unicode 16.0.0, inclusive, neighbours merged.
    /// Taken from the consortium's DerivedCoreProperties.txt.
    const DEFAULT_IGNORABLE: [(u32, u32); 17] = [
        (0x00AD, 0x00AD),
        (0x034F, 0x034F),
        (0x061C, 0x061C),
        (0x115F, 0x1160),
        (0x17B4, 0x17B5),
        (0x180B, 0x180F),
        (0x200B, 0x200F),
        (0x202A, 0x202E),
        (0x2060, 0x206F),
        (0x3164, 0x3164),
        (0xFE00, 0xFE0F),
        (0xFEFF, 0xFEFF),
        (0xFFA0, 0xFFA0),
        (0xFFF0, 0xFFF8),
        (0x1BCA0, 0x1BCA3),
        (0x1D173, 0x1D17A),
        (0xE0000, 0xE0FFF),
    ];

    /// How many code points the official list holds, so a row lost from the table shows.
    const DEFAULT_IGNORABLE_TOTAL: usize = 4174;

    #[test]
    fn every_default_ignorable_character_is_hidden() {
        let points: Vec<u32> = DEFAULT_IGNORABLE
            .iter()
            .flat_map(|&(first, last)| first..=last)
            .collect();
        assert_eq!(
            points.len(),
            DEFAULT_IGNORABLE_TOTAL,
            "the table must hold the whole official list"
        );
        // Collect every miss before failing, so one run names the whole gap.
        let missed: Vec<String> = points
            .into_iter()
            .filter(|&point| {
                let c = char::from_u32(point).expect("no surrogate is default-ignorable");
                !is_hidden_sql_char(c)
                    || display_sql(&format!("a{c}b")) != format!("a\\u{{{point:x}}}b")
            })
            .map(|point| format!("U+{point:04X}"))
            .collect();
        assert!(missed.is_empty(), "shown as nothing: {}", missed.join(", "));
    }

    #[test]
    fn the_table_is_for_the_unicode_version_in_use() {
        assert_eq!(
            unicode_properties::UNICODE_VERSION,
            (16, 0, 0),
            "regenerate DEFAULT_IGNORABLE and its total from the Default_Ignorable_Code_Point \
             lines of DerivedCoreProperties.txt of the new Unicode version"
        );
    }

    // Unicode does not list these as ignorable, yet a font draws them as empty space or nothing.
    #[test]
    fn khitan_small_script_filler_is_escaped() {
        assert_escaped('\u{16FE4}');
    }

    #[test]
    fn musical_null_notehead_is_escaped() {
        assert_escaped('\u{1D159}');
    }

    #[test]
    fn egyptian_full_blank_is_escaped() {
        assert_escaped('\u{13441}');
    }

    #[test]
    fn egyptian_half_blank_is_escaped() {
        assert_escaped('\u{13442}');
    }

    #[test]
    fn ordinary_khmer_and_mongolian_text_is_unchanged() {
        // The last word of each line holds the visible neighbours of the hidden code points.
        for text in [
            "ភាសាខ្មែរ \u{17B3}\u{1780}\u{17B6}",
            "ᠮᠣᠩᠭᠣᠯ ᠪᠢᠴᠢᠭ \u{180A}\u{1810}",
        ] {
            assert_eq!(display_sql(text), text, "visible letters and signs stay");
            assert!(!has_hidden_sql_chars(text), "{text} holds nothing hidden");
        }
    }
}
