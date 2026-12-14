<img src="crates/app/assets/logo.svg" alt="" width="96" align="right">

# Baleya

A fast desktop launcher for modded Minecraft **servers**. Pick a Minecraft
version and a mod loader, or a modpack, and Baleya downloads everything and
runs the server on your own computer. Each server is a **realm**: its world
lives in your OneDrive, and friends you invite can play it, or host it when
you are away. No server to rent, no port forwarding.

The layout follows the familiar launcher pattern (a sidebar of your servers, a
card grid, a detail page with tabs), but the code is written from scratch in
Rust with [GPUI](https://gpui.rs) and [GPUI Kit](https://gpui-kit.com). None of
it is copied from the Modrinth App, which is GPL-licensed.

![Servers](docs/screenshots/servers.png)

**New to Baleya?** Read [the guide](GUIDE.md). The app shows the same guide
on its Guide page.

## What it does

- **Create a server** for Vanilla, Fabric, Quilt, Forge or NeoForge, on any
  Minecraft release, including the 2026 versions (26.x), or on a snapshot.
  Each loader has a one-line note on what it is for. A new modded server
  opens on its Mods tab, ready for "Add mods".
- **Agree to the Minecraft EULA once.** Baleya remembers it and writes
  `eula.txt` for every server after that.
- **Create a server from a modpack** from **Modrinth, CurseForge, FTB,
  ATLauncher or Technic**, or import a Modrinth `.mrpack` or CurseForge `.zip`.
  Client-only mods are skipped.
- **Fewer hand downloads.** Some authors forbid apps from downloading their
  files from CurseForge. Baleya looks each such file up on Modrinth by its sha1
  and, if the same file is there, downloads it from Modrinth instead. Only the
  rest are listed on the Mods tab, with links, to download by hand (as Prism
  Launcher does). Baleya does not get around the authors' choice on CurseForge
  itself. While the server's page is open, Baleya watches the Downloads folder
  and moves each file into the server as soon as it appears, even if the
  browser renamed it (it matches by sha1).
- **Java is handled for you.** Each Minecraft version needs a particular Java
  version; Baleya downloads the right Eclipse Temurin runtime and reuses it.
- **Add mods** from Modrinth or CurseForge. Search only shows mods for your
  loader and Minecraft version; required dependencies install automatically.
  The same mod from two sources is never installed twice (Baleya compares the
  mod ids inside the jars). Toggle or remove mods from the Mods tab.
- **Run the server** with a live console, send commands, and stop it cleanly
  (the world is saved). Closing Baleya stops running servers first: the
  window shows "Stopping servers…" and closes once each has saved, with a
  "Quit now" button for a server that hangs. If Baleya is force-quit or
  crashes, its servers stop too instead of running on in the background.
- **See how to join.** Each server shows the address players on your
  network use, with a copy button.
- **Realms: worlds you share with friends.** Sign in with the Microsoft
  account you play Minecraft with. Each server becomes a realm, kept in a
  folder in your OneDrive (`Apps/Baleya/<name>`). The home page has two
  sections, **My realms** and **Shared with me**.
  - **Invite friends by email** (Members, on your realm's card). The realm
    then shows up in their Baleya.
  - **Anyone in the realm can host it**, one at a time. Hosting downloads
    what changed, runs the server, and shares it through a free Cloudflare
    tunnel, so nobody forwards ports.
  - **Everyone plays at `localhost:35565`.** Click **Play** on a realm, and
    Baleya leads that address to whoever hosts it. When you host, it leads
    straight to your own server.
  - **The world stays saved.** While a realm runs, Baleya uploads what
    changed each time the server saves. When the host stops, Baleya uploads
    the last changes, then hands the realm back. If nobody is hosting, or
    the host is saving, Minecraft says so when you try to join. This works
    for every Minecraft version Baleya runs, back to 1.2.5.
  - **Uploads are small.** Unchanged files never upload twice, and mods that
    Modrinth hosts are linked instead of uploaded. World region files are
    packed with zstd to a third or a half of their size, and when a region
    changes, only what changed inside its chunks uploads: on a test world,
    a save that changed 1035 chunks sent 434 KB instead of 4.4 MB.
  - Servers made before realms move into OneDrive the first time you sign
    in. Until you sign in, Baleya shows only its sign-in screen.
- **See how it is doing.** While a server runs: players online (hover for
  their names), how long it has run, and its CPU and memory use. The sidebar
  lists only running servers, so getting back to a console is one click.
- **Settings**: name, memory, Java version, extra Java arguments, and the
  common `server.properties` fields.
- **Light and dark themes.** Baleya follows the system; the button next to
  its name in the sidebar switches between system, light and dark.

| Console | Mods |
| --- | --- |
| ![Console](docs/screenshots/console.png) | ![Mods](docs/screenshots/mods.png) |

| Discover modpacks | New server |
| --- | --- |
| ![Discover](docs/screenshots/discover.png) | ![New server](docs/screenshots/new-server.png) |

| Dark theme (ATLauncher packs) |
| --- |
| ![Dark theme](docs/screenshots/dark.png) |

## Status

This is an MVP. Everything above works end to end. These were tested on Linux
by installing and booting a real server until it printed `Done`:

| Loader | Minecraft versions booted |
| --- | --- |
| Vanilla | 1.21.1, 26.4 |
| Fabric | 1.21.1, 26.4 |
| Quilt | 1.21.1 |
| Forge | 1.5.2, 1.6.4, 1.7.10, 1.12.2, 1.20.1, 1.21.1, 26.4 |
| NeoForge | 1.21.1, 26.4 |

Also booted these modpacks, each installed and run until `Done`:

| Modpack | Source | Server |
| --- | --- | --- |
| Cobblemon Official Modpack | Modrinth | Fabric 1.21.1, 34 mods |
| Create+ | Modrinth | NeoForge 1.21.1, 105 mods |
| Nomifactory CEu 1.7.7 | CurseForge (API, and the `.zip` imported from disk) | Forge 1.12.2, 139 mods |
| FTB StoneBlock 4 1.25.0 | FTB | NeoForge 1.21.1, 388 mods |
| SkyFactory One 1.0.5 | ATLauncher | Forge 1.16.5, 109 mods |
| Tekkit 2 1.2.6 | Technic (server download) | Forge 1.12.2, 121 mods |
| Tekkit | Technic | Forge 1.6.4 |
| Hexxit, Voltz | Technic | Forge 1.5.2 |
| Tekkit Classic | Technic (the pack's own server jar) | Minecraft 1.4.7 or older |
| DNS Techpack 3.0.9 | ATLauncher (Forge merged into the game jar) | Forge 1.4.7, 36 mods |

Also tested: adding mods with dependencies from Modrinth and CurseForge and
booting with them, including the same dependency from both; every screen of the
app, driven on a virtual display.

### The CurseForge API key

CurseForge only answers apps that send an API key, and each app needs its own
(apply at [console.curseforge.com](https://console.curseforge.com/)). The key
is **built into release builds**: set `BALEYA_CURSEFORGE_KEY` when compiling.
CI does this from the repository secret `CURSEFORGE_API_KEY`. Builds without a
key work, with CurseForge switched off. For development, setting
`BALEYA_CURSEFORGE_KEY` at run time overrides the built-in key. Never commit
the key.

**Not yet tested on macOS or Windows.** The code makes Windows-safe choices
(Windows run scripts for Forge and NeoForge, no console window popping up,
UTF-8 console output, Windows paths), and CI builds on both, but nobody has
clicked through it there yet. See [Next steps](#next-steps).

## Example: a modpack server in four clicks

Search Discover, pick a pack, accept the EULA and press Create server. Baleya
downloads the loader, Java and every mod, then opens the server page. Press
Start, and the console streams the log until the server is ready.

| | |
| --- | --- |
| ![Search](docs/flow/02-search.png) | ![Install dialog](docs/flow/03-dialog.png) |
| ![Installing](docs/flow/04-installing.png) | ![Running](docs/flow/06-command.png) |

## Running it

You need Rust 1.100 or newer.

```sh
cargo run --release            # the app
cargo run -p baleya-cli -- --help   # the same features from a terminal
```

On Linux you also need `libxkbcommon-dev`, `libxkbcommon-x11-dev` and Vulkan.

### The icon

`crates/app/assets/logo.svg` is the logo. `icon.svg` puts it on a white
rounded square, so it shows on any background; the platform icons are
rendered from it: `icon.ico` is built into the Windows executables,
`icon.icns` is for a macOS app bundle, and `icon.png` (256 pixels) is the
window icon on Linux. Inside the app, the logo is drawn from
`logo-lines.svg` and `logo-accent.svg`, one per color, so it stays sharp at
any size and its lines follow the theme.

CI builds the app for macOS, Windows and Linux on every push to main;
download the `baleya-<OS>` artifact from the Actions tab to try it without
building.

### Installers

[cargo-packager](https://github.com/crabnebula-dev/cargo-packager) makes
them, configured in `crates/app/Cargo.toml`:

```sh
cargo install cargo-packager --locked
cargo packager -p baleya --release -f nsis       # Windows: an installer .exe
cargo packager -p baleya --release -f app,dmg    # macOS: Baleya.app in a .dmg
cargo packager -p baleya --release -f deb,appimage   # Linux
```

They land in `target/packages`. Each is made on its own OS: a Windows
release build needs Windows, since GPUI compiles its shaders with
`fxc.exe`. The Windows installer installs for the current user (into
`%LOCALAPPDATA%\Baleya`), so it needs no administrator, and adds a Start
menu entry; uninstalling keeps servers and worlds. Release builds in CI
(pushes to main) upload the installers as `baleya-installer-<OS>`. They are not signed yet,
so Windows SmartScreen and macOS Gatekeeper warn about them; the guide
tells users how to get past the warning.

### Updates

Installed copies of Baleya update themselves. At launch, Baleya fetches
`latest.json` from the newest GitHub release. If that names a newer version,
a card in the sidebar offers **Update and restart**. Baleya downloads the
update, stops any running servers (they save first), installs it and starts
again. The code is in `crates/app/src/update.rs`; it uses
[cargo-packager-updater](https://crates.io/crates/cargo-packager-updater).

Only the copies that installers put in place update: the Windows installer's
copy, Baleya.app on macOS, and the AppImage on Linux. The `.deb` does not,
and neither does a build you run from `target`.

Every update is signed. The public key is built into Baleya
(`crates/app/assets/update-key.pub`), and Baleya refuses an update whose
signature does not match. The private key and its password are repository
secrets, `CARGO_PACKAGER_SIGN_PRIVATE_KEY` and
`CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD`. Keep a copy of both somewhere
safe: lose them, and copies already installed can never update again.

To release a version:

1. Raise `version` in the workspace `Cargo.toml`, and commit.
2. Tag the commit and push the tag: `git tag v0.2.0 && git push origin v0.2.0`.

CI then builds and signs the installers on all three systems, writes
`latest.json` (`scripts/latest-json.sh`) and publishes them as a GitHub
release. From then on, installed copies offer the update. The macOS update
is built for Apple silicon only.

To test the updater without a release, serve a folder holding a signed file
and a `latest.json` that names it, and run Baleya with
`BALEYA_UPDATE_ENDPOINT=<url of latest.json>`. The ignored tests in
`update.rs` do the same.

### Where files go

| OS | Folder |
| --- | --- |
| macOS | `~/Library/Application Support/Baleya` |
| Windows | `%APPDATA%\Baleya` |
| Linux | `~/.local/share/baleya` |

Set `BALEYA_HOME` to use another folder. Inside it, `servers/<name>/` holds each
server (it runs there, so worlds, mods and configs are ordinary files you can
edit), `java/<major>/` holds Java runtimes, `cache/` holds downloads, and
`app.json` holds the theme choice.

### The CLI

`baleya-cli` exposes the core without the GUI. It is handy for scripts and for
testing installs:

```sh
baleya-cli create "My server" --mc 1.21.1 --loader fabric --accept-eula
baleya-cli add-mod my-server lithium
baleya-cli search "create" --modpacks --mc 1.21.1
baleya-cli modpack --project 5FFgwNNP --version YQpPe5Iu --accept-eula
baleya-cli pack-versions tekkit-2 --source technic
baleya-cli modpack --source atlauncher --project 581 --version 1.0.5 --accept-eula
baleya-cli run my-server
baleya-cli account login                          # Microsoft sign-in
baleya-cli realm create "Survival" --from my-server # upload a server as a realm
baleya-cli realm invite "Survival" friend@example.com
baleya-cli realm host "Survival" --accept-eula    # host until Ctrl+C, then hand back
baleya-cli realm play "Survival"                  # then join localhost:35565
baleya-cli realm list | status | members | remove | delete
```

## How it is built

```text
crates/core   baleya-core: everything except the UI (async, Tokio)
crates/cli    baleya-cli: a thin command-line front end
crates/app    baleya: the GPUI desktop app
```

**`baleya-core`** has one module per job:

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
- `network`: the server's port and the address players on the same network
  join with, taken from the operating system (no network traffic).
- `tunnel`: shares a running server through a Cloudflare quick tunnel, using
  [libcfd](https://crates.io/crates/libcfd) over HTTP/2. Each player arrives
  as a WebSocket upgrade; Baleya answers 101 and then copies raw bytes to the
  server, without WebSocket framing, which Cloudflare does not check. The
  tunnel itself is requested with cloudflared's user agent, because
  Cloudflare refuses others with a 429.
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
  Baleya keeps the IDs of the invites it made, in the owner's app folder.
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
- `host`: hosting a realm: takes the lock, downloads what changed, runs the
  server, opens the tunnel, saves while running (`save-off`,
  `save-all flush`, copy, `save-on`, upload), and hands the realm back on
  stop. Tested end to end with a real server and two "computers"
  (`tests/realm_host.rs`).
- `hostlock`: one host per realm. OneDrive's only reliable "exactly one of
  you wins" operation is creating a file that must not exist yet; overwriting
  with `If-Match` let two writers win in tests. So hosts create numbered lock
  files (`locks/000043.json`), the highest number holds the lock, and the
  holder refreshes a heartbeat file that only it writes. A lock whose
  heartbeat is two minutes old, judged on OneDrive's clock, may be taken
  over, and the old host learns so on its next heartbeat. Tested live:
  `tests/hostlock_live.rs`.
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
  it (sends `stop`, then kills it if it has not exited after 60 seconds).
- `instance`, `properties`, `eula`: server folders and their files.

**`baleya`** (the app) runs the core on a small background Tokio runtime and
awaits its results from GPUI tasks (`runtime.rs`). `state/` holds the shared
state: the servers, running consoles and installs in progress, so they survive
moving between pages; `state/realms.rs` adds signing in, realms, hosting and
playing. Each page is a file in `pages/`. Widgets come from GPUI
Kit; icons are Lucide, and only the ones used are embedded (`assets.rs`).

## Next steps

Suggested order, most useful first:

1. **Try it on macOS and Windows.** Check Java download and unpacking, the file
   picker, "Open folder", and that the console shows text correctly.
2. **Technic packs without a server download.** Baleya refuses them for now.
   Supporting them means reading the client zip or the pack's Solder API and
   guessing which mods are client-only.
3. **Use better controls in Settings.** Booleans and enums in
   `server.properties` are plain text fields; switches and selects would be
   friendlier.
4. **Update mods and modpacks.** The data is stored (`project_id`, `version_id`),
   but there is no "update available" check yet.
5. **Code signing**: sign the Windows installer and notarize the macOS app,
   so the systems stop warning about them. Updates are signed already.
6. Realms:
   - **Test invites with two accounts.** Listing members works; sending an
     invite and joining as a member are untested.
   - Link more files instead of uploading them: the vanilla server jar
     (Mojang publishes its hash) and libraries on Maven, and CurseForge
     files by fingerprint.
   - Show older snapshots, to restore a world ("undo the creeper").
   - Each host uses the realm's memory setting; a host with less RAM may
     want less.
7. Known rough edges:
   - The console may stop one line short of the bottom when a server exits.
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
   - ATLauncher and Technic have no download counts or dates, so "Downloads"
     and "Updated" sorting do nothing for them; ATLauncher's icons are
     banners, cropped to a square.
   - A mod Modrinth calls client-only is skipped from CurseForge and Modrinth
     packs that do not label it. Modrinth is right almost always, but a pack's
     world generation can depend on such a mod.

## Licenses

Baleya is under the [Functional Source License](LICENSE.md)
(FSL-1.1-ALv2). You may read, use, change and share the code for any
purpose except offering a product that competes with Baleya. Two years after
each version is released, that version also becomes Apache-2.0. GPUI and GPUI Kit are Apache-2.0; the bundled Lucide
icons are ISC. Minecraft is a trademark of Mojang; Baleya is not affiliated
with Mojang, Microsoft, Modrinth, CurseForge, FTB, ATLauncher or Technic. Users must accept the
[Minecraft EULA](https://aka.ms/MinecraftEULA) before a server will start.
