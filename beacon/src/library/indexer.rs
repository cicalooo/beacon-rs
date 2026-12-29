use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util_stub::CancelledCheck;
use walkdir::WalkDir;

use crate::config::abs_path_str;
use crate::content;
use crate::library::{Root, is_settling, mtime_unix_secs, now_unix_nanos, now_unix_secs};
use crate::logging::Logger;
use crate::meta;
use crate::store::{Item, ROOT_PARENT, Store};
use crate::thumbs;

const SCAN_BATCH_SIZE: usize = 500;

/// Minimal cancellation token using std AtomicBool (avoids pulling `tokio-util`).
mod tokio_util_stub {
    use std::sync::atomic::{AtomicBool, Ordering};
    pub trait CancelledCheck {
        fn is_cancelled(&self) -> bool;
    }
    impl CancelledCheck for AtomicBool {
        fn is_cancelled(&self) -> bool {
            self.load(Ordering::Relaxed)
        }
    }
}

pub use std::sync::atomic::AtomicBool as CancelFlag;

#[cfg(test)]
type VisitHook = Box<dyn Fn(&Path) + Send + Sync>;

pub struct Indexer {
    store: Arc<Store>,
    log: Logger,
    settle_delay: Duration,
    roots: Mutex<Vec<Root>>,
    #[cfg(test)]
    on_visit: Option<VisitHook>,
}

impl Indexer {
    pub fn new(store: Arc<Store>, roots: Vec<Root>, settle_delay: Duration, log: Logger) -> Self {
        Self {
            store,
            log,
            settle_delay,
            roots: Mutex::new(abs_roots(roots)),
            #[cfg(test)]
            on_visit: None,
        }
    }

    pub fn set_roots(&self, roots: Vec<Root>) {
        *self.roots.lock().unwrap_or_else(|e| e.into_inner()) = abs_roots(roots);
    }

    fn current_roots(&self) -> Vec<Root> {
        self.roots.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Walks every root incrementally and non-destructively, capturing sidecars per directory
    /// and skipping files still being copied.
    pub fn full_scan(&self, cancel: &CancelFlag) -> Result<(), String> {
        let start = Instant::now();
        let roots = self.current_roots();
        let mut total = 0usize;
        let mut first_err: Option<String> = None;

        for r in &roots {
            if cancel.is_cancelled() {
                return Err("scan cancelled".into());
            }
            match self.scan_root(r, cancel) {
                Ok(n) => total += n,
                Err(e) => {
                    self.log.warn(
                        "scan root failed",
                        &[("root", &r.name), ("path", &r.path), ("err", &e)],
                    );
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Ok(count) = self.store.count() {
            let ms = start.elapsed().as_millis();
            self.log.info(
                "full scan complete",
                &[
                    ("roots", &roots.len()),
                    ("visited", &total),
                    ("library_size", &count),
                    ("took_ms", &ms),
                ],
            );
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn scan_root(&self, root: &Root, cancel: &CancelFlag) -> Result<usize, String> {
        let root_path = Path::new(&root.path);
        match fs::metadata(root_path) {
            Ok(m) if m.is_dir() => {}
            _ => {
                self.log.warn(
                    "skipping root — not a directory",
                    &[("root", &root.name), ("path", &root.path)],
                );
                return Ok(0);
            }
        }

        let scan_gen = now_unix_nanos();
        let now = now_unix_secs();
        let mut count = 0usize;
        let mut write_errors = 0usize;
        let mut unreadable_dirs = 0usize;
        let mut walk_errors = false;
        let mut batch: Vec<Item> = Vec::with_capacity(SCAN_BATCH_SIZE);

        // Per-directory sidecar filename lists captured during walkdir to avoid redundant read_dir calls.
        let mut dir_files: HashMap<String, Vec<String>> = HashMap::new();
        let mut pending_media: Vec<(Item, String, String)> = Vec::new(); // (item, dir, stem)

        let flush_batch = |batch: &mut Vec<Item>, write_errors: &mut usize| {
            if batch.is_empty() {
                return;
            }
            if let Err(e) = self.store.put_batch(batch) {
                *write_errors += 1;
                self.log.warn(
                    "index batch write failed",
                    &[("root", &root.name), ("items", &batch.len()), ("err", &e)],
                );
            }
            batch.clear();
        };

        let walker = WalkDir::new(root_path).into_iter().filter_entry(|e| {
            if e.path() == root_path {
                return true;
            }
            !e.file_name().to_string_lossy().starts_with('.')
        });

        for entry_res in walker {
            let entry = match entry_res {
                Ok(e) => e,
                Err(e) => {
                    walk_errors = true;
                    if e.path().map(|p| p.is_dir()).unwrap_or(true) {
                        unreadable_dirs += 1;
                    }
                    continue;
                }
            };
            let path = entry.path();
            #[cfg(test)]
            if let Some(cb) = &self.on_visit {
                cb(path);
            }
            if cancel.is_cancelled() {
                break;
            }

            let file_type = entry.file_type();
            if file_type.is_dir() {
                let Ok(info) = entry.metadata() else {
                    unreadable_dirs += 1;
                    continue;
                };
                let p_str = path.to_string_lossy().into_owned();
                let (parent, name) = if path == root_path {
                    (ROOT_PARENT.to_string(), root.name.clone())
                } else {
                    (
                        path.parent()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| ROOT_PARENT.to_string()),
                        entry.file_name().to_string_lossy().into_owned(),
                    )
                };
                batch.push(Item {
                    path: p_str,
                    parent,
                    name,
                    root_name: root.name.clone(),
                    is_dir: true,
                    mtime: mtime_unix_secs(&info),
                    date_added: now,
                    seen_gen: scan_gen,
                    ..Default::default()
                });
                count += 1;
                if batch.len() >= SCAN_BATCH_SIZE {
                    flush_batch(&mut batch, &mut write_errors);
                }
                continue;
            }

            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let dir_str = path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();

            // Capture sidecar names during the walk (subtitles and posters).
            if meta::is_subtitle_path(path) || thumbs::is_poster_candidate(path) {
                dir_files
                    .entry(dir_str.clone())
                    .or_default()
                    .push(name.clone());
            }

            let Some((class, mime)) = content::classify(&name) else {
                continue;
            };
            let Ok(info) = entry.metadata() else {
                continue;
            };
            let mtime = mtime_unix_secs(&info);
            let p_str = path.to_string_lossy().into_owned();

            // Skip files still being copied; if already indexed, keep seen_gen fresh so it isn't pruned.
            if is_settling(mtime, self.settle_delay) {
                if self.store.touch_seen_gen(&p_str, scan_gen).unwrap_or(false) {
                    count += 1;
                }
                continue;
            }

            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| name.clone());
            pending_media.push((
                Item {
                    path: p_str,
                    parent: dir_str.clone(),
                    name,
                    root_name: root.name.clone(),
                    is_dir: false,
                    class: class.to_string(),
                    mime: mime.to_string(),
                    size: info.len() as i64,
                    mtime,
                    date_added: now,
                    seen_gen: scan_gen,
                    ..Default::default()
                },
                dir_str,
                stem,
            ));
            count += 1;
        }

        // Attach sidecars captured during the walk in O(1) directory lookups (no extra read_dir).
        for (mut item, dir_str, stem) in pending_media {
            if let Some(files) = dir_files.get(&dir_str) {
                let dir_path = Path::new(&dir_str);
                let item_path = Path::new(&item.path);
                if item.class.contains("videoItem")
                    && let Some((sub, _)) = meta::find_subtitle_in_entries(dir_path, &stem, files)
                {
                    item.sub_path = sub;
                }
                if !item.class.contains("imageItem")
                    && let Some(art) =
                        thumbs::find_poster_in_entries(dir_path, item_path, &stem, files)
                {
                    item.art_path = art;
                }
            }
            batch.push(item);
            if batch.len() >= SCAN_BATCH_SIZE {
                flush_batch(&mut batch, &mut write_errors);
            }
        }
        flush_batch(&mut batch, &mut write_errors);

        if walk_errors {
            self.log.warn(
                "scan incomplete — skipping prune to avoid deleting live entries",
                &[("root", &root.name), ("indexed", &count)],
            );
        } else if cancel.is_cancelled() {
            self.log.warn(
                "scan cancelled — skipping prune to avoid deleting live entries",
                &[("root", &root.name), ("indexed", &count)],
            );
        } else if unreadable_dirs > 0 {
            self.log.warn(
                "some directories were unreadable — skipping prune to avoid deleting live entries",
                &[
                    ("root", &root.name),
                    ("indexed", &count),
                    ("unreadable_dirs", &unreadable_dirs),
                ],
            );
        } else if write_errors > 0 {
            self.log.warn(
                "index writes failed — skipping prune to avoid deleting live entries",
                &[
                    ("root", &root.name),
                    ("indexed", &count),
                    ("write_errors", &write_errors),
                ],
            );
        } else {
            match self.store.delete_stale(&root.name, scan_gen) {
                Ok(deleted) => self.log.info(
                    "scanned root",
                    &[
                        ("root", &root.name),
                        ("indexed", &count),
                        ("pruned", &deleted),
                    ],
                ),
                Err(e) => self
                    .log
                    .warn("prune stale failed", &[("root", &root.name), ("err", &e)]),
            }
        }
        Ok(count)
    }
}

fn abs_roots(roots: Vec<Root>) -> Vec<Root> {
    roots
        .into_iter()
        .map(|mut r| {
            r.path = abs_path_str(&r.path);
            r
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::{self, Page};
    use crate::library::backend::Backend;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-ix-{tag}-{hex}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn setup() -> (PathBuf, Arc<Store>, Indexer, Backend, String) {
        let dir = temp_dir("lib");
        let movies = dir.join("movies");
        fs::create_dir_all(movies.join("Action")).unwrap();
        fs::write(movies.join("Top.mp4"), b"data").unwrap();
        fs::write(movies.join("Top.srt"), b"sub").unwrap();
        fs::write(movies.join("poster.jpg"), b"img").unwrap();
        fs::write(movies.join("notes.txt"), b"txt").unwrap();
        fs::write(movies.join("Action/Boom.mkv"), b"data").unwrap();

        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        let movies_str = movies.to_string_lossy().into_owned();
        let roots = vec![Root {
            name: "Movies".into(),
            path: movies_str.clone(),
        }];
        let ix = Indexer::new(st.clone(), roots, Duration::ZERO, Logger::discard());
        let be = Backend::new(st.clone(), None);
        ix.full_scan(&CancelFlag::new(false)).unwrap();
        (dir, st, ix, be, movies_str)
    }

    #[test]
    fn browse_from_index_and_sidecar_capture() {
        let (dir, st, _, be, movies) = setup();
        let (root_kids, _) = be
            .children(
                content::ROOT_ID,
                Page {
                    offset: 0,
                    limit: 0,
                    desc: false,
                },
            )
            .unwrap();
        assert_eq!(root_kids.len(), 1);
        assert_eq!(root_kids[0].title, "Movies");
        assert_eq!(root_kids[0].child_count, 3); // Action, poster.jpg, Top.mp4

        let (kids, _) = be
            .children(
                &root_kids[0].id,
                Page {
                    offset: 0,
                    limit: 0,
                    desc: false,
                },
            )
            .unwrap();
        assert_eq!(kids[0].title, "Action");
        let top = st.get(&format!("{movies}/Top.mp4")).unwrap();
        assert!(
            top.sub_path.ends_with("Top.srt"),
            "FullScan must capture subtitle sidecar"
        );
        assert!(
            top.art_path.ends_with("poster.jpg"),
            "FullScan must capture poster sidecar"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_path_resolves_indexed_only() {
        let (dir, st, _, be, movies) = setup();
        let top = st.get(&format!("{movies}/Top.mp4")).unwrap();
        assert_eq!(
            be.file_path(&content::encode_id(&top.path)).unwrap(),
            top.path
        );
        let forged = content::encode_id(&format!("{movies}/../escape.mp4"));
        assert!(be.file_path(&forged).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescan_is_non_destructive_and_prunes() {
        let (dir, st, ix, _, movies) = setup();
        let boom_path = format!("{movies}/Action/Boom.mkv");
        let before = st.get(&boom_path).unwrap();
        fs::remove_file(format!("{movies}/Top.mp4")).unwrap();
        fs::write(format!("{movies}/New.mp4"), b"data").unwrap();
        ix.full_scan(&CancelFlag::new(false)).unwrap();
        assert!(st.get(&format!("{movies}/Top.mp4")).is_err());
        assert!(st.get(&format!("{movies}/New.mp4")).is_ok());
        assert_eq!(st.get(&boom_path).unwrap().date_added, before.date_added);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_cancelled_mid_walk_does_not_prune() {
        let (dir, st, mut ix, _, _) = setup();
        let before = st.count().unwrap();
        let cancel = Arc::new(CancelFlag::new(false));
        let visited = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = cancel.clone();
        let v2 = visited.clone();
        ix.on_visit = Some(Box::new(move |_| {
            if v2.fetch_add(1, Ordering::Relaxed) + 1 == 2 {
                c2.store(true, Ordering::Relaxed);
            }
        }));
        let _ = ix.full_scan(&cancel);
        assert!(visited.load(Ordering::Relaxed) >= 2);
        assert_eq!(st.count().unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_dir_does_not_prune() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (dir, st, ix, _, movies) = setup();
        let before = st.count().unwrap();
        let action = Path::new(&movies).join("Action");
        fs::set_permissions(&action, fs::Permissions::from_mode(0o000)).unwrap();
        let _ = ix.full_scan(&CancelFlag::new(false));
        fs::set_permissions(&action, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(st.count().unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_settling_files_and_keeps_existing_indexed_row() {
        let dir = temp_dir("settle");
        let movies = dir.join("movies");
        fs::create_dir_all(&movies).unwrap();
        let copying = movies.join("Copying.mp4");
        fs::write(&copying, b"partial").unwrap();

        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        let ix = Indexer::new(
            st.clone(),
            vec![Root {
                name: "Movies".into(),
                path: movies.to_string_lossy().into_owned(),
            }],
            Duration::from_secs(10),
            Logger::discard(),
        );
        ix.full_scan(&CancelFlag::new(false)).unwrap();
        assert!(
            st.get(&copying.to_string_lossy()).is_err(),
            "brand-new settling file must be skipped"
        );

        // Pre-insert row to simulate an existing file being overwritten; must NOT be pruned.
        st.put(&Item {
            path: copying.to_string_lossy().into_owned(),
            parent: movies.to_string_lossy().into_owned(),
            name: "Copying.mp4".into(),
            root_name: "Movies".into(),
            size: 999,
            mtime: 100,
            ..Default::default()
        })
        .unwrap();
        ix.full_scan(&CancelFlag::new(false)).unwrap();
        let kept = st
            .get(&copying.to_string_lossy())
            .expect("existing settling file must not be pruned");
        assert_eq!(
            kept.size, 999,
            "existing row size must not update while settling"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
