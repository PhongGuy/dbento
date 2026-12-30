//! The explorer's block over the connections that hold a login in a plain field of `dbento.toml`.
//! It names connection and field, never the value.

use std::collections::HashSet;

use dbento_core::{ConnectionConfig, Workspace};
use gpui_kit::component::button::Button;
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement as _, ParentElement as _,
    Role, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, px, relative,
};

use crate::connection_dialog::form_shows;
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

/// A connection that holds a login, with its flagged fields.
struct Flagged {
    name: String,
    fields: Vec<&'static str>,
    // Those of `fields` that the connection form doesn't show.
    by_hand: Vec<String>,
}

/// What the block names, and what the user has hidden. Kept in memory only.
pub(crate) struct LoginBlock {
    flagged: Vec<Flagged>,
    // Every pair that was flagged at Hide and still is; None while the block may show.
    hidden: Option<HashSet<Pair>>,
}

impl LoginBlock {
    pub(crate) fn new(ws: &Workspace) -> LoginBlock {
        LoginBlock {
            flagged: flagged(ws),
            hidden: None,
        }
    }

    /// Takes `ws` in. A hidden block stays hidden until a pair joins that it didn't hold; a pair
    /// that is gone is forgotten, so the same mistake made again counts as new.
    pub(crate) fn set_workspace(&mut self, ws: &Workspace) {
        self.flagged = flagged(ws);
        if let Some(hidden) = self.hidden.take() {
            let now = self.pairs();
            self.hidden = now.is_subset(&hidden).then_some(now);
        }
    }

    fn hide(&mut self) {
        self.hidden = Some(self.pairs());
    }

    fn pairs(&self) -> HashSet<Pair> {
        let of = |c: &Flagged| -> Vec<Pair> {
            let pair = |field: &&'static str| (c.name.clone(), *field);
            c.fields.iter().map(pair).collect()
        };
        self.flagged.iter().flat_map(of).collect()
    }

    /// Element `login-block`: for each of the first connections `login-text`, `login-edit`
    /// and `login-by-hand`, keyed by its name with `part_id`, then `login-more`, `login-advice` and `login-hide`. None
    /// while hidden or with nothing to tell.
    pub(crate) fn view(&self, cx: &Context<Sidebar>) -> Option<AnyElement> {
        if self.flagged.is_empty() || self.hidden.is_some() {
            return None;
        }
        let more = self.flagged.len().saturating_sub(NAMED);
        let (fg, dim) = (cx.theme().sidebar_foreground, theme::dim(cx));
        let rows = self.flagged.iter().take(NAMED).map(|c| {
            let says = format!("{}: {}", c.name, c.fields.join(", "));
            // Edit is there only while the form shows at least one of the fields.
            let edit = (c.by_hand.len() < c.fields.len()).then(|| edit_button(&c.name, cx));
            let text =
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(label(part_id("login-text", &c.name), says, fg));
            let by_hand = by_hand_text(&c.by_hand);
            v_flex()
                .child(h_flex().gap_2().child(text).children(edit))
                .children(by_hand.map(|t| label(part_id("login-by-hand", &c.name), t, dim)))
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
            .child(label("login-advice", ADVICE.to_owned(), dim));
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

/// What to do about `fields`, which the form doesn't show; None without any.
fn by_hand_text(fields: &[String]) -> Option<String> {
    let them = if fields.len() > 1 { "them" } else { "it" };
    ui::and_list(fields)
        .map(|names| format!("Edit {names} in dbento.toml itself; the form doesn't show {them}."))
}

/// The connections of `ws` with a sure field, in its order.
fn flagged(ws: &Workspace) -> Vec<Flagged> {
    let of = |conn: &ConnectionConfig| {
        let sure = conn.login_fields().into_iter().filter(|f| f.is_sure());
        let fields: Vec<&'static str> = sure.map(|f| f.key()).collect();
        let unshown = fields.iter().filter(|key| !form_shows(conn, key));
        let by_hand = unshown.map(|key| (*key).to_owned()).collect();
        (!fields.is_empty()).then(|| Flagged {
            name: conn.name().to_owned(),
            fields,
            by_hand,
        })
    };
    ws.connections().iter().filter_map(of).collect()
}
