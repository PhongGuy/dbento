//! `dbento update`: checks the signed release feed and, when this copy is a standalone
//! download, replaces it in place. Every other install is pointed at the download page.

use std::path::{Path, PathBuf};

use dbento_core::update::{
    self, Available, CheckError, InstallError, InstallKind, InstallStamp, NotesError, Os, Product,
    Reason, UpdateConfig, plain_text,
};

use crate::Exit;
use crate::confirm::confirm;
use crate::interrupt::Interrupt;

/// The `update` arguments.
#[derive(clap::Args)]
pub(crate) struct UpdateArgs {
    /// Only report whether a newer release exists; exit 2 when one does.
    #[arg(long)]
    check: bool,
    /// Install without asking.
    #[arg(long)]
    yes: bool,
}

/// Checks for a newer release and installs it when this copy owns its install. Every failure
/// is reported here and maps to [`Exit::Failed`]; "available" under `--check` is [`Exit::Refused`].
pub(crate) async fn run(args: &UpdateArgs) -> Exit {
    let current = env!("CARGO_PKG_VERSION");
    println!("dbento {current}");
    // Before anything that waits, so an update another copy installs meanwhile is told apart.
    let kind = local_kind();
    let stamp = InstallStamp::of(&kind);
    let checked = match update::build_config(Product::Cli) {
        Ok(cfg) => update::check(&cfg).await.map(|a| (cfg, a)),
        Err(e) => Err(e),
    };
    // A release published without a manifest has nothing to offer yet.
    let (cfg, available) = match checked {
        Ok((cfg, Some(a))) => (cfg, a),
        Ok((_, None)) | Err(CheckError::Http(404)) => {
            println!("dbento {current} is up to date");
            return Exit::Ok;
        }
        Err(e) => {
            eprintln!("error: {e}");
            return Exit::Failed;
        }
    };
    let version = available.version();
    println!("dbento {version} is available");
    println!("Release notes: {}", update::release_notes_url(version));
    if args.check {
        return Exit::Refused;
    }
    print_notes(&available).await;
    match kind {
        InstallKind::NotOwned(reason) => {
            println!("This dbento is not updated in place: {reason}.");
            println!("Download page: {}", cfg.download_page());
            Exit::Ok
        }
        kind => install(&cfg, &available, (&kind, &stamp), args.yes).await,
    }
}

// Prints what changed since this version, newest first. The notes are a courtesy: a failure to
// load them is one line and never stops the offer. Every printed text passes through plain_text,
// so no terminal control from the server or an error message reaches stdout.
async fn print_notes(available: &Available) {
    let notes = match update::release_notes(available).await {
        Ok(notes) => notes,
        Err(NotesError::NotPublished) => return,
        Err(e) => {
            println!(
                "Release notes couldn't be loaded: {}",
                plain_text(&e.to_string())
            );
            return;
        }
    };
    let between = notes.between(env!("CARGO_PKG_VERSION"));
    for entry in between.releases() {
        let date = entry
            .date()
            .map(|d| format!(" ({})", plain_text(d)))
            .unwrap_or_default();
        println!();
        println!("What's new in {}{date}", plain_text(entry.version()));
        if let Some(intro) = entry.intro() {
            println!("  {}", plain_text(intro));
        }
        for group in entry.groups() {
            println!("  {}", plain_text(group.title()));
            for item in group.items() {
                let pr = item.pr().map(|n| format!(" (#{n})")).unwrap_or_default();
                println!("    - {}{pr}", plain_text(item.text()));
                for issue in item.issues() {
                    let number = issue
                        .number()
                        .map(|n| format!(" (#{n})"))
                        .unwrap_or_default();
                    println!("      - {}{number}", plain_text(issue.text()));
                }
            }
        }
    }
    if between.older_on_release_page() {
        println!();
        println!(
            "Older changes are on the release page: {}",
            update::RELEASES_URL
        );
    }
}

// Downloads beside the binary and swaps it in, after the user agrees (or `--yes`).
async fn install(
    cfg: &UpdateConfig,
    available: &Available,
    (kind, stamp): (&InstallKind, &InstallStamp),
    yes: bool,
) -> Exit {
    let version = available.version();
    if !kind.accepts(available.format()) {
        eprintln!("error: the release does not ship a standalone dbento for this install");
        println!("Download page: {}", cfg.download_page());
        return Exit::Failed;
    }
    let interrupt = match Interrupt::install() {
        Ok(interrupt) => interrupt,
        Err(e) => {
            eprintln!("error: cannot handle Ctrl-C: {e}");
            return Exit::Failed;
        }
    };
    if !confirm(&format!("Install dbento {version}?"), yes, &interrupt).await {
        println!("Nothing changed.");
        return Exit::Ok;
    }
    match replace(available, kind, stamp).await {
        Ok(()) => {
            println!("Installed dbento {version}.");
            Exit::Ok
        }
        Err(e) => {
            eprintln!("error: {e}");
            println!("Download page: {}", cfg.download_page());
            Exit::Failed
        }
    }
}

// Downloads the release and puts it in place; the error is a message for the user.
async fn replace(
    available: &Available,
    kind: &InstallKind,
    stamp: &InstallStamp,
) -> Result<(), String> {
    let dir = update::staging_dir(kind).map_err(|e| e.to_string())?;
    update::check_replaceable(kind, stamp).map_err(says)?;
    let staged = update::download(available, &dir, |_, _| {})
        .await
        .map_err(|e| e.to_string())?;
    update::install(kind, staged, stamp).map(drop).map_err(says)
}

// Another copy may have installed the same release, which the next run then finds.
fn says(e: InstallError) -> String {
    if let InstallError::Replaced(path) = &e {
        return format!(
            "{} was changed meanwhile; run `dbento update` again",
            path.display()
        );
    }
    e.to_string()
}

// The install this binary runs from; a debug build is always a source build, so a test binary
// never replaces itself.
fn local_kind() -> InstallKind {
    let (Some(os), Ok(exe)) = (Os::current(), std::env::current_exe()) else {
        return InstallKind::NotOwned(Reason::Unrecognised);
    };
    let appimage = std::env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    kind_at(&exe, os, update::RELEASE_BUILD, appimage.as_deref())
}

// Classifies the install `exe` leads to, through any link.
fn kind_at(exe: &Path, os: Os, release_build: bool, appimage: Option<&Path>) -> InstallKind {
    let Ok(exe) = exe.canonicalize() else {
        return InstallKind::NotOwned(Reason::Unrecognised);
    };
    let app = if cfg!(windows) {
        "dbento-app.exe"
    } else {
        "dbento-app"
    };
    let sibling = exe.with_file_name(app).exists();
    update::install_kind(Product::Cli, os, release_build, &exe, appimage, sibling)
}

#[cfg(all(test, unix))]
mod link_tests {
    use super::*;

    // The app's shell command is a link into its bundle; replacing what it leads to would
    // break the app's signature.
    #[test]
    fn a_link_into_the_app_bundle_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let macos = dir.path().join("Dbento.app/Contents/MacOS");
        let bin = dir.path().join("home/.local/bin");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        // No dbento-app beside it, so the bundle path alone must be what refuses.
        std::fs::write(macos.join("dbento"), b"cli").unwrap();
        let link = bin.join("dbento");
        std::os::unix::fs::symlink(macos.join("dbento"), &link).unwrap();
        assert_eq!(
            kind_at(&link, Os::Macos, true, None),
            InstallKind::NotOwned(Reason::ShippedWithApp)
        );
        // The same file outside a bundle is one the updater may replace.
        let plain = bin.join("plain");
        std::fs::write(&plain, b"cli").unwrap();
        assert_eq!(
            kind_at(&plain, Os::Macos, true, None),
            InstallKind::Standalone(plain.canonicalize().unwrap())
        );
    }
}

#[cfg(test)]
mod changed_tests {
    use super::*;

    // Nothing listens at the download's address, so an attempt to fetch it would say so.
    #[tokio::test]
    async fn a_binary_another_copy_updated_is_refused_before_the_download() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("dbento");
        std::fs::write(&exe, b"old").unwrap();
        let kind = InstallKind::Standalone(exe.clone());
        let stamp = InstallStamp::of(&kind);
        std::fs::write(&exe, b"newer still").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a", listener.local_addr().unwrap());
        drop(listener);
        let entry = serde_json::json!({
            "url": url, "format": "binary", "size": 1, "sha256": "0".repeat(64),
        });
        let id = update::target_id(Product::Cli).unwrap();
        let manifest = serde_json::json!({"version": "99.0.0", "targets": {id: entry}});
        let page = Some("https://example.com/download");
        let cfg =
            update::build_config_with(Product::Cli, Some(&url), page, "unused", "0.0.1").unwrap();
        let available = update::evaluate(manifest.to_string().as_bytes(), &cfg)
            .unwrap()
            .unwrap();
        let refused = replace(&available, &kind, &stamp).await.unwrap_err();
        let says = format!(
            "{} was changed meanwhile; run `dbento update` again",
            exe.display()
        );
        assert_eq!(refused, says);
        assert_eq!(std::fs::read(&exe).unwrap(), b"newer still");
    }
}
