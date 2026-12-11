//! The XLSX encoder: one constant-memory sheet whose cells keep their kind (number, boolean,
//! text) and are only ever written as values, so no cell becomes a formula or a link.

use std::io::Write;
use std::path::Path;

use rust_xlsxwriter::{ColNum, RowNum, Workbook, XlsxError};

use super::ExportError;
use super::text::{bare_number, cell_text};
use crate::{CellRef, ColumnInfo};

/// Rows an Excel sheet holds, the header row included.
pub(super) const SHEET_ROWS: u32 = 1_048_576;

/// Columns an Excel sheet holds.
pub(super) const SHEET_COLUMNS: usize = 16_384;

/// UTF-16 units an Excel cell holds.
const CELL_UNITS: usize = 32_767;

/// Digits a double keeps exactly; a longer number stays text so no digit is lost.
const DOUBLE_DIGITS: usize = 15;

/// One sheet being written row by row; constant memory flushes a row once the next starts.
pub(super) struct XlsxSheet {
    book: Workbook,
    /// The sheet row the next data row goes to.
    next_row: RowNum,
    /// Rows the sheet holds; lowered only by tests.
    pub(super) sheet_rows: RowNum,
    pub(super) cells_cut: u64,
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
            next_row: 0,
            sheet_rows: SHEET_ROWS,
            cells_cut: 0,
        };
        if headers {
            for (c, column) in columns.iter().enumerate() {
                sheet.text(0, c, column.name())?;
            }
            sheet.next_row = 1;
        }
        Ok(sheet)
    }

    /// Whether another row fits.
    pub(super) fn has_room(&self) -> bool {
        self.next_row < self.sheet_rows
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

    /// Writes the workbook to `out`; the sheet's temp files go with the workbook.
    pub(super) fn finish(mut self, out: impl Write + Send) -> Result<u64, ExportError> {
        self.book.save_to_writer(out).map_err(xlsx_error)?;
        Ok(self.cells_cut)
    }

    /// A boolean column's t/true/f/false is a boolean, and a number a double holds exactly is
    /// a number; everything else is text.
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
        self.book.worksheet_from_index(0).map_err(xlsx_error)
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
