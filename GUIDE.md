# How to use Baleya

Baleya runs Minecraft servers on your own computer and keeps each world in
your OneDrive, so that any friend you invite can play in it, or run it when
you can't. Nobody rents a server, and nobody has to leave their computer on.

## Realms

A realm is a Minecraft world plus everything its server needs: the version,
the mods, the settings. It lives in OneDrive, not on any one computer.

Think of a realm as a board game that a group of friends shares. Whoever
wants to play takes the box home, sets it up, and everyone comes over to
play at that friend's house. When they are done, they pack it up and put it
back on the shelf, with every piece where they left it. The next friend
picks up the game exactly where it was.

In Baleya, taking the box home is called **hosting**. The friend who hosts
runs the server on their computer, and everyone else joins them. When the
host stops, Baleya saves the world to OneDrive and hands the realm back, so
anyone else can host it next. Only one person can host a realm at a time,
which is what keeps the world from splitting into two versions.

## Installing

- **Windows:** run the `Baleya_…_x64-setup.exe` installer. It installs
  Baleya for you alone, so it needs no administrator password, and adds it
  to the Start menu.
- **macOS:** open the `.dmg` and drag Baleya into Applications.
- **Linux:** install the `.deb` package, or make the `.AppImage` executable
  and run it.

Baleya's installers are not signed yet, so Windows and macOS warn you
about them. On Windows, a blue box says "Windows protected your PC": click
**More info**, then **Run anyway**. On macOS, opening Baleya the first time
fails: open **System Settings**, go to **Privacy & Security**, and click
**Open Anyway** next to the message about Baleya.

You don't need to install Java: Baleya downloads the right version for
each Minecraft version by itself.

Baleya keeps itself up to date. When a new version comes out, a box in
the sidebar says so. Click **Update and restart**: Baleya stops your
servers, which save their worlds first, installs the new version and opens
again. If you installed the `.deb` on Linux, update it the way you
installed it.

## Getting started

1. **Open Baleya and sign in with Microsoft.** Use the same account you
   play Minecraft with. Every Microsoft account comes with 5 GB of OneDrive
   storage, which holds many worlds.
2. **Allow access to your OneDrive files.** Microsoft will ask whether
   Baleya may read and write your files. Baleya needs this to open realms
   that friends share with you, which sit in *their* OneDrive. It touches
   only its own folder, `Apps/Baleya`, and the realms shared with you.

If your computer has no browser, click **No browser? Sign in with a code
instead**. Baleya shows a short code; type it into
`microsoft.com/link` on your phone.

If you used Baleya before realms existed, your old servers become realms
the first time you sign in.

## Making a realm

Click **New realm** at the top of the Realms page. You choose four things:

- **Name.** Anything you like; your friends will see it.
- **Minecraft version.** The newest release is picked for you. Tick
  *Show snapshots* only if you want test versions of the next update.
- **Mod loader.** Leave it on **Vanilla** for plain Minecraft. Pick a
  loader only if you want mods:
  - **Fabric** or **Quilt** for performance and utility mods, and for new
    Minecraft versions.
  - **Forge** or **NeoForge** for big content mods, especially on older
    versions.

  With any loader, every player needs the same loader and mods installed in
  their own game.
- **Memory.** How much of your computer's memory the server may use. The
  default suits a few friends; give big modpacks more.

Then click **Create**. Baleya downloads the server, uploads the realm to
your OneDrive, and shows it under **My realms**.

**From a modpack.** Open **Discover modpacks**, search, and click
**Install**. Baleya finds packs on Modrinth, CurseForge, FTB, ATLauncher
and Technic. If you have a pack as a file (`.mrpack` or a CurseForge
`.zip`), click **Import modpack file…** in the New realm window instead.

Some CurseForge authors forbid other apps from downloading their files.
When a pack needs such a file, Baleya shows a link to the file's page.
Download it in your browser as usual; Baleya watches your Downloads folder
and picks it up by itself.

## Hosting

Each realm card shows who is hosting it. When the dot is grey and the card
says *Nobody is hosting*, click **Host**.

The first time, Minecraft's license (the EULA) appears. You must agree to
it before any Minecraft server will start; Baleya remembers your answer.

Then Baleya:

1. downloads the latest copy of the world, if someone else changed it;
2. starts the server;
3. opens a tunnel through Cloudflare, so friends can reach it;
4. saves the world to OneDrive about once a minute while you play.

The card says *You're starting it* until the tunnel is open, and then
*You're hosting*. Friends can join only from that moment. If Baleya cannot
reach Cloudflare after three tries, it stops the server, saves, and hands
the realm back, because a realm nobody can join is no use to anyone. Check
your internet connection and try again.

To finish, click **Stop**. The button reads *Saving…* while Baleya uploads
the last changes, and the card then says *Nobody is hosting* again. Closing
Baleya's window does the same thing: it stops the server, saves, and hands
the realm back before it quits.

Baleya never cuts a server off: it waits as long as the save takes. A big
world can take a minute or two. If you can't wait, click **Force stop**
while the button reads *Stopping…*. That ends the server at once, and play
since the last save is lost. Baleya also offers it if the server stops
answering.

**If your computer crashes or loses its connection,** the realm stays
yours for two minutes, in case you come back. After that, a friend can host
it from the last save, which is at most about a minute old. When you host
again yourself, Baleya keeps anything your computer saved after its last
upload.

## Playing

You join every realm the same way, at one fixed address:

1. In Baleya, click **Play** on the realm's card. (If you are the host, skip
   this: your own realm is already selected.)
2. In Minecraft, choose **Multiplayer**, then **Add Server**, and type
   **`localhost:35565`** as the address. You only do this once.
3. Join that server.

Baleya listens at that address and passes you on to whoever is hosting,
wherever they are. Your friends need no port forwarding and no IP
addresses: Baleya connects through Cloudflare's network. To switch to a
different realm, click **Play** on that realm's card; the address stays the
same.

If nobody is hosting, Minecraft shows a message saying so. Host the realm
yourself, or ask a friend to.

## Inviting friends

Only the realm's owner can invite. Click the people icon on a realm card to
open **Members**, then type the email address of your friend's Microsoft
account. OneDrive sends them an email with the realm's code, which looks
like `baleya-realm:…`. **Members** also shows the code, with a button to
copy it, so you can send it another way.

Your friend needs Baleya too. They click **Join a realm** on the Realms
page and paste the code. The realm then appears under **Shared with me**,
and they can play or host it. The code only works for people you invited;
anyone else gets "this realm is not shared with you".

The same window removes members, and **Delete realm** deletes the realm
and its saves from your OneDrive. Click it twice to confirm. Copies on
people's computers stay where they are.

On your own computer, the copy becomes a **backup**, listed at the bottom
of the Realms page. So does the copy of a realm you left, and a server
that Baleya could not upload when you first signed in. A backup doesn't
run. **Make it a realm** uploads it as a new realm, and **Delete** removes
it from your computer for good.

## The server page

Click a realm card to open its server page. It has up to three tabs.

- **Console** shows what the server says, and lets you type commands into
  it, such as `say hello` or `op YourName`.
- **Mods** lists the mods. Search Modrinth or CurseForge to add more, and
  disable or remove mods you don't want. Restart the server for changes to
  take effect, and remember that players need the same mods.
- **Settings** sets the server's memory, its Java version, and its
  `server.properties` options, such as the game mode or difficulty. Fields
  you leave empty keep the server's default.

While you host, the page also shows who is online, how long the server has
been running, and how much of your computer it uses.

## Storage

Each realm is a folder under `Apps/Baleya`. Baleya keeps it small in three
ways:

- **Mods that Modrinth hosts are not uploaded.** The realm records a link
  instead, and each host downloads the mod from Modrinth.
- **Worlds are compressed** to about a third or half their size.
- **Each save uploads only what changed.** A Minecraft world is stored in
  region files, each covering a patch of land. When you play, Baleya uploads
  just the changes inside the regions you touched, which is usually a few
  hundred kilobytes, not the whole world.

Baleya also keeps the last ten saves and deletes older ones.

## Troubleshooting

**Minecraft says "Nobody is hosting".** Nobody is running the realm right
now. Click **Host** in Baleya.

**Minecraft can't connect to `localhost:35565`.** Baleya must be open on
*your* computer, since it is what listens at that address. Check that you
clicked **Play** on the right realm.

**The card says someone else is hosting, but they aren't playing.** Their
Baleya may have crashed or lost its connection. Wait two minutes; the realm
then frees itself.

**The server stops right after it starts.** Open the **Console** tab to
read the error. Most often a mod doesn't match the Minecraft version or
the loader.

**Players are told their mods don't match.** Every player needs the same
loader and the same mods as the realm. The **Mods** tab lists them.

**Saving fails.** Baleya tries again by itself. If it keeps failing, check
your internet connection and that your OneDrive isn't full.

**Something else went wrong.** Baleya writes down what it does in a log on
your computer, one file a day, and keeps the last seven days. To find it,
open the **Guide** page and click **Open logs folder** at the top. If you
ask for help, send the newest file. Baleya never sends the log anywhere by
itself. It names your realms and the folders on your computer, so look it
over before you share it.

## Command line

Everything above also works from a terminal with `baleya-cli`. For example,
`baleya-cli realm list` lists your realms and `baleya-cli realm host "My
realm"` hosts one. Run `baleya-cli --help` to see the rest.
