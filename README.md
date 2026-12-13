# Baleya

A fast desktop launcher for modded Minecraft **servers**. Pick a Minecraft
version and a mod loader, or a modpack, and Baleya downloads everything and
runs the server on your own computer. No client, no accounts, no hosting.

The layout follows the familiar launcher pattern (a sidebar of your servers, a
card grid, a detail page with tabs), but the code is written from scratch in
Rust with [GPUI](https://gpui.rs) and [GPUI Kit](https://gpui-kit.com). None of
it is copied from the Modrinth App, which is GPL-licensed.

![Servers](docs/screenshots/servers.png)

## What it does

- **Create a server** for Vanilla, Fabric, Quilt, Forge or NeoForge, on any
  Minecraft release, including the 2026 versions (26.x).
- **Create a server from a modpack**: browse Modrinth modpacks that support
  servers, or import an `.mrpack` file. Client-only mods are skipped, and
  `server-overrides/` are applied.
- **Java is handled for you.** Each Minecraft version needs a particular Java
  version; Baleya downloads the right Eclipse Temurin runtime and reuses it.
- **Add mods** from Modrinth. Search only shows mods that run on a server with
  your loader and Minecraft version; required dependencies install
  automatically. Toggle or remove mods from the Mods tab.
- **Run the server** with a live console, send commands, and stop it cleanly
  (the world is saved). Closing Baleya stops running servers first.
- **Settings**: name, memory, extra Java arguments, and the common
  `server.properties` fields.

| Console | Mods |
| --- | --- |
| ![Console](docs/screenshots/console.png) | ![Mods](docs/screenshots/mods.png) |

| Discover modpacks | New server |
| --- | --- |
| ![Discover](docs/screenshots/discover.png) | ![New server](docs/screenshots/new-server.png) |

## Status

This is an MVP. Everything above works end to end. These were tested on Linux
by installing and booting a real server until it printed `Done`:

| Loader | Minecraft versions booted |
| --- | --- |
| Vanilla | 1.21.1, 26.4 |
| Fabric | 1.21.1, 26.4 |
| Quilt | 1.21.1 |
| Forge | 1.20.1, 1.21.1, 26.4 |
| NeoForge | 1.21.1, 26.4 |

Also tested: installing mods with dependencies and booting with them; installing
the Cobblemon modpack from Modrinth (34 server mods) and booting it; every
screen of the app, driven on a virtual display.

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

CI builds the app for macOS, Windows and Linux on every push; download the
`baleya-<OS>` artifact from the Actions tab to try it without building.

### Where files go

| OS | Folder |
| --- | --- |
| macOS | `~/Library/Application Support/Baleya` |
| Windows | `%APPDATA%\Baleya` |
| Linux | `~/.local/share/baleya` |

Set `BALEYA_HOME` to use another folder. Inside it, `servers/<name>/` holds each
server (it runs there, so worlds, mods and configs are ordinary files you can
edit), `java/<major>/` holds Java runtimes, and `cache/` holds downloads.

### The CLI

`baleya-cli` exposes the core without the GUI. It is handy for scripts and for
testing installs:

```sh
baleya-cli create "My server" --mc 1.21.1 --loader fabric --accept-eula
baleya-cli add-mod my-server lithium
baleya-cli search "create" --modpacks --mc 1.21.1
baleya-cli modpack --project 5FFgwNNP --version YQpPe5Iu --accept-eula
baleya-cli run my-server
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
  keep working.
- `modrinth`, `mods`, `modpack`: Modrinth search (through the
  [`ferinth`](https://crates.io/crates/ferinth) client), mod installs with
  dependencies, and `.mrpack` installs written from the
  [public format spec](https://support.modrinth.com/en/articles/8802351-modrinth-modpack-format-mrpack).
  Every download is checked against its hash.
- `runner`: starts the server, streams its console, sends commands, and stops
  it (sends `stop`, then kills it if it has not exited after 60 seconds).
- `instance`, `properties`, `eula`: server folders and their files.

**`baleya`** (the app) runs the core on a small background Tokio runtime and
awaits its results from GPUI tasks (`runtime.rs`). `state.rs` holds the shared
state: the servers, running consoles and installs in progress, so they survive
moving between pages. Each page is a file in `pages/`. Widgets come from GPUI
Kit; icons are Lucide, and only the ones used are embedded (`assets.rs`).

## Next steps

Suggested order, most useful first:

1. **Try it on macOS and Windows.** Check Java download and unpacking, the file
   picker, "Open folder", and that the console shows text correctly.
2. **Add CurseForge** (and other sources, as Prism Launcher does). Many
   packs, such as Nomifactory, are only on CurseForge. This needs three things:
   - An API key. CurseForge gives keys to apps that apply at
     console.curseforge.com; ship it with the app or let users paste their own.
   - Importing CurseForge pack zips (`manifest.json` lists project and file IDs
     instead of URLs, and loaders as `forge-47.2.0`).
   - A fallback for mods whose authors forbid third-party downloads
     (`allowModDistribution: false`): list them and open their pages so the
     user can download them by hand, as Prism does.
   A `Source` trait in core (search, versions, download) would keep Modrinth
   and CurseForge equal, the same way loaders are.
3. **Use better controls in Settings.** Booleans and enums in
   `server.properties` are plain text fields; switches and selects would be
   friendlier.
4. **Update mods and modpacks.** The data is stored (`project_id`, `version_id`),
   but there is no "update available" check yet.
5. **Show CPU, memory and player count** for running servers.
6. **Dark theme toggle** (GPUI Kit has light and dark themes built in).
7. **Packaging**: a signed macOS `.app` and a Windows installer
   (see GPUI Kit's packaging guide).
8. Known rough edges:
   - Closing the window while servers run freezes it for up to 30 seconds while
     they save. A "Stopping servers…" message would help.
   - The console may stop one line short of the bottom when a server exits.
   - Forge for Minecraft 1.12 and older is untested; old installers fetch from
     hosts that no longer exist.

## Licenses

Baleya is Apache-2.0. GPUI and GPUI Kit are Apache-2.0; the bundled Lucide
icons are ISC. Minecraft is a trademark of Mojang; Baleya is not affiliated
with Mojang, Microsoft or Modrinth. Users must accept the
[Minecraft EULA](https://aka.ms/MinecraftEULA) before a server will start.
