# Scrip

Scrip moves clips, links, quick notes and files between your own devices. Copy something on
your laptop, get it on your other machine. There is no account and no cloud: devices pair directly
with a one-time invite, sync end to end over an encrypted peer-to-peer connection, and keep
their data in a local database.

## Status

| Piece | State |
| --- | --- |
| `scrip` CLI and `scripd` daemon (Linux) | Usable |
| Peer-to-peer sync engine | Usable |
| Blind spool relay server (`scrip-spool-server`) | Runs; not yet used by the clients |
| Desktop app, Android, iOS, browser guest | Not built yet |
| Files and images (`scrip drop`, `scrip grab`) | Usable (up to 1 GiB per file) |

The CLI targets Linux. macOS should work but is not tested.

## Install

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

Do this on **each** device.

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

4. The joining device shows a six-digit code such as `614-126`. Answer `y` to continue. The
   inviting device then shows its code. Answer `y` there only if it is exactly the same code. If
   the codes differ, answer `n`: someone else is using your invite.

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
| `scrip burn REF` | Destroy a clip on every device. |
| `scrip pin REF` / `scrip unpin REF` | Pinned clips never expire. Others expire after 7 days. |
| `scrip pad` | Print the shared scratchpad. |
| `scrip pad TEXT…` | Replace the scratchpad. `scrip pad -` reads it from standard input. |
| `scrip sync` | Sync with every other device now. Syncing also happens automatically. |
| `scrip devices` | List the devices in your mesh. |
| `scrip status` | Show this device's name, id and pairing state. |
| `scrip invite` | Invite another device, as described above. |
| `scrip join INVITE` | Join another device's mesh. |

`REF` is the 8-character reference that `scrip list` shows at the start of each line. Any unique
ending of a clip's id of 4 characters or more works too.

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

## Configuration

| Setting | Flag | Environment | Default |
| --- | --- | --- | --- |
| Data directory | `scripd --data-dir` | `SCRIP_DATA_DIR` | `$XDG_DATA_HOME/scrip` (usually `~/.local/share/scrip`) |
| Socket | `--socket` (both programs) | `SCRIP_SOCKET` | `$XDG_RUNTIME_DIR/scrip.sock`, or `scripd.sock` in the data directory if that is unset |
| Device name | `scripd --name` | | the host name |
| Background sync interval | `scripd --sync-interval SECS` | | `60`, minimum `5` (plus a sync shortly after every change) |
| Network listen address | `scripd --bind` | | `0.0.0.0:0` (any free port) |
| Local network only | `scripd --offline` | | off |

`--offline` turns off the public relays and address lookup. Devices then reach each other only
by direct address, which works on one network but not across the internet. Offline devices also
forget each other's addresses when `scripd` restarts: if both restart, they cannot find each
other again until you pair them anew. It is mainly for testing.

Set `RUST_LOG=scripd=debug` to see each background sync in the daemon's output.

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

- **Pairing.** An invite carries a random single-use token and the inviter's address. Both
  devices derive the same six-digit code from the token and both device ids, and a person must
  confirm it on both screens. A leaked invite is therefore useless unless someone also approves
  the stranger. The inviting device approves joiners only while `scrip invite` is running, and
  each new invite withdraws all earlier ones.
- **Membership.** Each device has its own key. Devices in a mesh share a mesh secret, and every
  sync starts with both sides proving they hold it.
- **Sync.** Clip metadata is a CRDT, so edits made offline merge cleanly when devices meet
  again. Clip content travels only between members, over encrypted QUIC connections (iroh). If
  a direct connection is impossible, the traffic passes through a public relay, which sees only
  encrypted bytes.
- **Finding each other.** When online, each device publishes its current relay and addresses
  under its device id to iroh's public DNS address-lookup service. Devices that change networks
  or restart can then still find each other. The record is signed with the device's key and
  holds addresses only, never clip data.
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
- **Burn.** Burning a clip deletes its content on every device and keeps it from coming back.
  For a file, that includes its bytes (removed from disk within seconds).
- **Local data.** The data directory is private to your user (0700, database files 0600), and
  only one `scripd` may use it at a time. The `scrip` ↔ `scripd` socket is 0600 and accepts
  connections only from your own user.

## Troubleshooting

- **`cannot reach scripd … is it running?`** Start `scripd` first. If you started it with a
  custom `--socket`, pass the same `--socket` to `scrip`.
- **`this device is already paired`, or `this device has local items or notes`** A device can
  only join a mesh while it is empty. To start this device over, stop `scripd`, move its data
  directory aside, then start it again. Moving the directory aside deletes nothing.
- **A device shows `not reached` in `scrip sync`** It is offline, or `scripd` is not running
  there. Its clips arrive automatically once it is back.
- **`another scrip service is already using this data directory`** A `scripd` is already
  running for this directory. Use that one, or point the new one at a different `--data-dir`.

## Development

```sh
pnpm install
pnpm hooks:install     # commit-message and pre-push hooks
./scripts/check.sh     # format, lint, type-check, and all Rust and TypeScript tests
```

| Path | Contents |
| --- | --- |
| `crates/scrip-proto` | Wire frames, keys, invites, envelopes |
| `crates/scrip-core` | Engine: storage, CRDT, mesh networking, the local service |
| `crates/scrip-spool-server` | Blind spool: stores sealed envelopes for offline delivery |
| `apps/cli` | `scrip` and `scripd` |
| `apps/app`, `apps/guest-web`, `packages/ui` | Desktop app, browser guest, shared UI (scaffolds) |

