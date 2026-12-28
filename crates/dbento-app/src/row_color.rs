//! How a folder's or connection's colour tag is drawn: its mark, and on its rows the muted fill,
//! the guides over it and the ring that keeps a selected row visible among tinted ones.

use dbento_core::Color;
use gpui_kit::component::Theme;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{App, Div, Hsla, Styled as _, div, px};

use crate::sidebar::tag_color;

// The strongest tint every text colour still reads on in both themes.
const TINT: f32 = 0.12;
const GUIDE: f32 = 0.12;
const DROP: f32 = 0.20;
// How far a name moves from its tag towards the text colour before it reads in both themes.
const NAME: f32 = 0.55;

/// The mark of a colour tag: an 8 px rounded square, a shape no state uses. Untagged, the same
/// space stays empty, so names line up.
pub fn tag_mark(color: Option<Color>) -> Div {
    div()
        .size(px(8.))
        .flex_none()
        .rounded(px(2.))
        .when_some(color, |mark, c| mark.bg(tag_color(c)))
}

/// How a row shows the colour of its folder or connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLook {
    /// No colour: the surface's own fill, or the plain selection.
    Plain,
    /// Filled with this colour's tint.
    Tinted(Color),
    /// A selected row among tinted ones: the selection fill inside an accent ring.
    Ringed,
}

/// The look of a row tagged `color`; `on` is the user's `color_backgrounds` setting.
pub fn row_look(color: Option<Color>, selected: bool, on: bool) -> RowLook {
    match color.filter(|_| on) {
        None => RowLook::Plain,
        Some(_) if selected => RowLook::Ringed,
        Some(color) => RowLook::Tinted(color),
    }
}

/// The opaque fill of a row tagged `color` on `surface`.
pub fn tint_on(surface: Hsla, color: Color) -> Hsla {
    surface.blend(tag_color(color).opacity(TINT))
}

/// An indent guide on a tinted row, where the theme's border colour would vanish.
pub fn guide_on(tint: Hsla, cx: &App) -> Hsla {
    tint.blend(Theme::global(cx).foreground.opacity(GUIDE))
}

/// The fill of the explorer row a dragged item would drop on, apart from the selection's and
/// from a green tint.
pub fn drop_wash(cx: &App) -> Hsla {
    let theme = Theme::global(cx);
    theme.sidebar.blend(theme.primary.opacity(DROP))
}

/// The text colour of a name tagged `color`: a muted form of the tag that reads on its tint, on
/// a plain row and on the highlighted one.
pub fn name_color(color: Color, cx: &App) -> Hsla {
    tag_color(color).blend(Theme::global(cx).foreground.opacity(NAME))
}
