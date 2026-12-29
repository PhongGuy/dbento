//! A tab's Back and Forward history: the reference hops that loaded it, with a cursor on the
//! one showing.

use dbento_core::{ColumnFilter, RelationRef};

/// One hop: the relation a tab browsed and the filters it browsed it with.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Hop {
    /// The relation browsed.
    pub relation: RelationRef,
    /// The WHERE text of the browse.
    pub filter: String,
    /// The applied column filters of the browse.
    pub columns: Vec<ColumnFilter>,
    /// The row to select once the browse lands; None selects a lone row.
    pub row: Option<usize>,
}

impl Hop {
    /// The hop to `relation` filtered by `filter` alone.
    pub fn new(relation: RelationRef, filter: String) -> Self {
        Hop {
            relation,
            filter,
            columns: Vec::new(),
            row: None,
        }
    }

    /// The same hop with these column filters.
    pub fn with_columns(self, columns: Vec<ColumnFilter>) -> Self {
        Hop { columns, ..self }
    }

    /// The same hop, landing on table row `row`.
    pub fn with_row(self, row: Option<usize>) -> Self {
        Hop { row, ..self }
    }
}

/// The hops of one tab, oldest first, and which of them is current.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct NavHistory {
    hops: Vec<Hop>,
    // Index of the current hop; meaningless while `hops` is empty.
    cursor: usize,
    // The hops and cursor to go back to while the steps taken since have not landed.
    before: Option<(Vec<Hop>, usize)>,
}

impl NavHistory {
    /// Drops every forward hop and makes `hop` current, until `land` or `give_up`.
    pub fn push(&mut self, hop: Hop) {
        self.remember();
        if !self.hops.is_empty() {
            self.hops.truncate(self.cursor + 1);
        }
        self.hops.push(hop);
        self.cursor = self.hops.len() - 1;
    }

    /// The hop showing, None before the first push.
    pub fn current(&self) -> Option<&Hop> {
        self.hops.get(self.cursor)
    }

    /// Whether a hop lies behind the current one.
    pub fn can_back(&self) -> bool {
        self.cursor > 0
    }

    /// Whether a hop lies ahead of the current one.
    pub fn can_forward(&self) -> bool {
        self.cursor + 1 < self.hops.len()
    }

    /// Steps and returns the new current hop; None (no step) at either end.
    pub fn back(&mut self) -> Option<Hop> {
        if !self.can_back() {
            return None;
        }
        self.remember();
        self.cursor -= 1;
        self.current().cloned()
    }

    /// Steps forward and returns the new current hop; None (no step) at the newest hop.
    pub fn forward(&mut self) -> Option<Hop> {
        if !self.can_forward() {
            return None;
        }
        self.remember();
        self.cursor += 1;
        self.current().cloned()
    }

    /// Whether a step was taken whose table has neither landed nor been given up.
    pub fn stepping(&self) -> bool {
        self.before.is_some()
    }

    /// Keeps the steps taken: the current hop shows.
    pub fn land(&mut self) {
        self.before = None;
    }

    /// Takes back every step since the last one that landed, with the forward hops they
    /// dropped. Nothing to do when the current hop landed.
    pub fn give_up(&mut self) {
        if let Some((hops, cursor)) = self.before.take() {
            (self.hops, self.cursor) = (hops, cursor);
        }
    }

    // Of several quick steps only the first left a hop that showed.
    fn remember(&mut self) {
        if self.before.is_none() {
            self.before = Some((self.hops.clone(), self.cursor));
        }
    }

    /// Forgets every hop, and any step not landed yet.
    pub fn clear(&mut self) {
        self.before = None;
        self.hops.clear();
        self.cursor = 0;
    }
}
