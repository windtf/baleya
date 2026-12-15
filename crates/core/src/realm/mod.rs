//! Realms: servers whose files live in the owner's OneDrive, which friends
//! the owner invites can host.
//!
//! A realm is a folder in Baleya's app folder in the owner's OneDrive
//! (`Apps/Baleya/<name>`). The owner invites friends by email, which lets
//! them open the folder, and gives them the realm's [code](RealmCode). A friend
//! pastes the code into Baleya once ([`join`]); Baleya keeps the realms you
//! joined in `.joined.json` in your own app folder, so every computer you
//! sign in on knows them. (OneDrive's own "Shared with me" list does not
//! reliably show shared folders, so Baleya does not use it.) On each
//! computer, a realm has a server folder of its own under `servers/`, marked
//! by `.baleya/realm.json`.

pub mod host;
pub mod hostlock;
pub mod region;
pub mod snapshot;
pub mod store;
#[doc(hidden)]
pub mod testing;

use crate::Launcher;
use crate::ids::Email;
use crate::microsoft::onedrive::{Drive, ItemRef, Permission};
use crate::realm::snapshot::LOCAL_DIR;
use crate::realm::store::{OneDriveStore, SharedStore};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

const LINK_FILE: &str = "realm.json";
/// In the owner's app folder: who the owner invited to each realm.
const MEMBERS_DIR: &str = ".members";
/// In your app folder: the realms of other people you joined.
const JOINED_FILE: &str = ".joined.json";
/// What every realm code starts with.
const CODE_PREFIX: &str = "baleya-realm:";

/// A realm you own or were invited to.
#[derive(Clone)]
pub struct Realm {
    pub name: String,
    /// Stable across computers: `<drive>!<item>`.
    pub key: String,
    /// You own it (and so may invite).
    pub mine: bool,
    /// The owner's name, for realms shared with you.
    pub owner: Option<String>,
    /// Where it is in OneDrive.
    pub at: Option<ItemRef>,
    pub store: SharedStore,
}

impl std::fmt::Debug for Realm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Realm")
            .field("name", &self.name)
            .field("key", &self.key)
            .field("mine", &self.mine)
            .finish()
    }
}

impl Realm {
    fn from_onedrive(
        drive: &Drive,
        name: String,
        at: ItemRef,
        mine: bool,
        owner: Option<String>,
    ) -> Self {
        Self {
            name,
            key: format!("{}!{}", at.drive, at.item),
            mine,
            owner,
            store: Arc::new(OneDriveStore::new(drive.clone(), at.clone())),
            at: Some(at),
        }
    }

    /// A realm kept in a folder on disk, for tests.
    pub fn on_disk(name: &str, folder: impl Into<PathBuf>) -> Self {
        let folder = folder.into();
        Self {
            name: name.to_string(),
            key: format!("local!{}", folder.display()),
            mine: true,
            owner: None,
            at: None,
            store: Arc::new(crate::realm::store::LocalStore::new(folder)),
        }
    }
}

/// Your realms, then realms shared with you, each sorted by name.
pub async fn list(drive: &Drive) -> Result<Vec<Realm>> {
    let mut mine = Vec::new();
    let app = drive.app_folder().await?;
    let app_at = app.at().context("no address for the app folder")?;
    for item in drive.list(&app_at).await? {
        if item.name.starts_with('.') || !item.is_folder() {
            continue;
        }
        if let Some(at) = item.at() {
            mine.push(Realm::from_onedrive(
                drive,
                item.name.clone(),
                at,
                true,
                None,
            ));
        }
    }
    let mut shared = Vec::new();
    let (_, joined) = joined_file(drive, &app_at).await?;
    for at in joined.realms {
        // Gone, or the owner took you out: it drops from the list.
        let Some(item) = drive.item_if_reachable(&at).await? else {
            continue;
        };
        shared.push(Realm::from_onedrive(
            drive,
            item.name.clone(),
            at,
            false,
            item.creator_name(),
        ));
    }
    mine.sort_by_key(|r| r.name.to_lowercase());
    shared.sort_by_key(|r| r.name.to_lowercase());
    mine.extend(shared);
    Ok(mine)
}

#[derive(Default, Serialize, Deserialize)]
struct JoinedFile {
    realms: Vec<ItemRef>,
}

async fn joined_file(drive: &Drive, app_at: &ItemRef) -> Result<(String, JoinedFile)> {
    let file = match drive.at_path(app_at, JOINED_FILE).await? {
        Some(item) => serde_json::from_slice(&drive.download(&item).await?).unwrap_or_default(),
        None => JoinedFile::default(),
    };
    Ok((JOINED_FILE.to_string(), file))
}

/// The code that lets an invited friend add a realm to their Baleya:
/// `baleya-realm:` and the folder's drive and item IDs in base64url. It
/// only names the realm's folder: without the invite, it opens nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RealmCode(ItemRef);

impl RealmCode {
    /// The code of a OneDrive realm; a realm in a local folder has none.
    pub fn of(realm: &Realm) -> Result<Self> {
        Ok(Self(realm.at.clone().context("not a OneDrive realm")?))
    }
}

impl std::fmt::Display for RealmCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use base64::Engine as _;
        let text = format!("{}\n{}", self.0.drive, self.0.item);
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
        write!(f, "{CODE_PREFIX}{body}")
    }
}

impl std::str::FromStr for RealmCode {
    type Err = anyhow::Error;

    /// Reads a code as pasted: spaces around it are fine.
    fn from_str(code: &str) -> Result<Self> {
        use base64::Engine as _;
        let bad = || anyhow::anyhow!("that is not a realm code; ask for the code again");
        let body = code.trim().strip_prefix(CODE_PREFIX).ok_or_else(bad)?;
        let text = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| bad())?;
        let text = String::from_utf8(text).map_err(|_| bad())?;
        let (drive, item) = text.split_once('\n').ok_or_else(bad)?;
        if drive.is_empty() || item.is_empty() {
            return Err(bad());
        }
        Ok(Self(ItemRef {
            drive: drive.to_string(),
            item: item.to_string(),
        }))
    }
}

/// Adds a friend's realm from its code. Fails if you were not invited.
pub async fn join(drive: &Drive, code: &RealmCode) -> Result<Realm> {
    let RealmCode(at) = code.clone();
    let item = drive.item_if_reachable(&at).await?.context(
        "this realm is not shared with you. Ask its owner to invite the Microsoft \
         account you signed in with",
    )?;
    if !item.is_folder() {
        bail!("that code is not for a realm");
    }
    let app = drive.app_folder().await?;
    let app_at = app.at().context("no address for the app folder")?;
    if at.drive.eq_ignore_ascii_case(&app_at.drive) {
        bail!("this realm is yours already");
    }
    let (path, mut file) = joined_file(drive, &app_at).await?;
    if !file.realms.contains(&at) {
        file.realms.push(at.clone());
        drive
            .put_at(&app_at, &path, serde_json::to_vec_pretty(&file)?)
            .await?;
    }
    Ok(Realm::from_onedrive(
        drive,
        item.name.clone(),
        at,
        false,
        item.creator_name(),
    ))
}

/// Finds a realm by name.
pub async fn find(drive: &Drive, name: &str) -> Result<Realm> {
    let mut matches: Vec<Realm> = list(drive)
        .await?
        .into_iter()
        .filter(|r| r.name == name)
        .collect();
    match matches.len() {
        0 => bail!("no realm called {name}"),
        1 => Ok(matches.remove(0)),
        _ => bail!("more than one realm is called {name}"),
    }
}

/// Makes an empty realm in your OneDrive.
pub async fn create(drive: &Drive, name: &str) -> Result<Realm> {
    let name = name.trim();
    if name.is_empty() || name.starts_with('.') {
        bail!("give the realm a name");
    }
    if name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']) {
        bail!("a realm name cannot contain / \\ : * ? \" < > |");
    }
    let app = drive.app_folder().await?;
    let parent = app.at().context("no address for the app folder")?;
    if drive.child(&parent, name).await?.is_some() {
        bail!("you already have a realm called {name}");
    }
    let folder = drive.folder(&parent, name).await?;
    let at = folder.at().context("no address for the new realm")?;
    Ok(Realm::from_onedrive(
        drive,
        name.to_string(),
        at,
        true,
        None,
    ))
}

/// Deletes one of your realms from OneDrive, with every snapshot. Server
/// folders on players' computers stay.
pub async fn delete(drive: &Drive, realm: &Realm) -> Result<()> {
    if !realm.mine {
        bail!("only the owner can delete a realm");
    }
    let at = realm.at.as_ref().context("not a OneDrive realm")?;
    Ok(drive.delete(at).await?)
}

#[derive(Serialize, Deserialize)]
struct Link {
    key: String,
    name: String,
}

/// The server folder of a realm on this computer, if it has one.
pub fn local_dir(launcher: &Launcher, realm: &Realm) -> Option<PathBuf> {
    let servers = launcher.dirs().servers();
    std::fs::read_dir(&servers)
        .ok()?
        .flatten()
        .find_map(|entry| {
            let bytes = std::fs::read(entry.path().join(LOCAL_DIR).join(LINK_FILE)).ok()?;
            let link: Link = serde_json::from_slice(&bytes).ok()?;
            (link.key == realm.key).then(|| entry.path())
        })
}

/// The realm a server folder belongs to, if any (its key and name).
pub fn linked_realm(dir: &std::path::Path) -> Option<(String, String)> {
    let bytes = std::fs::read(dir.join(LOCAL_DIR).join(LINK_FILE)).ok()?;
    let link: Link = serde_json::from_slice(&bytes).ok()?;
    Some((link.key, link.name))
}

/// Marks the server folder `id` as the realm's copy on this computer.
pub fn link(launcher: &Launcher, id: &crate::ids::ServerId, realm: &Realm) -> Result<PathBuf> {
    let dir = launcher.dirs().servers().join(id);
    if let Some(existing) = local_dir(launcher, realm)
        && existing != dir
    {
        bail!("{} already holds this realm", existing.display());
    }
    let folder = dir.join(LOCAL_DIR);
    std::fs::create_dir_all(&folder)?;
    std::fs::write(
        folder.join(LINK_FILE),
        serde_json::to_vec_pretty(&Link {
            key: realm.key.clone(),
            name: realm.name.clone(),
        })?,
    )?;
    Ok(dir)
}

/// The realm's server folder on this computer, made if missing.
pub fn local_dir_or_new(launcher: &Launcher, realm: &Realm) -> Result<PathBuf> {
    if let Some(dir) = local_dir(launcher, realm) {
        return Ok(dir);
    }
    let (id, _) = crate::server::instance::allocate(launcher, &realm.name)?;
    link(launcher, &id, realm)
}

/// Someone the owner invited.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Member {
    pub email: Email,
    /// The sharing permissions Baleya made for them. OneDrive does not
    /// always say who a permission is for, so Baleya keeps their IDs.
    pub permissions: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct MemberFile {
    members: Vec<Member>,
}

/// A realm's members, and any sharing Baleya did not make (a member who
/// shared the folder onward in OneDrive, say).
#[derive(Clone, Debug, Default)]
pub struct Members {
    pub members: Vec<Member>,
    pub foreign: Vec<Permission>,
}

fn owned_at(realm: &Realm) -> Result<&ItemRef> {
    if !realm.mine {
        bail!("only the realm's owner can manage its members");
    }
    realm.at.as_ref().context("not a OneDrive realm")
}

async fn member_file(drive: &Drive, realm_at: &ItemRef) -> Result<(ItemRef, String, MemberFile)> {
    let app = drive.app_folder().await?;
    let app_at = app.at().context("no address for the app folder")?;
    let path = format!("{MEMBERS_DIR}/{}.json", realm_at.item);
    let file = match drive.at_path(&app_at, &path).await? {
        Some(item) => serde_json::from_slice(&drive.download(&item).await?).unwrap_or_default(),
        None => MemberFile::default(),
    };
    Ok((app_at, path, file))
}

/// Who is in one of your realms.
pub async fn members(drive: &Drive, realm: &Realm) -> Result<Members> {
    let at = owned_at(realm)?;
    let (_, _, file) = member_file(drive, at).await?;
    let ours: std::collections::HashSet<&str> = file
        .members
        .iter()
        .flat_map(|m| m.permissions.iter().map(String::as_str))
        .collect();
    let foreign = drive
        .permissions(at)
        .await?
        .into_iter()
        .filter(|p| !p.is_owner() && p.inherited_from.is_none() && !ours.contains(p.id.as_str()))
        .collect();
    Ok(Members {
        members: file.members,
        foreign,
    })
}

/// Invites a friend by email to one of your realms.
pub async fn invite(drive: &Drive, realm: &Realm, email: &Email) -> Result<()> {
    let at = owned_at(realm)?;
    let (app_at, path, mut file) = member_file(drive, at).await?;
    let message = format!(
        "Join my Minecraft realm \"{}\" in Baleya. Sign in to Baleya with this \
         Microsoft account, click Join a realm, and paste this code: {}",
        realm.name,
        RealmCode::of(realm)?
    );
    // One invite can make more than one permission (on a personal OneDrive,
    // a grant and a link), and OneDrive's answer names only some. Keep every
    // permission that appeared, so none of them looks like outside sharing.
    let before: std::collections::HashSet<String> = drive
        .permissions(at)
        .await?
        .into_iter()
        .map(|p| p.id)
        .collect();
    let made = drive.invite(at, email.as_str(), &message).await?;
    let mut ids: Vec<String> = made.into_iter().map(|p| p.id).collect();
    for permission in drive.permissions(at).await? {
        if !before.contains(&permission.id) && !ids.contains(&permission.id) {
            ids.push(permission.id);
        }
    }
    match file.members.iter_mut().find(|m| &m.email == email) {
        Some(member) => member.permissions.extend(ids),
        None => file.members.push(Member {
            email: email.clone(),
            permissions: ids,
        }),
    }
    drive
        .put_at(&app_at, &path, serde_json::to_vec_pretty(&file)?)
        .await?;
    Ok(())
}

/// Takes a member out of one of your realms.
pub async fn remove_member(drive: &Drive, realm: &Realm, email: &Email) -> Result<()> {
    let at = owned_at(realm)?;
    let (app_at, path, mut file) = member_file(drive, at).await?;
    let Some(index) = file.members.iter().position(|m| &m.email == email) else {
        bail!("{email} is not a member");
    };
    for id in &file.members[index].permissions {
        drive.delete_permission(at, id).await?;
    }
    file.members.remove(index);
    drive
        .put_at(&app_at, &path, serde_json::to_vec_pretty(&file)?)
        .await?;
    Ok(())
}

/// Removes sharing Baleya did not make. Returns how many.
pub async fn remove_foreign(drive: &Drive, realm: &Realm) -> Result<usize> {
    let at = owned_at(realm)?;
    let found = members(drive, realm).await?.foreign;
    for permission in &found {
        drive.delete_permission(at, &permission.id).await?;
    }
    Ok(found.len())
}

/// A snapshot's name, as the lock machine knows it.
pub(crate) fn snap_id(id: crate::ids::ManifestId) -> baleya_lock::SnapId {
    baleya_lock::SnapId {
        lock: id.generation.number(),
        seq: id.seq,
    }
}

/// A snapshot the lock machine names, as the realm stores it.
pub(crate) fn manifest_id(id: baleya_lock::SnapId) -> crate::ids::ManifestId {
    crate::ids::ManifestId {
        generation: crate::ids::Generation::from(id.lock),
        seq: id.seq,
    }
}

#[cfg(test)]
mod code_tests {
    use super::*;

    #[test]
    fn a_code_names_the_realm_folder() {
        let at = ItemRef {
            drive: "a38ce7a03ff8bcc4".into(),
            item: "A38CE7A03FF8BCC4!s5d2c".into(),
        };
        let realm = Realm {
            name: "Survival".into(),
            key: String::new(),
            mine: true,
            owner: None,
            at: Some(at.clone()),
            store: Arc::new(crate::realm::store::LocalStore::new("/nowhere")),
        };
        let code = RealmCode::of(&realm).unwrap().to_string();
        assert!(code.starts_with(CODE_PREFIX));
        let read: RealmCode = format!("  {code}\n").parse().unwrap();
        assert_eq!(read, RealmCode(at));
        assert!("hello".parse::<RealmCode>().is_err());
        assert!("baleya-realm:!!!".parse::<RealmCode>().is_err());
    }
}
