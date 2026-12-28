//! What Format SQL rewrites: the same range a run would send, in Dbento's house style.

use std::ops::Range;

use dbento_core::{Engine, FormatOptions, format_range, format_sql};

use crate::run_target::run_range;

/// The edit Format SQL makes: the range `run_range` picks and its formatted text; None when
/// there is nothing to format, the text is already formatted, or a selection cannot be read on
/// its own (formatting half a string literal would recase its contents).
pub fn format_edit(
    engine: Engine,
    text: &str,
    selection: Range<usize>,
) -> Option<(Range<usize>, String)> {
    let range = run_range(engine, text, selection.clone())?;
    let old = &text[range.clone()];
    let options = FormatOptions::default();
    let new = if range == selection {
        format_range(engine, text, range.clone(), &options)?
    } else {
        format_sql(engine, old, &options)
    };
    (new != old).then_some((range, new))
}
