//! The resolved dependency graph: no aws-lc, OpenSSL or native-tls, one rustls, the pinned client
//! crates, no SurrealDB crate, and tiberius and mongodb from their patched copies in vendor/.
use std::collections::BTreeSet;
use std::process::Command;

/// The triples releases ship for, as about.toml lists them.
const RELEASE_TARGETS: [&str; 5] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
];

/// Every `name vX.Y.Z [(path)]` line `cargo tree` resolves for the workspace, on every target,
/// over normal, build and dev edges. Not `--offline`: a cold CI cache lacks the
/// platform-only crates `--target all` resolves, so cargo may fetch them here.
fn packages() -> BTreeSet<String> {
    packages_on(&["all"])
}

/// As `packages`, on the given target triples only.
fn packages_on(targets: &[&str]) -> BTreeSet<String> {
    let mut args = vec![
        "tree",
        // Plain text whatever CARGO_TERM_COLOR says, so the duplicate marker parses.
        "--color",
        "never",
        "--workspace",
        "--locked",
    ];
    for target in targets {
        args.extend(["--target", target]);
    }
    let out = Command::new(env!("CARGO"))
        .args(args)
        .args([
            "-e",
            "normal,build,dev",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .current_dir(xtask::workspace_root())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| l.trim_end_matches(" (*)").to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

fn named<'a>(packages: &'a BTreeSet<String>, name: &str) -> Vec<&'a str> {
    packages
        .iter()
        .map(String::as_str)
        .filter(|p| p.split(' ').next() == Some(name))
        .collect()
}

#[test]
fn no_forbidden_tls_stack_and_one_rustls() {
    let packages = packages();
    for name in [
        "aws-lc-rs",
        "aws-lc-sys",
        "openssl",
        "openssl-sys",
        "native-tls",
    ] {
        assert!(
            named(&packages, name).is_empty(),
            "{name}: {:?}",
            named(&packages, name)
        );
    }
    let rustls: BTreeSet<&str> = named(&packages, "rustls")
        .into_iter()
        .map(|p| p.split(' ').nth(1).unwrap())
        .collect();
    assert_eq!(rustls.len(), 1, "{rustls:?}");
}

#[test]
fn tiberius_resolves_to_the_vendored_copy() {
    let packages = packages();
    let tiberius = named(&packages, "tiberius");
    assert_eq!(tiberius.len(), 1, "{tiberius:?}");
    assert!(
        tiberius[0].starts_with("tiberius v0.13.0 (") && tiberius[0].ends_with("vendor/tiberius)"),
        "{}",
        tiberius[0]
    );
}

// The lock also holds backends that nothing links, each with an X11 client of its own and its own
// lost key releases, so a kit update could switch to one without the lock showing it.
#[test]
fn the_only_linux_backend_is_the_vendored_one() {
    let packages = packages_on(&RELEASE_TARGETS[..2]);
    let backends: Vec<_> = (packages.iter())
        .filter(|p| p.split(' ').next().unwrap().ends_with("linux") && p.starts_with("gpui"))
        .collect();
    assert_eq!(backends.len(), 1, "{backends:?}");
    assert!(
        backends[0].ends_with("vendor/gpui_platform_linux)"),
        "{backends:?}"
    );
}

#[test]
fn the_vendored_copy_keeps_its_licences_and_lists_its_patches() {
    let dir = xtask::workspace_root().join("vendor/tiberius");
    for file in ["LICENSE-MIT.txt", "LICENSE-APACHE.txt"] {
        assert!(dir.join(file).is_file(), "{file}");
    }
    let patches = std::fs::read_to_string(dir.join("DBENTO-PATCHES")).unwrap();
    assert!(
        patches.contains("P1") && patches.contains("#456"),
        "{patches}"
    );
    assert!(
        patches.contains("P3") && patches.contains("simple_query_items"),
        "{patches}"
    );
    assert!(
        patches.contains("P5") && patches.contains("#461") && patches.contains("exact-money"),
        "{patches}"
    );
    assert!(
        patches.contains("P6") && patches.contains("UTF-8"),
        "{patches}"
    );
    assert!(
        patches.contains("P4") && patches.contains("type_info"),
        "{patches}"
    );
}

#[test]
fn mongodb_resolves_once_to_the_vendored_copy_and_bson_at_its_pin() {
    let packages = packages();
    let mongodb = named(&packages, "mongodb");
    assert_eq!(mongodb.len(), 1, "{mongodb:?}");
    assert!(
        mongodb[0].starts_with("mongodb v3.9.1 (") && mongodb[0].ends_with("vendor/mongodb)"),
        "{}",
        mongodb[0]
    );
    assert_eq!(named(&packages, "bson"), ["bson v3.1.0"]);
}

#[test]
fn the_vendored_mongodb_keeps_its_licence_and_lists_its_patch() {
    let dir = xtask::workspace_root().join("vendor/mongodb");
    assert!(dir.join("LICENSE").is_file());
    let patches = std::fs::read_to_string(dir.join("DBENTO-PATCHES")).unwrap();
    assert!(
        patches.contains("P1")
            && patches.contains("MAX_REPLY_DEPTH")
            && patches.contains("MAX_BATCH_DEPTH"),
        "{patches}"
    );
    assert!(
        patches.contains("P3") && patches.contains("name_server"),
        "{patches}"
    );
    assert!(
        patches.contains("P4") && patches.contains("ServerAddress::Unix"),
        "{patches}"
    );
    assert!(
        patches.contains("\nP5\n") && patches.contains("seed_sockets"),
        "{patches}"
    );
}

#[test]
fn the_surrealdb_client_crates_resolve_at_their_pins_and_no_bsl_crate_does() {
    let packages = packages();
    assert_eq!(
        named(&packages, "tokio-tungstenite"),
        ["tokio-tungstenite v0.30.0"]
    );
    assert_eq!(named(&packages, "cbor4ii"), ["cbor4ii v1.2.5"]);
    assert_eq!(named(&packages, "half"), ["half v2.7.1"]);
    let bsl: Vec<&String> = packages
        .iter()
        .filter(|p| p.starts_with("surreal"))
        .collect();
    assert!(bsl.is_empty(), "{bsl:?}");
}

#[test]
fn the_redis_crate_resolves_once_at_its_pin() {
    assert_eq!(named(&packages(), "redis"), ["redis v1.8.4"]);
}

#[test]
fn the_aws_crates_resolve_once_at_their_pins() {
    let packages = packages();
    for (name, want) in [
        ("aws-sdk-dynamodb", "aws-sdk-dynamodb v1.141.0"),
        ("aws-sdk-s3", "aws-sdk-s3 v1.163.0"),
        ("aws-smithy-http-client", "aws-smithy-http-client v1.5.3"),
        ("aws-smithy-runtime-api", "aws-smithy-runtime-api v1.22.1"),
        ("aws-config", "aws-config v1.13.4"),
        ("aws-credential-types", "aws-credential-types v1.3.1"),
        ("aws-runtime", "aws-runtime v1.10.4"),
        ("aws-sdk-sts", "aws-sdk-sts v1.131.0"),
        ("aws-sdk-sso", "aws-sdk-sso v1.123.0"),
        ("aws-sdk-ssooidc", "aws-sdk-ssooidc v1.125.0"),
    ] {
        assert_eq!(named(&packages, name), [want], "{name}");
    }
    // credentials-login stays off: it would pull aws-sdk-signin, p256 and rand.
    assert!(
        named(&packages, "aws-sdk-signin").is_empty(),
        "{:?}",
        named(&packages, "aws-sdk-signin")
    );
}

#[test]
fn the_libsql_client_crates_resolve_once_at_their_pins_and_no_libsql_crate_does() {
    let packages = packages();
    for (name, want) in [
        ("hyper", "hyper v1.13.1"),
        ("hyper-util", "hyper-util v0.1.22"),
        ("http-body-util", "http-body-util v0.1.5"),
        ("tokio-rustls", "tokio-rustls v0.26.6"),
        ("ring", "ring v0.17.14"),
    ] {
        assert_eq!(named(&packages, name), [want], "{name}");
    }
    // The official clients would pull a second rustls and hide describe; reqwest is banned.
    // Names match exactly or by a dash prefix, so rusqlite's libsqlite3-sys stays allowed.
    let banned_name = |name: &str| {
        name == "libsql"
            || name.starts_with("libsql-")
            || name.starts_with("libsql_")
            || name == "turso"
            || name.starts_with("turso-")
            || name.starts_with("turso_")
    };
    // The kit's assets fetch through reqwest on wasm alone, so the ban covers what ships.
    let shipped = packages_on(&RELEASE_TARGETS);
    assert!(
        named(&shipped, "reqwest").is_empty(),
        "{:?}",
        named(&shipped, "reqwest")
    );
    let banned: Vec<&String> = packages
        .iter()
        .filter(|p| banned_name(p.split(' ').next().unwrap_or_default()))
        .collect();
    assert!(banned.is_empty(), "{banned:?}");
    assert!(
        !banned_name("libsqlite3-sys"),
        "the bundled SQLite of rusqlite is not a libsql crate"
    );
    assert!(
        !named(&packages, "libsqlite3-sys").is_empty(),
        "the exclusion is exercised against a crate the lock really holds"
    );
}

// The pilot is a separate workspace that the root patch does not reach, so it must
// repeat every vendored crate's patch or it silently builds the unpatched release.
#[test]
fn the_pilot_workspace_patches_every_crate_the_root_does() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let patches = |manifest: &str| -> BTreeSet<String> {
        let text = std::fs::read_to_string(root.join(manifest)).expect("read manifest");
        let doc: toml::Table = text.parse().expect("parse manifest");
        doc["patch"]["crates-io"]
            .as_table()
            .expect("a crates-io patch table")
            .keys()
            .cloned()
            .collect()
    };
    let root_patches = patches("Cargo.toml");
    let pilot_patches = patches("tools/dbento-pilot/Cargo.toml");
    let missing: Vec<_> = root_patches.difference(&pilot_patches).collect();
    assert!(missing.is_empty(), "the pilot does not patch {missing:?}");
}

// The core lifts prost 0.13's depth limit so pg_query can decode deep SQL on its large stack.
// Cargo lifts it for every user of that version, so nothing that decodes network data may be one.
#[test]
fn only_pg_query_decodes_with_the_prost_that_has_no_depth_limit() {
    let root = xtask::workspace_root();
    for lock in ["Cargo.lock", "tools/dbento-pilot/Cargo.lock"] {
        let text = std::fs::read_to_string(root.join(lock)).expect("read lock");
        let doc: toml::Table = text.parse().expect("parse lock");
        let packages = doc["package"].as_array().expect("packages");
        let version = |name: &str| -> Vec<&str> {
            packages
                .iter()
                .filter(|p| p["name"].as_str() == Some(name))
                .filter_map(|p| p["version"].as_str())
                .filter(|v| v.starts_with("0.13."))
                .collect()
        };
        // A dependency is listed as its bare name when the lock holds one version of it.
        let dependents = |name: &str, version: &str| -> Vec<&str> {
            let full = format!("{name} {version}");
            packages
                .iter()
                .filter(|p| {
                    let deps = p.get("dependencies").and_then(|d| d.as_array());
                    deps.into_iter()
                        .flatten()
                        .filter_map(|d| d.as_str())
                        .any(|d| d == name || d == full)
                })
                .filter_map(|p| p["name"].as_str())
                .collect()
        };
        let [prost] = version("prost")[..] else {
            panic!("{lock}: prost {:?}", version("prost"));
        };
        assert_eq!(
            dependents("prost", prost),
            ["dbento-core", "pg_query", "prost-build", "prost-types"],
            "{lock}"
        );
        let [types] = version("prost-types")[..] else {
            panic!("{lock}: prost-types {:?}", version("prost-types"));
        };
        assert_eq!(dependents("prost-types", types), ["prost-build"], "{lock}");
    }
}
