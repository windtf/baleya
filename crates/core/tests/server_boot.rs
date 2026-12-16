//! Every kind of server boots: each mod loader, and small modpacks from
//! Modrinth. Each test installs the server the way the app does, starts it,
//! waits until it accepts players, and stops it.
//!
//! These download Java, Minecraft, the loaders and the mods, so they are
//! ignored by default. CI runs each in its own job
//! (`.github/workflows/servers.yml`). Run one with:
//!
//! ```sh
//! cargo test -p baleya-core --test server_boot fabric -- --ignored --nocapture
//! ```

use baleya_core::content::modpack::{self, ModpackInstall, ModpackSource};
use baleya_core::content::source::Source;
use baleya_core::server::folder::Folder;
use baleya_core::server::instance::{self, ServerConfig};
use baleya_core::server::runner::{self, ServerEvent};
use baleya_core::{Launcher, Loader, NewServer, paths::Dirs, progress};
use std::time::Duration;

/// A launcher in a home of its own, removed afterwards.
fn launcher() -> (Launcher, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let launcher = Launcher::with_dirs(Dirs::new(home.path())).unwrap();
    (launcher, home)
}

/// Starts the server and waits until it accepts players, then stops it.
async fn boots(launcher: &Launcher, mut config: ServerConfig) {
    println!(
        "starting {} {} {}",
        config.game_version,
        config.loader,
        config.loader_version.clone().unwrap_or_default()
    );
    let folder = Folder::take(&config.dir(launcher), "booting it").unwrap();
    let (server, mut console) = runner::start(launcher, &mut config, &folder).await.unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(600), async {
        while let Some(event) = console.recv().await {
            match event {
                ServerEvent::Output(line) => println!("   | {line}"),
                ServerEvent::Ready => return true,
                ServerEvent::Exited(code) => {
                    println!("the server exited ({code:?}) before it was ready");
                    return false;
                }
            }
        }
        false
    })
    .await;
    assert!(matches!(ready, Ok(true)), "the server never became ready");
    server.stop().await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(120), async {
        while let Some(event) = console.recv().await {
            if let ServerEvent::Exited(code) = event {
                return code;
            }
        }
        None
    })
    .await
    .expect("the server did not stop");
    println!("stopped ({stopped:?})");
}

/// Creates a server with `loader` on `game_version`, at the loader's
/// default version, and boots it.
async fn loader_boots(loader: Loader, game_version: &str) {
    let (launcher, _home) = launcher();
    let config = instance::create(
        &launcher,
        NewServer {
            name: format!("{loader} {game_version}"),
            game_version: game_version.into(),
            loader,
            loader_version: None,
            memory_mb: 2048,
            accept_eula: true,
        },
        &progress::silent(),
    )
    .await
    .unwrap();
    boots(&launcher, config).await;
}

/// Installs a Modrinth modpack version and boots it.
async fn modrinth_pack_boots(project_id: &str, version_id: &str) {
    let (launcher, _home) = launcher();
    let config = modpack::install(
        &launcher,
        ModpackInstall {
            source: ModpackSource::Remote {
                source: Source::Modrinth,
                project_id: project_id.into(),
                version_id: version_id.into(),
            },
            name: None,
            memory_mb: 2048,
            accept_eula: true,
        },
        &progress::silent(),
    )
    .await
    .unwrap();
    assert!(
        config.manual_downloads.is_empty(),
        "a Modrinth pack needs no hand downloads"
    );
    boots(&launcher, config).await;
}

#[tokio::test]
#[ignore = "downloads Java, Minecraft and Fabric"]
async fn fabric_boots() {
    loader_boots(Loader::Fabric, "1.21.1").await;
}

#[tokio::test]
#[ignore = "downloads Java, Minecraft and Quilt"]
async fn quilt_boots() {
    loader_boots(Loader::Quilt, "1.21.1").await;
}

#[tokio::test]
#[ignore = "downloads Java, Minecraft and Forge"]
async fn forge_boots() {
    loader_boots(Loader::Forge, "1.20.1").await;
}

/// Forge before 1.13 installs and starts differently, on Java 8.
#[tokio::test]
#[ignore = "downloads Java, Minecraft and Forge"]
async fn old_forge_boots() {
    loader_boots(Loader::Forge, "1.12.2").await;
}

#[tokio::test]
#[ignore = "downloads Java, Minecraft and NeoForge"]
async fn neoforge_boots() {
    loader_boots(Loader::NeoForge, "1.21.1").await;
}

/// "Server Optimization" 1.21.1-4.1: a small Fabric pack of server mods.
#[tokio::test]
#[ignore = "downloads Java, Minecraft, Fabric and mods"]
async fn a_fabric_modpack_boots() {
    modrinth_pack_boots("2wkV8mHp", "XRr8CLqy").await;
}

/// The same pack's NeoForge edition, 1.21.1-1.1.
#[tokio::test]
#[ignore = "downloads Java, Minecraft, NeoForge and mods"]
async fn a_neoforge_modpack_boots() {
    modrinth_pack_boots("2wkV8mHp", "ar2PosLK").await;
}

#[tokio::test]
#[ignore = "trial"]
async fn trial_server_optimization_1_21_11() {
    modrinth_pack_boots("2wkV8mHp", "qylADQmH").await;
}

#[tokio::test]
#[ignore = "trial"]
async fn trial_cobblemon() {
    modrinth_pack_boots("mHMxXbIu", "fF4SbfGc").await;
}

#[tokio::test]
#[ignore = "trial"]
async fn trial_original_pack() {
    modrinth_pack_boots("2wkV8mHp", "ar2PosLK").await;
}
