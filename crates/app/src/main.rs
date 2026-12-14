//! Baleya: a desktop launcher for modded Minecraft servers.

// On Windows, open no console window next to the app's own (debug builds
// keep it, for logs).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod appearance;
mod assets;
mod format;
mod icons;
mod pages;
mod prefs;
mod runtime;
mod state;
mod update;
mod widgets;
mod workspace;

use gpui_kit::*;

fn main() {
    // Baleya's executable doubles as the watchdog that stops servers if
    // Baleya is force-quit.
    baleya_core::guard::run_watchdog_if_asked();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();

    let launcher = match baleya_core::Launcher::new() {
        Ok(launcher) => launcher,
        Err(error) => {
            eprintln!("Baleya could not create its data folder: {error:#}");
            std::process::exit(1);
        }
    };

    gpui_kit::application()
        .with_assets(assets::AppAssets)
        // One window: closing it quits, on macOS too. Closing waits for
        // running servers to stop (see `Workspace`).
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx| {
            gpui_kit::init(cx);
            #[cfg(target_os = "macos")]
            {
                cx.bind_keys([KeyBinding::new("cmd-q", workspace::Quit, None)]);
                cx.set_menus([
                    Menu::new("Baleya").items([MenuItem::action("Quit Baleya", workspace::Quit)])
                ]);
            }
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1180.), px(760.)), cx)),
                window_min_size: Some(size(px(860.), px(560.))),
                // Only X11 reads this; Windows and macOS take the icon from
                // the executable.
                icon: image::load_from_memory(assets::ICON_PNG)
                    .ok()
                    .map(|icon| std::sync::Arc::new(icon.into_rgba8())),
                app_id: Some("baleya".into()),
                titlebar: Some(TitlebarOptions {
                    title: Some("Baleya".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let state = cx.new(|cx| {
                    let mut state = state::AppState::new(launcher.clone());
                    state.start_join_proxy(cx);
                    state.init_account(cx);
                    state.check_for_update(cx);
                    state
                });
                cx.new(|cx| workspace::Workspace::new(state, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
