# How Baleya is built

Baleya is written from scratch in Rust, with [GPUI](https://gpui.rs) and
[GPUI Kit](https://gpui-kit.com) for the interface. No code is copied from
GPL-licensed launchers such as the Modrinth App. It is a workspace of
four crates:

```text
crates/core   baleya-core: everything except the UI (async, Tokio)
crates/cli    baleya-cli: a thin command-line front end
crates/app    baleya: the GPUI desktop app
crates/lock   baleya-lock: the host lock as a pure state machine, with its
              Verus proofs (no async, no files, no clocks)
```

**`baleya-core`** keeps one module per job, in five folders:

```text
src/server/     making and running a server: mojang, java, loader,
                instance, properties, eula, network, runner, stats, guard
src/content/    mods and modpacks: source, modrinth, curseforge, ftb,
                atlauncher, technic, modpack, mods, handoff
src/microsoft/  sign-in and OneDrive: account, onedrive
src/realm/      shared worlds: realm (mod.rs), host (with host/shell, the
                lock machine's shell, and host/work), hostlock, snapshot,
                region, store
src/net/        letting friends in: tunnel, join, handshake
src/            shared pieces: http, ids, logs, paths, progress, remote,
                util
```

The modules, in the order a server needs them:

- `mojang`: Minecraft versions and vanilla server jars.
- `java`: downloads Temurin from the Adoptium API, one runtime per Java major
  version. On Apple Silicon it falls back to an Intel build for Java 8, which
  has no ARM build.
- `loader`: one `Loader` enum for all five loaders. Each lists its versions and
  installs into a server folder, and all of them produce the same
  `LaunchTarget` (the Java arguments that start the server). Fabric downloads a
  ready-made launcher jar; Quilt, Forge and NeoForge run their official
  installers. For Forge and NeoForge, Baleya reads the `run.sh` / `run.bat` the
  installer writes rather than guessing file paths, so new installer layouts
  keep working. Forge for 1.5.2 and older downloads helper libraries at first
  start from an address Forge has since removed; Baleya fetches them first
  from Prism Launcher's mirror (`files.prismlauncher.org/fmllibs`), reading
  the names from Forge's own jar. Before 1.5.2 Forge had no installer and was
  copied into the game jar; for such packs Baleya merges the "jar mods" into
  the vanilla server jar (`minecraft_server_modded.jar`), keeping vanilla's
  manifest.
- `source`: the five sources (`Source::Modrinth`, `CurseForge`, `Ftb`,
  `AtLauncher`, `Technic`) behind one set of types, the way `loader` treats
  loaders. `modrinth` uses the [`ferinth`](https://crates.io/crates/ferinth)
  client; the others are small clients for the few endpoints Baleya needs
  (`furse`, the CurseForge crate, lacks search and pins an older `reqwest`).
  - `atlauncher` reads each pack version's `Configs.json` (mods with folder
    types, links, md5 and server flags) and its `Configs.zip`. Only mods the
    server needs and the pack selects by default are installed, plus the mods
    linked to them and their dependencies.
  - `technic` builds servers from a pack's own server download: it copies the
    mods and configs, skips the jars, scripts and `libraries/` that start a
    server, and reads the Minecraft and loader versions from those files
    (Technic's own Minecraft version is often stale). Forge has no installer
    before Minecraft 1.5.2, so for older packs Baleya keeps the whole download
    and starts the server jar the pack's start script names. Technic's search
    API has no "popular" list, so an empty search shows a fixed list of
    well-known packs.
- `handoff`: watches the Downloads folder for hand downloads.
- `modpack`: every source turns its pack format into one `PackPlan` (game,
  loader, files, folders to copy, manual downloads), and one installer builds
  the server from it. `.mrpack` support follows the
  [public format spec](https://support.modrinth.com/en/articles/8802351-modrinth-modpack-format-mrpack).
  Files a pack leaves unlabeled are checked against Modrinth's server-support
  data; FTB labels every file, so its labels are trusted as they are.
- `mods`: the mods folder, and installs with dependencies from either source.
  Every download is checked against its hash.
- `network`: the server's port. A server never keeps 25565 or the proxy's
  35565: the first time it runs it gets a free port chosen by the operating
  system, saved in `server.properties`. Players never type it, since they
  come in through the proxy or the tunnel.
- `tunnel`: shares a running server through a Cloudflare quick tunnel, using
  [libcfd](https://crates.io/crates/libcfd) over HTTP/2. Each player arrives
  as a WebSocket upgrade; Baleya answers 101 and then copies raw bytes to the
  server, without WebSocket framing, which Cloudflare does not check. The
  tunnel itself is requested with cloudflared's user agent, because
  Cloudflare refuses others with a 429.
  The app keeps one tunnel open in the background from sign-in
  (`tunnel::LauncherTunnel`), so the minutes Cloudflare takes to route a
  new tunnel pass before anyone hosts. It checks the tunnel from outside
  (`join::reaches`: three passes, five seconds apart, then once a minute)
  and shows the result on the realms page. A tunnel that worked and then
  fails three checks in a row has a dead name; the app closes it and opens
  a new one, waiting 10 s, 30 s, 2 min, then 5 min between tries. Only one
  realm can borrow it at a time (`Lent`), and only while Cloudflare routes
  it; hosting again just points it at the new server's port.
- `join`: the friend's side. A proxy on `localhost:35565` reads the
  Minecraft handshake, opens the tunnel over TLS with the same upgrade, and
  then copies bytes both ways. If it cannot, it answers in the client's own
  protocol, so Minecraft shows why.
  Tested end to end on CI (`.github/workflows/tunnel.yml`): bytes through
  a real tunnel on macOS, Linux and Windows, and real headless clients
  ([mineflayer](https://github.com/PrismarineJS/mineflayer) for 1.8 and
  later, [Minecraft Console Client](https://github.com/MCCTeam/Minecraft-Console-Client)
  for 1.4 to 1.6) joining and chatting through a share code
  (`tests/clients/tunnel_e2e.sh`). The proxy can also lead to a realm: on
  each join it reads who hosts the realm from its lock, so players follow
  the realm from host to host.
- `account`: Microsoft sign-in for realms. The browser flow
  with PKCE and a one-off `localhost` redirect, or a device code; tokens are
  kept in `account.json`, readable only by the user. It asks for
  `Files.ReadWrite.All`, because a realm someone shared with you lives in
  their OneDrive, which the narrower app-folder permission cannot reach.
- `onedrive`: the few Microsoft Graph calls realms need, including large
  uploads in pieces and sharing.
- `store`: where a realm's files live, behind one small interface, with one
  version for OneDrive and one for a folder on disk (used by tests). Moving
  realms to other storage later means adding one more.
- `realm`: listing, creating and deleting realms, inviting members, and
  finding sharing Baleya did not make (OneDrive lets members share onward).
  Baleya keeps the IDs of the permissions each invite created, in the
  owner's app folder. A realm is joined by its code, `baleya-realm:`
  followed by the drive and folder IDs in base64url. Joined realms are
  listed in `.joined.json` in the friend's own app folder; a realm that
  stops answering (403 or 404) drops off the list. OneDrive's
  "shared with me" list is not used: in tests it was still missing a
  shared folder twenty minutes after the invite.
- `snapshot`: a realm's copy in its store. Files are stored as blobs named
  by their hash, and each snapshot is a numbered manifest listing every
  file. New blobs upload first and the manifest last, so readers always see
  a complete server. Manifest names start with the host lock's number, so a
  host that lost the lock cannot publish over the new one. Logs, caches and
  `eula.txt` are not synced.
- `region`: packs region files for storage, like the Linear format: every
  chunk is unpacked and the whole file compressed with zstd. A packed
  region turns back into a normal region file on download. A changed region
  uploads as a patch: each changed chunk is compressed with its last version
  as the zstd dictionary, so it costs only what changed. The uploader keeps
  a packed copy of each region as last synced (`.baleya/synced`); readers
  apply the patches in order. Once a region's patches add up to its own
  size, the next save stores it whole again.
- `host`: hosting a realm: takes the lock, opens the tunnel, downloads
  what changed, runs the server, and marks the realm running only once
  friends can reach it, so nobody sees a realm they cannot join. The tunnel
  opens first because Cloudflare takes minutes to route it; that wait now
  overlaps the download and the boot. It learns the server's port once the
  server starts (`tunnel::ServerPort`), and until then tells anyone who
  arrives that the server is still starting. "Open" means more than registered:
  Cloudflare publishes a new tunnel's name and route some minutes after it
  connects (two to eight in our runs), so the host probes its own tunnel
  through every edge address
  (`join::probe`) and says it is running only after three probes in a row
  pass, five seconds apart. After eight minutes it warns that friends
  cannot reach the tunnel yet, and keeps probing. If the tunnel fails three times,
  ten seconds apart, it stops, saves and hands the realm back. It saves
  while running (`save-off`,
  `save-all flush`, copy, `save-on`, upload), and hands the realm back on
  stop. `HostOptions.tunnel` says how friends get in (`Sharing`): no
  tunnel, a new one, or the launcher's. With the launcher's, the probes
  pass as soon as the server is up. Tested end to end with a real server
  and two "computers" (`tests/realm_host.rs`); the second hosts through a
  launcher tunnel and must be reachable within a minute of its server
  starting.
- `hostlock`: one host per realm. OneDrive's only reliable "exactly one of
  you wins" operation is creating a file that must not exist yet; overwriting
  with `If-Match` let two writers win in tests. So hosts create numbered lock
  files (`locks/000043.json`), the highest number holds the lock, and the
  holder refreshes a heartbeat file that only it writes. A lock whose
  heartbeat is two minutes old, judged on OneDrive's clock, may be taken
  over, and the old host learns so on its next heartbeat. The host's name
  and account come from OneDrive's record of who created the lock file,
  not from what the lock file says, so nobody can host under another
  name. `hostlock` itself only carries out requests; every decision about
  the lock (when to take, beat, fence, publish, let go) is made by
  `LockMachine` in `crates/lock` (`baleya-lock`), a pure state machine with
  no clock, files or async, checked by Verus proofs. `realm/host/shell.rs`
  feeds it events and runs its orders, and decides nothing itself. The full
  design, its rules, the proofs and what happens when things fail are in
  [HOSTLOCK.md](HOSTLOCK.md). Tested live (`tests/hostlock_live.rs`) and
  under random faults (`tests/hostlock_sim.rs`).
- `ids` and `util::RelPath`: rules kept by types.
  Each value is checked or normalized once, where it enters Baleya, so
  code that holds one never checks it again.
  - `AccountId`, `Email` and `Digest` (a file hash) are lower case from
    the start, so two are equal exactly when they mean the same thing.
  - `ServerId` is one plain folder name, and `RelPath` a path that stays
    inside its folder, so nothing Baleya writes lands outside the server
    folder, whatever a modpack, archive or realm says.
  - `Generation` and `ManifestId` sort the way locks and snapshots must.
  - `HostState::Running` carries its tunnel, so no heartbeat can say a
    realm is running when nobody could join it.
  - `realm::RealmCode` is parsed once, where it is pasted.
  - `host::run` is a small state machine. The server is starting or up;
    once up, its tunnel is off, opening, probing, connected, or waiting to retry,
    and each state holds only what it needs (a retry timer exists only
    while waiting). The loop ends for one named reason, and that reason
    alone decides whether to save, hand back, or bail.
  - In the app, a server is stopped (and maybe crashed) or live. Only a
    live server has a start time, players, and the `Hosting` of its realm,
    with its stage. The app runs nothing but hosted realms: a server folder
    whose realm is gone or was never uploaded is a backup
    (`AppState::is_backup`), which can be made a realm again or deleted.
    First sign-in lists the servers made before realms in
    `Prefs::to_migrate`, and each leaves the list only once its upload
    worked. The command line still runs any folder (`baleya run`).
  - `host::with_saves_paused` is the only way to pause the server's own
    saving while Baleya copies the world, and it always turns saving back
    on, however the copy ends.
  - `snapshot::upload` fails with `UploadError::LockLost` when someone took
    over hosting, so the host knows to stop at once rather than retry.
  - `util::Retry` holds every retry rule: how many tries, and how long to
    wait between them.
  - `remote::RemoteError` sorts every network failure by what to do next:
    *unreachable* (busy or offline: try again), *denied* (signed out or
    removed from a realm: the user must act) or *failed* (anything else).
    The kind is set where the failure starts (an HTTP status, a dropped
    connection, an expired sign-in), and retry code reads it instead of
    guessing from the message. So a missing file or a full disk is
    reported at once, not tried six times.
  - A job is running with progress or failed with a message, and a dialog
    is idle, busy, or failed, so no screen can show both.
- `handshake`: reads the first packet of every Minecraft protocol: 1.7 and
  later, 1.3 to 1.6, 1.2.5 and the old server-list pings.
- `stats`: CPU and memory of the server process, via
  [`sysinfo`](https://crates.io/crates/sysinfo), and players joining and
  leaving, read from the console.
- `guard`: stops servers if Baleya dies. On macOS and Linux a watchdog (Baleya's
  own executable, run with `--baleya-watchdog`) sends the server SIGTERM, so
  Java's shutdown hooks save the world. On Windows the server joins a job
  object that Windows ends with Baleya.
- `runner`: starts the server, streams its console, sends commands, and stops
  it: it sends `stop` and waits as long as the save takes. It kills the
  process only when a person asks (Force stop, Quit now, or a second
  Ctrl+C); Baleya never kills a server on its own.
- `instance`, `properties`, `eula`: server folders and their files.
- `folder`: one Baleya at a time per server folder. Running a server,
  hosting a realm, and uploading a server as a realm each first take the
  folder (`Folder::take`), an operating-system file lock that the
  operating system lets go of when the process dies, crash included;
  `runner::start` and the host's shell cannot be called without one. A
  second Baleya, such as the command line while the app hosts the same
  realm, is refused and told who holds it. Different realms and servers
  can run at once: the app allows one realm at a time, the command line
  any number.

**Logs.** `logs` writes Baleya's own log to `<data>/logs/`, one file a day
for seven days, for the app (`baleya.*.log`) and the CLI (`baleya-cli.*.log`).
Lines go straight to the file, not through a background thread, so the last
lines before a crash survive. A panic is logged with its place and a
backtrace. A panic on the main thread also leaves a note that the next
launch reports, and on Windows, where release builds have no console, it
shows a message box (`system/crash.rs`). Hosting logs each step it reports;
server console lines stay in the server's own `logs/`. Nothing is sent
anywhere.

**`baleya`** (the app) runs the core on a small background Tokio runtime and
awaits its results from GPUI tasks (`system/runtime.rs`). `state/` holds the
shared state: the servers, running consoles and installs in progress, so they
survive moving between pages; `state/realms.rs` adds signing in, realms,
hosting and playing, and `state/prefs.rs` the saved settings. Each page is a
file in `pages/`. `ui/` holds the window's frame (`workspace.rs`) and the
pieces pages share: widgets, icons, formatting and the theme. Widgets come
from GPUI Kit; icons are Lucide, and only the ones used are embedded
(`ui/assets.rs`). `system/update.rs` updates Baleya itself.

## Known limits

- On Windows, if Baleya is force-quit, its servers end at once and lose
  changes since the last autosave (Minecraft autosaves every five minutes).
  Windows has no way to ask them to save first. On macOS and Linux they
  save.
- For Forge 1.16 and older, Baleya downloads the vanilla server itself,
  because old installers use retired Mojang URLs.
- Plain Forge servers can only be made for Minecraft 1.5.2 and later, the
  first version with a Forge installer. Modrinth draws the same line.
- New Java 8 updates treat mods signed with SHA-1 and no timestamp, which
  is how mods were signed around 2013, as unsigned. Some (Railcraft) then
  stop the server with "Tampering Detected". On Java 8 Baleya starts the
  server with a small security file (`baleya-java8.security`) that allows
  those signatures again; Java's other limits stay on.
- Technic packs without a server download are refused.
- ATLauncher and Technic have no download counts or dates, so "Downloads"
  and "Updated" sorting do nothing for them.
- A mod Modrinth calls client-only is skipped from CurseForge and Modrinth
  packs that do not label it. Modrinth is almost always right, but a pack's
  world generation can depend on such a mod.

## Third-party code

GPUI and GPUI Kit are Apache-2.0. The bundled Lucide icons are ISC.
`crates/app/assets/unknown_server.png` is Minecraft's default server icon,
by Mojang.
Installers and updates use cargo-packager and cargo-packager-updater
(Apache-2.0 or MIT).
