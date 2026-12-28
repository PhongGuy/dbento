//! Pasted connection URLs: what each part becomes, and that no part of a password shows.
use dbento_core::{
    ConnectionUrlError as E, Engine, PasteInto, TlsMode, UrlConnection, UrlNote,
    read_pasted_connection,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

fn note(n: &UrlNote) -> String {
    match n {
        UrlNote::Ignored { named, unnamed: 0 } => format!("ignored({})", named.join(",")),
        UrlNote::Ignored { named, unnamed } => format!("ignored({}+{unnamed})", named.join(",")),
        UrlNote::TlsStricter { asked } => format!("stricter({asked})"),
        UrlNote::TlsOptional { asked } => format!("optional({asked})"),
        UrlNote::TlsOff => "plaintext".into(),
        UrlNote::LoginOnlyTls => "login-only".into(),
        UrlNote::OtherHosts { count } => format!("hosts+{count}"),
        UrlNote::Missing { fields } => format!("missing({})", fields.join(",")),
        UrlNote::PasswordPlaceholder => "placeholder".into(),
        UrlNote::PasswordAsWritten => "as-written".into(),
        UrlNote::ClientFilesDropped | _ => "unexpected".into(),
    }
}
/// What a Postgres form reads out of a text pasted into a server field; None is ordinary text.
pub fn read(text: &str) -> Option<Result<UrlConnection, E>> {
    read_pasted_connection(text, Engine::Postgres, PasteInto::Server)
}
/// `<engine> <user>@<host>:<port>/<database>` or the uri, url or path, then `pw=`, TLS, files, notes.
pub fn show(url: &str) -> String {
    shown(read(url))
}
/// [`show`] for a reading made elsewhere, `None` for ordinary text.
pub fn shown(read: Option<Result<UrlConnection, E>>) -> String {
    let c = match read {
        Some(Ok(c)) => c,
        Some(Err(e)) => return format!("{e:?}"),
        None => return "None".into(),
    };
    let s = &c.spec;
    let t = |v: &Option<String>| v.clone().unwrap_or_default();
    let port = s.port.map(|p| p.to_string()).unwrap_or_default();
    let place = [&s.uri, &s.url, &s.path]
        .into_iter()
        .flatten()
        .next()
        .cloned();
    let place =
        place.unwrap_or_else(|| format!("{}@{}:{port}/{}", t(&s.user), t(&s.host), t(&s.database)));
    let pw = c.password.as_ref().map_or("-", |p| p.expose());
    let mut out = format!("{} {place} pw={pw}", s.engine.name());
    if let Some(mode) = s.tls {
        out += if mode == TlsMode::Off {
            " off"
        } else {
            " verify"
        };
    }
    for (key, v) in [
        ("ca", &s.tls_ca),
        ("cert", &s.tls_cert),
        ("key", &s.tls_key),
    ] {
        if let Some(v) = v {
            out += &format!(" {key}={v}");
        }
    }
    if s.read_only == Some(true) {
        out += " ro";
    }
    c.notes.iter().for_each(|n| out += &format!(" {}", note(n)));
    out
}
pub fn check(rows: &[(&str, &str)]) {
    for (url, want) in rows {
        assert_eq!(show(url), *want, "{url}");
    }
}
/// Passwords with each reserved character, all of them, and the spec's own examples.
pub fn passwords() -> Vec<String> {
    let symbols = [
        "@",
        "/",
        "?",
        "#",
        ":",
        ";",
        "&",
        "%",
        "$",
        "+",
        "@/?#:;&%$+",
    ];
    let mut list: Vec<String> = symbols.iter().map(|s| format!("QX{s}ZJ{s}KV")).collect();
    list.extend(["ab@cdef/gh", "ab&cd@efgh", "ab;cd@efgh"].map(str::to_owned));
    list
}
pub fn encoded(pw: &str) -> String {
    utf8_percent_encode(pw, NON_ALPHANUMERIC).to_string()
}
/// Every three-character run of `pw`, or lettered piece, that anything but the secret shows.
pub fn leaks(url: &str, pw: &str) -> Vec<String> {
    leaked(read(url), pw)
}
/// [`leaks`] for a reading made elsewhere. Ordinary text would land in sight, so it fails.
pub fn leaked(read: Option<Result<UrlConnection, E>>, pw: &str) -> Vec<String> {
    let seen = match read.expect("a text with a password never lands") {
        Ok(c) => {
            let says: Vec<String> = c.notes.iter().map(ToString::to_string).collect();
            format!("{c:?} {says:?}")
        }
        Err(e) => format!("{e:?} {e}"),
    };
    let chars: Vec<char> = pw.chars().collect();
    let runs = chars.windows(3).map(|w| w.iter().collect::<String>());
    runs.chain(["QX", "ZJ", "KV"].map(str::to_owned))
        .filter(|r| seen.contains(r))
        .collect()
}
/// The secret parsed from `url`, or None when the URL is refused.
pub fn secret(url: &str) -> Option<String> {
    let c = read(url)?.ok()?;
    Some(
        c.password
            .map(|p| p.expose().to_owned())
            .unwrap_or_default(),
    )
}

#[test]
fn edges() {
    let plain = "postgres app@db.co:/shop pw=secret";
    check(&[
        ("postgres://app:secret@db.co/shop", plain),
        (" POSTGRESQL://app:secret@db.co/shop \n", plain),
        (
            "\n# main\nexport DATABASE_URL=\"postgres://app:secret@db.co/shop\"\n\n",
            plain,
        ),
        ("DB='postgresql+asyncpg://app:secret@db.co/shop'", plain),
        (
            "`jdbc:postgresql://db.co/shop?user=app&password=secret`",
            plain,
        ),
        (
            "jdbc:postgresql://db.co/shop?user=app&password=a+b",
            "postgres app@db.co:/shop pw=a b",
        ),
        (
            "postgres://app:a+b@db.co/shop",
            "postgres app@db.co:/shop pw=a+b",
        ),
        ("postgres://app@h/a\npostgres://app@h/b", "SeveralLines"),
        ("psql postgres://app@h/d", "NotAUrl"),
        ("hello", "None"),
        ("cockroachdb://a:b@h/d", "UnknownScheme"),
        ("mysql+srv://a:b@h/d", "UnknownScheme"),
        (
            "postgres://app:a@b$c:d@db.co/shop",
            "postgres app@db.co:/shop pw=a@b$c:d",
        ),
        (
            "postgres://app:a/b?c#d@db.co/shop",
            "postgres app@db.co:/shop pw=a/b?c#d",
        ),
        (
            "postgres://app:$PW@db.co/shop",
            "postgres app@db.co:/shop pw=$PW",
        ),
        ("postgres://u:p@ss/w@host", "Unencoded"),
        ("postgres://app:12/x@db.co/shop", "Unencoded"),
        ("postgres://h/shop&user=app&password=ab", "Unencoded"),
        (
            "postgres://app:p%40s@db.co/shop",
            "postgres app@db.co:/shop pw=p@s",
        ),
        (
            "postgres://app:100%@db.co/shop",
            "postgres app@db.co:/shop pw=100% as-written",
        ),
        (
            "postgres://a%zz:secret@db.co/shop",
            "postgres a%zz@db.co:/shop pw=secret",
        ),
        (
            "postgres://app:%FF@db.co/shop",
            "BadEncoding { part: \"password\" }",
        ),
        (
            "postgres://app@db.co/%zz",
            "BadEncoding { part: \"database\" }",
        ),
        (
            "postgres://app:[YOUR-PASSWORD]@db.co/shop",
            "postgres app@db.co:/shop pw=- placeholder",
        ),
        (
            "postgres://app:<db_password>@db.co/shop",
            "postgres app@db.co:/shop pw=- placeholder",
        ),
        (
            "postgres://:secret@db.co/shop",
            "postgres @db.co:/shop pw=secret missing(user)",
        ),
        (
            "postgres://db.co",
            "postgres @db.co:/ pw=- missing(user,database)",
        ),
        ("postgres://app@db.co", "postgres app@db.co:/app pw=-"),
        ("mysql://db.co", "mysql @db.co:/ pw=- missing(user)"),
        ("postgres://app@/shop", "postgres app@localhost:/shop pw=-"),
        ("mysql://app@/shop", "mysql app@localhost:/shop pw=-"),
        ("mysql+pymysql://app@h", "mysql app@h:/ pw=-"),
        ("mariadb://app@h", "mysql app@h:/ pw=-"),
        (
            "postgres://app@h1:1,h2:2,h3/shop",
            "postgres app@h1:1/shop pw=- hosts+2",
        ),
        (
            "postgres://app@[::1]:5433/shop",
            "postgres app@::1:5433/shop pw=-",
        ),
        ("postgres://app@::1/shop", "BadHost"),
        ("postgres://app@db.[REF].co/shop", "BadHost"),
        (
            "postgres://app@/shop?host=/run/pg",
            "postgres app@/run/pg:/shop pw=-",
        ),
        (
            "postgres://app@%2Frun%2Fpg/shop",
            "postgres app@/run/pg:/shop pw=-",
        ),
        ("mysql://app@h/shop?socket=/x", "Socket"),
        ("postgres://app@h:/shop", "postgres app@h:/shop pw=-"),
        ("postgres://app@h:0/shop", "BadPort"),
        ("postgres://app@h:99999/shop", "BadPort"),
        ("postgres://app@h:abc/shop", "BadPort"),
        (
            "postgres://h/?user=app&password=x&host=db.co&port=6&dbname=shop",
            "postgres app@db.co:6/shop pw=x",
        ),
        (
            "postgres://app:one@h/shop?password=two&user=bob",
            "postgres app@h:/shop pw=one",
        ),
        (
            "postgres://app@h/shop?SSLMODE=Verify-Full&channel_binding=require&options=x&foo=1&bar=2#f",
            "postgres app@h:/shop pw=- verify ignored(channel_binding,options+3)",
        ),
        (
            "postgres://app@h/shop?sslmode=verify-full&sslrootcert=/ca&sslcert=/c&sslkey=/k",
            "postgres app@h:/shop pw=- verify ca=/ca cert=/c key=/k",
        ),
        (
            "postgres://app@h/shop?sslrootcert=system",
            "postgres app@h:/shop pw=- verify",
        ),
        (
            "postgres://app@h/shop?sslmode=disable&sslcert=/c&sslkey=/k",
            "postgres app@h:/shop pw=- off plaintext ignored(sslcert,sslkey)",
        ),
        (
            "postgres://app@h/shop?sslcert=/c",
            "postgres app@h:/shop pw=- ignored(sslcert)",
        ),
        (
            "mysql://app@h/shop?ssl-ca=/ca&charset=utf8",
            "mysql app@h:/shop pw=- ca=/ca ignored(charset)",
        ),
    ]);
}

#[test]
fn tls_requests() {
    // Per option: what a local host gives, then a remote one.
    let table = |scheme: &str, rows: &[(&str, &str, &str)]| {
        for (option, local, remote) in rows {
            for (host, want) in [("localhost", local), ("db.co", remote)] {
                let url = format!("{scheme}://app@{host}/shop?{option}");
                let got = show(&url);
                let after = got
                    .split_once(" pw=-")
                    .map_or(got.as_str(), |(_, t)| t.trim());
                assert_eq!(after, *want, "{url}");
            }
        }
    };
    let same = |o: &'static str, want: &'static str| (o, want, want);
    table(
        "postgres",
        &[
            same("", ""),
            same("sslmode=verify-full", "verify"),
            same("ssl=true", "verify"),
            same("requiressl=1", "verify stricter(requiressl=1)"),
            same("requiressl=0", "ignored(requiressl)"),
            same(
                "requiressl=odd",
                "verify stricter(a requiressl value Dbento does not know)",
            ),
            same(
                "ssl=odd",
                "verify stricter(an ssl value Dbento does not know)",
            ),
            same("sslmode=require", "verify stricter(sslmode=require)"),
            same("sslmode=verify-ca", "verify stricter(sslmode=verify-ca)"),
            same(
                "sslmode=odd",
                "verify stricter(an sslmode value Dbento does not know)",
            ),
            same(
                "ssl=false&sslmode=require",
                "verify stricter(sslmode=require)",
            ),
            (
                "sslmode=prefer",
                "optional(sslmode=prefer)",
                "stricter(sslmode=prefer)",
            ),
            (
                "sslmode=allow",
                "optional(sslmode=allow)",
                "stricter(sslmode=allow)",
            ),
            ("sslmode=disable", "off", "off plaintext"),
        ],
    );
    table(
        "mysql",
        &[
            same("sslMode=VERIFY_IDENTITY", "verify"),
            same("ssl_mode=VERIFY_IDENTITY", "verify"),
            same("SSL_MODE=REQUIRED", "verify stricter(ssl-mode=REQUIRED)"),
            ("ssl_mode=DISABLED", "off", "off plaintext"),
            same("useSSL=true", "verify"),
            same("requireSSL=true", "verify"),
            same("verifyServerCertificate=true", "verify"),
            same("sslaccept=strict", "verify"),
            same("tls=true", "verify"),
            same("ssl={\"rejectUnauthorized\":true}", "verify"),
            same("useSSL=false&sslMode=VERIFY_IDENTITY", "verify"),
            same("ssl-mode=REQUIRED", "verify stricter(ssl-mode=REQUIRED)"),
            same("sslMode=VERIFY_CA", "verify stricter(sslMode=VERIFY_CA)"),
            same(
                "useSSL=odd",
                "verify stricter(a useSSL value Dbento does not know)",
            ),
            same(
                "requireSSL=odd",
                "verify stricter(a requireSSL value Dbento does not know)",
            ),
            same(
                "ssl-mode=odd",
                "verify stricter(an ssl-mode value Dbento does not know)",
            ),
            same(
                "sslMode=odd",
                "verify stricter(an sslMode value Dbento does not know)",
            ),
            same(
                "tls=odd",
                "verify stricter(a tls value Dbento does not know)",
            ),
            same(
                "ssl=odd",
                "verify stricter(an ssl value Dbento does not know)",
            ),
            same(
                "sslaccept=odd",
                "verify stricter(an sslaccept value Dbento does not know)",
            ),
            same(
                "verifyServerCertificate=odd",
                "verify stricter(a verifyServerCertificate value Dbento does not know)",
            ),
            same("tls=skip-verify", "verify stricter(tls=skip-verify)"),
            same(
                "ssl={\"rejectUnauthorized\":false}",
                "verify stricter(ssl={\"rejectUnauthorized\":false})",
            ),
            same(
                "ssl=%7B%22rejectUnauthorized%22%3Afalse%7D",
                "verify stricter(ssl={\"rejectUnauthorized\":false})",
            ),
            same(
                "useSSL=true&trustServerCertificate=true",
                "verify stricter(trustServerCertificate=true)",
            ),
            same(
                "trustServerCertificate=true",
                "ignored(trustServerCertificate)",
            ),
            same(
                "verifyServerCertificate=false",
                "ignored(verifyServerCertificate)",
            ),
            (
                "ssl-mode=PREFERRED",
                "optional(ssl-mode=PREFERRED)",
                "stricter(ssl-mode=PREFERRED)",
            ),
            ("useSSL=false", "off", "off plaintext"),
            (
                "useSSL=false&trustServerCertificate=true",
                "off ignored(trustServerCertificate)",
                "off plaintext ignored(trustServerCertificate)",
            ),
        ],
    );
}

#[test]
fn no_part_of_a_password_shows() {
    let userinfo = [
        "postgres://app:{}@db.co:5432/shop",
        "postgres://app:{}@h1:1,h2:2/shop",
        "postgres://app:{}@/shop?host=/cloudsql/x",
        "postgres://app:{}@%2Fvar%2Frun/shop",
        "mysql://app:{}@db.co/shop",
    ];
    let options = [
        "postgres://h/shop?user=app&password={}",
        "postgres://h1,h2/shop?user=app&password={}",
        "postgres:///shop?host=h&user=app&password={}",
        "postgres://h:5432/shop?password={}&user=app",
        "mysql://db.co/shop?user=app&password={}",
    ];
    for pw in passwords() {
        for (ix, form) in userinfo.iter().chain(&options).enumerate() {
            let (raw, safe) = (form.replace("{}", &pw), form.replace("{}", &encoded(&pw)));
            assert_eq!(leaks(&raw, &pw), Vec::<String>::new(), "{raw}");
            assert_eq!(leaks(&safe, &pw), Vec::<String>::new(), "{safe}");
            assert_eq!(secret(&safe).as_deref(), Some(pw.as_str()), "{safe}");
            if ix < userinfo.len() {
                assert!(
                    secret(&raw).is_none_or(|s| s == pw),
                    "whole or refused: {raw}"
                );
            }
        }
    }
}

#[test]
fn names_and_places() {
    for (url, name) in [
        ("postgres://a@db.co/shop", Some("shop")),
        ("postgres://a@db.co/caf%C3%A9%20x", Some("caf--x")),
        ("mysql://a@db1.co/%C3%A9", Some("db1")),
        ("mysql://a@10.0.0.5", None),
        ("mysql://a@[::1]", None),
    ] {
        let c = read(url).unwrap().unwrap();
        assert_eq!(c.suggested_name.as_deref(), name, "{url}");
    }
    for (url, here) in [
        ("postgres://a@localhost/d", true),
        ("postgres://a@/d?host=/run/pg", true),
        ("postgres://a@db.co/d", false),
    ] {
        assert_eq!(read(url).unwrap().unwrap().on_this_machine(), here, "{url}");
    }
    assert_eq!(
        read("mariadb://a@h").unwrap().unwrap().spec.engine,
        Engine::Mysql
    );
}

#[test]
fn what_must_stay_out_of_a_visible_field() {
    for text in [
        "postgres://h",
        "x postgres://h",
        "jdbc:sqlserver://h;user=a",
        "mongodb+srv://h",
        "valkeys://h",
        "sqlite:a.db",
        "DB=duckdb:a",
        "file:a.db",
        "cockroachdb://u:p@h",
        "cockroachdb://u:p/q@h",
        "psql 'postgres://u:p@h/db'",
        "https://db.turso.io?authToken=x",
        "a\nredis://:p@h",
        "jdbc:postgresql:shop?password=x",
        " export DB='JDBC:oracle:thin:u/x@h'\n",
        // One such line among others is enough, whatever stands around it.
        "# db\nDATABASE_URL=\"jdbc:postgresql:shop?password=x\"",
        "PORT=5432\nexport DB='jdbc:postgresql:shop?password=x'\nUSER=app",
        "jdbc:postgresql:shop?password=x\nshop",
        "shop\r\n  sqlite:a.db\r\n",
        "shop\nDB=duckdb:a",
        "shop\nfile:a.db",
        // The closing quote may be missing or followed by more text.
        "DB=\"jdbc:postgresql:shop?password=x\" # shop",
        "shop\nDB='jdbc:postgresql:shop?password=x",
    ] {
        assert!(read(text).is_some(), "{text}");
    }
    for text in [
        "",
        "db.co",
        "https://db.turso.io",
        "redis:6379",
        "postgres:5432",
        "/var/run",
        "my-sqlite:x",
        "my-jdbc:x",
        "jdbc",
        "redis:6379\npostgres:5432",
        "HOST=redis:6379\nmy-jdbc:x",
        "see sqlite:x",
    ] {
        assert!(read(text).is_none(), "{text}");
    }
}

#[test]
fn a_login_is_seen_behind_a_user_name_that_holds_an_at_sign() {
    for form in [
        Engine::Postgres,
        Engine::Mysql,
        Engine::Mssql,
        Engine::Redis,
    ] {
        for text in [
            "ada@corp.com:Q9z@proxy",
            "ops@corp:Q9z@jump",
            "ops@corp:Q9z@jump:22",
            "'ada@corp.com:Q9z@db.co/shop'",
            "app:Q@9z@db.co",
        ] {
            let read = read_pasted_connection(text, form, PasteInto::Server);
            let error = read.expect("kept out").expect_err("read in two ways");
            assert_eq!(error, E::UnclearLogin, "{text}");
        }
        for text in [
            "git@host:path",
            "ops@jump",
            "ops@corp.com@jump",
            "2001:db8::7",
            "[::1]:5432",
            "db.co:5432",
            r"C:\data\a@b.db",
            r"C:\a@b\c@d.db",
            "ada.lovelace@corp.example",
            "db.corp.example",
        ] {
            let read = read_pasted_connection(text, form, PasteInto::Server);
            assert!(read.is_none(), "{text}");
        }
    }
}

const EVERY_ENGINE: [Engine; 11] = [
    Engine::Postgres,
    Engine::Mysql,
    Engine::Mssql,
    Engine::Sqlite,
    Engine::Duckdb,
    Engine::Redis,
    Engine::Mongodb,
    Engine::Libsql,
    Engine::Surrealdb,
    Engine::Dynamodb,
    Engine::S3,
];

// A URL copied from behind its scheme reads as the same login without the slashes.
#[test]
fn a_login_copied_with_its_slashes_is_read_as_the_one_without() {
    for form in EVERY_ENGINE {
        for (text, bare) in [
            ("//app:Q9z@db.co/shop", "app:Q9z@db.co/shop"),
            ("//app:Q9z@db.co", "app:Q9z@db.co"),
            ("'//app:Q9z@db.co'", "'app:Q9z@db.co'"),
            ("///app:Q9z@db.co", "app:Q9z@db.co"),
            ("//app:Q9/z@db.co", "app:Q9/z@db.co"),
            ("//ada@corp.com:Q9z@db.co", "ada@corp.com:Q9z@db.co"),
            ("# db\n //app:Q9z@db.co/shop \n", "app:Q9z@db.co/shop"),
            ("db.co\n//app:Q9z@db.co", "db.co\napp:Q9z@db.co"),
        ] {
            let read = |text| shown(read_pasted_connection(text, form, PasteInto::Server));
            assert_ne!(read(text), "None", "{form:?} {text}");
            assert_eq!(read(text), read(bare), "{form:?} {text}");
        }
    }
    let shop = shown(read("//app:Q9z@db.co/shop"));
    assert_eq!(shop, "postgres app@db.co:/shop pw=Q9z");
}

#[test]
fn a_login_copied_with_its_slashes_is_no_file() {
    for form in EVERY_ENGINE {
        for text in [
            "//app:Q9z@db.co/shop",
            "//app:Q9z@db.co",
            "'//app:Q9z@db.co'",
            "///app:Q9z@db.co",
            "//app:Q9/z@db.co/shop",
            "//ada@corp.com:Q9z@db.co",
            "x.db\n  //app:Q9z@db.co/shop",
        ] {
            let read = read_pasted_connection(text, form, PasteInto::File);
            let error = read.expect(text).expect_err("no engine is named");
            assert_eq!(error, E::NoEngine, "{form:?} {text}");
        }
    }
}

#[test]
fn a_share_and_a_socket_folder_are_no_login() {
    for form in EVERY_ENGINE {
        for text in [
            "//server/share",
            "//server/share/a.db",
            "//ops@server/share/a.db",
            "/var/run/postgresql",
            "/run/x:y@z",
        ] {
            for into in [PasteInto::Server, PasteInto::File] {
                let read = read_pasted_connection(text, form, into);
                assert!(read.is_none(), "{form:?} {into:?} {text}");
            }
        }
        for text in [
            "//server/share/a:b@c.db",
            "'//server/share/a:b@c.db'",
            "///tmp/a:b@c.db",
            "/a:b@c.db",
            "a:b@c.db",
        ] {
            let read = read_pasted_connection(text, form, PasteInto::File);
            assert!(read.is_none(), "{form:?} {text}");
        }
    }
}

#[test]
fn a_password_option_of_an_unknown_scheme_stays_out_of_a_visible_field() {
    for text in [
        "cockroachdb://h:26257/shop?user=app&password=S3cret",
        "clickhouse://h/shop?password=S3cret",
        "redshift://h:5439/shop?PASSWORD=S3cret",
        "https://h:8443/?user=default&password=S3cret",
    ] {
        assert!(read(text).is_some(), "{text}");
    }
}

#[test]
fn a_jdbc_url_stays_out_of_a_visible_field_wherever_it_stands() {
    for text in [
        "# DB=jdbc:postgresql:shop?password=x",
        "spring.datasource.url=jdbc:postgresql:shop?password=x",
        "url: jdbc:postgresql:shop?password=x",
        "<url>JDBC:oracle:thin:scott/S3cret@h:1521/x</url>",
        "my-jdbc:x and jdbc:x",
        "see jdbc:x\nand sqlite:x",
    ] {
        assert!(read(text).is_some(), "{text}");
    }
    for text in [
        "my-jdbc:x",
        "my_jdbc:x",
        "ajdbc:x",
        "1jdbc:x",
        "\u{e9}jdbc:x",
    ] {
        assert!(read(text).is_none(), "{text}");
    }
}

#[test]
fn a_port_after_a_file_scheme_is_no_url() {
    for text in ["file:8080", "sqlite:8080", "DUCKDB:5432", "a\nfile:8080"] {
        assert!(read(text).is_none(), "{text}");
    }
    for text in ["file:8080.db", "file:", "file:8080\nsqlite:a.db"] {
        assert!(read(text).is_some(), "{text}");
    }
}

#[test]
fn wording() {
    let ignored = |named: &[&'static str], unnamed| UrlNote::Ignored {
        named: named.to_vec(),
        unnamed,
    };
    for (note, says) in [
        (
            ignored(&["options", "channel_binding"], 2),
            "Not used from the URL: options, channel_binding and 2 options Dbento does not know.",
        ),
        (
            ignored(&["options", "schema"], 0),
            "Not used from the URL: options and schema.",
        ),
        (
            ignored(&[], 1),
            "Not used from the URL: 1 option Dbento does not know.",
        ),
        (
            UrlNote::TlsStricter {
                asked: "sslmode=require",
            },
            "The URL asks for sslmode=require. Dbento also checks the server's certificate.",
        ),
        (
            UrlNote::TlsOptional {
                asked: "sslmode=prefer",
            },
            "sslmode=prefer makes TLS optional. On this machine Dbento connects without it.",
        ),
        (
            UrlNote::TlsOff,
            "TLS is off, as the URL asks. The password and data travel unencrypted.",
        ),
        (
            UrlNote::LoginOnlyTls,
            "Only the login is encrypted, as the URL asks.",
        ),
        (
            UrlNote::OtherHosts { count: 2 },
            "The URL names 2 more hosts. Only the first is used.",
        ),
        (
            UrlNote::OtherHosts { count: 1 },
            "The URL names 1 more host. Only the first is used.",
        ),
        (
            UrlNote::ClientFilesDropped,
            "The client certificate was cleared, because it needs TLS with Verify.",
        ),
        (
            UrlNote::Missing {
                fields: vec!["user"],
            },
            "The URL names no user. Fill it in before saving.",
        ),
        (
            UrlNote::Missing {
                fields: vec!["user", "database"],
            },
            "The URL names no user and no database. Fill them in before saving.",
        ),
        (
            UrlNote::PasswordPlaceholder,
            "The URL holds a placeholder for the password. Type the real one.",
        ),
        (
            UrlNote::PasswordAsWritten,
            "The password is not percent-encoded, so it was taken as written.",
        ),
    ] {
        assert_eq!(note.to_string(), says);
    }
    for (error, says) in [
        (
            E::NotAUrl,
            "The clipboard holds no connection URL Dbento can read.",
        ),
        (
            E::SeveralLines,
            "The clipboard holds more than one line. Copy only the URL.",
        ),
        (
            E::UnknownScheme,
            "Dbento does not know this kind of URL. Type the fields by hand.",
        ),
        (
            E::Unencoded,
            "The password seems to hold characters a URL must encode: write @ as %40, / as %2F, ? as %3F and # as %23, or type the fields by hand.",
        ),
        (E::BadHost, "The host in the URL is not valid."),
        (
            E::BadPort,
            "The port in the URL is not a number from 1 to 65535.",
        ),
        (
            E::BadEncoding { part: "database" },
            "The database in the URL is not valid percent-encoding.",
        ),
        (
            E::BadDatabaseIndex,
            "The database in the URL is not a number, as Redis needs.",
        ),
        (
            E::Socket,
            "The URL names a socket, which Dbento cannot use for this database.",
        ),
        (
            E::InMemory,
            "The URL names an in-memory database. Dbento needs a file.",
        ),
        (
            E::Refused,
            "Dbento cannot use this URL. Type the fields by hand.",
        ),
        (
            E::Unsupported {
                what: "MotherDuck databases",
            },
            "Dbento cannot open MotherDuck databases.",
        ),
        (
            E::UnclearEngine,
            "This connection string does not say which database it is for. If it is for SQL Server, choose SQL Server and paste it again. Otherwise type the fields by hand.",
        ),
        (
            E::OtherString,
            "Dbento cannot fill the form from this kind of connection string. Type the fields by hand.",
        ),
        (
            E::UnclearString,
            "The connection string can be read in more than one way. Copy it without quotes around it and with single backslashes, put a value that holds ; or a quote in double quotes, or type the fields by hand.",
        ),
        (
            E::NoEngine,
            "The text holds a login but does not say which database it is for. Put the scheme in front, such as postgres://, or type the fields by hand.",
        ),
        (
            E::UnclearLogin,
            "The login can be read in more than one way. Put the scheme in front, such as postgres://, and in the password write @ as %40, / as %2F, ? as %3F, # as %23 and % as %25.",
        ),
        (
            E::UnclearFile,
            "Options in a file URL start with ?. Write & in the path as %26 and ; as %3B, or type the path by hand.",
        ),
    ] {
        assert_eq!(error.to_string(), says);
    }
}

#[test]
fn a_socket_folder_keeps_its_colons_and_an_option_host_keeps_the_port() {
    check(&[
        (
            "postgres://app@/shop?host=/cloudsql/proj:eu-west1:db",
            "postgres app@/cloudsql/proj:eu-west1:db:/shop pw=-",
        ),
        (
            "postgres://app@%2Frun%2Fpg:5433/shop",
            "postgres app@/run/pg:5433/shop pw=-",
        ),
        (
            "postgres://app@h:5433/shop?host=/run/pg",
            "postgres app@/run/pg:5433/shop pw=-",
        ),
        (
            "mysql://app@h/shop?ssl=false",
            "mysql app@h:/shop pw=- off plaintext",
        ),
    ]);
    assert!(read("jdbc:sqlite:a.db").is_some());
}
