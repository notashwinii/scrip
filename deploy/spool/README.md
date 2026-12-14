# Deploying the blind spool

These files run `scrip-spool-server` on a small Linux server (Ubuntu 24.04 tested) behind
[Caddy](https://caddyserver.com), which handles HTTPS and certificate renewal.

| File | Installed as |
| --- | --- |
| `scrip-spool.service` | `/etc/systemd/system/scrip-spool.service` |
| `scrip-spool.env.example` | `/etc/scrip-spool.env` (edit it first) |
| `Caddyfile` | `/etc/caddy/Caddyfile` (edit it first) |
| `scrip-spool.nft` | `/etc/scrip-spool.nft` |
| `scrip-spool-firewall.service` | `/etc/systemd/system/scrip-spool-firewall.service` |

The spool expects its proxy to stop slow and abusive clients. Caddy's timeouts in `Caddyfile`
handle slow ones: 10 seconds to send headers, 5 minutes for a body, and 2 minutes idle. The
nftables rules in `scrip-spool.nft` handle floods: each IP address gets at most 64 open
connections and 20 new connections a second (bursts of 60). The spool itself adds proof of work
for new mailboxes, signed requests and its own transfer slots.

The server needs very little: about 50 MB of memory and almost no CPU. The smallest VM from any
provider is enough. Disk use is capped by `SCRIP_SPOOL_TOTAL_MIB`, and everything is deleted
after 48 hours.

## Before you start

1. Point a DNS name (for example `spool.example.com`) at the server's public IP. If the DNS is on
   Cloudflare, leave the record as **DNS only**: Caddy needs to reach Let's Encrypt directly, and
   the Cloudflare proxy limits upload size.
2. Open ports 80 and 443 to everyone. Port 80 is used only to obtain the certificate and to
   redirect to HTTPS.

## Build

The server is a single binary. Build it on a machine whose glibc is not newer than the server's
(Ubuntu 24.04 ships 2.39), or on the server itself:

```sh
cargo build --release -p scrip-spool-server
```

## Install

Copy the binary and the three files to the server, then:

```sh
sudo useradd --system --no-create-home --shell /usr/sbin/nologin scrip-spool
sudo install -m 0755 scrip-spool-server /usr/local/bin/
sudo install -m 0640 -o root -g scrip-spool scrip-spool.env.example /etc/scrip-spool.env
sudo install -m 0644 scrip-spool.service /etc/systemd/system/
sudoedit /etc/scrip-spool.env
```

In `/etc/scrip-spool.env`, set:

- `SCRIP_SPOOL_AUDIENCE` to the spool's host name, exactly as it appears in its URL
  (`spool.example.com`). Clients sign every request for this name, so a mismatch rejects them all.
- `SCRIP_SPOOL_CORS_ORIGINS` to the origin of the guest page that will open guest rooms
  (`https://guest.example.com`), or remove the line to turn guest rooms off.

Install Caddy from its [official package repository](https://caddyserver.com/docs/install#debian-ubuntu-raspbian),
then put your host name and email address in `Caddyfile` and install it:

```sh
sudo install -m 0644 Caddyfile /etc/caddy/Caddyfile
sudo install -m 0644 scrip-spool.nft /etc/scrip-spool.nft
sudo install -m 0644 scrip-spool-firewall.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now scrip-spool-firewall scrip-spool
sudo systemctl reload caddy
```

## Check it

```sh
curl https://spool.example.com/healthz      # ok
systemctl status scrip-spool scrip-spool-firewall caddy
sudo nft list table inet scrip_spool
journalctl -u scrip-spool -f
```

Then tell your devices to use it, once from any paired device:

```sh
scrip spool set https://spool.example.com
```

## Update

Build a new binary, copy it over the old one, and restart:

```sh
sudo install -m 0755 scrip-spool-server /usr/local/bin/
sudo systemctl restart scrip-spool
```

Drops already on the spool survive a restart.
