use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::logging::Logger;

// Linux Landlock ABI v1 constants (stable kernel UAPI across x86_64 and aarch64).
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;

const HANDLED_FS_V1: u64 = LANDLOCK_ACCESS_FS_EXECUTE
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_READ_FILE
    | LANDLOCK_ACCESS_FS_READ_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_FILE
    | LANDLOCK_ACCESS_FS_MAKE_CHAR
    | LANDLOCK_ACCESS_FS_MAKE_DIR
    | LANDLOCK_ACCESS_FS_MAKE_REG
    | LANDLOCK_ACCESS_FS_MAKE_SOCK
    | LANDLOCK_ACCESS_FS_MAKE_FIFO
    | LANDLOCK_ACCESS_FS_MAKE_BLOCK
    | LANDLOCK_ACCESS_FS_MAKE_SYM;

const ACCESS_RO_MEDIA: u64 = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
const ACCESS_RO_EXEC: u64 =
    LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

// Syscall numbers are uniform on modern Linux (asm-generic/unistd.h).
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const IOPRIO_CLASS_BE: libc::c_int = 2;
const IOPRIO_CLASS_IDLE: libc::c_int = 3;
const IOPRIO_CLASS_SHIFT: libc::c_int = 13;

/// Drops root privileges to `user[:group]` (name or numeric uid[:gid]).
pub fn drop_privileges(user_spec: &str) -> Result<(), String> {
    let spec = user_spec.trim();
    if spec.is_empty() {
        return Ok(());
    }
    let euid = unsafe { libc::geteuid() };
    let (user_part, group_part) = match spec.split_once(':') {
        Some((u, g)) => (u.trim(), Some(g.trim()).filter(|s| !s.is_empty())),
        None => (spec, None),
    };

    let (target_uid, default_gid) = resolve_user(user_part)?;
    let target_gid = match group_part {
        Some(g) => resolve_group(g)?,
        None => default_gid,
    };

    if euid != 0 {
        if euid == target_uid {
            return Ok(());
        }
        return Err(format!(
            "cannot drop privileges to {spec:?} while running as non-root uid {euid}"
        ));
    }

    // Drop supplementary groups before changing gid/uid.
    unsafe {
        if libc::setgroups(1, &target_gid) != 0 {
            return Err(format!(
                "setgroups failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if libc::setgid(target_gid) != 0 {
            return Err(format!(
                "setgid failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if libc::setuid(target_uid) != 0 {
            return Err(format!(
                "setuid failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if libc::geteuid() == 0 {
            return Err("privilege drop unexpectedly left euid == 0".to_string());
        }
    }
    Ok(())
}

fn resolve_user(user: &str) -> Result<(libc::uid_t, libc::gid_t), String> {
    if let Ok(uid) = user.parse::<u32>() {
        let pw = unsafe { libc::getpwuid(uid) };
        let gid = if pw.is_null() {
            uid
        } else {
            unsafe { (*pw).pw_gid }
        };
        return Ok((uid, gid));
    }
    let c = CString::new(user).map_err(|_| format!("invalid username {user:?}"))?;
    let pw = unsafe { libc::getpwnam(c.as_ptr()) };
    if pw.is_null() {
        return Err(format!("unknown user {user:?}"));
    }
    Ok(unsafe { ((*pw).pw_uid, (*pw).pw_gid) })
}

fn resolve_group(group: &str) -> Result<libc::gid_t, String> {
    if let Ok(gid) = group.parse::<u32>() {
        return Ok(gid);
    }
    let c = CString::new(group).map_err(|_| format!("invalid group {group:?}"))?;
    let gr = unsafe { libc::getgrnam(c.as_ptr()) };
    if gr.is_null() {
        return Err(format!("unknown group {group:?}"));
    }
    Ok(unsafe { (*gr).gr_gid })
}

/// Applies `PR_SET_NO_NEW_PRIVS` and best-effort Linux Landlock LSM rules:
/// - `rw_paths`: full read+write (data_dir, config parent dir, /tmp)
/// - `ro_media`: read-only file/dir access (media roots and allowed_parents)
/// - `ro_exec`: read+execute (system libs, /etc, /proc, ffmpeg/ffprobe dirs)
pub fn apply_sandbox(
    rw_paths: &[PathBuf],
    ro_media: &[PathBuf],
    ro_exec: &[PathBuf],
    log: &Logger,
) -> bool {
    let nnp = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if nnp != 0 {
        log.warn(
            "PR_SET_NO_NEW_PRIVS unavailable",
            &[("err", &std::io::Error::last_os_error())],
        );
    }

    let abi = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<LandlockRulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi < 1 {
        let err = std::io::Error::last_os_error();
        log.info(
            "landlock LSM unavailable on this kernel; continuing with NO_NEW_PRIVS only",
            &[("reason", &err)],
        );
        return false;
    }

    let attr = LandlockRulesetAttr {
        handled_access_fs: HANDLED_FS_V1,
    };
    let ruleset_fd = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0u32,
        )
    } as i32;
    if ruleset_fd < 0 {
        log.warn(
            "landlock_create_ruleset failed; continuing without Landlock",
            &[("err", &std::io::Error::last_os_error())],
        );
        return false;
    }

    let mut rules_added = 0usize;
    for p in rw_paths {
        if add_path_rule(ruleset_fd, p, HANDLED_FS_V1) {
            rules_added += 1;
        }
    }
    for p in ro_media {
        if add_path_rule(ruleset_fd, p, ACCESS_RO_MEDIA) {
            rules_added += 1;
        }
    }
    for p in ro_exec {
        if add_path_rule(ruleset_fd, p, ACCESS_RO_EXEC) {
            rules_added += 1;
        }
    }
    // ffmpeg/ffprobe need /dev/null and /dev/urandom.
    let _ = add_file_rule(
        ruleset_fd,
        Path::new("/dev/null"),
        LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE,
    );
    let _ = add_file_rule(
        ruleset_fd,
        Path::new("/dev/urandom"),
        LANDLOCK_ACCESS_FS_READ_FILE,
    );

    let rc = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) };
    unsafe { libc::close(ruleset_fd) };
    if rc != 0 {
        log.warn(
            "landlock_restrict_self failed; continuing without Landlock",
            &[("err", &std::io::Error::last_os_error())],
        );
        return false;
    }
    log.info(
        "landlock sandbox active (media read-only)",
        &[("abi", &abi), ("rules", &rules_added)],
    );
    true
}

fn add_path_rule(ruleset_fd: i32, path: &Path, access: u64) -> bool {
    if !path.exists() {
        return false;
    }
    let Ok(file) = open_path_fd(path) else {
        return false;
    };
    let effective = if path.is_dir() {
        access
    } else {
        access
            & (LANDLOCK_ACCESS_FS_EXECUTE
                | LANDLOCK_ACCESS_FS_READ_FILE
                | LANDLOCK_ACCESS_FS_WRITE_FILE)
    };
    let beneath = LandlockPathBeneathAttr {
        allowed_access: effective,
        parent_fd: file.as_raw_fd(),
    };
    let rc = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset_fd,
            LANDLOCK_RULE_PATH_BENEATH,
            &beneath as *const LandlockPathBeneathAttr,
            0u32,
        )
    };
    rc == 0
}

fn add_file_rule(ruleset_fd: i32, path: &Path, access: u64) -> bool {
    if !path.exists() {
        return false;
    }
    add_path_rule(ruleset_fd, path, access)
}

fn open_path_fd(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    // O_PATH avoids failing on execute-only parent dirs and never triggers write perms.
    use std::os::unix::fs::OpenOptionsExt;
    opts.custom_flags(libc::O_PATH | libc::O_CLOEXEC);
    opts.open(path).or_else(|_| {
        let c = CString::new(OsStr::as_bytes(path.as_os_str()))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul in path"))?;
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            use std::os::unix::io::FromRawFd;
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    })
}

/// Lowers CPU (`nice +10`) and disk I/O priority (`IOPRIO_CLASS_IDLE`, fallback best-effort 7)
/// for child `ffprobe`/`ffmpeg` processes. Safe to invoke inside `Command::pre_exec`.
pub fn lower_child_priority() {
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        let idle = IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT;
        if libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, idle) != 0 {
            let be_low = (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 7;
            let _ = libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, be_low);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn landlock_enforces_read_only_media_in_child() {
        // Test in a child process so we don't permanently restrict the unit test runner.
        if std::env::var("BEACON_TEST_LANDLOCK_CHILD").is_ok() {
            let rw = PathBuf::from(std::env::var("BEACON_TEST_RW").unwrap());
            let ro = PathBuf::from(std::env::var("BEACON_TEST_RO").unwrap());
            let log = Logger::discard();
            let active = apply_sandbox(
                std::slice::from_ref(&rw),
                std::slice::from_ref(&ro),
                &[],
                &log,
            );
            if !active {
                // Kernel doesn't support Landlock; exit 0 (graceful fallback verified).
                return;
            }
            fs::write(rw.join("ok.txt"), b"allowed").expect("rw dir should stay writable");
            assert!(
                fs::write(ro.join("blocked.txt"), b"nope").is_err(),
                "Landlock must block writes to read-only media dir"
            );
            assert!(fs::read_to_string(ro.join("existing.txt")).is_ok());
            return;
        }

        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let base = std::env::temp_dir().join(format!("beacon-landlock-{hex}"));
        let rw = base.join("data");
        let ro = base.join("media");
        fs::create_dir_all(&rw).unwrap();
        fs::create_dir_all(&ro).unwrap();
        fs::write(ro.join("existing.txt"), b"hello").unwrap();

        let status = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("sandbox::tests::landlock_enforces_read_only_media_in_child")
            .env("BEACON_TEST_LANDLOCK_CHILD", "1")
            .env("BEACON_TEST_RW", &rw)
            .env("BEACON_TEST_RO", &ro)
            .status()
            .unwrap();
        let _ = fs::remove_dir_all(&base);
        assert!(status.success(), "landlock child failed: {status}");
    }
}
