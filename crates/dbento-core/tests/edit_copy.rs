//! Copying a connection entry through `plan_edit`: the copy keeps the keys the form does not
//! model (`ai`, `settings`, `ssh.jump`), leaves the source untouched, and carries no secret.
use crate::edit::{DOTTED, INLINE, ws};
use dbento_core::{
    ConnectionSpec, Databases, Edit, EditError, Engine, Workspace, ai_follow, plan_edit,
};

const SOURCE: &str = "dbento = 1\n\n# The source.\n[connections.a] # main\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nsettings = { search_path = \"app\" }\n[connections.a.ai]\nuser = \"dbento_ai\"\nhidden = [\"public.t.email\"]\n[connections.a.ssh]\nhost = \"bastion\"\njump = [\"ops@inner:2222\"] # route\n\n[connections.b]\nengine = \"sqlite\"\npath = \"b.db\"\n";
const COPY: &str = "\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nsettings = { search_path = \"app\" }\n[connections.c.ai]\nuser = \"dbento_ai\"\nhidden = [\"public.t.email\"]\n[connections.c.ssh]\nhost = \"bastion\"\njump = [\"ops@inner:2222\"] # route\n";
const INLINE_AI: &str = "dbento = 1\n[connections.a]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nai = { user = \"dbento_ai\", hidden = [\"public.t.email\"] }\n";
const DOTTED_AI: &str = "dbento = 1\n[connections.a]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nai.user = \"dbento_ai\"\nai.hidden = [\"public.t.email\"]\n";

fn copy(w: &Workspace, from: &str, name: &str, spec: ConnectionSpec) -> Result<String, EditError> {
    plan_edit(
        w,
        &Edit::CopyConnection {
            from: from.into(),
            name: name.into(),
            spec,
        },
    )
    .map(|p| p.new_text().to_owned())
}

fn same(w: &Workspace, from: &str) -> ConnectionSpec {
    w.connection_spec(from).unwrap()
}

// The AI login and hidden columns `name` has in the workspace written as `text`.
fn ai_of(text: &str, name: &str) -> (Option<String>, Vec<String>) {
    let (_d, w) = ws(text);
    let conn = w.declared(name).unwrap();
    let ai = conn.ai().expect("an ai table");
    (
        ai.user().map(str::to_owned),
        ai.hidden().iter().map(ToString::to_string).collect(),
    )
}

#[test]
fn a_copy_keeps_the_ai_table_in_every_form() {
    for (form, text) in [
        ("table", SOURCE),
        ("inline", INLINE_AI),
        ("dotted", DOTTED_AI),
    ] {
        let (_d, w) = ws(text);
        let out = copy(&w, "a", "c", same(&w, "a")).unwrap();
        assert_eq!(ai_of(&out, "c"), ai_of(text, "a"), "{form}: {out}");
        assert_eq!(
            ai_of(&out, "c"),
            (Some("dbento_ai".into()), vec!["public.t.email".into()]),
            "{form}"
        );
    }
}

#[test]
fn a_copy_keeps_the_settings_and_the_jump_hosts() {
    let (_d, w) = ws(SOURCE);
    let out = copy(&w, "a", "c", same(&w, "a")).unwrap();
    let (_d, after) = ws(&out);
    let c = after.declared("c").unwrap();
    assert_eq!(
        c.settings().get("search_path").map(String::as_str),
        Some("app"),
        "{out}"
    );
    assert_eq!(
        c.ssh().and_then(|s| s.jump()).map(<[_]>::len),
        Some(1),
        "the jump route follows: {out}"
    );
}

#[test]
fn the_copy_lands_last_and_the_source_text_stays() {
    let (_d, w) = ws(SOURCE);
    let out = copy(&w, "a", "c", same(&w, "a")).unwrap();
    assert_eq!(
        out,
        format!("{SOURCE}{COPY}"),
        "the source is byte-identical, the copy's sub-tables follow its own header, and the \
         source's header comment is not repeated"
    );
}

#[test]
fn a_changed_key_is_written_on_the_copy_only() {
    let (_d, w) = ws(SOURCE);
    let mut spec = same(&w, "a");
    spec.host = Some("db2".into());
    let out = copy(&w, "a", "c", spec).unwrap();
    assert_eq!(
        out,
        format!(
            "{SOURCE}{}",
            COPY.replace("host = \"db\"\ndatabase", "host = \"db2\"\ndatabase")
        )
    );
}

#[test]
fn inline_and_dotted_sources_copy_as_tables() {
    let (_d, w) = ws(INLINE);
    let out = copy(&w, "x", "y", same(&w, "x")).unwrap();
    assert_eq!(
        out,
        format!("{INLINE}\n[connections.y]\nengine = \"sqlite\"\npath = \"x.db\"\n")
    );
    let (_d, w) = ws(DOTTED);
    let out = copy(&w, "a", "c", same(&w, "a")).unwrap();
    assert_eq!(
        out,
        format!("{DOTTED}\n[connections.c]\nengine = \"sqlite\"\npath = \"a.db\"\n")
    );
}

#[test]
fn copy_refusals_name_the_problem() {
    let (_d, w) = ws(SOURCE);
    assert_eq!(
        copy(&w, "nope", "c", same(&w, "a")),
        Err(EditError::NotFound {
            name: "nope".into()
        })
    );
    assert_eq!(
        copy(&w, "a", "b", same(&w, "a")),
        Err(EditError::NameTaken { name: "b".into() })
    );
    assert_eq!(
        copy(&w, "a", "bad name", same(&w, "a")),
        Err(EditError::InvalidName {
            name: "bad name".into()
        })
    );
}

// A form change the `ai` table cannot live with refuses the copy instead of dropping `ai`.
#[test]
fn a_copy_the_ai_table_cannot_follow_is_refused() {
    let (_d, w) = ws(SOURCE);
    let mut redis = same(&w, "a");
    (redis.engine, redis.database) = (Engine::Redis, Some("0".into()));
    let mut cert = same(&w, "a");
    (cert.tls_cert, cert.tls_key) = (Some("c.pem".into()), Some("k.pem".into()));
    let mut listed = same(&w, "a");
    listed.databases = Some(Databases::Listed(vec!["d".into(), "e".into()]));
    for (what, spec, says) in [
        ("engine", redis, "`ai` is not valid for redis"),
        ("tls_cert", cert, "tls_cert"),
        ("databases", listed, "needs database.schema.table.column"),
    ] {
        match copy(&w, "a", "c", spec) {
            Err(EditError::Invalid { message }) => {
                assert!(message.contains(says), "{what}: {message}");
            }
            other => panic!("{what}: expected a refusal, got {other:?}"),
        }
    }
}

#[test]
fn no_secret_follows_a_copy() {
    let (_d, w) = ws(SOURCE);
    let edit = Edit::CopyConnection {
        from: "a".into(),
        name: "c".into(),
        spec: same(&w, "a"),
    };
    let plan = plan_edit(&w, &edit).unwrap();
    assert_eq!(plan.renamed_connection(), None, "nothing is renamed");
    let follow = ai_follow(&w, "c", plan.workspace(), "c");
    assert!(
        follow.moved.is_none() && follow.drops.is_empty(),
        "the AI password slot stays empty: {follow:?}"
    );
    assert!(
        plan.workspace().ai_password_target("c") != w.ai_password_target("a"),
        "the copy's AI password slot is its own"
    );
}
