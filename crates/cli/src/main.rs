//! `baleya-cli`: the core without the GUI. Useful for scripts, servers without
//! a screen, and testing installs.

use anyhow::{Context, Result};
use baleya_core::content::modpack::{self, ModpackInstall, ModpackSource};
use baleya_core::content::source::{self, ProjectKind, SearchQuery, SortBy, Source};
use baleya_core::ids::ServerId;
use baleya_core::server::folder::Folder;
use baleya_core::server::instance::{self, DEFAULT_MEMORY_MB};
use baleya_core::server::runner::{self, ServerEvent};
use baleya_core::{
    Launcher, Loader, NewServer, Progress, Reporter, content::mods, server::loader, server::mojang,
};
use clap::{Parser, Subcommand};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::AsyncBufReadExt;

mod realms;

#[derive(Parser)]
#[command(
    name = "baleya-cli",
    version,
    about = "Create and run modded Minecraft servers"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List Minecraft release versions.
    Versions,
    /// List a loader's versions for a Minecraft version.
    LoaderVersions {
        loader: String,
        game_version: String,
    },
    /// List servers.
    List,
    /// Create a server.
    Create {
        name: String,
        #[arg(long = "mc")]
        game_version: String,
        #[arg(long, default_value = "vanilla")]
        loader: String,
        #[arg(long)]
        loader_version: Option<String>,
        #[arg(long, default_value_t = DEFAULT_MEMORY_MB)]
        memory: u32,
        /// Agree to the Minecraft EULA (https://aka.ms/MinecraftEULA).
        #[arg(long)]
        accept_eula: bool,
    },
    /// Create a server from a modpack: an .mrpack or CurseForge .zip file, or
    /// a modpack version from Modrinth, CurseForge, FTB, ATLauncher or Technic.
    Modpack {
        #[arg(long, default_value = "modrinth", value_parser = parse_source)]
        source: Source,
        #[arg(long, conflicts_with_all = ["project", "version"])]
        file: Option<PathBuf>,
        #[arg(long, requires = "version")]
        project: Option<String>,
        #[arg(long, requires = "project")]
        version: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = DEFAULT_MEMORY_MB)]
        memory: u32,
        #[arg(long)]
        accept_eula: bool,
    },
    /// Search for server mods or modpacks.
    Search {
        query: String,
        #[arg(long, default_value = "modrinth", value_parser = parse_source)]
        source: Source,
        #[arg(long)]
        modpacks: bool,
        #[arg(long = "mc")]
        game_version: Option<String>,
        #[arg(long)]
        loader: Option<String>,
    },
    /// List a modpack's versions.
    PackVersions {
        project: String,
        #[arg(long, default_value = "modrinth", value_parser = parse_source)]
        source: Source,
    },
    /// Install a mod (and its required dependencies) into a server.
    AddMod {
        server: ServerId,
        project: String,
        #[arg(long, default_value = "modrinth", value_parser = parse_source)]
        source: Source,
    },
    /// List a server's mods.
    Mods { server: ServerId },
    /// Run a server in the foreground. Lines typed on stdin are sent as commands.
    Run {
        server: ServerId,
        /// Send `stop` as soon as the server is ready. For smoke tests.
        #[arg(long)]
        stop_when_ready: bool,
        /// Share the server over the internet through a Cloudflare tunnel,
        /// and print the address friends join.
        #[arg(long)]
        share: bool,
    },
    /// Join a friend's shared server: Minecraft then joins localhost:35565.
    Join {
        /// The share code the friend's Baleya shows.
        code: String,
        #[arg(long, default_value_t = baleya_core::net::join::PROXY_PORT)]
        port: u16,
    },
    /// Delete a server and its worlds.
    Delete { server: ServerId },
    /// Microsoft sign-in, for realms.
    Account {
        #[command(subcommand)]
        action: realms::AccountAction,
    },
    /// Realms in OneDrive, and who hosts them.
    Realm {
        #[command(subcommand)]
        action: realms::RealmAction,
    },
}

fn reporter() -> Reporter {
    let last = Arc::new(std::sync::Mutex::new(String::new()));
    Arc::new(move |p: Progress| {
        let mut last = last.lock().unwrap();
        let line = match p.fraction {
            Some(f) => format!("{} {:>3.0}%", p.message, f * 100.0),
            None => p.message.clone(),
        };
        // Only print when the message changes or a 10% step passes.
        let key = match p.fraction {
            Some(f) => format!("{} {}", p.message, (f * 10.0) as u32),
            None => p.message,
        };
        if *last != key {
            *last = key;
            eprintln!("  {line}");
        }
    })
}

fn parse_source(s: &str) -> Result<Source, String> {
    Source::from_id(s).ok_or_else(|| {
        format!("unknown source {s}; use modrinth, curseforge, ftb, atlauncher or technic")
    })
}

fn parse_loader(s: &str) -> Result<Loader> {
    Loader::from_id(s).with_context(|| {
        format!("unknown loader {s}; use vanilla, fabric, quilt, forge or neoforge")
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    baleya_core::server::guard::run_watchdog_if_asked();
    let cli = Cli::parse();
    let launcher = Launcher::new()?;
    // The same log as the app's, in its own files; warnings also print.
    if let Err(error) = baleya_core::logs::start(launcher.dirs(), "baleya-cli", true) {
        eprintln!("{error:#}");
    }
    baleya_core::logs::on_panic(launcher.dirs(), "baleya-cli", |_| {});

    match cli.command {
        Command::Versions => {
            for v in mojang::release_versions(&launcher).await?.iter().take(40) {
                println!("{v}");
            }
        }
        Command::LoaderVersions {
            loader: l,
            game_version,
        } => {
            let versions = loader::versions(&launcher, parse_loader(&l)?, &game_version).await?;
            let default = loader::default_version(&versions).map(|v| v.id.clone());
            for v in versions.iter().take(20) {
                let mark = if Some(&v.id) == default.as_ref() {
                    " (default)"
                } else {
                    ""
                };
                let beta = if v.stable { "" } else { " [unstable]" };
                println!("{}{beta}{mark}", v.id);
            }
            if versions.is_empty() {
                println!("no versions for Minecraft {game_version}");
            }
        }
        Command::List => {
            for s in instance::list(&launcher)? {
                println!(
                    "{:<24} {:<28} {} {} {}",
                    s.id,
                    s.name,
                    s.game_version,
                    s.loader,
                    s.loader_version.unwrap_or_default()
                );
            }
        }
        Command::Create {
            name,
            game_version,
            loader,
            loader_version,
            memory,
            accept_eula,
        } => {
            let config = instance::create(
                &launcher,
                NewServer {
                    name,
                    game_version,
                    loader: parse_loader(&loader)?,
                    loader_version,
                    memory_mb: memory,
                    accept_eula,
                },
                &reporter(),
            )
            .await?;
            println!(
                "created {} in {}",
                config.id,
                config.dir(&launcher).display()
            );
            println!("launch: java {}", runner::java_args(&config).join(" "));
        }
        Command::Modpack {
            source,
            file,
            project,
            version,
            name,
            memory,
            accept_eula,
        } => {
            let source = match (file, project, version) {
                (Some(file), _, _) => ModpackSource::File(file),
                (None, Some(project_id), Some(version_id)) => ModpackSource::Remote {
                    source,
                    project_id,
                    version_id,
                },
                _ => anyhow::bail!("give --file, or --project and --version"),
            };
            let config = modpack::install(
                &launcher,
                ModpackInstall {
                    source,
                    name,
                    memory_mb: memory,
                    accept_eula,
                },
                &reporter(),
            )
            .await?;
            println!(
                "created {} ({} {} {}) in {}",
                config.id,
                config.game_version,
                config.loader,
                config.loader_version.clone().unwrap_or_default(),
                config.dir(&launcher).display()
            );
            println!("{} mods", mods::list(&launcher, &config)?.len());
            if !config.manual_downloads.is_empty() {
                println!(
                    "{} files must be downloaded by hand into {}:",
                    config.manual_downloads.len(),
                    config.dir(&launcher).display()
                );
                for m in &config.manual_downloads {
                    println!("  {} -> {}  ({})", m.title, m.path, m.page_url);
                }
            }
        }
        Command::Search {
            query,
            source,
            modpacks,
            game_version,
            loader,
        } => {
            let page = source::search(
                &launcher,
                source,
                &SearchQuery {
                    text: query,
                    kind: if modpacks {
                        ProjectKind::Modpack
                    } else {
                        ProjectKind::Mod
                    },
                    game_version,
                    loader: loader.as_deref().map(parse_loader).transpose()?,
                    sort: SortBy::Relevance,
                    offset: 0,
                    limit: 10,
                },
            )
            .await?;
            println!("{} results", page.total);
            for hit in page.hits {
                println!(
                    "{:<10} {:<30} {:>10} downloads  {}",
                    hit.project_id, hit.title, hit.downloads, hit.description
                );
            }
        }
        Command::PackVersions { project, source } => {
            for v in source::modpack_versions(&launcher, source, &project)
                .await?
                .iter()
                .take(15)
            {
                println!(
                    "{:<10} {:<20} {} {} {}",
                    v.id,
                    v.version_number,
                    v.game_versions.join(","),
                    v.loaders.join(","),
                    v.published
                );
            }
        }
        Command::AddMod {
            server,
            project,
            source,
        } => {
            let mut config = instance::load(&launcher, &server)?;
            let installed =
                mods::install(&launcher, &mut config, source, &project, &reporter()).await?;
            println!("installed: {}", installed.join(", "));
        }
        Command::Mods { server } => {
            let config = instance::load(&launcher, &server)?;
            for m in mods::list(&launcher, &config)? {
                println!(
                    "{} {:<40} {}",
                    if m.enabled { "on " } else { "off" },
                    m.title(),
                    m.file_name
                );
            }
        }
        Command::Run {
            server,
            stop_when_ready,
            share,
        } => {
            let mut config = instance::load(&launcher, &server)?;
            let folder = Folder::take(&config.dir(&launcher), &format!("running {server}"))?;
            let (handle, mut events) = runner::start(&launcher, &mut config, &folder).await?;
            let port = baleya_core::server::network::port(&config.dir(&launcher));
            eprintln!(">> listening on port {port}");
            // Kept alive until the process exits.
            let _tunnel = if share {
                let tunnel = baleya_core::net::tunnel::open(port, |event| match event {
                    baleya_core::net::tunnel::TunnelEvent::Connected => {
                        eprintln!(">> tunnel connected; Cloudflare may take minutes to publish it")
                    }
                    baleya_core::net::tunnel::TunnelEvent::Failed(e) => {
                        eprintln!(">> tunnel failed: {e}")
                    }
                })
                .await?;
                eprintln!(">> share code: {}", tunnel.share_code);
                // Say friends can join only once they can: three probes in a
                // row, five seconds apart, as a realm host does.
                let host = tunnel.tunnel_host.clone();
                tokio::spawn(async move {
                    let started = std::time::Instant::now();
                    let mut passed = 0;
                    while passed < 3 {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        passed = if baleya_core::net::join::probe(&host).await.is_ok() {
                            passed + 1
                        } else {
                            0
                        };
                    }
                    eprintln!(
                        ">> friends can join (after {}s)",
                        started.elapsed().as_secs()
                    );
                });
                Some(tunnel)
            } else {
                None
            };
            let input = handle.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if input.send(&line).await.is_err() {
                        break;
                    }
                }
            });
            // The first Ctrl+C asks the server to save and stop, and waits
            // as long as that takes. Only a second one ends it at once.
            let signals = handle.clone();
            tokio::spawn(async move {
                let mut presses = 0;
                while tokio::signal::ctrl_c().await.is_ok() {
                    presses += 1;
                    if presses == 1 {
                        eprintln!(">> stopping and saving… (Ctrl+C again to force)");
                        if let Err(error) = signals.stop().await {
                            eprintln!(
                                ">> the server isn't answering ({error:#}); Ctrl+C again to force it"
                            );
                        }
                    } else {
                        eprintln!(
                            ">> forcing the server to stop; play since the last save is lost"
                        );
                        signals.kill();
                    }
                }
            });
            let started = std::time::Instant::now();
            while let Some(event) = events.recv().await {
                match event {
                    ServerEvent::Output(line) => {
                        println!("{line}");
                        let _ = std::io::stdout().flush();
                    }
                    ServerEvent::Ready => {
                        eprintln!(">> ready after {:.1}s", started.elapsed().as_secs_f32());
                        if stop_when_ready {
                            handle.stop().await?;
                        }
                    }
                    ServerEvent::Exited(code) => {
                        eprintln!(">> exited with {code:?}");
                        std::process::exit(code.unwrap_or(1));
                    }
                }
            }
        }
        Command::Join { code, port } => {
            let target = baleya_core::net::join::JoinTarget::default();
            if !target.set(&code) {
                anyhow::bail!("{code} is not a share code");
            }
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .with_context(|| format!("port {port} is in use"))?;
            eprintln!("join localhost:{port} in Minecraft");
            baleya_core::net::join::serve(listener, target).await?;
        }
        Command::Account { action } => realms::account(launcher.dirs(), action).await?,
        Command::Realm { action } => realms::realm(&launcher, action).await?,
        Command::Delete { server } => {
            instance::delete(&launcher, &server)?;
            println!("deleted {server}");
        }
    }
    Ok(())
}
