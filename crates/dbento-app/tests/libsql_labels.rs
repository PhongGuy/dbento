//! libsql's names in the app: card hint, glyph, title, labels, and a badge that follows the
//! token's scope.
use dbento_app::connection_dialog::engine_hint;
use dbento_app::query_tab::{
    connection_chip_text, editor_language, read_only_badge_text, read_only_tooltip,
};
use dbento_app::runner::database_label;
use dbento_app::sidebar::{engine_icon, engine_title};
use dbento_app::ui::Icons;
use dbento_core::{Engine, ReadOnlyEnforcement, Workspace};

#[test]
fn libsql_reads_as_a_remote_sql_server_with_a_cloud_glyph() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.prod]\nengine = \"libsql\"\nurl = \"libsql://app-acme.turso.io\"\n\
         read_only = true\n",
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let c = ws.declared("prod").unwrap();
    assert_eq!(engine_hint(Engine::Libsql), "url");
    assert_eq!(engine_icon(Engine::Libsql), Icons::Cloud);
    assert!(
        Icons::ALL.contains(&Icons::Cloud),
        "the registry test loads it"
    );
    assert_eq!(engine_title(c), "libSQL");
    assert_eq!(database_label(Engine::Libsql, "main"), "db: main");
    assert_eq!(editor_language(Engine::Libsql), "sql");
    assert_eq!(read_only_tooltip(Engine::Libsql), "Read-only connection.");
    let chip = connection_chip_text(c);
    assert!(chip.ends_with("app-acme.turso.io"), "{chip}");

    let unconnected = read_only_badge_text(c, None);
    assert!(
        unconnected.starts_with("Read-only follows the token"),
        "{unconnected}"
    );
    let enforced = read_only_badge_text(c, Some(ReadOnlyEnforcement::Database));
    assert!(
        enforced.starts_with("Read-only, enforced by the server"),
        "{enforced}"
    );
    let best = read_only_badge_text(c, Some(ReadOnlyEnforcement::BestEffort));
    assert!(
        best.starts_with("Read-only is best effort: libSQL"),
        "{best}"
    );
    assert!(
        best.contains("turso db tokens create --read-only"),
        "{best}"
    );
    assert!(!best.contains("read_only_user"), "{best}");
}
