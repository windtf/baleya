//! Baleya: a desktop launcher for modded Minecraft servers.

mod appearance;
mod assets;
mod format;
mod icons;
mod pages;
mod prefs;
mod runtime;
mod state;
mod widgets;
mod workspace;

use gpui_kit::*;

fn main() {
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
        .run(move |cx| {
            gpui_kit::init(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1180.), px(760.)), cx)),
                window_min_size: Some(size(px(860.), px(560.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Baleya".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let state = cx.new(|_| state::AppState::new(launcher.clone()));
                cx.new(|cx| workspace::Workspace::new(state, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
