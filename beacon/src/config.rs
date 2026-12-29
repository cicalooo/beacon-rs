use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const FILE_HEADER: &str = "# Beacon configuration. Edit and restart to apply.\n\
# Any field omitted here falls back to a built-in default.\n\n";

/// Signed duration matching Go's `time.Duration` TOML representation (e.g. `"15m"`, `"3s"`, `"24h0m0s"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GoDuration(pub i64);

impl GoDuration {
    pub const fn from_secs(secs: i64) -> Self {
        Self(secs * 1_000_000_000)
    }

    pub fn as_std(self) -> Duration {
        if self.0 <= 0 {
            Duration::ZERO
        } else {
            Duration::from_nanos(self.0 as u64)
        }
    }

    pub fn is_negative(self) -> bool {
        self.0 < 0
    }

    /// Parses a Go `time.ParseDuration` string (supports `ns`, `us`, `µs`, `μs`, `ms`, `s`, `m`, `h`).
    pub fn parse(s: &str) -> Result<Self, String> {
        let orig = s;
        let mut s = s.trim();
        if s.is_empty() {
            return Err(format!("invalid duration {orig:?}"));
        }
        let mut neg = false;
        if let Some(rest) = s.strip_prefix('-') {
            neg = true;
            s = rest;
        } else if let Some(rest) = s.strip_prefix('+') {
            s = rest;
        }
        if s == "0" {
            return Ok(Self(0));
        }
        if s.is_empty() {
            return Err(format!("invalid duration {orig:?}"));
        }

        let mut total: i128 = 0;
        let bytes = s.as_bytes();
        let mut idx = 0usize;
        while idx < bytes.len() {
            let num_start = idx;
            let mut has_int = false;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
                has_int = true;
            }
            let int_part = if has_int {
                s[num_start..idx]
                    .parse::<i128>()
                    .map_err(|_| format!("invalid duration {orig:?}"))?
            } else {
                0
            };
            let mut frac_part: i128 = 0;
            let mut frac_scale: f64 = 1.0;
            let mut has_frac = false;
            if idx < bytes.len() && bytes[idx] == b'.' {
                idx += 1;
                let frac_start = idx;
                while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                    if frac_part < 1_000_000_000_000_000 {
                        frac_part = frac_part * 10 + i128::from(bytes[idx] - b'0');
                        frac_scale *= 10.0;
                    }
                    idx += 1;
                    has_frac = true;
                }
                if !has_int && !has_frac && idx == frac_start {
                    return Err(format!("invalid duration {orig:?}"));
                }
            }
            if !has_int && !has_frac {
                return Err(format!("invalid duration {orig:?}"));
            }

            let unit_start = idx;
            while idx < bytes.len() && !bytes[idx].is_ascii_digit() && bytes[idx] != b'.' {
                idx += 1;
            }
            if unit_start == idx {
                return Err(format!("missing unit in duration {orig:?}"));
            }
            let unit = &s[unit_start..idx];
            let mult: i128 = match unit {
                "ns" => 1,
                "us" | "µs" | "μs" => 1_000,
                "ms" => 1_000_000,
                "s" => 1_000_000_000,
                "m" => 60 * 1_000_000_000,
                "h" => 3600 * 1_000_000_000,
                _ => return Err(format!("unknown unit {unit:?} in duration {orig:?}")),
            };
            let part = int_part
                .checked_mul(mult)
                .ok_or_else(|| format!("duration overflow {orig:?}"))?;
            let frac = if has_frac {
                (frac_part as f64 * (mult as f64 / frac_scale)) as i128
            } else {
                0
            };
            total = total
                .checked_add(part)
                .and_then(|t| t.checked_add(frac))
                .ok_or_else(|| format!("duration overflow {orig:?}"))?;
        }
        let signed = if neg { -total } else { total };
        if signed < i64::MIN as i128 || signed > i64::MAX as i128 {
            return Err(format!("duration overflow {orig:?}"));
        }
        Ok(Self(signed as i64))
    }
}

impl fmt::Display for GoDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut u = self.0.unsigned_abs();
        if self.0 == 0 {
            return f.write_str("0s");
        }
        if self.0 < 0 {
            f.write_str("-")?;
        }
        if u < 1_000_000_000 {
            if u == 0 {
                return f.write_str("0s");
            }
            if u < 1_000 {
                return write!(f, "{u}ns");
            }
            if u < 1_000_000 {
                return write_frac(f, u, 1_000, "µs");
            }
            return write_frac(f, u, 1_000_000, "ms");
        }
        let sec = u / 1_000_000_000;
        let nsec = u % 1_000_000_000;
        u = sec;
        let hrs = u / 3600;
        let mins = (u % 3600) / 60;
        let secs = u % 60;
        if hrs > 0 {
            write!(f, "{hrs}h{mins}m")?;
        } else if mins > 0 {
            write!(f, "{mins}m")?;
        }
        if nsec == 0 {
            write!(f, "{secs}s")
        } else {
            let mut frac = format!("{nsec:09}");
            while frac.ends_with('0') {
                frac.pop();
            }
            write!(f, "{secs}.{frac}s")
        }
    }
}

fn write_frac(f: &mut fmt::Formatter<'_>, val: u64, unit: u64, suffix: &str) -> fmt::Result {
    let whole = val / unit;
    let rem = val % unit;
    if rem == 0 {
        return write!(f, "{whole}{suffix}");
    }
    let width = if unit == 1_000 { 3 } else { 6 };
    let mut frac = format!("{rem:0width$}");
    while frac.ends_with('0') {
        frac.pop();
    }
    write!(f, "{whole}.{frac}{suffix}")
}

impl Serialize for GoDuration {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for GoDuration {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub library: LibraryConfig,
    pub index: IndexConfig,
    pub meta: MetaConfig,
    pub log: LogConfig,
    #[serde(skip)]
    path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub friendly_name: String,
    pub uuid: String,
    pub interface: String,
    pub http_port: i32,
    pub data_dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    pub folders: Vec<Folder>,
    pub allowed_parents: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexConfig {
    pub workers: i32,
    pub reconcile_interval: GoDuration,
    pub integrity_interval: GoDuration,
    pub write_settle_delay: GoDuration,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MetaConfig {
    pub ffprobe_path: String,
    pub ffmpeg_path: String,
    pub thumbnail_width: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    pub level: String,
    pub format: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            friendly_name: "Beacon".to_string(),
            uuid: String::new(),
            interface: String::new(),
            http_port: 8322,
            data_dir: "./data".to_string(),
        }
    }
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            allowed_parents: vec!["/volume1".to_string(), "/volume2".to_string()],
        }
    }
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            workers: 2,
            reconcile_interval: GoDuration::from_secs(15 * 60),
            integrity_interval: GoDuration::from_secs(24 * 60 * 60),
            write_settle_delay: GoDuration::from_secs(3),
        }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            format: "text".to_string(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            library: LibraryConfig::default(),
            index: IndexConfig::default(),
            meta: MetaConfig::default(),
            log: LogConfig::default(),
            path: PathBuf::new(),
        }
    }
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let mut existed = true;
        let mut cfg = match fs::read_to_string(path) {
            Ok(data) => toml::from_str::<Config>(&data)
                .map_err(|e| format!("parse {}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                existed = false;
                Config::default()
            }
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        cfg.path = path.to_path_buf();

        let changed = cfg.normalize()?;
        cfg.validate()?;
        if !existed || changed {
            cfg.save()
                .map_err(|e| format!("write {}: {e}", path.display()))?;
        }
        Ok(cfg)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn normalize(&mut self) -> Result<bool, String> {
        let mut changed = false;
        if self.server.uuid.trim().is_empty() {
            self.server.uuid = new_uuid_v4()?;
            changed = true;
        }
        if !self.server.data_dir.is_empty() {
            self.server.data_dir = abs_path_str(&self.server.data_dir);
        }
        for f in &mut self.library.folders {
            if !f.path.is_empty() {
                f.path = abs_path_str(&f.path);
            }
            if f.name.is_empty() {
                f.name = Path::new(&f.path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| f.path.clone());
            }
        }
        for p in &mut self.library.allowed_parents {
            *p = abs_path_str(p);
        }
        Ok(changed)
    }

    pub fn allowed_roots(&self) -> Vec<String> {
        if !self.library.allowed_parents.is_empty() {
            return self.library.allowed_parents.clone();
        }
        self.library
            .folders
            .iter()
            .filter_map(|f| Path::new(&f.path).parent().map(path_to_clean_string))
            .filter(|p| !p.is_empty())
            .collect()
    }

    pub fn path_allowed(&self, abs: &str) -> bool {
        let abs = Path::new(abs);
        self.allowed_roots().iter().any(|root| {
            let root = Path::new(root);
            abs == root || is_sub_path(root, abs)
        })
    }

    pub fn allowed_roots_description(&self) -> String {
        let roots = self.allowed_roots();
        if roots.is_empty() {
            "(none configured — set library.allowed_parents in the config file)".to_string()
        } else {
            roots.join(", ")
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(0..=65535).contains(&self.server.http_port) {
            return Err(format!(
                "server.http_port {} out of range 0-65535",
                self.server.http_port
            ));
        }
        if self.index.workers < 1 {
            return Err(format!(
                "index.workers must be >= 1, got {}",
                self.index.workers
            ));
        }
        match self.log.level.as_str() {
            "debug" | "info" | "warn" | "error" => {}
            other => {
                return Err(format!(
                    "log.level {other:?} must be one of debug, info, warn, error"
                ));
            }
        }
        match self.log.format.as_str() {
            "text" | "json" => {}
            other => return Err(format!("log.format {other:?} must be text or json")),
        }
        if self.server.friendly_name.trim().is_empty() {
            return Err(
                "server.friendly_name must not be empty — it is the name TVs show".to_string(),
            );
        }
        let u = self.server.uuid.trim();
        if !u.is_empty() && !valid_uuid(u) {
            return Err(format!(
                "server.uuid {:?} is not a valid UUID (expected 8-4-4-4-12 hex digits); \
                 leave it empty to have one generated",
                self.server.uuid
            ));
        }
        if self.index.reconcile_interval.is_negative() {
            return Err(format!(
                "index.reconcile_interval must not be negative, got {}",
                self.index.reconcile_interval
            ));
        }
        if self.index.integrity_interval.is_negative() {
            return Err(format!(
                "index.integrity_interval must not be negative, got {}",
                self.index.integrity_interval
            ));
        }
        if self.index.write_settle_delay.is_negative() {
            return Err(format!(
                "index.write_settle_delay must not be negative, got {}",
                self.index.write_settle_delay
            ));
        }
        validate_folders(&self.library.folders)
    }

    pub fn save(&self) -> Result<(), String> {
        if self.path.as_os_str().is_empty() {
            return Err("config has no path to save to".to_string());
        }
        let dir = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let mode = fs::metadata(&self.path)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0o644);

        let body = format!(
            "{FILE_HEADER}{}",
            toml::to_string_pretty(self).map_err(|e| e.to_string())?
        );

        let mut rand_bytes = [0u8; 8];
        getrandom::fill(&mut rand_bytes).map_err(|e| e.to_string())?;
        let hex: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
        let tmp = dir.join(format!(".beacon-config-{hex}.tmp"));

        let res = (|| -> std::io::Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.set_permissions(fs::Permissions::from_mode(mode))?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &self.path)?;
            Ok(())
        })();

        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        Ok(())
    }
}

pub fn validate_folders(folders: &[Folder]) -> Result<(), String> {
    let mut seen_path = HashSet::new();
    let mut seen_name = HashSet::new();
    for f in folders {
        if f.path.is_empty() {
            return Err(format!("library folder {:?} has empty path", f.name));
        }
        if !seen_path.insert(&f.path) {
            return Err(format!(
                "library folder path {:?} listed more than once",
                f.path
            ));
        }
        if !seen_name.insert(&f.name) {
            return Err(format!(
                "two library folders are both named {:?} — names must be unique, \
                 because the index prunes stale entries per folder name",
                f.name
            ));
        }
    }
    for a in folders {
        for b in folders {
            if a.path == b.path {
                continue;
            }
            if is_sub_path(Path::new(&a.path), Path::new(&b.path)) {
                return Err(format!(
                    "library folder {:?} ({}) is inside {:?} ({}) — \
                     nested folders index the same files twice; keep only the outer one",
                    b.name, b.path, a.name, a.path
                ));
            }
        }
    }
    Ok(())
}

/// Reports whether `child` is inside (or equal to) `parent` using path components.
pub fn is_sub_path(parent: &Path, child: &Path) -> bool {
    let mut pc = parent.components();
    let mut cc = child.components();
    loop {
        match (pc.next(), cc.next()) {
            (None, _) => return true,
            (Some(a), Some(b)) if a == b => continue,
            _ => return false,
        }
    }
}

pub fn valid_uuid(s: &str) -> bool {
    let groups = [8, 4, 4, 4, 12];
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != groups.len() {
        return false;
    }
    parts
        .iter()
        .zip(groups)
        .all(|(p, want)| p.len() == want && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn new_uuid_v4() -> Result<String, String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| format!("uuid rng: {e}"))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    ))
}

/// Converts a path to an absolute, lexically normalized path string without hitting the disk.
pub fn abs_path_str(p: &str) -> String {
    let path = Path::new(p);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    path_to_clean_string(&normalize_lexical(&joined))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

fn path_to_clean_string(p: &Path) -> String {
    let s = p.to_string_lossy();
    if s.len() > 1 && s.ends_with('/') {
        s.trim_end_matches('/').to_string()
    } else {
        s.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-cfg-{tag}-{hex}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn load_creates_file_with_defaults_and_uuid() {
        let dir = temp_dir("defaults");
        let path = dir.join("beacon.toml");
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.server.friendly_name, "Beacon");
        assert_eq!(cfg.server.http_port, 8322);
        assert_eq!(cfg.library.allowed_parents, vec!["/volume1", "/volume2"]);
        assert_eq!(cfg.server.uuid.len(), 36);
        assert!(valid_uuid(&cfg.server.uuid));
        assert!(path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_is_stable_across_restarts() {
        let dir = temp_dir("stable");
        let path = dir.join("beacon.toml");
        let first = Config::load(&path).unwrap();
        let second = Config::load(&path).unwrap();
        assert_eq!(first.server.uuid, second.server.uuid);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duration_parsing_and_formatting() {
        let dir = temp_dir("dur");
        let path = dir.join("beacon.toml");
        fs::write(
            &path,
            "[index]\nreconcile_interval = \"5m\"\nwrite_settle_delay = \"500ms\"\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(
            cfg.index.reconcile_interval.as_std(),
            Duration::from_secs(300)
        );
        assert_eq!(
            cfg.index.write_settle_delay.as_std(),
            Duration::from_millis(500)
        );
        assert_eq!(GoDuration::parse("1h30m").unwrap().to_string(), "1h30m0s");
        assert_eq!(GoDuration::parse("0").unwrap().to_string(), "0s");
        assert_eq!(GoDuration::parse("24h").unwrap().to_string(), "24h0m0s");
        assert!(GoDuration::parse("-5m").unwrap().is_negative());
        assert!(GoDuration::parse("bogus").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_port_and_auto_pick() {
        let mut c = Config::default();
        c.server.http_port = 70000;
        assert!(c.validate().is_err());
        c.server.http_port = 0;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn validate_rejects_bad_values() {
        type Case = (&'static str, Box<dyn Fn(&mut Config)>);
        let cases: Vec<Case> = vec![
            (
                "duplicate paths",
                Box::new(|c| {
                    c.library.folders = vec![
                        Folder {
                            name: "A".into(),
                            path: "/media".into(),
                        },
                        Folder {
                            name: "B".into(),
                            path: "/media".into(),
                        },
                    ];
                }),
            ),
            (
                "duplicate names",
                Box::new(|c| {
                    c.library.folders = vec![
                        Folder {
                            name: "Movies".into(),
                            path: "/media/a".into(),
                        },
                        Folder {
                            name: "Movies".into(),
                            path: "/media/b".into(),
                        },
                    ];
                }),
            ),
            (
                "nested folders",
                Box::new(|c| {
                    c.library.folders = vec![
                        Folder {
                            name: "All".into(),
                            path: "/media".into(),
                        },
                        Folder {
                            name: "Movies".into(),
                            path: "/media/movies".into(),
                        },
                    ];
                }),
            ),
            (
                "negative reconcile",
                Box::new(|c| c.index.reconcile_interval = GoDuration::from_secs(-300)),
            ),
            (
                "negative integrity",
                Box::new(|c| c.index.integrity_interval = GoDuration::from_secs(-3600)),
            ),
            (
                "negative settle",
                Box::new(|c| c.index.write_settle_delay = GoDuration::from_secs(-1)),
            ),
            (
                "empty friendly name",
                Box::new(|c| c.server.friendly_name = "   ".into()),
            ),
            (
                "malformed uuid",
                Box::new(|c| c.server.uuid = "not-a-uuid".into()),
            ),
            (
                "xml uuid",
                Box::new(|c| c.server.uuid = "<script>-2222-3333-4444-555555555555".into()),
            ),
        ];
        for (name, mutate) in cases {
            let mut c = Config::default();
            mutate(&mut c);
            assert!(c.validate().is_err(), "expected {name} to fail");
        }
    }

    #[test]
    fn path_allowed_confinement_and_empty_allowed_parents() {
        let dir = temp_dir("allowed");
        let path = dir.join("beacon.toml");
        fs::write(
            &path,
            "[library]\nallowed_parents = []\n[[library.folders]]\nname = \"Movies\"\npath = \"/media/movies\"\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        assert!(
            cfg.library.allowed_parents.is_empty(),
            "explicit empty allowed_parents must stay empty"
        );
        assert!(cfg.path_allowed("/media/shows"));
        assert!(cfg.path_allowed("/media"));
        assert!(!cfg.path_allowed("/etc"));
        assert!(!cfg.path_allowed("/"));

        let mut c2 = Config::default();
        c2.library.folders = vec![Folder {
            name: "Movies".into(),
            path: "/media/movies".into(),
        }];
        c2.library.allowed_parents = vec!["/volume1".into()];
        assert!(c2.path_allowed("/volume1/anything/deep"));
        assert!(!c2.path_allowed("/media/shows"));

        let c3 = Config::default();
        assert!(c3.path_allowed("/volume1/kodi/movies"));
        assert!(c3.path_allowed("/volume2/kodi2/mix"));
        assert!(!c3.path_allowed("/etc"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_accepts_sibling_folders() {
        let mut c = Config::default();
        c.server.uuid = "11111111-2222-3333-4444-555555555555".into();
        c.library.folders = vec![
            Folder {
                name: "Movies".into(),
                path: "/media/movies".into(),
            },
            Folder {
                name: "Shows".into(),
                path: "/media/shows".into(),
            },
            Folder {
                name: "Movies Extra".into(),
                path: "/media/movies-extra".into(),
            },
        ];
        assert!(c.validate().is_ok());
    }

    #[test]
    fn save_is_atomic_preserves_mode_and_leaves_no_tmp() {
        let dir = temp_dir("atomic");
        let path = dir.join("beacon.toml");
        let mut cfg = Config::load(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        cfg.server.friendly_name = "Updated NAS".into();
        cfg.save().unwrap();

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], "beacon.toml");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            Config::load(&path).unwrap().server.friendly_name,
            "Updated NAS"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apkg_config_json_is_valid() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/apkg/CONTROL/config.json");
        let text = fs::read_to_string(&p).expect("read APKG config.json");
        let parsed: serde_json::Value =
            serde_json::from_str(&text).expect("APKG config.json must be valid JSON");
        assert_eq!(parsed["general"]["package"], "Beacon");
        assert_eq!(parsed["general"]["version"], "APKG_VERSION");
    }
}
