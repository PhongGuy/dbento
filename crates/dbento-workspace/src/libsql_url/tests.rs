use super::{UrlFault, canonical, check, display};

fn invalid(text: &str) -> &'static str {
    match check(text) {
        Err(UrlFault::Invalid(m)) => m,
        Err(UrlFault::Secret(m)) => panic!("{text}: secret, not invalid: {m}"),
        Ok(()) => panic!("{text}: accepted"),
    }
}

fn secret(text: &str) -> &'static str {
    match check(text) {
        Err(UrlFault::Secret(m)) => m,
        Err(UrlFault::Invalid(m)) => panic!("{text}: invalid, not secret: {m}"),
        Ok(()) => panic!("{text}: accepted"),
    }
}

#[test]
fn the_three_schemes_load_and_name_one_canonical_origin() {
    for (text, want) in [
        (
            "libsql://app-acme.turso.io",
            "https://app-acme.turso.io:443",
        ),
        (
            "LIBSQL://App-Acme.Turso.io/",
            "https://app-acme.turso.io:443",
        ),
        (
            "https://app-acme.turso.io:443",
            "https://app-acme.turso.io:443",
        ),
        (
            "https://db.example:8443/proxy/v1/",
            "https://db.example:8443/proxy/v1",
        ),
        ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        ("http://localhost:8080/", "http://localhost:8080"),
        ("http://[::1]:8080", "http://[::1]:8080"),
    ] {
        assert!(check(text).is_ok(), "{text}");
        assert_eq!(canonical(text).as_deref(), Some(want), "{text}");
    }
}

#[test]
fn display_is_the_host_a_written_port_and_the_path() {
    for (text, want) in [
        ("libsql://app-acme.turso.io", "app-acme.turso.io"),
        ("https://app-acme.turso.io:443/", "app-acme.turso.io"),
        ("https://db.example:8443/proxy/", "db.example:8443/proxy"),
        ("http://127.0.0.1:8080", "127.0.0.1:8080"),
    ] {
        assert_eq!(display(text).as_deref(), Some(want), "{text}");
    }
}

#[test]
fn other_schemes_and_hostless_text_are_refused() {
    for text in [
        "ws://db.example",
        "wss://db.example",
        "file:///tmp/a.db",
        "libsql://",
        "https://",
        "db.example",
        "",
    ] {
        assert!(invalid(text).contains("libsql://"), "{text}");
        assert_eq!(canonical(text), None, "{text}");
        assert_eq!(display(text), None, "{text}");
    }
}

#[test]
fn plain_http_is_only_for_this_machine() {
    for text in [
        "http://db.example:8080",
        "http://10.0.0.5:8080",
        "http://[2001:db8::1]",
    ] {
        let m = invalid(text);
        assert!(m.contains("not this machine"), "{text}: {m}");
    }
}

#[test]
fn a_user_or_password_is_a_secret_and_never_quoted() {
    for text in [
        "libsql://hunter2@db.example",
        "https://u:hunter2@db.example",
    ] {
        let m = secret(text);
        assert!(
            m.contains("keychain") && !m.contains("hunter2"),
            "{text}: {m}"
        );
    }
}

#[test]
fn an_auth_token_parameter_is_a_secret_in_any_case() {
    for text in [
        "libsql://db.example?authToken=hunter2",
        "https://db.example/?AUTHTOKEN=hunter2&tls=0",
        "https://db.example?a=1&authtoken=hunter2",
    ] {
        let m = secret(text);
        assert!(
            m.contains("authToken") && m.contains("keychain"),
            "{text}: {m}"
        );
        assert!(!m.contains("hunter2"), "{text}: {m}");
    }
}

#[test]
fn tls_points_at_loopback_http_and_any_other_query_or_fragment_is_refused() {
    for text in ["libsql://db.example?tls=0", "libsql://db.example?TLS=1"] {
        assert!(invalid(text).contains("http://127.0.0.1"), "{text}");
    }
    for text in ["https://db.example?x=1", "https://db.example?"] {
        assert!(invalid(text).contains("query string"), "{text}");
    }
    assert!(
        invalid("https://db.example#f").contains("fragment"),
        "fragment"
    );
}

#[test]
fn the_scheme_is_judged_before_a_user() {
    assert!(
        invalid("ftp://hunter2@db.example").contains("libsql://"),
        "ftp with a user"
    );
}
