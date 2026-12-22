# Watched Folders & Media Layout

This guide covers how Beacon discovers, validates, watches, and serves media folders on ASUSTOR ADM and other Linux hosts.

---

## 1. Configuring Watched Folders

You can manage folders either in `beacon.toml` or live from the web dashboard (`http://<nas-ip>:8322/`) without restarting the server.

### Via `beacon.toml`

Add one `[[library.folders]]` block per top-level media source:

```toml
[library]
allowed_parents = ["/volume1", "/volume2"]

[[library.folders]]
name = "Movies"
path = "/volume1/Media/Movies"

[[library.folders]]
name = "Music"
path = "/volume1/Media/Music"
```

- `name` — label shown as the top-level container on DLNA clients (defaults to the directory's basename if omitted).
- `path` — absolute path to the media directory.

### Via the Web Dashboard

Open `http://<nas-ip>:8322/`, enter an optional display name and the folder path, and click **Add folder**. Beacon saves `beacon.toml` atomically, updates the real-time watcher, and kicks off an incremental scan.

---

## 2. Folder Confinement (`library.allowed_parents`)

Because the dashboard is unauthenticated (intended for a trusted LAN), Beacon restricts which directories can be added from the UI using `library.allowed_parents`:

- **Default:** `["/volume1", "/volume2"]` (ASUSTOR's standard storage volumes).
- **Custom / empty list:** If `allowed_parents` is explicitly cleared (`[]`), Beacon falls back to the parent directories of folders already listed in `[[library.folders]]`.
- **Symlinks:** Symlinks are resolved with `EvalSymlinks` before checking `allowed_parents`, so a symlink inside `/volume1` pointing outside it (e.g. to `/etc`) is rejected.

To allow external USB drives or additional volumes, add them in `beacon.toml` and restart:

```toml
[library]
allowed_parents = ["/volume1", "/volume2", "/volumeUSB1"]
```

---

## 3. Validation Rules

Both startup validation (`beacon.toml`) and the dashboard enforce:

1. **Unique names:** Two folders cannot share the same `name` (stale-row pruning is keyed by `root_name`). When adding via the dashboard without a unique name, Beacon auto-suffixes `Name (2)`, `Name (3)`, etc.
2. **Unique paths:** The same directory cannot be added twice.
3. **No nested folders:** Adding `/volume1/Media/Movies` when `/volume1/Media` is already watched (or vice versa) is rejected so files are never indexed twice or cross-pruned.

---

## 4. Ignored Files & Directories

Both the full scanner (`Indexer`) and the real-time watcher (`Watcher`) skip:

- Any hidden file or directory whose name starts with `.` (for example `.Recycle`, `.@__thumb`, `.DS_Store`, `.AppleDouble`).
- Non-media files (`.txt`, `.nfo`, `.mkv.part`, etc.) — `Indexer` skips `lstat` calls on unrecognized extensions to save I/O on slow NAS drives.

Supported media extensions live in [`internal/content/mediatype.go`](../internal/content/mediatype.go):

- **Video:** `.mp4`, `.m4v`, `.mkv`, `.avi`, `.mov`, `.wmv`, `.mpg`, `.mpeg`, `.ts`, `.m2ts`, `.mts`, `.flv`, `.webm`, `.vob`, `.3gp`, `.divx`
- **Audio:** `.mp3`, `.flac`, `.aac`, `.m4a`, `.ogg`, `.oga`, `.opus`, `.wav`, `.wma`
- **Images:** `.jpg`, `.jpeg`, `.png`, `.gif`, `.bmp`, `.webp`

---

## 5. Sidecar Subtitles & Artwork

Beacon keeps sidecars next to your media files in sync both during enrichment and in real time when files are added, modified, or removed:

- **Subtitles (video items):** `.srt`, `.ass`, `.ssa`, `.vtt`, `.sub`, `.smi`
  - Exact match: `Movie.srt`
  - Language/tag match (joined by `.`, `-`, or `_`): `Movie.en.srt`, `Movie-forced.srt`
- **Posters / Artwork (video and audio items):** `.jpg`, `.jpeg`, `.png`
  - Same-basename poster: `Movie.jpg` / `Track.png`
  - Directory-level artwork (case-insensitive): `poster.jpg`, `poster.png`, `folder.jpg`, `folder.png`, `cover.jpg`, `cover.png`
  - Note: Image items never match themselves as posters and never attach subtitles.

---

## 6. Real-Time Watcher & `inotify` Limits

Beacon maintains one `inotify` watch per directory under each configured root (with a configurable `index.write_settle_delay`, default `3s`, so half-copied files are not served prematurely).

If your media tree has more subdirectories than the kernel's `fs.inotify.max_user_watches`:

- Beacon marks the watcher as **degraded** (`Watcher degraded (inotify limit)` amber badge in the dashboard) rather than flooding logs.
- **Tier-2 Reconcile** (default `15m`) and **Tier-3 Integrity** (default `24h`) scans continue catching all additions, edits, and deletions safely.

To raise the limit on Linux/ADM (if permitted by your NAS kernel):

```sh
sysctl -w fs.inotify.max_user_watches=131072
```

---

## 7. On-NAS Install Layout (ASUSTOR ADM)

When installed via App Central (`.apk` / APKG 2.0), Beacon runs from `/usr/local/AppCentral/Beacon/`:

| Path | Purpose |
| :--- | :--- |
| `beacon` | Static `linux/arm64` binary |
| `beacon.toml` | Active configuration (seeded from `beacon.example.toml` on first launch) |
| `beaconctl.sh` | Standalone control script (`start\|stop\|restart\|status`) |
| `data/beacon.db` | SQLite index (`WAL` mode, 8 MiB WAL cap, 2 MiB cache/conn) |
| `data/thumbs/` | Cached JPEG video/audio thumbnails (swept at 60d / 256 MiB cap) |
| `beacon.log` | Process stdout/stderr log (emptied on start and at 5 MB) |
| `beacon.pid` | PID file managed by `CONTROL/start-stop.sh` |

A new install watches no folders until you add one. Since 0.9.1, installing a newer package over an existing one keeps `beacon.toml` and `data/beacon.db`. Thumbnails are made again. Removing the app deletes everything.
