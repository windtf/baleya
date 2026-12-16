//! `account` and `realm` commands: Microsoft sign-in and realms.

use anyhow::{Context, Result, bail};
use baleya_core::Launcher;
use baleya_core::microsoft::account::Account;
use baleya_core::microsoft::onedrive::Drive;
use baleya_core::net::join::{self, Destination, JoinTarget};
use baleya_core::paths::Dirs;
use baleya_core::realm;
use baleya_core::realm::host::{self, HostEvent, HostOptions, Start};
use baleya_core::realm::hostlock::{self, Holder, HostState, Me, Timing};
use clap::Subcommand;
use std::sync::Arc;
use tokio::io::AsyncBufReadExt;

// Hosting must go on when output cannot be written (a full disk, a closed
// pipe), so these ignore failed writes instead of panicking.
macro_rules! println {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stdout(), $($t)*); }};
}
macro_rules! eprintln {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stderr(), $($t)*); }};
}
macro_rules! eprint {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = write!(std::io::stderr(), $($t)*); }};
}

#[derive(Subcommand)]
pub enum AccountAction {
    /// Sign in with a Microsoft account (opens the browser).
    Login {
        /// Show a code to enter at microsoft.com/link instead.
        #[arg(long)]
        device: bool,
    },
    /// Show who is signed in.
    Show,
    /// Sign out on this computer.
    Logout,
}

#[derive(Subcommand)]
pub enum RealmAction {
    /// Your realms and realms shared with you.
    List,
    /// Make a realm in your OneDrive, empty or from one of your servers.
    Create {
        name: String,
        /// Upload this server (its folder name) as the realm's server.
        #[arg(long)]
        from: Option<baleya_core::ids::ServerId>,
    },
    /// Who is hosting a realm.
    Status { realm: String },
    /// Host a realm: download it, run its server, share it, keep it saved.
    /// Type console commands; Ctrl+C stops, uploads and hands it back.
    Host {
        realm: String,
        /// Do not share it through a Cloudflare tunnel.
        #[arg(long)]
        no_tunnel: bool,
        /// You agree to the Minecraft EULA (https://aka.ms/MinecraftEULA).
        #[arg(long)]
        accept_eula: bool,
    },
    /// Play a realm: join localhost:35565 in Minecraft.
    Play {
        realm: String,
        #[arg(long, default_value_t = baleya_core::net::join::PROXY_PORT)]
        port: u16,
    },
    /// Invite a friend by email (owner only). The email carries the realm's
    /// code, which they paste into `realm join`.
    Invite {
        realm: String,
        email: baleya_core::ids::Email,
    },
    /// Print a realm's code, for friends you invited (owner only).
    Code { realm: String },
    /// Add a friend's realm, with the code they sent you.
    Join { code: realm::RealmCode },
    /// Who is in a realm (owner only).
    Members {
        realm: String,
        /// Remove sharing that Baleya did not make.
        #[arg(long)]
        remove_foreign: bool,
    },
    /// Take someone out of a realm (owner only).
    Remove {
        realm: String,
        email: baleya_core::ids::Email,
    },
    /// Delete a realm from your OneDrive, with every save (owner only).
    Delete { realm: String },
}

pub async fn account(dirs: &Dirs, action: AccountAction) -> Result<()> {
    match action {
        AccountAction::Login { device } => {
            let account = if device {
                Account::sign_in_with_code(dirs, |code| {
                    eprintln!(
                        "Open {} and enter the code {}",
                        code.verification_uri, code.user_code
                    );
                })
                .await?
            } else {
                Account::sign_in_with_browser(dirs, |url| {
                    eprintln!("Sign in in your browser. If it does not open, visit:\n{url}");
                    let _ = open::that_detached(url);
                })
                .await?
            };
            println!("signed in as {}", describe(account.profile()));
        }
        AccountAction::Show => match Account::load(dirs)? {
            Some(account) => {
                account.access_token().await?;
                println!("signed in as {}", describe(account.profile()));
            }
            None => println!("not signed in"),
        },
        AccountAction::Logout => {
            Account::sign_out(dirs)?;
            println!("signed out");
        }
    }
    Ok(())
}

pub async fn realm(launcher: &Launcher, action: RealmAction) -> Result<()> {
    let dirs = launcher.dirs();
    let account = Account::load(dirs)?.context("not signed in; run `baleya-cli account login`")?;
    let drive = Drive::new(Arc::new(account));
    let timing = Timing::default();
    match action {
        RealmAction::List => {
            for r in realm::list(&drive).await? {
                match (&r.mine, &r.owner) {
                    (true, _) => println!("mine    {}", r.name),
                    (false, Some(owner)) => println!("shared  {} (from {owner})", r.name),
                    (false, None) => println!("shared  {}", r.name),
                }
            }
        }
        RealmAction::Create { name, from } => {
            let made = realm::create(&drive, &name).await?;
            println!("created {name} in OneDrive (Apps/Baleya/{name})");
            if let Some(server) = from {
                let me = me(dirs, &drive)?;
                let manifest = host::publish(launcher, &made, &me, &server, &reporter()).await?;
                println!(
                    "uploaded {server}: {} files, {} MB",
                    manifest.files.len(),
                    manifest.total_size() / 1_000_000
                );
            }
        }
        RealmAction::Status { realm } => {
            let found = realm::find(&drive, &realm).await?;
            print_holder(&hostlock::holder(&found.store, timing).await?);
        }
        RealmAction::Host {
            realm,
            no_tunnel,
            accept_eula,
        } => {
            // Listen for Ctrl+C before taking the lock, so a quick Ctrl+C
            // still hands the realm back.
            let (ctrl_c_tx, mut ctrl_c) = tokio::sync::watch::channel(false);
            ctrl_c.mark_unchanged();
            tokio::spawn(async move {
                while tokio::signal::ctrl_c().await.is_ok() {
                    let _ = ctrl_c_tx.send(true);
                }
            });
            tokio::task::yield_now().await;
            let found = realm::find(&drive, &realm).await?;
            let me = me(dirs, &drive)?;
            let options = HostOptions {
                tunnel: if no_tunnel {
                    host::Sharing::Off
                } else {
                    host::Sharing::Own
                },
                accept_eula,
                ..HostOptions::default()
            };
            let (hosting, mut events) = match host::start(launcher, &found, &me, options).await? {
                Start::Hosting(hosting, events) => (hosting, events),
                Start::Held { lock, state } => {
                    print_holder(&Holder::Host {
                        lock,
                        heartbeat: None,
                    });
                    let _ = state;
                    bail!("someone else is hosting {realm}");
                }
            };
            eprintln!(">> hosting {realm} (lock {})", hosting.generation());
            // Let the host play at localhost:35565 too.
            let target = JoinTarget::default();
            if let Ok(listener) =
                tokio::net::TcpListener::bind(("127.0.0.1", join::PROXY_PORT)).await
            {
                tokio::spawn(join::serve(listener, target.clone()));
            }
            let input = hosting.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Err(error) = input.send(&line).await {
                        eprintln!(">> {error:#}");
                    }
                }
            });
            let mut stopping = false;
            let mut forced = false;
            loop {
                tokio::select! {
                    event = events.recv() => {
                        let Some(event) = event else { break };
                        match event {
                            HostEvent::Console(line) => println!("{line}"),
                            HostEvent::Status(text) => eprintln!(">> {text}"),
                            HostEvent::Progress(p) => {
                                if let Some(f) = p.fraction {
                                    eprint!("\r>> {} {:>3.0}%", p.message, f * 100.0);
                                    if f >= 1.0 {
                                        eprintln!();
                                    }
                                }
                            }
                            HostEvent::Ready { port } => {
                                target.point(Destination::Local(port));
                                eprintln!(">> ready: join localhost:{} (or port {port} on this network)", join::PROXY_PORT);
                            }
                            HostEvent::Tunnel(host) => eprintln!(">> friends can join through {host}"),
                            HostEvent::Saved { files, bytes } => {
                                eprintln!(">> saved ({files} files, {} KB sent)", bytes / 1000)
                            }
                            HostEvent::SaveFailed(error) => eprintln!(">> could not save: {error}"),
                            // Their status lines say the same.
                            HostEvent::TunnelDown(_) | HostEvent::Saving => {}
                            HostEvent::Lost(by) => eprintln!(">> {} took over hosting", by.name),
                            HostEvent::Expired => eprintln!(
                                ">> lost touch with the realm: stopped the server, keeping the world"
                            ),
                            HostEvent::SetAside(dir) => {
                                eprintln!(">> this computer's newer world was copied to {}", dir.display())
                            }
                            HostEvent::Ended(result) => {
                                // Exit at once: the console reader blocks on
                                // stdin, which would hold up a normal return.
                                match result {
                                    Ok(()) => {
                                        eprintln!(">> handed {realm} back");
                                        std::process::exit(0);
                                    }
                                    Err(error) => {
                                        eprintln!("Error: {error}");
                                        std::process::exit(1);
                                    }
                                }
                            }
                        }
                    }
                    changed = ctrl_c.changed(), if !forced => {
                        if changed.is_err() {
                            continue;
                        }
                        // The first Ctrl+C asks the server to save and stop,
                        // and waits as long as that takes. Only a second one
                        // ends it at once.
                        if stopping {
                            eprintln!(">> forcing the server to stop; play since the last save is lost");
                            hosting.force_stop();
                            forced = true;
                        } else {
                            eprintln!(">> stopping, saving and handing {realm} back… (Ctrl+C again to force)");
                            hosting.stop();
                            stopping = true;
                        }
                    }
                }
            }
        }
        RealmAction::Play { realm, port } => {
            let found = realm::find(&drive, &realm).await?;
            let target = JoinTarget::default();
            target.point(Destination::Realm {
                name: found.name.clone(),
                store: found.store.clone(),
            });
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .with_context(|| format!("port {port} is in use"))?;
            eprintln!("join localhost:{port} in Minecraft to play {realm}");
            join::serve(listener, target).await?;
        }
        RealmAction::Invite { realm, email } => {
            let found = realm::find(&drive, &realm).await?;
            realm::invite(&drive, &found, &email).await?;
            println!("invited {email}; OneDrive emails them the realm's code");
            println!("code: {}", realm::RealmCode::of(&found)?);
        }
        RealmAction::Code { realm } => {
            let found = realm::find(&drive, &realm).await?;
            if !found.mine {
                bail!("only the realm's owner hands out its code");
            }
            println!("{}", realm::RealmCode::of(&found)?);
        }
        RealmAction::Join { code } => {
            let joined = realm::join(&drive, &code).await?;
            println!(
                "joined {} ({})",
                joined.name,
                joined.owner.as_deref().unwrap_or("someone")
            );
        }
        RealmAction::Members {
            realm,
            remove_foreign,
        } => {
            let found = realm::find(&drive, &realm).await?;
            let members = realm::members(&drive, &found).await?;
            if members.members.is_empty() {
                println!("no members yet");
            }
            for member in &members.members {
                println!("member  {}", member.email);
            }
            for permission in &members.foreign {
                println!(
                    "other   {} ({}): shared outside Baleya",
                    permission.who().unwrap_or_else(|| "a sharing link".into()),
                    permission.roles.join(",")
                );
            }
            if remove_foreign && !members.foreign.is_empty() {
                let n = realm::remove_foreign(&drive, &found).await?;
                println!("removed {n}");
            }
        }
        RealmAction::Remove { realm, email } => {
            let found = realm::find(&drive, &realm).await?;
            realm::remove_member(&drive, &found, &email).await?;
            println!("removed {email}");
        }
        RealmAction::Delete { realm } => {
            let found = realm::find(&drive, &realm).await?;
            realm::delete(&drive, &found).await?;
            println!("deleted {realm} from OneDrive");
        }
    }
    Ok(())
}

fn me(dirs: &Dirs, drive: &Drive) -> Result<Me> {
    let profile = drive.account().profile();
    Ok(Me {
        account: profile.id.clone(),
        name: profile.name.clone(),
        machine: hostlock::machine_id(dirs)?,
    })
}

fn reporter() -> baleya_core::Reporter {
    Arc::new(|p| {
        if let Some(f) = p.fraction {
            eprint!("\r>> {} {:>3.0}%", p.message, f * 100.0);
            if f >= 1.0 {
                eprintln!();
            }
        }
    })
}

fn print_holder(holder: &Holder) {
    match holder {
        Holder::Nobody { last: None } => println!("nobody is hosting (never hosted)"),
        Holder::Nobody { last: Some(lock) } => {
            println!(
                "nobody is hosting (last host: {}, lock {})",
                lock.name, lock.generation
            )
        }
        Holder::Host { lock, heartbeat } => {
            let state = match heartbeat.as_ref().map(|h| &h.state) {
                Some(HostState::Running { tunnel }) => format!("running, tunnel {tunnel}"),
                Some(HostState::Saving) => "saving".into(),
                Some(HostState::Released) => "released".into(),
                Some(HostState::Starting) | None => "starting".into(),
            };
            println!(
                "{} is hosting ({state}, lock {})",
                lock.name, lock.generation
            );
        }
    }
}

fn describe(profile: &baleya_core::microsoft::account::Profile) -> String {
    match &profile.email {
        Some(email) => format!("{} <{email}>", profile.name),
        None => profile.name.clone(),
    }
}
