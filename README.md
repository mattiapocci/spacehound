# spacehound

[Italiano](README.it.md)

Find what's eating your disk. A disk-space analyzer with a web UI, in the spirit of **WinDirStat + Everything**:
it indexes the disk once, then you browse, search and delete instantly. A single binary, no runtime dependencies.

![spacehound](docs/screenshot.png)

## Install

Pick **one** of these four ways, then run `spacehound setup` (see below).

1. **Prebuilt binary with cargo-binstall** (a static binary, installed in seconds, no compiler needed):

   ```bash
   cargo binstall spacehound
   ```

   This needs [cargo-binstall](https://github.com/cargo-bins/cargo-binstall) (`cargo install cargo-binstall`, or its
   one-line installer).

2. **Build from source with cargo**:

   ```bash
   cargo install --locked spacehound
   ```

   `--locked` builds with the dependency versions spacehound was tested with; without it cargo picks the newest ones,
   some of which need a newer Rust than 1.85.

   Prerequisites:
   - Rust **1.85 or newer**: from [rustup](https://rustup.rs) (recommended) or your distribution's `cargo` package
     (check with `cargo --version`);
   - a **C compiler**, because SQLite is compiled in: `sudo apt install build-essential` (Debian / Ubuntu / Kali),
     `sudo dnf install gcc` (Fedora), `sudo pacman -S base-devel` (Arch).

   The binary lands in `~/.cargo/bin`, which must be in your `PATH` (rustup sets that up; otherwise add
   `export PATH="$HOME/.cargo/bin:$PATH"` to `~/.bashrc` or `~/.zshrc` and open a new terminal).

3. **Debian / Ubuntu / Kali package (.deb)** from [GitHub Releases](https://github.com/mattiapocci/spacehound/releases)
   (amd64 and arm64; static binary, no dependencies, no service is started):

   ```bash
   cd "$(mktemp -d)"
   A=amd64                              # or arm64
   curl -LO https://github.com/mattiapocci/spacehound/releases/latest/download/SHA256SUMS
   V=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/mattiapocci/spacehound/releases/latest)
   V=${V##*/v}
   curl -LO https://github.com/mattiapocci/spacehound/releases/latest/download/spacehound_${V}-1_$A.deb
   sha256sum -c --ignore-missing SHA256SUMS && sudo apt install ./spacehound_${V}-1_$A.deb
   ```

   Then run `spacehound setup`. To update, install the newer `.deb` the same way (`sudo apt install ./spacehound_*.deb`);
   the setup menu's "Update the installed binary" just reminds you of this when the binary is `/usr/bin/spacehound`.

4. **Prebuilt tarball from [GitHub Releases](https://github.com/mattiapocci/spacehound/releases)** (static Linux
   binaries for x86_64 and aarch64): download, verify and install to `~/.local/bin`:

   ```bash
   T=x86_64-unknown-linux-musl          # or aarch64-unknown-linux-musl
   cd "$(mktemp -d)"
   curl -LO https://github.com/mattiapocci/spacehound/releases/latest/download/spacehound-$T.tar.gz
   curl -LO https://github.com/mattiapocci/spacehound/releases/latest/download/SHA256SUMS
   sha256sum -c --ignore-missing SHA256SUMS && tar xzf spacehound-$T.tar.gz \
     && install -Dm755 spacehound ~/.local/bin/spacehound
   ```

   `~/.local/bin` must be in your `PATH` (it is on most distributions once the folder exists; log out and back in).

Then configure it (service, exposure, permissions) with the guided setup:

```bash
spacehound setup
```

Or run the server by hand:

```bash
spacehound                 # serves http://127.0.0.1:8765 (the link with the token is printed)
spacehound --iface eth1    # serves https://<every IPv4 of eth1>:8765 (certificate from a local CA)
spacehound --root /home --port 9000
spacehound url             # print the access link(s) of the installed setup
spacehound version
```

Server flags: `--root` (default `/`), `--host` (default `127.0.0.1`), `--iface <name>` (listen on **every** IPv4
address of an interface, e.g. `eth1`: one link per address), `--port` (default `8765`), `--tls auto|on|off` (default
`auto`: HTTPS unless listening on loopback only, see [HTTPS](#https)), `--rescan-every <hours>`, `--rescan`,
`--new-token`, `--file-manager <cmd>`.

## `spacehound setup`

```bash
spacehound setup
```

Run it as a normal user, **without sudo**: it asks for the password only when needed. A guided procedure asks:

| Question | Default | Notes |
|---|---|---|
| Folder to index | `/` | stays on the same filesystem, skips /proc, /sys, snap, tmpfs |
| Permissions | user | with *root* it also sees /root, /var/lib/docker... |
| Exposure | local only | or **one interface** (e.g. `eth1` towards a Windows host) or all |
| Port | 8765 | |
| Start | systemd service | starts by itself; or manually with `spacehound` |
| Automatic rescan | never | 6h / 24h |

At the end it prints the link to open: `http://127.0.0.1:8765/?t=TOKEN` when local only, `https://IP:8765/?t=TOKEN`
plus the certificate fingerprint when exposed on the network. The interface picker lists each interface once with all
its IPv4 addresses. Run `spacehound setup` again for a menu: show the link, change the configuration, start/stop the
service, read the logs, regenerate the token, update or uninstall. In root mode the service runs only
`/usr/local/lib/spacehound/spacehound` (or a binary already in `/usr/bin` or `/usr/local/bin`), never a path writable
by the user.

## What it does

- **Explore**: treemap of the current folder plus a table sorted by real disk usage.
- **Search**: instant search over the whole index.
- **Largest files**: on the whole disk or only in the current folder.
- **Extensions**: how much space each file type takes.
- **Suggestions**: caches, trash, apt, journal, snap, docker, pip/npm/go, wordlists... with the command to clean them.
  For commands that only clear a cache rebuilt when needed, a **▶** button runs it for you (after a confirmation
  showing the exact command and the user it runs as), then shows the exit status, the space freed and the output.
- Per-item buttons: open the folder in Thunar (or `xdg-open`, or `--file-manager <cmd>`), zip on the fly (no temporary
  file, so it works on a full disk), **zip to…** (choose where to save it), download the original file, delete.
- Multi-select and bulk delete. The index updates itself after every deletion.

### ▶ cleanup actions

The commands are a fixed list inside spacehound (the browser only says which suggestion; no command text is ever sent):

| Suggestion | Command | Runs as |
|---|---|---|
| Go build cache | `go clean -cache` | your user |
| Go modules | `go clean -modcache` | your user |
| pip cache | `pip cache purge` (or `pip3`) | your user |
| npm cache | `npm cache clean --force` | your user |
| Trash | `gio trash --empty` | your user |
| Downloaded .deb packages | `apt-get clean` | root |
| systemd logs | `journalctl --vacuum-size=100M` | root |

Commands that would remove data (docker/podman images and volumes, snaps, databases, wordlists, Downloads...) stay
hints to run yourself. "root" commands are available only when spacehound runs as root (setup -> *root*), and are then
taken only from `/usr/sbin`, `/usr/bin`, `/sbin`, `/bin`; in root mode "your user" commands run through
`runuser -u <you>`. One command at a time, 10 minutes at most. The index is not updated by the command: **Rescan** for
exact sizes.

### zip to…

**zip to…** opens the browser's *Save as* dialog and writes the ZIP straight into the file you choose. Browsers offer
that dialog (`showSaveFilePicker`) only in Chrome / Edge and only on a secure page: HTTPS (the default when spacehound
is exposed on the network) or `localhost` / `127.0.0.1` (e.g. through `ssh -L`). Elsewhere (Firefox, or `--tls off`
over the network) the button falls back to a normal download, saved where the browser decides; enabling *Ask where to
save each file* in the browser settings makes it ask for every download. In short: **the save dialog needs the
`https://` page** (or localhost); on a plain `http://` LAN address you always get the normal download.

### Search syntax

- several words: all must appear in the name;
- `ext:iso,ova` by extension;
- `>500M` and `<1K` by size;
- a term containing `/` filters on the path.

Example: `backup ext:iso,ova >1G`.

## Security

- Every request needs an **access token**, which is in the link. Whoever has the link can delete files: do not share it.
  Regenerate it with `--new-token` or from the setup menu.
- Deletion is **permanent** (no trash, otherwise no space would be freed) and always asks for confirmation. A list of
  system folders (`/usr`, `/etc`, `/var/lib/dpkg`, your home, every `/home/*`, the indexed root, ...) cannot be deleted
  themselves: the protection covers exactly those folders, **not their contents** (a file inside `/etc` can be deleted).
- On the network the connection is **HTTPS with a certificate from spacehound's local CA** (see [HTTPS](#https)); on
  `127.0.0.1` it is plain HTTP, which never leaves the machine. The token is still required. Expose it only on trusted networks, such as
  a host-only or NAT network of a VM. **Never expose it on VPN interfaces** (`tun*`, `tap*`, `wg*`, `ppp*`, `vpn*`): setup warns about it.
- In root mode the service works on `~/.cache/spacehound` with **your user's** permissions only (never root's), and
  refuses to start if that folder is a symlink or is not owned by you.
- The default bind is `127.0.0.1`. To reach it remotely prefer an ssh tunnel:
  `ssh -L 8765:127.0.0.1:8765 host`.
- The `Host` header check (against DNS rebinding) applies only when spacehound listens on loopback addresses; on a
  network address the token (and HTTPS) are the protection.
- Stopping the service (SIGTERM / `systemctl stop`) gives running requests (a zip download, a ▶ cleanup command)
  10 seconds to finish, then stops them, killing a running cleanup command.

## HTTPS

With `--tls auto` (the default) spacehound serves **HTTPS** whenever it listens on a non-loopback address (`--iface`,
a LAN IP, `0.0.0.0`) and plain HTTP on `127.0.0.1` / `::1`. `--tls on` / `--tls off` force it.

- On first use spacehound creates a **local certificate authority** (`~/.cache/spacehound/tls-ca.pem`, key
  `tls-ca-key.pem` 0600, valid 20 years) and a server certificate signed by it (`tls-cert.pem`, `tls-key.pem` 0600).
  The server certificate covers every listen address (for `0.0.0.0`: every non-loopback IPv4), `127.0.0.1`,
  `localhost` and `<hostname>.local` (plus the full host name if it has a domain), and is re-issued silently when the addresses change or it nears expiry. The CA stays
  the same, so you trust it **once**. The CA is **name-constrained** (critical `nameConstraints`): it can only
  certify private, loopback, link-local and CGNAT addresses (10/8, 172.16/12, 192.168/16, 127/8, 169.254/16,
  100.64/10, ::1, fc00::/7, fe80::/10), `localhost`, `<hostname>.local` and the host name only if it is a dotted name (a single label like `dev` could
  be a public TLD), so even a leaked CA key cannot impersonate a
  public website. A public listen address is left out of the certificate, with a warning at startup: browsers reject
  HTTPS on it. The SHA-256 fingerprint printed with the link (`spacehound url`, setup, server
  banner) is the CA's.
- Until you trust the CA the browser warns about the certificate: check the fingerprint and accept the exception.
- To remove the warning, trust the CA: download it from the link at the bottom of the web UI
  (**🔒 Download the spacehound CA certificate**, `/spacehound.crt`; the CA key is never served), then:
  - **Windows** (used by Chrome and Edge): double click it -> *Install Certificate* -> *Current User* (or *Local
    Machine*) -> *Place all certificates in the following store* -> **Trusted Root Certification Authorities** ->
    Finish, and restart the browser;
  - **Firefox** has its own store: *Settings -> Privacy & Security -> Certificates -> View Certificates -> Authorities
    -> Import*, and tick *Trust this CA to identify websites*.
- **Upgrading from 1.0**: an installed service exposed on the network switches to `https://` at its next restart (the
  old `http://` link is redirected). Run `spacehound url` for the new link.

## Troubleshooting

| Symptom | Cause |
|---|---|
| *connection refused* from another machine | service stopped, or listening only on 127.0.0.1 -> setup menu "Status" |
| timeout from another machine | firewall (host or VM), or wrong IP |
| the browser warns "not private" / "potential security risk" | expected until you trust spacehound's CA: compare the fingerprint and accept, or import the CA (see [HTTPS](#https)) |
| "N unreadable" warning | root permissions needed -> run `spacehound setup` and choose *root* |
| the file manager does not open | `sudo apt install thunar`, or pass `--file-manager <cmd>`; the graphical session must be reachable |
| the IP of eth1 changed (DHCP) | setup menu -> restart |
| root service exits with "`~/.cache/spacehound`: is a symlink" / "owned by uid ..." | make it a plain folder owned by you: `rm -rf ~/.cache/spacehound` (the index is rebuilt) |

## Files

| What | Where |
|---|---|
| Index, token, log, certificate | `~/.cache/spacehound/` (`index.db`, `index.db.new`, `token` 0600, `server.log`, `tls-ca.pem`, `tls-ca-key.pem` 0600, `tls-cert.pem`, `tls-key.pem` 0600), or `$SPACEHOUND_DATA_DIR`; roughly 100-150 MB per million files |
| Configuration | `~/.config/spacehound/install.conf` |
| Service | `~/.config/systemd/user/spacehound.service` (root mode: `/etc/systemd/system/spacehound.service`) |
| Root-mode binary | `/usr/local/lib/spacehound/spacehound` |

Thunar and systemd are optional. The UI is bilingual (EN/IT selector).

## Known limitations

- File names that are not valid UTF-8 are shown escaped (`\xNN`); download, delete and "open folder" are not supported
  for such entries.
- No HTTP header or idle timeouts: a stalled zip download holds a worker thread. Expose it only on trusted networks.
- The scan keeps the whole tree in memory until it is written to the index: roughly 150-300 bytes per file or folder
  (a scan of `/usr` with ~670,000 entries peaked at ~120 MB), i.e. plan for 2-3 GB of RAM for 10 million files.

## License

MIT OR Apache-2.0, see `LICENSE-MIT` and `LICENSE-APACHE`.
