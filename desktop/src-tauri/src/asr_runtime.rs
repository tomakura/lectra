//! CrispASR runtime (executable) management — docs/DESIGN-crispasr.md §2.
//!
//! The CrispASR binary is NOT bundled with the app. During onboarding the user installs one
//! build variant, downloaded from the pinned GitHub release and verified against a pinned
//! SHA-256 before anything is extracted.
//!
//! Layout under the app data directory:
//!
//! ```text
//! <data_dir>/runtimes/crispasr-0.8.61/
//!   current.json                 {"variant": "windows-cuda13"}  (the active variant)
//!   <variant>/                   extracted release (crispasr(.exe) + DLLs / dylibs)
//!   <variant>/lectra-runtime.json manifest (variant, version, sha256, bytes, exe, installed_at)
//!   .staging-<uuid>/             download + extraction scratch (removed on success / startup)
//! ```
//!
//! Install flow: download through `model_manager::ModelDownloader` (OS curl for https) →
//! size + SHA-256 check → extract with the OS `tar` into the staging dir → write manifest →
//! atomic rename into `<variant>/` → write `current.json` → self-test. A failed or cancelled
//! re-install keeps the previous installation. A failed self-test never switches variants
//! automatically; the result is reported and the user decides.
//!
//! # Public API consumed by `crispasr_engine.rs`
//!
//! ```ignore
//! pub struct InstalledRuntime { pub variant: RuntimeVariant, pub version: String, pub exe_path: PathBuf, pub threads: u32 }
//! pub fn installed_runtime(data_dir: &Path) -> Result<Option<InstalledRuntime>, String>
//! ```
//!
//! `Ok(None)` = nothing installed yet. `Err` = an installation exists but is unusable (manifest
//! broken, executable missing, wrong OS, thread count unavailable); the message says why.
//! `threads` is the performance-core count (§2.3) and is meant for CrispASR's `-t`.
//!
//! Windows child processes are started with `CREATE_NO_WINDOW`.

#[cfg(not(windows))]
use crate::model_manager::system_tool;
use crate::model_manager::{write_json_atomic, AbortHandle, ModelDownloader};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const CRISPASR_VERSION: &str = "0.8.61";
pub const RELEASE_BASE_URL: &str = "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.61";
pub const RUNTIME_MANIFEST_FILE: &str = "lectra-runtime.json";
const CURRENT_FILE: &str = "current.json";
const STAGING_PREFIX: &str = ".staging-";
/// CUDA 13 requires an NVIDIA driver ≥ 580.
pub const MIN_CUDA13_DRIVER_MAJOR: u32 = 580;
/// The release's CUDA build targets sm_75 and newer.
pub const MIN_CUDA_COMPUTE_CAP: (u32, u32) = (7, 5);
const SELF_TEST_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const READ_BUF: usize = 256 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ====================================================================== variants

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RuntimeVariant {
    #[serde(rename = "windows-cuda13")]
    WindowsCuda13,
    #[serde(rename = "windows-vulkan")]
    WindowsVulkan,
    #[serde(rename = "windows-cpu")]
    WindowsCpu,
    #[serde(rename = "macos-arm64")]
    MacosArm64,
    #[serde(rename = "macos-x86_64")]
    MacosX86_64,
    #[serde(rename = "linux-cuda13")]
    LinuxCuda13,
    #[serde(rename = "linux-vulkan")]
    LinuxVulkan,
    #[serde(rename = "linux-cpu")]
    LinuxCpu,
    #[serde(rename = "linux-arm64")]
    LinuxArm64,
}

/// Pinned release asset of one variant (DESIGN §2.1; sha256 = GitHub asset digest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAsset {
    pub variant: RuntimeVariant,
    pub file_name: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

pub const ALL_VARIANTS: [RuntimeVariant; 9] = [
    RuntimeVariant::WindowsCuda13,
    RuntimeVariant::WindowsVulkan,
    RuntimeVariant::WindowsCpu,
    RuntimeVariant::MacosArm64,
    RuntimeVariant::MacosX86_64,
    RuntimeVariant::LinuxCuda13,
    RuntimeVariant::LinuxVulkan,
    RuntimeVariant::LinuxCpu,
    RuntimeVariant::LinuxArm64,
];

impl RuntimeVariant {
    pub fn id(self) -> &'static str {
        match self {
            Self::WindowsCuda13 => "windows-cuda13",
            Self::WindowsVulkan => "windows-vulkan",
            Self::WindowsCpu => "windows-cpu",
            Self::MacosArm64 => "macos-arm64",
            Self::MacosX86_64 => "macos-x86_64",
            Self::LinuxCuda13 => "linux-cuda13",
            Self::LinuxVulkan => "linux-vulkan",
            Self::LinuxCpu => "linux-cpu",
            Self::LinuxArm64 => "linux-arm64",
        }
    }

    pub fn from_id(id: &str) -> Result<Self, String> {
        ALL_VARIANTS.iter().copied().find(|v| v.id() == id.trim()).ok_or_else(|| {
            let ids: Vec<&str> = ALL_VARIANTS.iter().map(|v| v.id()).collect();
            format!("unknown CrispASR variant '{}' (available: {})", id, ids.join(", "))
        })
    }

    pub fn asset(self) -> RuntimeAsset {
        let (file_name, bytes, sha256) = match self {
            Self::WindowsCuda13 => (
                "crispasr-windows-x86_64-cuda13.zip",
                615_309_198,
                "3de98a08ba70cc2f4ff89faba7c421eda56b12bd042307db2f2483b4cd316009",
            ),
            Self::WindowsVulkan => (
                "crispasr-windows-x86_64-vulkan.zip",
                38_348_609,
                "528de6bcf1c98691a7c6900ab2599c194725b62613b77429ea534b43b70a8071",
            ),
            Self::WindowsCpu => (
                "crispasr-windows-x86_64-cpu.zip",
                10_057_571,
                "35dcb2920a5b0f8f2f9c4f70245baa3ba02b3ad67658e6415273898bb9ae7dee",
            ),
            Self::MacosArm64 => (
                "crispasr-macos-arm64.tar.gz",
                19_436_865,
                "d01952d298a0e9f865b0bb73fb83996acc9e54119445e6582405fdc6068f3e5e",
            ),
            Self::MacosX86_64 => (
                "crispasr-macos-x86_64.tar.gz",
                20_039_007,
                "d6b3e562658f5e87e3ca7925cce2685f22867e7545665e671523013403de6409",
            ),
            Self::LinuxCuda13 => (
                "crispasr-linux-x86_64-cuda13.tar.gz",
                233_149_687,
                "0dc8f26fade208a5fdd87381f6b8ea35a7f76fecc718243ccc3badff4ff60db8",
            ),
            Self::LinuxVulkan => (
                "crispasr-linux-x86_64-vulkan.tar.gz",
                73_376_746,
                "479b57c950200bd191a06682e1b08a46b99c21768c23bc0984a88ca9a20b33c3",
            ),
            Self::LinuxCpu => (
                "crispasr-linux-x86_64.tar.gz",
                46_010_891,
                "f1ada06d9b60820d5367df9b1b4f53aca3197000c2228821a9faa93cc8de474b",
            ),
            Self::LinuxArm64 => (
                "crispasr-linux-arm64.tar.gz",
                30_906_736,
                "fb5bf3d8f1e7f31d6975a41fb6d03a27859d27018e195eee296d90b182ffa00c",
            ),
        };
        RuntimeAsset { variant: self, file_name, bytes, sha256 }
    }

    pub fn download_url(self) -> String {
        format!("{}/{}", RELEASE_BASE_URL, self.asset().file_name)
    }

    /// Runs inference on a GPU (CUDA / Vulkan / Metal).
    pub fn is_gpu(self) -> bool {
        !matches!(self, Self::WindowsCpu | Self::MacosX86_64 | Self::LinuxCpu | Self::LinuxArm64)
    }

    pub fn is_windows(self) -> bool {
        matches!(self, Self::WindowsCuda13 | Self::WindowsVulkan | Self::WindowsCpu)
    }

    pub fn exe_name(self) -> &'static str {
        if self.is_windows() {
            "crispasr.exe"
        } else {
            "crispasr"
        }
    }

    /// Whether this variant can run on the OS/arch this binary was built for.
    pub fn supported_here(self) -> bool {
        match self {
            Self::WindowsCuda13 | Self::WindowsVulkan | Self::WindowsCpu => {
                cfg!(all(windows, target_arch = "x86_64"))
            }
            Self::MacosArm64 => cfg!(all(target_os = "macos", target_arch = "aarch64")),
            Self::MacosX86_64 => cfg!(all(target_os = "macos", target_arch = "x86_64")),
            Self::LinuxCuda13 | Self::LinuxVulkan | Self::LinuxCpu => {
                cfg!(all(target_os = "linux", target_arch = "x86_64"))
            }
            Self::LinuxArm64 => cfg!(all(target_os = "linux", target_arch = "aarch64")),
        }
    }

    /// Default ASR model recommended for this variant (DESIGN §3.1): `(model_id, quantization)`.
    pub fn recommended_model(self) -> (&'static str, &'static str) {
        if self.is_gpu() {
            ("cohere-transcribe-2.0", "q8_0")
        } else {
            ("cohere-transcribe-2.0-nano", "q8_0")
        }
    }
}

pub fn runtime_root(data_dir: &Path) -> PathBuf {
    data_dir.join("runtimes").join(format!("crispasr-{}", CRISPASR_VERSION))
}

pub fn variant_dir(data_dir: &Path, variant: RuntimeVariant) -> PathBuf {
    runtime_root(data_dir).join(variant.id())
}

// ====================================================================== detection (§2.2)

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    pub driver_version: String,
    pub compute_cap: String,
    /// Why this GPU cannot use the CUDA 13 build (`None` = it can).
    pub cuda_unsupported_reason: Option<String>,
}

/// `"621.40"` → `(621, 40)`, `"8.9"` → `(8, 9)`, `"580"` → `(580, 0)`.
fn parse_version_pair(s: &str) -> Option<(u32, u32)> {
    let mut it = s.trim().split('.');
    let major = it.next()?.trim().parse().ok()?;
    let minor = match it.next() {
        Some(m) => m.trim().parse().ok()?,
        None => 0,
    };
    Some((major, minor))
}

fn cuda_unsupported_reason(driver: &str, cc: &str) -> Option<String> {
    let Some((drv, _)) = parse_version_pair(driver) else {
        return Some(format!("unreadable driver version '{}'", driver));
    };
    if drv < MIN_CUDA13_DRIVER_MAJOR {
        return Some(format!("driver {} < {} (required by CUDA 13)", driver, MIN_CUDA13_DRIVER_MAJOR));
    }
    let Some(cap) = parse_version_pair(cc) else {
        return Some(format!("unreadable compute capability '{}'", cc));
    };
    if cap < MIN_CUDA_COMPUTE_CAP {
        return Some(format!(
            "compute capability {} < {}.{} (CrispASR CUDA build targets sm_75+)",
            cc, MIN_CUDA_COMPUTE_CAP.0, MIN_CUDA_COMPUTE_CAP.1
        ));
    }
    None
}

/// Parse `nvidia-smi --query-gpu=name,driver_version,compute_cap --format=csv,noheader`.
/// One line per GPU; the name is everything before the last two comma-separated fields.
pub fn parse_nvidia_smi(output: &str) -> Vec<GpuInfo> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter_map(|line| {
            let mut parts = line.rsplitn(3, ',');
            let cc = parts.next()?.trim().to_string();
            let driver = parts.next()?.trim().to_string();
            let name = parts.next()?.trim().to_string();
            let reason = cuda_unsupported_reason(&driver, &cc);
            Some(GpuInfo { name, driver_version: driver, compute_cap: cc, cuda_unsupported_reason: reason })
        })
        .collect()
}

/// Outcome of the pure variant decision (Windows x64, also used for Linux x64).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsDecision {
    pub variant: RuntimeVariant,
    pub reason: String,
    pub gpus: Vec<GpuInfo>,
}

/// DESIGN §2.2 for Windows. `nvidia_smi` is the command's stdout, or why it could not be run.
pub fn decide_windows_variant(nvidia_smi: &Result<String, String>, vulkan_loader_present: bool) -> WindowsDecision {
    let gpus = match nvidia_smi {
        Ok(out) => parse_nvidia_smi(out),
        Err(_) => Vec::new(),
    };
    if let Some(g) = gpus.iter().find(|g| g.cuda_unsupported_reason.is_none()) {
        let sm = g.compute_cap.replace('.', "");
        return WindowsDecision {
            variant: RuntimeVariant::WindowsCuda13,
            reason: format!("{} / driver {} / sm_{} → CUDA", g.name, g.driver_version, sm),
            gpus,
        };
    }
    let cuda_reason = match (nvidia_smi, gpus.first()) {
        (Err(e), _) => format!("NVIDIA GPU not usable (nvidia-smi: {})", e),
        (Ok(_), None) => "nvidia-smi reported no GPU".to_string(),
        (Ok(_), Some(g)) => format!(
            "{}: {} → CUDA not used",
            g.name,
            g.cuda_unsupported_reason.as_deref().unwrap_or("unsupported")
        ),
    };
    let (variant, tail) = if vulkan_loader_present {
        (RuntimeVariant::WindowsVulkan, "vulkan-1.dll found → Vulkan")
    } else {
        (RuntimeVariant::WindowsCpu, "vulkan-1.dll not found → CPU")
    };
    WindowsDecision { variant, reason: format!("{}; {}", cuda_reason, tail), gpus }
}

/// Pure Linux x86_64 variant decision (CUDA 13 → Vulkan → CPU).
pub fn decide_linux_x86_64_variant(nvidia_smi: &Result<String, String>, vulkan_loader_present: bool) -> WindowsDecision {
    let gpus = match nvidia_smi {
        Ok(out) => parse_nvidia_smi(out),
        Err(_) => Vec::new(),
    };
    if let Some(g) = gpus.iter().find(|g| g.cuda_unsupported_reason.is_none()) {
        let sm = g.compute_cap.replace('.', "");
        return WindowsDecision {
            variant: RuntimeVariant::LinuxCuda13,
            reason: format!("{} / driver {} / sm_{} → CUDA", g.name, g.driver_version, sm),
            gpus,
        };
    }
    let cuda_reason = match (nvidia_smi, gpus.first()) {
        (Err(e), _) => format!("NVIDIA GPU not usable (nvidia-smi: {})", e),
        (Ok(_), None) => "nvidia-smi reported no GPU".to_string(),
        (Ok(_), Some(g)) => format!(
            "{}: {} → CUDA not used",
            g.name,
            g.cuda_unsupported_reason.as_deref().unwrap_or("unsupported")
        ),
    };
    let (variant, tail) = if vulkan_loader_present {
        (RuntimeVariant::LinuxVulkan, "libvulkan.so.1 found → Vulkan")
    } else {
        (RuntimeVariant::LinuxCpu, "libvulkan.so.1 not found → CPU")
    };
    WindowsDecision { variant, reason: format!("{}; {}", cuda_reason, tail), gpus }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeVariantInfo {
    pub variant: RuntimeVariant,
    pub asset: String,
    pub download_bytes: u64,
    pub gpu: bool,
    /// The variant `detect` chose.
    pub recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeDetection {
    pub version: String,
    pub variant: RuntimeVariant,
    /// Human-readable why, e.g. "NVIDIA GeForce RTX 4070 Ti / driver 621.40 / sm_89 → CUDA".
    pub reason: String,
    pub gpus: Vec<GpuInfo>,
    /// Why nvidia-smi could not be used (Windows / Linux x64; `None` when it ran or is not checked).
    pub nvidia_smi_error: Option<String>,
    /// Vulkan loader present: `vulkan-1.dll` in System32 on Windows, `libvulkan` on Linux x64.
    /// `None` where it is not checked.
    pub vulkan_loader_present: Option<bool>,
    /// Performance-core count used as CrispASR `-t` (§2.3).
    pub performance_cores: Option<u32>,
    pub performance_cores_error: Option<String>,
    /// Default ASR model for this variant (2B q8_0 on GPU, Nano q8_0 on CPU).
    pub recommended_model_id: String,
    pub recommended_quantization: String,
    /// Variants the user may pick manually on this OS.
    pub variants: Vec<RuntimeVariantInfo>,
}

impl RuntimeDetection {
    fn new(variant: RuntimeVariant, reason: String) -> Self {
        let (model, quant) = variant.recommended_model();
        let (performance_cores, performance_cores_error) = match performance_core_count() {
            Ok(n) => (Some(n), None),
            Err(e) => (None, Some(e)),
        };
        Self {
            version: CRISPASR_VERSION.into(),
            variant,
            reason,
            gpus: Vec::new(),
            nvidia_smi_error: None,
            vulkan_loader_present: None,
            performance_cores,
            performance_cores_error,
            recommended_model_id: model.into(),
            recommended_quantization: quant.into(),
            variants: ALL_VARIANTS
                .iter()
                .filter(|v| v.supported_here())
                .map(|&v| RuntimeVariantInfo {
                    variant: v,
                    asset: v.asset().file_name.into(),
                    download_bytes: v.asset().bytes,
                    gpu: v.is_gpu(),
                    recommended: v == variant,
                })
                .collect(),
        }
    }
}

pub(crate) fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

pub(crate) struct ProcessOutput {
    pub(crate) success: bool,
    code: Option<i32>,
    stdout: String,
    pub(crate) stderr: String,
}

/// Run to completion with a timeout (killed on timeout). stdin is closed.
pub(crate) fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<ProcessOutput, String> {
    run_cancellable(cmd, timeout, &AtomicBool::new(false))
}

/// Like `run_with_timeout`, but kills the process and returns `"cancelled"` once `cancel` is set.
pub(crate) fn run_cancellable(
    cmd: &mut Command,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<ProcessOutput, String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {:?}: {}", cmd.get_program(), e))?;
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let t_out = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let t_err = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if cancel.load(Ordering::Relaxed) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cancelled".into());
            }
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{:?} did not finish within {} s", cmd.get_program(), timeout.as_secs()));
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(format!("waiting for {:?} failed: {}", cmd.get_program(), e)),
        }
    };
    let stdout = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned();
    Ok(ProcessOutput { success: status.success(), code: status.code(), stdout, stderr })
}

#[cfg(windows)]
pub(crate) fn system32() -> PathBuf {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32")
}

#[cfg(windows)]
fn run_nvidia_smi() -> Result<String, String> {
    let installed = system32().join("nvidia-smi.exe");
    let program = if installed.is_file() { installed } else { PathBuf::from("nvidia-smi.exe") };
    let mut cmd = hidden_command(&program);
    cmd.args(["--query-gpu=name,driver_version,compute_cap", "--format=csv,noheader"]);
    let out = run_with_timeout(&mut cmd, PROBE_TIMEOUT)?;
    if !out.success {
        let msg = if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() };
        return Err(format!("exit code {:?}: {}", out.code, msg));
    }
    Ok(out.stdout)
}

#[cfg(target_os = "linux")]
pub(crate) fn has_linux_vulkan_loader() -> bool {
    const DIRS: &[&str] = &[
        "/usr/lib/x86_64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
        "/usr/lib64",
        "/usr/lib",
        "/lib/x86_64-linux-gnu",
        "/lib/aarch64-linux-gnu",
        "/lib64",
        "/lib",
        "/usr/local/lib",
    ];
    DIRS.iter().any(|d| Path::new(d).join("libvulkan.so.1").exists())
}

#[cfg(target_os = "linux")]
fn run_nvidia_smi_linux() -> Result<String, String> {
    let mut cmd = hidden_command(system_tool("nvidia-smi"));
    cmd.args(["--query-gpu=name,driver_version,compute_cap", "--format=csv,noheader"]);
    let out = run_with_timeout(&mut cmd, PROBE_TIMEOUT)?;
    if !out.success {
        let msg = if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() };
        return Err(format!("exit code {:?}: {}", out.code, msg));
    }
    Ok(out.stdout)
}

/// Pick the variant for this machine (§2.2). Errors only on unsupported platforms.
pub fn detect() -> Result<RuntimeDetection, String> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let smi = run_nvidia_smi();
        let vulkan = system32().join("vulkan-1.dll").is_file();
        let d = decide_windows_variant(&smi, vulkan);
        let mut det = RuntimeDetection::new(d.variant, d.reason);
        det.gpus = d.gpus;
        det.nvidia_smi_error = smi.err();
        det.vulkan_loader_present = Some(vulkan);
        Ok(det)
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Ok(RuntimeDetection::new(RuntimeVariant::MacosArm64, "Apple Silicon → Metal".into()))
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Ok(RuntimeDetection::new(RuntimeVariant::MacosX86_64, "Intel Mac (x86_64) → CPU".into()))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let smi = run_nvidia_smi_linux();
        let vulkan = has_linux_vulkan_loader();
        let d = decide_linux_x86_64_variant(&smi, vulkan);
        let mut det = RuntimeDetection::new(d.variant, d.reason);
        det.gpus = d.gpus;
        det.nvidia_smi_error = smi.err();
        det.vulkan_loader_present = Some(vulkan);
        Ok(det)
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Ok(RuntimeDetection::new(RuntimeVariant::LinuxArm64, "Linux ARM64 → CPU".into()))
    }
    #[cfg(not(any(
        all(windows, target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        Err(format!("CrispASR runtime is not provided for {}/{}", std::env::consts::OS, std::env::consts::ARCH))
    }
}

// ====================================================================== thread count (§2.3)

/// Count the cores of the highest `EfficiencyClass` in a `GetLogicalProcessorInformationEx`
/// (`RelationProcessorCore`) buffer. Non-hybrid CPUs report class 0 for every core, so the
/// result is the physical core count. Pure, for tests.
#[cfg(any(windows, test))]
pub fn count_performance_cores(classes: &[u8]) -> u32 {
    let Some(&max) = classes.iter().max() else { return 0 };
    classes.iter().filter(|&&c| c == max).count() as u32
}

#[cfg(windows)]
fn core_efficiency_classes() -> Result<Vec<u8>, String> {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    let mut len: u32 = 0;
    // SAFETY: a null buffer with length 0 only queries the required size.
    unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut len) };
    if len == 0 {
        return Err(format!("GetLogicalProcessorInformationEx size query failed: {}", io::Error::last_os_error()));
    }
    // u64 backing store keeps the buffer 8-byte aligned for the struct reads below.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    let ptr = buf.as_mut_ptr() as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX;
    // SAFETY: `buf` holds at least `len` bytes.
    let ok = unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, ptr, &mut len) };
    if ok == 0 {
        return Err(format!("GetLogicalProcessorInformationEx failed: {}", io::Error::last_os_error()));
    }
    let base = buf.as_ptr() as *const u8;
    let mut classes = Vec::new();
    let mut off = 0usize;
    while off < len as usize {
        // SAFETY: the API returns a packed sequence of variable-size records within `len`.
        let rec = unsafe { &*(base.add(off) as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX) };
        if rec.Size == 0 {
            break;
        }
        if rec.Relationship == RelationProcessorCore {
            // SAFETY: RelationProcessorCore records carry the `Processor` union member.
            classes.push(unsafe { rec.Anonymous.Processor.EfficiencyClass });
        }
        off += rec.Size as usize;
    }
    if classes.is_empty() {
        return Err("GetLogicalProcessorInformationEx returned no processor cores".into());
    }
    Ok(classes)
}

/// Count distinct physical performance cores from Linux `(physical_pkg_id, core_id, max_freq_khz)`
/// tuples. When `max_freq_khz` differs across cores (Intel/ARM big.LITTLE), count cores whose max
/// frequency is at least 95% of the fastest core. Pure, for tests.
#[cfg(any(target_os = "linux", test))]
pub fn count_linux_performance_cores(cores: &[(u32, u32, Option<u64>)]) -> u32 {
    use std::collections::BTreeMap;
    let mut unique: BTreeMap<(u32, u32), Option<u64>> = BTreeMap::new();
    for &(pkg, core, freq) in cores {
        unique
            .entry((pkg, core))
            .and_modify(|e| *e = (*e).max(freq))
            .or_insert(freq);
    }
    if unique.is_empty() {
        return 0;
    }
    let max_freq = unique.values().filter_map(|f| *f).max();
    match max_freq {
        Some(max) if max > 0 => {
            let threshold = max * 95 / 100;
            let fast = unique
                .values()
                .filter(|f| f.map(|v| v >= threshold).unwrap_or(true))
                .count() as u32;
            fast.max(1)
        }
        _ => unique.len() as u32,
    }
}

#[cfg(target_os = "linux")]
fn linux_performance_core_count() -> Result<u32, String> {
    let mut tuples = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/devices/system/cpu") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            let Some(rest) = s.strip_prefix("cpu") else { continue };
            if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let base = entry.path();
            let online = fs::read_to_string(base.join("online"))
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(1);
            if online == 0 {
                continue;
            }
            let pkg = fs::read_to_string(base.join("topology/physical_package_id"))
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0);
            let core = fs::read_to_string(base.join("topology/core_id"))
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or_else(|| rest.parse::<u32>().unwrap_or(0));
            let freq = fs::read_to_string(base.join("cpufreq/cpuinfo_max_freq"))
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok());
            tuples.push((pkg, core, freq));
        }
    }
    let count = count_linux_performance_cores(&tuples);
    if count > 0 {
        return Ok(count);
    }
    thread::available_parallelism()
        .map(|n| (n.get() as u32).max(1))
        .map_err(|e| format!("cannot determine CPU count: {e}"))
}

/// Number of performance cores (CrispASR `-t`; more threads than P-cores was measured slower).
pub fn performance_core_count() -> Result<u32, String> {
    #[cfg(windows)]
    {
        Ok(count_performance_cores(&core_efficiency_classes()?))
    }
    #[cfg(target_os = "macos")]
    {
        for key in ["hw.perflevel0.physicalcpu", "hw.physicalcpu"] {
            let mut cmd = hidden_command(system_tool("sysctl"));
            cmd.args(["-n", key]);
            if let Ok(out) = run_with_timeout(&mut cmd, PROBE_TIMEOUT) {
                if out.success {
                    if let Some(n) = out.stdout.trim().parse::<u32>().ok().filter(|n| *n > 0) {
                        return Ok(n);
                    }
                }
            }
        }
        Err("sysctl hw.perflevel0.physicalcpu / hw.physicalcpu failed".into())
    }
    #[cfg(target_os = "linux")]
    {
        linux_performance_core_count()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err("performance-core detection is not implemented for this OS".into())
    }
}

// ====================================================================== manifest

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeManifest {
    pub schema_version: u32,
    pub variant: RuntimeVariant,
    pub version: String,
    pub asset: String,
    pub source_url: String,
    pub sha256: String,
    pub bytes: u64,
    /// Executable path relative to the variant directory.
    pub exe: String,
    pub installed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CurrentPointer {
    variant: RuntimeVariant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledRuntime {
    pub variant: RuntimeVariant,
    pub version: String,
    pub exe_path: PathBuf,
    pub threads: u32,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let bytes = fs::read(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid {}: {}", path.display(), e))
}

/// Validated `(manifest, exe path)` of an installed variant directory.
fn load_variant(data_dir: &Path, variant: RuntimeVariant) -> Result<(RuntimeManifest, PathBuf), String> {
    let dir = variant_dir(data_dir, variant);
    let manifest: RuntimeManifest = read_json(&dir.join(RUNTIME_MANIFEST_FILE))?;
    if manifest.variant != variant || manifest.version != CRISPASR_VERSION {
        return Err(format!(
            "runtime manifest mismatch in {} (variant {}, version {}); re-install the runtime",
            dir.display(),
            manifest.variant.id(),
            manifest.version
        ));
    }
    let exe = dir.join(&manifest.exe);
    if !exe.is_file() {
        return Err(format!("CrispASR executable {} is missing; re-install the runtime", exe.display()));
    }
    Ok((manifest, exe))
}

/// The active variant from `current.json` (`Ok(None)` when nothing was installed).
fn current_variant(data_dir: &Path) -> Result<Option<RuntimeVariant>, String> {
    let path = runtime_root(data_dir).join(CURRENT_FILE);
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(read_json::<CurrentPointer>(&path)?.variant))
}

/// The active CrispASR runtime (see module docs for the `Ok(None)` / `Err` contract).
pub fn installed_runtime(data_dir: &Path) -> Result<Option<InstalledRuntime>, String> {
    let Some(variant) = current_variant(data_dir)? else { return Ok(None) };
    if !variant.supported_here() {
        return Err(format!("installed CrispASR variant {} does not run on this platform", variant.id()));
    }
    let (manifest, exe_path) = load_variant(data_dir, variant)?;
    let threads = performance_core_count()?;
    Ok(Some(InstalledRuntime { variant, version: manifest.version, exe_path, threads }))
}

// ====================================================================== self-test

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDevice {
    /// ggml device type (`cpu`, or a GPU backend name).
    pub kind: String,
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSelfTest {
    pub passed: bool,
    pub variant: RuntimeVariant,
    pub version: Option<String>,
    pub backends: Option<String>,
    /// Devices from `--diagnostics` (GPU variants only; empty for CPU).
    pub devices: Vec<RuntimeDevice>,
    /// Build info + device list (the environment section of `--diagnostics` is not included).
    pub summary: String,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub checked_at: String,
}

/// `key : value` lines of the `=== build info ===` block.
fn build_info_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == key).then(|| v.trim().to_string())
    })
}

/// Device lines of `--diagnostics`, e.g. `[0] cpu    name=CPU desc=13th Gen ... mem=...`.
pub fn parse_diagnostics_devices(text: &str) -> Vec<RuntimeDevice> {
    let mut in_devices = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with("registered devices") {
            in_devices = true;
            continue;
        }
        if l.starts_with("===") {
            in_devices = false;
        }
        if !in_devices || !l.starts_with('[') {
            continue;
        }
        let Some((_, rest)) = l.split_once(']') else { continue };
        let rest = rest.trim();
        let Some(name_at) = rest.find("name=") else { continue };
        let kind = rest[..name_at].trim().to_string();
        let after = &rest[name_at + "name=".len()..];
        let (name, desc) = match after.find(" desc=") {
            Some(i) => {
                let d = &after[i + " desc=".len()..];
                let d = d.find(" mem=").map(|j| &d[..j]).unwrap_or(d);
                (after[..i].trim().to_string(), d.trim().to_string())
            }
            None => (after.trim().to_string(), String::new()),
        };
        out.push(RuntimeDevice { kind, name, description: desc });
    }
    out
}

/// Evaluate `--version` (+ `--diagnostics` for GPU variants) output. Pure, for tests.
pub fn evaluate_self_test(
    variant: RuntimeVariant,
    version_out: &str,
    diagnostics_out: Option<&str>,
) -> (bool, Option<String>, Option<String>, Vec<RuntimeDevice>, Option<String>) {
    let version = build_info_value(version_out, "version");
    let backends = build_info_value(version_out, "ggml backends");
    let devices = diagnostics_out.map(parse_diagnostics_devices).unwrap_or_default();
    let error = if version.as_deref() != Some(CRISPASR_VERSION) {
        Some(format!(
            "expected CrispASR {} but --version reported {}",
            CRISPASR_VERSION,
            version.as_deref().unwrap_or("nothing")
        ))
    } else if variant.is_gpu() && !devices.iter().any(|d| !d.kind.eq_ignore_ascii_case("cpu")) {
        Some(format!(
            "no GPU device was enumerated by the {} build (driver / GPU runtime not usable); choose another variant",
            variant.id()
        ))
    } else {
        None
    };
    (error.is_none(), version, backends, devices, error)
}

/// Run the installed executable's `--version` (and `--diagnostics` for GPU variants).
pub fn run_self_test(variant: RuntimeVariant, exe: &Path) -> RuntimeSelfTest {
    let started = Instant::now();
    let run = |flag: &str| -> Result<String, String> {
        let mut cmd = hidden_command(exe);
        cmd.arg(flag);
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
        let out = run_with_timeout(&mut cmd, SELF_TEST_TIMEOUT)?;
        if !out.success {
            return Err(format!("`crispasr {}` exited with {:?}: {}", flag, out.code, out.stderr.trim()));
        }
        // 0.8.61 prints `--version` to stdout but `--diagnostics` to stderr: parse both.
        Ok(format!("{}\n{}", out.stdout, out.stderr))
    };
    let mut report = RuntimeSelfTest {
        passed: false,
        variant,
        version: None,
        backends: None,
        devices: Vec::new(),
        summary: String::new(),
        error: None,
        duration_ms: 0,
        checked_at: chrono::Utc::now().to_rfc3339(),
    };
    let outcome = run("--version").and_then(|v| {
        let diag = if variant.is_gpu() { Some(run("--diagnostics")?) } else { None };
        Ok((v, diag))
    });
    match outcome {
        Ok((v, diag)) => {
            let (passed, version, backends, devices, error) = evaluate_self_test(variant, &v, diag.as_deref());
            let mut summary = format!(
                "crispasr {} ({}) / backends: {}",
                version.as_deref().unwrap_or("?"),
                variant.id(),
                backends.as_deref().unwrap_or("?")
            );
            for d in &devices {
                summary.push_str(&format!(" / {}: {}", d.kind, if d.description.is_empty() { &d.name } else { &d.description }));
            }
            report.passed = passed;
            report.version = version;
            report.backends = backends;
            report.devices = devices;
            report.summary = summary;
            report.error = error;
        }
        Err(e) => {
            report.summary = format!("crispasr ({}) could not be run", variant.id());
            report.error = Some(crate::policy::redact_log_message(&e));
        }
    }
    report.duration_ms = started.elapsed().as_millis() as u64;
    report
}

// ====================================================================== install manager

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeInstallState {
    NotInstalled,
    Downloading,
    Verifying,
    Extracting,
    Installed,
    Failed,
    Cancelled,
}

impl RuntimeInstallState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Downloading | Self::Verifying | Self::Extracting)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStatus {
    pub state: RuntimeInstallState,
    pub version: String,
    /// Installed variant, or the one being installed.
    pub variant: Option<RuntimeVariant>,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub progress: f64,
    pub install_dir: Option<String>,
    pub exe_path: Option<String>,
    pub sha256: Option<String>,
    pub installed_at: Option<String>,
    pub error: Option<String>,
    pub notice: Option<String>,
    /// Result of the self-test run after install / on request (not persisted).
    pub self_test: Option<RuntimeSelfTest>,
    pub updated_at: String,
}

impl RuntimeStatus {
    fn not_installed() -> Self {
        Self {
            state: RuntimeInstallState::NotInstalled,
            version: CRISPASR_VERSION.into(),
            variant: None,
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 0.0,
            install_dir: None,
            exe_path: None,
            sha256: None,
            installed_at: None,
            error: None,
            notice: None,
            self_test: None,
            updated_at: now(),
        }
    }
}

/// What to download and how to verify it (the pinned asset in production; custom in tests).
#[derive(Debug, Clone)]
pub(crate) struct AssetSpec {
    pub variant: RuntimeVariant,
    pub file_name: String,
    pub url: String,
    pub bytes: u64,
    pub sha256: String,
}

impl AssetSpec {
    fn pinned(variant: RuntimeVariant) -> Self {
        let a = variant.asset();
        Self {
            variant,
            file_name: a.file_name.into(),
            url: variant.download_url(),
            bytes: a.bytes,
            sha256: a.sha256.into(),
        }
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

struct Inner {
    status: RuntimeStatus,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

enum Failure {
    Failed(String),
    Cancelled,
}

pub struct AsrRuntimeManager {
    data_dir: PathBuf,
    downloader: Arc<dyn ModelDownloader>,
    inner: Mutex<Inner>,
    abort: Mutex<Option<AbortHandle>>,
}

impl AsrRuntimeManager {
    pub fn new(data_dir: impl Into<PathBuf>, downloader: Arc<dyn ModelDownloader>) -> Arc<Self> {
        let data_dir = data_dir.into();
        // Leftovers of an interrupted install.
        if let Ok(items) = fs::read_dir(runtime_root(&data_dir)) {
            for it in items.flatten() {
                if it.file_name().to_string_lossy().starts_with(STAGING_PREFIX) {
                    let _ = fs::remove_dir_all(it.path());
                }
            }
        }
        let status = Self::load_from_disk(&data_dir);
        Arc::new(Self {
            data_dir,
            downloader,
            inner: Mutex::new(Inner { status, cancel: Arc::new(AtomicBool::new(false)), handle: None }),
            abort: Mutex::new(None),
        })
    }

    fn load_from_disk(data_dir: &Path) -> RuntimeStatus {
        let mut st = RuntimeStatus::not_installed();
        let variant = match current_variant(data_dir) {
            Ok(None) => return st,
            Ok(Some(v)) => v,
            Err(e) => {
                st.state = RuntimeInstallState::Failed;
                st.error = Some(format!("{}; re-install the runtime", e));
                return st;
            }
        };
        st.variant = Some(variant);
        st.install_dir = Some(variant_dir(data_dir, variant).to_string_lossy().into_owned());
        match load_variant(data_dir, variant) {
            Ok((m, exe)) => {
                st.state = RuntimeInstallState::Installed;
                st.downloaded_bytes = m.bytes;
                st.total_bytes = m.bytes;
                st.progress = 1.0;
                st.exe_path = Some(exe.to_string_lossy().into_owned());
                st.sha256 = Some(m.sha256);
                st.installed_at = Some(m.installed_at);
            }
            Err(e) => {
                st.state = RuntimeInstallState::Failed;
                st.error = Some(e);
            }
        }
        st
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn status(&self) -> RuntimeStatus {
        lock(&self.inner).status.clone()
    }

    fn update(&self, f: impl FnOnce(&mut RuntimeStatus)) {
        let mut inner = lock(&self.inner);
        f(&mut inner.status);
        inner.status.updated_at = now();
    }

    /// Only upgrade a previous Lectra installation. Never probe GitHub for newer releases.
    pub fn update_on_startup(self: &Arc<Self>) -> Result<(), String> {
        if self.status().state != RuntimeInstallState::NotInstalled {
            return Ok(());
        }
        let root = self.data_dir.join("runtimes");
        if !root.exists() {
            return Ok(());
        }
        let version = |s: &str| -> Option<[u32; 3]> {
            let mut parts = s.split('.');
            let numbers = [parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?];
            parts.next().is_none().then_some(numbers)
        };
        let latest = fs::read_dir(root).map_err(|e| e.to_string())?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let name = entry.file_name();
                let v = name.to_str()?.strip_prefix("crispasr-")?;
                let dir = entry.path();
                dir.join(CURRENT_FILE).is_file().then_some((version(v)?, v.to_owned(), dir))
            })
            .max_by_key(|(numbers, _, _)| *numbers);
        let Some((installed, previous, dir)) = latest else { return Ok(()) };
        if installed >= version(CRISPASR_VERSION).expect("pinned CrispASR version") {
            return Ok(());
        }
        let CurrentPointer { variant } = read_json(&dir.join(CURRENT_FILE))?;
        let path = dir.join(variant.id());
        let manifest: RuntimeManifest = read_json(&path.join(RUNTIME_MANIFEST_FILE))?;
        if variant.supported_here() && manifest.variant == variant && manifest.version == previous
            && manifest.exe == variant.exe_name() && path.join(variant.exe_name()).is_file()
        {
            self.start_install(Some(variant.id()))?;
        }
        Ok(())
    }

    /// Start installing `variant` (`None` = the detected one) in the background. Returns the
    /// `downloading` status immediately; an install already in progress is returned unchanged.
    pub fn start_install(self: &Arc<Self>, variant: Option<&str>) -> Result<RuntimeStatus, String> {
        let variant = match variant.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => RuntimeVariant::from_id(id)?,
            None => detect()?.variant,
        };
        if !variant.supported_here() {
            return Err(format!("CrispASR variant {} does not run on this platform", variant.id()));
        }
        self.start_install_spec(AssetSpec::pinned(variant))
    }

    pub(crate) fn start_install_spec(self: &Arc<Self>, spec: AssetSpec) -> Result<RuntimeStatus, String> {
        let mut inner = lock(&self.inner);
        // Busy until the worker thread (download → install → self-test) has fully finished.
        if inner.status.state.is_active() || inner.handle.as_ref().is_some_and(|h| !h.is_finished()) {
            return Ok(inner.status.clone());
        }
        if let Some(h) = inner.handle.take() {
            let _ = h.join(); // already finished
        }
        let previous = inner.status.clone();
        let mut st = RuntimeStatus::not_installed();
        st.state = RuntimeInstallState::Downloading;
        st.variant = Some(spec.variant);
        st.total_bytes = spec.bytes;
        if previous.state == RuntimeInstallState::Installed {
            st.notice = Some("re-installing; the current runtime is replaced only after verification".into());
        }
        inner.status = st;
        let cancel = Arc::new(AtomicBool::new(false));
        inner.cancel = cancel.clone();
        let snapshot = inner.status.clone();
        let me = Arc::clone(self);
        inner.handle = Some(thread::spawn(move || {
            match me.run_install(&spec, &cancel) {
                Ok(exe) => {
                    let report = run_self_test(spec.variant, &exe);
                    me.update(|s| {
                        if !report.passed {
                            s.error = Some(format!(
                                "installed, but the self-test failed: {}",
                                report.error.as_deref().unwrap_or("unknown error")
                            ));
                        }
                        s.self_test = Some(report);
                    });
                }
                Err(f) => {
                    let (state, msg) = match f {
                        Failure::Cancelled => (RuntimeInstallState::Cancelled, None),
                        Failure::Failed(m) => (RuntimeInstallState::Failed, Some(crate::policy::redact_log_message(&m))),
                    };
                    let restored = Self::load_from_disk(&me.data_dir);
                    me.update(|s| {
                        if restored.state == RuntimeInstallState::Installed {
                            *s = restored;
                            s.notice = Some(match &msg {
                                None => "re-install cancelled; previous runtime kept".into(),
                                Some(m) => format!("re-install failed ({}); previous runtime kept", m),
                            });
                            s.error = None;
                        } else {
                            s.state = state;
                            s.error = msg.clone();
                            s.notice = (state == RuntimeInstallState::Cancelled).then(|| "install cancelled by user".into());
                            if state == RuntimeInstallState::Cancelled {
                                s.downloaded_bytes = 0;
                                s.progress = 0.0;
                            }
                        }
                    });
                }
            }
        }));
        Ok(snapshot)
    }

    /// Cancel an in-progress install (interrupts a stalled transfer immediately).
    pub fn cancel(&self) -> RuntimeStatus {
        lock(&self.inner).cancel.store(true, Ordering::SeqCst);
        if let Some(abort) = lock(&self.abort).as_ref() {
            abort();
        }
        self.status()
    }

    /// Block until the current install (including its self-test) finishes (tests / CLI).
    pub fn wait(&self, timeout: Duration) -> RuntimeStatus {
        let started = Instant::now();
        while lock(&self.inner).handle.as_ref().is_some_and(|h| !h.is_finished()) && started.elapsed() < timeout {
            thread::sleep(Duration::from_millis(20));
        }
        self.status()
    }

    /// Self-test the active runtime; the result is stored in the status.
    pub fn self_test(&self) -> Result<RuntimeSelfTest, String> {
        {
            let inner = lock(&self.inner);
            if inner.status.state.is_active() || inner.handle.as_ref().is_some_and(|h| !h.is_finished()) {
                return Err("runtime install in progress; run the self-test after it finishes".into());
            }
        }
        let Some(variant) = current_variant(&self.data_dir)? else {
            return Err("CrispASR runtime is not installed".into());
        };
        let (_, exe) = load_variant(&self.data_dir, variant)?;
        let report = run_self_test(variant, &exe);
        self.update(|s| s.self_test = Some(report.clone()));
        Ok(report)
    }

    fn run_install(&self, spec: &AssetSpec, cancel: &AtomicBool) -> Result<PathBuf, Failure> {
        let root = runtime_root(&self.data_dir);
        fs::create_dir_all(&root).map_err(|e| Failure::Failed(format!("cannot create {}: {}", root.display(), e)))?;
        let staging = root.join(format!("{}{}", STAGING_PREFIX, uuid::Uuid::new_v4()));
        fs::create_dir_all(&staging).map_err(|e| Failure::Failed(format!("cannot create {}: {}", staging.display(), e)))?;
        let result = self.install_in(spec, &root, &staging, cancel);
        let _ = fs::remove_dir_all(&staging);
        result
    }

    fn check_cancel(cancel: &AtomicBool) -> Result<(), Failure> {
        if cancel.load(Ordering::SeqCst) {
            Err(Failure::Cancelled)
        } else {
            Ok(())
        }
    }

    fn install_in(&self, spec: &AssetSpec, root: &Path, staging: &Path, cancel: &AtomicBool) -> Result<PathBuf, Failure> {
        let archive = staging.join(&spec.file_name);
        let sha = self.download(spec, &archive, cancel)?;
        Self::check_cancel(cancel)?;

        self.update(|s| s.state = RuntimeInstallState::Verifying);
        if sha != spec.sha256 {
            return Err(Failure::Failed(format!(
                "SHA-256 mismatch for {}: expected {}, got {}; nothing was installed",
                spec.file_name, spec.sha256, sha
            )));
        }

        self.update(|s| s.state = RuntimeInstallState::Extracting);
        let extract = staging.join("extract");
        fs::create_dir_all(&extract).map_err(|e| Failure::Failed(format!("cannot create {}: {}", extract.display(), e)))?;
        extract_archive(&archive, &extract).map_err(Failure::Failed)?;
        Self::check_cancel(cancel)?;

        // The archives contain one top-level `crispasr-<platform>/` directory.
        let mut tops: Vec<PathBuf> = fs::read_dir(&extract)
            .map_err(|e| Failure::Failed(format!("cannot list {}: {}", extract.display(), e)))?
            .flatten()
            .map(|e| e.path())
            .collect();
        if tops.len() != 1 || !tops[0].is_dir() {
            return Err(Failure::Failed(format!(
                "unexpected archive layout in {}: expected one top-level directory, found {}",
                spec.file_name,
                tops.len()
            )));
        }
        let unpacked = tops.remove(0);
        let exe_name = spec.variant.exe_name();
        if !unpacked.join(exe_name).is_file() {
            return Err(Failure::Failed(format!("{} does not contain {}", spec.file_name, exe_name)));
        }
        let installed_at = now();
        let manifest = RuntimeManifest {
            schema_version: 1,
            variant: spec.variant,
            version: CRISPASR_VERSION.into(),
            asset: spec.file_name.clone(),
            source_url: spec.url.clone(),
            sha256: sha.clone(),
            bytes: spec.bytes,
            exe: exe_name.into(),
            installed_at: installed_at.clone(),
        };
        write_json_atomic(&unpacked.join(RUNTIME_MANIFEST_FILE), &manifest)
            .map_err(|e| Failure::Failed(format!("cannot write runtime manifest: {}", e)))?;
        Self::check_cancel(cancel)?;

        // Atomic swap: move any previous install aside, rename the new one in, then drop the old.
        let target = root.join(spec.variant.id());
        let old = staging.join("previous");
        let had_old = target.exists();
        if had_old {
            fs::rename(&target, &old).map_err(|e| Failure::Failed(format!("cannot replace {}: {}", target.display(), e)))?;
        }
        if let Err(e) = fs::rename(&unpacked, &target) {
            if had_old {
                let _ = fs::rename(&old, &target);
            }
            return Err(Failure::Failed(format!("atomic install into {} failed: {}", target.display(), e)));
        }
        write_json_atomic(&root.join(CURRENT_FILE), &CurrentPointer { variant: spec.variant })
            .map_err(|e| Failure::Failed(format!("cannot write {}: {}", CURRENT_FILE, e)))?;

        let exe = target.join(exe_name);
        self.update(|s| {
            s.state = RuntimeInstallState::Installed;
            s.install_dir = Some(target.to_string_lossy().into_owned());
            s.exe_path = Some(exe.to_string_lossy().into_owned());
            s.sha256 = Some(sha);
            s.installed_at = Some(installed_at);
            s.progress = 1.0;
            s.error = None;
        });
        Ok(exe)
    }

    /// Stream the asset into `dest`, hashing as it goes. Returns the SHA-256.
    fn download(&self, spec: &AssetSpec, dest: &Path, cancel: &AtomicBool) -> Result<String, Failure> {
        let mut body = self
            .downloader
            .open(&spec.url)
            .map_err(|e| Failure::Failed(format!("download of {} failed: {}", spec.file_name, e)))?;
        *lock(&self.abort) = body.abort_handle();
        let result = (|| {
            Self::check_cancel(cancel)?;
            if let Some(len) = body.content_length() {
                if len != spec.bytes {
                    return Err(Failure::Failed(format!(
                        "{} has {} bytes on the server, expected {}",
                        spec.file_name, len, spec.bytes
                    )));
                }
            }
            let mut file =
                File::create(dest).map_err(|e| Failure::Failed(format!("cannot write {}: {}", dest.display(), e)))?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; READ_BUF];
            let mut written = 0u64;
            let mut last = Instant::now() - Duration::from_secs(1);
            loop {
                Self::check_cancel(cancel)?;
                let n = match body.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        Self::check_cancel(cancel)?;
                        return Err(Failure::Failed(format!("download of {} interrupted: {}", spec.file_name, e)));
                    }
                };
                written += n as u64;
                if written > spec.bytes {
                    return Err(Failure::Failed(format!("{} is larger than the expected {} bytes", spec.file_name, spec.bytes)));
                }
                file.write_all(&buf[..n]).map_err(|e| Failure::Failed(format!("write failed (disk full?): {}", e)))?;
                hasher.update(&buf[..n]);
                if last.elapsed() >= Duration::from_millis(100) {
                    last = Instant::now();
                    let total = spec.bytes;
                    self.update(|s| {
                        s.downloaded_bytes = written;
                        s.progress = (written as f64 / total as f64).min(1.0);
                    });
                }
            }
            Self::check_cancel(cancel)?;
            file.sync_all().map_err(|e| Failure::Failed(format!("fsync failed: {}", e)))?;
            if written != spec.bytes {
                return Err(Failure::Failed(format!(
                    "download of {} truncated: {} of {} bytes",
                    spec.file_name, written, spec.bytes
                )));
            }
            self.update(|s| {
                s.downloaded_bytes = written;
                s.progress = 1.0;
            });
            Ok(hex::encode(hasher.finalize()))
        })();
        *lock(&self.abort) = None;
        drop(body);
        result
    }
}

/// The bundled native engines need the Visual C++ runtime, which a clean Windows may lack.
/// Microsoft's permanent link to the x64 installer.
pub(crate) const VC_REDIST_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";

/// `openmp`: also require `vcomp140.dll` (llama.cpp ships its own OpenMP runtime).
pub(crate) fn require_vc_runtime(openmp: bool) -> Result<(), String> {
    let _ = openmp; // used on Windows x64 only
    #[cfg(all(windows, target_arch = "x86_64"))]
    if ["msvcp140.dll", "vcruntime140_1.dll"].iter().chain(openmp.then_some(&"vcomp140.dll")).any(|dll| !system32().join(dll).is_file()) {
        return Err(format!("Lectraの実行にはMicrosoft Visual C++ 再頒布可能パッケージが必要です。こちらからインストールしてください: {VC_REDIST_URL} / Lectra needs the Microsoft Visual C++ Redistributable. Install it from: {VC_REDIST_URL}"));
    }
    Ok(())
}

/// Extract `.zip` / `.tar.gz` with the OS `tar` (bsdtar on Windows 10+ and macOS handles both;
/// Linux releases are `.tar.gz` only, for GNU tar). Absolute paths and `..` entries are not extracted
/// outside `dest` by default.
pub(crate) fn extract_archive(archive: &Path, dest: &Path) -> Result<(), String> {
    if archive.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) {
        // `extract` rejects entries that would land outside `dest`.
        let failed = |e: String| format!("extracting {} failed: {e}", archive.display());
        let file = std::fs::File::open(archive).map_err(|e| failed(e.to_string()))?;
        return zip::ZipArchive::new(file)
            .and_then(|mut zip| zip.extract(dest))
            .map_err(|e| failed(e.to_string()));
    }
    #[cfg(windows)]
    let tar = system32().join("tar.exe");
    #[cfg(not(windows))]
    let tar = PathBuf::from(system_tool("tar"));
    let mut cmd = hidden_command(&tar);
    cmd.arg("-xf").arg(archive).arg("-C").arg(dest);
    let out = run_with_timeout(&mut cmd, Duration::from_secs(600))?;
    if !out.success {
        return Err(format!("extracting {} failed ({:?}): {}", archive.display(), out.code, out.stderr.trim()));
    }
    Ok(())
}
