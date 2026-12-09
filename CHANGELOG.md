# Changelog

## 1.0.0

First release of spacehound: a Rust port of DiskWatch (the Python tool it replaces).

- Single static binary: indexer, web UI, HTTP API, setup menu (`spacehound setup`).
- Same HTTP API as DiskWatch, plus a `code` field in errors and a `key` field in suggestions.
- Bilingual UI (English / Italian) and bilingual setup menu.
- Hardlinks are counted once (attributed to the lexicographically smallest path).
- `spacehound setup` detects an existing DiskWatch install and can migrate its configuration.
- Releases ship `x86_64` and `aarch64` musl binaries; `cargo install` and `cargo binstall` are supported.
