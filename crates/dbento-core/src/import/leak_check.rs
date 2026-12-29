//! Shared by the importers' secret tests: the shapes a login takes in a wrong field, and a search
//! of everything an import writes or shows for the marker inside them.

use super::{ImportSet, OnConflict, plan};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Stands for the password in every shape. Lower case, since a Dbento name lowers its source.
pub(super) const MARK: &str = "zq9marker7";

/// The shapes any field may hold.
const SHAPES: [&str; 6] = [
    "u:zq9marker7@h",
    "u:zq9marker7?x@h",
    "h;password=zq9marker7",
    "postgres://u:zq9marker7@h/d",
    "u%3Azq9marker7%40h",
    "x?password=zq9marker7",
];

/// One field of an importer's fixture: where it is, and whether it names a host.
pub(super) struct Field {
    pub(super) at: &'static str,
    pub(super) host: bool,
}

pub(super) const fn field(at: &'static str) -> Field {
    Field { at, host: false }
}

pub(super) const fn host(at: &'static str) -> Field {
    Field { at, host: true }
}

impl Field {
    /// The shapes to try here. `password@host` has no telling sign outside a host field.
    fn shapes(&self) -> impl Iterator<Item = &'static str> {
        let extra = self.host.then_some("zq9marker7@h");
        SHAPES.into_iter().chain(extra)
    }
}

/// Puts every shape in every field, one at a time, and names each place the marker shows up.
/// `read` imports the fixture with the field at `at` set to the shape.
pub(super) fn sweep(fields: &[Field], read: impl Fn(&str, &str) -> ImportSet) {
    let mut found = Vec::new();
    for field in fields {
        for shape in field.shapes() {
            for place in leaks(&read(field.at, shape)) {
                found.push(format!("{} = {shape}: {place}", field.at));
            }
        }
    }
    assert!(
        found.is_empty(),
        "{} leaks:\n{}",
        found.len(),
        found.join("\n")
    );
}

/// Every place the marker shows up once `set` is planned and applied to an empty workspace.
pub(super) fn leaks(set: &ImportSet) -> Vec<String> {
    let ws = TempDir::new().unwrap();
    let mut found = Vec::new();
    let mut look = |place: &str, text: &str| {
        if text.to_lowercase().contains(MARK) {
            found.push(place.to_owned());
        }
    };
    // A query's bytes print as numbers, so its text never counts here.
    look("Debug of the set", &format!("{set:?}"));
    match plan(ws.path(), set, OnConflict::Skip) {
        Ok(planned) => {
            look("Debug of the plan", &format!("{planned:?}"));
            planned.apply().unwrap();
        }
        Err(e) => look("the plan's error", &format!("{e} {e:?}")),
    }
    for path in paths(ws.path()) {
        look("a created path", &path.display().to_string());
    }
    let toml = std::fs::read_to_string(ws.path().join("dbento.toml")).unwrap_or_default();
    look("dbento.toml", &toml);
    found
}

/// Every file and folder below `dir`.
fn paths(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(paths(&path));
        }
        out.push(path);
    }
    out
}

/// `code` or `code:detail` of every skip in `set`, in order.
pub(super) fn skips(set: &ImportSet) -> Vec<String> {
    let skipped = set.skipped().iter().map(|s| s.reason());
    skipped.map(|r| coded(r.code(), r.detail())).collect()
}

/// `code` or `code:detail` of every warning in `set`, in order.
pub(super) fn warnings(set: &ImportSet) -> Vec<String> {
    let warned = set.warnings().iter().map(|w| w.kind());
    warned.map(|k| coded(k.code(), k.detail())).collect()
}

fn coded(code: &str, detail: Option<&str>) -> String {
    detail.map_or_else(|| code.to_owned(), |d| format!("{code}:{d}"))
}
