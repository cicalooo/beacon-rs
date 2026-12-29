use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::middleware::{self, Next};
use axum::response::Response;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::admin::{self, Controller, FolderDto, StatusDto};
use crate::config::{self, Config, Folder};
use crate::library::Root;
use crate::library::backend::Backend;
use crate::library::enricher::Enricher;
use crate::library::indexer::{CancelFlag, Indexer};
use crate::library::watcher::Watcher;
use crate::logging::{LogRing, Logger};
use crate::meta::{self, Prober};
use crate::netutil;
use crate::sandbox;
use crate::ssdp::{SsdpConfig, SsdpServer};
use crate::store::{Store, StoreError, SyncRecord, SyncState};
use crate::thumbs::Thumbnailer;
use crate::upnp::device::DeviceInfo;
use crate::upnp::service::{self as upnp_service, UpnpState};
use crate::upnp::{
    DEVICE_TYPE, PATH_DEVICE_DESC, SERVICE_CONNECTION_MANAGER, SERVICE_CONTENT_DIRECTORY,
};

const COUNT_TTL: Duration = Duration::from_secs(10);
const THUMB_MAX_AGE: Duration = Duration::from_secs(60 * 24 * 3600);
const THUMB_MAX_BYTES: u64 = 256 << 20; // 256 MiB
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

struct MutableState {
    cfg: Config,
    watcher_stop: Option<watch::Sender<bool>>,
    watcher: Option<Arc<Watcher>>,
    root_stop: Option<watch::Receiver<bool>>,
    scan_cancel: Arc<CancelFlag>,
}

struct CountCache {
    val: i64,
    at: Option<Instant>,
}

pub struct Server {
    version: String,
    log: Logger,
    log_ring: Arc<LogRing>,
    addr: String,
    listener: Mutex<Option<TcpListener>>,
    ssdp: Arc<SsdpServer>,
    store: Arc<Store>,
    indexer: Arc<Indexer>,
    enricher: Arc<Enricher>,
    prober: Prober,
    thumbs: Arc<Thumbnailer>,
    upnp_state: UpnpState,
    start_time: Instant,
    count_cache: Mutex<CountCache>,
    mu: Mutex<MutableState>,
    watcher_active: AtomicBool,
    scanning: AtomicBool,
    worker_handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    self_weak: Mutex<Weak<Server>>,
}

impl Server {
    pub fn build(
        cfg: Config,
        log: Logger,
        log_ring: Arc<LogRing>,
        version: &str,
        apply_os_sandbox: bool,
    ) -> Result<Arc<Self>, String> {
        let ip = netutil::primary_ipv4(&cfg.server.interface)
            .map_err(|e| format!("determine LAN IP: {e}"))?;

        let data_dir = PathBuf::from(&cfg.server.data_dir);
        let db_path = data_dir.join("beacon.db");
        let store = Arc::new(
            Store::open(&db_path)
                .map_err(|e| format!("open library db {}: {e}", db_path.display()))?,
        );

        let settle_delay = cfg.index.write_settle_delay.as_std();
        let indexer = Arc::new(Indexer::new(
            store.clone(),
            folders_to_roots(&cfg.library.folders),
            settle_delay,
            log.clone(),
        ));

        let ffmpeg_path = meta::resolve_opt_in_executable(&cfg.meta.ffmpeg_path);
        let thumbs = Arc::new(Thumbnailer::new(
            ffmpeg_path.clone(),
            data_dir.join("thumbs"),
            cfg.meta.thumbnail_width,
            log.clone(),
        ));
        if let Some(ref p) = ffmpeg_path {
            log.info(
                "thumbnails active (ffmpeg opt-in)",
                &[("ffmpeg", &p.display())],
            );
        } else {
            log.info(
                "ffmpeg thumbnail generation disabled — serving sidecar/folder posters only (set [meta] ffmpeg_path to enable)",
                &[],
            );
        }

        let prober = Prober::new(&cfg.meta.ffprobe_path);
        if prober.available() {
            match store.reset_failed_probes() {
                Ok(n) if n > 0 => {
                    log.info("re-queued items for metadata probing", &[("count", &n)]);
                }
                Ok(_) => {}
                Err(e) => log.warn("could not re-queue failed probes", &[("err", &e)]),
            }
        }

        // Apply Landlock AFTER opening DB and locating helper binaries so media stays read-only
        // while data_dir + config parent dir remain writable.
        if apply_os_sandbox {
            let mut rw = vec![data_dir.clone(), PathBuf::from("/tmp")];
            if let Some(cfg_dir) = cfg.path().parent().filter(|p| !p.as_os_str().is_empty()) {
                rw.push(cfg_dir.to_path_buf());
            }
            let mut ro_media: Vec<PathBuf> = cfg
                .library
                .allowed_parents
                .iter()
                .map(PathBuf::from)
                .collect();
            for f in &cfg.library.folders {
                ro_media.push(PathBuf::from(&f.path));
            }
            let mut ro_exec = vec![
                PathBuf::from("/usr"),
                PathBuf::from("/bin"),
                PathBuf::from("/sbin"),
                PathBuf::from("/lib"),
                PathBuf::from("/lib64"),
                PathBuf::from("/etc"),
                PathBuf::from("/proc"),
            ];
            for bin in [prober.path(), thumbs.ffmpeg_path()].into_iter().flatten() {
                if let Some(dir) = bin.parent() {
                    ro_exec.push(dir.to_path_buf());
                }
            }
            sandbox::apply_sandbox(&rw, &ro_media, &ro_exec, &log);
        }

        let backend = Backend::new(store.clone(), Some(thumbs.clone()));
        let info = DeviceInfo {
            friendly_name: cfg.server.friendly_name.clone(),
            udn: format!("uuid:{}", cfg.server.uuid),
            manufacturer: "Beacon".into(),
            model_name: "Beacon DLNA MediaServer".into(),
            model_number: "1".into(),
        };
        let upnp_state = UpnpState::new(&info, backend, log.clone());
        let cd = upnp_state.cd.clone();
        let enricher = Arc::new(Enricher::new(
            store.clone(),
            prober.clone(),
            cfg.index.workers as usize,
            settle_delay,
            log.clone(),
            Arc::new(move || {
                cd.bump_update_id();
            }),
        ));

        let bind_host = if cfg.server.interface.is_empty() {
            "0.0.0.0".to_string()
        } else {
            ip.to_string()
        };
        let bind_addr = format!("{bind_host}:{}", cfg.server.http_port);
        let std_listener = std::net::TcpListener::bind(&bind_addr).map_err(|e| {
            format!(
                "cannot bind {bind_addr}: {e}\n  \
                 Another DLNA/UPnP server is probably using this port — Asustor's built-in \
                 media server defaults to 8200. Change server.http_port to a free port (e.g. 8322)."
            )
        })?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking: {e}"))?;
        let port = std_listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?
            .port();
        let tokio_listener =
            TcpListener::from_std(std_listener).map_err(|e| format!("tokio listener: {e}"))?;
        let display_addr = format!("{ip}:{port}");

        let ssdp = SsdpServer::new(SsdpConfig {
            udn: info.udn,
            device_type: DEVICE_TYPE.into(),
            services: vec![
                SERVICE_CONTENT_DIRECTORY.into(),
                SERVICE_CONNECTION_MANAGER.into(),
            ],
            location_path: PATH_DEVICE_DESC.into(),
            http_port: port,
            interface: cfg.server.interface.clone(),
            server_string: server_string(version),
            log: log.clone(),
        });

        let srv = Arc::new(Self {
            version: version.to_string(),
            log,
            log_ring,
            addr: display_addr,
            listener: Mutex::new(Some(tokio_listener)),
            ssdp,
            store,
            indexer,
            enricher,
            prober,
            thumbs,
            upnp_state,
            start_time: Instant::now(),
            count_cache: Mutex::new(CountCache { val: 0, at: None }),
            mu: Mutex::new(MutableState {
                cfg,
                watcher_stop: None,
                watcher: None,
                root_stop: None,
                scan_cancel: Arc::new(CancelFlag::new(false)),
            }),
            watcher_active: AtomicBool::new(false),
            scanning: AtomicBool::new(false),
            worker_handles: Mutex::new(Vec::new()),
            self_weak: Mutex::new(Weak::new()),
        });
        *srv.self_weak.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&srv);
        Ok(srv)
    }

    pub async fn run(self: Arc<Self>, mut stop_rx: watch::Receiver<bool>) -> Result<(), String> {
        let (worker_stop_tx, worker_stop_rx) = watch::channel(false);
        {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.root_stop = Some(worker_stop_rx.clone());
        }

        self.log.info(
            "media server listening",
            &[
                ("http", &self.addr),
                ("dashboard", &format!("http://{}/", self.addr)),
                (
                    "device_desc",
                    &format!("http://{}{PATH_DEVICE_DESC}", self.addr),
                ),
            ],
        );

        let server_hdr = server_string(&self.version);
        let app = Router::new()
            .merge(upnp_service::router(self.upnp_state.clone()))
            .merge(admin::router(self.clone(), self.log.clone()))
            .layer(middleware::from_fn(move |req: Request, next: Next| {
                let hdr = server_hdr.clone();
                async move {
                    let mut resp: Response = next.run(req).await;
                    if let Ok(hv) = HeaderValue::from_str(&hdr) {
                        resp.headers_mut().insert(axum::http::header::SERVER, hv);
                    }
                    resp
                }
            }));

        // Start enricher.
        self.track(tokio::spawn({
            let enr = self.enricher.clone();
            let rx = worker_stop_rx.clone();
            async move { enr.run(rx).await }
        }));

        // Initial scan -> Tier-1 watcher -> initial thumbnail sweep.
        self.track(tokio::spawn({
            let me = self.clone();
            let rx = worker_stop_rx.clone();
            async move {
                me.log.info("starting initial library scan", &[]);
                me.run_scan().await;
                if !*rx.borrow() {
                    me.start_watcher();
                    me.sweep_thumbs();
                }
            }
        }));

        let (reconcile_iv, integrity_iv) = {
            let st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.cfg.index.reconcile_interval.as_std(),
                st.cfg.index.integrity_interval.as_std(),
            )
        };
        if !reconcile_iv.is_zero() {
            self.track(tokio::spawn({
                let me = self.clone();
                let mut rx = worker_stop_rx.clone();
                async move {
                    let mut t = tokio::time::interval(reconcile_iv);
                    t.tick().await;
                    loop {
                        tokio::select! {
                            _ = wait_stop(&mut rx) => break,
                            _ = t.tick() => {
                                me.log.info("periodic scan", &[("tier", &"reconcile (tier 2)")]);
                                me.run_scan().await;
                            }
                        }
                    }
                }
            }));
        }
        if !integrity_iv.is_zero() {
            self.track(tokio::spawn({
                let me = self.clone();
                let mut rx = worker_stop_rx.clone();
                async move {
                    let mut t = tokio::time::interval(integrity_iv);
                    t.tick().await;
                    loop {
                        tokio::select! {
                            _ = wait_stop(&mut rx) => break,
                            _ = t.tick() => {
                                me.log.info("periodic scan", &[("tier", &"integrity (tier 3)")]);
                                me.run_scan().await;
                                if !*rx.borrow() {
                                    me.sweep_thumbs();
                                }
                            }
                        }
                    }
                }
            }));
        } else {
            self.track(tokio::spawn({
                let me = self.clone();
                let mut rx = worker_stop_rx.clone();
                async move {
                    let mut t = tokio::time::interval(Duration::from_secs(24 * 3600));
                    t.tick().await;
                    loop {
                        tokio::select! {
                            _ = wait_stop(&mut rx) => break,
                            _ = t.tick() => me.sweep_thumbs(),
                        }
                    }
                }
            }));
        }

        // Start SSDP discovery.
        let ssdp_task = tokio::spawn({
            let ssdp = self.ssdp.clone();
            let log = self.log.clone();
            let rx = worker_stop_rx.clone();
            async move {
                if let Err(e) = ssdp.run(rx).await {
                    log.error(
                        "ssdp discovery unavailable — TVs may not auto-find the server",
                        &[("err", &e)],
                    );
                }
            }
        });

        let listener = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| "server already started".to_string())?;
        let http_stop = worker_stop_rx.clone();
        let http_task = tokio::spawn(async move {
            let mut stop = http_stop;
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move { wait_stop(&mut stop).await })
            .await;
        });

        wait_stop(&mut stop_rx).await;

        // Cancel scans, watcher, enricher, HTTP, and SSDP.
        {
            let st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.scan_cancel.store(true, Ordering::Relaxed);
            if let Some(ref wtx) = st.watcher_stop {
                let _ = wtx.send(true);
            }
        }
        let _ = worker_stop_tx.send(true);

        let _ = tokio::time::timeout(Duration::from_secs(5), http_task).await;
        let handles: Vec<_> = self
            .worker_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, async move {
            for h in handles {
                let _ = h.await;
            }
            let _ = ssdp_task.await;
        })
        .await;

        self.store.checkpoint_and_optimize();
        Ok(())
    }

    fn track(&self, h: tokio::task::JoinHandle<()>) {
        self.worker_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(h);
    }

    pub async fn run_scan(&self) {
        if self
            .scanning
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let cancel = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scan_cancel
            .clone();
        let ix = self.indexer.clone();
        let log = self.log.clone();
        let res = tokio::task::spawn_blocking(move || ix.full_scan(&cancel)).await;
        if let Ok(Err(e)) = res {
            log.warn("library scan failed", &[("err", &e)]);
        }
        self.scanning.store(false, Ordering::SeqCst);
        self.invalidate_count();
        self.enricher.kick();
        self.upnp_state.cd.bump_update_id();
    }

    fn start_watcher(self: &Arc<Self>) {
        let (roots, settle, w_stop_rx) = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = st.watcher_stop.take() {
                let _ = prev.send(true);
            }
            let (tx, rx) = watch::channel(false);
            st.watcher_stop = Some(tx);
            let roots = folders_to_roots(&st.cfg.library.folders);
            let settle = st.cfg.index.write_settle_delay.as_std();
            (roots, settle, rx)
        };

        let me_change = self.clone();
        let me_desync = self.clone();
        let watcher = Arc::new(Watcher::new(
            self.store.clone(),
            roots,
            settle,
            self.log.clone(),
            Arc::new(move || {
                me_change.invalidate_count();
                me_change.upnp_state.cd.bump_update_id();
                me_change.enricher.kick();
            }),
            Arc::new(move || {
                let me = me_desync.clone();
                tokio::spawn(async move { me.run_scan().await });
            }),
        ));
        {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            st.watcher = Some(watcher.clone());
        }
        self.watcher_active.store(true, Ordering::Relaxed);
        let me = self.clone();
        self.track(tokio::spawn(async move {
            let err = watcher.run(w_stop_rx.clone()).await;
            if !*w_stop_rx.borrow() {
                me.watcher_active.store(false, Ordering::Relaxed);
                if let Err(e) = err {
                    me.log.error(
                        "real-time watcher stopped — periodic scans still run",
                        &[("err", &e)],
                    );
                }
            }
        }));
    }

    fn sweep_thumbs(&self) {
        let (removed, freed) = self.thumbs.sweep(THUMB_MAX_AGE, THUMB_MAX_BYTES);
        if removed > 0 {
            self.log.info(
                "swept thumbnail cache",
                &[("removed", &removed), ("freed_bytes", &freed)],
            );
        }
    }

    fn library_size(&self) -> i64 {
        let mut cache = self.count_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = cache.at
            && at.elapsed() < COUNT_TTL
        {
            return cache.val;
        }
        match self.store.count() {
            Ok(n) => {
                cache.val = n;
                cache.at = Some(Instant::now());
                n
            }
            Err(_) => cache.val,
        }
    }

    fn invalidate_count(&self) {
        self.count_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .at = None;
    }

    fn apply_runtime_folders(self: &Arc<Self>, new_folders: Vec<Folder>, removed: Vec<Folder>) {
        self.indexer.set_roots(folders_to_roots(&new_folders));
        for f in removed {
            if let Ok(n) = self.store.delete_subtree(&f.path)
                && n > 0
            {
                self.log.info(
                    "removed folder from library",
                    &[("path", &f.path), ("rows", &n)],
                );
            }
        }
        self.invalidate_count();
        let active = self
            .mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .root_stop
            .is_some();
        if active {
            self.start_watcher();
            let me = self.clone();
            self.track(tokio::spawn(async move { me.run_scan().await }));
        }
        self.upnp_state.cd.bump_update_id();
    }
}

impl Controller for Server {
    fn status(&self) -> StatusDto {
        let st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        let folders = st
            .cfg
            .library
            .folders
            .iter()
            .map(|f| FolderDto {
                name: f.name.clone(),
                path: f.path.clone(),
            })
            .collect();
        let reconcile_interval = st.cfg.index.reconcile_interval.to_string();
        let integrity_interval = st.cfg.index.integrity_interval.to_string();
        let degraded = st.watcher.as_ref().map(|w| w.degraded()).unwrap_or(false);
        drop(st);

        StatusDto {
            version: self.version.clone(),
            http_addr: self.addr.clone(),
            library_size: self.library_size(),
            folders,
            watcher_active: self.watcher_active.load(Ordering::Relaxed),
            watcher_degraded: degraded,
            ffprobe: self.prober.available(),
            ffmpeg: self.thumbs.available(),
            reconcile_interval,
            integrity_interval,
            uptime_seconds: self.start_time.elapsed().as_secs() as i64,
            scanning: self.scanning.load(Ordering::Relaxed),
        }
    }

    fn rescan(&self) {
        let Some(me) = self
            .self_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
        else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let active = self
                .mu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .root_stop
                .is_some();
            if active {
                let me_bg = me.clone();
                me.track(handle.spawn(async move { me_bg.run_scan().await }));
            }
        }
    }

    fn add_folder(&self, name: String, path: String) -> Result<(), String> {
        self.log
            .info("add folder requested", &[("name", &name), ("path", &path)]);
        let abs = config::abs_path_str(&path);
        let meta = fs::metadata(&abs)
            .map_err(|_| format!("path does not exist or is not readable: {abs}"))?;
        if !meta.is_dir() {
            return Err(format!("not a directory: {abs}"));
        }
        let resolved = fs::canonicalize(&abs)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or(abs);

        let (new_folders, old_folders) = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            if !st.cfg.path_allowed(&resolved) {
                let allowed = st.cfg.allowed_roots_description();
                self.log.warn(
                    "add folder rejected (outside allowed roots)",
                    &[("path", &resolved), ("allowed", &allowed)],
                );
                return Err(format!(
                    "path is outside the allowed library roots ({allowed}); \
                     add it to library.allowed_parents in the config file to permit it"
                ));
            }
            if st.cfg.library.folders.iter().any(|f| f.path == resolved) {
                return Err(format!("folder already added: {resolved}"));
            }
            let base = if name.is_empty() {
                Path::new(&resolved)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| resolved.clone())
            } else {
                name
            };
            let unique = unique_name(&st.cfg.library.folders, &base);
            let mut new_folders = st.cfg.library.folders.clone();
            new_folders.push(Folder {
                name: unique,
                path: resolved,
            });
            config::validate_folders(&new_folders)?;

            let old = std::mem::replace(&mut st.cfg.library.folders, new_folders.clone());
            if let Err(e) = st.cfg.save() {
                st.cfg.library.folders = old;
                return Err(format!("save config: {e}"));
            }
            (new_folders, old)
        };
        let _ = old_folders;
        if let Some(me) = self
            .self_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
        {
            me.apply_runtime_folders(new_folders, Vec::new());
        }
        Ok(())
    }

    fn remove_folder(&self, path: String) -> Result<(), String> {
        let abs = config::abs_path_str(&path);
        let (new_folders, removed) = {
            let mut st = self.mu.lock().unwrap_or_else(|e| e.into_inner());
            let mut new_folders = Vec::new();
            let mut removed = Vec::new();
            for f in &st.cfg.library.folders {
                if f.path == abs || f.path == path {
                    removed.push(f.clone());
                } else {
                    new_folders.push(f.clone());
                }
            }
            if removed.is_empty() {
                return Err(format!("folder not found: {path}"));
            }
            let old = std::mem::replace(&mut st.cfg.library.folders, new_folders.clone());
            if let Err(e) = st.cfg.save() {
                st.cfg.library.folders = old;
                return Err(format!("save config: {e}"));
            }
            (new_folders, removed)
        };
        if let Some(me) = self
            .self_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
        {
            me.apply_runtime_folders(new_folders, removed);
        }
        Ok(())
    }

    fn logs(&self) -> Vec<String> {
        self.log_ring.lines()
    }

    fn sync_changes(
        &self,
        since: i64,
        limit: i64,
    ) -> Result<(SyncState, Vec<SyncRecord>, bool), StoreError> {
        self.store.sync_changes(since, limit)
    }

    fn sync_push(&self, from: &SyncState, recs: &[SyncRecord]) -> Result<SyncState, StoreError> {
        self.store.sync_push(from, recs)
    }
}

fn unique_name(existing: &[Folder], base: &str) -> String {
    if !existing.iter().any(|f| f.name == base) {
        return base.to_string();
    }
    let mut i = 2usize;
    loop {
        let cand = format!("{base} ({i})");
        if !existing.iter().any(|f| f.name == cand) {
            return cand;
        }
        i += 1;
    }
}

fn folders_to_roots(folders: &[Folder]) -> Vec<Root> {
    folders
        .iter()
        .map(|f| Root {
            name: f.name.clone(),
            path: f.path.clone(),
        })
        .collect()
}

pub fn server_string(version: &str) -> String {
    format!("Linux/1.0 UPnP/1.0 Beacon/{version}")
}

async fn wait_stop(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-srv-{tag}-{hex}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_server(dir: &Path) -> Arc<Server> {
        let movies = dir.join("movies");
        fs::create_dir_all(&movies).unwrap();
        fs::write(movies.join("Film.mp4"), b"data").unwrap();
        let cfg_path = dir.join("beacon.toml");
        let mut cfg = Config::load(&cfg_path).unwrap();
        cfg.server.http_port = 0;
        cfg.server.uuid = "11111111-2222-3333-4444-555555555555".into();
        cfg.server.data_dir = dir.join("data").to_string_lossy().into_owned();
        cfg.library.allowed_parents = vec![dir.to_string_lossy().into_owned()];
        cfg.library.folders = vec![Folder {
            name: "Movies".into(),
            path: movies.to_string_lossy().into_owned(),
        }];
        cfg.index.reconcile_interval = config::GoDuration::from_secs(3600);
        cfg.index.integrity_interval = config::GoDuration(0);
        cfg.index.write_settle_delay = config::GoDuration(0);
        cfg.save().unwrap();
        let (log, ring) = Logger::discard_with_ring(50);
        Server::build(cfg, log, ring, "test", false).unwrap()
    }

    #[tokio::test]
    async fn run_waits_for_workers_and_already_cancelled() {
        let dir = temp_dir("life");
        let srv = make_server(&dir);
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn({
            let s = srv.clone();
            async move { s.run(rx).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = tx.send(true);
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let dir2 = temp_dir("precancel");
        let srv2 = make_server(&dir2);
        let (_tx2, rx2) = watch::channel(true);
        srv2.run(rx2).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn scan_add_rejects_nested_and_remove_invalidates_count() {
        let dir = temp_dir("folders");
        let srv = make_server(&dir);
        let movies = dir.join("movies");
        let sub = movies.join("action");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("A.mp4"), b"data").unwrap();

        assert!(
            srv.add_folder("Action".into(), sub.to_string_lossy().into_owned())
                .is_err()
        );
        srv.run_scan().await;
        assert!(srv.status().library_size >= 2);
        assert!(!srv.scanning.load(Ordering::Relaxed));

        srv.remove_folder(movies.to_string_lossy().into_owned())
            .unwrap();
        assert_eq!(srv.status().library_size, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
