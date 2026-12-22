//! Provision isolated Python environments only on explicit setup / model download.
use crate::asr_runtime::{hidden_command, run_cancellable};
use crate::commands::{blocking, lock};
use crate::model_manager::{sha256_file, DownloadBody, HttpDownloader, ModelDownloader};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, TryLockError,
    },
    time::Duration,
};

#[cfg(windows)]
const UV: (&str, &str) = (
    "https://files.pythonhosted.org/packages/11/0b/50e13ebc1eedb36d88524b7740f78351be33213073e3faf81ac8925d0c6e/uv-0.9.18-py3-none-win_amd64.whl",
    "c82b0e2e36b33e2146fba5f0ae6906b9679b3b5fe6a712e5d624e45e441e58e9",
);
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const UV: (&str, &str) = (
    "https://files.pythonhosted.org/packages/b7/0b/9487d83adf5b7fd1e20ced33f78adf84cb18239c3d7e91f224cedba46c08/uv-0.9.18-py3-none-macosx_11_0_arm64.whl",
    "cf33f4146fd97e94cdebe6afc5122208eea8c55b65ca4127f5a5643c9717c8b8",
);
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const UV: (&str, &str) = (
    "https://files.pythonhosted.org/packages/81/b1/b0e5808e05acb54aa118c625d9f7b117df614703b0cbb89d419d03d117f3/uv-0.9.18-py3-none-macosx_10_12_x86_64.whl",
    "d91abfd2649987996e3778729140c305ef0f6ff5909f55aac35c3c372544a24f",
);
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const UV: (&str, &str) = (
    "https://files.pythonhosted.org/packages/31/91/1042d0966a30e937df500daed63e1f61018714406ce4023c8a6e6d2dcf7c/uv-0.9.18-py3-none-manylinux_2_17_x86_64.manylinux2014_x86_64.whl",
    "3332188fd8d96a68e5001409a52156dced910bf1bc41ec3066534cffcd46eb68",
);
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const UV: (&str, &str) = (
    "https://files.pythonhosted.org/packages/58/92/c8f7ae8900eff8e4ce1f7826d2e1e2ad5a95a5f141abdb539865aff79930/uv-0.9.18-py3-none-manylinux_2_17_aarch64.manylinux2014_aarch64.musllinux_1_1_aarch64.whl",
    "edf965e9a5c55f74020ac82285eb0dfe7fac4f325ad0a7afc816290269ecfec1",
);

fn root(app: &Path, moon: bool) -> PathBuf {
    app.join(if moon {
        "moonshine-python-v1"
    } else {
        "worker-python-v1"
    })
}

pub fn python(app: &Path, moon: bool) -> PathBuf {
    root(app, moon).join(if cfg!(windows) {
        "env/Scripts/python.exe"
    } else {
        "env/bin/python"
    })
}

fn run(cmd: &mut Command, cancel: &AtomicBool) -> Result<(), String> {
    let out = run_cancellable(cmd, Duration::from_secs(600), cancel)?;
    if out.success {
        Ok(())
    } else {
        Err(out.stderr.trim().to_owned())
    }
}

/// Save `body` to `path`. Setting `cancel` interrupts even a stalled read by killing the transfer.
fn save_body(mut body: Box<dyn DownloadBody>, path: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let done = AtomicBool::new(false);
    let abort = body.abort_handle();
    let copied = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    if let Some(abort) = &abort {
                        abort();
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let copied = fs::File::create(path).and_then(|mut file| std::io::copy(&mut body, &mut file));
        done.store(true, Ordering::Relaxed);
        copied
    });
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    copied.map(|_| ()).map_err(|e| e.to_string())
}

fn install(app: &Path, moon: bool, cancel: &AtomicBool, progress: impl Fn(u8)) -> Result<(), String> {
    let dir = root(app, moon);
    let io = |e: std::io::Error| e.to_string();
    fs::create_dir_all(&dir).map_err(io)?;
    let tmp = tempfile::tempdir_in(&dir).map_err(io)?;
    let archive = tmp.path().join("uv.whl");
    progress(0);
    let body = HttpDownloader {
        max_filesize_bytes: 40_000_000,
        ..Default::default()
    }
    .open(UV.0)?;
    save_body(body, &archive, cancel)?;
    if sha256_file(&archive).map_err(io)?.0 != UV.1 {
        return Err("uv SHA-256 mismatch".into());
    }
    let exe = if cfg!(windows) { "uv.exe" } else { "uv" };
    extract_uv(&archive, &format!("uv-0.9.18.data/scripts/{exe}"), &tmp.path().join(exe))?;
    let uv = || {
        let mut cmd = hidden_command(tmp.path().join(exe));
        cmd.current_dir(tmp.path())
            .env("UV_PYTHON_INSTALL_DIR", dir.join("python"))
            // `--native-tls`: trust the OS store, so school / company TLS inspection works.
            .args(["--no-config", "--no-cache", "--native-tls"]);
        cmd
    };
    progress(1);
    // From here on the environment is modified: an interrupted install must not look complete.
    match fs::remove_file(dir.join("ready")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
        _ => {}
    }
    if dir.join("python").exists() {
        run(uv().args([
            "python",
            "install",
            "3.12.12",
            "--no-bin",
            "--no-registry",
            "--reinstall",
        ]), cancel)?;
    }
    run(uv()
        .args([
            "venv",
            "--managed-python",
            "--python",
            "3.12.12",
            "--allow-existing",
        ])
        .arg(dir.join("env")), cancel)?;
    progress(2);
    let requirements = if moon {
        include_str!("moonshine-requirements.txt")
    } else {
        include_str!("worker-requirements.txt")
    };
    let file = tmp.path().join("requirements.txt");
    fs::write(&file, requirements).map_err(io)?;
    let interpreter = python(app, moon);
    run(uv()
        .args(["pip", "install", "--python"])
        .arg(&interpreter)
        .args([
            "--require-hashes",
            "--only-binary",
            ":all:",
            "--reinstall",
            "-r",
        ])
        .arg(file), cancel)?;
    progress(3);
    run(hidden_command(interpreter).args([
        "-I",
        "-c",
        if moon {
            "import moonshine_voice"
        } else {
            "import pydantic"
        },
    ]), cancel)?;
    if moon {
        fs::write(dir.join("ready"), requirements).map_err(io)?;
    }
    Ok(())
}

/// Pinned packages (`name==version ; marker`) of a requirements file, without the wheel hashes.
fn pinned_packages(requirements: &str) -> Vec<&str> {
    requirements
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with([' ', '\t', '#']))
        .map(|line| line.trim_end_matches('\\').trim())
        .collect()
}

/// Take the `uv` executable out of its wheel (a zip archive).
fn extract_uv(wheel: &Path, entry: &str, target: &Path) -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    let mut zip = zip::ZipArchive::new(fs::File::open(wheel).map_err(io)?).map_err(|e| e.to_string())?;
    let mut source = zip.by_name(entry).map_err(|e| e.to_string())?;
    let mut out = fs::File::create(target).map_err(io)?;
    std::io::copy(&mut source, &mut out).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        out.set_permissions(fs::Permissions::from_mode(0o755)).map_err(io)?;
    }
    Ok(())
}

/// The installed runtime has the packages this version needs. Hashes were checked on install and
/// are not compared: listing wheels for another OS must not invalidate a working runtime.
pub fn moonshine_installed(app: &Path) -> bool {
    python(app, true).is_file()
        && fs::read_to_string(root(app, true).join("ready")).is_ok_and(|ready| {
            pinned_packages(&ready) == pinned_packages(include_str!("moonshine-requirements.txt"))
        })
}

/// Why the pinned Moonshine wheels cannot run on `os`/`arch` (with the macOS version), if so.
/// `moonshine-voice` 0.1.6 ships only `macosx_15_0_arm64`, `win_amd64` and manylinux
/// (x86_64 glibc 2.34+, aarch64 2.31+) wheels; failing early gives a clear message instead of a
/// cryptic resolver error. Pure, for tests.
#[cfg(test)]
pub fn moonshine_platform_issue(os: &str, arch: &str, macos_version: Option<&str>) -> Option<String> {
    moonshine_platform_issue_localized(os, arch, macos_version, "ja")
}

pub fn moonshine_platform_issue_localized(os: &str, arch: &str, macos_version: Option<&str>, locale: &str) -> Option<String> {
    match (os, arch) {
        ("macos", "aarch64") => match macos_version {
            Some(v) if !crate::model_manager::macos_at_least(v, 15, 0) => Some(crate::messages::mac_version(locale, &v)),
            _ => None,
        },
        ("macos", _) => Some(
            crate::messages::intel_unsupported(locale).into(),
        ),
        ("windows", "x86_64") | ("linux", "x86_64") | ("linux", "aarch64") => None,
        (os, arch) => Some(crate::messages::platform_unsupported(locale, &os, &arch)),
    }
}

#[cfg(test)]
pub fn ensure_moonshine(app: &Path, cancel: &AtomicBool) -> Result<(), String> {
    ensure_moonshine_localized(app, cancel, "ja")
}

pub fn ensure_moonshine_localized(app: &Path, cancel: &AtomicBool, locale: &str) -> Result<(), String> {
    let macos_version = if cfg!(target_os = "macos") { crate::model_manager::os_version() } else { None };
    if let Some(issue) =
        moonshine_platform_issue_localized(std::env::consts::OS, std::env::consts::ARCH, macos_version.as_deref(), locale)
    {
        return Err(issue);
    }
    crate::asr_runtime::require_vc_runtime(true)?;
    static INSTALL: Mutex<()> = Mutex::new(());
    let _guard = loop {
        match INSTALL.try_lock() {
            Ok(guard) => break guard,
            Err(TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(TryLockError::WouldBlock) if cancel.load(Ordering::Relaxed) => return Err("cancelled".into()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    if moonshine_installed(app)
    {
        let check = run(hidden_command(python(app, true)).args(["-I", "-c", "import moonshine_voice"]), cancel);
        if check.is_ok() || cancel.load(Ordering::Relaxed) {
            return check;
        }
    }
    install(app, true, cancel, |_| {})
}

#[tauri::command]
pub async fn install_python_runtime(
    app: tauri::AppHandle,
    progress: tauri::ipc::Channel<u8>,
) -> Result<(), String> {
    blocking(app, move |s| {
        let mut worker = lock(&s.worker);
        worker.reset();
        install(&s.app_dir, false, &AtomicBool::new(false), |stage| {
            let _ = progress.send(stage);
        })?;
        worker.health().map(|_| ()).map_err(|e| e.to_string())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_interrupts_a_stalled_download() {
        struct Stalled(std::sync::mpsc::Receiver<()>, crate::model_manager::AbortHandle);
        impl std::io::Read for Stalled {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                let _ = self.0.recv_timeout(Duration::from_secs(30));
                Ok(0)
            }
        }
        impl DownloadBody for Stalled {
            fn abort_handle(&self) -> Option<crate::model_manager::AbortHandle> {
                Some(self.1.clone())
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let body = Stalled(rx, std::sync::Arc::new(move || { let _ = lock(&tx).send(()); }));
        let dir = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            save_body(Box::new(body), &dir.path().join("f"), &cancel)
        });
        assert_eq!(result.unwrap_err(), "cancelled");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_kills_a_running_step() {
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            run(Command::new("sleep").arg("30"), &cancel)
        });
        assert_eq!(result.unwrap_err(), "cancelled");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn moonshine_runtime_survives_hash_only_changes() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path();
        let interpreter = python(app, true);
        fs::create_dir_all(interpreter.parent().unwrap()).unwrap();
        fs::write(&interpreter, b"").unwrap();
        let current = include_str!("moonshine-requirements.txt");
        assert!(pinned_packages(current).contains(&"moonshine-voice==0.1.6"));
        let ready = root(app, true).join("ready");

        // Recorded by a version that listed fewer hashes.
        let fewer: String = pinned_packages(current).iter().map(|p| format!("{p} \\\n    --hash=sha256:00\n")).collect();
        fs::write(&ready, &fewer).unwrap();
        assert!(moonshine_installed(app));

        fs::write(&ready, fewer.replace("moonshine-voice==0.1.6", "moonshine-voice==0.1.5")).unwrap();
        assert!(!moonshine_installed(app));
        fs::write(&ready, "").unwrap();
        assert!(!moonshine_installed(app));
    }

    #[test]
    fn moonshine_platform_gate_matches_published_wheels() {
        assert!(moonshine_platform_issue("macos", "aarch64", Some("15.0")).is_none());
        assert!(moonshine_platform_issue("macos", "aarch64", Some("26.1")).is_none());
        assert!(moonshine_platform_issue("macos", "aarch64", None).is_none(), "unknown version: let uv decide");
        assert!(moonshine_platform_issue("macos", "aarch64", Some("14.6")).unwrap().contains("macOS 15"));
        assert!(moonshine_platform_issue("macos", "x86_64", Some("15.1")).unwrap().contains("Intel"));
        for (os, arch) in [("windows", "x86_64"), ("linux", "x86_64"), ("linux", "aarch64")] {
            assert!(moonshine_platform_issue(os, arch, None).is_none(), "{os}/{arch}");
        }
        assert!(moonshine_platform_issue("windows", "aarch64", None).is_some());
    }
    #[test]
    fn packaged_worker_never_uses_path_or_uv_cache() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path();
        let worker = app.join("worker");
        fs::create_dir_all(worker.join("vendor/lectra_core")).unwrap();
        let config = crate::worker_bridge::WorkerConfig::for_app(&worker, app);
        assert_eq!(Path::new(&config.program), python(app, false));
        let mut bridge = crate::worker_bridge::WorkerBridge::new(config);
        for _ in 0..5 {
            assert!(bridge
                .health()
                .unwrap_err()
                .to_string()
                .contains("LECTRA_RUNTIME_MISSING"));
        }
        assert_eq!(bridge.status().restarts, 0);
        assert!(!moonshine_installed(app));
        assert_ne!(python(app, true), python(app, false));
    }

    #[test]
    #[ignore = "downloads Python and wheels into a temporary directory"]
    fn provision_and_repair() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path();
        install(app, false, &AtomicBool::new(false), |_| {}).unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../worker");
        let mut config = crate::worker_bridge::WorkerConfig::bundled(&src, app);
        config
            .env
            .iter_mut()
            .find(|(key, _)| key == "PYTHONPATH")
            .unwrap()
            .1 = std::env::join_paths([src.join("src"), src.join("../../shared/python/src")])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut bridge = crate::worker_bridge::WorkerBridge::new(config);
        bridge.health().unwrap();
        bridge.reset();
        install(app, false, &AtomicBool::new(false), |_| {}).unwrap();
        bridge.health().unwrap();
        ensure_moonshine(app, &AtomicBool::new(false)).unwrap();
        assert!(moonshine_installed(app));
    }
}
