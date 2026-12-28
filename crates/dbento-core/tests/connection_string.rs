//! Pasted ADO.NET and ODBC connection strings, logins without a scheme, and text that is
//! neither. Every password here is invented.
use crate::connection_url::{encoded, leaked, passwords, shown};
use dbento_core::Engine::{self, Mongodb, Mssql, Mysql, Postgres, Redis, Sqlite};
use dbento_core::PasteInto::{self, File, Server};
use dbento_core::read_pasted_connection;

fn show(text: &str, form: Engine, into: PasteInto) -> String {
    shown(read_pasted_connection(text, form, into))
}

/// Every row on every form, pasted into a server and into a file field.
fn everywhere(rows: &[(&str, &str)]) {
    for (text, want) in rows {
        for form in [Postgres, Mssql, Mysql, Mongodb, Sqlite] {
            for into in [Server, File] {
                assert_eq!(show(text, form, into), *want, "{form:?} {into:?}: {text}");
            }
        }
    }
}

/// Every row in a server field of each of `forms`.
fn on(forms: &[Engine], rows: &[(&str, &str)]) {
    for (text, want) in rows {
        for form in forms {
            assert_eq!(show(text, *form, Server), *want, "{form:?}: {text}");
        }
    }
}

const AZURE: &str = "Server=tcp:shop.database.windows.net,1433;Initial Catalog=shop;Persist Security Info=False;User ID=app;Password=Q9z-one;MultipleActiveResultSets=False;Encrypt=True;TrustServerCertificate=False;Connection Timeout=30;";

#[test]
fn an_azure_string_fills_sql_server() {
    everywhere(&[(
        AZURE,
        "mssql app@shop.database.windows.net:1433/shop pw=Q9z-one verify ignored(Persist Security Info,MultipleActiveResultSets,Connect Timeout)",
    )]);
    let c = read_pasted_connection(AZURE, Postgres, Server);
    let c = c.unwrap().unwrap();
    assert_eq!(c.suggested_name.as_deref(), Some("shop"));
}

#[test]
fn a_login_without_a_scheme_fills_the_chosen_engine() {
    let text = "app:Q9z-one@db.co:6000/7";
    for (form, want) in [
        (Postgres, "postgres app@db.co:6000/7 pw=Q9z-one"),
        (Mysql, "mysql app@db.co:6000/7 pw=Q9z-one"),
        (Mssql, "mssql app@db.co:6000/7 pw=Q9z-one"),
        (Redis, "redis app@db.co:6000/7 pw=Q9z-one off plaintext"),
        (Mongodb, "NoEngine"),
        (Sqlite, "NoEngine"),
        (Engine::Libsql, "NoEngine"),
        (Engine::Surrealdb, "NoEngine"),
    ] {
        assert_eq!(show(text, form, Server), want, "{form:?}");
    }
}

#[test]
fn a_file_url_with_misplaced_options_is_refused() {
    everywhere(&[
        ("sqlite:///x.db&key=Q9z", "UnclearFile"),
        ("sqlite:///x.db;password=Q9z", "UnclearFile"),
        ("sqlite:x.db;password=Q9z", "UnclearFile"),
        ("jdbc:sqlite:x.db;password=Q9z", "UnclearFile"),
        ("duckdb:x.duckdb&key=Q9z", "UnclearFile"),
        ("file:x.db;key=Q9z", "UnclearFile"),
        ("sqlite:///x.db&key=Q9z?mode=ro", "UnclearFile"),
        // Encoded, or without a `=`, they belong to the path.
        ("sqlite:///R%26D=1/x.db", "sqlite /R&D=1/x.db pw=-"),
        ("sqlite:///a&b;c.db?mode=ro", "sqlite /a&b;c.db pw=- ro"),
    ]);
}

#[test]
fn an_odbc_string_fills_sql_server() {
    everywhere(&[
        (
            "Driver={ODBC Driver 18 for SQL Server};Server=tcp:h.co,1433;Database=shop;Uid=app;Pwd={a;b}}c'\"};Encrypt=yes;TrustServerCertificate=no;Connection Timeout=30;",
            "mssql app@h.co:1433/shop pw=a;b}c'\" verify ignored(Connect Timeout)",
        ),
        (
            "DRIVER=SQL Server;SERVER=h;UID=app;PWD=\"ab\"",
            "mssql app@h:/ pw=\"ab\"",
        ),
        (
            "Server=h;Uid=app;Pwd={a;Driver=b;c};Driver={SQL Server}",
            "mssql app@h:/ pw=a;Driver=b;c",
        ),
        ("Driver={SQL Server};Server=h;Pwd={ab", "UnclearString"),
        ("Driver={SQL Server};Server=h;Pwd={a}b}", "UnclearString"),
        (
            "Driver={MySQL ODBC 8.0 Unicode Driver};Server=h;Database=d;User=u;Password=Q9z",
            "OtherString",
        ),
    ]);
}

#[test]
fn a_string_that_fits_several_databases_needs_the_sql_server_form() {
    let text = "Server=h;Database=d;User Id=u;Password=Q9z";
    for form in [Postgres, Mysql, Redis, Mongodb, Sqlite] {
        on(&[form], &[(text, "UnclearEngine")]);
    }
    on(
        &[Mssql],
        &[
            (text, "mssql u@h:/d pw=Q9z"),
            ("data source=h;UID=u;pwd=Q9z", "mssql u@h:/ pw=Q9z"),
            ("Address=h;user=u;PWD=Q9z", "mssql u@h:/ pw=Q9z"),
            ("Addr=h;UserId=u;PWD=Q9z", "mssql u@h:/ pw=Q9z"),
            (
                "Network Address = h ; User Id = u ; Password = Q 9 z ;",
                "mssql u@h:/ pw=Q 9 z",
            ),
            (
                "Server=h;Database=d;Integrated Security=SSPI",
                "mssql @h:/d pw=- missing(user) ignored(Integrated Security)",
            ),
            ("Server=h,x;User=u", "BadPort"),
            ("Server=h,70000;User=u", "BadPort"),
            ("Server=a b;User=u", "BadHost"),
            ("Server=a/b;User=u", "BadHost"),
            ("Server=u@h;User=u", "BadHost"),
            ("User=u;Password=Q9z", "BadHost"),
            ("password=Q9z", "BadHost"),
        ],
    );
    on(&[Postgres], &[("password=Q9z", "UnclearEngine")]);
}

#[test]
fn one_certain_sign_makes_a_string_sql_server() {
    let rest = "User Id=u;Password=Q9z";
    for (sign, want) in [
        ("Server=h;Initial Catalog=d", "h:/d pw=Q9z"),
        ("Server=h;Encrypt=false", "h:/ pw=Q9z off login-only"),
        (
            "Server=h;Trust Server Certificate=true",
            "h:/ pw=Q9z ignored(trustServerCertificate)",
        ),
        (
            "Server=h;Multiple Active Result Sets=true",
            "h:/ pw=Q9z ignored(MultipleActiveResultSets)",
        ),
        (
            "Server=h;ApplicationIntent=ReadOnly",
            "h:/ pw=Q9z ignored(ApplicationIntent)",
        ),
        (
            "Server=h;MultiSubnetFailover=true",
            "h:/ pw=Q9z ignored(MultiSubnetFailover)",
        ),
        ("Server=TCP:h", "h:/ pw=Q9z"),
        ("Server=h,1433", "h:1433/ pw=Q9z"),
        ("Server=tcp:h, 1433", "h:1433/ pw=Q9z"),
        (
            "Server=.\\SQLEXPRESS,1444",
            "localhost:1444/ pw=Q9z ignored(instanceName)",
        ),
        ("Server=(local)", "localhost:/ pw=Q9z"),
        (
            "Server=x.database.windows.net",
            "x.database.windows.net:/ pw=Q9z",
        ),
        ("Server=::1,1433", "::1:1433/ pw=Q9z"),
        ("Server=[::1],1433", "::1:1433/ pw=Q9z"),
    ] {
        everywhere(&[(&format!("{sign};{rest}"), &format!("mssql u@{want}"))]);
    }
    on(
        &[Mssql],
        &[
            ("Server=.;User=u", "mssql u@localhost:/ pw=-"),
            ("Server=::1;User=u", "mssql u@::1:/ pw=-"),
        ],
    );
    let pipe = "Unsupported { what: \"named pipes or LocalDB\" }";
    for server in [
        "np:h",
        "np:\\\\h\\pipe\\sql",
        "\\\\.\\pipe\\sql",
        "LPC:h",
        "(localdb)\\MSSQLLocalDB",
        "(LocalDB)",
    ] {
        everywhere(&[(&format!("Server={server};Encrypt=true;{rest}"), pipe)]);
    }
}

#[test]
fn known_words_are_named_and_unknown_ones_counted() {
    on(
        &[Mssql],
        &[
            (
                "Server=h;User=u;trusted_connection=no;timeout=3;connect timeout=4;app=x;POOLING=no;Workstation ID=w;Authentication=x;HostNameInCertificate=c;Min Pool Size=1;Packet Size=2;Zed=Q9z;Q9z=1",
                "mssql u@h:/ pw=- ignored(Integrated Security,Connect Timeout,Application Name,Pooling,Workstation ID,Authentication,HostNameInCertificate,Min Pool Size,Packet Size+2)",
            ),
            // An unknown word in front is an option too, not the name of a variable.
            (
                "Provider=MSOLEDBSQL;Server=h;User=u;Password=Q9z",
                "mssql u@h:/ pw=Q9z ignored(+1)",
            ),
        ],
    );
}

#[test]
fn strings_of_other_databases_are_refused() {
    everywhere(&[
        ("Host=h;Username=u;Password=Q9z;Database=d", "OtherString"),
        ("Server=h;Port=3306;Uid=u;Pwd=Q9z", "OtherString"),
        ("Server=h;Uid=u;Pwd=Q9z;SSL Mode=Required", "OtherString"),
        ("Server=h;Uid=u;Pwd=Q9z;SslMode=None", "OtherString"),
        (
            "Server=h;User=u;Pwd=Q9z;Allow User Variables=1",
            "OtherString",
        ),
        ("Filename=x.db;Password=Q9z", "OtherString"),
        ("Server=h;User=u;Pwd=Q9z;Search Path=x", "OtherString"),
        (
            "host=h port=5432 dbname=d user=u password=Q9z",
            "OtherString",
        ),
        ("host = h password = 'Q9z x'", "OtherString"),
        ("user=u password=Q9z hostaddr=10.0.0.1", "OtherString"),
        ("dbname=d sslrootcert=x password=Q9z", "OtherString"),
        // A foreign word beats a certain sign of SQL Server.
        ("Host=h;Encrypt=true;Password=Q9z", "OtherString"),
    ]);
    on(
        &[Postgres, Mssql],
        &[
            ("psql \"host=h password=Q9z\"", "OtherString"),
            ("psql host=h password=Q9z", "OtherString"),
        ],
    );
}

#[test]
fn a_string_with_two_readings_is_refused() {
    everywhere(&[
        ("Server=h,1;User=u;Password=\"Q9z", "UnclearString"),
        ("Server=h,1;User=u;Password='Q9z", "UnclearString"),
        ("Server=h,1;User=u;Password=\"Q9\"z", "UnclearString"),
        ("Server=h,1;User=u;Password=Q9;z", "UnclearString"),
        ("Server=h,1;User=u;Password==Q9z", "UnclearString"),
        ("Server=h,1;User=u;Password=Q;Pwd=9z", "UnclearString"),
        ("Server=h,1;User=u;Uid=v", "UnclearString"),
        ("Server=h,1;Data Source=i", "UnclearString"),
        ("Server=h,1;Database=a;Initial Catalog=b", "UnclearString"),
        ("Server=h,1 User=u Password=Q9z", "UnclearString"),
        ("Server=h,1;User=u;=Q9z", "UnclearString"),
    ]);
    on(
        &[Postgres, Mssql],
        &[
            (
                "\"Default\": \"Server=h,1;User=u;Password=Q9z\"",
                "UnclearString",
            ),
            (
                "<add connectionString=\"Server=h,1;Password=Q9z\" />",
                "UnclearString",
            ),
        ],
    );
}

#[test]
fn a_string_with_json_quotes_or_a_named_password_is_refused() {
    on(
        &[Postgres, Mssql],
        &[
            (
                r#""Server=.\\SQLEXPRESS;Database=shop;User ID=app;Password=Q9z""#,
                "UnclearString",
            ),
            // A path in one value does not hide a password named after it.
            ("Server=h,1;Database=/x,password: Q9z", "UnclearString"),
        ],
    );
}

#[test]
fn quoted_values_and_placeholders() {
    everywhere(&[
        (
            "Server=h,1;User='o''b';Password=\"a;\"\"b'\"",
            "mssql o'b@h:1/ pw=a;\"b'",
        ),
        ("Server=h,1;User=u;Password={ab}", "mssql u@h:1/ pw={ab}"),
        ("Server=h,1;User=u;Password=a'b", "mssql u@h:1/ pw=a'b"),
        ("Server=h,1;User=u;Password=a%40b", "mssql u@h:1/ pw=a%40b"),
        (
            "Server=h,1;User=u;Password={your_password}",
            "mssql u@h:1/ pw=- placeholder",
        ),
        (
            "Driver={SQL Server};Server=h,1;Uid=u;Pwd={your_password_here}",
            "mssql u@h:1/ pw=- placeholder",
        ),
        (
            "Server=h,1;User=u;Password=your_password",
            "mssql u@h:1/ pw=your_password",
        ),
    ]);
}

#[test]
fn a_string_is_read_out_of_a_variable_and_quotes() {
    let want = "mssql u@h:1/ pw=Q9z";
    everywhere(&[
        ("DB=\"Server=h,1;User=u;Password=Q9z\"", want),
        ("# main\nexport DB='Server=h,1;User=u;Password=Q9z'\n", want),
        ("CONN=Server=h,1;User=u;Password=Q9z", want),
        ("`Server=h,1;User=u;Password=Q9z`", want),
        ("Server=h,1;User=u;Password=Q9z\nx", "SeveralLines"),
        ("x\nServer=h,1;User=u;Password=Q9z", "SeveralLines"),
    ]);
    on(&[Postgres], &[("# password=Q9z\ndb.co", "NotAUrl")]);
}

#[test]
fn a_url_stays_a_url_whatever_words_it_holds() {
    everywhere(&[
        (
            "jdbc:sqlserver://h;user=sa;password=Q9z",
            "mssql sa@h:/ pw=Q9z",
        ),
        (
            "DB='jdbc:sqlserver://h;user=sa;password=Q9z'",
            "mssql sa@h:/ pw=Q9z",
        ),
        (
            "Server=postgres://u:Q9z@h/d?user=x",
            "postgres u@h:/d pw=Q9z",
        ),
        ("https://h/?mail=a@b.com", "None"),
        ("mysql://u:Q9@z@h/db", "mysql u@h:/db pw=Q9@z"),
        (
            "mongodb://u:Q9z@h1:1,h2:2/db",
            "mongodb mongodb://u@h1:1,h2:2/db pw=Q9z",
        ),
    ]);
    // A password that looks like a URL is still a password.
    everywhere(&[
        (
            "Password=redis://Q9z;Server=h,1",
            "mssql @h:1/ pw=redis://Q9z missing(user)",
        ),
        ("Server=https://h;User=u;Pwd=Q9z;Encrypt=true", "BadHost"),
    ]);
}

#[test]
fn a_login_that_can_be_read_in_two_ways_is_refused() {
    on(
        &[Postgres, Mysql, Mssql, Redis, Mongodb],
        &[
            ("u:Q9@z@h/db", "UnclearLogin"),
            ("u:Q9z@h/db@x", "UnclearLogin"),
            ("u:Q9/z@h", "UnclearLogin"),
            ("u:Q9?z@h", "UnclearLogin"),
            ("u:Q9#z@h", "UnclearLogin"),
            ("u:Q9%40z@h", "UnclearLogin"),
            ("u%40x:Q9z@h", "UnclearLogin"),
            ("u:Q9 z@h", "UnclearLogin"),
            ("DB=u:Q9z@h", "UnclearLogin"),
            ("u:Q9z@h\nx", "SeveralLines"),
        ],
    );
    on(
        &[Postgres, Mysql, Mssql, Redis],
        &[
            ("u:Q9z@h1,h2/db", "NoEngine"),
            ("u:Q9z@h1:1,h2:2/1", "NoEngine"),
            ("u:Q9z@h:x", "BadPort"),
            ("u:Q9z@h!", "BadHost"),
        ],
    );
    on(
        &[Postgres],
        &[
            ("'u:Q9z@h/db'", "postgres u@h:/db pw=Q9z"),
            ("u:100%@h/db", "postgres u@h:/db pw=100% as-written"),
            ("u:a:b@[::1]:5/db", "postgres u@::1:5/db pw=a:b"),
            (":Q9z@h/db", "postgres @h:/db pw=Q9z missing(user)"),
            (
                "u:Q9z@h/db?sslmode=verify-full",
                "postgres u@h:/db pw=Q9z verify",
            ),
        ],
    );
    on(
        &[Mssql],
        &[
            ("sa:Q9z@h,1433/db", "mssql sa@h:1433/db pw=Q9z"),
            (
                "sa:Q9z@h\\INST,1433",
                "mssql sa@h:1433/ pw=Q9z ignored(instanceName)",
            ),
        ],
    );
}

#[test]
fn ordinary_text_lands() {
    everywhere(&[
        ("", "None"),
        ("db.co", "None"),
        ("user@host", "None"),
        ("git@host:path", "None"),
        ("/run/x:y@z", "None"),
        ("C:\\a@b", "None"),
        ("C:/a@b", "None"),
        ("::1", "None"),
        ("[fe80::1]:5432", "None"),
        ("h:1", "None"),
        ("h,1433", "None"),
        ("H\\INST", "None"),
        ("Server=h", "None"),
        ("x=1;y=2", "None"),
    ]);
    for form in [Sqlite, Engine::Duckdb, Postgres] {
        for text in [
            "/a/b@c.db",
            "a:b@c.db",
            "/d/x;password=1.db",
            "/R&D=1/x.db",
            "C:\\x=y.db",
        ] {
            assert_eq!(show(text, form, File), "None", "{form:?}: {text}");
        }
    }
    // In a server field the same words are a secret.
    on(
        &[Sqlite, Postgres],
        &[("/d/x;password=1.db", "UnclearString")],
    );
}

#[test]
fn a_password_behind_another_separator_never_shows() {
    everywhere(&[
        ("Server=h,1;User=u;Database=d,Password=Q9z", "UnclearString"),
        ("Server=h,1;User=u,Password=Q9z", "UnclearString"),
        ("Server=h,1;User=u;Database=d&pwd=Q9z", "UnclearString"),
        ("Server=h,1;User=u;Database=d|Password=Q9z", "UnclearString"),
        (
            "Server=h,1;User=u;Database=d,DB_PASSWORD=Q9z",
            "UnclearString",
        ),
        ("Server=h,Password=Q9z", "UnclearString"),
        // In quotes it is plainly part of the value.
        (
            "Server=h,1;User=u;Database=\"d,x=1\";Password='a,Password=b'",
            "mssql u@h:1/d,x=1 pw=a,Password=b",
        ),
    ]);
}

#[test]
fn a_password_behind_a_server_is_refused() {
    on(
        &[Postgres, Mssql, Redis, Sqlite],
        &[
            (
                "x.redis.cache.windows.net:6380,password=Q9z=,ssl=True",
                "OtherString",
            ),
            ("h:5432/shop?user=u&password=Q9z", "OtherString"),
            ("h/shop?password=Q9z", "OtherString"),
            ("h&password=Q9z", "OtherString"),
            ("h|pwd=Q9z", "OtherString"),
            // Read as a login, the end of the password would be the host.
            ("h:6380,password=Q9@z", "OtherString"),
            ("https://h/?mail=a&pwd=Q9z", "OtherString"),
            ("h,1433", "None"),
        ],
    );
}

#[test]
fn a_string_with_escapes_is_refused() {
    everywhere(&[
        (r#""Server=h,1;User=u;Password=Q9\\z""#, "UnclearString"),
        (r#""Server=h,1;User=u;Password=\"Q9z\"""#, "UnclearString"),
        (r#""Server=h,1;User=u;Password=Q9\u0026z""#, "UnclearString"),
        (r#"DB="Server=h\\I,1;User=u;Password=Q9z""#, "UnclearString"),
        (
            r"Server=h\I,1;User=u;Password=Q9\z",
            r"mssql u@h:1/ pw=Q9\z ignored(instanceName)",
        ),
        (
            r"'Server=h\I,1;User=u;Password=Q9\z'",
            r"mssql u@h:1/ pw=Q9\z ignored(instanceName)",
        ),
    ]);
}

#[test]
fn a_login_in_a_file_url_is_refused() {
    everywhere(&[
        ("sqlite+pysqlcipher://:Q9z@/x.db", "Refused"),
        ("sqlite://u:Q9z@h/x.db", "Refused"),
        ("sqlite://u@h/x.db", "Refused"),
        ("duckdb://us:Q9/z@h/x.duckdb", "Refused"),
        ("sqlite://us:Q9?z@h/x.db", "Refused"),
        ("sqlite://us:Q9#z@h/x.db", "Refused"),
        ("sqlite:////a@b/x.db", "sqlite /a@b/x.db pw=-"),
        ("file:///a@b.db", "sqlite /a@b.db pw=-"),
        ("sqlite:a@b.db", "sqlite a@b.db pw=-"),
        ("sqlite://C:/a@b.db", "sqlite C:/a@b.db pw=-"),
        ("sqlite://x.db?key=Q9@z", "sqlite x.db pw=- ignored(key)"),
    ]);
}

#[test]
fn a_login_is_seen_beside_a_later_scheme() {
    on(
        &[Postgres],
        &[
            (
                "u:Q9z@h/db?x=https://a",
                "postgres u@h:/db pw=Q9z ignored(+1)",
            ),
            ("u:Q9://z/c@h", "UnclearLogin"),
            ("https://h/?mail=a@b.com", "None"),
            ("DB='https://h/?mail=a@b.com'", "None"),
        ],
    );
}

#[test]
fn a_named_password_alone_is_refused() {
    on(
        &[Postgres, Mssql, Mongodb, Sqlite],
        &[
            ("DB_PASSWORD=Q9z", "OtherString"),
            ("export PGPASSWORD='Q9z'", "OtherString"),
            ("password: Q9z", "OtherString"),
            ("password:Q9z", "OtherString"),
            ("Passwd : Q9z", "OtherString"),
            ("\"password\":\"Q9z\"", "OtherString"),
            ("\"password\": \"Q9@z\",", "OtherString"),
            ("\"db_pwd\": 5432", "OtherString"),
            ("mysql -h h --password=Q9z", "OtherString"),
            ("DB_HOST=h\nDB_PASSWORD=Q9z", "OtherString"),
            // A server may have such a name, and an empty value hides nothing.
            ("password", "None"),
            ("password:5432", "None"),
            ("db-password:5432", "None"),
            ("password:5432/shop", "None"),
            // A socket folder is a path, whatever its parts end in.
            ("/cloudsql/my-pwd:region:db", "None"),
            ("/cloudsql/my-pwd:region:db\npassword: Q9z", "OtherString"),
            ("/run/x,password=Q9z", "OtherString"),
            ("DB_PASSWORD=\nDB_HOST=h", "None"),
            ("\"password\": \"\"", "None"),
        ],
    );
    on(
        &[Postgres],
        &[("db_pwd:Q9z@h/db", "postgres db_pwd@h:/db pw=Q9z")],
    );
    for text in ["DB_PASSWORD=1.db", "a,password=1.db", "pwd: x.db"] {
        assert_eq!(show(text, Sqlite, File), "None", "{text}");
    }
}

#[test]
fn a_file_with_a_backslash_is_no_sql_server() {
    let file = "Data Source=data\\x.db;Password=Q9z";
    on(&[Sqlite, Engine::Duckdb], &[(file, "OtherString")]);
    on(&[Postgres, Mysql], &[(file, "UnclearEngine")]);
    on(&[Mssql], &[(file, "BadHost")]);

    let instance = "Server=h\\SQL$1;User=u;Password=Q9z";
    let fills = "mssql u@h:/ pw=Q9z ignored(instanceName)";
    on(&[Sqlite, Engine::Duckdb], &[(instance, "OtherString")]);
    on(&[Postgres, Mysql, Mssql], &[(instance, fills)]);
    // Any other sign is enough on every form.
    let encrypted = format!("{instance};Encrypt=true");
    everywhere(&[(
        &encrypted,
        "mssql u@h:/ pw=Q9z verify ignored(instanceName)",
    )]);
}

/// The secret a reading took, None when it was refused.
fn taken(text: &str, form: Engine) -> Option<String> {
    let c = read_pasted_connection(text, form, Server)?.ok()?;
    Some(c.password.map_or(String::new(), |p| p.expose().to_owned()))
}

#[test]
fn no_part_of_a_password_shows() {
    for pw in passwords() {
        let single = pw.replace('\'', "''");
        let double = pw.replace('"', "\"\"");
        let braced = pw.replace('}', "}}");
        for text in [
            format!("Server=h,1;User ID=app;Password='{single}';Encrypt=true"),
            format!("Password=\"{double}\";Server=h,1;User ID=app"),
            format!("Driver={{SQL Server}};Server=h;Uid=app;Pwd={{{braced}}};Database=d"),
        ] {
            for form in [Postgres, Mssql] {
                assert_eq!(taken(&text, form).as_deref(), Some(pw.as_str()), "{text}");
                for into in [Server, File] {
                    let read = read_pasted_connection(&text, form, into);
                    assert_eq!(leaked(read, &pw), Vec::<String>::new(), "{text}");
                }
            }
        }
        // Without quotes, or without a scheme, the password is whole or the text refused.
        for text in [
            format!("Server=h,1;User ID=app;Password={pw}"),
            format!("Server=h;User ID=app;Password={pw};Database=d"),
            format!("host=h user=app password={pw}"),
            format!("app:{pw}@db.co:5432/shop"),
            format!("app:{pw}@db.co"),
            format!("app:{pw}@h1,h2/shop"),
            format!("//app:{pw}@db.co/shop"),
            format!("app:{}@db.co/shop", encoded(&pw)),
            format!("sqlite:///x.db&key={pw}"),
            format!("duckdb:x.duckdb;key={pw}"),
            format!("Server=h,1;User ID=app;Database=d,Password={pw}"),
            format!("h:6380,password={pw},ssl=True"),
            format!("h:5432/shop?user=u&password={pw}"),
            format!("DB_PASSWORD={pw}"),
            format!("\"password\": \"{pw}\""),
            format!("sqlite://user:{pw}@h/x.db"),
        ] {
            for form in [Postgres, Mysql, Mssql, Redis, Mongodb, Sqlite] {
                let read = read_pasted_connection(&text, form, Server);
                assert_eq!(leaked(read, &pw), Vec::<String>::new(), "{form:?}: {text}");
                let taken = taken(&text, form);
                assert!(taken.is_none_or(|t| t == pw), "{form:?}: {text}");
            }
        }
    }
}
