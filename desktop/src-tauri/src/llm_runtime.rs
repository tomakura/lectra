//! Built-in local LLM: the llama.cpp `llama-server` runtime (SPEC-01 §5).
//!
//! Like CrispASR, the binary is not bundled. The user installs it on request: a pinned llama.cpp
//! release asset is downloaded from GitHub, checked against its published size and SHA-256, and
//! extracted under `<data_dir>/runtimes/llama.cpp-<build>/<variant>/`.
//!
//! Variants: Windows x64 and Linux x64 / ARM64 with Vulkan (when a Vulkan loader is present) or CPU,
//! macOS Apple Silicon (Metal) and Intel.
//!
//! `ensure_server` starts `llama-server` for one GGUF model as a hidden child bound to
//! 127.0.0.1 on a free port with a random API key, and waits until the model is loaded. The
//! server is reused while the model stays the same, stopped after `IDLE_TIMEOUT` without use
//! (to free GPU memory for transcription) and when Lectra exits.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::asr_runtime::{extract_archive, RuntimeInstallState};
use crate::crispasr_engine::ServerProcess;
use crate::model_manager::{loopback_request, parse_loopback_http, write_json_atomic, AbortHandle, ModelDownloader};

/// llama.cpp release build (the binaries of stable v1.1.1).
pub const LLAMA_CPP_BUILD: &str = "b12977";
const RELEASE_BASE_URL: &str = "https://github.com/ggml-org/llama.cpp/releases/download/b12977";
const MANIFEST_FILE: &str = "lectra-runtime.json";
const CURRENT_FILE: &str = "current.json";
const STAGING_PREFIX: &str = ".staging-";
const READ_BUF: usize = 256 * 1024;
/// Context window given to the server (the worker splits longer transcripts).
pub const CONTEXT_TOKENS: u32 = 16384;
const LOAD_TIMEOUT: Duration = Duration::from_secs(300);
const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LlamaVariant {
    #[serde(rename = "windows-vulkan")]
    WindowsVulkan,
    #[serde(rename = "windows-cpu")]
    WindowsCpu,
    #[serde(rename = "macos-arm64")]
    MacosArm64,
    #[serde(rename = "macos-x86_64")]
    MacosX86_64,
    #[serde(rename = "linux-vulkan")]
    LinuxVulkan,
    #[serde(rename = "linux-cpu")]
    LinuxCpu,
    #[serde(rename = "linux-vulkan-arm64")]
    LinuxVulkanArm64,
    #[serde(rename = "linux-arm64")]
    LinuxArm64,
}

pub(crate) struct LlamaAsset {
    pub file_name: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

impl LlamaVariant {
    pub fn id(self) -> &'static str {
        match self {
            Self::WindowsVulkan => "windows-vulkan",
            Self::WindowsCpu => "windows-cpu",
            Self::MacosArm64 => "macos-arm64",
            Self::MacosX86_64 => "macos-x86_64",
            Self::LinuxVulkan => "linux-vulkan",
            Self::LinuxCpu => "linux-cpu",
            Self::LinuxVulkanArm64 => "linux-vulkan-arm64",
            Self::LinuxArm64 => "linux-arm64",
        }
    }

    pub(crate) fn asset(self) -> LlamaAsset {
        match self {
            Self::WindowsVulkan => LlamaAsset {
                file_name: "llama-b12977-bin-win-vulkan-x64.zip",
                bytes: 38_599_391,
                sha256: "7eb25d19b6279242eadcd6bca45a1ffb2660b7de7fe074014ae6e2dc739c511f",
            },
            Self::WindowsCpu => LlamaAsset {
                file_name: "llama-b12977-bin-win-cpu-x64.zip",
                bytes: 25_598_865,
                sha256: "1c61e1b217253870cd32b1f8b066c8d9873776b30a3f26720f33468361dd78f8",
            },
            Self::MacosArm64 => LlamaAsset {
                file_name: "llama-b12977-bin-macos-arm64.tar.gz",
                bytes: 17_066_377,
                sha256: "3eca6041c3a4e1a42c56136c34b88c55f5dc52028b8947f3e688548de1d7b1c9",
            },
            Self::MacosX86_64 => LlamaAsset {
                file_name: "llama-b12977-bin-macos-x64.tar.gz",
                bytes: 12_780_508,
                sha256: "3c8fd1a9910907f13bb47481499222bad2ad47d23772347cb1c16663ace83a0f",
            },
            Self::LinuxVulkan => LlamaAsset {
                file_name: "llama-b12977-bin-ubuntu-vulkan-x64.tar.gz",
                bytes: 36_505_403,
                sha256: "0c594d3959fc30b3bec61f7a6a488552bc78d97f3793ebd9e96400a4c168381a",
            },
            Self::LinuxCpu => LlamaAsset {
                file_name: "llama-b12977-bin-ubuntu-x64.tar.gz",
                bytes: 23_770_604,
                sha256: "59087e9af2e630a53bc41949c297b69a34d8c2b5aa6b60e1aa1fe11804d0a76b",
            },
            Self::LinuxVulkanArm64 => LlamaAsset {
                file_name: "llama-b12977-bin-ubuntu-vulkan-arm64.tar.gz",
                bytes: 29_302_450,
                sha256: "de471cf4f19b56cf41e08ea224ab821977a5d04073e493719e1b37fea0148611",
            },
            Self::LinuxArm64 => LlamaAsset {
                file_name: "llama-b12977-bin-ubuntu-arm64.tar.gz",
                bytes: 19_314_037,
                sha256: "529eec8ca95e3efda5bfe0adc5d9b14ea034dfeb43d6916028f75e74aa071b8d",
            },
        }
    }

    /// The CPU build to use when this Vulkan build does not work on the machine.
    fn cpu_fallback(self) -> Option<Self> {
        match self {
            Self::WindowsVulkan => Some(Self::WindowsCpu),
            Self::LinuxVulkan => Some(Self::LinuxCpu),
            Self::LinuxVulkanArm64 => Some(Self::LinuxArm64),
            _ => None,
        }
    }

    fn exe_name(self) -> &'static str {
        match self {
            Self::WindowsVulkan | Self::WindowsCpu => "llama-server.exe",
            Self::MacosArm64
            | Self::MacosX86_64
            | Self::LinuxVulkan
            | Self::LinuxCpu
            | Self::LinuxVulkanArm64
            | Self::LinuxArm64 => "llama-server",
        }
    }
}

/// The variant for this machine (`None` = no llama.cpp build is offered for it).
pub fn detect_variant() -> Option<LlamaVariant> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let vulkan = crate::asr_runtime::system32().join("vulkan-1.dll").is_file();
        Some(if vulkan { LlamaVariant::WindowsVulkan } else { LlamaVariant::WindowsCpu })
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some(LlamaVariant::MacosArm64)
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Some(LlamaVariant::MacosX86_64)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let vulkan = crate::asr_runtime::has_linux_vulkan_loader();
        Some(if vulkan { LlamaVariant::LinuxVulkan } else { LlamaVariant::LinuxCpu })
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        let vulkan = crate::asr_runtime::has_linux_vulkan_loader();
        Some(if vulkan { LlamaVariant::LinuxVulkanArm64 } else { LlamaVariant::LinuxArm64 })
    }
    #[cfg(not(any(
        all(windows, target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

fn runtime_root(data_dir: &Path) -> PathBuf {
    data_dir.join("runtimes").join(format!("llama.cpp-{}", LLAMA_CPP_BUILD))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    variant: LlamaVariant,
    build: String,
    sha256: String,
    bytes: u64,
    exe: String,
    installed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CurrentPointer {
    variant: LlamaVariant,
    /// Set only after the Vulkan build failed and this CPU build loaded the model instead.
    #[serde(default)]
    fallback: bool,
}

/// The installed `llama-server` executable, if any.
pub fn installed_exe(data_dir: &Path) -> Option<PathBuf> {
    installed(data_dir).map(|(_, exe)| exe)
}

fn installed(data_dir: &Path) -> Option<(LlamaVariant, PathBuf)> {
    let root = runtime_root(data_dir);
    let current: CurrentPointer = serde_json::from_slice(&fs::read(root.join(CURRENT_FILE)).ok()?).ok()?;
    Some((current.variant, variant_exe(&root, current.variant)?))
}

/// The downloaded executable of `variant`, whether or not it is the selected one.
fn variant_exe(root: &Path, variant: LlamaVariant) -> Option<PathBuf> {
    let dir = root.join(variant.id());
    let manifest: Manifest = serde_json::from_slice(&fs::read(dir.join(MANIFEST_FILE)).ok()?).ok()?;
    let exe = dir.join(&manifest.exe);
    exe.is_file().then_some(exe)
}

fn fell_back(data_dir: &Path) -> bool {
    let current = fs::read(runtime_root(data_dir).join(CURRENT_FILE)).ok();
    current.and_then(|b| serde_json::from_slice::<CurrentPointer>(&b).ok()).is_some_and(|c| c.fallback)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmRuntimeStatus {
    pub state: RuntimeInstallState,
    pub build: String,
    /// This OS has a llama.cpp build we can install.
    pub supported: bool,
    /// Installed variant, or the one being installed / that would be installed.
    pub variant: Option<LlamaVariant>,
    /// The Vulkan build did not work on this machine, so the CPU build is installed instead.
    pub cpu_fallback: bool,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub error: Option<String>,
}

/// A started `llama-server` the caller may send requests to.
#[derive(Debug, Clone)]
pub struct LlmEndpoint {
    pub base_url: String,
    pub api_key: String,
}

/// Keeps the server from being stopped as idle while a request runs.
pub struct LlmLease {
    runtime: Arc<LlmRuntime>,
}

impl Drop for LlmLease {
    fn drop(&mut self) {
        self.runtime.in_use.fetch_sub(1, Ordering::SeqCst);
        *lock(&self.runtime.last_used) = Instant::now();
    }
}

struct Running {
    process: ServerProcess,
    model: PathBuf,
    endpoint: LlmEndpoint,
}

enum Failure {
    Failed(String),
    Cancelled,
}

struct Inner {
    state: RuntimeInstallState,
    variant: Option<LlamaVariant>,
    downloaded: u64,
    error: Option<String>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

pub struct LlmRuntime {
    data_dir: PathBuf,
    downloader: Arc<dyn ModelDownloader>,
    inner: Mutex<Inner>,
    abort: Mutex<Option<AbortHandle>>,
    server: Mutex<Option<Running>>,
    in_use: AtomicUsize,
    last_used: Mutex<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl LlmRuntime {
    pub fn new(data_dir: impl Into<PathBuf>, downloader: Arc<dyn ModelDownloader>) -> Arc<Self> {
        let data_dir = data_dir.into();
        if let Ok(items) = fs::read_dir(runtime_root(&data_dir)) {
            for it in items.flatten() {
                if it.file_name().to_string_lossy().starts_with(STAGING_PREFIX) {
                    let _ = fs::remove_dir_all(it.path());
                }
            }
        }
        let me = Arc::new(Self {
            data_dir,
            downloader,
            inner: Mutex::new(Inner {
                state: RuntimeInstallState::NotInstalled,
                variant: None,
                downloaded: 0,
                error: None,
                cancel: Arc::new(AtomicBool::new(false)),
                handle: None,
            }),
            abort: Mutex::new(None),
            server: Mutex::new(None),
            in_use: AtomicUsize::new(0),
            last_used: Mutex::new(Instant::now()),
        });
        let weak = Arc::downgrade(&me);
        let _ = thread::Builder::new().name("lectra-llm-idle".into()).spawn(move || idle_reaper(weak));
        me
    }

    pub fn status(&self) -> LlmRuntimeStatus {
        let i = lock(&self.inner);
        let current = installed(&self.data_dir).map(|(variant, _)| variant);
        let busy = i.state.is_active() || i.handle.as_ref().is_some_and(|h| !h.is_finished());
        let state = if busy {
            i.state
        } else if current.is_some() {
            RuntimeInstallState::Installed
        } else if i.state == RuntimeInstallState::Installed {
            RuntimeInstallState::NotInstalled
        } else {
            i.state
        };
        let variant = if busy { i.variant } else { current.or(i.variant) }.or_else(detect_variant);
        LlmRuntimeStatus {
            state,
            build: LLAMA_CPP_BUILD.into(),
            supported: detect_variant().is_some(),
            variant,
            cpu_fallback: current.is_some() && fell_back(&self.data_dir),
            downloaded_bytes: i.downloaded,
            total_bytes: variant.map_or(0, |v| v.asset().bytes),
            error: i.error.clone(),
        }
    }

    /// Install the runtime for this machine in the background. An install already running (or
    /// a runtime already installed) is left alone.
    pub fn start_install(self: &Arc<Self>) -> Result<LlmRuntimeStatus, String> {
        self.start_install_localized("ja")
    }

    pub fn start_install_localized(self: &Arc<Self>, locale: &str) -> Result<LlmRuntimeStatus, String> {
        let variant = detect_variant().ok_or(crate::messages::builtin_unsupported(locale))?;
        if installed_exe(&self.data_dir).is_some() {
            return Ok(self.status()); // possibly the CPU fallback: keep it
        }
        self.start_install_from(variant, format!("{}/{}", RELEASE_BASE_URL, variant.asset().file_name))
    }

    pub(crate) fn start_install_from(self: &Arc<Self>, variant: LlamaVariant, url: String) -> Result<LlmRuntimeStatus, String> {
        if installed(&self.data_dir).is_some_and(|(current, _)| current == variant) {
            return Ok(self.status());
        }
        {
            let mut inner = lock(&self.inner);
            if inner.state.is_active() || inner.handle.as_ref().is_some_and(|h| !h.is_finished()) {
                drop(inner);
                return Ok(self.status());
            }
            inner.state = RuntimeInstallState::Downloading;
            inner.variant = Some(variant);
            inner.downloaded = 0;
            inner.error = None;
            let cancel = Arc::new(AtomicBool::new(false));
            inner.cancel = cancel.clone();
            let me = Arc::clone(self);
            inner.handle = Some(thread::spawn(move || {
                let result = me.install(variant, &url, &cancel);
                let mut i = lock(&me.inner);
                match result {
                    Ok(()) => i.state = RuntimeInstallState::Installed,
                    Err(Failure::Cancelled) => {
                        i.state = RuntimeInstallState::Cancelled;
                        i.downloaded = 0;
                    }
                    Err(Failure::Failed(m)) => {
                        i.state = RuntimeInstallState::Failed;
                        i.error = Some(crate::policy::redact_log_message(&m));
                    }
                }
            }));
        }
        Ok(self.status())
    }

    /// The installed `llama-server`, installing the runtime first when a built-in model is
    /// already on disk but the engine is not (e.g. the model was fetched from the model list).
    fn ensure_installed(self: &Arc<Self>, timeout: Duration) -> Result<PathBuf, String> {
        if let Some(exe) = installed_exe(&self.data_dir) {
            return Ok(exe);
        }
        self.start_install()?;
        let st = self.wait(timeout);
        installed_exe(&self.data_dir).ok_or_else(|| {
            format!(
                "built-in AI engine (llama.cpp) is not installed: {}",
                st.error.unwrap_or_else(|| format!("install {:?}", st.state))
            )
        })
    }

    pub fn cancel(&self) -> LlmRuntimeStatus {
        lock(&self.inner).cancel.store(true, Ordering::SeqCst);
        if let Some(abort) = lock(&self.abort).as_ref() {
            abort();
        }
        self.status()
    }

    /// Block until the current install finishes (tests).
    pub fn wait(&self, timeout: Duration) -> LlmRuntimeStatus {
        let started = Instant::now();
        while lock(&self.inner).handle.as_ref().is_some_and(|h| !h.is_finished()) && started.elapsed() < timeout {
            thread::sleep(Duration::from_millis(20));
        }
        self.status()
    }

    fn set_state(&self, state: RuntimeInstallState) {
        lock(&self.inner).state = state;
    }

    fn install(&self, variant: LlamaVariant, url: &str, cancel: &AtomicBool) -> Result<(), Failure> {
        let root = runtime_root(&self.data_dir);
        fs::create_dir_all(&root).map_err(|e| Failure::Failed(format!("cannot create {}: {}", root.display(), e)))?;
        let staging = root.join(format!("{}{}", STAGING_PREFIX, uuid::Uuid::new_v4()));
        fs::create_dir_all(&staging).map_err(|e| Failure::Failed(e.to_string()))?;
        let result = self.install_in(variant, url, &root, &staging, cancel);
        let _ = fs::remove_dir_all(&staging);
        result
    }

    fn install_in(&self, variant: LlamaVariant, url: &str, root: &Path, staging: &Path, cancel: &AtomicBool) -> Result<(), Failure> {
        let asset = variant.asset();
        let archive = staging.join(asset.file_name);
        self.download(url, &asset, &archive, cancel)?;
        self.set_state(RuntimeInstallState::Extracting);
        let extract = staging.join("extract");
        fs::create_dir_all(&extract).map_err(|e| Failure::Failed(e.to_string()))?;
        extract_archive(&archive, &extract).map_err(Failure::Failed)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(Failure::Cancelled);
        }
        // Windows zips are flat; the macOS / Linux archives have one top-level `llama-<build>/` directory.
        let exe = variant.exe_name();
        let unpacked = if extract.join(exe).is_file() {
            extract
        } else {
            let dirs: Vec<PathBuf> = fs::read_dir(&extract)
                .map_err(|e| Failure::Failed(e.to_string()))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            match dirs.as_slice() {
                [only] if only.join(exe).is_file() => only.clone(),
                _ => return Err(Failure::Failed(format!("{} does not contain {}", asset.file_name, exe))),
            }
        };
        let manifest = Manifest {
            variant,
            build: LLAMA_CPP_BUILD.into(),
            sha256: asset.sha256.into(),
            bytes: asset.bytes,
            exe: exe.into(),
            installed_at: chrono::Utc::now().to_rfc3339(),
        };
        write_json_atomic(&unpacked.join(MANIFEST_FILE), &manifest).map_err(|e| Failure::Failed(e.to_string()))?;
        let target = root.join(variant.id());
        if target.exists() {
            fs::remove_dir_all(&target).map_err(|e| Failure::Failed(format!("cannot replace {}: {}", target.display(), e)))?;
        }
        fs::rename(&unpacked, &target).map_err(|e| Failure::Failed(format!("cannot install into {}: {}", target.display(), e)))?;
        write_json_atomic(&root.join(CURRENT_FILE), &CurrentPointer { variant, fallback: false }).map_err(|e| Failure::Failed(e.to_string()))?;
        Ok(())
    }

    fn download(&self, url: &str, asset: &LlamaAsset, dest: &Path, cancel: &AtomicBool) -> Result<(), Failure> {
        let mut body = self
            .downloader
            .open(url)
            .map_err(|e| Failure::Failed(format!("download of {} failed: {}", asset.file_name, e)))?;
        *lock(&self.abort) = body.abort_handle();
        let result = (|| {
            if let Some(len) = body.content_length() {
                if len != asset.bytes {
                    return Err(Failure::Failed(format!("{} has {} bytes, expected {}", asset.file_name, len, asset.bytes)));
                }
            }
            let mut file = File::create(dest).map_err(|e| Failure::Failed(e.to_string()))?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; READ_BUF];
            let mut written = 0u64;
            loop {
                if cancel.load(Ordering::SeqCst) {
                    return Err(Failure::Cancelled);
                }
                let n = match body.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) if cancel.load(Ordering::SeqCst) => return Err(Failure::Cancelled),
                    Err(e) => return Err(Failure::Failed(format!("download of {} interrupted: {}", asset.file_name, e))),
                };
                written += n as u64;
                if written > asset.bytes {
                    return Err(Failure::Failed(format!("{} is larger than expected", asset.file_name)));
                }
                file.write_all(&buf[..n]).map_err(|e| Failure::Failed(format!("write failed (disk full?): {}", e)))?;
                hasher.update(&buf[..n]);
                lock(&self.inner).downloaded = written;
            }
            file.sync_all().map_err(|e| Failure::Failed(e.to_string()))?;
            self.set_state(RuntimeInstallState::Verifying);
            let sha = hex::encode(hasher.finalize());
            if written != asset.bytes || sha != asset.sha256 {
                return Err(Failure::Failed(format!(
                    "{} failed verification (SHA-256 / size mismatch); nothing was installed",
                    asset.file_name
                )));
            }
            Ok(())
        })();
        *lock(&self.abort) = None;
        result
    }

    // ------------------------------------------------------------------ server

    /// Start (or reuse) `llama-server` for `model` and wait until it answers. The lease keeps
    /// the server from being stopped as idle until it is dropped.
    ///
    /// A Vulkan loader does not prove that the GPU driver works. When the Vulkan server cannot
    /// load the model, the CPU build is installed and kept if it can.
    pub fn ensure_server(self: &Arc<Self>, model: &Path) -> Result<(LlmEndpoint, LlmLease), String> {
        let exe = self.ensure_installed(INSTALL_TIMEOUT)?;
        crate::asr_runtime::require_vc_runtime(false)?;
        let error = match self.start_server(&exe, model) {
            Err(e) if model.is_file() => e,
            result => return result,
        };
        let Some((gpu, cpu)) = installed(&self.data_dir).and_then(|(v, _)| Some((v, v.cpu_fallback()?))) else {
            return Err(error);
        };
        eprintln!("[lectra] {} llama.cpp failed, trying {}: {error}", gpu.id(), cpu.id());
        let root = runtime_root(&self.data_dir);
        let select = |variant, fallback| write_json_atomic(&root.join(CURRENT_FILE), &CurrentPointer { variant, fallback });
        if variant_exe(&root, cpu).is_none() {
            self.start_install_from(cpu, format!("{}/{}", RELEASE_BASE_URL, cpu.asset().file_name))?;
            self.wait(INSTALL_TIMEOUT);
        }
        let Some(exe) = variant_exe(&root, cpu) else {
            return Err(error);
        };
        match self.start_server(&exe, model) {
            Ok(running) => {
                let _ = select(cpu, true);
                Ok(running)
            }
            // Not the GPU's fault (e.g. a broken model): go back to the faster build.
            Err(e) => {
                let _ = select(gpu, false);
                Err(e)
            }
        }
    }

    fn start_server(self: &Arc<Self>, exe: &Path, model: &Path) -> Result<(LlmEndpoint, LlmLease), String> {
        if !model.is_file() {
            return Err(format!("model file {} is missing; download the model again", model.display()));
        }
        self.in_use.fetch_add(1, Ordering::SeqCst);
        let lease = LlmLease { runtime: Arc::clone(self) };
        let mut server = lock(&self.server);
        if let Some(running) = server.as_mut() {
            if running.model == model && !running.process.has_exited() {
                return Ok((running.endpoint.clone(), lease));
            }
        }
        server.take(); // another model, or it died: stop it first
        let port = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| format!("no free local port: {e}"))?
            .port();
        let endpoint = LlmEndpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: uuid::Uuid::new_v4().simple().to_string(),
        };
        let logs = self.data_dir.join("logs");
        let _ = fs::create_dir_all(&logs);
        let log_file = logs.join("llama-server.log");
        let mut cmd = Command::new(exe);
        cmd.arg("-m")
            .arg(model)
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .args(["--api-key", &endpoint.api_key])
            .args(["-c", &CONTEXT_TOKENS.to_string()])
            // One GPU (an iGPU next to a discrete GPU would only slow it down), one slot.
            .args(["--split-mode", "none", "--parallel", "1"])
            .args(["--reasoning", "off", "--no-webui"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log_file).map(Stdio::from).unwrap_or_else(|_| Stdio::null()));
        if let Some(dir) = exe.parent() {
            cmd.current_dir(dir);
            #[cfg(target_os = "linux")]
            {
                let mut paths = vec![dir.to_path_buf()];
                if let Some(prev) = std::env::var_os("LD_LIBRARY_PATH") {
                    paths.extend(std::env::split_paths(&prev));
                }
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env("LD_LIBRARY_PATH", joined);
                }
            }
        }
        let mut process = ServerProcess::spawn(&mut cmd).map_err(|e| format!("cannot start llama-server: {e}"))?;
        let health = parse_loopback_http(&format!("{}/health", endpoint.base_url)).ok_or("bad llama-server URL")?;
        let started = Instant::now();
        loop {
            if process.has_exited() {
                return Err(format!("llama-server stopped while loading the model: {}", log_tail(&log_file)));
            }
            if let Ok(resp) = loopback_request("GET", &health, None, Duration::from_secs(1), Duration::from_secs(2)) {
                if resp.status == 200 {
                    break;
                }
            }
            if started.elapsed() > LOAD_TIMEOUT {
                return Err("llama-server did not finish loading the model in time".into());
            }
            thread::sleep(Duration::from_millis(250));
        }
        *server = Some(Running { process, model: model.to_path_buf(), endpoint: endpoint.clone() });
        Ok((endpoint, lease))
    }

    /// Stop the server (app exit).
    pub fn shutdown(&self) {
        lock(&self.server).take();
    }

    pub fn server_running(&self) -> bool {
        lock(&self.server).as_mut().is_some_and(|r| !r.process.has_exited())
    }
}

fn idle_reaper(runtime: Weak<LlmRuntime>) {
    loop {
        thread::sleep(Duration::from_secs(30));
        let Some(rt) = runtime.upgrade() else { return };
        if rt.in_use.load(Ordering::SeqCst) == 0 && lock(&rt.last_used).elapsed() >= IDLE_TIMEOUT {
            rt.shutdown();
        }
    }
}

fn log_tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(5)..].join("\n");
    crate::policy::redact_log_message(&tail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_manager::DownloadBody;

    struct Bytes(io::Cursor<Vec<u8>>);
    impl Read for Bytes {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.0.read(b)
        }
    }
    impl DownloadBody for Bytes {}
    struct Fixed(Vec<u8>);
    impl ModelDownloader for Fixed {
        fn open(&self, _url: &str) -> Result<Box<dyn DownloadBody>, String> {
            Ok(Box::new(Bytes(io::Cursor::new(self.0.clone()))))
        }
    }

    #[test]
    fn tampered_download_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = vec![0u8; LlamaVariant::WindowsCpu.asset().bytes as usize];
        let rt = LlmRuntime::new(dir.path(), Arc::new(Fixed(bytes)));
        rt.start_install_from(LlamaVariant::WindowsCpu, "https://example.invalid/x.zip".into()).unwrap();
        let st = rt.wait(Duration::from_secs(30));
        assert_eq!(st.state, RuntimeInstallState::Failed);
        assert!(st.error.unwrap().contains("verification"));
        assert!(installed_exe(dir.path()).is_none());
    }

    #[test]
    fn server_installs_the_runtime_first_and_reports_a_failed_install() {
        let dir = tempfile::tempdir().unwrap();
        let rt = LlmRuntime::new(dir.path(), Arc::new(Fixed(vec![])));
        let err = rt.ensure_server(&dir.path().join("m.gguf")).err().unwrap();
        assert!(err.contains("not installed"), "{err}");
        assert_eq!(rt.status().state, RuntimeInstallState::Failed, "an install was attempted");
        assert_eq!(rt.in_use.load(Ordering::SeqCst), 0);
    }

    /// A fake Vulkan build that always exits: the CPU build is requested, and since it cannot be
    /// installed here the original error is reported and the Vulkan build stays selected.
    #[cfg(unix)]
    #[test]
    fn broken_vulkan_build_falls_back_to_cpu() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = runtime_root(dir.path());
        let target = root.join(LlamaVariant::LinuxVulkan.id());
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("llama-server"), "#!/bin/sh\necho vulkan-crash >&2\nexit 1\n").unwrap();
        fs::set_permissions(target.join("llama-server"), fs::Permissions::from_mode(0o755)).unwrap();
        let manifest = Manifest {
            variant: LlamaVariant::LinuxVulkan,
            build: LLAMA_CPP_BUILD.into(),
            sha256: String::new(),
            bytes: 0,
            exe: "llama-server".into(),
            installed_at: String::new(),
        };
        write_json_atomic(&target.join(MANIFEST_FILE), &manifest).unwrap();
        write_json_atomic(&root.join(CURRENT_FILE), &CurrentPointer { variant: LlamaVariant::LinuxVulkan, fallback: false }).unwrap();
        let model = dir.path().join("m.gguf");
        fs::write(&model, b"x").unwrap();
        let rt = LlmRuntime::new(dir.path(), Arc::new(Fixed(vec![])));
        let err = rt.ensure_server(&model).err().unwrap();
        assert!(err.contains("vulkan-crash"), "{err}");
        assert_eq!(lock(&rt.inner).variant, Some(LlamaVariant::LinuxCpu), "the CPU build was requested");
        assert_eq!(installed(dir.path()).unwrap().0, LlamaVariant::LinuxVulkan);
        assert_eq!(rt.in_use.load(Ordering::SeqCst), 0);
    }

    /// Downloads llama.cpp and loads a real GGUF: `LECTRA_TEST_GGUF=<path> cargo test -- --ignored llm_runtime_live`.
    #[test]
    #[ignore]
    fn llm_runtime_live() {
        let model = PathBuf::from(std::env::var("LECTRA_TEST_GGUF").expect("LECTRA_TEST_GGUF"));
        let dir = tempfile::tempdir().unwrap();
        let rt = LlmRuntime::new(dir.path(), Arc::new(crate::model_manager::HttpDownloader::default()));
        rt.start_install().unwrap();
        let st = rt.wait(Duration::from_secs(600));
        assert_eq!(st.state, RuntimeInstallState::Installed, "{:?}", st.error);
        let (ep, _lease) = rt.ensure_server(&model).unwrap();
        let url = parse_loopback_http(&format!("{}/v1/models", ep.base_url)).unwrap();
        let resp = loopback_request("GET", &url, None, Duration::from_secs(2), Duration::from_secs(5)).unwrap();
        assert_eq!(resp.status, 401, "the API key is required");
        rt.shutdown();
        assert!(!rt.server_running());
    }
}
