use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::{Notify, Semaphore, watch};

use crate::library::{is_settling, mtime_unix_secs};
use crate::logging::Logger;
use crate::meta::{self, Prober};
use crate::store::{Item, Metadata, ProbeState, Store};
use crate::thumbs;

const ENRICH_BATCH: i64 = 64;
const ENRICH_POLL: Duration = Duration::from_secs(5);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);

pub struct Enricher {
    store: Arc<Store>,
    prober: Prober,
    workers: usize,
    settle_delay: Duration,
    log: Logger,
    on_update: Arc<dyn Fn() + Send + Sync>,
    kick: Notify,
}

impl Enricher {
    pub fn new(
        store: Arc<Store>,
        prober: Prober,
        workers: usize,
        settle_delay: Duration,
        log: Logger,
        on_update: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            store,
            prober,
            workers: workers.max(1),
            settle_delay,
            log,
            on_update,
            kick: Notify::new(),
        }
    }

    pub fn kick(&self) {
        self.kick.notify_one();
    }

    pub async fn run(&self, mut stop_rx: watch::Receiver<bool>) {
        if let Some(p) = self.prober.path() {
            self.log.info(
                "metadata enricher active",
                &[("ffprobe", &p.display()), ("workers", &self.workers)],
            );
        } else {
            self.log.warn(
                "ffprobe not found — durations/resolutions will be blank; \
                 sidecar subtitles still work. Set [meta] ffprobe_path or place ffprobe next to beacon",
                &[],
            );
        }

        let mut backoff = BACKOFF_MIN;
        loop {
            if *stop_rx.borrow() {
                return;
            }
            let (done, pending) = self.process_batch(&stop_rx).await;
            if *stop_rx.borrow() {
                return;
            }
            if done > 0 {
                (self.on_update)();
                backoff = BACKOFF_MIN;
                continue;
            }
            let wait = if pending > 0 {
                let w = backoff;
                self.log.warn(
                    "enrichment made no progress — backing off",
                    &[("pending", &pending), ("retry_in_s", &w.as_secs())],
                );
                backoff = (backoff * 2).min(BACKOFF_MAX);
                w
            } else {
                ENRICH_POLL
            };
            tokio::select! {
                _ = stop_rx.changed() => if *stop_rx.borrow() { return; },
                _ = self.kick.notified() => { backoff = BACKOFF_MIN; }
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    pub async fn process_batch(&self, stop_rx: &watch::Receiver<bool>) -> (usize, usize) {
        let items = match self.store.items_needing_metadata(ENRICH_BATCH) {
            Ok(v) => v,
            Err(e) => {
                self.log.warn("enricher query failed", &[("err", &e)]);
                return (0, 0);
            }
        };
        if items.is_empty() {
            return (0, 0);
        }

        let total = items.len();
        let ok = Arc::new(AtomicUsize::new(0));
        let sem = Arc::new(Semaphore::new(self.workers));
        let mut handles = Vec::with_capacity(total);

        for it in items {
            if *stop_rx.borrow() {
                break;
            }
            let permit = match sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            let store = self.store.clone();
            let prober = self.prober.clone();
            let log = self.log.clone();
            let ok = ok.clone();
            let stop = stop_rx.clone();
            let settle_delay = self.settle_delay;
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                if enrich_one(&store, &prober, settle_delay, &log, &stop, it).await {
                    ok.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        for h in handles {
            let _ = h.await;
        }
        (ok.load(Ordering::Relaxed), total)
    }
}

async fn enrich_one(
    store: &Store,
    prober: &Prober,
    settle_delay: Duration,
    log: &Logger,
    stop_rx: &watch::Receiver<bool>,
    it: Item,
) -> bool {
    let path = Path::new(&it.path);
    // Skip files still being copied; leave them ProbePending rather than marking ProbeFailed.
    if let Ok(meta) = fs::metadata(path)
        && is_settling(mtime_unix_secs(&meta), settle_delay)
    {
        return false;
    }

    let mut duration = String::new();
    let mut resolution = String::new();
    let mut sub_path = String::new();
    let mut art_path = String::new();
    let mut has_cover = false;
    let mut state = ProbeState::Done;

    if it.class.contains("imageItem") {
        // Header-only dimension decode for JPEG/PNG/GIF/BMP/WebP in-process.
        if let Some(res) = probe_image_dimensions(path) {
            resolution = res;
        } else if prober.available() {
            match prober.probe(path).await {
                Ok(info) => resolution = info.resolution(),
                Err(e) => {
                    if *stop_rx.borrow() {
                        return false;
                    }
                    log.debug("probe failed", &[("path", &it.path), ("err", &e)]);
                    state = ProbeState::Failed;
                }
            }
        } else {
            state = ProbeState::Failed;
        }
    } else if it.class.contains("audioItem") {
        if prober.available() {
            match prober.probe(path).await {
                Ok(info) => {
                    duration = info.duration_hms();
                    has_cover = info.has_cover;
                }
                Err(e) => {
                    if *stop_rx.borrow() {
                        return false;
                    }
                    log.debug("probe failed", &[("path", &it.path), ("err", &e)]);
                    state = ProbeState::Failed;
                }
            }
        } else {
            state = ProbeState::Failed;
        }
        art_path = if !it.art_path.is_empty() && Path::new(&it.art_path).is_file() {
            it.art_path.clone()
        } else {
            thumbs::find_poster(path).unwrap_or_default()
        };
    } else {
        if prober.available() {
            match prober.probe(path).await {
                Ok(info) => {
                    duration = info.duration_hms();
                    resolution = info.resolution();
                }
                Err(e) => {
                    if *stop_rx.borrow() {
                        return false;
                    }
                    log.debug("probe failed", &[("path", &it.path), ("err", &e)]);
                    state = ProbeState::Failed;
                }
            }
        } else {
            state = ProbeState::Failed;
        }
        sub_path = if !it.sub_path.is_empty() && Path::new(&it.sub_path).is_file() {
            it.sub_path.clone()
        } else {
            meta::find_subtitle(path)
                .map(|(p, _)| p)
                .unwrap_or_default()
        };
        art_path = if !it.art_path.is_empty() && Path::new(&it.art_path).is_file() {
            it.art_path.clone()
        } else {
            thumbs::find_poster(path).unwrap_or_default()
        };
    }

    let md = Metadata {
        duration,
        resolution,
        sub_path: sub_path.clone(),
        art_path,
        has_cover,
        state,
    };
    if let Err(e) = store.update_metadata(&it.path, &md) {
        log.warn("update metadata failed", &[("path", &it.path), ("err", &e)]);
        return false;
    }
    if !sub_path.is_empty() {
        log.debug(
            "found subtitle",
            &[("media", &it.path), ("subtitle", &sub_path)],
        );
    }
    true
}

fn probe_image_dimensions(path: &Path) -> Option<String> {
    let dim = imagesize::size(path).ok()?;
    if dim.width > 0 && dim.height > 0 {
        Some(format!("{}x{}", dim.width, dim.height))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content;
    use crate::library::Root;
    use crate::library::backend::Backend;
    use crate::library::indexer::{CancelFlag, Indexer};
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-enr-{tag}-{hex}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_tiny_png(path: &Path, w: u32, h: u32) {
        // Minimal valid PNG header (imagesize reads IHDR directly without decoding pixels).
        let mut buf = Vec::new();
        buf.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG sig
        buf.extend_from_slice(&13u32.to_be_bytes());
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&w.to_be_bytes());
        buf.extend_from_slice(&h.to_be_bytes());
        buf.extend_from_slice(&[8, 6, 0, 0, 0]);
        buf.extend_from_slice(&0u32.to_be_bytes()); // dummy CRC
        fs::write(path, buf).unwrap();
    }

    #[tokio::test]
    async fn detects_subtitles_and_retries_missing_ffprobe() {
        let dir = temp_dir("sub");
        let movies = dir.join("movies");
        fs::create_dir_all(&movies).unwrap();
        let film = movies.join("Film.mp4");
        let nosubs = movies.join("NoSubs.mp4");
        fs::write(&film, b"x").unwrap();
        fs::write(movies.join("Film.srt"), b"sub").unwrap();
        fs::write(&nosubs, b"x").unwrap();

        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        let ix = Indexer::new(
            st.clone(),
            vec![Root {
                name: "Movies".into(),
                path: movies.to_string_lossy().into_owned(),
            }],
            Duration::ZERO,
            Logger::discard(),
        );
        ix.full_scan(&CancelFlag::new(false)).unwrap();

        let (_tx, rx) = watch::channel(false);
        let enr = Enricher::new(
            st.clone(),
            Prober::unavailable(),
            2,
            Duration::ZERO,
            Logger::discard(),
            Arc::new(|| {}),
        );
        let (done, _) = enr.process_batch(&rx).await;
        assert_eq!(done, 2);

        let film_row = st.get(&film.to_string_lossy()).unwrap();
        assert!(!film_row.sub_path.is_empty());
        assert_eq!(film_row.probed, ProbeState::Failed);
        assert!(st.items_needing_metadata(10).unwrap().is_empty());

        let be = Backend::new(st.clone(), None);
        let obj = be.object(&content::encode_id(&film_row.path)).unwrap();
        assert_eq!(obj.subtitle_kind, "srt");
        let (sp, kind) = be.subtitle_path(&obj.subtitle_id).unwrap();
        assert!(sp.ends_with("Film.srt"));
        assert_eq!(kind, "srt");

        let ns = be
            .object(&content::encode_id(&nosubs.to_string_lossy()))
            .unwrap();
        assert!(ns.subtitle_id.is_empty());

        assert_eq!(st.reset_failed_probes().unwrap(), 2);
        assert_eq!(st.items_needing_metadata(10).unwrap().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn images_in_process_and_audio_skips_subtitles() {
        let dir = temp_dir("img");
        let media = dir.join("media");
        fs::create_dir_all(&media).unwrap();
        let photo = media.join("Photo.png");
        write_tiny_png(&photo, 120, 80);
        let track = media.join("Track.mp3");
        fs::write(&track, b"mp3").unwrap();
        fs::write(media.join("Track.srt"), b"sub").unwrap();

        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        let ix = Indexer::new(
            st.clone(),
            vec![Root {
                name: "Media".into(),
                path: media.to_string_lossy().into_owned(),
            }],
            Duration::ZERO,
            Logger::discard(),
        );
        ix.full_scan(&CancelFlag::new(false)).unwrap();

        let (_tx, rx) = watch::channel(false);
        let enr = Enricher::new(
            st.clone(),
            Prober::unavailable(),
            2,
            Duration::ZERO,
            Logger::discard(),
            Arc::new(|| {}),
        );
        assert_eq!(enr.process_batch(&rx).await.0, 2);

        let pr = st.get(&photo.to_string_lossy()).unwrap();
        assert_eq!(pr.resolution, "120x80");
        assert_eq!(pr.probed, ProbeState::Done);
        assert!(pr.sub_path.is_empty());
        assert!(pr.art_path.is_empty());

        let tr = st.get(&track.to_string_lossy()).unwrap();
        assert!(tr.sub_path.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn skips_settling_file_without_marking_failed() {
        let dir = temp_dir("settle");
        let movies = dir.join("movies");
        fs::create_dir_all(&movies).unwrap();
        let f = movies.join("Active.mp4");
        fs::write(&f, b"copying").unwrap();

        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        st.put(&Item {
            path: f.to_string_lossy().into_owned(),
            parent: movies.to_string_lossy().into_owned(),
            name: "Active.mp4".into(),
            root_name: "Movies".into(),
            class: "object.item.videoItem".into(),
            ..Default::default()
        })
        .unwrap();

        let (_tx, rx) = watch::channel(false);
        let enr = Enricher::new(
            st.clone(),
            Prober::unavailable(),
            2,
            Duration::from_secs(10),
            Logger::discard(),
            Arc::new(|| {}),
        );
        let (done, pending) = enr.process_batch(&rx).await;
        assert_eq!((done, pending), (0, 1));
        assert_eq!(
            st.get(&f.to_string_lossy()).unwrap().probed,
            ProbeState::Pending
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
