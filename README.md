# Beacon

A lightweight, **self-updating DLNA / UPnP-AV media server** written in Rust for low-power ARM64 NAS hardware. Built for the **ASUSTOR AS1102TL** (Realtek RTD1619B, quad-core ARM64, 1 GB RAM, ADM OS), and runs on any modern Linux host.

Beacon focuses on fast, direct **file serving** — video decoding stays on your TV or client device. It ships as a **~2.8 MiB static musl binary** and runs in **~4–6 MiB of RAM**.

## Why

Traditional DLNA servers miss filesystem events, drop changes that occur while stopped, or rely on nightly cron jobs that wipe and rebuild the entire database. Beacon uses a three-tier update model that is **incremental and non-destructive**:

1. **Real-time** — a native Linux `inotify` watcher tracks adds, modifications, and removals as they happen, with write-settle debouncing and `mtime` guards so files still being copied are skipped (while already-indexed files stay protected from pruning).
2. **Reconcile** — a periodic delta scan (default every 15 min) catches anything the watcher missed (`inotify` overflow, watch-limit hits, or offline edits).
3. **Integrity** — a slower full pass (default daily) as a backstop.

Existing entries keep their identity across scans; nothing is wiped and rebuilt.

## Features

- **Standards-compliant UPnP-AV MediaServer** — SSDP discovery (multi-homed, `IP_PKTINFO`, `BOOTID` rotation on DHCP changes), `ContentDirectory` (`Browse` + SQLite-backed `Search`), `ConnectionManager`, and constant-memory 64 KiB byte-range HTTP streaming with `DLNA` headers.
- **Metadata without heavy decoding** — `ffprobe` extracts duration, resolution, and embedded-cover detection (`has_cover`) at lowered CPU/I/O priority (`nice +10`, `ioprio` idle); image dimensions (JPEG, PNG, GIF, BMP, WebP) are read in-process from headers alone.
- **Subtitles & artwork** — sidecar `.srt`/`.ass`/`.ssa`/`.vtt`/`.sub`/`.smi` detection (including `Movie.en.srt`, avoiding sibling over-matches), advertised three ways for smart-TV compatibility, plus local `Movie.jpg`/`poster.jpg`/`folder.jpg`/`cover.jpg` serving. `ffmpeg` frame decoding is **off by default** so low-power NAS CPUs aren't stalled; opt in with `[meta] ffmpeg_path`.
- **Least-privilege runtime** — drops root via `-user` / `BEACON_USER` (defaults to `beacon` in ADM packages, never `chown`ing media folders), enables `PR_SET_NO_NEW_PRIVS`, and applies best-effort **Linux Landlock LSM** rules restricting media paths to read-only while keeping `data_dir` and config writable.
- **Web dashboard & Harbor sync** — embedded dashboard on the media port for live folder management, status badges, manual rescans, and recent activity logs, plus `/admin/api/sync` so Harbor TVs can share settings, watch history, playlists, and library folders.
- **Tiny footprint** — static `aarch64-unknown-linux-musl` binary, bundled C SQLite (WAL mode, 8 MiB WAL cap, 1 MiB page cache per connection), 2 Tokio workers with 512 KiB stacks, direct pooled DIDL/SOAP XML serialization, and non-chunked `Content-Length` responses for broad TV compatibility.

## Requirements

- Linux host (IPv4 only).
- `ffprobe` on `PATH` (optional) enables duration and resolution metadata; without it, browsing, streaming, subtitles, and poster artwork still work.
- `ffmpeg` is **not** required and is disabled by default.
- To build: **Rust** (edition 2024) + `cargo-zigbuild` and `zig` for static `aarch64-unknown-linux-musl` cross-compilation.

## Install on ASUSTOR ADM (App Central)

Build the package (produces `dist/Beacon_<version>_arm64.apk`, APKG 2.0 format):

```sh
./scripts/build.sh
```

On the NAS:

1. **App Central → Manual Install**.
2. Browse to `dist/Beacon_<version>_arm64.apk` and upload it (accept the unverified-app warning).
3. Click the **Beacon** icon on the ADM desktop to open the dashboard on port `8322`.

The package installs to `/usr/local/AppCentral/Beacon/` and starts on boot. Fresh installs watch no folders until you add them in the dashboard. Upgrading over an existing install preserves `beacon.toml` (folders and server UUID), `data/beacon.db`, and Harbor sync records; removing the app deletes them.

> **Service user:** ADM `start-stop.sh` creates/uses an unprivileged `beacon` user (`BEACON_USER` overrides it) and only takes ownership of Beacon's own state files. Ensure your media folders are readable by that user/group.

## Run directly

```sh
./beacon -config beacon.toml [-user beacon] [-version]
```

## Configuration

Copy `beacon.example.toml` to `beacon.toml` and edit. Every field is optional — omitted fields fall back to built-in defaults, and a stable server UUIDv4 is generated on first run.

- `[server]` — `friendly_name`, `uuid`, `interface`, `http_port` (default `8322`; `0` auto-picks a free port), `data_dir`.
- `[library]` — `allowed_parents` (defaults to `["/volume1", "/volume2"]`), `[[library.folders]]`.
- `[index]` — `workers` (default `2`), `reconcile_interval` (`15m`), `integrity_interval` (`24h`; `0s` disables), `write_settle_delay` (`3s`).
- `[meta]` — `ffprobe_path` (auto-detected when empty), `ffmpeg_path` (**disabled by default**; set an explicit path to opt into frame thumbnails, using `-hwaccel none`, `-hide_banner -loglevel error`, and strictly 1 job at a time), `thumbnail_width` (`320`).
- `[log]` — `level` (`debug`/`info`/`warn`/`error`), `format` (`text`/`json`). Logs roll over cleanly at 5 MiB when writing to a fresh log file.

See [`docs/FOLDERS.md`](docs/FOLDERS.md) for folder rules, sidecar matching, and `inotify` limits.

## Web dashboard & Harbor sync

Browse to `http://<nas-ip>:8322/` on a trusted LAN. The dashboard has **no authentication**, protected against browser cross-site requests by same-origin checks, `application/json` enforcement on mutations, and `library.allowed_parents` confinement.

### Harbor sync API (`/admin/api/sync`)

- `GET /admin/api/sync?since=<rev>` → `{epoch, rev, more, records:[{kind, key, value, rev}]}`
- `POST /admin/api/sync` with `{epoch, rev, records:[{kind, key, value}]}` → returns updated `{epoch, rev}`, or `409 Conflict` if another TV wrote after `rev`. A `null` value deletes a record.

## Troubleshooting

- **TV cannot find Beacon:** SSDP uses UDP/1900. If another DLNA server holds port 1900, Beacon logs it and continues serving HTTP; point clients at `http://<nas-ip>:8322/rootDesc.xml` or set `[server] interface`.
- **Media permission errors:** Confirm the `BEACON_USER` account (`beacon` by default on ADM) has read/traverse access to your media directories.
- **Blank durations/resolutions:** Ensure `ffprobe` is installed and accessible (or set `[meta] ffprobe_path`). Failed probes are automatically re-queued once `ffprobe` is available.
- **Logs:** `/usr/local/AppCentral/Beacon/beacon.log` (capped at 5 MiB) and the dashboard's recent-activity panel (last 300 lines).

## Building & testing

```sh
./scripts/build.sh --check        # cargo fmt --check, clippy -D warnings, cargo test --workspace
./scripts/build.sh                # static aarch64-unknown-linux-musl binary + .apk
./scripts/build.sh --arch amd64   # Intel x86_64-unknown-linux-musl build + .apk
```

## Workspace layout

```
beacon/                 Media server binary (config, logging, content, netutil,
                        sandbox, store, meta, thumbs, library/*, upnp/*, ssdp,
                        admin, server)
tools/
  mkapkg/               Pure-Rust ASUSTOR APKG 2.0 packager
  mkicon/               Pure-Rust PNG icon generator
packaging/apkg/CONTROL/ ADM package control scripts and metadata
docs/                   Folder guide and low-RAM tuning notes
scripts/                build.sh, beaconctl.sh
```

## License

Licensed under the GNU General Public License v3.0 (GPL-3.0-only) — see [`LICENSE`](LICENSE).

Copyright 2026 cicalooo
