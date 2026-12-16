# Developing Baleya

## Running it

You need Rust 1.100 or newer.

```sh
cargo run --release            # the app
cargo run -p baleya-cli -- --help   # the same features from a terminal
```

On Linux you also need `libxkbcommon-dev`, `libxkbcommon-x11-dev` and Vulkan.

CI builds Baleya on macOS, Windows and Linux on every push to main. Each
run's `baleya-<OS>` and `baleya-installer-<OS>` artifacts, on the Actions
tab, let you try a build without making one.

## The CurseForge API key

CurseForge only answers apps that send an API key, and each app needs its own
(apply at [console.curseforge.com](https://console.curseforge.com/)). The key
is **built into release builds**: set `BALEYA_CURSEFORGE_KEY` when compiling.
CI does this from the repository secret `CURSEFORGE_API_KEY`. Builds without a
key work, with CurseForge switched off. For development, setting
`BALEYA_CURSEFORGE_KEY` at run time overrides the built-in key. Never commit
the key.

## The icon

`crates/app/assets/logo.svg` is the logo. `icon.svg` puts it on a white
rounded square, so it shows on any background; the platform icons are
rendered from it: `icon.ico` is built into the Windows executables,
`icon.icns` is for a macOS app bundle, and `icon.png` (256 pixels) is the
window icon on Linux. Inside the app, the logo is drawn from
`logo-lines.svg` and `logo-accent.svg`, one per color, so it stays sharp at
any size and its lines follow the theme.

## Installers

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
menu entry; uninstalling keeps servers and worlds. The installers are not
code-signed yet, so Windows SmartScreen and macOS Gatekeeper warn about
them; the guide tells users how to get past the warning.

## Updates

Installed copies of Baleya update themselves. At launch, Baleya fetches
`latest.json` from the newest GitHub release. If that names a newer version,
a card in the sidebar offers **Update and restart**. Baleya downloads the
update, stops any running servers (they save first), installs it and starts
again. The code is in `crates/app/src/system/update.rs`; it uses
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
`BALEYA_UPDATE_ENDPOINT=<url of latest.json>`.

## Where files go

| OS | Folder |
| --- | --- |
| macOS | `~/Library/Application Support/Baleya` |
| Windows | `%APPDATA%\Baleya` |
| Linux | `~/.local/share/baleya` |

Set `BALEYA_HOME` to use another folder. Inside it, `servers/<name>/` holds each
server (it runs there, so worlds, mods and configs are ordinary files you can
edit), `java/<major>/` holds Java runtimes, `cache/` holds downloads, and
`app.json` holds the theme choice.

## The CLI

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

## What has been tested

These were tested on Linux by installing and booting a real server until
it printed `Done`:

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

Not yet tested by hand on macOS or Windows, though CI builds on both.

Baleya's log is in `<data>/logs/` (`BALEYA_HOME` moves `<data>`). It
records what Baleya does at the `info` level and warnings from libraries;
`RUST_LOG=debug` records more. The CLI and debug builds of the app also
print warnings to the terminal.

Types and tests do different jobs. Types keep rules that would quietly
corrupt data if broken, such as a path that leaves its folder or an upload
by a host that lost its lock (see [ARCHITECTURE.md](ARCHITECTURE.md)).
Tests check what no type can: that a region file compresses and comes back
byte for byte, that a chunk patch rebuilds the right file, that old
Minecraft handshakes parse, that a snapshot moves a world between hosts.
`cargo test` runs these in a few seconds.

Other tests run the real thing. They are ignored by default; run them
with `cargo test -p baleya-core --test <name> -- --ignored`.

- `realm_host`: a realm moves between two computers with a real server.
  In `a_players_build_survives_a_change_of_host`, a real headless
  Minecraft client (mineflayer) joins the first host and places a gold
  block; the second host starts from the realm alone, and the client
  finds the block in the same place.
  `a_friend_follows_the_realm_through_the_tunnel` makes the whole trip a
  friend makes: the client joins through the join proxy, which reads the
  realm's lock and goes through the host's real Cloudflare tunnel. It
  builds on one host and finds the build on the next, at the same
  address, and is told when nobody hosts. These need Node.js and, once,
  `npm ci` in `tests/clients`; the tunnel test also needs Cloudflare's
  port 7844.
  `a_crashed_host_hands_over_its_last_save` kills the first host's
  process outright; the second host waits until the lock goes stale,
  then finds the block from the last save.
  `a_host_cut_off_stops_in_time_and_saves_when_back` cuts the first host
  off from its storage: it must stop its server before the lock goes
  stale, and when it is back in touch it uploads the world under a new
  lock. CI runs all of these on Linux and Windows
  (`.github/workflows/realm.yml`).
- `server_boot`: builds a server for each loader (Fabric, Quilt, Forge,
  old Forge, NeoForge) and two small Modrinth modpacks, starts it, and
  waits until it is ready. CI runs each as its own job, on Linux and,
  for two of them, Windows, on every change to the server code and once
  a week, because Mojang and the loaders change their files without
  warning (`.github/workflows/servers.yml`).
- `hostlock_live`: the host lock on real OneDrive (needs a signed-in
  account in `BALEYA_HOME`). Ten computers race for one realm's lock.
- `onedrive_live`: a realm's whole life on real OneDrive, with two
  Microsoft accounts, A and B, each a Baleya home with a signed-in
  `account.json` (`BALEYA_ACCOUNT_A`, `BALEYA_ACCOUNT_B`). A makes a realm
  and invites B; A hosts, and B joins and builds; then B hosts from
  OneDrive and A finds the build. `BALEYA_LIVE_TUNNEL=off` plays straight
  on each server, for a computer that cannot reach Cloudflare. CI
  (`.github/workflows/onedrive.yml`) runs the first part on Windows and
  the second on a fresh Ubuntu machine, once a week, with two old
  accounts kept only for tests. Their sign-ins are the secrets
  `BALEYA_ACCOUNT_A` and `BALEYA_ACCOUNT_B`; the "Sign in a test account"
  workflow makes them, and every run writes back the newest one (a
  sign-in lasts 90 days), with `BALEYA_SECRETS_TOKEN`, a token that may
  write this repository's secrets.
- The app itself, on two computers (`.github/workflows/app.yml`, weekly
  and by hand): two Windows machines each run the real Baleya app, one
  signed in as A and one as B. `tests/app/drive.py` presses the app's
  buttons through Windows UI Automation, the way a screen reader does,
  and the headless player plays through each app's join address. A hosts;
  B plays and builds; A stops; B hosts; A plays and finds the build. The
  two computers follow each other only through what their own app shows.
  So every element a test needs has a role and a name, which is also what
  a screen reader needs: a realm card is a group named for the realm, and
  its status line is text. `tests/app/dump.py` prints what Windows sees
  of the window; the workflow runs it when a step fails.
- `tunnel_live`, and `.github/workflows/tunnel.yml`: real Minecraft
  clients, from 1.4.7 to 1.21.1, join through a real Cloudflare tunnel.

The host lock also has a model, `specs/hostlock/HostLock.tla`, which the
TLC model checker explores in every order of events it allows.
`hostlock_sim` runs real lock machines under random faults and checks both
promises after every step. `BALEYA_SIM_RUNS` sets how many seeds it runs
(20 by default), and `BALEYA_SIM_SEED` runs one. The live tests wrap their
store in `testing::Watched`, which fails the test the moment the store
breaks a promise the proofs assume: a read that misses a file written
before it began, a file created twice, or a snapshot that skips the newest.

The lock machine, `crates/lock`, carries Verus proofs. Plain cargo builds it
like any other crate; to check the proofs, install Verus (the release in
`.github/workflows/proofs.yml`, with the Rust toolchain it names) and run:

```sh
cd crates/lock
cargo verus verify -p baleya-lock   # the proofs: must verify
./controls.sh                       # the negative controls: each must fail
../../scripts/check-shell.sh        # the shell decides nothing
```

See [HOSTLOCK.md](HOSTLOCK.md).
