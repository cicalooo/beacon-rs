use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use walkdir::WalkDir;

use crate::config::abs_path_str;
use crate::content;
use crate::library::{Root, is_settling, mtime_unix_secs, now_unix_secs};
use crate::logging::Logger;
use crate::meta;
use crate::store::{Item, ROOT_PARENT, Store};
use crate::thumbs;

const TREE_QUEUE_DEPTH: usize = 64;
const SCAN_BATCH_SIZE: usize = 500;
const WATCH_MASK: WatchMask = WatchMask::CREATE
    .union(WatchMask::CLOSE_WRITE)
    .union(WatchMask::MODIFY)
    .union(WatchMask::DELETE)
    .union(WatchMask::MOVED_FROM)
    .union(WatchMask::MOVED_TO);

pub struct WatchState {
    pub by_path: HashMap<PathBuf, WatchDescriptor>,
    pub by_wd: HashMap<WatchDescriptor, PathBuf>,
}

pub struct TimerState {
    pub stopped: bool,
    pub file_timers: HashMap<PathBuf, JoinHandle<()>>,
    pub sidecar_timers: HashMap<PathBuf, JoinHandle<()>>,
}

pub struct Watcher {
    store: Arc<Store>,
    roots: Vec<Root>,
    settle_delay: Duration,
    log: Logger,
    on_change: Arc<dyn Fn() + Send + Sync>,
    on_desync: Arc<dyn Fn() + Send + Sync>,
    degraded: AtomicBool,
    #[cfg(test)]
    watches_override: Option<Arc<Mutex<WatchState>>>,
    #[cfg(test)]
    timers_override: Option<Arc<Mutex<TimerState>>>,
}

impl Watcher {
    pub fn new(
        store: Arc<Store>,
        roots: Vec<Root>,
        settle_delay: Duration,
        log: Logger,
        on_change: Arc<dyn Fn() + Send + Sync>,
        on_desync: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let settle = if settle_delay.is_zero() {
            Duration::from_secs(2)
        } else {
            settle_delay
        };
        let roots = roots
            .into_iter()
            .map(|mut r| {
                r.path = abs_path_str(&r.path);
                r
            })
            .collect();
        Self {
            store,
            roots,
            settle_delay: settle,
            log,
            on_change,
            on_desync,
            degraded: AtomicBool::new(false),
            #[cfg(test)]
            watches_override: None,
            #[cfg(test)]
            timers_override: None,
        }
    }

    pub fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }

    pub async fn run(&self, mut stop_rx: watch::Receiver<bool>) -> Result<(), String> {
        let inotify = Inotify::init().map_err(|e| format!("inotify init: {e}"))?;
        // Ensure non-blocking reads for AsyncFd.
        let fd = inotify.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        // Safety: `inotify` owns the fd and is not dropped/closed while registered.
        let mut async_in =
            unsafe { AsyncFd::register(inotify) }.map_err(|e| format!("inotify AsyncFd: {e}"))?;

        let watches = {
            #[cfg(test)]
            {
                self.watches_override.clone().unwrap_or_else(|| {
                    Arc::new(Mutex::new(WatchState {
                        by_path: HashMap::new(),
                        by_wd: HashMap::new(),
                    }))
                })
            }
            #[cfg(not(test))]
            {
                Arc::new(Mutex::new(WatchState {
                    by_path: HashMap::new(),
                    by_wd: HashMap::new(),
                }))
            }
        };
        let timers = {
            #[cfg(test)]
            {
                self.timers_override.clone().unwrap_or_else(|| {
                    Arc::new(Mutex::new(TimerState {
                        stopped: false,
                        file_timers: HashMap::new(),
                        sidecar_timers: HashMap::new(),
                    }))
                })
            }
            #[cfg(not(test))]
            {
                Arc::new(Mutex::new(TimerState {
                    stopped: false,
                    file_timers: HashMap::new(),
                    sidecar_timers: HashMap::new(),
                }))
            }
        };

        let mut added = 0usize;
        let mut failed = 0usize;
        {
            let mut wh = async_in.get_mut().watches();
            for r in &self.roots {
                if *stop_rx.borrow() {
                    return Ok(());
                }
                let (a, f) =
                    add_watches_recursive(&mut wh, &watches, Path::new(&r.path), &self.log);
                added += a;
                failed += f;
            }
        }
        self.report_watch_failures(failed);
        self.log.info(
            "watcher active (tier 1: real-time)",
            &[
                ("roots", &self.roots.len()),
                ("directories_watched", &added),
            ],
        );

        let (tree_tx, mut tree_rx) = mpsc::channel::<PathBuf>(TREE_QUEUE_DEPTH);
        let (add_wd_tx, mut add_wd_rx) = mpsc::channel::<PathBuf>(256);
        let (rm_wd_tx, mut rm_wd_rx) = mpsc::channel::<Vec<WatchDescriptor>>(256);

        let mut tree_stop = stop_rx.clone();
        let store_t = self.store.clone();
        let roots_t = self.roots.clone();
        let log_t = self.log.clone();
        let on_change_t = self.on_change.clone();
        let settle_t = self.settle_delay;
        let degraded_t = Arc::new(AtomicBool::new(self.degraded.load(Ordering::Relaxed)));
        let degraded_bg = degraded_t.clone();

        let tree_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = wait_stop(&mut tree_stop) => break,
                    Some(dir) = tree_rx.recv() => {
                        let (new_dirs, failed) = tokio::task::spawn_blocking({
                            let store = store_t.clone();
                            let roots = roots_t.clone();
                            let log = log_t.clone();
                            move || index_tree(&store, &roots, settle_t, &dir, &log)
                        })
                        .await
                        .unwrap_or_default();
                        for d in new_dirs {
                            let _ = add_wd_tx.try_send(d);
                        }
                        if failed > 0 {
                            degraded_bg.store(true, Ordering::Relaxed);
                        }
                        if !*tree_stop.borrow() {
                            (on_change_t)();
                        }
                    }
                }
            }
        });

        let mut buf = [0u8; 4096];
        loop {
            tokio::select! {
                _ = wait_stop(&mut stop_rx) => break,
                Some(dir) = add_wd_rx.recv() => {
                    let mut wh = async_in.get_mut().watches();
                    let (_, f) = add_watches_recursive(&mut wh, &watches, &dir, &self.log);
                    self.report_watch_failures(f);
                }
                Some(wds) = rm_wd_rx.recv() => {
                    let mut wh = async_in.get_mut().watches();
                    for wd in wds {
                        let _ = wh.remove(wd);
                    }
                }
                readable = async_in.readable_mut() => {
                    let mut guard = match readable {
                        Ok(g) => g,
                        Err(e) => {
                            self.log.warn("watcher poll error", &[("err", &e)]);
                            continue;
                        }
                    };
                    let mut owned: Vec<(EventMask, WatchDescriptor, Option<OsString>)> = Vec::new();
                    loop {
                        match guard.get_inner_mut().read_events(&mut buf) {
                            Ok(events) => {
                                for ev in events {
                                    owned.push((ev.mask, ev.wd, ev.name.map(|n| n.to_os_string())));
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                guard.clear_ready();
                                break;
                            }
                            Err(e) => {
                                self.log.warn("watcher read error", &[("err", &e)]);
                                guard.clear_ready();
                                break;
                            }
                        }
                    }
                    drop(guard);
                    for (mask, wd, name_opt) in owned {
                        if mask.contains(EventMask::Q_OVERFLOW) {
                            self.log.warn("inotify queue overflowed — events were lost, triggering a reconcile scan", &[]);
                            (self.on_desync)();
                            continue;
                        }
                        let parent = {
                            let st = watches.lock().unwrap_or_else(|e| e.into_inner());
                            st.by_wd.get(&wd).cloned()
                        };
                        let (Some(parent), Some(name)) = (parent, name_opt) else {
                            continue;
                        };
                        let full_path = parent.join(&name);
                        if self.is_hidden(&full_path) {
                            continue;
                        }
                        self.handle_event(mask, full_path, &watches, &timers, &tree_tx, &rm_wd_tx);
                    }
                }
            }
        }

        if degraded_t.load(Ordering::Relaxed) {
            self.degraded.store(true, Ordering::Relaxed);
        }
        stop_all_timers(&timers).await;
        let _ = tree_task.await;
        Ok(())
    }

    fn handle_event(
        &self,
        mask: EventMask,
        path: PathBuf,
        watches: &Arc<Mutex<WatchState>>,
        timers: &Arc<Mutex<TimerState>>,
        tree_tx: &mpsc::Sender<PathBuf>,
        rm_wd_tx: &mpsc::Sender<Vec<WatchDescriptor>>,
    ) {
        if mask.contains(EventMask::CREATE) || mask.contains(EventMask::MOVED_TO) {
            if let Ok(meta) = fs::metadata(&path) {
                if meta.is_dir() {
                    self.log
                        .info("indexing new folder", &[("path", &path.display())]);
                    if tree_tx.try_send(path).is_err() {
                        self.log.warn(
                            "subtree index backlog full — deferring to a reconcile scan",
                            &[],
                        );
                        (self.on_desync)();
                    }
                } else {
                    self.schedule_index(path.clone(), timers);
                    if is_sidecar(&path)
                        && let Some(dir) = path.parent()
                    {
                        self.schedule_sidecar_refresh(dir.to_path_buf(), timers);
                    }
                }
            }
            return;
        }

        if mask.contains(EventMask::MODIFY) || mask.contains(EventMask::CLOSE_WRITE) {
            self.schedule_index(path.clone(), timers);
            if is_sidecar(&path)
                && let Some(dir) = path.parent()
            {
                self.schedule_sidecar_refresh(dir.to_path_buf(), timers);
            }
            return;
        }

        if mask.contains(EventMask::DELETE) || mask.contains(EventMask::MOVED_FROM) {
            cancel_file_timer(timers, &path);
            let p_str = path.to_string_lossy();
            if let Ok(n) = self.store.delete_subtree(&p_str)
                && n > 0
            {
                self.log
                    .info("removed from library", &[("path", &p_str), ("rows", &n)]);
                (self.on_change)();
            }
            let gone = remove_watched_subtree(watches, &path);
            if !gone.is_empty() {
                let _ = rm_wd_tx.try_send(gone);
            }
            if is_sidecar(&path)
                && let Some(dir) = path.parent()
            {
                self.schedule_sidecar_refresh(dir.to_path_buf(), timers);
            }
        }
    }

    fn schedule_index(&self, path: PathBuf, timers: &Arc<Mutex<TimerState>>) {
        let mut st = timers.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped {
            return;
        }
        if let Some(prev) = st.file_timers.remove(&path) {
            prev.abort();
        }
        let delay = self.settle_delay;
        let store = self.store.clone();
        let roots = self.roots.clone();
        let log = self.log.clone();
        let on_change = self.on_change.clone();
        let timers_bg = timers.clone();
        let p_bg = path.clone();

        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(delay).await;
                let Ok(meta) = fs::metadata(&p_bg) else {
                    if let Ok(n) = store.delete_subtree(&p_bg.to_string_lossy())
                        && n > 0
                    {
                        (on_change)();
                    }
                    break;
                };
                if meta.is_dir() {
                    break;
                }
                let mtime = mtime_unix_secs(&meta);
                if delay >= Duration::from_secs(1) && is_settling(mtime, delay) {
                    continue;
                }
                if index_single_file(&store, &roots, &p_bg, &meta, &log) {
                    log.info("indexed change", &[("path", &p_bg.display())]);
                    (on_change)();
                }
                break;
            }
            let mut st = timers_bg.lock().unwrap_or_else(|e| e.into_inner());
            st.file_timers.remove(&p_bg);
        });
        st.file_timers.insert(path, handle);
    }

    fn schedule_sidecar_refresh(&self, dir: PathBuf, timers: &Arc<Mutex<TimerState>>) {
        let mut st = timers.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped {
            return;
        }
        if let Some(prev) = st.sidecar_timers.remove(&dir) {
            prev.abort();
        }
        let delay = self.settle_delay;
        let store = self.store.clone();
        let log = self.log.clone();
        let on_change = self.on_change.clone();
        let timers_bg = timers.clone();
        let d_bg = dir.clone();

        let handle = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            refresh_sidecars(&store, &d_bg, &log, &on_change);
            let mut st = timers_bg.lock().unwrap_or_else(|e| e.into_inner());
            st.sidecar_timers.remove(&d_bg);
        });
        st.sidecar_timers.insert(dir, handle);
    }

    fn is_hidden(&self, path: &Path) -> bool {
        if self.roots.iter().any(|r| Path::new(&r.path) == path) {
            return false;
        }
        path.file_name()
            .map(|n| n.to_string_lossy().starts_with('.'))
            .unwrap_or(false)
    }

    fn report_watch_failures(&self, failed: usize) {
        if failed == 0 {
            return;
        }
        self.degraded.store(true, Ordering::Relaxed);
        self.log.warn(
            "some directories could not be watched — real-time updates are incomplete; \
             Tier-2 reconcile scan still catches changes. Consider raising fs.inotify.max_user_watches",
            &[("directories", &failed)],
        );
    }
}

async fn wait_stop(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn stop_all_timers(timers: &Arc<Mutex<TimerState>>) {
    let mut handles = Vec::new();
    {
        let mut st = timers.lock().unwrap_or_else(|e| e.into_inner());
        st.stopped = true;
        for (_, h) in st.file_timers.drain() {
            h.abort();
            handles.push(h);
        }
        for (_, h) in st.sidecar_timers.drain() {
            h.abort();
            handles.push(h);
        }
    }
    for h in handles {
        let _ = h.await;
    }
}

fn cancel_file_timer(timers: &Arc<Mutex<TimerState>>, path: &Path) {
    let mut st = timers.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = st.file_timers.remove(path) {
        h.abort();
    }
}

fn is_sidecar(path: &Path) -> bool {
    meta::is_subtitle_path(path) || thumbs::is_poster_candidate(path)
}

fn refresh_sidecars(
    store: &Store,
    dir: &Path,
    log: &Logger,
    on_change: &Arc<dyn Fn() + Send + Sync>,
) {
    let dir_str = dir.to_string_lossy();
    let Ok(items) = store.dir_media_items(&dir_str) else {
        return;
    };
    let mut changed = false;
    for it in items {
        if it.class.contains("imageItem") {
            continue;
        }
        let item_path = Path::new(&it.path);
        let sub = if it.class.contains("audioItem") {
            String::new()
        } else {
            meta::find_subtitle(item_path)
                .map(|(p, _)| p)
                .unwrap_or_default()
        };
        let art = thumbs::find_poster(item_path).unwrap_or_default();
        if sub == it.sub_path && art == it.art_path {
            continue;
        }
        if let Err(e) = store.update_sidecars(&it.path, &sub, &art) {
            log.warn("sidecar update failed", &[("path", &it.path), ("err", &e)]);
            continue;
        }
        changed = true;
    }
    if changed {
        log.info("updated sidecar metadata", &[("dir", &dir_str)]);
        (on_change)();
    }
}

fn index_single_file(
    store: &Store,
    roots: &[Root],
    path: &Path,
    meta: &fs::Metadata,
    log: &Logger,
) -> bool {
    let Some(name_os) = path.file_name() else {
        return false;
    };
    let name = name_os.to_string_lossy().into_owned();
    let Some((class, mime)) = content::classify(&name) else {
        return false;
    };
    let p_str = path.to_string_lossy().into_owned();
    let Some(root) = root_for(roots, path) else {
        return false;
    };
    let now = now_unix_secs();
    let item = Item {
        path: p_str.clone(),
        parent: path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        name,
        root_name: root.name.clone(),
        is_dir: false,
        class: class.to_string(),
        mime: mime.to_string(),
        size: meta.len() as i64,
        mtime: mtime_unix_secs(meta),
        date_added: now,
        seen_gen: now,
        ..Default::default()
    };
    if let Err(e) = store.put(&item) {
        log.warn("index put failed", &[("path", &p_str), ("err", &e)]);
        return false;
    }
    true
}

fn index_tree(
    store: &Store,
    roots: &[Root],
    settle_delay: Duration,
    dir: &Path,
    log: &Logger,
) -> (Vec<PathBuf>, usize) {
    let now = now_unix_secs();
    let mut new_dirs = Vec::new();
    let mut batch: Vec<Item> = Vec::with_capacity(SCAN_BATCH_SIZE);
    let mut failed = 0usize;

    let walker = WalkDir::new(dir).into_iter().filter_entry(|e| {
        if roots.iter().any(|r| Path::new(&r.path) == e.path()) {
            return true;
        }
        !e.file_name().to_string_lossy().starts_with('.')
    });
    for entry_res in walker {
        let Ok(entry) = entry_res else {
            continue;
        };
        let p = entry.path();
        let ft = entry.file_type();
        if ft.is_dir() {
            new_dirs.push(p.to_path_buf());
            if let Ok(info) = entry.metadata()
                && let Some(root) = root_for(roots, p)
            {
                let (parent, item_name) = if p == Path::new(&root.path) {
                    (ROOT_PARENT.to_string(), root.name.clone())
                } else {
                    (
                        p.parent()
                            .map(|x| x.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        entry.file_name().to_string_lossy().into_owned(),
                    )
                };
                batch.push(Item {
                    path: p.to_string_lossy().into_owned(),
                    parent,
                    name: item_name,
                    root_name: root.name.clone(),
                    is_dir: true,
                    mtime: mtime_unix_secs(&info),
                    date_added: now,
                    seen_gen: now,
                    ..Default::default()
                });
            }
        } else if ft.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((class, mime)) = content::classify(&name) else {
                continue;
            };
            if let Ok(info) = entry.metadata()
                && let Some(root) = root_for(roots, p)
            {
                let mtime = mtime_unix_secs(&info);
                let p_str = p.to_string_lossy().into_owned();
                if settle_delay >= Duration::from_secs(1) && is_settling(mtime, settle_delay) {
                    let _ = store.touch_seen_gen(&p_str, now);
                    continue;
                }
                batch.push(Item {
                    path: p_str,
                    parent: p
                        .parent()
                        .map(|x| x.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    name,
                    root_name: root.name.clone(),
                    is_dir: false,
                    class: class.to_string(),
                    mime: mime.to_string(),
                    size: info.len() as i64,
                    mtime,
                    date_added: now,
                    seen_gen: now,
                    ..Default::default()
                });
            }
        }
        if batch.len() >= SCAN_BATCH_SIZE {
            if let Err(e) = store.put_batch(&batch) {
                log.warn("watcher tree batch write failed", &[("err", &e)]);
                failed += 1;
            }
            batch.clear();
        }
    }
    if !batch.is_empty()
        && let Err(e) = store.put_batch(&batch)
    {
        log.warn("watcher tree batch write failed", &[("err", &e)]);
        failed += 1;
    }
    (new_dirs, failed)
}

fn add_watches_recursive(
    wh: &mut inotify::Watches,
    watches: &Arc<Mutex<WatchState>>,
    dir: &Path,
    log: &Logger,
) -> (usize, usize) {
    let mut added = 0usize;
    let mut failed = 0usize;
    let walker = WalkDir::new(dir).into_iter().filter_entry(|e| {
        if e.path() == dir {
            return true;
        }
        !e.file_name().to_string_lossy().starts_with('.')
    });
    for entry_res in walker {
        let Ok(entry) = entry_res else {
            continue;
        };
        if !entry.file_type().is_dir() {
            continue;
        }
        let p = entry.path().to_path_buf();
        {
            let st = watches.lock().unwrap_or_else(|e| e.into_inner());
            if st.by_path.contains_key(&p) {
                continue;
            }
        }
        match wh.add(&p, WATCH_MASK) {
            Ok(wd) => {
                let mut st = watches.lock().unwrap_or_else(|e| e.into_inner());
                st.by_wd.insert(wd.clone(), p.clone());
                st.by_path.insert(p, wd);
                added += 1;
            }
            Err(e) => {
                log.debug(
                    "could not watch directory",
                    &[("path", &p.display()), ("err", &e)],
                );
                failed += 1;
            }
        }
    }
    (added, failed)
}

fn remove_watched_subtree(watches: &Arc<Mutex<WatchState>>, dir: &Path) -> Vec<WatchDescriptor> {
    let mut st = watches.lock().unwrap_or_else(|e| e.into_inner());
    let gone_paths: Vec<PathBuf> = st
        .by_path
        .keys()
        .filter(|p| *p == dir || p.starts_with(dir))
        .cloned()
        .collect();
    let mut wds = Vec::with_capacity(gone_paths.len());
    for p in gone_paths {
        if let Some(wd) = st.by_path.remove(&p) {
            st.by_wd.remove(&wd);
            wds.push(wd);
        }
    }
    wds
}

fn root_for<'a>(roots: &'a [Root], path: &Path) -> Option<&'a Root> {
    roots.iter().find(|r| {
        let rp = Path::new(&r.path);
        path == rp || path.starts_with(rp)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::indexer::{CancelFlag, Indexer};
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-watch-{tag}-{hex}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    async fn wait_for(timeout: Duration, msg: &str, mut cond: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("timed out waiting for: {msg}");
    }

    #[tokio::test]
    async fn realtime_changes_and_sidecars_and_hidden() {
        let dir = temp_dir("rt");
        let movies = dir.join("movies");
        fs::create_dir_all(&movies).unwrap();
        let existing = movies.join("Existing.mp4");
        fs::write(&existing, b"data").unwrap();

        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        let roots = vec![Root {
            name: "Movies".into(),
            path: movies.to_string_lossy().into_owned(),
        }];
        let ix = Indexer::new(st.clone(), roots.clone(), Duration::ZERO, Logger::discard());
        ix.full_scan(&CancelFlag::new(false)).unwrap();

        let changes = Arc::new(AtomicUsize::new(0));
        let c2 = changes.clone();
        let w = Arc::new(Watcher::new(
            st.clone(),
            roots,
            Duration::from_millis(80),
            Logger::discard(),
            Arc::new(move || {
                c2.fetch_add(1, Ordering::Relaxed);
            }),
            Arc::new(|| {}),
        ));
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn({
            let w = w.clone();
            async move { w.run(stop_rx).await }
        });
        tokio::time::sleep(Duration::from_millis(250)).await;

        let new_file = movies.join("New Movie.mp4");
        fs::write(&new_file, b"x").unwrap();
        wait_for(Duration::from_secs(4), "New Movie.mp4 indexed", || {
            st.get(&new_file.to_string_lossy()).is_ok()
        })
        .await;

        // Hidden file and dir must be ignored.
        let hidden = movies.join(".hidden.mp4");
        let hidden_dir = movies.join(".Recycle");
        fs::create_dir_all(&hidden_dir).unwrap();
        fs::write(&hidden, b"x").unwrap();
        fs::write(hidden_dir.join("Del.mp4"), b"x").unwrap();

        // Moved-in populated directory.
        let staging = dir.join("staging");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("Feature.mp4"), b"x").unwrap();
        let moved = movies.join("Dropped");
        fs::rename(&staging, &moved).unwrap();
        let feat = moved.join("Feature.mp4");
        wait_for(Duration::from_secs(4), "moved-in Feature.mp4", || {
            st.get(&feat.to_string_lossy()).is_ok()
        })
        .await;

        // Sidecar hot-attach & remove.
        let sub = movies.join("Existing.en.srt");
        let poster = movies.join("poster.jpg");
        fs::write(&sub, b"sub").unwrap();
        fs::write(&poster, b"img").unwrap();
        wait_for(Duration::from_secs(4), "sidecars attached", || {
            st.get(&existing.to_string_lossy())
                .map(|it| {
                    it.sub_path == sub.to_string_lossy() && it.art_path == poster.to_string_lossy()
                })
                .unwrap_or(false)
        })
        .await;
        fs::remove_file(&sub).unwrap();
        fs::remove_file(&poster).unwrap();
        wait_for(Duration::from_secs(4), "sidecars removed", || {
            st.get(&existing.to_string_lossy())
                .map(|it| it.sub_path.is_empty() && it.art_path.is_empty())
                .unwrap_or(false)
        })
        .await;

        assert!(st.get(&hidden.to_string_lossy()).is_err());
        assert!(
            st.get(&hidden_dir.join("Del.mp4").to_string_lossy())
                .is_err()
        );

        // Delete file & dir.
        fs::remove_file(&new_file).unwrap();
        wait_for(Duration::from_secs(4), "deleted file gone", || {
            st.get(&new_file.to_string_lossy()).is_err()
        })
        .await;
        fs::remove_dir_all(&moved).unwrap();
        wait_for(Duration::from_secs(4), "deleted dir gone", || {
            st.get(&feat.to_string_lossy()).is_err()
        })
        .await;

        assert!(changes.load(Ordering::Relaxed) > 0);
        assert!(st.get(&existing.to_string_lossy()).is_ok());

        let _ = stop_tx.send(true);
        task.await.unwrap().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stops_settle_timers_and_releases_descendant_watches() {
        let dir = temp_dir("shutdown");
        let movies = dir.join("movies");
        let nested = movies.join("Show/Season 1");
        fs::create_dir_all(&nested).unwrap();

        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        let watches = Arc::new(Mutex::new(WatchState {
            by_path: HashMap::new(),
            by_wd: HashMap::new(),
        }));
        let timers = Arc::new(Mutex::new(TimerState {
            stopped: false,
            file_timers: HashMap::new(),
            sidecar_timers: HashMap::new(),
        }));
        let mut w = Watcher::new(
            st,
            vec![Root {
                name: "Movies".into(),
                path: movies.to_string_lossy().into_owned(),
            }],
            Duration::from_secs(10),
            Logger::discard(),
            Arc::new(|| {}),
            Arc::new(|| {}),
        );
        w.watches_override = Some(watches.clone());
        w.timers_override = Some(timers.clone());

        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(async move { w.run(stop_rx).await });
        tokio::time::sleep(Duration::from_millis(250)).await;

        assert!(watches.lock().unwrap().by_path.len() >= 3);
        fs::remove_dir_all(movies.join("Show")).unwrap();
        wait_for(
            Duration::from_secs(4),
            "descendant watches released",
            || watches.lock().unwrap().by_path.len() == 1,
        )
        .await;

        fs::write(movies.join("Pending.mp4"), b"x").unwrap();
        wait_for(Duration::from_secs(4), "settle timer armed", || {
            !timers.lock().unwrap().file_timers.is_empty()
        })
        .await;

        let _ = stop_tx.send(true);
        task.await.unwrap().unwrap();
        assert!(timers.lock().unwrap().file_timers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
