# spacehound

[Italiano](README.it.md)

Find what's eating your disk. A disk-space analyzer with a web UI, in the spirit of **WinDirStat + Everything**:
it indexes the disk once, then you browse, search and delete instantly. A single binary, no runtime dependencies.
It is the Rust successor of DiskWatch.

![spacehound](docs/screenshot.png)

## Install

```bash
cargo install spacehound          # from crates.io
cargo binstall spacehound         # prebuilt binary
```

Or download `spacehound-<target>.tar.gz` (x86_64 / aarch64, Linux musl) from the
[Releases](https://github.com/mattiapocci/spacehound/releases) page, verify it against `SHA256SUMS` (`sha256sum -c --ignore-missing SHA256SUMS`), and put the
`spacehound` binary somewhere in your `PATH`.

Then run it:

```bash
spacehound                 # serves http://127.0.0.1:8765 (the link with the token is printed)
spacehound --root /home --port 9000
spacehound url             # print the access link(s) of the installed setup
spacehound version
```

Server flags: `--root` (default `/`), `--host` (default `127.0.0.1`), `--iface <name>` (bind to an interface's IPv4,
e.g. `eth1`), `--port` (default `8765`), `--rescan-every <hours>`, `--rescan`, `--new-token`, `--file-manager <cmd>`.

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

At the end it prints the link to open, like `http://IP:8765/?t=TOKEN`. Run `spacehound setup` again for a menu: show
the link, change the configuration, start/stop the service, read the logs, regenerate the token, update or uninstall.
If a DiskWatch installation is found, the menu offers to migrate from it. In root mode the service runs only
`/usr/local/lib/spacehound/spacehound` (or a binary already in `/usr/bin` or `/usr/local/bin`), never a path writable
by the user.

## What it does

- **Explore**: treemap of the current folder plus a table sorted by real disk usage.
- **Search**: instant search over the whole index.
- **Largest files**: on the whole disk or only in the current folder.
- **Extensions**: how much space each file type takes.
- **Suggestions**: caches, trash, apt, journal, snap, docker, pip/npm/go, wordlists... with the command to clean them.
- Per-item buttons: open the folder in Thunar (or `xdg-open`, or `--file-manager <cmd>`), zip on the fly (no temporary
  file, so it works on a full disk), download the original file, delete.
- Multi-select and bulk delete. The index updates itself after every deletion.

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
- The connection is **plain HTTP (no TLS)**: expose it only on trusted networks, such as a host-only or NAT network of a VM.
  **Never expose it on VPN interfaces** (`tun*`, `tap*`, `wg*`, `ppp*`, `vpn*`): setup warns about it.
- In root mode the service works on `~/.cache/spacehound` with **your user's** permissions only (never root's), and
  refuses to start if that folder is a symlink or is not owned by you.
- The default bind is `127.0.0.1`. To reach it remotely prefer an ssh tunnel:
  `ssh -L 8765:127.0.0.1:8765 host`.

## Troubleshooting

| Symptom | Cause |
|---|---|
| *connection refused* from another machine | service stopped, or listening only on 127.0.0.1 -> setup menu "Status" |
| timeout from another machine | firewall (host or VM), or wrong IP |
| "N unreadable" warning | root permissions needed -> run `spacehound setup` and choose *root* |
| the file manager does not open | `sudo apt install thunar`, or pass `--file-manager <cmd>`; the graphical session must be reachable |
| the IP of eth1 changed (DHCP) | setup menu -> restart |
| root service exits with "`~/.cache/spacehound`: is a symlink" / "owned by uid ..." | make it a plain folder owned by you: `rm -rf ~/.cache/spacehound` (the index is rebuilt) |

## Files

| What | Where |
|---|---|
| Index, token, log | `~/.cache/spacehound/` (`index.db`, `index.db.new`, `token` 0600, `server.log`), or `$SPACEHOUND_DATA_DIR`; roughly 100-150 MB per million files |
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
