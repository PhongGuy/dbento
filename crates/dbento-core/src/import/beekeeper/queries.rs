//! Turning Beekeeper Studio's `favorite_query` rows into unbound query files, placed under
//! their `query_folder` path with portable names.

use super::db::RawQuery;
use crate::import::model::{
    ImportField, ImportSet, ImportedQuery, ItemKind, SkipReason, WarningKind,
};
use crate::import::names::{file_name, segment};
use crate::import::screen;
use std::path::{Path, PathBuf};

/// Adds each query, in the given order, as an unbound file at `<segments>/<file_name>` with
/// origin `<app_db>#favorite_query/<id>`. A null or blank text is skipped as `EmptyQuery`. A title
/// or folder name that may hold a password becomes `query`, with a warning.
pub(crate) fn collect(app_db: &Path, queries: Vec<RawQuery>, set: &mut ImportSet) {
    for q in queries {
        let origin = format!("{}#favorite_query/{}", app_db.display(), q.id);
        // Only valid UTF-8 can be judged blank; bytes that are not UTF-8 are kept as written.
        let Some(text) = q
            .text
            .filter(|b| !std::str::from_utf8(b).is_ok_and(|s| s.trim().is_empty()))
        else {
            set.skip(ItemKind::Query, origin, SkipReason::EmptyQuery);
            continue;
        };
        if q.title_not_utf8 {
            set.warn(origin.clone(), WarningKind::NotUtf8);
        }
        if std::str::from_utf8(&text).is_err() {
            set.warn(origin.clone(), WarningKind::NotUtf8);
        }
        // Judged as written: `segment` turns the `:` that tells a login into a `_`.
        let mut refused = Vec::new();
        let mut relative = PathBuf::new();
        for folder in &q.folder {
            if screen::holds_secret(folder) {
                refused.push(ImportField::Folder);
                relative.push(segment(""));
            } else {
                relative.push(segment(folder));
            }
        }
        if screen::holds_secret(&q.title) {
            refused.push(ImportField::QueryName);
            relative.push(file_name(""));
        } else {
            relative.push(file_name(&q.title));
        }
        refused.dedup();
        for field in refused {
            set.warn(origin.clone(), WarningKind::LeftOut(field));
        }
        set.add_query(ImportedQuery::new(None, relative, origin.into(), text));
    }
}
