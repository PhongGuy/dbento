//! The XLSX encoder: constant-memory sheets, a new one opened each time the last fills, whose
//! cells keep their kind (number, boolean, text) and are only ever written as values, so no
//! cell becomes a formula or a link.

use std::io::Write;
use std::path::Path;

use rust_xlsxwriter::{ColNum, Format, RowNum, Workbook, XlsxError};

use super::ExportError;
use super::excel_date::{DateKind, date_kind, excel_date};
use super::text::{bare_number, cell_text};
use crate::{CellRef, ColumnInfo};

/// Rows an Excel sheet holds, the header row included.
pub(super) const SHEET_ROWS: u32 = 1_048_576;

/// Sheets a workbook takes before the export stops: each holds an open temp file until the
/// save, so the count stays far below the process's file limit.
pub(super) const BOOK_SHEETS: u32 = 256;

/// Columns an Excel sheet holds.
pub(super) const SHEET_COLUMNS: usize = 16_384;

/// UTF-16 units an Excel cell holds.
const CELL_UNITS: usize = 32_767;

/// Digits a double keeps exactly; a longer number stays text so no digit is lost.
const DOUBLE_DIGITS: usize = 15;

/// The workbook being written row by row into its last sheet; constant memory flushes a row
/// once the next starts.
pub(super) struct XlsxSheet {
    book: Workbook,
    /// The index of the sheet rows go to.
    sheet: usize,
    /// The sheet row the next data row goes to.
    next_row: RowNum,
    /// Rows a sheet holds; lowered only by tests.
    pub(super) sheet_rows: RowNum,
    /// Sheets the workbook takes; lowered only by tests.
    pub(super) max_sheets: u32,
    /// Whether each sheet starts with the header row.
    headers: bool,
    /// Number formats for typed date cells, made once for the whole workbook.
    formats: DateFormats,
    pub(super) cells_cut: u64,
}

/// A date cell's number format by kind, with a millisecond variant for times that carry them.
struct DateFormats {
    date: Format,
    time: Format,
    time_ms: Format,
    stamp: Format,
    stamp_ms: Format,
}

impl DateFormats {
    fn new() -> Self {
        let format = |code: &str| Format::new().set_num_format(code);
        Self {
            date: format("yyyy-mm-dd"),
            time: format("hh:mm:ss"),
            time_ms: format("hh:mm:ss.000"),
            stamp: format("yyyy-mm-dd hh:mm:ss"),
            stamp_ms: format("yyyy-mm-dd hh:mm:ss.000"),
        }
    }

    fn of(&self, kind: DateKind, millis: bool) -> &Format {
        match (kind, millis) {
            (DateKind::Date, _) => &self.date,
            (DateKind::Time, false) => &self.time,
            (DateKind::Time, true) => &self.time_ms,
            (DateKind::Stamp, false) => &self.stamp,
            (DateKind::Stamp, true) => &self.stamp_ms,
        }
    }
}

impl XlsxSheet {
    /// A sheet for `columns`, its header row written when `headers` asks, its temp files in
    /// `temp_dir` or the system's. More columns than a sheet holds is refused here.
    pub(super) fn new(
        columns: &[ColumnInfo],
        headers: bool,
        temp_dir: Option<&Path>,
    ) -> Result<Self, ExportError> {
        if columns.len() > SHEET_COLUMNS {
            return Err(ExportError::TooManyColumns {
                columns: columns.len(),
            });
        }
        // The temp folder must be set before the sheet exists, since the sheet opens its file.
        let mut book = Workbook::new();
        if let Some(dir) = temp_dir {
            book.set_tempdir(dir).map_err(xlsx_error)?;
        }
        book.use_zip_large_file(true);
        book.add_worksheet_with_constant_memory()
            .map_err(xlsx_error)?;
        let mut sheet = Self {
            book,
            sheet: 0,
            next_row: 0,
            sheet_rows: SHEET_ROWS,
            max_sheets: BOOK_SHEETS,
            headers,
            formats: DateFormats::new(),
            cells_cut: 0,
        };
        sheet.header(columns)?;
        Ok(sheet)
    }

    /// Whether another row fits, opening the next sheet (its header first) when the current
    /// one is full. A sheet opens only for a row, so an exactly full sheet leaves no empty one.
    pub(super) fn make_room(&mut self, columns: &[ColumnInfo]) -> Result<bool, ExportError> {
        if self.next_row < self.sheet_rows {
            return Ok(true);
        }
        if self.sheets() >= self.max_sheets {
            return Ok(false);
        }
        self.book
            .add_worksheet_with_constant_memory()
            .map_err(xlsx_error)?;
        self.sheet += 1;
        self.next_row = 0;
        self.header(columns)?;
        Ok(self.next_row < self.sheet_rows)
    }

    /// Sheets the workbook holds so far.
    fn sheets(&self) -> u32 {
        u32::try_from(self.sheet + 1).unwrap_or(u32::MAX)
    }

    /// Writes the header row on the current sheet when the export asks for one.
    fn header(&mut self, columns: &[ColumnInfo]) -> Result<(), ExportError> {
        if self.headers {
            for (c, column) in columns.iter().enumerate() {
                self.text(0, c, column.name())?;
            }
            self.next_row = 1;
        }
        Ok(())
    }

    /// Writes one row of exactly one cell per column; NULL leaves its cell empty.
    pub(super) fn row(
        &mut self,
        columns: &[ColumnInfo],
        cells: &[CellRef<'_>],
        numbers: &[bool],
    ) -> Result<(), ExportError> {
        let row = self.next_row;
        for (c, (column, cell)) in columns.iter().zip(cells).enumerate() {
            match *cell {
                CellRef::Null => {}
                CellRef::Bytes(_) => self.text(row, c, &cell_text(*cell))?,
                CellRef::Text(text) => {
                    let stored_number = numbers.get(c).copied().unwrap_or(false);
                    self.value(row, c, text, column, stored_number)?;
                }
            }
        }
        self.next_row += 1;
        Ok(())
    }

    /// Writes the workbook to `out` and returns the cells cut and the sheets written; the
    /// sheets' temp files go with the workbook.
    pub(super) fn finish(mut self, out: impl Write + Send) -> Result<(u64, u32), ExportError> {
        let sheets = self.sheets();
        self.book.save_to_writer(out).map_err(xlsx_error)?;
        Ok((self.cells_cut, sheets))
    }

    /// A boolean column's t/true/f/false is a boolean, a date column's value Excel holds
    /// exactly is a formatted date, and a number a double holds exactly is a number;
    /// everything else is text.
    fn value(
        &mut self,
        row: RowNum,
        c: usize,
        text: &str,
        column: &ColumnInfo,
        stored_number: bool,
    ) -> Result<(), ExportError> {
        let type_name = column.type_name();
        if type_name.eq_ignore_ascii_case("bool") || type_name.eq_ignore_ascii_case("boolean") {
            let flag = match text {
                "t" | "true" => Some(true),
                "f" | "false" => Some(false),
                _ => None,
            };
            if let Some(flag) = flag {
                self.sheet()?
                    .write_boolean(row, col_num(c), flag)
                    .map_err(xlsx_error)?;
                return Ok(());
            }
        }
        // A stored number in a date column (SQLite's epoch seconds) stays the number it is.
        if !stored_number
            && let Some(kind) = date_kind(type_name, column.pg_type_oid())
            && let Some(date) = excel_date(text, kind)
        {
            let format = self.formats.of(kind, date.millis);
            self.book
                .worksheet_from_index(self.sheet)
                .map_err(xlsx_error)?
                .write_datetime_with_format(row, col_num(c), &date.cell, format)
                .map_err(xlsx_error)?;
            return Ok(());
        }
        if bare_number(text, type_name, column.pg_type_oid(), stored_number)
            && significant_digits(text) <= DOUBLE_DIGITS
            && let Ok(number) = text.parse::<f64>()
            && number.is_finite()
        {
            self.sheet()?
                .write_number(row, col_num(c), number)
                .map_err(xlsx_error)?;
            return Ok(());
        }
        self.text(row, c, text)
    }

    /// Writes `text` as a string cell, cut to what a cell holds and counted when cut.
    fn text(&mut self, row: RowNum, c: usize, text: &str) -> Result<(), ExportError> {
        let text = match cut_to_cell(text) {
            Some(cut) => {
                self.cells_cut += 1;
                cut
            }
            None => text,
        };
        self.sheet()?
            .write_string(row, col_num(c), text)
            .map_err(xlsx_error)?;
        Ok(())
    }

    fn sheet(&mut self) -> Result<&mut rust_xlsxwriter::Worksheet, ExportError> {
        self.book
            .worksheet_from_index(self.sheet)
            .map_err(xlsx_error)
    }
}

/// A column index as the crate takes it; `XlsxSheet::new` refused any wider sheet.
fn col_num(c: usize) -> ColNum {
    ColNum::try_from(c).unwrap_or(ColNum::MAX)
}

fn xlsx_error(e: XlsxError) -> ExportError {
    ExportError::Xlsx {
        message: e.to_string(),
    }
}

/// Digits a decimal string carries once sign, point, exponent and leading zeros are gone.
fn significant_digits(text: &str) -> usize {
    let mantissa = text.split(['e', 'E']).next().unwrap_or(text);
    mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .skip_while(|b| *b == b'0')
        .count()
}

/// `text` cut to the most whole characters inside Excel's 32,767 UTF-16 units; None when it fits.
fn cut_to_cell(text: &str) -> Option<&str> {
    let mut units = 0;
    for (at, c) in text.char_indices() {
        units += c.len_utf16();
        if units > CELL_UNITS {
            return Some(&text[..at]);
        }
    }
    None
}
