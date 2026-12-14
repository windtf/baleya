<img src="crates/app/assets/logo.svg" alt="" width="96" align="right">

# Baleya

Baleya runs Minecraft servers for you and your friends, on your own
computers, with no server to rent and no ports to forward.

Pick a Minecraft version, a mod loader or a modpack. Baleya downloads the
game, the loader, the mods and the right Java, and starts the server.

Each server is a realm: its world lives in your OneDrive, not on one
computer. Invite friends, and any of them can host the realm when you're
away. Everyone joins at the same address, `localhost:35565`, and Baleya
leads them to whoever is hosting.

![Your realms, and a friend's realm she is hosting right now](docs/screenshots/realms.png)

<p>
  <img src="docs/screenshots/server.png" alt="A realm starting up, with its console" width="49%">
  <img src="docs/screenshots/discover.png" alt="Finding a modpack" width="49%">
</p>

## Download

Get the installer for your system from the
[latest release](https://github.com/windtf/baleya/releases/latest):

- **Windows:** `Baleya_…_x64-setup.exe`
- **macOS:** `Baleya_…_aarch64.dmg` (Apple silicon)
- **Linux:** the `.AppImage`, or the `.deb`

Baleya updates itself. Then read [the guide](GUIDE.md), which the app
also shows on its Guide page.

## What it can do

- **Servers for every loader:** Vanilla, Fabric, Quilt, Forge and NeoForge,
  from Minecraft 1.2.5 to today's releases and snapshots.
- **Modpacks** from Modrinth, CurseForge, FTB, ATLauncher and Technic, or
  from a `.mrpack` or CurseForge `.zip` on disk. Mods meant only for the
  game client are left out.
- **Mods** from Modrinth and CurseForge, with their dependencies.
- **Sharing without port forwarding.** The host's server is reachable
  through a free Cloudflare tunnel.
- **Small uploads.** Only what changed since the last save is uploaded,
  down to the changed chunks of the world.
- **A console, player list, and CPU and memory use** for each running
  server.

## How it works

The [guide](GUIDE.md) explains Baleya for players. For the code, see
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). To build Baleya or make a
release, see [docs/DEVELOPING.md](docs/DEVELOPING.md).

Baleya is written in Rust with [GPUI](https://gpui.rs) and
[GPUI Kit](https://gpui-kit.com). It works on Windows, macOS and Linux, but
so far it has been tested most on Linux.

## License

Baleya is under the [Functional Source License](LICENSE.md)
(FSL-1.1-ALv2). You may read, use, change and share the code for any
purpose except offering a product that competes with Baleya. Two years
after each version is released, that version also becomes Apache-2.0.

Minecraft is a trademark of Mojang. Baleya is not affiliated with Mojang,
Microsoft, Modrinth, CurseForge, FTB, ATLauncher or Technic. Each server
asks you to accept the [Minecraft EULA](https://aka.ms/MinecraftEULA)
before it starts.
