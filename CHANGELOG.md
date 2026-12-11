# Changelog

## 1.1.1

- **Debian packages** (`spacehound_<version>-1_amd64.deb` and `_arm64.deb`) are attached to the GitHub releases and
  listed in `SHA256SUMS`. They only install the static binary in `/usr/bin` and the docs: no service is created, run
  `spacehound setup` afterwards.
- Setup: «Update the installed binary» tells you to install the newer `.deb` when spacehound runs from the package
  (`/usr/bin/spacehound`) instead of copying anything.

## 1.1.0

- **▶ cleanup actions** in the Suggestions view: a fixed allowlist of commands that only clear caches rebuilt when
  needed (`go clean -cache`, `go clean -modcache`, `pip cache purge`, `npm cache clean --force`, `gio trash --empty` as
  your user; `apt-get clean`, `journalctl --vacuum-size=100M` as root when spacehound runs as root). New API
  `POST /api/suggest/run`; `/api/suggest` items gain an `action` field.
- **zip to…** next to every zip button: choose where to save the ZIP (browser *Save as* dialog where available, normal
  download otherwise).
- **Built-in HTTPS**: new `--tls auto|on|off` (default `auto`: HTTPS unless listening on loopback only). A local CA is
  created once in the data directory and signs the server certificate, which is re-issued silently when the addresses
  change; the CA's SHA-256 fingerprint is printed with the links and the CA is served at `/spacehound.crt`, so it is
  imported (trusted) once. The CA is name-constrained (critical) to private/local addresses, `localhost`, `<hostname>.local`
  and a dotted host name. **An installed service exposed on the
  network switches to `https://` at its next restart** (plain `http://` requests are redirected).
- `--iface NAME` listens on **every** IPv4 address of the interface; the links, `spacehound url` and the setup's
  interface picker show all of them (each interface once).
- Stopping the server gives in-flight requests 10 seconds, then kills a running cleanup command.
- Release binaries are stripped.

## 1.0.0

First release of spacehound: a Rust port of DiskWatch (the Python tool it replaces).

- Single static binary: indexer, web UI, HTTP API, setup menu (`spacehound setup`).
- Same HTTP API as DiskWatch, plus a `code` field in errors and a `key` field in suggestions.
- Bilingual UI (English / Italian) and bilingual setup menu.
- Hardlinks are counted once (attributed to the lexicographically smallest path).
- `spacehound setup` detects an existing DiskWatch install and can migrate its configuration.
- Releases ship `x86_64` and `aarch64` musl binaries; `cargo install` and `cargo binstall` are supported.
