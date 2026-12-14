# Realms: plan

Status: agreed in discussion, not built yet.

## The idea

Baleya becomes a launcher for shared Minecraft worlds, a little like Realms,
with no server to pay for:

- Every server is a **realm**. Its files live in the owner's OneDrive.
- The owner **invites friends by email**. Anyone invited can **host** the
  realm on their own computer when nobody else is hosting it.
- **One host at a time.** A lock file in OneDrive makes sure of it.
- Friends join through a **Cloudflare quick tunnel**, so nobody forwards
  ports. Players always join `localhost:35565`.

Every Minecraft account is a Microsoft account, so everyone who plays already
has OneDrive (5 GB free).

## Decisions

| Question | Decision |
| --- | --- |
| Where files live | The realm owner's OneDrive, in one folder per realm |
| Local-only servers | None: every server is a realm |
| Who can invite | Only the owner |
| Hosts at a time | One, enforced by a lock file |
| Address players join | Always `localhost:35565`; no routing by host name |
| Realms joined at a time | One: whichever you picked last |
| Hosting your own realm | Points your gateway straight at your server, with no Cloudflare |
| Share codes | Gone. The tunnel name is in the lock file and never shown |
| When the world syncs | Whenever files change, not on a timer |
| CurseForge blocked files | Uploaded with the realm, so each host need not download them by hand |
| Other mods, server jar, Java | Not uploaded; Baleya downloads them again |
| UI | Two sections: "My realms" and "Shared with me" |

## How it works

### 1. Microsoft sign-in

- Sign-in comes first, since every server lives in OneDrive.
- Baleya signs in with the browser and a loopback redirect (OAuth with
  PKCE; device code as a fallback). It calls Microsoft Graph with
  `Files.ReadWrite.All` (needed to write to folders others shared with you),
  `User.Read` and `offline_access`.
- The app's client ID comes from an Azure app registration (see below). It
  is not a secret.
- Servers made before realms upload once, on first sign-in.

### 2. Realm folders and invites

- A realm is a folder, for example `Baleya/<realm name>/`, in the owner's
  OneDrive.
- **Inviting:** the owner's Baleya calls Graph's `invite` with write
  access. The folder then shows up in the friend's "Shared with me".
- **Owner-only invites are enforced in Baleya.** Members have no Invite
  button. OneDrive itself may let editors share onward on onedrive.com, so
  the owner's Baleya lists the folder's permissions, flags any the owner did
  not grant, and offers to remove them.

### 3. The host lock: `host.json`

The lock is a file, kept correct with Graph's conditional writes:

- **Take:** create `host.json` with `If-None-Match: *`. Only one create can
  succeed.
- **Hold:** rewrite it every 30 seconds with `If-Match: <etag>`, updating a
  timestamp.
- **Take over a stale lock:** a lock not refreshed for about 2 minutes means
  its host crashed or lost the network. Replace it, again with `If-Match`.
- **Generation number:** each new lock increases it. Every upload checks the
  lock is still ours, so a host whose laptop slept and woke up cannot
  overwrite newer work.

Contents:

```json
{
  "generation": 42,
  "host": "Alex",
  "state": "running",
  "tunnel": "big-red-fox-jumps.trycloudflare.com",
  "refreshed_at": "2026-12-14T10:00:00Z"
}
```

`state` is `starting`, `running` or `saving`. The lock is held until the
final upload finishes, so nobody can host from an older copy.

### 4. Syncing files

- **Snapshots:** files are stored as blobs named by their hash, plus one
  `manifest.json` that lists every file and its hash. A sync uploads new
  blobs first, then swaps the manifest with `If-Match`. Readers always see a
  complete world. Unchanged files never upload twice.
- **When:** whenever files change. After a few quiet seconds, Baleya sends
  `save-off`, then `save-all flush`, and waits for the console to say the
  save finished ("Saved the game", or "Save complete" on old versions). It
  copies the changed files to a staging folder, sends `save-on`, and uploads
  in the background. The server pauses for well under a second.
- **In practice:** Minecraft writes the world on its autosave, every 5
  minutes by default, so a crash loses at most that much. Other files, such as
  configs, ops and whitelist changes, sync within seconds.
- **Not uploaded:** the server jar, libraries, Java, and mods Baleya can
  download again (`baleya.json` records each mod's project and version),
  plus logs and crash reports.
- **Uploaded:** the world, configs, and CurseForge files whose authors
  blocked third-party downloads.
- **Cleanup:** blobs no manifest uses are deleted later.
- **Large files:** sent with Graph upload sessions.

### 5. Region compression

Region files are stored like the Linear format does: each chunk's zlib data
is unpacked, and the whole region file is compressed again with zstd.
Linear's authors report files about half the size of Anvil's. This is for
storage only: files turn back into normal `.mca` on download, so any vanilla
or modded server can run them. The format is simple, so we write our own
reader and writer in Rust.

### 6. The gateway on `localhost:35565`

- It leads to one realm at a time, whichever you picked last. Hosting a
  realm also picks it, since the host is usually playing too.
- **You are hosting:** it connects straight to your server on
  `127.0.0.1:<port>`.
- **A friend is hosting:** it reads the tunnel name from the realm's
  `host.json` and goes through Cloudflare, as it does today.
- **Nobody is hosting, or the host is saving:** the player gets a kick that
  explains: "Nobody is hosting this realm right now. Open Baleya and click
  Host to host it."
- The kick works for every Minecraft version, as today.

### 7. Handover

1. A, the host, clicks Stop. The server shuts down, and players see "Server
   closed".
2. A's Baleya uploads the world with the lock still held (`saving`). Others
   see "Alex is saving the world…", and Host is disabled.
3. A's Baleya releases the lock. Anyone connecting gets the "nobody is
   hosting" kick.
4. B clicks Host: B takes the lock, downloads what changed, starts the
   server, and writes the tunnel name into the lock.
5. Everyone's gateway reads the new lock on their next connection. Players
   reconnect and carry on.

### 8. The UI

- Two sections: **My realms** and **Shared with me**.
- Each card shows its state: "Nobody is hosting", "Hosted by Alex", "You're
  hosting", or "Alex is saving the world…".
- **Host** when nobody is hosting; **Play** (copies `localhost:35565` and
  picks the realm) when someone is.
- A **Members** tab for owners: invite by email, remove members.
- The share code tile and the "Join a friend" box go away.
- Closing Baleya while hosting stops the server, uploads, and releases the
  lock first. Closing already waits for servers to stop.

## Already built

- Cloudflare quick tunnels for each running server, with HTTP/2, a 30-second
  limit and Retry.
- The gateway on `localhost:35565`: it reads every handshake format from 1.2.5
  on, and its kicks work for every version.
- Real headless clients join through real tunnels on CI: mineflayer for 1.8
  and later, Minecraft Console Client for 1.4 to 1.6.
- Servers for all five loaders and every modpack source, Java per version,
  ports taken from `server.properties`, and graceful stop on quit.

## Build order

1. **The OneDrive test, first.** A small program that signs in and then
   checks the things the design rests on:
   - `If-None-Match: *` and `If-Match` on personal OneDrive;
   - inviting by email;
   - reading and writing a folder shared with you;
   - whether editors can share onward.
2. Sign-in in the app, realm folders, invites, and the permission check.
3. The host lock, with the refresh loop and takeover.
4. Sync: manifest, blobs, change watching, and the save-off / save-all /
   save-on sequence.
5. The gateway reads the lock; direct connection to your own server.
6. The UI: sections, Host and Play, Members.
7. Region compression.
8. Moving existing servers into realms on first sign-in.

## Left out for now

- **A whitelist of members.** Emails are not Minecraft names, so this would
  need each member to sign in to Minecraft too. Only members can read
  `host.json`, so the tunnel name stays private.
- **Routing by host name** (`worldid.localhost.direct`). Some routers and
  DNS filters block public names that point to 127.0.0.1, and the domain
  belongs to someone else.

## Setup: the Azure app registration

Done once by the project owner. The client ID goes into Baleya's builds.

1. Open <https://entra.microsoft.com> and sign in with the Microsoft account
   that will own the app. If it says the account has no directory, create a
   free Azure account first at <https://azure.microsoft.com/free>; that makes
   one.
2. Go to **Applications → App registrations → New registration**.
3. **Name:** Baleya.
4. **Supported account types:** "Personal Microsoft accounts only". Minecraft
   accounts are personal Microsoft accounts.
5. **Redirect URI:** platform **Public client/native (mobile & desktop)**,
   URI `http://localhost`.
6. Click **Register**, then copy the **Application (client) ID** from the
   overview page.
7. Under **Authentication**, set **Allow public client flows** to **Yes**, for
   the device-code fallback.
8. Under **API permissions → Add a permission → Microsoft Graph → Delegated
   permissions**, add `Files.ReadWrite.All`, `User.Read` and `offline_access`.
   Personal accounts need no admin consent.
9. Do not create a client secret: a desktop app cannot keep one.

Users see an "unverified" note on the sign-in consent screen until the app
has a verified publisher, which needs a business account. That is fine for
now.
