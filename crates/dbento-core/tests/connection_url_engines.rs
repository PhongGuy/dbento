//! Pasted URLs of SQL Server, Redis, MongoDB, libSQL, SQLite and DuckDB, and the loader's word
//! on every engine's result.
use crate::connection_url::{check, encoded, leaks, passwords, read, secret, show, shown};
use dbento_core::{Edit, Engine, PasteInto, plan_edit, read_pasted_connection};

#[test]
fn sql_server() {
    check(&[
        (
            "jdbc:sqlserver://db.co:1433;databaseName=shop;user=sa;password={a;b}}c@#};encrypt=true;trustServerCertificate=false",
            "mssql sa@db.co:1433/shop pw=a;b}c@# verify",
        ),
        (
            "jdbc:sqlserver://h;databaseName=d;user=sa;password=a#b%40",
            "mssql sa@h:/d pw=a#b%40",
        ),
        (
            "sqlserver://sa:secret@db.co:1433?database=shop&encrypt=strict",
            "mssql sa@db.co:1433/shop pw=secret verify",
        ),
        (
            "mssql+pyodbc://sa:a%40b@db.co/shop",
            "mssql sa@db.co:/shop pw=a@b",
        ),
        (
            "sqlserver://sa:a;b@db.co/shop",
            "mssql sa@db.co:/shop pw=a;b",
        ),
        (
            "sqlserver://sa@db.co/INST?database=shop",
            "mssql sa@db.co:/shop pw=- ignored(instanceName)",
        ),
        (
            "jdbc:sqlserver://h\\INST;userName=sa;portNumber=5;instanceName=I",
            "mssql sa@h:5/ pw=- ignored(instanceName)",
        ),
        (
            "jdbc:sqlserver://h;database=d;integratedSecurity=true;x=1",
            "mssql @h:/d pw=- missing(user) ignored(integratedSecurity+1)",
        ),
        ("jdbc:sqlserver://;user=sa", "BadHost"),
        // Microsoft writes a port after a comma, where the other engines list hosts.
        ("mssql://sa:pw1@h,1444/shop", "mssql sa@h:1444/shop pw=pw1"),
        ("jdbc:sqlserver://h,1433;user=sa", "mssql sa@h:1433/ pw=-"),
        (
            "jdbc:sqlserver://h\\INST,1444;user=sa",
            "mssql sa@h:1444/ pw=- ignored(instanceName)",
        ),
        ("mssql://sa@[::1],1444/d", "mssql sa@::1:1444/d pw=-"),
        ("mssql://sa@h,70000/d", "BadPort"),
        ("mssql://sa@h,h2/d", "mssql sa@h:/d pw=- hosts+1"),
    ]);
    for host in ["localhost", "db.co"] {
        for (option, want) in [
            ("encrypt=false", "off login-only"),
            ("encrypt=disable", "off login-only"),
            (
                "encrypt=false;trustServerCertificate=true",
                "off login-only ignored(trustServerCertificate)",
            ),
            (
                "trustServerCertificate=true",
                "ignored(trustServerCertificate)",
            ),
            (
                "encrypt=true;trustServerCertificate=true",
                "verify stricter(trustServerCertificate=true)",
            ),
            (
                "encrypt=odd",
                "verify stricter(an encrypt value Dbento does not know)",
            ),
        ] {
            let url = format!("jdbc:sqlserver://{host};user=sa;{option}");
            assert_eq!(
                show(&url),
                format!("mssql sa@{host}:/ pw=- {want}"),
                "{url}"
            );
        }
    }
}

#[test]
fn redis() {
    check(&[
        (
            "redis://app:secret@db.co:6380/2",
            "redis app@db.co:6380/2 pw=secret off plaintext",
        ),
        ("valkey://db.co", "redis @db.co:/ pw=- off plaintext"),
        // Without a `:` the userinfo is the password, unless an option already gives one.
        (
            "redis://S3cret@db.co:6379/0",
            "redis @db.co:6379/0 pw=S3cret off plaintext",
        ),
        (
            "redis://S3cret@db.co?user=app",
            "redis app@db.co:/ pw=S3cret off plaintext",
        ),
        (
            "redis://app@db.co?password=S3cret",
            "redis app@db.co:/ pw=S3cret off plaintext",
        ),
        ("redis://app:@db.co", "redis app@db.co:/ pw=- off plaintext"),
        (
            "rediss://db.co?ssl-cert-reqs=none",
            "redis @db.co:/ pw=- verify stricter(ssl_cert_reqs=none)",
        ),
        ("rediss://:secret@db.co", "redis @db.co:/ pw=secret verify"),
        ("valkeys://db.co", "redis @db.co:/ pw=- verify"),
        ("redis://localhost/0?db=3", "redis @localhost:/3 pw=- off"),
        ("redis:///1", "redis @:/1 pw=- off"),
        ("redis://db.co/x", "BadDatabaseIndex"),
        ("redis+unix:///tmp/r.sock", "Socket"),
        (
            "rediss://db.co?ssl_cert_reqs=none",
            "redis @db.co:/ pw=- verify stricter(ssl_cert_reqs=none)",
        ),
        (
            "rediss://db.co?ssl_cert_reqs=required",
            "redis @db.co:/ pw=- verify",
        ),
        (
            "redis://db.co?tls=true&ssl_cert_reqs=optional",
            "redis @db.co:/ pw=- verify",
        ),
        (
            "redis://localhost?ssl_cert_reqs=required",
            "redis @localhost:/ pw=- off ignored(ssl_cert_reqs)",
        ),
        (
            "redis://localhost?ssl_cert_reqs=optional",
            "redis @localhost:/ pw=- off ignored(ssl_cert_reqs)",
        ),
        (
            "redis://localhost?ssl_cert_reqs=none",
            "redis @localhost:/ pw=- off ignored(ssl_cert_reqs)",
        ),
        ("redis://db.co?tls=true", "redis @db.co:/ pw=- verify"),
        (
            "redis://localhost?tls=true",
            "redis @localhost:/ pw=- verify",
        ),
        ("redis://db.co?ssl=true", "redis @db.co:/ pw=- verify"),
        (
            "redis://localhost?ssl=true",
            "redis @localhost:/ pw=- verify",
        ),
        (
            "redis://localhost?ssl=true&ssl_cert_reqs=none",
            "redis @localhost:/ pw=- verify stricter(ssl_cert_reqs=none)",
        ),
        (
            "redis://db.co?tls=false",
            "redis @db.co:/ pw=- off plaintext",
        ),
        ("rediss://db.co?ssl=false", "redis @db.co:/ pw=- verify"),
        (
            "redis://localhost?tls=odd",
            "redis @localhost:/ pw=- verify stricter(a tls value Dbento does not know)",
        ),
        (
            "redis://localhost?ssl=odd",
            "redis @localhost:/ pw=- verify stricter(an ssl value Dbento does not know)",
        ),
        (
            "rediss://db.co?protocol=3&timeout=5",
            "redis @db.co:/ pw=- verify ignored(protocol,timeout)",
        ),
    ]);
}

#[test]
fn mongodb() {
    check(&[
        (
            "mongodb+srv://app:secret@c0.x.mongodb.net/shop?retryWrites=true&w=majority&appName=C0",
            "mongodb mongodb+srv://app@c0.x.mongodb.net/shop?retryWrites=true&w=majority&appName=C0 pw=secret",
        ),
        (
            "mongodb+srv://me:<db_password>@c0.mongodb.net/",
            "mongodb mongodb+srv://me@c0.mongodb.net/ pw=- placeholder",
        ),
        (
            "mongodb://app:secret@h1:1,h2:2/",
            "mongodb mongodb://app@h1:1,h2:2/ pw=secret",
        ),
        ("mongodb://a%3Ab:x@h", "mongodb mongodb://a%3Ab@h pw=x"),
        (
            "mongodb://h/db?password=x",
            "mongodb mongodb://h/db pw=x missing(user)",
        ),
        (
            "mongodb://h/db?user=bob&tls=true",
            "mongodb mongodb://bob@h/db?tls=true pw=-",
        ),
        (
            "mongodb://h/?appName=a@b",
            "mongodb mongodb://h/?appName=a%40b pw=-",
        ),
        ("mongodb://h?tls=true", "mongodb mongodb://h/?tls=true pw=-"),
        (
            "mongodb://h/?tlsCertificateKeyFilePassword=p&proxyHost=q&authMechanismProperties=AWS_SESSION_TOKEN:t&zz=1",
            "mongodb mongodb://h/ pw=- ignored(tlsCertificateKeyFilePassword,proxyHost,authMechanismProperties+1)",
        ),
        (
            "mongodb://h/?authMechanismProperties=SERVICE_NAME:x",
            "mongodb mongodb://h/?authMechanismProperties=SERVICE_NAME:x pw=-",
        ),
        ("mongodb://h:99999/", "BadPort"),
        ("mongodb://h/%FF", "BadEncoding { part: \"database\" }"),
        ("mongodb://", "BadHost"),
    ]);
}

#[test]
fn libsql() {
    check(&[
        (
            "libsql://app.turso.io?authToken=tok",
            "libsql libsql://app.turso.io pw=tok",
        ),
        (
            "libsql://app.turso.io?tls=1&x=1",
            "libsql libsql://app.turso.io pw=- ignored(+1)",
        ),
        (
            "libsql://localhost:8080?tls=0",
            "libsql http://localhost:8080 pw=-",
        ),
        (
            "libsql://db.co?tls=0",
            "libsql libsql://db.co pw=- stricter(tls=0)",
        ),
        ("libsql://localhost.?tls=0", "Refused"),
        (
            "libsql://u:p@db.co",
            "libsql libsql://db.co pw=- ignored(user and password)",
        ),
    ]);
}

#[test]
fn files() {
    let rows = [
        ("sqlite:///x/a.db", "sqlite /x/a.db pw=-"),
        ("sqlite:////x/a.db", "sqlite /x/a.db pw=-"),
        ("sqlite:///a@b/c.db", "sqlite /a@b/c.db pw=-"),
        ("sqlite:///x/a#b.db", "sqlite /x/a pw=- ignored(+1)"),
        ("duckdb:a#b.duckdb", "duckdb a pw=- ignored(+1)"),
        ("sqlite:///my%20files/a.db", "sqlite /my files/a.db pw=-"),
        ("DATABASE_URL=\"sqlite:a.db\"", "sqlite a.db pw=-"),
        ("jdbc:sqlite:a.db", "sqlite a.db pw=-"),
        ("sqlite3:///C:/x.db", "sqlite C:/x.db pw=-"),
        (
            "file:./dev.db?mode=ro&cache=shared&key=k",
            "sqlite ./dev.db pw=- ro ignored(cache,key)",
        ),
        ("file:x.duckdb", "duckdb x.duckdb pw=-"),
        (
            "duckdb:///x.duckdb?access_mode=read_only&threads=2",
            "duckdb /x.duckdb pw=- ro ignored(+1)",
        ),
        ("sqlite::memory:", "InMemory"),
        ("sqlite://", "InMemory"),
        ("file:x?mode=memory", "InMemory"),
        (
            "duckdb:md:shop",
            "Unsupported { what: \"MotherDuck databases\" }",
        ),
        ("sqlite:///x%zz", "BadEncoding { part: \"path\" }"),
    ];
    check(&rows);
    for (url, want) in rows {
        let read = read_pasted_connection(url, Engine::Sqlite, PasteInto::File);
        assert_eq!(shown(read), want, "into a file field: {url}");
    }
}

#[test]
fn no_part_of_a_password_shows() {
    // Whether the form percent-decodes the password: `;k=v` values are literal.
    for (form, decodes) in [
        ("sqlserver://sa:{}@db.co:1433?database=shop", true),
        ("sqlserver://db.co?user=sa&password={}", true),
        ("jdbc:sqlserver://h;user=sa;password={}", false),
        ("jdbc:sqlserver://h\\SQLEXPRESS;user=sa;password={}", false),
        ("redis://:{}@db.co/0", true),
        ("rediss://app:{}@db.co", true),
        ("redis://db.co/0?password={}", true),
        ("mongodb://app:{}@h1:1,h2:2/shop", true),
        ("mongodb+srv://app:{}@c0.co/", true),
        ("mongodb://h1:1,h2:2/db?password={}", true),
        ("mongodb://h/db?password={}", true),
        ("libsql://db.co?authToken={}", true),
    ] {
        for pw in passwords() {
            let (raw, safe) = (form.replace("{}", &pw), form.replace("{}", &encoded(&pw)));
            assert_eq!(leaks(&raw, &pw), Vec::<String>::new(), "{raw}");
            assert_eq!(leaks(&safe, &pw), Vec::<String>::new(), "{safe}");
            let want = if decodes { pw.clone() } else { encoded(&pw) };
            assert_eq!(secret(&safe), Some(want), "{safe}");
        }
    }
    // A raw `:` would make its first half a user, so only passwords without one count there.
    for pw in passwords() {
        let safe = format!("redis://{}@db.co", encoded(&pw));
        assert_eq!(leaks(&safe, &pw), Vec::<String>::new(), "{safe}");
        assert_eq!(secret(&safe).as_deref(), Some(pw.as_str()), "{safe}");
        if !pw.contains(':') {
            let raw = format!("redis://{pw}@db.co");
            assert_eq!(leaks(&raw, &pw), Vec::<String>::new(), "{raw}");
        }
    }
    // Here the secret belongs to no field, so it goes nowhere at all.
    for form in [
        "libsql://u:{}@db.co",
        "sqlite:///x.db?key={}",
        "duckdb:///x.duckdb?key={}",
    ] {
        for pw in passwords() {
            for url in [form.replace("{}", &pw), form.replace("{}", &encoded(&pw))] {
                assert_eq!(leaks(&url, &pw), Vec::<String>::new(), "{url}");
            }
        }
    }
}

#[test]
fn names_and_places() {
    for (url, name) in [
        ("redis://cache.co/3", Some("cache")),
        ("redis://10.0.0.5/3", None),
        ("mongodb://c0.x.net/shop", Some("shop")),
        ("mongodb+srv://c0.x.net/", Some("c0")),
        ("libsql://app-acme.turso.io", Some("app-acme")),
        ("sqlite:///x/my%20notes.db", Some("my-notes")),
    ] {
        let c = read(url).unwrap().unwrap();
        assert_eq!(c.suggested_name.as_deref(), name, "{url}");
    }
    for (url, here) in [
        ("mongodb+srv://c0.x.net", false),
        ("libsql://db.co", false),
        ("redis://cache.co", false),
        ("redis:///1", true),
        ("sqlite:a.db", true),
    ] {
        let c = read(url).unwrap().unwrap();
        assert_eq!(c.on_this_machine(), here, "{url}");
    }
}

#[test]
fn a_complete_url_is_written_and_read_back_unchanged() {
    let (_dir, ws) = crate::edit::ws("dbento = 1\n");
    for url in [
        "postgres://app:secret@db.co:5432/shop?sslmode=require",
        "postgres://app@/shop?host=/run/pg",
        "postgres://app@db.co/shop?sslrootcert=ca.pem&sslcert=c.pem&sslkey=k.pem",
        "mysql://app:secret@localhost/shop?useSSL=false",
        "jdbc:sqlserver://h;user=sa;password=x;encrypt=false",
        "rediss://:secret@db.co/2",
        "mongodb://app:a%40b@h1:1,h2:2/shop?appName=a@b",
        "libsql://localhost:8080?tls=0&authToken=tok",
        "file:./dev.db?mode=ro",
        "duckdb:x.duckdb",
    ] {
        let spec = read(url).unwrap().unwrap().spec;
        let edit = Edit::PutConnection {
            previous: None,
            name: "new".into(),
            spec: spec.clone(),
        };
        let plan = plan_edit(&ws, &edit).unwrap_or_else(|e| panic!("{url}: {e}"));
        assert_eq!(plan.workspace().connection_spec("new"), Some(spec), "{url}");
        for part in ["secret", "a%40b@", "tok"] {
            assert!(
                !plan.new_text().contains(part),
                "{url}: {}",
                plan.new_text()
            );
        }
    }
}

#[test]
fn common_spellings_beyond_the_tables() {
    check(&[
        // A part without `=` is no request, not even one spelled like an option.
        (
            "jdbc:sqlserver://h;user=sa;password=ab;encrypt",
            "mssql sa@h:/ pw=ab ignored(+1)",
        ),
        ("sqlite+aiosqlite:///x/a.db", "sqlite /x/a.db pw=-"),
        ("sqlite:///:memory:", "InMemory"),
        ("mongodb://h1:1,,h2:2/", "BadHost"),
        ("libsql://h1,h2", "BadHost"),
        (
            "mongodb://h/?authMechanismProperties=aws_session%5Ftoken:t",
            "mongodb mongodb://h/ pw=- ignored(authMechanismProperties)",
        ),
    ]);
}
