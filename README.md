# Scrip

Scrip is a shared feed of clips, links, quick notes and files across your own devices. Paste or
share something on one, and it is on all of them. There is no account, and no server
can read your clips: devices pair with a one-time invite and a six-digit code, sync end to end
encrypted over a direct connection when they can (through a relay that forwards only encrypted
bytes when they can't), and keep their data in a local database.

<p align="center"><img src="docs/media/demo.gif" alt="A clip sent from a laptop arrives on a phone" width="720"></p>

<p align="center"><a href="docs/media/scrip-launch.mp4">Watch the 35-second video</a></p>

> **Early beta.** [Download it](https://github.com/notashwinii/scrip/releases) for Linux and
> Android. The iPhone app is not available to install yet.
> Scrip has not been independently audited. See [Status](#status) and [Security](#security).

## Status

| Piece | State |
| --- | --- |
| `scrip` CLI and `scripd` daemon (Linux) | Usable |
| Peer-to-peer sync engine | Usable |
| Blind spool (`scrip-spool-server`) and offline delivery through it | Usable |
| Desktop app (Linux) | Usable; needs `scripd` (starts it if it can) |
| Guest rooms (`scrip guest`) and the browser guest page (`apps/guest-web`) | Usable |
| Android app | Beta; syncs only while open ([limits](#android-app)) |
| iOS app | Unsigned CI builds ([details](#ios-app)) |
| Files and images (`scrip drop`, `scrip grab`) | Usable (up to 1 GiB per file) |

The CLI targets Linux. macOS should work but is not tested.

## Install

Download the latest beta from [GitHub Releases](https://github.com/notashwinii/scrip/releases):

- **Debian, Ubuntu and derivatives (x86-64):** the `.deb`, installed with
  `sudo apt install ./Scrip_*_amd64.deb`. It includes the app, `scrip` and `scripd`.
- **Other Linux (x86-64):** the `.AppImage`. Run `chmod +x Scrip_*.AppImage` and open it. It
  brings its own `scripd`, but does not put the `scrip` command on your `PATH`.
- **Android 10 and later (arm64):** open the `.apk` on the phone and allow your browser or file
  manager to install it.

All devices in a mesh should run the same release while Scrip is in beta.

### Install the Linux CLI from source

You need a Rust toolchain (stable, 2024 edition).

```sh
git clone https://github.com/notashwinii/scrip.git
cd scrip
cargo install --locked --path apps/cli
```

This installs two programs into `~/.cargo/bin`:

- `scripd` is the background service. It owns this device's data and does the syncing.
- `scrip` is the command you type. It talks to the local `scripd`.

## Quick start

Do this on **each** device. `scrip start` shows a checklist of what is set up and the next
command to run, so it is a good place to start and to return to.

1. Start the daemon and leave it running:

   ```sh
   scripd
   ```

   To run it in the background on login instead, see [Run scripd on login](#run-scripd-on-login).

2. On the first device, create an invite:

   ```sh
   scrip invite
   ```

   It prints an invite (`scrip://pair/…`) and waits. The invite works once, for 10 minutes.

3. On the second device, join with that invite. The second device must not have any clips yet.

   ```sh
   scrip join 'scrip://pair/…'
   ```

4. Both devices now show the same six-digit code, such as `614-126`, at the same time. Answer
   `y` on each only if the two are exactly the same. If they differ, answer `n`: someone else is
   using your invite, and neither device joins.

5. That's it. Add a clip on one device:

   ```sh
   scrip add "the wifi password is on the fridge"
   ```

   It appears on the other device within a few seconds:

   ```sh
   scrip list
   ```

To add a third device, run `scrip invite` on any device that is already paired.

## Commands

| Command | What it does |
| --- | --- |
| `scrip add TEXT…` | Add a clip. With no text, reads piped standard input (`echo hi \| scrip add`). A lone `http(s)` URL is saved as a link. Piped input that is binary or longer than 32 KiB is saved as a file. |
| `scrip drop FILE…` | Add files (up to 1 GiB each). |
| `scrip grab [REF]` | Save the newest file, or the file `REF`, into the current directory. `-o DIR` saves elsewhere; an existing file is never replaced unless you add `--force`. |
| `scrip list` (`ls`) | Show recent clips, newest first. `-n 50` shows more, `-q word` searches. |
| `scrip get REF` | Print one clip's content. A file's bytes are printed only into a pipe or redirect. |
| `scrip paste` | Print the newest text or link clip. |
| `scrip clipboard on` / `off` / `clipboard` | Sync this device's clipboard both ways (Linux and macOS): copies here become clips, and clips from other devices are pasted in. `scrip clipboard` shows whether it is on. |
| `scrip clipboard notify on` / `off` | Announce a clip from another device when it lands on the clipboard, or keep arrivals quiet. On by default; `scrip clipboard notify` shows the choice. |
| `scrip burn REF` | Destroy a clip on every device. |
| `scrip pin REF` / `scrip unpin REF` | Pinned clips never expire. Others expire after 7 days. |
| `scrip pad` | Print the shared scratchpad. |
| `scrip pad TEXT…` | Replace the scratchpad. `scrip pad -` reads it from standard input. |
| `scrip sync` | Sync with every other device now, and with the mesh's spool if it has one. Syncing also happens automatically. |
| `scrip spool` | Show the mesh's spool and how its last round went. |
| `scrip spool set URL` / `scrip spool off` | Use a spool for offline delivery, or stop using one. The setting applies to every device in the mesh. |
| `scrip devices` | List the devices in your mesh. |
| `scrip devices remove REF\|NAME` | Remove another device: it stops syncing and the mesh secret rotates. It keeps the clips it already has. The question shows the device's id ending (names can be edited by any device). `--yes` skips the question. |
| `scrip devices dismiss` | Clear the warning about a contested removal (see **Removing a device** under [How it works](#how-it-works)). |
| `scrip leave` | Leave the mesh: another device removes this one, then every clip, file and key here is deleted and this device starts again unpaired. `--yes` skips the strong confirmation. |
| `scrip status` | Show this device's name, id, pairing state and spool. |
| `scrip start` | Show what is set up (daemon, devices, clipboard, spool) and the next command to run. |
| `scrip invite` | Invite another device, as described above. |
| `scrip join INVITE` | Join another device's mesh. |
| `scrip guest [-t TEXT]… [FILE]…` | Share with someone who has no Scrip: makes a [guest room](#share-with-someone-who-has-no-scrip-guest-rooms) and prints its link and QR code. |
| `scrip guest list` / `pull [ROOM]` / `close ROOM` | Show your guest rooms, import what guests sent as clips, or close a room. |

`REF` is the 8-character reference that `scrip list` shows at the start of each line. Any unique
ending of a clip's id of 4 characters or more works too. `scrip devices remove` accepts a full
device id, a unique id ending, or the device's name.

Add `--json` to any command for machine-readable output.

### Use it in pipes

`scrip` reads and writes plain bytes, so it works with other tools:

```sh
git diff | scrip add                 # send a diff to your other machine
scrip paste | wl-copy                # newest clip onto the Wayland clipboard
scrip paste | xclip -selection c     # ...or the X11 clipboard
scrip get 7314b62e > notes.txt       # save a clip to a file
wl-paste -t image/png | scrip add    # a screenshot: binary input becomes a file (clip.bin)
scrip drop ~/scans/*.pdf             # several files at once
scrip grab -o ~/Downloads            # the newest file, into ~/Downloads
scrip get 9a0c41d2 | tar -x          # a file's bytes, straight into another program
```

`scrip add` looks at piped input before storing it. Valid UTF-8 text of up to 32 KiB becomes a
text clip; anything else becomes a file named `clip.bin` (or `clip.txt` for longer text). A file
moves through the local socket as a stream, so large files are never loaded into memory whole.

Piped input is stored exactly as given, and when the output is piped, `scrip get`,
`scrip paste` and `scrip pad` write it back byte for byte. On a terminal, they add a missing final
newline, and they replace control characters that could rewrite the screen with `?` (clips
come from other devices). `scrip list` always shows one cleaned-up line per clip.

### Sync your clipboard (Linux and macOS)

`scrip clipboard on` makes `scripd` sync the clipboard in both directions. Copy text on this
device and it becomes a clip (a lone link becomes a link); copy an image and it becomes a file
clip named `copied-YYYYMMDD-HHMMSS.png`. Copy something on another device, or add a clip there,
and the newest clip arrives on this device's clipboard, ready for Ctrl+V (Cmd+V on macOS),
without clicking. The setting is per device and never synced, and it stays on across restarts
until `scrip clipboard off`. `scrip clipboard` shows whether it is on, how incoming clips
notify, or why it cannot run.

The clipboard backend is chosen at start:

- **Wayland** uses `wl-clipboard` (`wl-paste --watch` and `wl-copy`) and notices a change the
  moment it happens.
- **X11** has no reliable clipboard watch, so it is polled every 500 ms with `xclip`. A copy
  arrives up to half a second later, and a second image with exactly the same offered types is
  not noticed until the type list changes. Install `xclip` to use it.
- **macOS** polls `pbpaste` every 500 ms and writes incoming text with `pbcopy`. It is text only
  in this version: images copied on a Mac are not saved, and images from other devices are not
  put on the clipboard. `scripd` builds here, but this path is not tested yet.

Without a supported session `scrip clipboard` says what is missing: install `wl-clipboard`
(Wayland) or `xclip` (X11). Windows is not supported: `scripd` needs a Unix socket.

When an incoming clip is put on the clipboard, a desktop notification says which device it came
from and previews it (some text, a link's host or an image's file name, never more). On Linux
this uses `notify-send`; on macOS, `osascript`. At most one notification appears every two
seconds, so a burst of clips does not stack up. The setting is per device and on by default:
`scrip clipboard notify off` makes arrivals quiet, `scrip clipboard notify on` turns them back
on, and `scrip clipboard notify` shows the current choice. Without the notification program the
clip still arrives; it is only the notification that is skipped.

Turning it on (or `scripd` starting at login) only considers clips created from then on, so it
never dumps old history onto the clipboard, and an incoming clip is written only when it is newer
than anything else in the feed. It skips:

- whatever was already on the clipboard when watching started, so something you copied earlier
  is never saved
- text that a password manager marks as sensitive on Linux (X11 password managers set the same
  `x-kde-passwordManagerHint` target, which is read before any content)
- empty or whitespace-only text, text over 32 KiB, and images over 50 MiB
- duplicates, including copies of content Scrip recently added or showed, so the app's copy
  button and `scrip paste | wl-copy` do not create a second clip, and an incoming clip is not
  copied back out as a new one
- incoming files that are not images (a PDF or a zip is not put on the clipboard), and incoming
  images whose bytes are not on this device and cannot be fetched within a few seconds

On macOS, password-manager copies are **not** detected: those apps mark items with
`org.nspasteboard.ConcealedType`, which `pbpaste` cannot see. If you use a password manager that
copies to the clipboard, turn clipboard sync off (`scrip clipboard off`), or only turn it on
while you are not copying secrets from that app.

Phones cannot watch the clipboard in the background: iOS and Android block clipboard access
unless the app is in the foreground. Windows is not supported.

## Configuration

| Setting | Flag | Environment | Default |
| --- | --- | --- | --- |
| Data directory | `scripd --data-dir` | `SCRIP_DATA_DIR` | `$XDG_DATA_HOME/scrip` (usually `~/.local/share/scrip`) |
| Socket | `--socket` (both programs) | `SCRIP_SOCKET` | `$XDG_RUNTIME_DIR/scrip.sock`, or `scripd.sock` in the data directory if that is unset |
| Device name | `scripd --name` | | the host name |
| Background sync interval | `scripd --sync-interval SECS` | | `60`, minimum `5` (plus a sync shortly after every change) |
| Network listen address | `scripd --bind` | | `0.0.0.0:0` (any free port) |
| Local network only | `scripd --offline` | | off |
| Guest page for guest room links | `scrip guest --web URL` | `SCRIP_GUEST_WEB` | `https://scrip.widgo.dev/r/` |

`--offline` turns off the public relays and address lookup. Devices then reach each other only
by direct address, which works on one network but not across the internet. Offline devices also
forget each other's addresses when `scripd` restarts: if both restart, they cannot find each
other again until you pair them anew. It is mainly for testing.

Set `RUST_LOG=scripd=debug` to see each background sync in the daemon's output.

## Deliver to devices that are offline (spool)

Without help, two devices exchange clips only while both are online. A spool closes that gap:
a device that cannot reach another one drops what it has not seen into an encrypted mailbox
on the spool, and the other device picks it up when it wakes, even if the first device is
gone by then. The spool keeps each drop for 48 hours and can never read it.

No spool is configured by default. Offline delivery and guest rooms need one: run a spool you
control or trust, then set it on any device with `scrip spool set URL` and sync.

1. Run `scrip-spool-server` on a machine both devices can reach (a small VPS is enough), behind
   a TLS reverse proxy such as Caddy or nginx:

   ```sh
   cargo install --locked --path crates/scrip-spool-server
   SCRIP_SPOOL_AUDIENCE=spool.example.com \
   SCRIP_SPOOL_ADDR=127.0.0.1:8787 \
   SCRIP_SPOOL_DIR=/var/lib/scrip-spool \
   scrip-spool-server
   ```

   `SCRIP_SPOOL_AUDIENCE` must be exactly the host name in the URL devices use, and include
   `:port` when that URL uses a non-default port (for example `spool.example.com:8443`). Point
   the proxy's `https://spool.example.com` at `127.0.0.1:8787`, and give it per-IP rate limits
   and header, idle and send timeouts.

   | Variable | Default | Meaning |
   | --- | --- | --- |
   | `SCRIP_SPOOL_AUDIENCE` | (required) | The spool's public host, with `:port` when the URL uses a non-default port |
   | `SCRIP_SPOOL_ADDR` | `127.0.0.1:8787` | Listen address |
   | `SCRIP_SPOOL_DIR` | `./spool-data` | Where envelopes are stored |
   | `SCRIP_SPOOL_MAILBOX_MIB` / `SCRIP_SPOOL_MAILBOX_ENTRIES` | `200` / `1000` | Per-mesh limits |
   | `SCRIP_SPOOL_TOTAL_MIB` / `SCRIP_SPOOL_TOTAL_ENTRIES` | `10240` / `200000` | Whole-spool limits |
   | `SCRIP_SPOOL_POW_BITS` | `20` | Proof of work for a mesh's first upload (rises as the spool fills) |
   | `SCRIP_SPOOL_UPLOAD_SLOTS` / `SCRIP_SPOOL_DOWNLOAD_SLOTS` | `32` / `256` | Concurrent transfers |
   | `SCRIP_SPOOL_CORS_ORIGINS` | (empty: off) | Web page origins allowed to call the spool from a browser, comma-separated (`https://guest.example.com`; plain `http` only for `localhost` and loopback addresses), or `*`. Needed for [guest rooms](#share-with-someone-who-has-no-scrip-guest-rooms). |

2. On any paired device, set the spool for the whole mesh:

   ```sh
   scrip spool set https://spool.example.com
   scrip sync
   ```

   The other devices learn the setting at their next sync. Only `https` URLs are accepted. A
   plain `http://localhost` (or loopback address) URL is used only by the device that set it,
   or by devices running `scripd --offline`; other devices ignore it, so no device can aim the
   others at services on their own machine.

Each `scripd` then checks the spool when it starts, on every background sync, and on
`scrip sync`. After a sync round that missed some device, it uploads what that device may lack:
changes since its last upload, burns, clip content, and files up to 1 MiB. Larger files still
travel only directly between devices. When every device was reached directly, nothing is
uploaded.

What the spool learns: your mesh's mailbox id (derived from the mesh secret, not reversible),
when and from which IP address devices upload and download, and the padded size of each drop.
Each drop is encrypted with a key derived from the mesh secret and signed by the device that
made it; devices apply drops only from devices listed in the mesh.

Limits to keep in mind:

- A current member who leaks the mesh secret (or a stolen device that has not been removed yet)
  can list, download and decrypt every drop in the mesh's current mailbox, delete drops, and
  fill it. Signatures only stop such a holder from getting its own changes applied if it is not
  a member. Removing the device rotates the secret and the spool key epoch (see **Removing a
  device** under [How it works](#how-it-works)), which closes this for everything new; drops
  the old epoch already left in the old mailbox stay readable to it until they expire.
- The notice a removal drops into the old mailbox is best effort: the removed device holds that
  mailbox's credentials too and can delete it. The remover keeps the notice on disk and drops
  it again every few hours until it expires (48 hours), across restarts, but a member that is
  offline for longer, or whose copy was deleted, learns of the removal only at its next sync
  with a remaining device.
- The spool's operator can delete or withhold drops (but not read them). Scrip itself never
  deletes a drop: they expire after 48 hours, so a clip burned within 48 hours of being
  dropped stays on the spool, encrypted, until then.
- Delivery through the spool is best effort within those 48 hours. Withheld or deleted drops,
  and devices that stay offline longer, are caught up only when devices meet directly.

## Desktop app (Linux)

`apps/app` is a small window onto the same `scripd`: the feed, newest first with pinned clips
on top, the shared scratchpad, search, adding text, links and files, saving files, pairing a
new device (invite with QR code, or join with a pasted invite), and the spool setting. Like
`scrip`, it never opens your data itself; `scripd` stays its only owner.

Build it (needs `libwebkit2gtk-4.1`, `gtk3`, `libsoup3`, `librsvg` and, for the tray icon,
`libayatana-appindicator`; on Arch: `pacman -S webkit2gtk-4.1 libayatana-appindicator`):

```sh
pnpm install
pnpm --filter @scrip/app dev      # development window with live reload
pnpm --filter @scrip/app bundle   # release build and .deb / AppImage in target/release/bundle
```

Build releases with `bundle`, which puts the built window inside the program. A plain
`cargo build --release` of the app is refused, because without that step the program would
load its window from the development server.

- **scripd.** On start the app connects to `$SCRIP_SOCKET`, else `$XDG_RUNTIME_DIR/scrip.sock`.
  If nothing answers, it starts `scripd` (the one next to the app's executable, else the first
  on `PATH`) in the background, and it keeps running after the window closes. If that is not
  possible, the window says why and offers **Try again**. Running `scripd` as a user service
  ([below](#run-scripd-on-login)) avoids the question altogether. Only absolute directories
  on `PATH` are searched.
- **First run.** A short tour points out the feed, the composer, adding a device, and (on a
  phone) the clipboard-on-open settings or (on Linux) `scrip clipboard on`. Skip it or press
  Escape; open it again from Settings with **Show walkthrough**.
- **Updates from other devices** appear within about two seconds: the window asks `scripd`
  for changes every two seconds while it is visible (skipping a turn while the last request is
  still running), and not at all while hidden. A `scripd` that does not answer within 15
  seconds (3 minutes for **Sync**) counts as gone.
- **Devices.** Settings › Devices lists the mesh. Each other device has **Remove** (confirmed in
  a system dialog: it stops syncing and keeps the clips it already has). **Leave this mesh** on
  this device asks the other devices, one at a time, until one removes it, then deletes this
  device's clips, files and keys (overwriting the files where the filesystem allows) and starts
  it again unpaired. A contested removal shows a warning here until you dismiss it.
- **The scratchpad** saves shortly after you stop typing, one save at a time. Each save names
  the text it started from, and `scripd` refuses it if another device changed the scratchpad
  in the meantime, so nobody's edit is silently undone. The window then keeps your text and
  lets you choose: **Use their version** or **Keep mine**. Text you typed while `scripd` was
  unreachable, or before the window reloaded, is kept and saved once it is back.
  (`scrip pad TEXT` on the command line still replaces the scratchpad outright.)
- **Pairing.** Both devices show the same six-digit code at the same time, and each confirms it
  in a system dialog rather than in the window. Changing the spool, removing a device and
  leaving the mesh also ask in a system dialog first. An invite works only while its dialog is
  open: closing the dialog or hiding the window withdraws it.
- **Closing the window** hides it to the tray when a tray is available (click the tray icon to
  bring it back, or use its menu to quit); without a tray, closing quits.
- **Links** open in your browser only if they are `http` or `https`. **Save** asks where to put
  the file and downloads it from another device first if it is not here yet. File names from
  other devices are shown and suggested already cleaned (no folders, control characters or
  direction tricks), exactly as they will be saved.
- To work on the interface without the app or `scripd`, run `pnpm --filter @scrip/app vite:dev`
  and open <http://localhost:1420/>: a browser outside the app gets example data (`?empty`
  starts with none, `?down` shows the "can't reach scripd" screen).

## Share with someone who has no Scrip (guest rooms)

A guest room is a short-lived shared drop box on your spool that anyone can open in a web
browser, with nothing to install. You put clips and files in; they read them, and can send text
and files back.

```sh
scrip guest -t "the slides are attached" talk.pdf     # prints a QR code and a link
scrip guest --ttl 24h                                 # an empty room for them to send to you
scrip guest pull                                      # import what they sent into your clips
scrip guest close 3f9a01c2                            # close the room now
```

- The room lives 1 hour by default (`--ttl 30m`, up to `24h`). Everything your device puts in
  it expires with it.
- Each item holds just under 25 MiB (25 MiB minus 512 bytes). A lone `http(s)` URL given with
  `-t` is shared as a link.
- The room uses the mesh's spool, or `--spool URL`. The spool must allow the guest page's origin
  in `SCRIP_SPOOL_CORS_ORIGINS` (browsers refuse to talk to it otherwise), e.g.
  `SCRIP_SPOOL_CORS_ORIGINS=https://scrip.widgo.dev` for the hosted page.
- `scrip guest pull` adds what guests sent to your feed like any clip, credited to
  `guest room <ref>`, so it reaches your other devices. Each envelope is imported at most once.
  Nothing a guest sends is ever opened automatically. File names are cleaned, and file types
  come from the cleaned name, not from the guest.
- `scrip guest close` deletes everything in the room and leaves a "closed" note that the guest
  page honours: it stops sending and says the room was closed. Closed and expired rooms are
  never read again.

### The guest page

The link opens the guest page at `--web URL`, else `$SCRIP_GUEST_WEB`, else
`https://scrip.widgo.dev/r/`. The page is `apps/guest-web`: build it with
`pnpm --filter @scrip/guest-web build` and serve `apps/guest-web/dist` from any static host.

`apps/guest-web` builds two pages: the project's landing page at the root and the guest room page
at `/r/`. A room link opened at the root (as links made before rooms moved to `/r/` were) is
forwarded to `/r/` in the browser, so the key never reaches the server.

`scrip.widgo.dev` is a dedicated origin for these pages alone, and builds of it are deployed from
`main` by `.github/workflows/guest-web.yml`.

### Hosting the guest page

The project's copy lives on Cloudflare Pages, which serves custom response headers (GitHub Pages
cannot). The workflow uploads
`apps/guest-web/dist` with `wrangler pages deploy` whenever `main` changes the page.

**One-time setup (maintainer).** In the Cloudflare dashboard:

1. **Workers & Pages → Create → Pages → Direct Upload**, and name the project `scrip-guest`.
   Do not connect a Git repository: the workflow deploys, so builds run in Actions.
2. Open the project and choose **Custom domains → Set up a custom domain**, then enter
   `scrip.widgo.dev`. `widgo.dev` is already on Cloudflare, so accepting the CNAME record it
   offers creates the DNS entry and the certificate. Wait until the domain shows **Active**.
3. Under **My Profile → API Tokens → Create Token**, make a token with the **Cloudflare
   Pages:Edit** permission (the "Edit Cloudflare Workers" template is broader than needed).
   Limit it to this account.
4. Copy the account id from the Workers & Pages overview (right-hand column).
5. In the repository, add **Settings → Secrets and variables → Actions → New repository
   secret** for `CLOUDFLARE_API_TOKEN` (the token) and `CLOUDFLARE_ACCOUNT_ID` (the id). The
   workflow fails with an explicit message naming whichever secret is missing, and skips on
   forks, which cannot read the repository's secrets.

**Rotating the credentials.** Create a replacement token in Cloudflare (Pages:Edit, same
account), update `CLOUDFLARE_API_TOKEN` in the repository, then delete the old token in
Cloudflare. The account id does not change; update `CLOUDFLARE_ACCOUNT_ID` only if the project
moves to another account.

**Headers.** The build generates `apps/guest-web/dist/_headers` from the policy in
`apps/guest-web/src/csp.ts`, and a test keeps the checked-in `apps/guest-web/public/_headers`
identical, so the response header and the page's `<meta>` policy cannot drift. The header
repeats the meta policy and adds the directives a meta tag cannot carry:

- `Content-Security-Policy: frame-ancestors 'none'` stops other sites embedding the room and
  clicking through the interface. The page also refuses to render inside a frame, for hosts
  that forget the header. The policy allows no inline script or style, no third-party origin,
  and only `https` spools (plus loopback for local testing) for `connect-src`.
- `Referrer-Policy: no-referrer` keeps the page URL out of any `Referer` sent to a spool or
  another site. Room keys travel after the `#` and never leave the browser either way.
- `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`,
  `Cross-Origin-Opener-Policy: same-origin`, `Cross-Origin-Resource-Policy: same-origin`,
  `Permissions-Policy` (camera, microphone, geolocation, usb, payment and the rest denied) and
  `Strict-Transport-Security` close the usual side channels.
- Hashed files under `/assets/*` are cached for a year and marked immutable; `/` and
  `/index.html` are `no-cache`, so a deploy is picked up on the next visit.

**Reaching a spool.** Guest rooms talk to the spool from the browser, so the spool must allow
the page's origin. With `scrip-spool-server` on `spool.widgo.dev` behind a TLS reverse proxy:

```sh
SCRIP_SPOOL_AUDIENCE=spool.widgo.dev \
SCRIP_SPOOL_ADDR=127.0.0.1:8787 \
SCRIP_SPOOL_DIR=/var/lib/scrip-spool \
SCRIP_SPOOL_CORS_ORIGINS=https://scrip.widgo.dev \
scrip-spool-server
```

Then point the mesh at `https://spool.widgo.dev` with `scrip spool set`. To run your own spool on
a server (systemd, Caddy and firewall limits included), follow [deploy/spool](deploy/spool/README.md).

**Self-hosting.** Any static host works: run the build, upload `apps/guest-web/dist`, and send
the same headers yourself (the checked-in file is in Cloudflare's `_headers` format; nginx,
Caddy and others need them in their own configuration). Point links at your origin with
`scrip guest --web https://guest.example.com/` or `SCRIP_GUEST_WEB`, and allow that origin in
`SCRIP_SPOOL_CORS_ORIGINS`. Use an origin of its own: a page served from a shared origin (a
path on someone else's site, or GitHub Pages) can be read by any other page on that origin.

**Trust.** Whoever serves the page can change it to read room keys, so host it on an origin you
control. `scrip.widgo.dev` is the maintainer's dedicated origin for this page; self-host it if
you do not trust that.

### What the link allows (trust model)

- Each room has its own random key, unrelated to your mesh's secret, so a guest link never
  exposes your own clips. Everything in the room is encrypted on your device or in the guest's
  browser, and the spool stores only ciphertext.
- **The link is the whole key.** Anyone who has it can read every item, add items, and also
  **delete or replace** items, and can upload items that stay on the spool for up to 48 hours,
  past the room's own lifetime. Any link holder can also close the room for the other guests.
  Items are not signed: the page cannot tell which ones you wrote, so it labels them "Someone
  with the link". Share the link only with the people meant to have it.
- Closing and expiry bind only well-behaved clients. A link holder can keep writing to the
  room's mailbox after you close it, or after it expires. Your device therefore keeps the room's
  key after closing or expiry and deletes whatever appears there every ten minutes (whenever
  `scripd` runs), until the room's expiry plus 48 hours. After that, anything uploaded before
  the room expired is gone from the spool anyway, and the key is forgotten. Your device never
  reads a closed or expired room again.
- The key is in the link after the `#`. Browsers never send that part to any server, so neither
  the page's host nor the spool sees it in requests or logs. It stays in the address bar so a
  reload works. "Leave this room on this page" (or expiry) removes it from the open page.
  However, **the browser's history, and any history sync, still holds the link** until it is
  cleared.
- Whoever serves the guest page could change it to steal room keys. Host it yourself if you do
  not trust the default host.
- The spool sees the room's mailbox id, sizes and times, and the IP addresses of whoever uses
  it, like any other drop.

## Android app

The same window runs on Android (10 and later). A phone has no `scripd`: the app runs Scrip's
service itself and keeps its data in the app's private storage, so uninstalling the app (or
clearing its storage) deletes this device's clips. Other devices see it under the name you gave
the phone in its settings, or its maker and model.

### Build and install

You need the Android SDK (platform 36, build-tools 36, an NDK, command-line tools), JDK 21 and
the Rust targets `aarch64-linux-android` (phones) and `x86_64-linux-android` (emulators).

```sh
export ANDROID_HOME=~/Android/Sdk
export NDK_HOME=$ANDROID_HOME/ndk/28.2.13676358
export JAVA_HOME=/usr/lib/jvm/java-21-openjdk   # newer JDKs are too new for Gradle's Android plugin
rustup target add aarch64-linux-android x86_64-linux-android
pnpm install
pnpm --filter @scrip/app tauri android build --apk --debug --target aarch64 x86_64
adb install -r apps/app/src-tauri/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk
```

`pnpm --filter @scrip/app tauri android dev` runs it on a connected phone or emulator with live
reload. The Android project is `apps/app/src-tauri/gen/android`; the CI workflow
`.github/workflows/android.yml` builds an arm64 debug APK on `main` and uploads it when run manually.

**Release builds.** `tauri android build --apk` (without `--debug`) gives an unsigned
`app-universal-release-unsigned.apk`; sign it with your own key before installing:

```sh
keytool -genkeypair -keystore ~/scrip-release.jks -alias scrip -keyalg RSA -keysize 4096 -validity 10000
zipalign -P 16 4 app-universal-release-unsigned.apk scrip-aligned.apk
apksigner sign --ks ~/scrip-release.jks --out scrip.apk scrip-aligned.apk
apksigner verify --verbose scrip.apk
```

Keep the keystore out of the repository (`*.jks`, `*.keystore` and `keystore.properties` are
ignored). An update must be signed with the same key as the installed app.

### What works

- Everything the desktop window does: feed, scratchpad, search, pairing (the six-digit code is
  confirmed in a system dialog), the spool, copying, opening links in the browser.
- **Scan an invite QR code.** The join form has a **Scan QR code** button that opens the camera.
  Only a Scrip invite (a `scrip://pair/...` link or the invite text itself) fills the form; any
  other code is refused, and the camera opens only when the button is tapped.
- **Share to Scrip.** Scrip appears in the share sheet for text, links and files, one or many at
  a time. Text becomes a clip (a lone `http(s)` link becomes a link), text longer than 32 KiB a
  file named `shared.txt`, and each file a file clip under its name. Before anything is read
  or saved, a system dialog lists what was shared (a preview of each text, each file's name and
  size, the count and total) and asks **Save to Scrip** or **Cancel**: Android lets any app
  send straight to Scrip without the share sheet, so nothing is added without you. A toast
  then says what was saved ("Saved to Scrip", or why something was not). Files are read straight from the sharing app,
  up to 1 GiB each and 100 items per share. Scrip accepts only content handed over by another
  app: a share pointing at a file path, or at Scrip's own files, is refused.
- **Add files** opens the system file picker. **Save** opens the system's "create document"
  dialog, so a file can go to Downloads or any folder or document provider; nothing needs a
  storage permission.
- **Sync** runs while the app is open: at once when it starts or comes back to the foreground,
  shortly after each change, and every minute. Downloads and the spool round work as on the
  desktop.
- **Clipboard on open.** Two opt-in settings in the app's Settings, off by default and kept on
  this phone. **Add what I copied when I open Scrip** adds what you copied in another app as a
  clip when you come back to Scrip — text or an image. **Copy the newest clip when I open Scrip**
  puts the newest text, link or image clip from another device on the clipboard: images go on as
  images when their bytes are already on the phone and they are at most 50 MiB. Adding runs
  first, so what was copied on the phone is added here and then never copied back (Scrip does
  not copy a clip this device wrote). An image becomes a file clip named
  `copied-YYYYMMDD-HHMMSS.png` (or `.jpg`, `.heic`…), the same naming the desktop uses.
  Android and other apps can mark a copy as sensitive (password managers do): such a copy is
  skipped before any of it is read, and everything Scrip itself puts on the clipboard is marked
  sensitive too, so other apps can skip it. With this setting on, text you copied and then
  opened Scrip with — a password included — is sent like any other text; Scrip says so on the
  setting.
- **Quick Settings tile.** Add **Send to Scrip** to the shade (Edit tiles, drag it in). Tapping
  it reads the clipboard once, right then, while its own silent activity has focus: text or one
  image, refused if the copy is marked sensitive. It then opens Scrip, which lists what arrived
  and saves it only after you confirm, and a toast says **Sent to Scrip**. If Scrip is already
  in front when you tap the tile, the item is picked up the next time Scrip comes to the
  foreground. The tile never saves anything on its own and has no background service.
- The window respects the status bar, navigation bar, display cutouts and the keyboard, which
  never covers the text field you are typing in.

Permissions: network access, network/Wi-Fi state, and the camera (only to scan an invite).

### Limits

- **No sync while the app is closed or in the background.** Android pauses the app soon after
  you leave it. Use a spool so changes reach the phone (and leave it) the next time the app is
  opened. A periodic background job (WorkManager) is planned.
- **The clipboard is read only while the app is open and focused.** Android lets the focused
  app read the clipboard, so what you copied elsewhere is added when you come back to Scrip
  (or when you tap the tile), never while it is in the background. A foreground that came from a
  `scrip://` link or an opened document does not read the clipboard at all.
- **Clipboard images are capped at 50 MiB** and are only copied from another device when their
  bytes are already downloaded; Scrip never waits for a download to put something on the
  clipboard. An image no longer on the clipboard may still be a clip in the feed.
- **Large transfers stop when you leave the app.** A file download or upload in progress is
  resumed the next time the app is open (transfers resume where they stopped).
- **Sharing opens Scrip.** The share is saved in the background, but the app comes to the
  front; you can go straight back.
- **A shared link with a title** (some apps send "Title https://…") is kept as a text clip.
- **Spool certificates** are checked against the Mozilla root certificates built into Scrip,
  not the phone's certificate store: a spool behind a certificate from a private CA you
  installed on the phone is refused. Public certificates (e.g. Let's Encrypt) work.
- If Scrip's data cannot be opened, the window says why; restart the app after fixing it.

## iOS app

> **Release testing pending.** The [iOS workflow](https://github.com/notashwinii/scrip/actions/workflows/ios.yml)
> builds an unsigned IPA. Installing it requires signing. An iPhone can also send to and receive
> from your devices through a [guest room](#share-with-someone-who-has-no-scrip-guest-rooms) in Safari.

The same window is meant to run on an iPhone (iOS 15 and later). As on Android, the app runs Scrip's
service itself and keeps its data in Application Support inside the app's container, so
uninstalling the app (or clearing its data) deletes this device's clips. Other devices see it as
`iPhone`: iOS no longer gives apps the phone's name without an entitlement the app does not ask
for.

### Build and run

iOS builds need a Mac with Xcode and a signing team (a free Apple ID works; its builds expire
after seven days) and the Rust target `aarch64-apple-ios`.

```sh
rustup target add aarch64-apple-ios
pnpm install
pnpm --filter @scrip/app tauri ios init     # once: generates gen/apple
pnpm --filter @scrip/app tauri ios dev      # simulator, or a connected iPhone
```

`pnpm --filter @scrip/app tauri ios build` makes the app for a device. Open
`apps/app/src-tauri/gen/apple` in Xcode to set the signing team and run it from there. The Xcode
project is generated and stays out of git; everything Scrip adds to the generated `Info.plist`
lives in `apps/app/src-tauri/Info.ios.plist`.

### What works

- Everything the desktop window does: feed, scratchpad, search, pairing, the spool, copying,
  opening links in the browser.
- **Pairing from an invite link or QR code.** A `scrip://pair/...` link opens Scrip from the
  Camera, Messages or Safari and fills in the join form, and **Scan QR code** on that form reads
  one with the camera. Nothing joins until you press Join and confirm the six-digit code, which
  both devices show at the same time, in a system dialog on each.
- **"Open in Scrip"** in Files for documents and any file type iOS hands over. Scrip asks first,
  listing the file and its size, and accepts files up to 1 GiB.
- **Save** through the system's "Save to Files" dialog (On My iPhone, iCloud Drive or any Files
  provider).
- **Sync** runs while the app is open: at once when it starts or comes back to the foreground,
  shortly after each change, and every minute.
- **Clipboard on open.** The same two opt-in settings as on Android. **Add what I copied when I
  open Scrip** reads the clipboard once when the app comes to the foreground and adds new text
  or an image as a clip, and **Copy the newest clip when I open Scrip** puts the newest text,
  link or image clip from another device on the clipboard. Images go on as images when their
  bytes are already on the phone and they are at most 50 MiB; an added image becomes a file clip
  named `copied-YYYYMMDD-HHMMSS.png` (or `.jpg`, `.heic`…). Scrip checks `hasStrings`/`hasImages` before reading, so an
  empty clipboard costs no paste prompt, and every write is `localOnly`, so what Scrip copies
  does not follow you to another device through Universal Clipboard. A foreground opened by a
  `scrip://` link or a document opened in Scrip does not read the clipboard at all.
  With this setting on, text you copied and then opened Scrip with — a password included — is
  sent like any other text.

### Send to Scrip (Shortcuts, App Intents)

Scrip ships a **Send to Scrip** action built with Apple's App Intents framework, so it shows up
in the Shortcuts app (and in Spotlight) without any setup. It takes optional **Text** and
**File** inputs, writes them into the app's own outbox, and opens Scrip; Scrip lists what arrived
in a system dialog and adds it only if you confirm. The action never reads the clipboard itself:
the Shortcut passes what it already has, which avoids the system paste prompt and is the
documented pattern.

To send whatever is on the clipboard in two taps (or two back taps):

1. Open **Shortcuts** and create a Shortcut.
2. Add **Get Clipboard**.
3. Add **Send to Scrip** and set its **Text** input to the Clipboard variable (tap the field and
   pick the Get Clipboard result). It also has a **File** input, for a photo or document.
4. Name it, then go to **Settings › Accessibility › Touch › Back Tap › Double Tap** and choose
   the Shortcut. Double-tapping the back of the phone now sends the clipboard to Scrip.

Scrip opens for the confirm dialog (or prompts right away when it is already open); it can be sent to the background again with a swipe. Files
are copied into the outbox, so a shortcut can send a photo without another app's file picker.

Older, drop-based shortcuts still work:

- **Text or a link:** a Shortcut whose **Open URLs** action is
  `scrip://drop?payload=<URL-encoded text>`. Scrip lists the text in a system dialog before it is
  saved, exactly as Android's share sheet does.
- **Files:** a Shortcut that saves the file to **On My iPhone/Scrip/Inbox** and then opens
  `scrip://import`. Scrip creates the Inbox (it is visible in Files), asks once, adds the files
  and removes each one it added. Files that could not be added stay there.

### Limits

- **No sync while the app is closed or in the background.** iOS suspends the app almost at once.
  Use a spool so changes reach the phone (and leave it) the next time the app is opened.
- **The clipboard is read only while the app is open.** iOS gives apps no background clipboard
  access, and reading another app's text can show the system's paste prompt: allow pasting for
  Scrip under Settings › Scrip to skip it.
- **Large transfers stop when you leave the app.** They resume the next time it opens.
- **Clipboard images are capped at 50 MiB** and are only copied from another device when their
  bytes are already on the phone.
- **No share sheet.** Use "Open in Scrip" or **Send to Scrip** above.
- **Opened in place.** A document the system opens in place and does not let Scrip read is
  refused with a message; copy it into the Inbox or pick it with Add files instead.
- **Spool certificates** are checked against the Mozilla root certificates built into Scrip, not
  the phone's certificate store, as on Android.
- If Scrip's data cannot be opened, the window says why; restart the app after fixing it.

## Run scripd on login

With systemd, save this as `~/.config/systemd/user/scripd.service`:

```ini
[Unit]
Description=Scrip daemon

[Service]
ExecStart=%h/.cargo/bin/scripd
Restart=on-failure

[Install]
WantedBy=default.target
```

Then enable and start it:

```sh
systemctl --user daemon-reload
systemctl --user enable --now scripd
journalctl --user -u scripd -f    # follow its log
```

## How it works

- **Pairing.** An invite carries a random single-use token and the inviter's address. The
  joining device dials first and sends the token and its device id; the inviter checks the token,
  then both devices derive the same six-digit code from the token and both device ids and show
  it at the same time. Each person compares the two and answers on their own device. The inviter
  records the joiner and releases the mesh secret only after its own person approved *and* it
  heard that the joining person approved too; the joiner adopts the secret only after its own
  person approved and the secret arrived. A decline or timeout on either side ends both, nothing
  is recorded, and the inviter's invitation is withdrawn: run `scrip invite` (or **Add device**)
  again. The inviter is told “Waiting for the other device…” after its person approves, so it
  never claims a join before the joining device has actually been admitted. A leaked invite is
  therefore useless unless someone also approves the stranger. The inviting device approves
  joiners only while `scrip invite` is running, and each new invite withdraws all earlier ones. The pairing
  protocol is versioned in its ALPN, so a device from an older build is told to update instead
  of being left waiting for a handshake it cannot complete.
- **Membership.** Each device has its own key. Devices in a mesh share a mesh secret, and every
  sync starts with both sides proving they hold it. Who is a member comes only from a signed
  ledger that every device keeps on disk: the device that pairs a new one signs an *admission*
  for it, bound to the current key epoch. The shared device list only holds names; adding,
  editing or deleting an entry there never makes a device a member and never undoes a removal.
  A database from a build before signed membership takes a one-time snapshot of the devices it
  listed when it upgrades, and signs admissions for them; anything a device wrote into that list
  before the upgrade is trusted once, never after.
- **Removing a device.** Removing another device (or leaving) creates a **signed removal
  record**: the remover's own iroh key signs the target, the next key epoch, the hashes of the
  old and new mesh secrets, the hash of the record it follows, and the full list of devices
  that remain. After a removal, the members are exactly that list (plus devices admitted
  later), so a device that the removed device admitted in secret is not carried forward, and a
  removed device can never be admitted again. A device only stores a secret for an epoch whose
  record names that secret's hash, and it checks every signature, link and list, so a forged
  epoch, a jump, or a record from a device that is not a member changes nothing. The new secret
  is sent over the authenticated sync connection, only to current members; a removed device can
  still connect long enough to hand over its own signed records, but gets no secret and no data.
  The record is also dropped (without any secret) into the *old* spool mailbox as a notice (see
  the spool limits above). A device that is offline catches up at its next sync with any
  remaining device; a device offline across more than 64 removals cannot verify the chain and
  must pair again.
  - *Concurrent removals.* If two members remove different devices in the same epoch, one record
    wins (the one from the lowest device id) and the other member signs its removal again on
    top, so both devices end up removed. A member whose chain lost re-bases onto the winner,
    even if it already moved on.
  - *Every device decides the same way.* Each device judges an epoch over the same records,
    whatever reached it first. A device whose own removal wins does not fall back to some other
    record: it stops at the epoch before, signs nothing more, and from then on shares nothing:
    no clips, files or secrets over a sync, and no spool uploads. It still reads the ledger a
    member sends, so a device that was only left out (admitted while a concurrent removal was
    being made) resumes as soon as the member that paired it admits it again. Status and
    Settings show the warning.
  - *Counter-removals.* A device that is the target of a removal can never win that epoch by
    removing someone else in it, and its key is never adopted. If two devices remove *each
    other* in the same epoch (or three remove each other in a cycle), Scrip cannot tell which
    one is legitimate: every device removes all of them, adopts no secret for that epoch, and
    the remaining device with the lowest id rotates everyone to a fresh secret. This holds even
    if the counter-removal arrives after the mesh moved on: the epoch is judged again, and
    whatever was built on it goes with it. This is the trade-off of a mesh where every device
    is an equal peer: a device being removed can take its remover out with it. In a mesh of only
    those two devices, both stop: syncing and spool uploads end at once (nothing added after the
    removal reaches the other on the old key), and Status and Settings show the warning. Leave
    the mesh on the device you keep and start a fresh one.
  - *Equivocation.* A device that signs two different removals for the same epoch is removed
    itself, and neither of its records counts, so it cannot show different devices different
    versions of the mesh. If the record that wins the epoch kept the equivocator (which may
    already hold its secret), that secret is dropped too and the lowest remaining device
    rotates everyone to a fresh one.
  - *History cannot be rewritten.* A removed device cannot sign a record for an epoch before or
    after the one it was removed in: only its answer to its own removal still counts.
  - *Members are trusted peers.* A current member's record for an earlier epoch can still win
    it (that is how a device on a losing branch re-bases). A device removed only on the branch
    that lost is a member again until its remover signs that removal again, which it does as
    soon as it sees the winning branch. No device ever signs a removal on another's behalf, so a
    removed device cannot launder its removals through an honest one: if the remover is offline
    or gone, the conflict warning is the prompt to check the device list and remove that device
    again by hand.
  - *Accomplices.* A device admitted by a member that is removed later stays a member: the
    removal record lists who remains, and its signer chose to keep it. A removed device can only
    smuggle in a device the remover did not see; such a device is left out of the remaining list
    and is not a member afterwards. If you do not recognise a device in the list, remove it too.
  - *Recovery needs one device.* After a mutual removal, only the remaining device with the
    lowest id rotates the others to a fresh secret. Until it is online, the others keep using
    the previous secret (which the removed devices also hold) for reading, and upload nothing
    new to the spool.
  - Removals are refused for this device itself (that is leaving). The sync and pairing
    protocols are versioned in their ALPNs, so an older build is told to update. A removed
    device keeps every clip, file and note it already had; they cannot be recalled. It can no
    longer sync, get new clips, or open new spool drops (the new epoch has a different key and
    mailbox), but encrypted drops already in the old mailbox stay readable to it for up to 48
    hours.
  - *Leaving* asks the other devices one at a time and stops at the first that removes this
    device, so one leave makes one record. If the app is interrupted, the next start asks again
    before wiping. If no other device can be reached, this device is wiped anyway and stays
    listed elsewhere: remove it from another device.
  - *No uploads on a stale key.* A device that knows about a removal (from the spool notice or
    the shared document) but has not received the new secret yet only reads from the spool: it
    does not seal anything new with the old secret, which the removed device still holds.
  - *Limits.* A device that missed a removal still trusts the removed device until it syncs with
    a remaining device or reads the notice. If the removed device reaches such a device first,
    that device can follow the removed device's records for a while; it converges when the
    removal of the removed device reaches it. A device admitted while a concurrent removal was
    being made is admitted again on top of it by the device that paired it. A new device is
    told about at most 1024 devices removed before its checkpoint (64 removals ago); its
    inviter still refuses any of them.
- **Sync.** Clip metadata is a CRDT, so edits made offline merge cleanly when devices meet
  again. Clip content travels only between members, over encrypted QUIC connections (iroh). If
  a direct connection is impossible, the traffic passes through a public relay, which sees only
  encrypted bytes.
- **Finding each other.** When online, each device publishes its current relay and addresses
  under its device id to iroh's public DNS address-lookup service. Devices that change networks
  or restart can then still find each other. The record is signed with the device's key and
  holds addresses only, never clip data. Anyone who has seen one of your invites learns your
  device id and can resolve the device's current addresses through the public address lookup
  while it is online, unless `scripd` runs with `--offline`.
- **Files.** A file's bytes are stored by their BLAKE3 hash in a store inside the data
  directory, and its name, size and hash travel like any other clip content. After each sync, a
  device downloads missing files in the background (a sync never waits for them): up to 64 MiB
  per sync with each other device, and only while files you have not pinned take less than 2 GiB on this device and at
  least 512 MiB of disk stays free. Larger files, and files that failed to download three times,
  are downloaded when you `grab` or `get` them; `scrip list` marks files that are not here yet.
  Downloads are verified as they arrive and resume after a stall. Only devices of your mesh can
  download a file, and only while the file is still in the feed of the device serving it. Names
  from other devices are cleaned before use, so a file is always saved inside the directory you
  chose, under a plain name.
- **Spool.** See [Deliver to devices that are offline](#deliver-to-devices-that-are-offline-spool).
  Drops are sealed with XChaCha20-Poly1305 under a key derived from the mesh secret, and each
  one is signed with the sending device's own key. Devices apply only drops signed by listed
  devices, so someone who learned the mesh secret cannot get changes applied, though they can
  read and delete drops (see the limits there).
- **Guest rooms.** A room key is 32 random bytes; the envelope key and the key that owns the
  room's spool mailbox are derived from it with BLAKE3 under contexts of their own. Each item is
  one spool envelope (XChaCha20-Poly1305) holding a small card (text, link, file name, type and
  bytes, or a "closed" note), uploaded with a signed lifetime equal to the room's remaining
  time. The browser
  page implements the same format with audited JavaScript libraries (`@noble/*`), checked
  against test vectors generated by the Rust code.
- **Burn.** Burning a clip deletes its content on every device and keeps it from coming back.
  For a file, that includes its bytes (removed from disk within seconds). Encrypted copies on a
  spool expire within 48 hours.
- **Local data.** The data directory is private to your user (0700, database files 0600), and
  only one `scripd` may use it at a time. The `scrip` ↔ `scripd` socket is 0600 and accepts
  connections only from your own user. The mesh secret and guest room keys are stored
  unencrypted inside the 0700 data directory, so backups or other programs running as you can
  read them.

## Security

Scrip has **not** been independently audited. What each part can and cannot see:

- **Your devices** hold the mesh secret and can read everything in the mesh.
- **A removed device** keeps every clip and file it already had, and the old mesh secret. It
  cannot sync with a remaining device (membership comes from the signed ledger, checked before
  every connection) or open drops sealed for the new key epoch. A device that has not
  heard of the removal yet still treats it as a member until it syncs or reads the old spool
  mailbox, so a removal is not instantaneous across a mesh that never meets. Copies of old
  spool drops (up to 48 hours old) and anything the device saved locally are outside Scrip's
  reach: removal stops new sharing, it does not erase the past.
- **An invite** reveals your device id to anyone who sees it. While the device is online, that
  person can resolve its current addresses through the public address lookup, unless `scripd`
  runs with `--offline`.
- **Public relays** (iroh's) forward encrypted connections between devices when a direct one is
  impossible. They see IP addresses and device ids, never clip content.
- **A spool** stores sealed drops for up to 48 hours. It sees the mailbox id, sizes, times and
  IP addresses, never content ([details](#deliver-to-devices-that-are-offline-spool)).
- **A guest room link** is the room's key ([trust model](#what-the-link-allows-trust-model)).

Report problems privately as described in [SECURITY.md](SECURITY.md).

## Troubleshooting

- **`cannot reach scripd … is it running?`** Start `scripd` first. If you started it with a
  custom `--socket`, pass the same `--socket` to `scrip`.
- **`not reached (… not a mesh member)` when syncing one device** That device was removed from
  the mesh, or this device was. Run `scrip leave` on the removed device to wipe it and start it
  with a fresh identity; a removed device cannot pair back in under its old id.
- **`this device is already paired`, or `this device has local items or notes`** A device can
  only join a mesh while it is empty. To start this device over, stop `scripd`, move its data
  directory aside, then start it again. Moving the directory aside deletes nothing.
- **A device shows `not reached` in `scrip sync`** It is offline, or `scripd` is not running
  there. Its clips arrive automatically once it is back (through the spool, if the mesh has one).
- **`spool: … refused the signature`** The spool's `SCRIP_SPOOL_AUDIENCE` must be the exact
  host name in the spool URL, with `:port` when that URL uses a non-default port, and the
  device's clock must be within two minutes of the spool's.
- **`spool: … mailbox full`** The mesh has 200 MiB or 1000 drops waiting. Devices retry after a
  pause; drops expire after 48 hours.
- **The guest page says it cannot reach the spool** The spool's `SCRIP_SPOOL_CORS_ORIGINS`
  must list the guest page's origin (scheme, host and port, no path), and the spool must be
  `https` unless the guest is on the same machine.
- **`another scrip service is already using this data directory`** A `scripd` is already
  running for this directory. Use that one, or point the new one at a different `--data-dir`.

## Development

```sh
pnpm install
pnpm hooks:install     # commit-message and pre-push hooks
pnpm --filter @scrip/guest-web dev   # the guest page on http://localhost:5173
./scripts/check.sh     # format, lint, type-check, and all Rust and TypeScript tests
```

| Path | Contents |
| --- | --- |
| `crates/scrip-proto` | Wire frames, keys, invites, envelopes |
| `crates/scrip-core` | Engine: storage, CRDT, mesh networking, the local service |
| `crates/scrip-spool-server` | Blind spool: stores sealed envelopes for offline delivery (the client is in `scrip-core`) |
| `apps/cli` | `scrip` and `scripd` |
| `apps/app` | Desktop, Android and iOS app: Vite + React window (`src`) and its Tauri shell (`src-tauri`; the Android project is `gen/android`, the iOS one is generated by `tauri ios init`) |
| `packages/ui` | The app's interface as shared React components, written against a small `ScripApi` interface |
| `apps/guest-web` | Browser guest page for guest rooms (static Vite + TypeScript) |

Contribution rules are in [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[MIT](LICENSE)
