use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;

use crate::sandbox::lower_child_priority;

pub const SUBTITLE_EXTS: &[&str] = &[".srt", ".ass", ".ssa", ".vtt", ".sub", ".smi"];
const TAG_SEPARATORS: &[u8] = b".-_";

/// Resolves an opt-in helper binary (no auto-detection). Returns `None` when empty or
/// `"off"`/`"none"`/`"false"` (case-insensitive). Otherwise checks the literal path, then `PATH`.
pub fn resolve_opt_in_executable(configured: &str) -> Option<PathBuf> {
    let trimmed = configured.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("false")
    {
        return None;
    }
    let p = PathBuf::from(trimmed);
    if is_file(&p) {
        return Some(p);
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join(trimmed);
            if is_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

/// Locates a helper binary: configured path -> sibling of beacon executable -> PATH.
pub fn locate_executable(name: &str, configured: &str) -> Option<PathBuf> {
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        if is_file(&p) {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let cand = dir.join(name);
        if is_file(&cand) {
            return Some(cand);
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join(name);
            if is_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    pub duration_secs: f64,
    pub width: i32,
    pub height: i32,
    pub has_cover: bool,
}

impl MediaInfo {
    /// Formats duration as `H:MM:SS`, returning empty string when `< 0.5s` (omits photo nominal durations).
    pub fn duration_hms(&self) -> String {
        let total = (self.duration_secs + 0.5) as i64;
        if self.duration_secs <= 0.0 || total <= 0 {
            return String::new();
        }
        format!(
            "{}:{:02}:{:02}",
            total / 3600,
            (total % 3600) / 60,
            total % 60
        )
    }

    pub fn resolution(&self) -> String {
        if self.width > 0 && self.height > 0 {
            format!("{}x{}", self.width, self.height)
        } else {
            String::new()
        }
    }
}

#[derive(Debug)]
pub enum ProbeError {
    Unavailable,
    Failed(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("meta: ffprobe not available"),
            Self::Failed(s) => f.write_str(s),
        }
    }
}

#[derive(Clone)]
pub struct Prober {
    path: Option<PathBuf>,
}

impl Prober {
    pub fn new(configured: &str) -> Self {
        Self {
            path: locate_executable("ffprobe", configured),
        }
    }

    #[cfg(test)]
    pub fn unavailable() -> Self {
        Self { path: None }
    }

    pub fn available(&self) -> bool {
        self.path.is_some()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub async fn probe(&self, file: &Path) -> Result<MediaInfo, ProbeError> {
        let bin = self.path.as_deref().ok_or(ProbeError::Unavailable)?;
        let mut cmd = Command::new(bin);
        cmd.args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        unsafe {
            cmd.pre_exec(|| {
                lower_child_priority();
                Ok(())
            });
        }

        let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
            .await
            .map_err(|_| ProbeError::Failed(format!("ffprobe {} timed out", basename(file))))?
            .map_err(|e| ProbeError::Failed(format!("ffprobe {}: {e}", basename(file))))?;

        if !out.status.success() {
            return Err(ProbeError::Failed(format!(
                "ffprobe {} exited with {}",
                basename(file),
                out.status
            )));
        }

        let raw: FfprobeOutput = serde_json::from_slice(&out.stdout)
            .map_err(|e| ProbeError::Failed(format!("ffprobe json {}: {e}", basename(file))))?;

        let mut info = MediaInfo {
            duration_secs: parse_f64(&raw.format.duration),
            ..Default::default()
        };
        let mut found_video = false;
        for s in raw.streams {
            if s.disposition.attached_pic == 1 {
                info.has_cover = true;
            }
            if !found_video
                && s.codec_type == "video"
                && s.width > 0
                && s.disposition.attached_pic != 1
            {
                info.width = s.width;
                info.height = s.height;
                if info.duration_secs == 0.0 {
                    info.duration_secs = parse_f64(&s.duration);
                }
                found_video = true;
            }
        }
        // Fallback if a video stream has attached_pic flag unset but only had attached_pic.
        if !found_video && info.duration_secs == 0.0 {
            info.duration_secs = parse_f64(&raw.format.duration);
        }
        Ok(info)
    }
}

#[derive(Deserialize, Default)]
struct FfprobeOutput {
    #[serde(default)]
    format: FfprobeFormat,
    #[serde(default)]
    streams: Vec<FfprobeStream>,
}

#[derive(Deserialize, Default)]
struct FfprobeFormat {
    #[serde(default)]
    duration: String,
}

#[derive(Deserialize, Default)]
struct FfprobeStream {
    #[serde(default)]
    codec_type: String,
    #[serde(default)]
    width: i32,
    #[serde(default)]
    height: i32,
    #[serde(default)]
    duration: String,
    #[serde(default)]
    disposition: FfprobeDisposition,
}

#[derive(Deserialize, Default)]
struct FfprobeDisposition {
    #[serde(default)]
    attached_pic: i32,
}

/// Finds a sidecar subtitle next to `media_path` (exact `base.ext` or tagged `base.en.srt` / `base-forced.srt`).
pub fn find_subtitle(media_path: &Path) -> Option<(String, &'static str)> {
    let dir = media_path.parent()?;
    let stem = media_path.file_stem()?.to_str()?;

    // Fast path: exact match.
    for ext in SUBTITLE_EXTS {
        let cand = dir.join(format!("{stem}{ext}"));
        if is_file(&cand) {
            return Some((cand.to_string_lossy().into_owned(), kind_for_ext(ext)));
        }
    }

    let entries = fs::read_dir(dir).ok()?;
    let names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| !t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    find_subtitle_in_entries(dir, stem, &names)
}

/// Reuses already-collected directory filenames to find a sidecar subtitle without an extra `read_dir`.
pub fn find_subtitle_in_entries(
    dir: &Path,
    stem: &str,
    file_names: &[String],
) -> Option<(String, &'static str)> {
    // 1. Exact case-sensitive match in preference order.
    for ext in SUBTITLE_EXTS {
        let want = format!("{stem}{ext}");
        if let Some(found) = file_names.iter().find(|n| n.as_str() == want) {
            return Some((
                dir.join(found).to_string_lossy().into_owned(),
                kind_for_ext(ext),
            ));
        }
    }
    // 2. Tagged match (separator in `.-_`).
    let low_base = stem.to_lowercase();
    for name in file_names {
        let low = name.to_lowercase();
        if !has_tagged_prefix(&low, &low_base) {
            continue;
        }
        for ext in SUBTITLE_EXTS {
            if low.ends_with(ext) {
                return Some((
                    dir.join(name).to_string_lossy().into_owned(),
                    kind_for_ext(ext),
                ));
            }
        }
    }
    None
}

fn has_tagged_prefix(name: &str, base: &str) -> bool {
    let Some(rest) = name.strip_prefix(base) else {
        return false;
    };
    let Some(&first) = rest.as_bytes().first() else {
        return false;
    };
    TAG_SEPARATORS.contains(&first)
}

pub fn kind_for_path(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    kind_for_ext(&ext)
}

pub fn is_subtitle_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let low = format!(".{}", ext.to_ascii_lowercase());
    SUBTITLE_EXTS.contains(&low.as_str())
}

fn kind_for_ext(ext: &str) -> &'static str {
    match ext {
        ".ssa" | ".ass" => "ass",
        ".vtt" => "vtt",
        ".sub" => "sub",
        ".smi" => "smi",
        _ => "srt",
    }
}

pub fn subtitle_mime(kind: &str) -> &'static str {
    match kind {
        "ass" => "text/x-ssa",
        "vtt" => "text/vtt",
        "smi" => "application/smil",
        _ => "text/srt",
    }
}

fn parse_f64(s: &str) -> f64 {
    s.trim().parse::<f64>().unwrap_or(0.0)
}

fn is_file(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

fn basename(p: &Path) -> &str {
    p.file_name().and_then(|s| s.to_str()).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-meta-{tag}-{hex}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn find_subtitle_exact_and_tagged() {
        let d = temp_dir("exact");
        fs::write(d.join("Movie.mp4"), b"x").unwrap();
        fs::write(d.join("Movie.srt"), b"x").unwrap();
        let (p, k) = find_subtitle(&d.join("Movie.mp4")).unwrap();
        assert!(p.ends_with("Movie.srt"));
        assert_eq!(k, "srt");

        fs::write(d.join("Show.mkv"), b"x").unwrap();
        fs::write(d.join("Show.en.ass"), b"x").unwrap();
        let (p, k) = find_subtitle(&d.join("Show.mkv")).unwrap();
        assert!(p.ends_with("Show.en.ass"));
        assert_eq!(k, "ass");

        fs::write(d.join("Lonely.mp4"), b"x").unwrap();
        assert!(find_subtitle(&d.join("Lonely.mp4")).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn find_subtitle_does_not_steal_from_siblings() {
        let cases: &[(&str, &[&str], Option<&str>)] = &[
            (
                "Movie.mp4",
                &["Movie.mp4", "Movie 2.mp4", "Movie 2.en.srt"],
                None,
            ),
            (
                "Movie 2.mp4",
                &["Movie.mp4", "Movie 2.mp4", "Movie 2.en.srt"],
                Some("Movie 2.en.srt"),
            ),
            (
                "S01E01.mkv",
                &["S01E01.mkv", "S01E01v2.mkv", "S01E01v2.srt"],
                None,
            ),
            (
                "Part1.mp4",
                &["Part1.mp4", "Part10.mp4", "Part10.srt"],
                None,
            ),
            (
                "Film.mp4",
                &["Film.mp4", "Film-forced.srt"],
                Some("Film-forced.srt"),
            ),
        ];
        for (media, files, want) in cases {
            let d = temp_dir("sib");
            for f in *files {
                fs::write(d.join(f), b"x").unwrap();
            }
            let got = find_subtitle(&d.join(media)).map(|(p, _)| {
                Path::new(&p)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            });
            assert_eq!(got.as_deref(), *want, "media={media}");
            let _ = fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn duration_hms_cases() {
        let cases = [
            (0.0, ""),
            (-1.0, ""),
            (0.04, ""),
            (0.4, ""),
            (1.0, "0:00:01"),
            (59.6, "0:01:00"),
            (3661.0, "1:01:01"),
            (5400.0, "1:30:00"),
        ];
        for (secs, want) in cases {
            assert_eq!(
                MediaInfo {
                    duration_secs: secs,
                    ..Default::default()
                }
                .duration_hms(),
                want
            );
        }
    }

    #[tokio::test]
    async fn prober_empty_is_unavailable() {
        let p = Prober::unavailable();
        assert!(!p.available());
        assert!(matches!(
            p.probe(Path::new("x.mp4")).await,
            Err(ProbeError::Unavailable)
        ));
    }

    #[test]
    fn new_prober_rejects_bogus_path() {
        let d = temp_dir("bogus");
        let bogus = d.join("does-not-exist");
        let p = Prober::new(bogus.to_str().unwrap());
        if let Some(found) = p.path() {
            assert!(is_file(found));
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn resolve_opt_in_executable_respects_disabled_values() {
        for v in ["", "   ", "off", "OFF", "none", "false", "/no/such/ffmpeg"] {
            assert!(
                resolve_opt_in_executable(v).is_none(),
                "expected None for {v:?}"
            );
        }
        let d = temp_dir("optin");
        let fake = d.join("my-ffmpeg");
        fs::write(&fake, b"#!/bin/sh\n").unwrap();
        assert_eq!(
            resolve_opt_in_executable(fake.to_str().unwrap()).as_deref(),
            Some(fake.as_path())
        );
        let _ = fs::remove_dir_all(&d);
    }
}
