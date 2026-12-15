mod reader {
    use crate::EditValue;
    use crate::data_import::csv::{CsvRecords, Field, field_value};
    use crate::data_import::{
        CsvOptions, FileFormat, NullMarker, PreviewError, ReadError, preview_file,
    };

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
            Err(PreviewError::File(ReadError::Io(_)))
        ));
    }
}

mod mapping {
    use crate::data_import::{ColumnMapping, MapError, Preview};
    use crate::{ColumnMeta, EditColumn, EditTarget, Engine, RelationRef};

    pub(super) fn col(name: &str, ty: &str, insertable: bool) -> EditColumn {
        EditColumn::new(
            ColumnMeta::new(name, ty, true, None, None),
            ty.to_owned(),
            insertable,
        )
    }
    pub(super) fn target(engine: Engine, cols: Vec<EditColumn>) -> EditTarget {
        EditTarget::new(
            RelationRef::new("s", "t"),
            engine,
            cols,
            vec![],
            vec![],
            false,
        )
    }
    fn lite() -> EditTarget {
        target(
            Engine::Sqlite,
            vec![
                col("id", "INTEGER", true),
                col("Name", "TEXT", true),
                col("g", "INT", false),
                col("pic", "BLOB", true),
                col("raw", "", true),
            ],
        )
    }
    fn preview(columns: &[&str]) -> Preview {
        Preview {
            columns: columns.iter().map(|c| (*c).to_owned()).collect(),
            rows: vec![],
            more: false,
        }
    }
    fn map(p: &[(usize, &str)]) -> ColumnMapping {
        ColumnMapping::new(p.iter().map(|(i, c)| (*i, (*c).to_owned())).collect())
    }
    fn pairs(m: &ColumnMapping) -> Vec<(usize, &str)> {
        m.pairs().iter().map(|(i, c)| (*i, c.as_str())).collect()
    }

    #[test]
    fn by_name_ignores_case_maps_each_column_once_and_keeps_what_check_refuses() {
        assert_eq!(
            pairs(&ColumnMapping::by_name(
                &preview(&["ID", "name", "other", "g"]),
                &lite()
            )),
            [(0, "id"), (1, "Name"), (3, "g")]
        );
        let twice = ColumnMapping::by_name(&preview(&["id", "ID"]), &lite());
        assert_eq!(pairs(&twice), [(0, "id")]);
        assert_eq!(twice.check(&lite(), 2), Ok(()));
    }

    #[test]
    fn by_name_prefers_the_column_whose_case_matches_exactly() {
        let t = target(
            Engine::Postgres,
            vec![col("name", "text", true), col("Name", "text", true)],
        );
        assert_eq!(
            pairs(&ColumnMapping::by_name(&preview(&["Name"]), &t)),
            [(0, "Name")]
        );
        assert_eq!(
            pairs(&ColumnMapping::by_name(&preview(&["NAME", "Name"]), &t)),
            [(0, "name"), (1, "Name")]
        );
    }

    #[test]
    fn by_position_skips_columns_an_import_cannot_fill() {
        let m = ColumnMapping::by_position(
            &preview(&["column1", "column2", "column3", "column4"]),
            &lite(),
        );
        assert_eq!(pairs(&m), [(0, "id"), (1, "Name"), (2, "pic"), (3, "raw")]);
        assert_eq!(m.check(&lite(), 4), Ok(()));
    }

    #[test]
    fn check_refuses_each_bad_mapping() {
        let t = lite();
        let s = |c: &str| c.to_owned();
        assert_eq!(map(&[]).check(&t, 2), Err(MapError::Empty));
        assert_eq!(
            map(&[(2, "id")]).check(&t, 2),
            Err(MapError::NoSuchFileColumn { index: 2 })
        );
        assert_eq!(
            map(&[(0, "name")]).check(&t, 2),
            Err(MapError::UnknownColumn { column: s("name") })
        );
        assert_eq!(
            map(&[(0, "id"), (1, "id")]).check(&t, 2),
            Err(MapError::DuplicateTarget { column: s("id") })
        );
        assert_eq!(
            map(&[(0, "g")]).check(&t, 2),
            Err(MapError::NotWritable { column: s("g") })
        );
        assert_eq!(map(&[(0, "pic")]).check(&t, 2), Ok(()), "a blob takes hex");
        assert_eq!(map(&[(0, "raw"), (0, "id")]).check(&t, 1), Ok(()));
        let pg = target(Engine::Postgres, vec![col_of("b", "pg_catalog.bytea")]);
        assert_eq!(map(&[(0, "b")]).check(&pg, 1), Ok(()));
        let my = target(
            Engine::Mysql,
            vec![col_of("b", "varbinary(4)"), col_of("v", "varchar(4)")],
        );
        assert_eq!(
            map(&[(0, "b")]).check(&my, 1),
            Ok(()),
            "varbinary takes hex"
        );
        assert_eq!(map(&[(0, "v")]).check(&my, 1), Ok(()));
        assert_eq!(
            MapError::NoSuchFileColumn { index: 2 }.to_string(),
            "the file has no column 3"
        );
    }
    fn col_of(name: &str, ty: &str) -> EditColumn {
        col(name, ty, true)
    }
}

mod insert {
    use super::mapping::{col, target};
    use crate::data_import::insert::{column_named, insert_rows, row_error, rows_per_batch};
    use crate::rowedit::Param;
    use crate::{EditTarget, Engine, RelationRef};

    fn t(s: &str) -> Option<String> {
        Some(s.to_owned())
    }
    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|c| (*c).to_owned()).collect()
    }
    fn text(s: &str) -> Param {
        Param::Text(s.to_owned())
    }

    #[test]
    fn each_engine_binds_its_own_way() {
        let pg = EditTarget::new(
            RelationRef::new("app", "My T"),
            Engine::Postgres,
            vec![
                col("id", "pg_catalog.int4", true),
                col("v", "pg_catalog.\"varchar\"", true),
            ],
            vec![],
            vec![],
            false,
        );
        let ins = insert_rows(
            &pg,
            &names(&["id", "v"]),
            &[vec![t("1"), t("a")], vec![t("2"), None]],
        );
        assert_eq!(
            ins.sql,
            "INSERT INTO app.\"My T\" (id, v) VALUES ($1::text::pg_catalog.int4, \
            $2::text::pg_catalog.\"varchar\"), ($3::text::pg_catalog.int4, NULL::pg_catalog.\"varchar\")"
        );
        assert_eq!(ins.params, [text("1"), text("a"), text("2")]);
        let lite = EditTarget::new(
            RelationRef::new("main", "t"),
            Engine::Sqlite,
            vec![col("id", "INTEGER", true), col("name", "TEXT", true)],
            vec![],
            vec![],
            false,
        );
        let ins = insert_rows(
            &lite,
            &names(&["id", "name"]),
            &[vec![t("1"), t("a")], vec![None, t("b")]],
        );
        assert_eq!(
            ins.sql,
            "INSERT INTO main.t (id, name) VALUES (?1, ?2), (NULL, ?3)"
        );
        assert_eq!(ins.params, [text("1"), text("a"), text("b")]);
        let my = target(
            Engine::Mysql,
            vec![col("id", "int", true), col("v", "varchar(3)", true)],
        );
        let ins = insert_rows(&my, &names(&["id", "v"]), &[vec![t("1"), None]]);
        assert_eq!(
            (ins.sql.as_str(), ins.params),
            (
                "INSERT INTO `s`.`t` (`id`, `v`) VALUES (?, NULL)",
                vec![text("1")]
            )
        );
    }

    #[test]
    fn binary_columns_decode_their_hex_in_sql() {
        let lite = target(
            Engine::Sqlite,
            vec![col("id", "INTEGER", true), col("pic", "BLOB", true)],
        );
        let ins = insert_rows(&lite, &names(&["id", "pic"]), &[vec![t("1"), t("00ff")]]);
        assert_eq!(ins.sql, "INSERT INTO s.t (id, pic) VALUES (?1, unhex(?2))");
        assert_eq!(ins.params, [text("1"), text("00ff")]);
        let my = target(
            Engine::Mysql,
            vec![col("b", "varbinary(4)", true), col("v", "varchar(4)", true)],
        );
        let ins = insert_rows(
            &my,
            &names(&["b", "v"]),
            &[vec![t("0a"), t("x")], vec![None, None]],
        );
        assert_eq!(
            ins.sql,
            "INSERT INTO `s`.`t` (`b`, `v`) VALUES (UNHEX(?), ?), (NULL, NULL)"
        );
        assert_eq!(ins.params, [text("0a"), text("x")]);
    }

    #[test]
    fn batches_stay_under_each_parameter_limit() {
        assert_eq!(rows_per_batch(Engine::Postgres, 2), 500);
        assert_eq!(rows_per_batch(Engine::Postgres, 200), 327);
        assert_eq!(rows_per_batch(Engine::Sqlite, 200), 163);
        assert_eq!(rows_per_batch(Engine::Mysql, 1000), 65);
        assert_eq!(rows_per_batch(Engine::Sqlite, 40_000), 1);
    }

    #[test]
    fn value_refusals_are_replayed_and_others_are_not() {
        for (engine, code, state, replay) in [
            (Engine::Postgres, "22P02", None, true),
            (Engine::Postgres, "23505", None, true),
            (Engine::Postgres, "55000", None, false),
            (Engine::Postgres, "42809", None, false),
            (Engine::Sqlite, "1555", None, true),
            (Engine::Sqlite, "3091", None, true),
            (Engine::Sqlite, "20", None, true),
            (Engine::Sqlite, "1", None, false),
            (Engine::Mysql, "1062", Some("23000"), true),
            (Engine::Mysql, "1406", Some("22001"), true),
            (Engine::Mysql, "1366", Some("HY000"), true),
            (Engine::Mysql, "1393", Some("HY000"), false),
        ] {
            assert_eq!(row_error(engine, code, state), replay, "{engine:?} {code}");
        }
    }

    #[test]
    fn the_column_a_message_names() {
        let cols = names(&["id", "n", "abc"]);
        for (message, want) in [
            (
                "null value in column \"n\" of relation \"t\" violates not-null constraint",
                Some("n"),
            ),
            (
                "Incorrect integer value: 'abc' for column 'n' at row 1",
                Some("n"),
            ),
            (
                "Incorrect integer value: 'abc' for column `db`.`t`.`n` at row 1",
                Some("n"),
            ),
            ("cannot store TEXT value in INTEGER column t.n", Some("n")),
            ("UNIQUE constraint failed: t.id", Some("id")),
            (
                "duplicate key value violates unique constraint \"t_pkey\"",
                None,
            ),
            ("Duplicate entry '1' for key 't.PRIMARY'", None),
            ("NOT NULL constraint failed: t.nn", None),
        ] {
            assert_eq!(
                column_named(message, "t", &cols).as_deref(),
                want,
                "{message}"
            );
        }
    }
}

mod progress {
    use crate::data_import::{ImportError, ImportProgress};

    #[test]
    fn finish_after_a_cancel_reports_it() {
        let p = ImportProgress::new();
        p.cancel();
        assert!(matches!(
            p.finish(3),
            Err(ImportError::Cancelled { sent: 3 })
        ));
        let q = ImportProgress::new();
        q.clone().add(2);
        assert!(q.finish(q.sent()).is_ok());
        q.clone().cancel();
        assert!(
            q.cancelled(),
            "clones share the state; a late cancel lands on nothing"
        );
    }
}

mod reader_end {
    use tokio::sync::mpsc;

    use crate::data_import::run::{Msg, next_message};
    use crate::data_import::{ImportError, ReadError};

    #[tokio::test]
    async fn a_reader_that_stops_without_done_is_an_error() {
        let (tx, mut rx) = mpsc::channel(2);
        let chunk = Msg::Chunk {
            first: 1,
            rows: vec![vec![None]],
        };
        assert!(tx.send(chunk).await.is_ok(), "the channel is open");
        drop(tx);
        let got = next_message(&mut rx).await;
        assert!(
            matches!(got, Ok(Msg::Chunk { first: 1, .. })),
            "the chunk arrives"
        );
        let got = next_message(&mut rx).await;
        assert!(
            matches!(got, Err(ImportError::File(ReadError::Io(_)))),
            "a closed channel without Done is not the end of the file"
        );
    }

    #[tokio::test]
    async fn done_ends_the_file() {
        let (tx, mut rx) = mpsc::channel(2);
        assert!(tx.send(Msg::Done).await.is_ok(), "the channel is open");
        drop(tx);
        assert!(
            matches!(next_message(&mut rx).await, Ok(Msg::Done)),
            "Done is the end"
        );
    }
}

mod statement_check {
    use crate::data_import::run::statement_refusal;

    fn rows(levels: &[(&str, &str)]) -> Vec<(String, String)> {
        levels
            .iter()
            .map(|(l, m)| ((*l).to_owned(), (*m).to_owned()))
            .collect()
    }

    #[test]
    fn notes_alone_pass() {
        let notes = rows(&[("Note", "Data truncated for column 'a' at row 1")]);
        assert_eq!(statement_refusal(2, 2, &notes), None, "a Note is ignored");
    }

    #[test]
    fn warning_and_error_rows_refuse_with_their_messages() {
        let shown = rows(&[
            ("Note", "ignored"),
            ("Warning", "soft warning"),
            ("Error", "hard error"),
        ]);
        assert_eq!(
            statement_refusal(2, 2, &shown).as_deref(),
            Some("soft warning; hard error"),
            "Warning and Error rows refuse, Notes stay out of the message"
        );
    }

    #[test]
    fn a_short_row_count_refuses() {
        assert_eq!(
            statement_refusal(1, 2, &[]).as_deref(),
            Some("1 rows were inserted, expected 2"),
            "fewer rows than sent is a refusal"
        );
    }
}

mod decode {
    use std::io::Read;
    use std::path::PathBuf;

    use crate::EditValue;
    use crate::data_import::decode::{open_reader, read_error};
    use crate::data_import::{
        CsvOptions, FileFormat, PreviewError, ReadError, TextEncoding, preview_file,
    };

    pub(super) fn enc(label: &str) -> TextEncoding {
        TextEncoding::from_label(label).unwrap()
    }
    /// A source that hands out at most `size` bytes per read.
    struct Chunks {
        data: Vec<u8>,
        at: usize,
        size: usize,
    }
    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.size.min(buf.len()).min(self.data.len() - self.at);
            buf[..n].copy_from_slice(&self.data[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }
    /// All of `input` decoded under `encoding` from `size`-byte reads, and where the text starts.
    fn decode(
        input: &[u8],
        encoding: TextEncoding,
        size: usize,
    ) -> Result<(String, u64), ReadError> {
        let source = Chunks {
            data: input.to_vec(),
            at: 0,
            size,
        };
        let text = open_reader(source, encoding)?;
        let (mut reader, start) = (text.reader, text.start);
        let mut out = Vec::new();
        reader.read_to_end(&mut out).map_err(read_error)?;
        Ok((String::from_utf8(out).unwrap(), start))
    }
    fn ok(text: &str, start: u64) -> Result<(String, u64), ReadError> {
        Ok((text.to_owned(), start))
    }
    /// `text` as UTF-16 with its byte order mark.
    pub(super) fn utf16(text: &str, little: bool) -> Vec<u8> {
        let mut out = if little {
            vec![0xff, 0xfe]
        } else {
            vec![0xfe, 0xff]
        };
        for unit in text.encode_utf16() {
            out.extend(if little {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        out
    }
    pub(super) fn file_named(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }
    fn t(s: &str) -> EditValue {
        EditValue::Text(s.to_owned())
    }
    fn csv(encoding: TextEncoding) -> FileFormat {
        FileFormat::Csv(CsvOptions {
            encoding,
            ..CsvOptions::default()
        })
    }

    #[test]
    fn the_byte_order_mark_rules() {
        let auto = TextEncoding::auto();
        let (le, be) = (utf16("id", true), utf16("id", false));
        assert_eq!(decode(&le, auto, 4096), ok("id", 2));
        assert_eq!(decode(&be, auto, 4096), ok("id", 2));
        assert_eq!(decode(b"\xef\xbb\xbfid", auto, 1), ok("id", 3));
        assert_eq!(decode(b"id", auto, 4096), ok("id", 0));
        assert_eq!(decode(b"", auto, 4096), ok("", 0));
        assert_eq!(decode(&le, enc("utf-16le"), 1), ok("id", 2));
        assert_eq!(decode(b"\xef\xbb\xbfid", enc("utf-8"), 4096), ok("id", 3));
        assert_eq!(
            decode(&le, enc("windows-1252"), 4096),
            Err(ReadError::BomMismatch {
                bom: "UTF-16LE",
                chosen: "Windows-1252 (Latin-1)"
            })
        );
        assert_eq!(
            decode(&be, enc("utf-16le"), 4096),
            Err(ReadError::BomMismatch {
                bom: "UTF-16BE",
                chosen: "UTF-16LE"
            })
        );
        assert_eq!(decode(b"i\0d\0", enc("utf-16le"), 4096), ok("id", 0));
        assert_eq!(
            decode(b"caf\xe9", enc("windows-1252"), 4096),
            ok("caf\u{e9}", 0)
        );
        assert_eq!(decode(b"\xff\xfe", enc("utf-16le"), 1), ok("", 2));
    }

    #[test]
    fn a_malformed_sequence_is_placed_exactly_however_the_reads_split_it() {
        // "Ab", a lone high surrogate, then "c": the bad unit starts at byte 6, after the mark.
        let lone = b"\xff\xfeA\0b\0\0\xd8c\0";
        for size in [1, 2, 3, 7, 4096] {
            assert_eq!(
                decode(lone, TextEncoding::auto(), size),
                Err(ReadError::InvalidEncoding {
                    encoding: "UTF-16LE",
                    offset: 6
                }),
                "reads of {size}"
            );
        }
        assert_eq!(
            decode(b"\xff\xfeA\0b\0c", TextEncoding::auto(), 4096),
            Err(ReadError::InvalidEncoding {
                encoding: "UTF-16LE",
                offset: 6
            }),
            "an odd byte at the end"
        );
        assert_eq!(
            decode(b"ab\x81", enc("shift_jis"), 1),
            Err(ReadError::InvalidEncoding {
                encoding: "Shift_JIS",
                offset: 2
            }),
            "a lead byte at the end"
        );
        // The opener's three-byte head is the decoder's first read and the next covers bytes
        // 3..8195, so prefix 8194 puts the lead byte last in that read and the trail in the next.
        for prefix in 8186..=8198 {
            let mut long = vec![b'a'; prefix];
            long.extend(b"\x81 cd");
            assert_eq!(
                decode(&long, enc("shift_jis"), usize::MAX),
                Err(ReadError::InvalidEncoding {
                    encoding: "Shift_JIS",
                    offset: prefix as u64
                }),
                "prefix {prefix}"
            );
        }
        // Each 0x80 decodes to three bytes, so the output outgrows one buffer.
        assert_eq!(
            decode(&[0x80; 3000], enc("windows-1252"), 4096),
            ok(&"\u{20ac}".repeat(3000), 0)
        );
    }

    #[test]
    fn csv_reads_in_the_chosen_encoding() {
        let (_d, path) = file_named("in.csv", b"id,name\n1,caf\xe9\n");
        assert_eq!(
            preview_file(&path, &csv(TextEncoding::auto()), 20),
            Err(PreviewError::Read {
                record: 1,
                line: 2,
                error: ReadError::InvalidUtf8 { offset: 13 }
            })
        );
        let p = preview_file(&path, &csv(enc("windows-1252")), 20).unwrap();
        assert_eq!(p.rows, [vec![t("1"), t("caf\u{e9}")]]);
        for little in [true, false] {
            let (_d, path) = file_named("in.csv", &utf16("id,name\r\n1,\u{e9}\r\n", little));
            let p = preview_file(&path, &csv(TextEncoding::auto()), 20).unwrap();
            assert_eq!(p.columns, ["id", "name"]);
            assert_eq!(p.rows, [vec![t("1"), t("\u{e9}")]]);
            assert!(matches!(
                preview_file(&path, &csv(enc("windows-1252")), 20),
                Err(PreviewError::File(ReadError::BomMismatch { .. }))
            ));
        }
    }

    #[test]
    fn a_leading_feff_after_a_decoded_mark_is_text() {
        let (_d, path) = file_named("in.csv", &utf16("\u{feff}a,b\n1,2\n", true));
        let p = preview_file(&path, &csv(TextEncoding::auto()), 20).unwrap();
        assert_eq!(
            p.columns,
            ["\u{feff}a", "b"],
            "only the first mark is a byte order mark"
        );
    }

    #[test]
    fn csv_errors_keep_their_file_offsets() {
        let (_d, path) = file_named("in.csv", b"\xef\xbb\xbfa\n\xff\n");
        assert_eq!(
            preview_file(&path, &csv(TextEncoding::auto()), 20),
            Err(PreviewError::Read {
                record: 1,
                line: 2,
                error: ReadError::InvalidUtf8 { offset: 5 }
            })
        );
        let (_d, path) = file_named("in.csv", b"\xff\xfea\0\n\0\0\xd8\n\0");
        assert_eq!(
            preview_file(&path, &csv(TextEncoding::auto()), 20),
            Err(PreviewError::Read {
                record: 1,
                line: 2,
                error: ReadError::InvalidEncoding {
                    encoding: "UTF-16LE",
                    offset: 6
                }
            })
        );
    }

    #[test]
    fn encodings_by_label_and_the_common_list() {
        assert_eq!(TextEncoding::default(), TextEncoding::auto());
        assert_eq!(TextEncoding::auto().name(), "Auto (BOM, else UTF-8)");
        assert_eq!(enc("ISO-8859-1"), enc("windows-1252"));
        assert_eq!(enc("latin1").name(), "Windows-1252 (Latin-1)");
        assert_eq!(enc("utf-16").name(), "UTF-16LE");
        assert_eq!(
            TextEncoding::from_label("iso-2022-kr"),
            None,
            "the replacement encoding is refused"
        );
        assert_eq!(TextEncoding::from_label("klingon"), None);
        let names: Vec<&str> = TextEncoding::common()
            .iter()
            .map(TextEncoding::name)
            .collect();
        assert_eq!(
            names,
            [
                "Auto (BOM, else UTF-8)",
                "UTF-8",
                "UTF-16LE",
                "UTF-16BE",
                "Windows-1250",
                "Windows-1251",
                "Windows-1252 (Latin-1)",
                "ISO-8859-2",
                "ISO-8859-15",
                "KOI8-R",
                "Shift_JIS",
                "GB18030",
                "EUC-KR",
                "Big5",
            ]
        );
        assert_eq!(
            ReadError::InvalidEncoding {
                encoding: "UTF-16LE",
                offset: 6
            }
            .to_string(),
            "the file is not valid UTF-16LE at byte 6"
        );
        assert_eq!(
            ReadError::BomMismatch {
                bom: "UTF-16LE",
                chosen: "Shift_JIS"
            }
            .to_string(),
            "the file starts with a UTF-16LE byte order mark, but Shift_JIS is chosen"
        );
    }
}

mod json_split {
    use proptest::prelude::*;
    use serde_json::{Value, json};

    use crate::data_import::ReadError;
    use crate::data_import::json::Elements;

    fn elements(input: &[u8]) -> Result<Vec<(u64, u64, String)>, ReadError> {
        let mut e = Elements::new(input, 0);
        let mut out = Vec::new();
        while let Some(x) = e.next_element() {
            let x = x?;
            out.push((x.line, x.offset, String::from_utf8(x.bytes).unwrap()));
        }
        Ok(out)
    }
    fn bad(message: &str) -> Result<Vec<(u64, u64, String)>, ReadError> {
        Err(ReadError::InvalidJson {
            message: message.to_owned(),
        })
    }

    #[test]
    fn elements_end_only_outside_strings_and_nesting() {
        let got = elements(b"[{\"a\":\"x],\\\"y\"},\n [1,[2]], 3]").unwrap();
        let want: [(u64, u64, &str); 3] = [
            (1, 1, "{\"a\":\"x],\\\"y\"}"),
            (2, 18, "[1,[2]]"),
            (2, 27, "3"),
        ];
        assert_eq!(got, want.map(|(l, o, s)| (l, o, s.to_owned())));
        assert!(elements(b" [ ] \n").unwrap().is_empty());
    }

    #[test]
    fn malformed_arrays_are_refused() {
        for input in [&b""[..], &b"{\"a\": 1}"[..], &b"  1"[..]] {
            assert_eq!(elements(input), Err(ReadError::NotAnArray));
        }
        assert_eq!(elements(b"[1,,2]"), bad("expected a value"));
        assert_eq!(elements(b"[1,]"), bad("expected a value"));
        assert_eq!(elements(b"[1, 2"), bad("the array is not closed"));
        assert_eq!(elements(b"[\"a]"), bad("the array is not closed"));
        assert_eq!(elements(b"[1] x"), bad("text follows the end of the array"));
        let mut e = Elements::new(&b"[1234,12345]"[..], 0).with_record_limit(4);
        assert_eq!(e.next_element().unwrap().unwrap().bytes, b"1234");
        assert_eq!(
            e.next_element(),
            Some(Err(ReadError::RecordTooLarge { limit: 4 }))
        );
        assert_eq!(e.next_element(), None, "an error ends the read");
    }

    #[test]
    fn nesting_is_capped_at_128() {
        let nested = |n: usize| format!("[{}{}]", "[".repeat(n), "]".repeat(n));
        assert_eq!(elements(nested(128).as_bytes()).unwrap().len(), 1);
        assert_eq!(
            elements(nested(129).as_bytes()),
            bad("the record nests deeper than 128 levels")
        );
    }

    fn value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(|n| json!(n)),
            ".*".prop_map(Value::String),
        ];
        leaf.prop_recursive(4, 32, 6, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
                prop::collection::vec((".*", inner), 0..6)
                    .prop_map(|kv| Value::Object(kv.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn the_splitter_cuts_each_element_back_out(
            items in prop::collection::vec(value(), 0..8),
            pretty in any::<bool>(),
        ) {
            let array = Value::Array(items.clone());
            let text = if pretty { serde_json::to_string_pretty(&array) } else { serde_json::to_string(&array) }.unwrap();
            let got = elements(text.as_bytes()).unwrap();
            prop_assert_eq!(got.len(), items.len());
            for ((line, offset, bytes), item) in got.iter().zip(&items) {
                prop_assert_eq!(&serde_json::from_str::<Value>(bytes).unwrap(), item);
                prop_assert!(text[*offset as usize..].starts_with(bytes.as_str()));
                prop_assert_eq!(*line, 1 + text[..*offset as usize].matches('\n').count() as u64);
            }
        }
    }
}

mod json_records {
    use crate::data_import::json::JsonRecords;
    use crate::data_import::{Cell, JsonLayout, ReadError};

    type Got = Result<Vec<(u64, Vec<(String, Cell)>)>, ReadError>;
    fn records(input: &[u8], layout: JsonLayout) -> Got {
        let mut r = JsonRecords::new(input, layout, 0);
        let mut out = Vec::new();
        while let Some(x) = r.next_record() {
            let x = x?;
            out.push((x.line, x.entries));
        }
        Ok(out)
    }
    fn text(s: &str) -> Cell {
        Cell::Text(s.to_owned())
    }
    fn kv(k: &str, c: Cell) -> (String, Cell) {
        (k.to_owned(), c)
    }

    #[test]
    fn values_become_cells_and_keep_their_source_text() {
        let got = records(
            br#"[{"s": "a\"b\u00e9", "n": 12345678901234567890.123456789, "e": 1E400, "z": null, "t": true, "f": false, "o": {"x": [1, 2]}, "a": [ ]}]"#,
            JsonLayout::Array,
        );
        let entries = vec![
            kv("s", text("a\"b\u{e9}")),
            kv("n", text("12345678901234567890.123456789")),
            kv("e", text("1E400")),
            kv("z", Cell::Null),
            kv("t", Cell::Bool(true)),
            kv("f", Cell::Bool(false)),
            kv("o", text("{\"x\": [1, 2]}")),
            kv("a", text("[ ]")),
        ];
        assert_eq!(got, Ok(vec![(1, entries)]));
    }

    #[test]
    fn json_lines_skip_blank_lines_trim_cr_and_count_lines() {
        let got = records(
            b"{\"id\": 1}\r\n\r\n   \n{\"id\": 2}\n{\"id\": 3}",
            JsonLayout::Lines,
        );
        let id = |n: &str| vec![kv("id", text(n))];
        assert_eq!(got, Ok(vec![(1, id("1")), (4, id("2")), (5, id("3"))]));
    }

    #[test]
    fn each_record_must_be_one_object_with_unique_keys() {
        for (line, found) in [
            ("[1]", "array"),
            ("\"x\"", "string"),
            ("-2", "number"),
            ("true", "boolean"),
            ("null", "null"),
        ] {
            assert_eq!(
                records(line.as_bytes(), JsonLayout::Lines),
                Err(ReadError::NotAnObject { found }),
                "{line}"
            );
        }
        assert_eq!(
            records(b"[{\"a\": 1}, 2]", JsonLayout::Array),
            Err(ReadError::NotAnObject { found: "number" })
        );
        assert_eq!(
            records(br#"{"a": 1, "\u0061": 2}"#, JsonLayout::Lines),
            Err(ReadError::DuplicateKey { key: "a".into() })
        );
        let many = |n: usize| {
            let keys: Vec<String> = (0..n).map(|i| format!("\"k{i}\": 1")).collect();
            format!("{{{}}}", keys.join(", "))
        };
        assert!(records(many(4096).as_bytes(), JsonLayout::Lines).is_ok());
        assert_eq!(
            records(many(4097).as_bytes(), JsonLayout::Lines),
            Err(ReadError::TooManyKeys { limit: 4096 })
        );
    }

    #[test]
    fn a_malformed_non_object_is_bad_json_not_a_wrong_type() {
        for line in ["nul", "tru", "fals", "\"x", "[1", "-", "true false"] {
            let got = records(line.as_bytes(), JsonLayout::Lines);
            assert!(
                matches!(got, Err(ReadError::InvalidJson { .. })),
                "{line}: {got:?}"
            );
        }
    }

    #[test]
    fn bad_json_names_its_line_and_ends_the_read() {
        let mut r = JsonRecords::new(&b"{\"a\": 1}\n\n{\"a\":\n"[..], JsonLayout::Lines, 0);
        assert!(r.next_record().unwrap().is_ok());
        let Some(Err(ReadError::InvalidJson { message })) = r.next_record() else {
            panic!("expected bad JSON")
        };
        assert!(message.starts_with("EOF while parsing"), "{message}");
        assert_eq!(r.line(), 3);
        assert_eq!(r.next_record(), None);
        let Err(ReadError::InvalidJson { message }) = records(b"{\"a\": 1} x", JsonLayout::Lines)
        else {
            panic!()
        };
        assert!(message.starts_with("trailing characters"), "{message}");
    }

    #[test]
    fn invalid_utf8_and_size_and_depth_are_refused_with_offsets() {
        assert_eq!(
            records(b"{\"a\":1}\n{\"a\":\"\xff\"}\n", JsonLayout::Lines),
            Err(ReadError::InvalidUtf8 { offset: 14 })
        );
        assert_eq!(
            records(b"[{\"a\":\"\xff\"}]", JsonLayout::Array),
            Err(ReadError::InvalidUtf8 { offset: 7 })
        );
        let mut r = JsonRecords::new(&b"{\"a\":\"\xff\"}"[..], JsonLayout::Lines, 3);
        assert_eq!(
            r.next_record(),
            Some(Err(ReadError::InvalidUtf8 { offset: 9 })),
            "offsets count from start"
        );
        let mut r = JsonRecords::new(&b"{\"a\":1}\n{\"a\":123}\n"[..], JsonLayout::Lines, 0)
            .with_record_limit(8);
        assert!(r.next_record().unwrap().is_ok());
        assert_eq!(
            r.next_record(),
            Some(Err(ReadError::RecordTooLarge { limit: 8 }))
        );
        let deep = |n: usize| format!("{{\"a\": {}{}}}", "[".repeat(n), "]".repeat(n));
        assert!(records(deep(127).as_bytes(), JsonLayout::Lines).is_ok());
        assert_eq!(
            records(deep(128).as_bytes(), JsonLayout::Lines),
            Err(ReadError::InvalidJson {
                message: "the record nests deeper than 128 levels".into()
            })
        );
    }
}

mod json_keys {
    use std::path::Path;

    use super::decode::{file_named, utf16};
    use super::mapping::col;
    use crate::data_import::json::{KeyIndex, numeric_bool};
    use crate::data_import::{
        Cell, CsvOptions, ExtraKey, FileFormat, JsonLayout, JsonOptions, MissingKey, PreviewError,
        ReadError, guess_format, json_layout, preview_file,
    };
    use crate::{EditValue, Engine};

    fn json(layout: JsonLayout) -> FileFormat {
        FileFormat::Json(JsonOptions {
            layout,
            ..JsonOptions::default()
        })
    }
    fn t(s: &str) -> EditValue {
        EditValue::Text(s.to_owned())
    }
    fn lines(records: &[String]) -> Vec<u8> {
        records.join("\n").into_bytes()
    }

    #[test]
    fn preview_takes_the_union_of_keys_in_first_seen_order() {
        let (_d, path) = file_named(
            "in.jsonl",
            b"{\"id\":1,\"name\":\"a\"}\n{\"name\":\"b\",\"extra\":true}\n{\"id\":3}\n",
        );
        let p = preview_file(&path, &json(JsonLayout::Lines), 2).unwrap();
        assert_eq!(p.columns, ["id", "name", "extra"]);
        assert_eq!(
            p.rows,
            [
                vec![t("1"), t("a"), EditValue::Null],
                vec![EditValue::Null, t("b"), t("true")]
            ]
        );
        assert!(p.more);
        let mut late: Vec<String> = (1..=30).map(|i| format!("{{\"id\":{i}}}")).collect();
        late[24] = "{\"id\":25,\"late\":1}".into();
        let (_d, path) = file_named("in.jsonl", &lines(&late));
        let p = preview_file(&path, &json(JsonLayout::Lines), 20).unwrap();
        assert_eq!(
            (p.columns.len(), p.rows.len(), p.rows[0].len(), p.more),
            (2, 20, 2, true)
        );
        let mut past: Vec<String> = (1..=1001).map(|i| format!("{{\"id\":{i}}}")).collect();
        past[1000] = "{\"id\":1001,\"late\":1}".into();
        let (_d, path) = file_named("in.jsonl", &lines(&past));
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Lines), 20)
                .unwrap()
                .columns,
            ["id"]
        );
    }

    #[test]
    fn the_preview_refuses_too_many_keys_and_bad_records() {
        let wide = |records: usize, keys: usize| {
            let all: Vec<String> = (0..records)
                .map(|r| {
                    let k: Vec<String> = (0..keys)
                        .map(|i| format!("\"k{}\": 1", r * keys + i))
                        .collect();
                    format!("{{{}}}", k.join(","))
                })
                .collect();
            lines(&all)
        };
        let (_d, path) = file_named("in.jsonl", &wide(4, 1024));
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Lines), 20)
                .unwrap()
                .columns
                .len(),
            4096
        );
        let (_d, path) = file_named("in.jsonl", &wide(5, 1000));
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Lines), 20),
            Err(PreviewError::File(ReadError::TooManyKeys { limit: 4096 }))
        );
        let (_d, path) = file_named("in.jsonl", b"{\"a\":1}\n[1]\n");
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Lines), 20),
            Err(PreviewError::Read {
                record: 2,
                line: 2,
                error: ReadError::NotAnObject { found: "array" }
            })
        );
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Array), 20),
            Err(PreviewError::File(ReadError::NotAnArray))
        );
        // Key discovery reads past the shown rows, so a bad record there still fails the preview.
        let mut late: Vec<String> = (1..=30).map(|i| format!("{{\"id\":{i}}}")).collect();
        late[24] = "[1]".into();
        let (_d, path) = file_named("in.jsonl", &lines(&late));
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Lines), 20),
            Err(PreviewError::Read {
                record: 25,
                line: 25,
                error: ReadError::NotAnObject { found: "array" }
            })
        );
        let (_d, path) = file_named("in.json", &utf16("[{\"id\": 1}]", true));
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Array), 20)
                .unwrap()
                .columns,
            ["id"]
        );
        let (_d, path) = file_named("in.jsonl", b"{\"name\": \"caf\xe9\"}\n");
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Lines), 20),
            Err(PreviewError::Read {
                record: 1,
                line: 1,
                error: ReadError::InvalidUtf8 { offset: 13 }
            })
        );
        let latin = FileFormat::Json(JsonOptions {
            layout: JsonLayout::Lines,
            encoding: super::decode::enc("windows-1252"),
            ..JsonOptions::default()
        });
        assert_eq!(
            preview_file(&path, &latin, 20).unwrap().rows,
            [vec![t("caf\u{e9}")]]
        );
    }

    #[test]
    fn guess_format_reads_extensions_and_the_first_character() {
        let csv = FileFormat::Csv(CsvOptions::default());
        let cases: Vec<(&str, Vec<u8>, FileFormat)> = vec![
            ("in.csv", b"[1]".to_vec(), csv.clone()),
            ("noext", b"".to_vec(), csv.clone()),
            ("in.jsonl", b"[{}]".to_vec(), json(JsonLayout::Lines)),
            ("IN.NDJSON", b"".to_vec(), json(JsonLayout::Lines)),
            (
                "in.json",
                b" \n [{\"a\":1}]".to_vec(),
                json(JsonLayout::Array),
            ),
            ("in.json", b"{\"a\":1}\n".to_vec(), json(JsonLayout::Lines)),
            (
                "in.json",
                b"\xef\xbb\xbf [".to_vec(),
                json(JsonLayout::Array),
            ),
            ("in.json", utf16("\n[", true), json(JsonLayout::Array)),
            ("in.json", b"".to_vec(), json(JsonLayout::Lines)),
        ];
        for (name, bytes, want) in cases {
            let (_d, path) = file_named(name, &bytes);
            assert_eq!(guess_format(&path), want, "{name} {bytes:?}");
        }
        assert_eq!(
            guess_format(Path::new("/nonexistent/dbento/in.json")),
            json(JsonLayout::Lines)
        );
    }

    #[test]
    fn json_layout_reads_the_first_character_whatever_the_name() {
        for (name, bytes, want) in [
            ("data.txt", &b" [{}]"[..], JsonLayout::Array),
            ("data.txt", &b"{}\n"[..], JsonLayout::Lines),
            ("in.json", &b"{}\n"[..], JsonLayout::Lines),
        ] {
            let (_d, path) = file_named(name, bytes);
            assert_eq!(json_layout(&path), want, "{name} {bytes:?}");
        }
    }

    fn cols(n: &[&str]) -> Vec<String> {
        n.iter().map(|c| (*c).to_owned()).collect()
    }
    fn kv(k: &str, v: &str) -> (String, Cell) {
        (k.to_owned(), Cell::Text(v.to_owned()))
    }
    fn tx(s: &str) -> Cell {
        Cell::Text(s.to_owned())
    }

    #[test]
    fn key_index_checks_mapped_columns_only() {
        let c = cols(&["id", "name", "note"]);
        let strict = KeyIndex::new(&c, &[0, 1], MissingKey::Error, ExtraKey::Error);
        assert_eq!(
            strict.row(vec![kv("name", "a"), kv("id", "1")]),
            Ok(vec![tx("1"), tx("a"), Cell::Null]),
            "note is skipped"
        );
        assert_eq!(
            strict.row(vec![kv("id", "1"), kv("name", "a"), kv("note", "n")]),
            Ok(vec![tx("1"), tx("a"), tx("n")])
        );
        assert_eq!(
            strict.row(vec![kv("id", "1")]),
            Err(ReadError::MissingKey { key: "name".into() })
        );
        assert_eq!(
            strict.row(vec![kv("id", "1"), kv("name", "a"), kv("x", "9")]),
            Err(ReadError::UnexpectedKey { key: "x".into() })
        );
        let lenient = KeyIndex::new(&c, &[0, 1], MissingKey::Null, ExtraKey::Ignore);
        assert_eq!(
            lenient.row(vec![kv("x", "9"), kv("id", "1")]),
            Ok(vec![tx("1"), Cell::Null, Cell::Null])
        );
        assert_eq!(
            ReadError::UnexpectedKey { key: "x".into() }.to_string(),
            "the key \"x\" is not among the columns found in the file's first records"
        );
        assert_eq!(
            ReadError::MissingKey { key: "n".into() }.to_string(),
            "the record has no key \"n\""
        );
    }

    #[test]
    fn bools_are_numbers_only_where_the_column_needs_them() {
        for (engine, ty, want) in [
            (Engine::Postgres, "pg_catalog.int4", false),
            (Engine::Mysql, "tinyint(1)", true),
            (Engine::Mysql, "int", true),
            (Engine::Mysql, "bigint unsigned", true),
            (Engine::Mysql, "decimal(8,2)", true),
            (Engine::Mysql, "varchar(5)", false),
            (Engine::Mysql, "enum('true','false')", false),
            (Engine::Sqlite, "INTEGER", true),
            (Engine::Sqlite, "BOOLEAN", true),
            (Engine::Sqlite, "NUMERIC", true),
            (Engine::Sqlite, "FLOATING POINT", true),
            (Engine::Sqlite, "REAL", false),
            (Engine::Sqlite, "", false),
            (Engine::Sqlite, "ANY", false),
        ] {
            assert_eq!(
                numeric_bool(engine, &col("c", ty, true)),
                want,
                "{engine:?} {ty}"
            );
        }
    }

    #[test]
    fn invalid_json_names_the_fault_without_serde_positions() {
        let (_d, path) = file_named("in.jsonl", b"{\"a\":1}\n{\"a\": 1,}\n");
        assert_eq!(
            preview_file(&path, &json(JsonLayout::Lines), 20),
            Err(PreviewError::Read {
                record: 2,
                line: 2,
                error: ReadError::InvalidJson {
                    message: "trailing comma".into()
                }
            })
        );
    }
}

mod json_run {
    use crate::data_import::run::{Fill, mapped};
    use crate::data_import::{Cell, ReadError};

    fn s(t: &str) -> Option<String> {
        Some(t.to_owned())
    }
    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("c{i}")).collect()
    }

    #[test]
    fn a_bool_follows_each_target_column() {
        let cells = vec![Cell::Text("1".into()), Cell::Bool(true), Cell::Null];
        let fills = [Fill::NumericBool, Fill::Text, Fill::Text, Fill::Text];
        assert_eq!(
            mapped(cells, &[1, 0, 1, 2], &fills, &names(4)),
            Ok(vec![s("1"), s("1"), s("true"), None])
        );
        assert_eq!(
            mapped(
                vec![Cell::Bool(false)],
                &[0],
                &[Fill::NumericBool],
                &names(1)
            ),
            Ok(vec![s("0")])
        );
    }

    #[test]
    fn a_binary_column_takes_the_hex_digits_after_the_prefix() {
        for (text, digits) in [
            ("\\x00ff", "00ff"),
            ("\\xDEADbeef", "DEADbeef"),
            ("\\x", ""),
        ] {
            assert_eq!(
                mapped(
                    vec![Cell::Text(text.into())],
                    &[0],
                    &[Fill::Binary],
                    &names(1)
                ),
                Ok(vec![s(digits)]),
                "{text}"
            );
        }
        assert_eq!(
            mapped(vec![Cell::Null], &[0], &[Fill::Binary], &names(1)),
            Ok(vec![None]),
            "NULL stays NULL"
        );
    }

    #[test]
    fn a_binary_column_refuses_anything_but_prefixed_hex() {
        let bad = |cell: Cell| {
            mapped(
                vec![Cell::Text("1".into()), cell],
                &[0, 1],
                &[Fill::Text, Fill::Binary],
                &["id".to_owned(), "pic".to_owned()],
            )
        };
        let want = Err(ReadError::InvalidHex {
            column: "pic".into(),
        });
        for text in [
            "00ff", "\\X00", "\\x0", "\\xzz", "\\x 00", "\\x00 ", "x00", "", "\\xé0", "\\xéé",
            "12.5",
        ] {
            assert_eq!(bad(Cell::Text(text.into())), want, "{text:?}");
        }
        assert_eq!(bad(Cell::Bool(true)), want, "a JSON bool");
        assert_eq!(
            ReadError::InvalidHex {
                column: "pic".into()
            }
            .to_string(),
            "column \"pic\" is binary and takes \\x followed by hex digits"
        );
    }
}

mod preview_location {
    use super::decode::file_named;
    use crate::data_import::{
        CsvOptions, FileFormat, JsonLayout, JsonOptions, PreviewError, ReadError, preview_file,
    };

    fn csv() -> FileFormat {
        FileFormat::Csv(CsvOptions::default())
    }
    fn json(layout: JsonLayout) -> FileFormat {
        FileFormat::Json(JsonOptions {
            layout,
            ..JsonOptions::default()
        })
    }
    fn preview(bytes: &[u8], format: &FileFormat) -> Result<(), PreviewError> {
        let (_d, path) = file_named("in.data", bytes);
        preview_file(&path, format, 20).map(|_| ())
    }

    #[test]
    fn a_bad_csv_record_names_its_record_and_line() {
        assert_eq!(
            preview(b"id,name\n1,a\n2,b,c\n", &csv()),
            Err(PreviewError::Read {
                record: 2,
                line: 3,
                error: ReadError::FieldCount {
                    expected: 2,
                    found: 3
                }
            })
        );
    }

    #[test]
    fn a_multi_line_field_moves_the_next_record_down() {
        assert!(
            matches!(
                preview(b"id,name\n1,\"a\nb\nc\"\n2,x,y\n", &csv()),
                Err(PreviewError::Read {
                    record: 2,
                    line: 5,
                    ..
                })
            ),
            "record 1 spans lines 2 to 4"
        );
    }

    #[test]
    fn an_unclosed_quote_names_the_line_its_record_starts_on() {
        assert_eq!(
            preview(b"id,name\n1,a\n2,\"b\nc\n", &csv()),
            Err(PreviewError::Read {
                record: 2,
                line: 3,
                error: ReadError::UnclosedQuote
            })
        );
    }

    #[test]
    fn a_bad_header_is_not_a_record() {
        assert_eq!(
            preview(b"\"id,name\n1,2\n", &csv()),
            Err(PreviewError::Header {
                line: 1,
                error: ReadError::UnclosedQuote
            })
        );
    }

    #[test]
    fn json_lines_count_blank_lines_but_not_as_records() {
        assert!(
            matches!(
                preview(b"{\"a\":1}\n\n{\"a\":}\n", &json(JsonLayout::Lines)),
                Err(PreviewError::Read {
                    record: 2,
                    line: 3,
                    error: ReadError::InvalidJson { .. }
                })
            ),
            "the blank line 2 is no record"
        );
    }

    #[test]
    fn a_json_array_element_names_its_place_and_first_line() {
        let text = b"[\n{\"a\":1},\n{\"a\":2},\n\n\n\n{\"a\":}\n]\n";
        assert!(
            matches!(
                preview(text, &json(JsonLayout::Array)),
                Err(PreviewError::Read {
                    record: 3,
                    line: 7,
                    error: ReadError::InvalidJson { .. }
                })
            ),
            "element 3 starts on line 7"
        );
    }

    #[test]
    fn whole_file_json_faults_name_no_record() {
        assert_eq!(
            preview(b"{\"a\":1}\n", &json(JsonLayout::Array)),
            Err(PreviewError::File(ReadError::NotAnArray))
        );
        let keys: Vec<String> = (0..4097).map(|i| format!("\"k{i}\":1")).collect();
        let wide = format!("{{{}}}\n", keys.join(","));
        assert_eq!(
            preview(wide.as_bytes(), &json(JsonLayout::Lines)),
            Err(PreviewError::File(ReadError::TooManyKeys { limit: 4096 }))
        );
    }

    #[test]
    fn each_variant_reads_like_the_import_run() {
        let cases = [
            (
                PreviewError::File(ReadError::NotAnArray),
                "the file is not a JSON array; choose JSON Lines for one object per line",
            ),
            (
                PreviewError::Header {
                    line: 1,
                    error: ReadError::UnclosedQuote,
                },
                "the header (line 1): a quoted field is not closed before the end of the file",
            ),
            (
                PreviewError::Read {
                    record: 2,
                    line: 3,
                    error: ReadError::FieldCount {
                        expected: 2,
                        found: 3,
                    },
                },
                "record 2 (line 3): record has 3 fields, expected 2",
            ),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text, "{error:?}");
        }
    }
}
