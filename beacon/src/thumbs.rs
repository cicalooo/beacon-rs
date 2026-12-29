use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use sha1::{Digest, Sha1};
use tokio::process::Command;
use tokio::sync::{Notify, Semaphore, watch};

use crate::logging::Logger;
use crate::sandbox::lower_child_priority;

const FAIL_TTL: Duration = Duration::from_secs(30 * 60);
const STDERR_CAP: usize = 4096;
const POSTER_NAMES: &[&str] = &[
    "poster.jpg",
    "poster.png",
    "folder.jpg",
    "folder.png",
    "cover.jpg",
    "cover.png",
];

#[derive(Debug, Clone)]
pub enum ThumbError {
    Unavailable,
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for ThumbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("thumbs: ffmpeg not available"),
            Self::Cancelled => f.write_str("thumbs: cancelled"),
            Self::Failed(s) => f.write_str(s),
        }
    }
}

struct InflightJob {
    result: Mutex<Option<Result<PathBuf, ThumbError>>>,
    done: Notify,
    waiters: Mutex<usize>,
    cancel_tx: watch::Sender<bool>,
}

struct State {
    inflight: HashMap<PathBuf, Arc<InflightJob>>,
    failed: HashMap<PathBuf, Instant>,
}

pub struct Thumbnailer {
    ffmpeg: Option<PathBuf>,
    cache_dir: PathBuf,
    width: i32,
    /// Dedicated 1-permit semaphore so at most ONE ffmpeg job hits the disks at a time.
    sem: Arc<Semaphore>,
    log: Logger,
    state: Arc<Mutex<State>>,
}

impl Thumbnailer {
    pub fn new(ffmpeg: Option<PathBuf>, cache_dir: PathBuf, width: i32, log: Logger) -> Self {
        let width = if width <= 0 { 320 } else { width };
        let _ = std::fs::create_dir_all(&cache_dir);
        Self {
            ffmpeg,
            cache_dir,
            width,
            sem: Arc::new(Semaphore::new(1)),
            log,
            state: Arc::new(Mutex::new(State {
                inflight: HashMap::new(),
                failed: HashMap::new(),
            })),
        }
    }

    pub fn available(&self) -> bool {
        self.ffmpeg.is_some()
    }

    pub fn ffmpeg_path(&self) -> Option<&Path> {
        self.ffmpeg.as_deref()
    }

    /// Deterministic cache key matching Go Beacon: `hex(sha1(src)) + "_" + mtime + ".jpg"`.
    pub fn cache_path(&self, src: &str, mtime: i64) -> PathBuf {
        let digest = Sha1::digest(src.as_bytes());
        let mut name = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(name, "{b:02x}");
        }
        name.push('_');
        name.push_str(&mtime.to_string());
        name.push_str(".jpg");
        self.cache_dir.join(name)
    }

    pub async fn frame(
        &self,
        media_path: &str,
        mtime: i64,
        seek_secs: i32,
    ) -> Result<PathBuf, ThumbError> {
        let ffmpeg = self.ffmpeg.clone().ok_or(ThumbError::Unavailable)?;
        let seek = if seek_secs <= 0 { 5 } else { seek_secs };
        let out = self.cache_path(media_path, mtime);
        let cache_dir = self.cache_dir.clone();
        let width = self.width;
        let log = self.log.clone();
        let media = media_path.to_string();

        self.generate(out, move |mut cancel_rx, dst| async move {
            let first = run_frame(
                &ffmpeg,
                &cache_dir,
                Path::new(&media),
                seek,
                width,
                &dst,
                &mut cancel_rx,
            )
            .await;
            match first {
                Ok(()) => Ok(()),
                Err(ThumbError::Cancelled) => Err(ThumbError::Cancelled),
                Err(first_err) => {
                    // Retry from 0s in case `seek` jumped past a short clip's end.
                    let second = run_frame(
                        &ffmpeg,
                        &cache_dir,
                        Path::new(&media),
                        0,
                        width,
                        &dst,
                        &mut cancel_rx,
                    )
                    .await;
                    if let Err(ref e2) = second
                        && !matches!(e2, ThumbError::Cancelled)
                    {
                        log.warn(
                            "thumbnail generation failed",
                            &[
                                ("path", &media),
                                ("seek", &seek),
                                ("err", &first_err),
                                ("retry_err", e2),
                            ],
                        );
                    }
                    second
                }
            }
        })
        .await
    }

    pub async fn cover(&self, media_path: &str, mtime: i64) -> Result<PathBuf, ThumbError> {
        let ffmpeg = self.ffmpeg.clone().ok_or(ThumbError::Unavailable)?;
        let out = self.cache_path(media_path, mtime);
        let cache_dir = self.cache_dir.clone();
        let width = self.width;
        let log = self.log.clone();
        let media = media_path.to_string();

        self.generate(out, move |mut cancel_rx, dst| async move {
            let args = vec![
                "-hide_banner".to_string(),
                "-loglevel".to_string(),
                "error".to_string(),
                "-nostdin".to_string(),
                "-y".to_string(),
                "-hwaccel".to_string(),
                "none".to_string(),
                "-threads".to_string(),
                "1".to_string(),
                "-i".to_string(),
                media.clone(),
                "-an".to_string(),
                "-vframes".to_string(),
                "1".to_string(),
                "-vf".to_string(),
                format!("scale={width}:-2"),
            ];
            let res = run_to_temp(
                &ffmpeg,
                &cache_dir,
                &args,
                &dst,
                Duration::from_secs(30),
                &mut cancel_rx,
            )
            .await;
            if let Err(ref e) = res
                && !matches!(e, ThumbError::Cancelled)
            {
                log.warn("cover extraction failed", &[("path", &media), ("err", e)]);
            }
            res
        })
        .await
    }

    async fn generate<F, Fut>(&self, out: PathBuf, run: F) -> Result<PathBuf, ThumbError>
    where
        F: FnOnce(watch::Receiver<bool>, PathBuf) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), ThumbError>> + Send + 'static,
    {
        if is_file(&out) {
            return Ok(out);
        }

        let job = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(at) = st.failed.get(&out).copied() {
                if at.elapsed() < FAIL_TTL {
                    return Err(ThumbError::Failed(format!(
                        "thumbs: generation previously failed for {}",
                        out.file_name().and_then(|s| s.to_str()).unwrap_or("")
                    )));
                }
                st.failed.remove(&out);
            }
            if let Some(existing) = st.inflight.get(&out).cloned() {
                *existing.waiters.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                existing
            } else {
                let (cancel_tx, cancel_rx) = watch::channel(false);
                let job = Arc::new(InflightJob {
                    result: Mutex::new(None),
                    done: Notify::new(),
                    waiters: Mutex::new(1),
                    cancel_tx,
                });
                st.inflight.insert(out.clone(), job.clone());

                let sem = self.sem.clone();
                let state = self.state.clone();
                let job_bg = job.clone();
                let out_bg = out.clone();
                tokio::spawn(async move {
                    let res = produce(sem, out_bg.clone(), cancel_rx, run).await;
                    let cancelled = matches!(res, Err(ThumbError::Cancelled));
                    let failed = res.is_err() && !cancelled;
                    *job_bg.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                    job_bg.done.notify_waiters();

                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.inflight.remove(&out_bg);
                    if failed {
                        st.failed.insert(out_bg, Instant::now());
                    }
                });
                job
            }
        };

        // Guard decrements waiter count on caller cancellation (future drop).
        struct WaiterGuard {
            job: Arc<InflightJob>,
            finished: bool,
        }
        impl Drop for WaiterGuard {
            fn drop(&mut self) {
                if !self.finished {
                    let mut w = self.job.waiters.lock().unwrap_or_else(|e| e.into_inner());
                    *w = w.saturating_sub(1);
                    if *w == 0 {
                        let _ = self.job.cancel_tx.send(true);
                    }
                }
            }
        }

        let mut guard = WaiterGuard {
            job: job.clone(),
            finished: false,
        };
        loop {
            let notified = job.done.notified();
            if let Some(res) = job.result.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                guard.finished = true;
                return res;
            }
            notified.await;
        }
    }

    /// Removes expired negative-cache entries, orphaned `.tmp-*` files, stale entries, and trims to `max_bytes`.
    pub fn sweep(&self, max_age: Duration, max_bytes: u64) -> (usize, u64) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.failed.retain(|_, at| at.elapsed() < FAIL_TTL);
        }

        let Ok(entries) = std::fs::read_dir(&self.cache_dir) else {
            return (0, 0);
        };
        let now = SystemTime::now();
        let mut kept: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
        let mut total: u64 = 0;
        let mut removed = 0usize;
        let mut freed = 0u64;

        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else {
                continue;
            };
            if meta.is_dir() {
                continue;
            }
            let p = e.path();
            let mod_time = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let age = now.duration_since(mod_time).unwrap_or(Duration::ZERO);
            let is_stale_tmp = e
                .file_name()
                .to_str()
                .map(|n| n.starts_with(".tmp-"))
                .unwrap_or(false)
                && age > Duration::from_secs(3600);
            let too_old = !max_age.is_zero() && age > max_age;

            if is_stale_tmp || too_old {
                if std::fs::remove_file(&p).is_ok() {
                    removed += 1;
                    freed += meta.len();
                }
                continue;
            }
            total += meta.len();
            kept.push((p, mod_time, meta.len()));
        }

        if max_bytes == 0 || total <= max_bytes {
            return (removed, freed);
        }
        kept.sort_by_key(|(_, mt, _)| *mt);
        for (p, _, size) in kept {
            if total <= max_bytes {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                removed += 1;
                freed += size;
                total -= size;
            }
        }
        (removed, freed)
    }
}

async fn produce<F, Fut>(
    sem: Arc<Semaphore>,
    out: PathBuf,
    mut cancel_rx: watch::Receiver<bool>,
    run: F,
) -> Result<PathBuf, ThumbError>
where
    F: FnOnce(watch::Receiver<bool>, PathBuf) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), ThumbError>> + Send + 'static,
{
    let _permit = tokio::select! {
        p = sem.acquire_owned() => p.map_err(|_| ThumbError::Cancelled)?,
        _ = wait_cancelled(&mut cancel_rx) => return Err(ThumbError::Cancelled),
    };
    if is_file(&out) {
        return Ok(out);
    }
    match run(cancel_rx, out.clone()).await {
        Ok(()) => Ok(out),
        Err(e) => {
            let _ = std::fs::remove_file(&out);
            Err(e)
        }
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn build_frame_args(src: &Path, seek_secs: i32, width: i32) -> Vec<String> {
    // Explicit `-hwaccel none` forces software decoding on Realtek/ASUSTOR NAS hardware.
    vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-nostdin".to_string(),
        "-y".to_string(),
        "-hwaccel".to_string(),
        "none".to_string(),
        "-threads".to_string(),
        "1".to_string(),
        "-ss".to_string(),
        seek_secs.to_string(),
        "-i".to_string(),
        src.to_string_lossy().into_owned(),
        "-frames:v".to_string(),
        "1".to_string(),
        "-vf".to_string(),
        format!("scale={width}:-2"),
        "-q:v".to_string(),
        "4".to_string(),
    ]
}

async fn run_frame(
    ffmpeg: &Path,
    cache_dir: &Path,
    src: &Path,
    seek_secs: i32,
    width: i32,
    out: &Path,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), ThumbError> {
    let args = build_frame_args(src, seek_secs, width);
    run_to_temp(
        ffmpeg,
        cache_dir,
        &args,
        out,
        Duration::from_secs(60),
        cancel_rx,
    )
    .await
}

async fn run_to_temp(
    ffmpeg: &Path,
    cache_dir: &Path,
    args: &[String],
    out: &Path,
    timeout: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), ThumbError> {
    let mut r = [0u8; 6];
    let _ = getrandom::fill(&mut r);
    let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
    let ext = out.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
    let tmp = cache_dir.join(format!(".tmp-{hex}.{ext}"));

    struct TmpGuard(PathBuf);
    impl Drop for TmpGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _guard = TmpGuard(tmp.clone());

    let mut cmd = Command::new(ffmpeg);
    cmd.args(args)
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    unsafe {
        cmd.pre_exec(|| {
            lower_child_priority();
            Ok(())
        });
    }

    let output = tokio::select! {
        res = tokio::time::timeout(timeout, cmd.output()) => {
            res.map_err(|_| ThumbError::Failed(format!("ffmpeg timed out after {}s", timeout.as_secs())))?
               .map_err(|e| ThumbError::Failed(format!("ffmpeg spawn failed: {e}")))?
        }
        _ = wait_cancelled(cancel_rx) => return Err(ThumbError::Cancelled),
    };

    if !output.status.success() {
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        let stderr = tail_utf8(&output.stderr, STDERR_CAP);
        return Err(ThumbError::Failed(format!(
            "ffmpeg exited {code}: {stderr}"
        )));
    }
    let meta = std::fs::metadata(&tmp)
        .map_err(|_| ThumbError::Failed("ffmpeg produced no output".to_string()))?;
    if meta.len() == 0 {
        return Err(ThumbError::Failed(
            "ffmpeg produced empty output".to_string(),
        ));
    }
    std::fs::rename(&tmp, out).map_err(|e| ThumbError::Failed(format!("rename thumb: {e}")))?;
    Ok(())
}

fn tail_utf8(bytes: &[u8], cap: usize) -> String {
    let slice = if bytes.len() > cap {
        &bytes[bytes.len() - cap..]
    } else {
        bytes
    };
    String::from_utf8_lossy(slice).trim().replace('\n', " | ")
}

pub fn is_poster_candidate(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png")
}

/// Finds a same-basename poster (`Movie.jpg`) or directory poster (`poster.jpg` etc.), never self-matching.
pub fn find_poster(media_path: &Path) -> Option<String> {
    let dir = media_path.parent()?;
    let stem = media_path.file_stem()?.to_str()?;
    for ext in [".jpg", ".jpeg", ".png"] {
        let cand = dir.join(format!("{stem}{ext}"));
        if cand != media_path && is_file(&cand) {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| !t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    find_poster_in_entries(dir, media_path, stem, &names)
}

pub fn find_poster_in_entries(
    dir: &Path,
    media_path: &Path,
    stem: &str,
    file_names: &[String],
) -> Option<String> {
    for ext in [".jpg", ".jpeg", ".png"] {
        let want = format!("{stem}{ext}");
        if let Some(found) = file_names.iter().find(|n| n.as_str() == want) {
            let cand = dir.join(found);
            if cand != media_path {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    for name in file_names {
        let cand = dir.join(name);
        if cand == media_path {
            continue;
        }
        let low = name.to_ascii_lowercase();
        if POSTER_NAMES.contains(&low.as_str()) {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

fn is_file(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-thumbs-{tag}-{hex}"));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn find_poster_matches_and_never_self_matches() {
        let d = temp_dir("poster");
        std::fs::write(d.join("Movie.mp4"), b"x").unwrap();
        std::fs::write(d.join("Movie.jpg"), b"x").unwrap();
        assert!(
            find_poster(&d.join("Movie.mp4"))
                .unwrap()
                .ends_with("Movie.jpg")
        );

        let d2 = temp_dir("poster2");
        std::fs::write(d2.join("Movie.mkv"), b"x").unwrap();
        std::fs::write(d2.join("poster.jpg"), b"x").unwrap();
        assert!(
            find_poster(&d2.join("Movie.mkv"))
                .unwrap()
                .ends_with("poster.jpg")
        );
        assert!(find_poster(&d2.join("poster.jpg")).is_none());

        let d3 = temp_dir("poster3");
        std::fs::write(d3.join("Photo.jpg"), b"x").unwrap();
        assert!(find_poster(&d3.join("Photo.jpg")).is_none());
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&d2);
        let _ = std::fs::remove_dir_all(&d3);
    }

    #[test]
    fn frame_args_force_software_decoder() {
        let args = build_frame_args(Path::new("/m/a.mp4"), 5, 320);
        assert!(args.contains(&"-hide_banner".to_string()));
        let ll = args
            .iter()
            .position(|a| a == "-loglevel")
            .expect("missing -loglevel");
        assert_eq!(args.get(ll + 1).map(String::as_str), Some("error"));
        let idx = args
            .iter()
            .position(|a| a == "-hwaccel")
            .expect("missing -hwaccel");
        assert_eq!(args.get(idx + 1).map(String::as_str), Some("none"));
        assert!(args.contains(&"-threads".to_string()));
    }

    #[tokio::test]
    async fn unavailable_without_ffmpeg() {
        let d = temp_dir("unavail");
        let tn = Thumbnailer::new(None, d.clone(), 320, Logger::discard());
        assert!(!tn.available());
        assert!(matches!(
            tn.frame("x.mp4", 0, 5).await,
            Err(ThumbError::Unavailable)
        ));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn coalesces_concurrent_requests_and_serializes_jobs() {
        let d = temp_dir("coalesce");
        let tn = Arc::new(Thumbnailer::new(
            Some(PathBuf::from("/fake/ffmpeg")),
            d.clone(),
            320,
            Logger::discard(),
        ));
        let out = tn.cache_path("/m/a.mp4", 100);
        let runs = Arc::new(AtomicI64::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let tn = tn.clone();
            let out = out.clone();
            let runs = runs.clone();
            handles.push(tokio::spawn(async move {
                tn.generate(out, move |_, dst| async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    std::fs::write(&dst, b"jpegdata").unwrap();
                    Ok(())
                })
                .await
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap().unwrap(), out);
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&out).unwrap(), b"jpegdata");

        // Verify strictly 1 concurrent job across DIFFERENT cache keys.
        let active = Arc::new(AtomicI64::new(0));
        let max_active = Arc::new(AtomicI64::new(0));
        let mut h2 = Vec::new();
        for i in 0..3 {
            let tn = tn.clone();
            let out = tn.cache_path(&format!("/m/v{i}.mp4"), 100);
            let active = active.clone();
            let max_active = max_active.clone();
            h2.push(tokio::spawn(async move {
                tn.generate(out, move |_, dst| async move {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    std::fs::write(&dst, b"ok").unwrap();
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
            }));
        }
        for h in h2 {
            h.await.unwrap().unwrap();
        }
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "ffmpeg jobs must run 1 at a time"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn negative_caches_and_leaves_no_partial_file() {
        let d = temp_dir("neg");
        let tn = Thumbnailer::new(
            Some(PathBuf::from("/fake/ffmpeg")),
            d.clone(),
            320,
            Logger::discard(),
        );
        let out = tn.cache_path("/m/broken.mp4", 100);
        let runs = Arc::new(AtomicI64::new(0));
        for _ in 0..2 {
            let runs = runs.clone();
            let res = tn
                .generate(out.clone(), move |_, dst| async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    let _ = std::fs::write(&dst, b"partial");
                    Err(ThumbError::Failed("no frame".into()))
                })
                .await;
            assert!(res.is_err());
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn logs_ffmpeg_stderr_on_failure() {
        let d = temp_dir("stderr");
        let script = d.join("fake-ffmpeg");
        std::fs::write(&script, "#!/bin/sh\necho 'decoder exploded' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (log, ring) = Logger::discard_with_ring(20);
        let tn = Thumbnailer::new(Some(script), d.clone(), 320, log);
        let res = tn.frame("/m/broken.mp4", 123, 5).await;
        assert!(res.is_err());
        let lines = ring.lines().join("\n");
        assert!(
            lines.contains("thumbnail generation failed"),
            "missing warn log: {lines}"
        );
        assert!(
            lines.contains("decoder exploded"),
            "missing stderr in log: {lines}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn waiter_survives_initiator_cancel_and_cancels_when_all_drop() {
        let d = temp_dir("cancel");
        let tn = Arc::new(Thumbnailer::new(
            Some(PathBuf::from("/fake/ffmpeg")),
            d.clone(),
            320,
            Logger::discard(),
        ));
        let out = tn.cache_path("/m/shared.mp4", 100);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let tn1 = tn.clone();
        let out1 = out.clone();
        let st1 = started.clone();
        let rel1 = release.clone();
        let h1 = tokio::spawn(async move {
            tn1.generate(out1, move |mut cancel_rx, dst| async move {
                st1.notify_one();
                tokio::select! {
                    _ = rel1.notified() => {
                        std::fs::write(&dst, b"ok").unwrap();
                        Ok(())
                    }
                    _ = wait_cancelled(&mut cancel_rx) => Err(ThumbError::Cancelled),
                }
            })
            .await
        });
        started.notified().await;

        let tn2 = tn.clone();
        let out2 = out.clone();
        let h2 = tokio::spawn(async move {
            tn2.generate(out2, |_, _| async { unreachable!("must coalesce") })
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        h1.abort();
        let _ = h1.await;
        release.notify_one();
        assert_eq!(h2.await.unwrap().unwrap(), out);

        // Sole waiter abort must cancel job.
        let out3 = tn.cache_path("/m/alone.mp4", 100);
        let started3 = Arc::new(Notify::new());
        let cancelled3 = Arc::new(Notify::new());
        let st3 = started3.clone();
        let cn3 = cancelled3.clone();
        let h3 = tokio::spawn(async move {
            tn.generate(out3, move |mut cancel_rx, _| async move {
                st3.notify_one();
                wait_cancelled(&mut cancel_rx).await;
                cn3.notify_one();
                Err(ThumbError::Cancelled)
            })
            .await
        });
        started3.notified().await;
        h3.abort();
        let _ = h3.await;
        tokio::time::timeout(Duration::from_secs(2), cancelled3.notified())
            .await
            .expect("sole waiter abort must cancel ffmpeg job");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sweep_and_cache_path() {
        let d = temp_dir("sweep");
        let tn = Thumbnailer::new(None, d.clone(), 320, Logger::discard());
        assert_eq!(
            tn.cache_path("/m/a.mp4", 100),
            tn.cache_path("/m/a.mp4", 100)
        );
        assert_ne!(
            tn.cache_path("/m/a.mp4", 100),
            tn.cache_path("/m/a.mp4", 200)
        );

        let old = d.join("old.jpg");
        let fresh = d.join("fresh.jpg");
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&fresh, vec![0u8; 512]).unwrap();
        let past = SystemTime::now() - Duration::from_secs(48 * 3600);
        // Set mtime via libc::utimensat.
        let c = std::ffi::CString::new(old.to_str().unwrap()).unwrap();
        let secs = past
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as libc::time_t;
        let ts = [
            libc::timespec {
                tv_sec: secs,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: secs,
                tv_nsec: 0,
            },
        ];
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) };

        let (removed, _) = tn.sweep(Duration::from_secs(24 * 3600), 0);
        assert_eq!(removed, 1);
        assert!(!old.exists());
        assert!(fresh.exists());

        let (removed, freed) = tn.sweep(Duration::ZERO, 64);
        assert_eq!((removed, freed), (1, 512));
        assert!(!fresh.exists());

        tn.state.lock().unwrap().failed.insert(
            "exp.jpg".into(),
            Instant::now() - FAIL_TTL - Duration::from_secs(5),
        );
        tn.state
            .lock()
            .unwrap()
            .failed
            .insert("new.jpg".into(), Instant::now());
        tn.sweep(Duration::ZERO, 0);
        let st = tn.state.lock().unwrap();
        assert!(!st.failed.contains_key(Path::new("exp.jpg")));
        assert!(st.failed.contains_key(Path::new("new.jpg")));
        let _ = std::fs::remove_dir_all(&d);
    }
}
