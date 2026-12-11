# Self-hosting Entmoot

One person runs the server, and everyone else installs the app and joins with an invite link. The server is one binary and one config file. It talks to every client over a single UDP port, 4433 by default.

## 1. Pick a machine

- **A home PC or server** works if you can forward a UDP port on your router. It has to be on while you use Entmoot.
- **A VPS** works if your ISP puts you behind CGNAT, which makes port forwarding impossible. A sign of CGNAT is that the WAN address on your router differs from what `curl ifconfig.me` shows.

The server forwards media and never re-encodes it, so it needs little CPU, but it does need upload bandwidth. Each stream goes out once per viewer. For example, a 12 Mbps screen share watched by three friends needs about 36 Mbps of upload. Voice is small next to that. Set `max_egress_mbps` in the config a bit below your upload speed: once the streams being watched would need more, members can't start watching another one.

## 2. Install the server

Pick one of these. All of them read `entmoot.toml`. Start from [`deploy/entmoot.example.toml`](../deploy/entmoot.example.toml) and set **`public_host`** to your public IP or domain name. Invite links point there. If you leave it at `127.0.0.1`, the server warns at startup, and invites only work on that machine. If your home IP changes, use a dynamic-DNS name.

### Linux with systemd (release binary)

Download `entmoot-server-<version>-linux-x64.tar.gz` from the [releases page](https://github.com/prokie/entmoot/releases). The binary is static, so it runs on any x86_64 distribution.

```sh
tar xzf entmoot-server-*-linux-x64.tar.gz && cd entmoot-server-*-linux-x64
sudo install -m755 entmoot-server /usr/local/bin/
sudo useradd --system --home-dir /var/lib/entmoot --shell /usr/sbin/nologin entmoot
sudo install -Dm644 entmoot.example.toml /etc/entmoot/entmoot.toml
sudoedit /etc/entmoot/entmoot.toml          # set public_host
sudo install -m644 entmoot-server.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now entmoot-server
journalctl -u entmoot-server                # shows the first-run owner invite
```

Data lives in `/var/lib/entmoot`. To create an invite from the command line:

```sh
sudo -u entmoot entmoot-server --config /etc/entmoot/entmoot.toml invite create
```

### Linux with systemd (built from source)

The same setup, with a binary you build yourself. Install the build tools for the server listed in the [README](../README.md#dependencies) (Rust, `protoc`, a C toolchain, CMake and Clang). The server doesn't need FFmpeg or PipeWire. Then, from a clone of this repository:

```sh
cargo build --release --locked -p entmoot-server
sudo install -m755 target/release/entmoot-server /usr/local/bin/
sudo useradd --system --home-dir /var/lib/entmoot --shell /usr/sbin/nologin entmoot
sudo install -Dm644 deploy/entmoot.example.toml /etc/entmoot/entmoot.toml
sudoedit /etc/entmoot/entmoot.toml          # set public_host
sudo install -m644 deploy/entmoot-server.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now entmoot-server
journalctl -u entmoot-server                # shows the first-run owner invite
```

This binary links against the build machine's glibc, so build it on the server itself or on a machine with the same or an older distribution. Data, invites and logs work as with the release binary above.

### Docker Compose

This builds the image from source, which takes a few minutes the first time.

```sh
git clone https://github.com/prokie/entmoot && cd entmoot/deploy
cp entmoot.example.toml entmoot.toml        # set public_host
docker compose up -d --build
docker compose logs entmoot                 # shows the first-run owner invite
```

Data lives in the `entmoot-data` volume. To create an invite from the command line:

```sh
docker compose exec entmoot entmoot-server --config /etc/entmoot/entmoot.toml invite create
```

### Windows (quick try)

The Windows zip contains `entmoot-server.exe`. Run `entmoot-server.exe serve` in a terminal in that folder. On first start it creates `entmoot.toml` and a `data` folder there. Set `public_host`, restart it, and allow it through Windows Firewall when asked.

## 3. Open the port

Forward **UDP** 4433 on your router to the server. TCP isn't used. On a VPS, open it in the firewall, for example with `sudo ufw allow 4433/udp` or in your provider's security group.

## 4. Join, then invite your friends

1. On first start the server prints a **single-use owner invite** (`entmoot://…`). It prints it again on every start until someone claims it.
2. Open the app, paste the invite and pick a display name. You are now the server's Owner.
3. Click **Invite** in the app to get a link for up to 5 people, valid for 24 hours, and send it to your friends. Everyone on the server can do this, so friends can bring their own friends. Nobody can invite someone into a higher role than their own: members invite members, and only you can create owner invites.

From the command line, `invite create` takes `--role member|admin|owner`, `--max-uses N` (0 = unlimited) and `--expires-hours N` (0 = never).

Each link carries the server's certificate fingerprint. The app saves the server with that fingerprint and refuses to connect if it ever changes. After the first join, everyone reconnects from **Saved servers**.

Anyone can leave with **Leave Server** under the server's name. They need a new invite to come back, and their messages stay. The last owner can't leave, so give someone else an owner invite first.

### Managing members and invites

Owners and admins manage members from their profile cards: click someone in the member list, or right-click them in voice and pick **View Profile**. Owners can do this to anyone but themselves; admins only to members.

- **Role** changes take effect at once, without reconnecting. Admins can make members admins; only owners can make owners or take a role away. The server always keeps at least one owner.
- **Remove from Server** works like leaving: they need a new invite to come back, and their messages stay.
- **Ban** removes them too, but no invite lets them back in until the ban is lifted.

**Invites & Bans** under the server's name lists every invite that can still be used, with its uses and expiry, and every ban. Revoke a leaked invite there, or lift a ban. Admins don't see owner invites. A ban follows the person's identity key, so someone banned can still come back with a new identity and an invite that still works. If that happens, revoke the invites that may have leaked.

## 5. Install the app

- **Windows:** download `entmoot-<version>-windows-x64.zip` from the [releases page](https://github.com/prokie/entmoot/releases), unzip it anywhere and run `entmoot-app.exe`. The app isn't code-signed yet, so Windows SmartScreen asks first: click **More info**, then **Run anyway**.
- **Linux:** build from source; see the [README](../README.md). There is no prebuilt Linux app yet, because it depends on your distribution's FFmpeg and PipeWire.

## Upgrading

Upgrade the server and everyone's apps together. A server refuses apps that speak a different protocol version.

**systemd, release binary:** download the new tarball from the [releases page](https://github.com/prokie/entmoot/releases), then:

```sh
tar xzf entmoot-server-*-linux-x64.tar.gz && cd entmoot-server-*-linux-x64
sudo install -m755 entmoot-server /usr/local/bin/
sudo systemctl restart entmoot-server
```

**systemd, built from source:** in your clone of the repository:

```sh
git pull
cargo build --release --locked -p entmoot-server
sudo install -m755 target/release/entmoot-server /usr/local/bin/
sudo systemctl restart entmoot-server
```

**Docker:** in the `deploy` folder:

```sh
git pull
docker compose up -d --build
```

Database migrations run automatically on start.

## Backups

Everything is in the data directory:
- `entmoot.db` holds users, channels and messages.
- `tls/` holds the server's certificate and key.
- `blobs/` holds uploaded files. `max_file_size_mb` and `blob_quota_gb` in the config limit how big they get. Once an hour the server deletes files that no message uses (deleted messages, and uploads not attached to a message within a day).

To back up, stop the server, copy the directory, and start it again. Restore `entmoot.db` and `blobs/` together: files that the restored database doesn't use are deleted.

Keep `tls/` safe. If it's lost, the server gets a new fingerprint, and everyone needs a new invite link to reconnect. If only one of `cert.pem` and `key.pem` is there, the server refuses to start instead of making a new pair: restore the missing file, or delete both to start over with a new fingerprint.

## When something goes wrong

- **Server logs:**
  - systemd: `journalctl -u entmoot-server`
  - Docker: `docker compose logs entmoot`
  - For more detail, set `RUST_LOG=debug`.
- **App logs** are in `entmoot-app.log`. The log from the run before, for example the one that crashed, is in `entmoot-app.previous.log`.
  - Windows: `%APPDATA%\entmoot\entmoot\data\logs\`
  - Linux: `~/.local/share/entmoot/logs/`
- **Joining hangs and then fails:** the UDP port usually isn't reachable from outside. Check the port forward and the firewall, and check that `public_host` is your public address. Most routers can't reach their own public address from inside the network, so test from outside, for example from a phone hotspot.
