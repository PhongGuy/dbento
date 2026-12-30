//! The explorer's block over the connections that hold a login in a plain field of `dbento.toml`.
//! It names connection and field, never the value.

use std::collections::HashSet;

use dbento_core::{Workspace, login_warnings};
use gpui_kit::component::button::Button;
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement as _, ParentElement as _,
    Role, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, px, relative,
};

use crate::explorer::{part_a11y_id, part_id};
use crate::scroll::ScrollArea as _;
use crate::sidebar::{Sidebar, SidebarEvent};
use crate::update_banner::label;
use crate::{theme, ui};

const HEADING: &str = "Passwords may be in dbento.toml";
const ADVICE: &str = "Take the login out of the field; a password belongs in the keychain, never in dbento.toml. If this file was ever shared, by git or team sync, change the password too: the history keeps the old one.";

/// The most connections the block names; the rest are counted.
const NAMED: usize = 3;

/// A connection and one of its flagged fields.
type Pair = (String, &'static str);

/// What the block names, and what the user has hidden. Kept in memory only.
pub(crate) struct LoginBlock {
    pairs: Vec<Pair>,
    // Every pair that was flagged at Hide and still is; None while the block may show.
    hidden: Option<HashSet<Pair>>,
}

impl LoginBlock {
    pub(crate) fn new(ws: &Workspace) -> LoginBlock {
        LoginBlock {
            pairs: sure_pairs(ws),
            hidden: None,
        }
    }

    /// Takes `ws` in. A hidden block stays hidden until a pair joins that it didn't hold; a pair
    /// that is gone is forgotten, so the same mistake made again counts as new.
    pub(crate) fn set_workspace(&mut self, ws: &Workspace) {
        self.pairs = sure_pairs(ws);
        if let Some(hidden) = &self.hidden {
            let known = self.pairs.iter().all(|pair| hidden.contains(pair));
            self.hidden = known.then(|| self.pairs.iter().cloned().collect());
        }
    }

    fn hide(&mut self) {
        self.hidden = Some(self.pairs.iter().cloned().collect());
    }

    /// Element `login-block`: for each of the first connections `login-text` and `login-edit`,
    /// keyed by its name with `part_id`, then `login-more`, `login-advice` and `login-hide`. None
    /// while hidden or with nothing to tell.
    pub(crate) fn view(&self, cx: &Context<Sidebar>) -> Option<AnyElement> {
        if self.pairs.is_empty() || self.hidden.is_some() {
            return None;
        }
        // The pairs of one connection stand together, so each run of a name is one row.
        let connections: Vec<&[Pair]> = self.pairs.chunk_by(|a, b| a.0 == b.0).collect();
        let more = connections.len().saturating_sub(NAMED);
        let fg = cx.theme().sidebar_foreground;
        let rows = connections.into_iter().take(NAMED).map(|pairs| {
            let name = &pairs[0].0;
            let fields: Vec<String> = pairs.iter().map(|(_, key)| format!("`{key}`")).collect();
            let says = format!("`{name}`: {}", fields.join(", "));
            h_flex()
                .gap_2()
                .child(v_flex().flex_1().min_w_0().child(label(
                    part_id("login-text", name),
                    says,
                    fg,
                )))
                .child(edit_button(name, cx))
        });
        let details = v_flex()
            .id("login-details")
            .test_support()
            .min_h_0()
            // The scroll area clips, so the padding here leaves room for a focus ring and the bar.
            .px_3()
            .py(px(2.))
            .gap_1()
            .children(rows)
            .when(more > 0, |d| {
                d.child(label("login-more", format!("and {more} more"), fg))
            })
            .child(label("login-advice", ADVICE.to_owned(), theme::dim(cx)));
        let hide = ui::secondary(Button::new("login-hide"))
            .accessibility_id("login-hide")
            .xsmall()
            .label("Hide")
            .on_click(cx.listener(|this, _, _, cx| {
                this.login_block_mut().hide();
                cx.notify();
            }));
        let heading = v_flex()
            .flex_none()
            .px_3()
            .font_weight(FontWeight::SEMIBOLD)
            .child(label("login-heading", HEADING.to_owned(), fg));
        // Half the explorer at most, so the connections keep their room; the middle part scrolls,
        // and Hide stays in view below it.
        let block = v_flex()
            .id("login-block")
            .role(Role::Group)
            .aria_label(HEADING)
            .test_support()
            .flex_none()
            .max_h(relative(0.5))
            .gap(px(2.))
            .mb_1()
            .py_2()
            .border_y_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .text_xs()
            .child(heading)
            .child(details.scrolls(ScrollbarAxis::Vertical).always_shown())
            .child(h_flex().flex_none().px_3().child(hide));
        Some(block.into_any_element())
    }
}

/// Opens the form of connection `name`; its name is read out, since each row has such a button.
fn edit_button(name: &str, cx: &Context<Sidebar>) -> Button {
    let connection = name.to_owned();
    ui::secondary(Button::new(part_id("login-edit", name)))
        .accessibility_id(part_a11y_id("login-edit", name))
        .accessibility_label(format!("Edit connection {name}"))
        .xsmall()
        .label("Edit")
        .on_click(cx.listener(move |_, _, _, cx| {
            cx.emit(SidebarEvent::Edit(connection.clone()));
        }))
}

fn sure_pairs(ws: &Workspace) -> Vec<Pair> {
    let warnings = login_warnings(ws, false).into_iter();
    warnings
        .map(|w| (w.connection().to_owned(), w.field()))
        .collect()
}
