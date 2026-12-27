//! Makes a lone carriage return visible in an SQL editor. A `CR` label marks each one, and code
//! behind a comment the engine ends there is coloured as code, though the editor's grammar ends
//! comments at a newline only. Neither ever changes the text.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use dbento_core::{Engine, QueryLanguage, display_sql};
use gpui_kit::component::highlighter::SyntaxHighlighter;
use gpui_kit::component::input::{
    EditorState, InlayHintProvider, Rope, TextDecoration, TextDecorationCollection,
};
use gpui_kit::component::{ActiveTheme as _, Theme};
use gpui_kit::{App, Entity, FontStyle, FontWeight, HighlightStyle, Task, WeakEntity, Window};
use lsp_types::{InlayHint, InlayHintLabel, Position};

use crate::completion::{TokKind, lex};
use crate::run_target::line_ends;

/// The most code parsed for its colours on one edit; past either cap it takes the plain one.
const PARSED_BYTES: usize = 256 * 1024;
const PARSED_RANGES: usize = 500;

/// Whether the character at `at`, a carriage return, stands alone rather than in a CRLF.
fn is_lone(text: &str, at: usize) -> bool {
    !text[at + 1..].starts_with('\n')
}

/// The code of `text` the editor's SQL grammar reads as comment: behind each `--` comment
/// `engine` ends at a lone carriage return, up to the next line feed. Always in order and
/// apart; empty for an engine that ends comments at a line feed only or speaks no SQL.
pub fn code_ranges(engine: Option<Engine>, text: &str) -> Vec<Range<usize>> {
    let Some(engine) = engine.filter(|e| {
        e.capabilities().language == QueryLanguage::Sql && line_ends(*e).contains(&'\r')
    }) else {
        return Vec::new();
    };
    if !text.match_indices('\r').any(|(at, _)| is_lone(text, at)) {
        return Vec::new();
    }
    let ends: Vec<usize> = lex(engine, text)
        .iter()
        .filter(|t| t.kind == TokKind::Comment && text[t.range.clone()].starts_with("--"))
        .map(|t| t.range.end)
        .filter(|&end| text[end..].starts_with('\r') && is_lone(text, end))
        .collect();
    ranges_behind(text, &ends, |s| s.find('\n'))
}

/// The range of code behind each of `ends`, in order. `line_feed` finds the next line feed.
fn ranges_behind(
    text: &str,
    ends: &[usize],
    mut line_feed: impl FnMut(&str) -> Option<usize>,
) -> Vec<Range<usize>> {
    // The grammar needs a fresh start behind every such comment, so one range stops where the
    // next comment ends even when no line feed lies between them.
    ends.iter()
        .enumerate()
        .map(|(ix, &end)| {
            let start = end + 1;
            // No further than the next end, so no part of the text is searched twice.
            let next = ends.get(ix + 1).map_or(text.len(), |&next| next);
            let stop = line_feed(&text[start..next]).map_or(next, |n| start + n);
            start..start + text[start..stop].trim_end_matches('\r').len()
        })
        .filter(|r| !r.is_empty())
        .collect()
}

/// Where `ranges` of `sql`, as [`code_ranges`] gives them, lie in [`display_sql`]'s text of it.
pub fn shown_ranges(sql: &str, ranges: &[Range<usize>]) -> Vec<Range<usize>> {
    // How a character is escaped depends on the two behind it, so a piece is measured with them.
    let shown_len = |piece: Range<usize>| {
        let next = &sql[piece.end..];
        let tail = next.char_indices().nth(2).map_or(next.len(), |(n, _)| n);
        display_sql(&sql[piece.start..piece.end + tail]).len() - display_sql(&next[..tail]).len()
    };
    let (mut from, mut at) = (0, 0);
    ranges
        .iter()
        .map(|r| {
            let start = at + shown_len(from..r.start);
            let end = start + shown_len(r.clone());
            (from, at) = (r.end, end);
            start..end
        })
        .collect()
}

/// The colours of `ranges` in `text`, each highlighted as SQL of its own. Every style sets
/// colour, weight and slant, so none of the comment's shows through. Past the caps the
/// code is plain, and behind the first [`PARSED_RANGES`] so are the comments between.
pub fn styled(text: &Rope, ranges: &[Range<usize>], cx: &App) -> Vec<TextDecoration> {
    let theme = cx.theme();
    let opaque = |style: HighlightStyle| HighlightStyle {
        color: style.color.or(Some(theme.foreground)),
        font_weight: style.font_weight.or(Some(FontWeight::NORMAL)),
        font_style: style.font_style.or(Some(FontStyle::Normal)),
        ..style
    };
    let plain = |range| TextDecoration::new(range, opaque(HighlightStyle::default()));
    let bytes: usize = ranges.iter().map(Range::len).sum();
    if bytes > PARSED_BYTES || ranges.len() > PARSED_RANGES {
        // One range over the rest keeps the editor's work small. It draws comments as code
        // there, never code as comment.
        let (each, rest) = ranges.split_at(ranges.len().min(PARSED_RANGES));
        let rest = rest.first().zip(rest.last()).map(|(a, b)| a.start..b.end);
        return each.iter().cloned().chain(rest).map(plain).collect();
    }
    let mut highlighter = SyntaxHighlighter::new("sql");
    let mut out = Vec::new();
    for range in ranges {
        let code = Rope::from(text.slice(range.clone()));
        highlighter.update(None, &code, None);
        // The highlighter may leave gaps between its styles, which take the plain colour.
        let mut at = range.start;
        for (piece, style) in highlighter.styles(&(0..code.len()), &*theme.highlight_theme) {
            let piece = (range.start + piece.start).max(at)..range.start + piece.end;
            if piece.is_empty() {
                continue;
            }
            if at < piece.start {
                out.push(plain(at..piece.start));
            }
            at = piece.end;
            out.push(TextDecoration::new(piece, opaque(style)));
        }
        if at < range.end {
            out.push(plain(at..range.end));
        }
    }
    out
}

/// A `CR` label at every lone carriage return of `text`, wherever it stands.
pub fn labels(text: &str) -> Vec<InlayHint> {
    let mut out = Vec::new();
    let (mut line, mut column) = (0, 0);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            (line, column) = (line + 1, 0);
            continue;
        }
        if c == '\r' && chars.peek() != Some(&'\n') {
            out.push(InlayHint {
                position: Position::new(line, column),
                label: InlayHintLabel::String("CR".to_owned()),
                kind: None,
                text_edits: None,
                tooltip: None,
                padding_left: Some(true),
                padding_right: Some(true),
                data: None,
            });
        }
        column += 1;
    }
    out
}

/// Whether `text` holds a carriage return at all, without copying it.
fn has_return(text: &Rope) -> bool {
    text.chunks().any(|chunk| chunk.contains('\r'))
}

/// Hands the editor [`labels`] as inlay hints, which it draws between the characters and
/// leaves out of the text, the selection and copies.
struct ReturnLabels;

impl InlayHintProvider for ReturnLabels {
    fn inlay_hints(
        &self,
        text: &Rope,
        _range: Range<usize>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<anyhow::Result<Vec<InlayHint>>> {
        Task::ready(Ok(if has_return(text) {
            labels(&text.to_string())
        } else {
            Vec::new()
        }))
    }
}

/// Which code an editor recolours.
pub(crate) enum Code {
    /// What [`code_ranges`] finds in the editor's own text, read as this engine reads it.
    On(Option<Engine>),
    /// These ranges of a text that never changes.
    Fixed(Vec<Range<usize>>),
}

/// The labels and colours of one editor. Clones share them.
#[derive(Clone)]
pub(crate) struct ReturnMarks {
    editor: WeakEntity<EditorState>,
    colours: TextDecorationCollection,
    code: Rc<RefCell<Code>>,
}

impl ReturnMarks {
    /// Marks `editor`, following the theme for as long as the editor lives.
    pub(crate) fn attach(editor: &Entity<EditorState>, code: Code, cx: &mut App) -> Self {
        let colours = editor.update(cx, |e, cx| {
            e.lsp_mut().inlay_hint_provider = Some(Rc::new(ReturnLabels));
            e.create_decorations_collection(Vec::new(), cx)
        });
        let marks = ReturnMarks {
            editor: editor.downgrade(),
            colours,
            code: Rc::new(RefCell::new(code)),
        };
        let themed = marks.clone();
        editor.update(cx, |_, cx| {
            cx.observe_global::<Theme>(move |_, cx| {
                // The editor is being updated here, and recolouring updates it again.
                let marks = themed.clone();
                cx.defer(move |cx| marks.refresh(cx));
            })
            .detach();
        });
        marks.refresh(cx);
        marks
    }

    /// Reads the text as `engine` from now on.
    pub(crate) fn set_engine(&self, engine: Engine, cx: &mut App) {
        self.code.replace(Code::On(Some(engine)));
        self.refresh(cx);
    }

    /// Recolours the editor's current text.
    pub(crate) fn refresh(&self, cx: &mut App) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let text = editor.read(cx).text().clone();
        let ranges = match &*self.code.borrow() {
            Code::On(engine) if has_return(&text) => code_ranges(*engine, &text.to_string()),
            Code::On(_) => Vec::new(),
            Code::Fixed(ranges) => ranges.clone(),
        };
        if ranges.is_empty() {
            if !self.ranges(cx).is_empty() {
                self.colours.clear(cx);
            }
            return;
        }
        self.colours.set(styled(&text, &ranges, cx), cx);
    }

    /// The ranges recoloured now, in pieces of one style each.
    pub(crate) fn ranges(&self, cx: &App) -> Vec<Range<usize>> {
        self.colours.get_ranges(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::ranges_behind;

    #[test]
    fn no_part_of_the_text_is_searched_twice() {
        let text = "-- c\rSELECT 1;\r".repeat(1_000);
        let ends: Vec<usize> = text.match_indices("c\r").map(|(at, _)| at + 1).collect();
        let mut searched = 0;
        let got = ranges_behind(&text, &ends, |s| {
            let found = s.find('\n');
            searched += found.unwrap_or(s.len());
            found
        });
        assert_eq!(got.len(), 1_000);
        assert!(
            searched <= text.len(),
            "searched {searched} of {}",
            text.len()
        );
    }
}
