use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use tar::{Builder as TarBuilder, Header};
use walkdir::WalkDir;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

struct Entry {
    name: String,
    mode: u32,
    data: Vec<u8>,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("mkapkg: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut root = String::new();
    let mut out = String::new();
    let mut version = "0.0.0".to_string();
    let mut arch = "arm64".to_string();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-root" | "--root" => root = args.next().ok_or("missing -root value")?,
            "-out" | "--out" => out = args.next().ok_or("missing -out value")?,
            "-version" | "--version" => version = args.next().ok_or("missing -version value")?,
            "-arch" | "--arch" => arch = args.next().ok_or("missing -arch value")?,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if root.is_empty() || out.is_empty() {
        return Err(
            "usage: mkapkg -root <dir> -out <file.apkg> -version <x.y.z> [-arch arm64]".into(),
        );
    }

    let (control, data) = collect(Path::new(&root), &version, &arch)?;
    if control.is_empty() {
        return Err(format!("no CONTROL files found under {root}"));
    }

    let control_gz = tar_gz(&control)?;
    let data_gz = tar_gz(&data)?;

    let out_path = Path::new(&out);
    if let Some(dir) = out_path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let f = File::create(out_path).map_err(|e| e.to_string())?;
    let mut zw = ZipWriter::new(f);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    for (name, body) in [
        ("apkg-version", b"2.0\n".as_slice()),
        ("control.tar.gz", control_gz.as_slice()),
        ("data.tar.gz", data_gz.as_slice()),
    ] {
        zw.start_file(name, opts).map_err(|e| e.to_string())?;
        zw.write_all(body).map_err(|e| e.to_string())?;
    }
    zw.finish().map_err(|e| e.to_string())?;
    println!("built {out}");
    Ok(())
}

fn collect(root: &Path, version: &str, arch: &str) -> Result<(Vec<Entry>, Vec<Entry>), String> {
    let mut control = Vec::new();
    let mut data = Vec::new();

    for entry_res in WalkDir::new(root).sort_by_file_name() {
        let entry = entry_res.map_err(|e| e.to_string())?;
        if entry.file_type().is_dir() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        let base = entry.file_name().to_string_lossy();
        let mut body = fs::read(entry.path()).map_err(|e| e.to_string())?;
        let mode = if base.ends_with(".sh") || base == "beacon" {
            0o755
        } else {
            0o644
        };
        if base.ends_with(".sh") {
            // Normalize CRLF/CR to LF so shebangs always work on Linux/ADM.
            let text = String::from_utf8_lossy(&body)
                .replace("\r\n", "\n")
                .replace('\r', "\n");
            body = text.into_bytes();
        }
        if let Some(name) = rel.strip_prefix("CONTROL/") {
            if name == "config.json" {
                let mut text = String::from_utf8_lossy(&body).replace("APKG_VERSION", version);
                if !arch.is_empty() {
                    text = text.replace(
                        r#""architecture": "arm64""#,
                        &format!(r#""architecture": "{arch}""#),
                    );
                }
                body = text.into_bytes();
            }
            control.push(Entry {
                name: name.to_string(),
                mode,
                data: body,
            });
        } else {
            data.push(Entry {
                name: rel,
                mode,
                data: body,
            });
        }
    }
    Ok((control, data))
}

fn tar_gz(entries: &[Entry]) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let gz = GzEncoder::new(&mut buf, Compression::default());
    let mut tb = TarBuilder::new(gz);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    for e in entries {
        let mut hdr = Header::new_gnu();
        hdr.set_entry_type(tar::EntryType::Regular);
        hdr.set_mode(e.mode);
        hdr.set_size(e.data.len() as u64);
        hdr.set_mtime(now);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_username("root").map_err(|e| e.to_string())?;
        hdr.set_groupname("root").map_err(|e| e.to_string())?;
        let tar_path = format!("./{}", e.name);
        if tar_path.len() <= 100 {
            let name_bytes = &mut hdr.as_old_mut().name;
            name_bytes.fill(0);
            name_bytes[..tar_path.len()].copy_from_slice(tar_path.as_bytes());
            hdr.set_cksum();
            tb.append(&hdr, e.data.as_slice())
                .map_err(|e| e.to_string())?;
        } else {
            hdr.set_cksum();
            tb.append_data(&mut hdr, tar_path, e.data.as_slice())
                .map_err(|e| e.to_string())?;
        }
    }
    let gz = tb.into_inner().map_err(|e| e.to_string())?;
    gz.finish().map_err(|e| e.to_string())?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn collect_normalizes_lf_modes_and_config_json() {
        let dir = std::env::temp_dir().join("beacon-mkapkg-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("CONTROL")).unwrap();
        fs::write(
            dir.join("CONTROL/config.json"),
            r#"{"version": "APKG_VERSION", "architecture": "arm64"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("CONTROL/start-stop.sh"),
            "#!/bin/sh\r\necho hi\r\n",
        )
        .unwrap();
        fs::write(dir.join("beacon"), b"elf").unwrap();
        fs::write(dir.join("beacon.example.toml"), b"cfg").unwrap();

        let (ctrl, data) = collect(&dir, "0.9.1", "amd64").unwrap();
        let cfg = ctrl.iter().find(|e| e.name == "config.json").unwrap();
        let cfg_s = std::str::from_utf8(&cfg.data).unwrap();
        assert!(cfg_s.contains("\"0.9.1\""));
        assert!(cfg_s.contains("\"architecture\": \"amd64\""));

        let sh = ctrl.iter().find(|e| e.name == "start-stop.sh").unwrap();
        assert_eq!(sh.mode, 0o755);
        assert!(!sh.data.contains(&b'\r'));

        let bin = data.iter().find(|e| e.name == "beacon").unwrap();
        assert_eq!(bin.mode, 0o755);
        let toml = data
            .iter()
            .find(|e| e.name == "beacon.example.toml")
            .unwrap();
        assert_eq!(toml.mode, 0o644);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_scripts_preserve_settings_and_db() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let control_dir = repo_root.join("packaging/apkg/CONTROL");
        let base = std::env::temp_dir().join("beacon-upgrade-test");
        let _ = fs::remove_dir_all(&base);
        let pkg = base.join("Beacon");
        let tmp = base.join("tmp");
        fs::create_dir_all(pkg.join("data/thumbs")).unwrap();
        fs::create_dir_all(&tmp).unwrap();
        fs::write(pkg.join("beacon.toml"), "saved folders and server ID").unwrap();
        fs::write(pkg.join("data/beacon.db"), "db").unwrap();
        fs::write(pkg.join("data/beacon.db-wal"), "wal").unwrap();
        fs::write(pkg.join("data/thumbs/a.jpg"), "thumb").unwrap();

        let run_script = |name: &str| {
            let src = fs::read_to_string(control_dir.join(name)).unwrap();
            let patched = src.replace("/usr/local/AppCentral/Beacon", &pkg.to_string_lossy());
            let out = Command::new("sh")
                .args(["-c", &patched])
                .env("APKG_TEMP_DIR", &tmp)
                .output()
                .unwrap();
            assert!(out.status.success(), "{name} failed: {:?}", out);
        };

        run_script("pre-install.sh");
        fs::remove_dir_all(&pkg).unwrap();
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("beacon.example.toml"), "new example").unwrap();
        run_script("post-install.sh");

        assert_eq!(
            fs::read_to_string(pkg.join("beacon.toml")).unwrap(),
            "saved folders and server ID"
        );
        assert_eq!(
            fs::read_to_string(pkg.join("data/beacon.db")).unwrap(),
            "db"
        );
        assert_eq!(
            fs::read_to_string(pkg.join("data/beacon.db-wal")).unwrap(),
            "wal"
        );
        assert!(!pkg.join("data/thumbs/a.jpg").exists());
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&base);
    }
}
