//! A `dbento.toml` that cannot be opened is told by connection and key; a login typed into the bad
//! place never reaches the error's text, its fields or its `Debug` form.
use dbento_workspace::{OpenError, Workspace};
use std::path::{Path, PathBuf};

const PG: &str =
    "[connections.prod]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"me\"\n";
const REDIS: &str = "[connections.prod]\nengine = \"redis\"\n";
const SSH: &str = "[connections.prod.ssh]\nhost = \"b\"\n";

/// The ways a login of the user `appuser` with the password `hunter2` is typed.
const LOGINS: [&str; 6] = [
    "appuser:hunter2@h",
    "appuser:hunter2",
    "appuser%3Ahunter2%40h",
    "postgres://appuser:hunter2@h/d",
    "h;User=appuser;Password=hunter2",
    "pwd = hunter2 appuser",
];

fn refused(tables: &str) -> OpenError {
    let text = format!("dbento = 1\n{tables}");
    match Workspace::from_text(PathBuf::from("/ws"), Path::new("/ws/dbento.toml"), &text) {
        Ok(_) => panic!("opened: {text}"),
        Err(e) => e,
    }
}

/// The error's text, once neither it nor its `Debug` form holds any part of the login.
fn told(tables: &str) -> String {
    let e = refused(tables);
    let text = e.to_string();
    for part in ["appuser", "hunter2", "ghp_"] {
        assert!(!text.contains(part), "{tables}\nshows {part}: {text}");
        assert!(!format!("{e:?}").contains(part), "{tables}\n{e:?}");
    }
    text
}

#[test]
fn a_login_in_any_key_is_told_by_connection_and_key() {
    let places: [(&str, &str, &str); 17] = [
        (
            PG,
            "ssh = { host = \"b\", jump = [\"ok\", \"{} x\"] }",
            "`ssh.jump` entry 2",
        ),
        (
            PG,
            "ssh = { host = \"b\", jump = \"{}\" }",
            "`connections.prod.ssh.jump`",
        ),
        (
            PG,
            "ssh = { host = \"b\", auth = \"{}\" }",
            "auth `(withheld)`",
        ),
        (PG, "databases = [\"ok\", \"{}\"]", "`databases` entry 2"),
        (PG, "color = \"{}\"", "color `(withheld)`"),
        (PG, "tls = \"{}\"", "tls `(withheld)`"),
        (
            PG,
            "statement_timeout = \"{}\"",
            "statement_timeout `(withheld)`",
        ),
        (PG, "folder = \"{}//x\"", "folder path `(withheld)`"),
        (
            PG,
            "settings = { \"{}\" = \"x\" }",
            "settings name `(withheld)`",
        ),
        (
            PG,
            "transaction_mode = \"{}\"",
            "`connections.prod.transaction_mode`",
        ),
        (PG, "port = \"{}\"", "`connections.prod.port`"),
        (PG, "\"{}\" = 1", "`connections.prod`"),
        (
            PG,
            "proxy = { type = \"{}\", host = \"p\", port = 1 }",
            "proxy `type` `(withheld)`",
        ),
        (
            PG,
            "ai = { user = \"a\", hidden = [\"a.b.c\", \"{}\"] }",
            "`ai.hidden` entry 2",
        ),
        (REDIS, "database = \"{}\"", "`database`"),
        (
            "[connections.prod]\n",
            "engine = \"{}\"",
            "engine `(withheld)`",
        ),
        (
            "[connections.prod]\nengine = \"s3\"\nregion = \"r\"\n",
            "buckets = [\"{}\", \"{}\"]",
            "`buckets`",
        ),
    ];
    for (table, line, key) in places {
        for login in LOGINS {
            let text = told(&format!("{table}{}\n", line.replace("{}", login)));
            assert!(text.contains("prod"), "{line} {login}: {text}");
            assert!(text.contains(key), "{line} {login}: {text}");
        }
    }
}

#[test]
fn an_auth_level_and_a_bad_unit_keep_a_login_to_themselves() {
    let surreal = "[connections.prod]\nengine = \"surrealdb\"\nhost = \"h\"\nnamespace = \"n\"\ndatabase = \"d\"\nuser = \"me\"\n";
    let text = told(&format!("{surreal}auth_level = \"appuser:hunter2@h\"\n"));
    assert!(text.contains("auth_level `(withheld)`"), "{text}");
    // The number makes the parser reach, and name, the unit.
    let text = told(&format!("{PG}statement_timeout = \"1appuser:hunter2@h\"\n"));
    assert!(text.contains("statement_timeout"), "{text}");
}

#[test]
fn a_login_as_a_name_is_withheld_and_told_by_its_line() {
    for login in LOGINS {
        // The lines before the name make its line more than the first possible one.
        let name = told(&format!(
            "{PG}[connections.\"{login}\"]\nengine = \"sqlite\"\n"
        ));
        assert_eq!(
            name,
            "connection name `(withheld, line 7)` must match [A-Za-z0-9_-]+"
        );
        let folder = told(&format!("{PG}[folders.\"{login}\"]\ncolor = \"pink\"\n"));
        // The URL's `//` is refused before the colour.
        let why = if login.contains("//") {
            "folder path `(withheld)` has an empty segment"
        } else {
            "unknown color `pink`"
        };
        assert_eq!(folder, format!("folder `(withheld, line 7)`: {why}"));
        let folder = told(&format!("[folders.\"{login}//x\"]\n"));
        assert_eq!(
            folder,
            "folder `(withheld, line 2)`: folder path `(withheld)` has an empty segment"
        );
    }
}

#[test]
fn a_password_key_under_a_withheld_name_is_told_by_the_names_line() {
    for login in LOGINS {
        let key = told(&format!(
            "{PG}[connections.\"{login}\"]\na = 1\npassword = \"x\"\n"
        ));
        assert!(
            key.starts_with("`connections.(withheld, line 7).password`: "),
            "{key}"
        );
        // Below an inline table and a list, where the name shares its line with the key.
        let deep = told(&format!(
            "{PG}a = [1, {{ \"{login}\" = {{ Password = 1 }} }}]\n"
        ));
        assert!(
            deep.starts_with("`connections.prod.a.(withheld, line 7).Password`: "),
            "{deep}"
        );
    }
}

#[test]
fn a_bad_key_under_a_withheld_name_is_told_by_its_line() {
    for login in LOGINS {
        for (rest, line) in [
            ("engine = \"mysql\"\nport = \"x\"\n", "line 9: "),
            ("engine = \"mysql\"\nhots = \"x\"\n", "line 9: "),
            // A missing key has no line of its own, so the table's is told.
            ("path = \"x\"\n", "line 7: "),
        ] {
            let text = told(&format!("{PG}[connections.\"{login}\"]\n{rest}"));
            assert!(text.contains(line), "{rest}: {text}");
        }
        let text = told(&format!("{PG}[folders.\"{login}\"]\ncolour = \"red\"\n"));
        assert!(text.contains("line 8: "), "{text}");
    }
}

#[test]
fn a_jump_or_redis_database_never_shows_what_was_typed() {
    // Neither holds a mark of a login, yet a jump host is where one is written.
    for entry in ["appuser,hunter2", "appuser hunter2", "appuser/hunter2"] {
        let jump = told(&format!("{PG}{SSH}jump = [\"{entry}\"]\n"));
        assert!(
            jump.contains("connection `prod`: `ssh.jump` entry 1 "),
            "{jump}"
        );
        let database = told(&format!("{REDIS}database = \"{entry}\"\n"));
        assert_eq!(
            database,
            "connection `prod`: redis `database` must be a DB index (0, 1, ...)"
        );
    }
}

#[test]
fn a_toml_mistake_shows_no_text_of_its_line() {
    for (tables, says) in [
        // Syntax: an open string, a bare value, a key given twice, a dotted key into a text.
        (
            format!("{PG}uri = \"mongodb://appuser:hunter2@h\n"),
            "line 7: ",
        ),
        (format!("{PG}uri = appuser:hunter2@h\n"), "line 7: "),
        (
            format!("{PG}\"appuser:hunter2\" = 1\n\"appuser:hunter2\" = 2\n"),
            "line 8: ",
        ),
        (format!("{PG}a = \"appuser\"\na.hunter2 = 1\n"), "line 8: "),
        // Shape: a text or a number where another type goes, and a token as a number's text.
        (
            format!("{PG}read_only = \"ghp_hunter2\"\n"),
            "line 7: `connections.prod.read_only`: invalid type: string \"...\", expected a boolean",
        ),
        (
            format!("{PG}folder = [\"appuser:hunter2\"]\n"),
            "line 7: `connections.prod.folder`: ",
        ),
        // A key's own backticks and quotes do not end it early.
        (
            format!("{PG}\"a`, expected `\\\"appuser:hunter2\" = 1\n"),
            "line 7: `connections.prod`: unknown field `(withheld)`, expected one of `engine`",
        ),
    ] {
        let text = told(&tables);
        assert!(text.contains(says), "{tables}\n{text}");
    }
    let number = refused("[connections.prod]\nengine = \"mysql\"\nhost = 8675309\n").to_string();
    assert!(number.contains("`connections.prod.host`"), "{number}");
    assert!(!number.contains("8675309"), "{number}");
}

#[test]
fn ordinary_mistakes_still_name_what_was_typed() {
    for (tables, says) in [
        (
            "[connections.prod]\nengine = \"oracle\"\n".to_owned(),
            "connection `prod`: unknown engine `oracle`; use postgres,",
        ),
        (
            format!("{PG}port = 70000\n"),
            "line 7: `connections.prod.port`: invalid value: integer `70000`, expected u16",
        ),
        (
            format!("{PG}hots = \"h\"\n"),
            "line 7: `connections.prod`: unknown field `hots`, expected one of `engine`",
        ),
        (
            format!("{PG}transaction_mode = \"always\"\n"),
            "unknown variant `always`, expected `auto` or `manual`",
        ),
        (format!("{PG}color = \"pink\"\n"), "unknown color `pink`"),
        (format!("{PG}tls = \"on\"\n"), "tls `on` must be"),
        (
            format!("{PG}databases = [\"my db\"]\n"),
            "`databases` entry `my db` must match",
        ),
        (
            format!("{PG}databases = [\"a\", \"a\"]\n"),
            "`databases` lists `a` twice",
        ),
        (
            format!("{PG}ai = {{ user = \"a\", hidden = [\"users.email\"] }}\n"),
            "`ai.hidden` entry `users.email` needs schema.table.column",
        ),
        (
            "[connections.\"my db\"]\nengine = \"sqlite\"\n".to_owned(),
            "connection name `my db` must match",
        ),
        (
            format!("{PG}settings = {{ password = \"x\" }}\n"),
            "`connections.prod.settings.password`: passwords never go",
        ),
    ] {
        let text = refused(&tables).to_string();
        assert!(text.contains(says), "{tables}\n{text}");
    }
}
