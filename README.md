# Beacon-RS

Drop-in Rust remake of [Beacon](https://github.com/cicalooo/beacon) v0.9.1 — a lightweight, self-updating DLNA / UPnP-AV media server tuned for 1 GB RAM ARM64 NAS hardware (ASUSTOR AS1102TL / ADM).

## Compatibility

Preserves exact compatibility with Go Beacon v0.9.1:
- `beacon.toml` schema, port `8322`, Go duration strings, `allowed_parents` confinement, stable UUIDv4
- `data/beacon.db` SQLite schema (`items`, `meta`, `sync_records`, `sync_epoch`, `rev`) + additive backward-compatible `has_cover` column
- `data/thumbs/` SHA-1 cache filenames and base64url object IDs
- UPnP/DLNA/SSDP/SOAP/DIDL-Lite, web dashboard (`/`), JSON API, Harbor `/admin/api/sync`
- CLI flags `-config`, `-version` (plus `-user <user[:group]>`) and APKG 2.0 `.apk` upgrade preservation

## Improvements Over Go v0.9.1

- **Lower RAM & binary size:** zero-GC Rust + bundled C SQLite (1 writer + 2 readers × 1 MiB cache), 2 Tokio workers + ≤4 blocking threads (`512 KiB` stacks for musl), pooled direct DIDL/SOAP serialization, constant 64 KiB Range streaming.
- **Fixed thumbnails:** explicit `-hwaccel none` (software decoding) plus captured `stderr` warning logs on failure (bounded by 30 min negative cache).
- **Gentler on disks:** strictly 1 concurrent `ffmpeg` job (independent of `index.workers`), `nice +10` + `ioprio_set(IDLE)` on `ffprobe`/`ffmpeg`, and skipping files still being copied (`mtime` within `write_settle_delay`).
- **Reduced privileges:** `-user` / `BEACON_USER` privilege drop (default `beacon` in `start-stop.sh`), `PR_SET_NO_NEW_PRIVS`, and best-effort Linux Landlock LSM restricting media to read-only while keeping `data_dir`/config writable.
- **Bonuses:** sidecar capture during `full_scan`, `has_cover` detection (skips `ffmpeg` on coverless audio), header-only `imagesize` probing (JPEG/PNG/GIF/BMP/WebP), and SQLite-backed `ContentDirectory::Search` (`dc:title,upnp:class`).

## Build & Verify

```sh
./scripts/build.sh --check   # cargo fmt --check, clippy -D warnings, cargo test --workspace
./scripts/build.sh           # static aarch64-unknown-linux-musl binary + dist/Beacon_0.9.1_arm64.apk
./scripts/build.sh --arch amd64
./scripts/diff-check.sh      # side-by-side Go vs Rust parity, DB interop, and VmRSS/VmHWM check
```

## Run

```sh
./beacon -config beacon.toml [-user beacon] [-version]
```

On ASUSTOR ADM, upload `dist/Beacon_0.9.1_arm64.apk` via **App Central → Manual Install**. Override the service user with `BEACON_USER` if media share permissions require a specific account/group.

## Workspace Layout

- `beacon/` — server binary (`config`, `logging`, `content`, `netutil`, `sandbox`, `store`, `meta`, `thumbs`, `library/*`, `upnp/*`, `ssdp`, `admin`, `server`)
- `tools/mkapkg/` — pure-Rust APKG 2.0 packager
- `tools/mkicon/` — pure-Rust PNG icon generator
- `packaging/apkg/CONTROL/` — ADM control files (non-root `start-stop.sh`, `post-install.sh`)
- `scripts/` — `build.sh`, `diff-check.sh`, `beaconctl.sh`

## License

Apache-2.0 — see [`LICENSE`](LICENSE).
