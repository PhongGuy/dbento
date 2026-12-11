mod reader {
    use crate::EditValue;
    use crate::data_import::csv::{CsvRecords, Field, field_value};
    use crate::data_import::{CsvOptions, FileFormat, NullMarker, ReadError, preview_file};

    fn opts() -> CsvOptions {
        CsvOptions::default()
    }
    fn records(input: &[u8], o: &CsvOptions) -> Result<Vec<Vec<(String, bool)>>, ReadError> {
        let mut reader = CsvRecords::new(input, o)?;
        let mut out = Vec::new();
        while let Some(record) = reader.next_record() {
            out.push(
                record?
                    .fields
                    .into_iter()
                    .map(|f| (f.text, f.quoted))
                    .collect(),
            );
        }
        Ok(out)
    }
    fn f(text: &str, quoted: bool) -> (String, bool) {
        (text.to_owned(), quoted)
    }
    fn plain(fields: &[&str]) -> Vec<(String, bool)> {
        fields.iter().map(|t| f(t, false)).collect()
    }

    #[test]
    fn records_split_quote_and_end_as_rfc_4180_says() {
        assert_eq!(
            records(b"a,b\n1,2\n", &opts()).unwrap(),
            [plain(&["a", "b"]), plain(&["1", "2"])]
        );
        assert_eq!(
            records(b"\"x,y\",\"say \"\"hi\"\"\",\"l1\r\nl2\"\r\n", &opts()).unwrap(),
            [vec![
                f("x,y", true),
                f("say \"hi\"", true),
                f("l1\r\nl2", true)
            ]]
        );
        assert_eq!(
            records(b"a,b\r\n1,2\r\n", &opts()).unwrap(),
            [plain(&["a", "b"]), plain(&["1", "2"])]
        );
        assert_eq!(
            records(b"a\rb,c\n", &opts()).unwrap(),
            [plain(&["a\rb", "c"])]
        );
        assert_eq!(
            records(b"\xef\xbb\xbfid,n\n1,2", &opts()).unwrap(),
            [plain(&["id", "n"]), plain(&["1", "2"])]
        );
        assert_eq!(
            records(b"1,,\"\"\n", &opts()).unwrap(),
            [vec![f("1", false), f("", false), f("", true)]]
        );
        assert_eq!(
            records(b"a\n\nb\n", &opts()).unwrap(),
            [plain(&["a"]), plain(&[""]), plain(&["b"])]
        );
        assert_eq!(
            records(b"a\"b,c\n", &opts()).unwrap(),
            [plain(&["a\"b", "c"])]
        );
        assert_eq!(
            records(b"\"a\"b,c\n", &opts()).unwrap(),
            [vec![f("ab", true), f("c", false)]]
        );
    }

    #[test]
    fn other_delimiter_and_quote() {
        let mut o = opts();
        (o.delimiter, o.quote) = (b';', b'\'');
        assert_eq!(
            records(b"a;'b;c'\n", &o).unwrap(),
            [vec![f("a", false), f("b;c", true)]]
        );
    }

    #[test]
    fn records_know_their_starting_line_and_errors_end_the_read() {
        let mut r = CsvRecords::new(&b"a,b\n\"x\ny\",2\nz,3\n"[..], &opts()).unwrap();
        let lines: Vec<u64> = std::iter::from_fn(|| r.next_record())
            .map(|x| x.unwrap().line)
            .collect();
        assert_eq!(lines, [1, 2, 4]);
        let mut r = CsvRecords::new(&b"a,b\n1,2\n3\n4,5\n"[..], &opts()).unwrap();
        assert!(r.next_record().unwrap().is_ok() && r.next_record().unwrap().is_ok());
        assert_eq!(
            r.next_record(),
            Some(Err(ReadError::FieldCount {
                expected: 2,
                found: 1
            }))
        );
        assert_eq!(r.line(), 3);
        assert_eq!(r.next_record(), None);
    }

    #[test]
    fn malformed_input_is_refused() {
        assert_eq!(records(b"a,\"b\n", &opts()), Err(ReadError::UnclosedQuote));
        assert_eq!(
            records(b"ab,c\n\xff,d\n", &opts()),
            Err(ReadError::InvalidUtf8 { offset: 5 })
        );
        assert_eq!(
            records(b"\xef\xbb\xbfa\n\xff\n", &opts()),
            Err(ReadError::InvalidUtf8 { offset: 5 })
        );
        let read = |input: &[u8]| {
            let mut r = CsvRecords::new(input, &opts())
                .unwrap()
                .with_record_limit(8);
            r.next_record().unwrap().map(|rec| rec.fields.len())
        };
        assert_eq!(read(b"1234,5678\n"), Ok(2));
        assert_eq!(
            read(b"12345,6789\n"),
            Err(ReadError::RecordTooLarge { limit: 8 })
        );
        for (delimiter, quote) in [(b'"', b'"'), (b'\n', b'"'), (b',', b'\r')] {
            let mut o = opts();
            (o.delimiter, o.quote) = (delimiter, quote);
            assert!(matches!(
                CsvRecords::new(&b""[..], &o),
                Err(ReadError::InvalidOptions(_))
            ));
        }
    }

    #[test]
    fn a_record_of_many_empty_fields_passes_the_limit() {
        let mut r = CsvRecords::new(&b",,,,,,,,,\n"[..], &opts())
            .unwrap()
            .with_record_limit(8);
        assert_eq!(
            r.next_record(),
            Some(Err(ReadError::RecordTooLarge { limit: 8 }))
        );
    }

    /// A source that hands out one byte per read, as a slow pipe might.
    struct OneByte<'a>(&'a [u8]);
    impl std::io::Read for OneByte<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let (Some(&byte), Some(slot)) = (self.0.first(), buf.first_mut()) else {
                return Ok(0);
            };
            *slot = byte;
            self.0 = &self.0[1..];
            Ok(1)
        }
    }

    #[test]
    fn a_bom_split_across_reads_is_still_skipped() {
        let read = |input: &'static [u8]| {
            let mut r = CsvRecords::new(OneByte(input), &opts()).unwrap();
            std::iter::from_fn(|| r.next_record())
                .map(|x| {
                    x.unwrap()
                        .fields
                        .into_iter()
                        .map(|f| f.text)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(read(b"\xef\xbb\xbfid,n\n1,2\n"), [["id", "n"], ["1", "2"]]);
        assert_eq!(read(b"ab\n"), [["ab"]]);
    }

    #[test]
    fn null_markers() {
        let v = |text: &str, quoted: bool, null: &NullMarker| {
            field_value(
                Field {
                    text: text.to_owned(),
                    quoted,
                },
                null,
            )
        };
        let marker = NullMarker::Text("\\N".to_owned());
        assert_eq!(v("", false, &NullMarker::EmptyUnquoted), None);
        assert_eq!(v("", true, &NullMarker::EmptyUnquoted).as_deref(), Some(""));
        assert_eq!(
            v("NULL", false, &NullMarker::EmptyUnquoted).as_deref(),
            Some("NULL")
        );
        assert_eq!(v("\\N", false, &marker), None);
        assert_eq!(v("\\N", true, &marker).as_deref(), Some("\\N"));
        assert_eq!(v("", false, &marker).as_deref(), Some(""));
        assert_eq!(v("", false, &NullMarker::Never).as_deref(), Some(""));
    }

    fn file(text: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.csv");
        std::fs::write(&path, text).unwrap();
        (dir, path)
    }
    fn t(s: &str) -> EditValue {
        EditValue::Text(s.to_owned())
    }

    #[test]
    fn preview_reads_the_header_and_says_whether_more_follow() {
        let (_d, path) = file("id,Name\n1,a\n2,\n3,\"\"\n");
        let csv = FileFormat::Csv(opts());
        let p = preview_file(&path, &csv, 2).unwrap();
        assert_eq!(p.columns, ["id", "Name"]);
        assert_eq!(
            p.rows,
            [vec![t("1"), t("a")], vec![t("2"), EditValue::Null]]
        );
        assert!(p.more);
        let all = preview_file(&path, &csv, usize::MAX).unwrap();
        assert_eq!((all.rows.len(), all.more), (3, false));
        assert_eq!(all.rows[2], [t("3"), t("")]);
    }

    #[test]
    fn preview_without_a_header_and_of_short_files() {
        let (_d, path) = file("1,a\n");
        let mut o = opts();
        o.header = false;
        let p = preview_file(&path, &FileFormat::Csv(o), 20).unwrap();
        assert_eq!(
            (p.columns, p.rows),
            (
                vec!["column1".to_owned(), "column2".to_owned()],
                vec![vec![t("1"), t("a")]]
            )
        );
        for (text, width) in [("id,n\n", 2), ("", 0)] {
            let (_d, path) = file(text);
            let p = preview_file(&path, &FileFormat::Csv(opts()), 20).unwrap();
            assert_eq!((p.columns.len(), p.rows.len(), p.more), (width, 0, false));
        }
        let missing = std::path::Path::new("/nonexistent/dbento/in.csv");
        assert!(matches!(
            preview_file(missing, &FileFormat::Csv(opts()), 20),
            Err(ReadError::Io(_))
        ));
    }
}
