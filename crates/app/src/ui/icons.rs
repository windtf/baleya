//! Project icons from Modrinth, drawn from a disk cache.
//!
//! The first time a view asks for an icon, it is downloaded in the background
//! and the windows redraw when it arrives. Later requests are answered from
//! memory, and later launches from the disk cache.

use crate::system::runtime;
use baleya_core::Launcher;
use gpui_kit::*;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

enum Slot {
    Loading,
    Ready(Arc<std::path::Path>),
    Failed,
}

#[derive(Default)]
pub struct IconCache {
    slots: HashMap<String, Slot>,
}

impl Global for IconCache {}

/// The local file for an icon URL, or `None` while it downloads (or if it
/// failed). Starts the download on first use.
pub fn get(launcher: &Launcher, url: &str, cx: &mut App) -> Option<Arc<std::path::Path>> {
    if !cx.has_global::<IconCache>() {
        cx.set_global(IconCache::default());
    }
    match cx.global::<IconCache>().slots.get(url) {
        Some(Slot::Ready(path)) => return Some(path.clone()),
        Some(Slot::Loading | Slot::Failed) => return None,
        None => {}
    }
    // Already on disk from an earlier run: no download, no redraw needed.
    let cached: PathBuf = baleya_core::server::icons::cache_path(launcher, url);
    if cached.is_file() {
        let path: Arc<std::path::Path> = cached.into();
        cx.global_mut::<IconCache>()
            .slots
            .insert(url.to_string(), Slot::Ready(path.clone()));
        return Some(path);
    }
    cx.global_mut::<IconCache>()
        .slots
        .insert(url.to_string(), Slot::Loading);
    let launcher = launcher.clone();
    let key = url.to_string();
    let fetch =
        runtime::run(async move { baleya_core::server::icons::fetch(&launcher, &key).await });
    let key = url.to_string();
    cx.spawn(async move |cx| {
        let result = fetch.await;
        cx.update(|cx| {
            let slot = match result {
                Ok(path) => Slot::Ready(path.into()),
                Err(_) => Slot::Failed,
            };
            cx.global_mut::<IconCache>().slots.insert(key, slot);
            cx.refresh_windows();
        });
    })
    .detach();
    None
}
