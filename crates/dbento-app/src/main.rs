//! The Dbento desktop app.

// A release build links as a Windows GUI program so no console opens beside the window;
// debug builds keep the console for their logs. Without a console, stdout and stderr
// writes are silently dropped unless the launcher redirected them.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![warn(clippy::wildcard_enum_match_arm)]
#![deny(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use dbento_app::app::{AppPaths, Services, start};
use dbento_app::launch::{self, Launch, LaunchError};
use dbento_app::os_open::{self, OpenQueue};
use dbento_app::ssh::SshContext;
use dbento_app::team::{self, TeamHooks};
use dbento_core::paths::{STATE_DIR_VAR, StatePaths};
use dbento_core::{
    KeychainStore, KeychainTokenStore, MemoryStore, MemoryTokenStore, SecretStore, SshEnv,
    TimedStore, TimedTokenStore, TokenStore,
};
use gpui_kit::AppContext;

fn main() {
    // The command line is settled before GPUI starts, so help, version and a bad path all
    // answer without a display.
    let target = match launch::parse(std::env::args_os().skip(1)) {
        Ok(Launch::Help) => return println!("{}", launch::USAGE),
        Ok(Launch::Version) => return println!("dbento-app {}", env!("CARGO_PKG_VERSION")),
        Ok(Launch::Open(target)) => target,
        Err(e @ LaunchError::UnknownFlag(_)) => {
            eprintln!("dbento-app: {e}\n\n{}", launch::USAGE);
            std::process::exit(2);
        }
        Err(e) => {
            eprintln!("dbento-app: {e}");
            std::process::exit(2);
        }
    };
    // GPUI waits forever for a Linux display that is not there, so say so and stop.
    #[cfg(target_os = "linux")]
    if !launch::has_display(|v| std::env::var_os(v)) {
        eprintln!("dbento-app needs a graphical display (WAYLAND_DISPLAY or DISPLAY is not set)");
        std::process::exit(1);
    }
    // `xtask app-bench` hands the app a job file; the bench then owns the whole process.
    #[cfg(feature = "bench")]
    if let Some(config) = std::env::var_os("DBENTO_APP_BENCH") {
        dbento_app::bench::main(config.into(), release_memory());
    }
    // DBENTO_STATE_DIR keeps a run's state apart, as `make demo` does.
    let state_paths = StatePaths::for_state_dir(std::env::var_os(STATE_DIR_VAR));
    // A panic that ends the app leaves a report there. Neither it nor a signal may leave a
    // ProxyCommand behind. A signal asks GPUI to quit, so the quit hooks keep what was typed,
    // flush settings and stop them.
    let crash_paths = state_paths.clone().map(AppPaths::from);
    dbento_app::exit::end_after_main_panic(leave_after_a_crash);
    dbento_app::exit::install_panic_hook(crash_paths.as_ref());
    let quit_requests = dbento_app::exit::quit_on_signals();
    let opens = OpenQueue::new();
    let (wake_tx, wake_rx) = async_channel::bounded::<()>(1);
    let app = gpui_kit::application().with_assets(dbento_app::ui::AppAssets);
    // Finder hands files over here, off any App: queue the path and wake the UI thread, never
    // blocking. A full channel already holds a wake.
    let incoming = opens.clone();
    app.on_open_urls(move |urls| {
        if incoming.push_urls(urls) {
            let _ = wake_tx.try_send(());
        }
    });
    app.run(move |cx| {
        // First, so what was typed is on disk before any other quit hook runs.
        dbento_app::quit_save::install(cx);
        dbento_app::theme::init_kit(cx);
        dbento_app::theme::install(cx);
        dbento_app::tokio_bridge::init(cx);
        os_open::install(opens.clone(), cx);
        cx.spawn(async move |cx| {
            while wake_rx.recv().await.is_ok() {
                cx.update(os_open::drain);
            }
        })
        .detach();
        quit_requests.serve(cx);
        // The real app follows outside edits to its workspace; test processes never ask to.
        dbento_app::workspace_reload::enable_watching(cx);
        // Only macOS hides the CLI in a bundle, so only there does the palette offer to link it.
        #[cfg(target_os = "macos")]
        if let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize) {
            cx.set_global(dbento_app::shell_link::ShellLinkPaths {
                exe,
                home: dirs::home_dir(),
            });
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let Some(state_paths) = state_paths else {
            eprintln!("dbento: no home directory for app state");
            return cx.quit();
        };
        let paths = AppPaths::from(state_paths.clone());
        // Connecting to the keychain can block, so it runs off the main thread; without
        // one, secrets live in memory for this run.
        let keychain =
            cx.background_spawn(async { (KeychainStore::new(), KeychainTokenStore::new()) });
        cx.spawn(async move |cx| {
            let (secrets, tokens) = keychain.await;
            let (store, secrets_in_memory): (Arc<dyn SecretStore>, bool) = match secrets {
                Ok(k) => (Arc::new(TimedStore::new(k)), false),
                Err(e) => {
                    eprintln!("dbento: keychain unavailable ({e}); secrets last until quit");
                    (Arc::new(MemoryStore::new()), true)
                }
            };
            // Team tokens get the same timeout, since sign-in, join and sign-out read them
            // outside the sync, and the same memory fallback lasting until quit.
            let tokens: Arc<dyn TokenStore> = match tokens {
                Ok(k) => Arc::new(TimedTokenStore::new(Arc::new(k), Duration::from_secs(10))),
                Err(e) => {
                    eprintln!("dbento: keychain unavailable ({e}); team sign-ins last until quit");
                    Arc::new(MemoryTokenStore::new())
                }
            };
            let services = Services {
                paths,
                store,
                env: Arc::new(|v| std::env::var(v).ok()),
                secrets_in_memory,
                ssh: SshContext::new(SshEnv::from_env(&state_paths), Some(state_paths.clone())),
                release_memory: release_memory(),
            };
            cx.update(|cx| {
                // The schedule's first tick waits for `start` to install the settings store.
                dbento_app::updates::install(
                    Some(services.paths.update_state.clone()),
                    dbento_app::updates::UpdateHooks::real(),
                    cx,
                );
                team::install(TeamHooks::new(tokens, state_paths), cx);
                // A path queued before the window existed opens at start; one that arrives
                // while the window opens is drained when it attaches.
                let target = os_open::launch_target(target, opens.take_latest());
                let opening = start(services, target, cx);
                cx.spawn(async move |cx| match opening.await {
                    Ok((window, shell)) => cx.update(|cx| {
                        os_open::attach(window, &shell, cx);
                        cx.activate(true);
                        #[cfg(feature = "crash-test")]
                        dbento_app::crash::on_purpose::crash(cx);
                    }),
                    Err(e) => {
                        eprintln!("dbento: {e}");
                        cx.update(|cx| cx.quit());
                    }
                })
                .detach();
            });
        })
        .detach();
    });
    if let Some(code) = dbento_app::exit::signalled() {
        std::process::exit(code);
    }
}

// Unwinding out of GPUI crashes again as it drops its windows, so a crash ends here. No exit
// handler runs, since the threads still at work may be using what one tears down.
fn leave_after_a_crash() -> ! {
    #[allow(unsafe_code)]
    // SAFETY: _exit takes only a code and has no preconditions.
    unsafe {
        libc::_exit(101)
    }
}

// glibc keeps freed heap pages in its arenas; trimming hands them back once results close.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn release_memory() -> Option<Arc<dyn Fn() + Send + Sync>> {
    #[allow(unsafe_code)]
    fn trim() {
        // SAFETY: malloc_trim takes only a pad size and has no preconditions.
        unsafe {
            libc::malloc_trim(0);
        }
    }
    Some(Arc::new(trim))
}

// Other allocators give no such call, so there is nothing to release.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn release_memory() -> Option<Arc<dyn Fn() + Send + Sync>> {
    None
}
