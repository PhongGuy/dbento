//! libsql's names in the app before its form: card hint, glyph, title, labels and tooltips.
use dbento_app::connection_dialog::engine_hint;
use dbento_app::query_tab::{
    connection_chip_text, editor_language, read_only_badge_text, read_only_tooltip,
};
use dbento_app::runner::database_label;
use dbento_app::sidebar::{engine_icon, engine_title};
use dbento_app::ui::Icons;
use dbento_core::{Engine, Workspace};

#[test]
fn libsql_reads_as_a_remote_sql_server() {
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
    assert_eq!(engine_icon(Engine::Libsql), Icons::Server);
    assert_eq!(engine_title(c), "libSQL");
    assert_eq!(database_label(Engine::Libsql, "main"), "db: main");
    assert_eq!(editor_language(Engine::Libsql), "sql");
    assert_eq!(read_only_tooltip(Engine::Libsql), "Read-only connection.");
    assert_eq!(read_only_badge_text(c, None), "Read-only connection.");
    let chip = connection_chip_text(c);
    assert!(chip.ends_with("app-acme.turso.io"), "{chip}");
}
