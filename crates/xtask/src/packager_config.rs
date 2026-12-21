//! `cargo xtask packager-config`: the complete cargo-packager config for one build.
//!
//! cargo-packager's `--config` replaces the `Cargo.toml` section instead of merging it, so this
//! fills what cargo-packager would derive from the workspace and adds signing only from the
//! environment, keeping secrets out of the committed metadata.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail};
use serde_json::{Map, Value};

/// The package whose `[package.metadata.packager]` section is packaged.
pub const PACKAGE: &str = "dbento-app";
/// The folder holding the NSIS fragments, relative to the workspace root.
pub const NSIS_FRAGMENT_DIR: &str = "crates/dbento-app/packaging";
/// The NSIS fragments joined, in this order, into `nsis.preinstallSection`, relative to the
/// workspace root.
pub const NSIS_FRAGMENTS: [&str; 2] = [
    "crates/dbento-app/packaging/windows-file-associations.nsh",
    "crates/dbento-app/packaging/windows-path.nsh",
];
/// Environment variable holding the macOS code-signing identity.
pub const MACOS_IDENTITY_VAR: &str = "DBENTO_MACOS_SIGNING_IDENTITY";
/// Environment variable holding the Windows sign command.
pub const WINDOWS_SIGN_COMMAND_VAR: &str = "DBENTO_WINDOWS_SIGN_COMMAND";

/// Every spelling cargo-packager accepts for a generated setting, by section, with where the
/// value really comes from, as a phrase and its subject for the refusal message.
const GENERATED_KEYS: &[(&str, &[&str], (&str, &str))] = &[
    (
        "macos",
        &["signingIdentity", "signing-identity", "signing_identity"],
        ("set it through", MACOS_IDENTITY_VAR),
    ),
    (
        "windows",
        &[
            "signCommand",
            "sign-command",
            "sign_command",
            "certificateThumbprint",
            "certificate-thumbprint",
            "certificate_thumbprint",
        ],
        ("set it through", WINDOWS_SIGN_COMMAND_VAR),
    ),
    (
        "nsis",
        &[
            "preinstallSection",
            "preinstall-section",
            "preinstall_section",
        ],
        ("it is joined from the .nsh fragments in", NSIS_FRAGMENT_DIR),
    ),
];

/// Signing settings supplied by the environment; `None` means unsigned.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Signing {
    pub macos_identity: Option<String>,
    pub windows_sign_command: Option<String>,
}

impl Signing {
    /// Reads both variables through `get`; an unset or blank value means unsigned, since an
    /// absent CI secret expands to an empty string.
    pub fn from_vars(get: impl Fn(&str) -> Option<String>) -> Signing {
        let present = |name: &str| get(name).filter(|value| !value.trim().is_empty());
        Signing {
            macos_identity: present(MACOS_IDENTITY_VAR),
            windows_sign_command: present(WINDOWS_SIGN_COMMAND_VAR),
        }
    }
}

/// Builds the config from `cargo metadata --no-deps --format-version 1` output: the package's
/// packager section plus `name`, `version`, `binariesDir`, `outDir`, absolute icon, desktop
/// template, macOS plist and resource paths, `notices` appended to the resources, and signing
/// from `signing`, and `nsis_fragment` as `nsis.preinstallSection`.
/// Errors when the package or section is missing or the section already holds a generated
/// setting.
pub fn packager_config(
    metadata: &Value,
    target: Option<&str>,
    out_dir: &Path,
    notices: &Path,
    signing: &Signing,
    nsis_fragment: Option<&str>,
) -> anyhow::Result<Value> {
    let package = metadata["packages"]
        .as_array()
        .and_then(|packages| packages.iter().find(|p| p["name"] == PACKAGE))
        .with_context(|| format!("package {PACKAGE} not found in cargo metadata"))?;
    let Some(Value::Object(section)) = package["metadata"].get("packager") else {
        bail!("{PACKAGE} has no [package.metadata.packager] section");
    };
    let mut config = section.clone();

    for (name, keys, (how, source)) in GENERATED_KEYS {
        if let Some(found) = keys
            .iter()
            .find(|key| config.get(*name).and_then(|s| s.get(**key)).is_some())
        {
            bail!(
                "{name}.{found} must not be committed in [package.metadata.packager]; \
                 {how} {source}"
            );
        }
    }

    let field = |value: &Value, name: &str| {
        value[name]
            .as_str()
            .map(str::to_owned)
            .with_context(|| format!("cargo metadata lacks {name}"))
    };
    let manifest = field(package, "manifest_path")?;
    let manifest_dir = Path::new(&manifest)
        .parent()
        .context("manifest path has no directory")?;
    let mut binaries_dir = Path::new(&field(metadata, "target_directory")?).to_path_buf();
    if let Some(target) = target {
        binaries_dir.push(target);
    }
    binaries_dir.push("release");

    config.insert("name".into(), PACKAGE.into());
    config.insert("version".into(), field(package, "version")?.into());
    config.insert("binariesDir".into(), path_value(&binaries_dir));
    config.insert("outDir".into(), path_value(out_dir));

    // A raw --config file does not move cargo-packager into the crate, so relative icon
    // globs, the desktop template and the macOS plist fragment are anchored to the manifest
    // directory here.
    if let Some(Value::Array(icons)) = config.get_mut("icons") {
        for icon in icons {
            if let Some(path) = icon.as_str() {
                *icon = path_value(&manifest_dir.join(path));
            }
        }
    }
    if let Some(template) = config
        .get_mut("deb")
        .and_then(|deb| deb.get_mut("desktopTemplate"))
        && let Some(path) = template.as_str()
    {
        *template = path_value(&manifest_dir.join(path));
    }
    // cargo-packager resolves a deb file's source against its own cwd, so each key is
    // rebased on the manifest; the install path it maps to is left alone.
    if let Some(Value::Object(files)) = config.get_mut("deb").and_then(|deb| deb.get_mut("files")) {
        *files = std::mem::take(files)
            .into_iter()
            .map(|(src, dest)| (manifest_dir.join(&src).to_string_lossy().into_owned(), dest))
            .collect();
    }
    if let Some(plist) = config
        .get_mut("macos")
        .and_then(|macos| macos.get_mut("infoPlistPath"))
        && let Some(path) = plist.as_str()
    {
        *plist = path_value(&manifest_dir.join(path));
    }

    // Resources are anchored the same way; an object entry keeps its target and moves only
    // its source.
    if let Some(Value::Array(resources)) = config.get_mut("resources") {
        for resource in resources {
            let src = match resource {
                Value::Object(entry) => entry.get_mut("src"),
                other @ (Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::String(_)
                | Value::Array(_)) => Some(other),
            };
            if let Some(src) = src
                && let Some(path) = src.as_str()
            {
                *src = path_value(&manifest_dir.join(path));
            }
        }
    }

    // The notices are generated at package time, so they join the resources only here, after
    // anchoring, as the absolute path the caller already holds.
    let resources = config
        .entry("resources")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Value::Array(resources) = resources else {
        bail!("[package.metadata.packager] resources is not an array");
    };
    resources.push(path_value(notices));

    add_setting(
        &mut config,
        "macos",
        "signingIdentity",
        signing.macos_identity.as_deref(),
    )?;
    add_setting(
        &mut config,
        "windows",
        "signCommand",
        signing.windows_sign_command.as_deref(),
    )?;
    add_setting(&mut config, "nsis", "preinstallSection", nsis_fragment)?;
    Ok(Value::Object(config))
}

/// Merges `key` into the `section` object, creating the object only when there is a value.
/// Errors when the committed section is not a table, so a value is never dropped.
fn add_setting(
    config: &mut Map<String, Value>,
    section: &str,
    key: &str,
    value: Option<&str>,
) -> anyhow::Result<()> {
    let Some(value) = value else { return Ok(()) };
    let entry = config
        .entry(section)
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(object) = entry else {
        bail!(
            "[package.metadata.packager] {section} is not a table, so {section}.{key} cannot be set"
        );
    };
    object.insert(key.into(), value.into());
    Ok(())
}

fn path_value(path: &Path) -> Value {
    path.to_string_lossy().into_owned().into()
}

/// Replaces `path` with `contents`, readable only by the owner on unix regardless of any
/// earlier file's mode or the umask.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(contents)
}

/// The committed NSIS fragments read and joined with a newline, in `NSIS_FRAGMENTS` order.
/// Errors when a fragment cannot be read.
pub fn nsis_preinstall_section() -> anyhow::Result<String> {
    let fragments = NSIS_FRAGMENTS
        .iter()
        .map(|fragment| {
            let path = crate::workspace_root().join(fragment);
            std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(fragments.join("\n"))
}

/// Runs `cargo metadata`, reads the signing variables and the NSIS fragments, and writes the
/// config to `output`.
/// Errors unless `notices` is a file, so a package never ships without its notices.
pub fn run(
    out_dir: &Path,
    output: &Path,
    target: Option<&str>,
    notices: &Path,
) -> anyhow::Result<()> {
    if !notices.is_file() {
        bail!(
            "{} is not a file; run cargo xtask notices --out <file> first",
            notices.display()
        );
    }
    let out_dir = std::path::absolute(out_dir)?;
    let notices = std::path::absolute(notices)?;
    let metadata = crate::cargo_metadata()?;
    let signing = Signing::from_vars(|name| std::env::var(name).ok());
    let fragment = nsis_preinstall_section()?;
    let config = packager_config(
        &metadata,
        target,
        &out_dir,
        &notices,
        &signing,
        Some(&fragment),
    )?;
    let mut json = serde_json::to_vec_pretty(&config)?;
    json.push(b'\n');
    write_private(output, &json).with_context(|| format!("writing {}", output.display()))
}
