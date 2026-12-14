//! `account` and `realm` commands: Microsoft sign-in and the host lock.

use anyhow::{Context, Result, bail};
use baleya_core::account::Account;
use baleya_core::hostlock::{self, Beat, Holder, HostState, Take, Timing};
use baleya_core::onedrive::{Drive, ItemRef};
use baleya_core::paths::Dirs;
use clap::Subcommand;
use std::sync::Arc;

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
    /// Make a realm folder in your OneDrive.
    Create { name: String },
    /// Who is hosting a realm.
    Status { realm: String },
    /// Take a realm's host lock and keep it until Ctrl+C, then release it.
    Host {
        realm: String,
        /// A tunnel name to publish, as a server would.
        #[arg(long)]
        tunnel: Option<String>,
    },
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

pub async fn realm(dirs: &Dirs, action: RealmAction) -> Result<()> {
    let account = Account::load(dirs)?.context("not signed in; run `baleya-cli account login`")?;
    let drive = Drive::new(Arc::new(account));
    let timing = Timing::default();
    match action {
        RealmAction::List => {
            for (name, _, mine) in realms(&drive).await? {
                println!("{} {name}", if mine { "mine  " } else { "shared" });
            }
        }
        RealmAction::Create { name } => {
            let app = drive.app_folder().await?;
            let parent = app.at().context("no address for the app folder")?;
            if drive.child(&parent, &name).await?.is_some() {
                bail!("you already have a realm called {name}");
            }
            drive.folder(&parent, &name).await?;
            println!("created {name} in OneDrive (Apps/Baleya/{name})");
        }
        RealmAction::Status { realm } => {
            let at = find(&drive, &realm).await?;
            print_holder(&hostlock::holder(&drive, &at, timing).await?);
        }
        RealmAction::Host { realm, tunnel } => {
            // Listen for Ctrl+C before taking the lock, so a quick Ctrl+C
            // still releases it.
            let (ctrl_c_tx, mut ctrl_c) = tokio::sync::watch::channel(false);
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    let _ = ctrl_c_tx.send(true);
                }
            });
            tokio::task::yield_now().await;
            let at = find(&drive, &realm).await?;
            let machine = hostlock::machine_id(dirs)?;
            let lock = match hostlock::take(&drive, &at, &machine, timing).await? {
                Take::Taken(lock) => lock,
                Take::Held { lock, heartbeat } => {
                    print_holder(&Holder::Host { lock, heartbeat });
                    bail!("someone else is hosting {realm}");
                }
            };
            println!("hosting {realm} (lock {})", lock.generation());
            lock.set_state(HostState::Running).await?;
            if tunnel.is_some() {
                lock.set_tunnel(tunnel).await?;
            }
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let alive = tokio::spawn(lock.clone().keep_alive(stopped));
            tokio::select! {
                _ = ctrl_c.wait_for(|pressed| *pressed) => {
                    let _ = stop.send(true);
                    println!("saving and releasing…");
                    lock.set_state(HostState::Saving).await?;
                    lock.release().await?;
                    println!("released");
                }
                ended = alive => {
                    if let Ok(Beat::Lost(by)) = ended {
                        bail!("{} took the lock over (lock {}); this computer stopped hosting", by.name, by.generation);
                    }
                }
            }
        }
    }
    Ok(())
}

/// (name, address, mine) of every realm the account can see.
async fn realms(drive: &Drive) -> Result<Vec<(String, ItemRef, bool)>> {
    let mut found = Vec::new();
    let app = drive.app_folder().await?;
    for item in drive
        .list(&app.at().context("no address for the app folder")?)
        .await?
    {
        if let (true, Some(at)) = (item.is_folder(), item.at()) {
            found.push((item.name.clone(), at, true));
        }
    }
    for item in drive.shared_with_me().await? {
        if let Some(at) = item.at() {
            found.push((item.name.clone(), at, false));
        }
    }
    Ok(found)
}

async fn find(drive: &Drive, name: &str) -> Result<ItemRef> {
    let mut matches: Vec<_> = realms(drive)
        .await?
        .into_iter()
        .filter(|(n, _, _)| n == name)
        .collect();
    match matches.len() {
        0 => bail!("no realm called {name}; see `baleya-cli realm list`"),
        1 => Ok(matches.remove(0).1),
        _ => bail!("more than one realm is called {name}"),
    }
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
            let state = heartbeat.as_ref().map_or("starting".into(), |h| {
                format!("{:?}", h.state).to_lowercase()
            });
            println!(
                "{} is hosting ({state}, lock {})",
                lock.name, lock.generation
            );
            if let Some(tunnel) = heartbeat.as_ref().and_then(|h| h.tunnel.as_ref()) {
                println!("tunnel: {tunnel}");
            }
        }
    }
}

fn describe(profile: &baleya_core::account::Profile) -> String {
    match &profile.email {
        Some(email) => format!("{} <{email}>", profile.name),
        None => profile.name.clone(),
    }
}
