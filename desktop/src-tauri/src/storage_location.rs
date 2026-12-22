//! User-chosen save locations.
//!
//! - The **app folder** (resolved at start-up, see `lib.rs`) is fixed. It holds the CrispASR,
//!   llama.cpp and Python runtimes, temporary files and `storage.json`, the pointer to the other locations.
//! - The **recordings location** holds the database, recordings and exports. Default: the app
//!   folder (so existing installs keep working unchanged).
//! - The **models location** is `AppSettings::models_dir_override` (default `<app>/models`).
//!
//! Moving copies everything to the new place and verifies every file's size before switching;
//! the app then restarts. The old copy is deleted only on the next start, after the new location
//! opened successfully — the originals are never at risk (Verbatim First).

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const POINTER_FILE: &str = "storage.json";
/// What lives in a recordings location (relative to its root).
const RECORDINGS_ENTRIES: &[&str] = &["archive.sqlite3", "recordings", "exports"];
const SQLITE_SIDE_FILES: &[&str] = &["archive.sqlite3-wal", "archive.sqlite3-shm"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationKind {
    Recordings,
    Models,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cleanup {
    pub kind: LocationKind,
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pointer {
    /// Absolute recordings location; `None` = the app folder.
    pub recordings_dir: Option<String>,
    /// Old copies to delete once the app started from the new location.
    pub cleanup: Vec<Cleanup>,
}

pub fn read_pointer(app_dir: &Path) -> Pointer {
    fs::read(app_dir.join(POINTER_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_pointer(app_dir: &Path, p: &Pointer) -> io::Result<()> {
    crate::model_manager::write_json_atomic(&app_dir.join(POINTER_FILE), p)
}

/// Where the database and recordings live.
pub fn recordings_dir(app_dir: &Path) -> PathBuf {
    read_pointer(app_dir)
        .recordings_dir
        .filter(|d| Path::new(d).is_absolute())
        .map(PathBuf::from)
        .unwrap_or_else(|| app_dir.to_path_buf())
}

/// Reject targets that would lose or mix data: relative, the same place, nested in each other,
/// or an existing non-empty folder.
pub fn validate_target(current: &Path, target: &Path) -> Result<(), String> {
    validate_target_localized(current, target, "ja")
}

pub fn validate_target_localized(current: &Path, target: &Path, locale: &str) -> Result<(), String> {
    if !target.is_absolute() {
        return Err(crate::messages::absolute_path(locale).into());
    }
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_string();
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    let (cur, tgt) = (norm(current), norm(target));
    if cur == tgt {
        return Err(crate::messages::same_location(locale).into());
    }
    if tgt.starts_with(&format!("{cur}/")) || cur.starts_with(&format!("{tgt}/")) {
        return Err(crate::messages::nested_location(locale).into());
    }
    if target.exists() {
        let mut entries = fs::read_dir(target).map_err(|e| format!("cannot read {}: {}", target.display(), e))?;
        // A probe folder of ours can survive a locked file; it does not make the folder "used".
        if entries.any(|e| !e.is_ok_and(|e| is_own_probe(&e.path()))) {
            return Err(crate::messages::empty_folder(locale).into());
        }
    }
    Ok(())
}

const PROBE_PREFIX: &str = ".lectra-check-";
/// Written first, so a folder with data is only treated as ours when the app really made it.
const PROBE_MARKER: &str = ".probe";
/// Everything `check_recordings_target` can leave inside its probe folder.
const PROBE_FILES: &[&str] = &[PROBE_MARKER, "a.sqlite3", "a.sqlite3-wal", "a.sqlite3-shm", "a.sqlite3-journal", "b.sqlite3"];

/// A real folder named `.lectra-check-<uuid>` that is empty, or carries the marker and holds
/// nothing but the probe's own files.
/// Anything else belongs to the user and must not be touched.
fn is_own_probe(path: &Path) -> bool {
    let named = path
        .file_name()
        .and_then(|n| n.to_str()?.strip_prefix(PROBE_PREFIX))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
    let empty = || fs::read_dir(path).is_ok_and(|mut e| e.next().is_none());
    named
        && fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && (path.join(PROBE_MARKER).is_file() || empty())
        && fs::read_dir(path).is_ok_and(|mut entries| {
            entries.all(|e| {
                e.is_ok_and(|e| {
                    e.file_type().is_ok_and(|t| t.is_file())
                        && PROBE_FILES.iter().any(|name| e.file_name() == *name)
                })
            })
        })
}

/// Never recursive: a file that appeared meanwhile keeps the folder.
fn remove_probe(probe: &Path) {
    for name in PROBE_FILES.iter().filter(|name| **name != PROBE_MARKER) {
        let _ = fs::remove_file(probe.join(name));
    }
    if fs::read_dir(probe).is_ok_and(|e| e.count() <= 1) {
        let _ = fs::remove_file(probe.join(PROBE_MARKER));
    }
    let _ = fs::remove_dir(probe);
}

/// SQLite's WAL mode does not work over a network filesystem.
#[cfg(windows)]
fn is_network_location(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOTE: u32 = 4;
    let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let root = format!("{}:\\", letter as char);
            let wide: Vec<u16> = std::ffi::OsStr::new(&root).encode_wide().chain([0]).collect();
            // SAFETY: `wide` is a NUL-terminated string that outlives the call.
            unsafe { GetDriveTypeW(wide.as_ptr()) == DRIVE_REMOTE }
        }
        _ => false,
    }
}

#[cfg(unix)]
fn is_network_location(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: `path` is NUL-terminated and `info` is a plain C struct filled by the call.
    let info = unsafe {
        let mut info: libc::statfs = std::mem::zeroed();
        if libc::statfs(path.as_ptr(), &mut info) != 0 {
            return false;
        }
        info
    };
    #[cfg(target_os = "macos")]
    {
        info.f_flags & libc::MNT_LOCAL as u32 == 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        // NFS, CIFS, SMB2 (linux/magic.h).
        matches!(info.f_type as u32, 0x6969 | 0xFF53_4D42 | 0xFE53_4D42)
    }
}

/// Try what recording needs (path resolution, WAL database, rename) in the existing folder `target`.
fn check_recordings_target(target: &Path, locale: &str) -> Result<(), String> {
    if is_network_location(&fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf())) {
        return Err(crate::messages::network_location(locale).into());
    }
    for entry in fs::read_dir(target).into_iter().flatten().flatten() {
        if is_own_probe(&entry.path()) {
            remove_probe(&entry.path());
        }
    }
    let probe = target.join(format!("{PROBE_PREFIX}{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        fs::create_dir(&probe).map_err(|e| e.to_string())?;
        fs::write(probe.join(PROBE_MARKER), b"").map_err(|e| e.to_string())?;
        fs::canonicalize(&probe).map_err(|e| e.to_string())?;
        let db = rusqlite::Connection::open(probe.join("a.sqlite3")).map_err(|e| e.to_string())?;
        db.pragma_update(None, "journal_mode", "WAL").map_err(|e| e.to_string())?;
        db.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(1);").map_err(|e| e.to_string())?;
        db.close().map_err(|(_, e)| e.to_string())?;
        fs::rename(probe.join("a.sqlite3"), probe.join("b.sqlite3")).map_err(|e| e.to_string())
    })();
    remove_probe(&probe);
    result.map_err(|e| {
        eprintln!("[lectra] storage check failed: {}", crate::policy::redact_log_message(&e));
        crate::messages::unusable_location(locale).into()
    })
}

/// Recursive copy; returns the total bytes copied. Every file's size is verified.
fn copy_tree(src: &Path, dst: &Path) -> io::Result<u64> {
    if src.is_file() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        let n = fs::copy(src, dst)?;
        let expected = fs::metadata(src)?.len();
        if n != expected || fs::metadata(dst)?.len() != expected {
            return Err(io::Error::other(format!("size mismatch after copying {}", src.display())));
        }
        return Ok(n);
    }
    fs::create_dir_all(dst)?;
    let mut total = 0;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        total += copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
    }
    Ok(total)
}

/// Copy the recordings location (`checkpoint` must flush SQLite's WAL into the main file first)
/// and point the app at the copy. Takes effect on the next start.
pub fn move_recordings(app_dir: &Path, target: &Path, checkpoint: impl FnOnce() -> Result<(), String>) -> Result<u64, String> {
    move_recordings_localized(app_dir, target, checkpoint, "ja")
}

pub fn move_recordings_localized(app_dir: &Path, target: &Path, checkpoint: impl FnOnce() -> Result<(), String>, locale: &str) -> Result<u64, String> {
    let current = recordings_dir(app_dir);
    validate_target_localized(&current, target, locale)?;
    let existed = target.exists();
    fs::create_dir_all(target).map_err(|e| format!("cannot create {}: {}", target.display(), e))?;
    if let Err(e) = check_recordings_target(target, locale) {
        if !existed {
            let _ = fs::remove_dir(target); // only when still empty
        }
        return Err(e);
    }
    checkpoint()?;
    let mut total = 0;
    let copied = (|| -> io::Result<()> {
        for name in RECORDINGS_ENTRIES {
            let src = current.join(name);
            if src.exists() {
                total += copy_tree(&src, &target.join(name))?;
            }
        }
        Ok(())
    })();
    if let Err(e) = copied {
        let _ = remove_recordings_entries(target);
        return Err(crate::messages::copy_failed(locale, &e));
    }
    let mut p = read_pointer(app_dir);
    p.recordings_dir = Some(target.to_string_lossy().into_owned());
    p.cleanup.push(Cleanup { kind: LocationKind::Recordings, path: current.to_string_lossy().into_owned() });
    write_pointer(app_dir, &p).map_err(|e| e.to_string())?;
    Ok(total)
}

/// Copy the models folder. The caller then saves `models_dir_override = target` and only after
/// that queues the old folder with [`queue_cleanup`].
pub fn copy_models(current: &Path, target: &Path) -> Result<u64, String> {
    copy_models_localized(current, target, "ja")
}

pub fn copy_models_localized(current: &Path, target: &Path, locale: &str) -> Result<u64, String> {
    validate_target_localized(current, target, locale)?;
    let total = if current.exists() {
        copy_tree(current, target).map_err(|e| {
            let _ = fs::remove_dir_all(target);
            crate::messages::copy_failed(locale, &e)
        })?
    } else {
        fs::create_dir_all(target).map_err(|e| e.to_string())?;
        0
    };
    Ok(total)
}

/// Delete `path` on the next start (after the app runs from the new location).
pub fn queue_cleanup(app_dir: &Path, kind: LocationKind, path: &Path) -> Result<(), String> {
    let mut p = read_pointer(app_dir);
    p.cleanup.push(Cleanup { kind, path: path.to_string_lossy().into_owned() });
    write_pointer(app_dir, &p).map_err(|e| e.to_string())
}

fn remove_recordings_entries(root: &Path) -> io::Result<()> {
    for name in RECORDINGS_ENTRIES.iter().chain(SQLITE_SIDE_FILES) {
        let p = root.join(name);
        if p.is_dir() {
            fs::remove_dir_all(&p)?;
        } else if p.exists() {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

/// After the app opened its (new) locations: delete queued old copies. Never deletes a location
/// that is in use; only the entries Lectra itself created are removed.
pub fn run_cleanup(app_dir: &Path, active_recordings: &Path, active_models: &Path) {
    let mut p = read_pointer(app_dir);
    if p.cleanup.is_empty() {
        return;
    }
    let same = |a: &Path, b: &Path| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase();
    p.cleanup.retain(|c| {
        let path = Path::new(&c.path);
        let result = match c.kind {
            LocationKind::Recordings if !same(path, active_recordings) => remove_recordings_entries(path),
            LocationKind::Models if !same(path, active_models) && path.exists() => fs::remove_dir_all(path),
            _ => Ok(()),
        };
        result.is_err() // keep only what could not be removed (retry next start)
    });
    let _ = write_pointer(app_dir, &p);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_probe_leftovers_are_ignored_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let (cur, target) = (d.path().join("cur"), d.path().join("new"));
        let own = target.join(format!("{PROBE_PREFIX}{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&own).unwrap();
        fs::write(own.join(PROBE_MARKER), b"").unwrap();
        fs::write(own.join("a.sqlite3"), b"x").unwrap();
        validate_target(&cur, &target).unwrap();
        check_recordings_target(&target, "ja").unwrap();
        assert!(!own.exists());

        for name in [format!("{PROBE_PREFIX}notes"), format!("{PROBE_PREFIX}{}", uuid::Uuid::new_v4())] {
            let user = target.join(name);
            fs::create_dir_all(&user).unwrap();
            fs::write(user.join("thesis.txt"), b"x").unwrap();
            fs::write(user.join("a.sqlite3"), b"x").unwrap();
            assert!(validate_target(&cur, &target).is_err());
            check_recordings_target(&target, "ja").unwrap();
            assert!(user.join("thesis.txt").exists() && user.join("a.sqlite3").exists());
            fs::remove_dir_all(&user).unwrap();
        }
    }

    #[test]
    fn a_database_without_the_probe_marker_is_the_users() {
        let d = tempfile::tempdir().unwrap();
        let (cur, target) = (d.path().join("cur"), d.path().join("new"));
        let user = target.join(format!("{PROBE_PREFIX}{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&user).unwrap();
        fs::write(user.join("a.sqlite3"), b"x").unwrap();
        assert!(validate_target(&cur, &target).is_err());
        check_recordings_target(&target, "ja").unwrap();
        assert_eq!(fs::read(user.join("a.sqlite3")).unwrap(), b"x");
    }

    #[test]
    fn rejects_same_nested_and_non_empty_targets() {
        let d = tempfile::tempdir().unwrap();
        let cur = d.path().join("cur");
        fs::create_dir_all(&cur).unwrap();
        assert!(validate_target(&cur, Path::new("relative")).is_err());
        assert!(validate_target(&cur, &cur).is_err());
        assert!(validate_target(&cur, &cur.join("inner")).is_err());
        assert!(validate_target(&cur, d.path()).is_err());
        let full = d.path().join("full");
        fs::create_dir_all(&full).unwrap();
        fs::write(full.join("x"), b"x").unwrap();
        assert!(validate_target(&cur, &full).is_err());
        assert!(validate_target(&cur, &d.path().join("new")).is_ok());
    }

    #[test]
    fn move_recordings_copies_points_and_cleans_up_on_next_start() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        fs::create_dir_all(app.join("recordings/s1/audio/zoom")).unwrap();
        fs::create_dir_all(app.join("runtimes")).unwrap();
        fs::write(app.join("archive.sqlite3"), b"db").unwrap();
        fs::write(app.join("recordings/s1/audio/zoom/c.wav"), vec![7u8; 1000]).unwrap();
        fs::write(app.join("runtimes/keep"), b"engine").unwrap();
        let target = d.path().join("elsewhere");

        let mut checkpointed = false;
        let n = move_recordings(&app, &target, || {
            checkpointed = true;
            Ok(())
        })
        .unwrap();
        assert!(checkpointed);
        assert_eq!(n, 1002);
        assert_eq!(recordings_dir(&app), target);
        // the original is untouched until the next start
        assert!(app.join("recordings/s1/audio/zoom/c.wav").exists());
        assert_eq!(fs::read(target.join("recordings/s1/audio/zoom/c.wav")).unwrap().len(), 1000);

        run_cleanup(&app, &target, &app.join("models"));
        assert!(!app.join("archive.sqlite3").exists());
        assert!(!app.join("recordings").exists());
        assert!(app.join("runtimes/keep").exists(), "app-folder files are never touched");
        assert!(read_pointer(&app).cleanup.is_empty());
        assert!(target.join("archive.sqlite3").exists());
    }

    #[test]
    fn target_check_leaves_nothing_behind_and_rejects_read_only() {
        let d = tempfile::tempdir().unwrap();
        check_recordings_target(d.path(), "ja").unwrap();
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
        assert!(check_recordings_target(&d.path().join("missing"), "en").unwrap_err().contains("another drive"));
    }

    #[test]
    fn move_models_copies_and_queues_old_folder() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let old = app.join("models");
        fs::create_dir_all(old.join("m")).unwrap();
        fs::write(old.join("m/w.gguf"), vec![1u8; 500]).unwrap();
        let target = d.path().join("big-disk/models");
        assert_eq!(copy_models(&old, &target).unwrap(), 500);
        assert!(old.join("m/w.gguf").exists());
        queue_cleanup(&app, LocationKind::Models, &old).unwrap();
        run_cleanup(&app, &app, &target);
        assert!(!old.exists());
        assert_eq!(fs::read(target.join("m/w.gguf")).unwrap().len(), 500);
    }

    #[test]
    fn cleanup_never_deletes_the_active_location() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().to_path_buf();
        fs::write(app.join("archive.sqlite3"), b"db").unwrap();
        let p = Pointer { recordings_dir: None, cleanup: vec![Cleanup { kind: LocationKind::Recordings, path: app.to_string_lossy().into_owned() }] };
        write_pointer(&app, &p).unwrap();
        run_cleanup(&app, &app, &app.join("models"));
        assert!(app.join("archive.sqlite3").exists());
    }
}
