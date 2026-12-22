# Code Audit & 1 GB NAS Hardening Summary (`v0.8.2`)

This document summarizes the bugs fixed and low-RAM optimizations applied for 1 GB ARM64 NAS hardware (such as the ASUSTOR AS1102TL), along with future architectural improvements.

## Fixes Implemented in `v0.8.2`

### Data Integrity & Persistence
- **UTF-8 subtree deletes (`internal/store/store.go`):** Fixed `subtreeRange` upper bound from `lo + "\x7f"` to `path + string(os.PathSeparator+1)` so directories containing non-ASCII UTF-8 filenames (`>= 0x80`) are properly deleted on folder removal/rename without affecting sibling prefixes.
- **Negative page limit safety (`internal/store/store.go`):** Clamped `capHint` in `Children()` to `>= 0` so negative limits cannot panic `make`.
- **SQLite URI escaping (`internal/store/store.go`):** Escaped `%`, `?`, and `#` in `Open()` before appending `?_pragma=...` parameters.
- **Atomic config writes (`internal/config/config.go`):** Switched `Config.Save()` from truncating `os.Create` to write-to-temp + `Sync()` + mode preservation + `os.Rename()`.
- **Safe pruning (`internal/library/indexer.go`):** Skipped `DeleteStale` when any `PutBatch` write fails during a scan (`writeErrors > 0`), preventing transient SQLite errors from pruning live rows.

### Concurrency, Lifecycle, & Protocol Compliance
- **Server & admin locking (`internal/server/server.go`, `internal/server/admin.go`):** Guarded `rootCtx` under `s.mu`, validated `ValidateFolders` inside `AddFolder` (preventing nested-folder additions via UI), eliminated add/remove TOCTOU races, tracked `applyFolders` rescans in `s.workers`, and invalidated `librarySize` cache on folder removal.
- **Watcher lifecycle & sidecars (`internal/library/watcher.go`, `internal/meta/subtitles.go`):**
  - Tracked active settle callbacks with `stopped` + `timerWg` so `stopAllTimers()` waits cleanly before `Watcher.Run()` exits.
  - Filtered hidden files/directories in `handleEvent` and `indexTree`, passed `ctx` into tree walks, and batched `indexTree` writes via `PutBatch`.
  - Added debounced per-directory sidecar refresh (`scheduleSidecarRefresh` / `refreshSidecars`) for real-time subtitle and poster hot-reload.
- **Thumbnail coalescing & self-match (`internal/thumbs/thumbs.go`):** Ref-counted coalesced callers with a shared `jobCtx` so one disconnected client does not cancel an active `ffmpeg` job for other waiters; prevented `FindPoster` from matching an image to itself; pruned expired `failed` entries in `Sweep()`.
- **SSDP thread safety & `byebye` (`internal/ssdp/ssdp.go`):** Tracked M-SEARCH reply goroutines before socket close, serialized `SetMulticastInterface` + `WriteTo` bursts with `sendMu`, made burst sleeps `ctx`-cancellable, sent `ssdp:byebye` across all eligible interfaces prior to advancing `bootID`, respected `ifaceFilter` in `locationFor`, and allowed startup when interfaces come up later via DHCP.
- **Circular log buffer (`internal/logging/ring.go`):** Replaced slice re-slicing with a fixed circular buffer and preserved `WithAttrs`/`WithGroup` fields in dashboard logs.
- **Admin CSRF & dashboard UX (`internal/admin/admin.go`, `internal/admin/assets/index.html`):** Rejected opaque `Origin: null`, matched `Host` case-insensitively, added degraded-watcher warning badge, skipped redundant `#folders` DOM rebuilds, paused polling on hidden tabs, and surfaced network errors in UI actions.
- **UPnP HTTP/GENA (`internal/upnp/service.go`):** Returned `404` when an indexed media file vanished from disk (`os.ErrNotExist`), and returned `SID` + `TIMEOUT` headers on `SUBSCRIBE`.
- **Scripts & packaging (`packaging/apkg/CONTROL/start-stop.sh`, `scripts/beaconctl.sh`, `cmd/mkapkg/main.go`, `scripts/build.sh`):** Prevented duplicate process launches in `start()`, waited up to 10s on `SIGTERM` before `kill -9` in `stop()`, and wired `-arch` through `mkapkg` and `build.sh`.

### Low-End 1 GB RAM NAS Tuning
- **Go soft memory limit (`cmd/beacon/main.go`):** Set `debug.SetMemoryLimit(128 << 20)` by default when `GOMEMLIMIT` is unset.
- **SQLite WAL & index reduction (`internal/store/store.go`):** Capped WAL growth with `journal_size_limit(8388608)` (8 MiB) and dropped the redundant `idx_items_parent` index (already covered by `idx_items_browse`).
- **Subprocess & I/O savings (`internal/thumbs/thumbs.go`, `internal/library/enricher.go`, `internal/library/indexer.go`, `internal/library/backend.go`):** Passed `-threads 1` to `ffmpeg`, decoded JPEG/PNG/GIF dimensions in-process via `image.DecodeConfig` instead of spawning `ffprobe`, skipped subtitle scans for audio/image items, skipped `d.Info()` on non-media files during scans, reused cached `ArtPath` in `Backend.Artwork`, and scheduled `sweepThumbs()` periodically.

---

## Future Improvements (1 GB NAS Roadmap)

1. **Direct DIDL-Lite buffer serialization** (`internal/upnp/didl.go`, `internal/upnp/soap.go`): Stream DIDL XML straight into a pooled `bytes.Buffer` instead of `encoding/xml.Marshal` -> `string` -> `writeEscaped` to cut browse GC pressure.
2. **Capture sidecars during `Indexer.FullScan`** (`internal/library/indexer.go`, `internal/library/enricher.go`): Record `.srt` and poster filenames during the initial directory walk to eliminate redundant `os.ReadDir` calls in `Enricher`.
3. **Detect embedded audio art in `ffprobe`** (`internal/meta/ffprobe.go`, `internal/library/backend.go`): Persist a `has_cover` flag from `disposition.attached_pic` so `ffmpeg` is only spawned for tracks that actually have embedded art.
4. **Rotating file logger**: Replace unbounded stdout redirection (`beacon.log`) with a size-capped rotating log writer (e.g., 5 MiB × 2 files).
5. **Configurable `thumb_dir`, `thumb_cache_max_mb`, and `max_page_size`**: Allow relocating the thumbnail cache off the small ADM root partition onto `/volume1`.
6. **Subprocess CPU/IO niceness**: Run `ffprobe`/`ffmpeg` at lower priority (`nice`/`ionice`) so background enrichment never stutters active streams on slow drives.
7. **ContentDirectory `Search` & bounded GENA eventing**: SQLite-backed search and a small capped GENA subscriber table for TVs/Kodi auto-refresh.
