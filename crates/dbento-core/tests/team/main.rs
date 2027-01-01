//! The dbento-core team-mode suite: git against temp dirs over file:// and a loopback API stub.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod advice;
mod answers;
mod api;
#[cfg(unix)]
mod aside;
mod both_changed;
mod clone;
mod commit;
mod conflicts;
mod deletes;
mod emptied;
mod folder;
mod gone;
#[cfg(unix)]
#[path = "../holder.rs"]
mod holder;
#[cfg(unix)]
mod hooks;
mod in_the_way;
mod landing;
#[cfg(unix)]
mod left_out;
mod live;
mod merge;
mod moved;
#[cfg(unix)]
mod pinned;
mod potluck;
mod private;
mod pull;
mod push;
#[cfg(unix)]
mod quiet;
mod refusal;
mod runner;
mod session;
mod shapes;
#[cfg(unix)]
mod squash;
mod status;
mod stub;
#[cfg(unix)]
mod submodules;
mod support;
mod sync;
mod takes_place;
mod two_bases;
mod unfinished;
