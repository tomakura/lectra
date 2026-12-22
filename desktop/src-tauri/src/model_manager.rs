//! In-app model management for first-run onboarding (SPEC-01 §3.1, §4, §5).
//!
//! - Built-in catalog of ASR and LLM models. Nothing is downloaded automatically.
//! - Per-model state machine: `not_installed → downloading → verifying → installed`, with
//!   `failed` / `cancelled` as terminal error states. State is mirrored on disk in
//!   `<models_dir>/<model_dir>/model.json`, written atomically only after verification.
//! - Downloads stream into `<file>.part`, are hashed incrementally (SHA-256), checked against the
//!   expected hash and the free disk space, and only then atomically renamed into place. A
//!   failure or cancellation removes the partial file.
//! - Transport is pluggable (`ModelDownloader`). The default `HttpDownloader` adds no network
//!   crate: loopback `http://127.0.0.1` / `http://localhost` (tests, local mirrors) uses a tiny
//!   std-only HTTP/1.0 client, and `https://` goes through the OS-provided `curl` (macOS and
//!   Windows 10+ ship it). Any other scheme is rejected.
//!
//! MUST (SPEC-01 §1, §4): nothing here is on the recording path. Every failure becomes a model
//! status value; recording-only mode stays fully usable when models are missing or offline.
//! This module has no dependency on `server/`.

use crate::settings::looks_like_secret;
use crate::asr_runtime;
use crate::crispasr_engine::{runtime_label, AsrModel, AudioInput, CrispAsrEngine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const MANIFEST_FILE: &str = "model.json";
const READ_BUF: usize = 256 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

// ====================================================================== catalog

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    Asr,
    Llm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMethod {
    /// A single GGUF weights file fetched over HTTPS into `<models_dir>/<model_dir>/`.
    DirectDownload,
}

/// One downloadable quantization variant of a catalog model.
#[derive(Debug, Clone)]
pub struct QuantizationVariant {
    pub id: &'static str,
    pub label: &'static str,
    /// Download size of this variant (exact for pinned GGUF files).
    pub approx_bytes: u64,
    /// Approximate peak memory while running (ASR: Metal RSS measured by the publisher).
    pub peak_memory_bytes: Option<u64>,
    /// Overall WER (%) published for this quantization (`None` = not published).
    pub wer_percent: Option<f64>,
    /// Overall CER (%) published for Japanese/character-based ASR (`None` = not published).
    pub cer_percent: Option<f64>,
    /// Share of outputs identical to the fp32 reference (%) (`None` = not published).
    pub same_as_reference_percent: Option<f64>,
    /// Published primary benchmark score for LLMs (e.g. MMLU-Pro, 0..100).
    pub benchmark_score: Option<f64>,
    /// Published secondary benchmark score for LLMs (e.g. GPQA Diamond, 0..100).
    pub secondary_score: Option<f64>,
    /// Where the numbers come from (shown next to them in the UI).
    pub source_note: Option<&'static str>,
    /// Hugging Face repository (`DirectDownload` models).
    pub repo_id: Option<&'static str>,
    /// Weights file verified against `primary_sha256` (the LFS object id pinned per variant).
    pub primary_file: &'static str,
    pub primary_sha256: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub model_id: &'static str,
    pub display_name: &'static str,
    pub kind: ModelKind,
    pub family: &'static str,
    pub parameters: &'static str,
    pub recommended_ram_gb: Option<u32>,
    pub low_memory: bool,
    pub install_method: InstallMethod,
    pub default_quantization: &'static str,
    pub quantizations: &'static [QuantizationVariant],
    pub reference_url: Option<&'static str>,
    pub notes: &'static str,
}

impl CatalogEntry {
    pub fn default_variant(&self) -> &'static QuantizationVariant {
        self.variant(self.default_quantization).expect("catalog default quantization exists")
    }

    pub fn variant(&self, id: &str) -> Option<&'static QuantizationVariant> {
        self.quantizations.iter().find(|q| q.id == id)
    }

    /// Variant for a user-supplied quantization id (`None`/empty = catalog default).
    pub fn resolve_variant(&self, id: Option<&str>) -> Result<&'static QuantizationVariant, String> {
        match id.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(self.default_variant()),
            Some(q) => self.variant(q).ok_or_else(|| {
                let ids: Vec<&str> = self.quantizations.iter().map(|v| v.id).collect();
                format!("unknown quantization '{}' for model '{}' (available: {})", q, self.model_id, ids.join(", "))
            }),
        }
    }
}

const MB: u64 = 1_000_000;

/// Hugging Face endpoint used to build `resolve/main` URLs (overridable for mirrors/tests).
pub const DEFAULT_HF_ENDPOINT: &str = "https://huggingface.co";

/// Source note for the Cohere Transcribe GGUF numbers (DESIGN-crispasr §3.1).
const CSTR_NOTE: &str = "配布者(cstr)による計測。第三者検証ではない";
const CSTR_NOTE_NANO_Q4: &str = "配布者(cstr)による計測。第三者検証ではない。WER は未公表（CER 0.72%）";
const LLM_BENCHMARK_NOTE: &str = "公式ベースモデルの公開ベンチマーク (MMLU-Pro / GPQA Diamond)";

/// Pinned single-file GGUF quantization of a Cohere Transcribe repository (run by CrispASR).
#[allow(clippy::too_many_arguments)]
const fn gguf(
    id: &'static str,
    label: &'static str,
    bytes: u64,
    repo: &'static str,
    file: &'static str,
    sha256: &'static str,
    peak_memory_bytes: u64,
    wer_percent: Option<f64>,
    same_as_reference_percent: Option<f64>,
    source_note: &'static str,
) -> QuantizationVariant {
    QuantizationVariant {
        id,
        label,
        approx_bytes: bytes,
        peak_memory_bytes: Some(peak_memory_bytes),
        wer_percent,
        cer_percent: None,
        same_as_reference_percent,
        benchmark_score: None,
        secondary_score: None,
        source_note: Some(source_note),
        repo_id: Some(repo),
        primary_file: file,
        primary_sha256: Some(sha256),
    }
}

/// Pinned single-file GGUF of an instruction-tuned LLM, run by the built-in llama.cpp runtime.
/// Peak memory ≈ weights + the 16K-token KV cache and compute buffers.
#[allow(clippy::too_many_arguments)]
const fn llm_gguf(
    id: &'static str,
    label: &'static str,
    bytes: u64,
    repo: &'static str,
    file: &'static str,
    sha256: &'static str,
    benchmark_score: f64,
    secondary_score: f64,
) -> QuantizationVariant {
    QuantizationVariant {
        id,
        label,
        approx_bytes: bytes,
        peak_memory_bytes: Some(bytes + 1_500 * MB),
        wer_percent: None,
        cer_percent: None,
        same_as_reference_percent: None,
        benchmark_score: Some(benchmark_score),
        secondary_score: Some(secondary_score),
        source_note: Some(LLM_BENCHMARK_NOTE),
        repo_id: Some(repo),
        primary_file: file,
        primary_sha256: Some(sha256),
    }
}

const COHERE_2B_REPO: &str = "cstr/cohere-transcribe-2.0-GGUF";
const COHERE_NANO_REPO: &str = "cstr/cohere-transcribe-2.0-nano-GGUF";

pub fn catalog() -> &'static [CatalogEntry] {
    static CATALOG: &[CatalogEntry] = &[
        CatalogEntry {
            model_id: "cohere-transcribe-2.0",
            display_name: "Cohere Transcribe 2.0",
            kind: ModelKind::Asr,
            family: "cohere-transcribe",
            parameters: "2B",
            // q8_0 peaks at ~4.7 GB RSS on CPU (~2.6 GB with GPU offload), measured with CrispASR.
            recommended_ram_gb: Some(8),
            low_memory: false,
            install_method: InstallMethod::DirectDownload,
            default_quantization: "q8_0",
            quantizations: &[
                gguf("q8_0", "Q8_0 (推奨 · 基準とほぼ同一)", 2_313_732_064, COHERE_2B_REPO, "cohere-transcribe-2-q8_0.gguf", "4f9e7fa9b5af1f4f993d6984f2218ffa38502a8578dc821f99aecefbea561820", 2_500 * MB, Some(4.98), Some(99.0), CSTR_NOTE),
                gguf("q6_k", "Q6_K", 1_799_415_776, COHERE_2B_REPO, "cohere-transcribe-2-q6_k.gguf", "ec82474c15aaa0b071b58fdb94fb989224fd4d44b1916dbcd0038b8d11a35fc9", 2_000 * MB, Some(4.99), Some(96.6), CSTR_NOTE),
                gguf("q5_k", "Q5_K", 1_517_371_360, COHERE_2B_REPO, "cohere-transcribe-2-q5_k.gguf", "f13ebce25f139a2cff7055b185a54238bc63f47f849ca41cedc5592a9761bb41", 1_800 * MB, Some(4.98), Some(94.8), CSTR_NOTE),
                gguf("q4_k", "Q4_K (省容量)", 1_251_917_792, COHERE_2B_REPO, "cohere-transcribe-2-q4_k.gguf", "1d20179c4e6a1025b88be8b688e0fd3889064d81e78ba035c5dc9d1e1a722960", 1_500 * MB, Some(5.00), Some(89.2), CSTR_NOTE),
            ],
            reference_url: Some("https://huggingface.co/cstr/cohere-transcribe-2.0-GGUF"),
            notes: "Default ASR (SPEC-01 §4). Single-file GGUF run by the CrispASR runtime (CUDA / Vulkan / Metal / CPU); recommended on GPU variants.",
        },
        CatalogEntry {
            model_id: "cohere-transcribe-2.0-nano",
            display_name: "Cohere Transcribe 2.0 Nano",
            kind: ModelKind::Asr,
            family: "cohere-transcribe",
            parameters: "450M",
            recommended_ram_gb: None,
            low_memory: true,
            install_method: InstallMethod::DirectDownload,
            default_quantization: "q8_0",
            quantizations: &[
                gguf("q8_0", "Q8_0 (推奨 · 基準とほぼ同一)", 504_498_240, COHERE_NANO_REPO, "cohere-transcribe-2-nano-q8_0.gguf", "190d17c4cc5eb57cea55d4b8dae41ec1c033c6f7e8a7bd1efcd526d0cc4e9037", 790 * MB, Some(5.97), Some(98.6), CSTR_NOTE),
                gguf("q5_k", "Q5_K", 338_856_000, COHERE_NANO_REPO, "cohere-transcribe-2-nano-q5_k.gguf", "3382370e11f8bc6bf69e98873af20fc8fdb04f30bdc57521640f740405f5acbe", 640 * MB, Some(6.01), Some(91.6), CSTR_NOTE),
                gguf("q4_k", "Q4_K (最軽量)", 283_641_920, COHERE_NANO_REPO, "cohere-transcribe-2-nano-q4_k.gguf", "8371a9b6f043166d2775094de78bf070f949959abb5739be247c5300b8deb3b6", 500 * MB, None, None, CSTR_NOTE_NANO_Q4),
            ],
            reference_url: Some("https://huggingface.co/cstr/cohere-transcribe-2.0-nano-GGUF"),
            notes: "Lightweight ASR (SPEC-01 §2, §4). Single-file GGUF run by the CrispASR runtime; recommended on the CPU variant and low-memory machines.",
        },
        CatalogEntry {
            model_id: "qwen3.5-9b-gguf",
            display_name: "Qwen 3.5 9B",
            kind: ModelKind::Llm,
            family: "qwen3.5",
            parameters: "9B",
            recommended_ram_gb: Some(16),
            low_memory: false,
            install_method: InstallMethod::DirectDownload,
            default_quantization: "q4_k_m",
            quantizations: &[
                llm_gguf("q8_0", "Q8_0 (高精度)", 9_527_502_048, "unsloth/Qwen3.5-9B-GGUF", "Qwen3.5-9B-Q8_0.gguf", "809626574d0cb43d4becfa56169980da2bb448f2299270f7be443cb89d0a6ae4", 82.5, 81.7),
                llm_gguf("q4_k_m", "Q4_K_M (推奨 · バランス)", 5_680_522_464, "unsloth/Qwen3.5-9B-GGUF", "Qwen3.5-9B-Q4_K_M.gguf", "03b74727a860a56338e042c4420bb3f04b2fec5734175f4cb9fa853daf52b7e8", 82.5, 81.7),
                llm_gguf("q3_k_m", "Q3_K_M (省メモリ)", 4_673_643_744, "unsloth/Qwen3.5-9B-GGUF", "Qwen3.5-9B-Q3_K_M.gguf", "8fed90306e4f019e2bf35f3766470b7bc59ea1a9dae00f5ceb20b43cb5514393", 82.5, 81.7),
                llm_gguf("q2_k", "Q2_K (超軽量 · UD-XL)", 4_121_781_472, "unsloth/Qwen3.5-9B-GGUF", "Qwen3.5-9B-UD-Q2_K_XL.gguf", "fcea605227c939525a4145349a082f603d7e5df639be3d88b7aa1e883517552c", 82.5, 81.7),
            ],
            reference_url: Some("https://huggingface.co/Qwen/Qwen3.5-9B"),
            notes: "Standard built-in summarizer (llama.cpp). Highest Japanese score of the small open models on Nejumi Leaderboard 4 (Sep 2026). Apache 2.0. 16GB RAM / 8GB+ VRAM.",
        },
        CatalogEntry {
            model_id: "qwen3.5-4b-gguf",
            display_name: "Qwen 3.5 4B",
            kind: ModelKind::Llm,
            family: "qwen3.5",
            parameters: "4B",
            recommended_ram_gb: Some(8),
            low_memory: true,
            install_method: InstallMethod::DirectDownload,
            default_quantization: "q4_k_m",
            quantizations: &[
                llm_gguf("q8_0", "Q8_0 (高精度)", 4_482_403_488, "unsloth/Qwen3.5-4B-GGUF", "Qwen3.5-4B-Q8_0.gguf", "10cc391b403021dd11c614679d2fd92f611c3681d29e29651b717316965d61e1", 79.1, 76.2),
                llm_gguf("q4_k_m", "Q4_K_M (推奨 · バランス)", 2_740_937_888, "unsloth/Qwen3.5-4B-GGUF", "Qwen3.5-4B-Q4_K_M.gguf", "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4", 79.1, 76.2),
                llm_gguf("q3_k_m", "Q3_K_M (省メモリ)", 2_293_388_448, "unsloth/Qwen3.5-4B-GGUF", "Qwen3.5-4B-Q3_K_M.gguf", "d6981ab4d77ba712b48ef69d69042d75b5e39b9dce5fb5a5b054fd08e06afb95", 79.1, 76.2),
                llm_gguf("q2_k", "Q2_K (超軽量 · UD-XL)", 1_940_825_248, "unsloth/Qwen3.5-4B-GGUF", "Qwen3.5-4B-UD-Q2_K_XL.gguf", "79aa0b583c888976013002f66b9f617070d91cf8de6a09dc775983640ac59463", 79.1, 76.2),
            ],
            reference_url: Some("https://huggingface.co/Qwen/Qwen3.5-4B"),
            notes: "Lightweight built-in summarizer (llama.cpp) for 8GB machines. Best Japanese score among models under 5B on Nejumi Leaderboard 4 (Sep 2026). Apache 2.0.",
        },
        CatalogEntry {
            model_id: "gemma-4-e4b-gguf",
            display_name: "Gemma 4 E4B",
            kind: ModelKind::Llm,
            family: "gemma4",
            parameters: "E4B",
            recommended_ram_gb: Some(8),
            low_memory: true,
            install_method: InstallMethod::DirectDownload,
            default_quantization: "q4_k_m",
            quantizations: &[
                llm_gguf("q8_0", "Q8_0 (高精度)", 8_192_953_472, "unsloth/gemma-4-E4B-it-GGUF", "gemma-4-E4B-it-Q8_0.gguf", "f8854aa4480df62585a279e7ca0a881554fc18a41c59c4f62642d16a2ae47012", 69.4, 58.6),
                llm_gguf("q4_k_m", "Q4_K_M (推奨 · バランス)", 4_977_171_584, "unsloth/gemma-4-E4B-it-GGUF", "gemma-4-E4B-it-Q4_K_M.gguf", "85a896a047553e842f25297ee5b031d64ff30147d9c4af17b1e4b394cd1fab87", 69.4, 58.6),
                llm_gguf("q3_k_m", "Q3_K_M (省メモリ)", 4_058_137_728, "unsloth/gemma-4-E4B-it-GGUF", "gemma-4-E4B-it-Q3_K_M.gguf", "0980898d0e7d9c75cea05141bf4010393312101ef6cf5b31f8197e0de18655f4", 69.4, 58.6),
                llm_gguf("q2_k", "Q2_K (超軽量 · UD-XL)", 3_757_419_648, "unsloth/gemma-4-E4B-it-GGUF", "gemma-4-E4B-it-UD-Q2_K_XL.gguf", "cc92186419be169e992a1df01978828a0d4cf3a5962379ff403c8d55f6faff78", 69.4, 58.6),
            ],
            reference_url: Some("https://huggingface.co/google/gemma-4-E4B-it"),
            notes: "Fastest built-in summarizer (llama.cpp); natural Japanese prose. Slightly lower Japanese benchmark score than Qwen 3.5. Apache 2.0.",
        },
        CatalogEntry {
            model_id: "gemma-4-12b-gguf",
            display_name: "Gemma 4 12B",
            kind: ModelKind::Llm,
            family: "gemma4",
            parameters: "12B",
            recommended_ram_gb: Some(16),
            low_memory: false,
            install_method: InstallMethod::DirectDownload,
            default_quantization: "q4_k_m",
            quantizations: &[
                llm_gguf("q5_k_m", "Q5_K_M (高精度)", 8_413_576_000, "unsloth/gemma-4-12b-it-GGUF", "gemma-4-12b-it-Q5_K_M.gguf", "32c554c7d1338a23837ae39b3db482213a4a642f96df3b2619f516a2375d16cd", 77.2, 78.8),
                llm_gguf("q4_k_m", "Q4_K_M (推奨 · バランス)", 7_121_861_440, "unsloth/gemma-4-12b-it-GGUF", "gemma-4-12b-it-Q4_K_M.gguf", "0a270ec9fe6b34f4a0d33992b6135117b484ebc4766ab76b51d4ae8c457e4c42", 77.2, 78.8),
                llm_gguf("q3_k_m", "Q3_K_M (省メモリ)", 5_693_872_960, "unsloth/gemma-4-12b-it-GGUF", "gemma-4-12b-it-Q3_K_M.gguf", "dbf58f4c413b82b27106867eb42f7087e4172a172f6f201e2e11598a6582e504", 77.2, 78.8),
                llm_gguf("q2_k", "Q2_K (超軽量 · UD-XL)", 4_661_419_840, "unsloth/gemma-4-12b-it-GGUF", "gemma-4-12b-it-UD-Q2_K_XL.gguf", "aa6e1ccf5cd1c5340c4786f0bda2478181327f14aba2359e51e455d02c90bff3", 77.2, 78.8),
            ],
            reference_url: Some("https://huggingface.co/google/gemma-4-12b-it"),
            notes: "Higher-quality built-in summarizer (llama.cpp) for long lectures; needs a GPU with 12GB+ VRAM or 16GB+ unified memory. Apache 2.0.",
        },
    ];
    CATALOG
}

pub fn catalog_entry(model_id: &str) -> Option<&'static CatalogEntry> {
    catalog().iter().find(|e| e.model_id == model_id)
}

/// Filesystem-safe directory name for a model id (`:` and `/` are invalid on Windows).
pub fn model_dir_name(model_id: &str) -> String {
    model_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect()
}

// ====================================================================== status types

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelState {
    NotInstalled,
    Downloading,
    Verifying,
    Installed,
    Failed,
    Cancelled,
}

impl ModelState {
    pub fn is_active(self) -> bool {
        matches!(self, ModelState::Downloading | ModelState::Verifying)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    NotVerified,
    /// SHA-256 matches the pinned/expected hash.
    Verified,
    /// No expected hash was pinned; the computed hash is recorded for later re-verification.
    Unpinned,
    Mismatch,
    /// Manifest says installed but the weights file is gone.
    Missing,
    /// Installed in a format the current runtime no longer uses (e.g. the MLX weights from
    /// before the CrispASR/GGUF switch); a re-download is required.
    Outdated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuantizationOption {
    pub id: String,
    pub label: String,
    /// Download size (exact for pinned GGUF files).
    pub approx_bytes: u64,
    pub is_default: bool,
    /// Approximate peak memory while running (`None` = unknown).
    pub peak_memory_bytes: Option<u64>,
    /// Published overall WER in percent (`None` = not published).
    pub wer_percent: Option<f64>,
    /// Published overall CER in percent (`None` = not published).
    #[serde(default)]
    pub cer_percent: Option<f64>,
    /// Published share of outputs identical to the fp32 reference, in percent.
    pub same_as_reference_percent: Option<f64>,
    /// Published primary benchmark score for LLMs (e.g. MMLU-Pro, 0..100).
    #[serde(default)]
    pub benchmark_score: Option<f64>,
    /// Published secondary benchmark score for LLMs (e.g. GPQA Diamond, 0..100).
    #[serde(default)]
    pub secondary_score: Option<f64>,
    /// Provenance of the numbers above (publisher-measured, not third-party verified).
    pub source_note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStatus {
    pub model_id: String,
    pub display_name: String,
    pub kind: ModelKind,
    pub family: String,
    pub parameters: String,
    pub approx_bytes: u64,
    pub recommended_ram_gb: Option<u32>,
    pub low_memory: bool,
    pub install_method: InstallMethod,
    pub reference_url: Option<String>,
    pub has_default_source: bool,
    pub notes: String,
    /// Quantization the status describes: the installed one, the one being downloaded, or the
    /// catalog default when nothing is installed.
    pub selected_quantization: String,
    pub available_quantizations: Vec<QuantizationOption>,
    /// Hugging Face repository of the selected variant (`DirectDownload` models).
    pub repo_id: Option<String>,

    pub state: ModelState,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    /// True while `total_bytes` is the catalog estimate rather than the server's Content-Length.
    pub total_is_estimate: bool,
    pub progress: f64,
    pub local_dir: String,
    pub local_path: Option<String>,
    /// Source URL with query string / fragment stripped (signed URLs never persisted).
    pub source_url: Option<String>,
    pub sha256: Option<String>,
    pub expected_sha256: Option<String>,
    pub verification: VerificationStatus,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub installed_at: Option<String>,
    pub updated_at: String,
}

impl ModelStatus {
    fn initial(entry: &CatalogEntry, models_dir: &Path) -> Self {
        Self::initial_for(entry, entry.default_variant(), models_dir)
    }

    fn initial_for(entry: &CatalogEntry, variant: &QuantizationVariant, models_dir: &Path) -> Self {
        Self {
            model_id: entry.model_id.into(),
            display_name: entry.display_name.into(),
            kind: entry.kind,
            family: entry.family.into(),
            parameters: entry.parameters.into(),
            approx_bytes: variant.approx_bytes,
            recommended_ram_gb: entry.recommended_ram_gb,
            low_memory: entry.low_memory,
            install_method: entry.install_method,
            reference_url: entry.reference_url.map(Into::into),
            has_default_source: variant.repo_id.is_some(),
            notes: entry.notes.into(),
            selected_quantization: variant.id.into(),
            available_quantizations: entry
                .quantizations
                .iter()
                .map(|q| QuantizationOption {
                    id: q.id.into(),
                    label: q.label.into(),
                    approx_bytes: q.approx_bytes,
                    is_default: q.id == entry.default_quantization,
                    peak_memory_bytes: q.peak_memory_bytes,
                    wer_percent: q.wer_percent,
                    cer_percent: q.cer_percent,
                    same_as_reference_percent: q.same_as_reference_percent,
                    benchmark_score: q.benchmark_score,
                    secondary_score: q.secondary_score,
                    source_note: q.source_note.map(Into::into),
                })
                .collect(),
            repo_id: variant.repo_id.map(Into::into),
            state: ModelState::NotInstalled,
            downloaded_bytes: 0,
            total_bytes: Some(variant.approx_bytes),
            total_is_estimate: true,
            progress: 0.0,
            local_dir: models_dir.join(model_dir_name(entry.model_id)).to_string_lossy().into_owned(),
            local_path: None,
            source_url: None,
            sha256: None,
            expected_sha256: variant.primary_sha256.map(Into::into),
            verification: VerificationStatus::NotVerified,
            error: None,
            notice: None,
            installed_at: None,
            updated_at: now(),
        }
    }

    fn reset_to_not_installed(&mut self, entry: &CatalogEntry, models_dir: &Path) {
        *self = Self::initial(entry, models_dir);
    }

    fn reset_for_variant(&mut self, entry: &CatalogEntry, variant: &QuantizationVariant, models_dir: &Path) {
        *self = Self::initial_for(entry, variant, models_dir);
    }
}

/// On-disk record `<models_dir>/<model_dir>/model.json`, written only after verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelManifest {
    pub schema_version: u32,
    pub model_id: String,
    pub kind: ModelKind,
    pub install_method: InstallMethod,
    pub file_name: Option<String>,
    pub source_url: Option<String>,
    pub bytes: u64,
    pub sha256: Option<String>,
    pub expected_sha256: Option<String>,
    pub verification: VerificationStatus,
    pub installed_at: String,
    pub verified_at: Option<String>,
    /// Installed quantization variant id (absent in manifests written before variants existed).
    #[serde(default)]
    pub quantization: Option<String>,
    /// Hugging Face repository the file came from (absent for custom `source_url` installs).
    #[serde(default)]
    pub repo_id: Option<String>,
}

/// Why an installed `DirectDownload` manifest no longer matches the catalog (`None` = it does).
/// Pre-GGUF installs (MLX `model.safetensors` + companions, quantization `8bit` / `6bit` /
/// `bf16`) land here and must be re-downloaded.
pub fn manifest_outdated_reason(entry: &CatalogEntry, manifest: &ModelManifest) -> Option<String> {
    if manifest.install_method != InstallMethod::DirectDownload || entry.install_method != InstallMethod::DirectDownload {
        return None;
    }
    let variant = manifest.quantization.as_deref().and_then(|q| entry.variant(q));
    match (variant, manifest.file_name.as_deref()) {
        (Some(v), Some(f)) if f == v.primary_file => None,
        _ => Some(format!(
            "installed files (quantization {}, file {}) are an old format no longer used by the ASR runtime; re-download required",
            manifest.quantization.as_deref().unwrap_or("unknown"),
            manifest.file_name.as_deref().unwrap_or("unknown")
        )),
    }
}

/// `https://huggingface.co/{repo}/resolve/main/{file}` (endpoint overridable for mirrors).
pub fn hf_resolve_url(endpoint: &str, repo_id: &str, file: &str) -> String {
    format!("{}/{}/resolve/main/{}", endpoint.trim_end_matches('/'), repo_id, file)
}

/// Weights file names must be plain file names (no traversal out of the model dir).
fn safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != MANIFEST_FILE
        && !name.contains(['/', '\\'])
        && !name.ends_with(".part")
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn redact(s: &str) -> String {
    crate::policy::redact_log_message(s)
}

/// Strip query/fragment so signed download URLs are never persisted or logged.
pub fn display_url(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or("").to_string()
}

pub fn normalize_sha256(s: &str) -> Result<String, String> {
    let h = s.trim().to_ascii_lowercase();
    if h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(h)
    } else {
        Err("expected_sha256 must be 64 hex characters".into())
    }
}

// ====================================================================== URL policy

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Parse an `http://` URL whose host is loopback (127.0.0.1 / localhost / [::1]).
pub fn parse_loopback_http(url: &str) -> Option<LoopbackUrl> {
    let rest = url.strip_prefix("http://").or_else(|| {
        url.get(..7).filter(|p| p.eq_ignore_ascii_case("http://")).map(|_| &url[7..])
    })?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let host = &stripped[..end];
        let port = stripped[end + 1..].strip_prefix(':').map(|p| p.parse().ok()).unwrap_or(Some(80))?;
        (host.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (authority.to_string(), 80),
        }
    };
    let h = host.to_ascii_lowercase();
    if !matches!(h.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    Some(LoopbackUrl { host: h, port, path: path.to_string() })
}

/// Only HTTPS, or plain HTTP to loopback (local tests, local mirror).
pub fn validate_source_url(url: &str) -> Result<(), String> {
    let u = url.trim();
    if u.is_empty() {
        return Err("source_url must not be empty".into());
    }
    if looks_like_secret(u) {
        return Err("source_url must not embed credentials (userinfo / token query)".into());
    }
    if u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("source_url must not contain whitespace".into());
    }
    let lower = u.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        if host.is_empty() {
            return Err("source_url has no host".into());
        }
        return Ok(());
    }
    if lower.starts_with("http://") {
        return match parse_loopback_http(u) {
            Some(_) => Ok(()),
            None => Err("plain http:// is only allowed for 127.0.0.1 / localhost; use https://".into()),
        };
    }
    Err("only https:// URLs (or http://127.0.0.1 / http://localhost) are allowed".into())
}

// ====================================================================== transport

/// A streaming response body. `content_length` is queried after the body is opened.
pub trait DownloadBody: Read + Send {
    fn content_length(&self) -> Option<u64> {
        None
    }
    /// Kill switch usable from another thread while `read` is blocked (stalled transfer).
    /// `ModelManager::cancel` calls it so cancellation is immediate (M5).
    fn abort_handle(&self) -> Option<AbortHandle> {
        None
    }
}

/// Thread-safe "abort this transfer now" callback.
pub type AbortHandle = Arc<dyn Fn() + Send + Sync>;

/// Absolute path of a system tool on macOS / Linux (GUI apps launched from Finder get a minimal
/// `PATH`), falling back to a `PATH` lookup.
pub fn system_tool(name: &str) -> String {
    if cfg!(unix) {
        for dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
            let p = Path::new(dir).join(name);
            if p.is_file() {
                return p.to_string_lossy().into_owned();
            }
        }
    }
    if cfg!(windows) {
        let exe = if name.ends_with(".exe") { name.to_string() } else { format!("{}.exe", name) };
        // Prefer the OS copy (curl.exe / tar.exe ship in System32 since Windows 10 1803) so a
        // different build earlier on PATH (e.g. Git for Windows' curl) is never picked up.
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let p = Path::new(&root).join("System32").join(&exe);
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
        return exe;
    }
    name.to_string()
}

/// Pluggable download transport. Implementations must not buffer the whole body in memory;
/// dropping the body must abort the transfer (that is how cancellation works).
pub trait ModelDownloader: Send + Sync {
    fn open(&self, url: &str) -> Result<Box<dyn DownloadBody>, String>;
}

/// Default transport: std loopback client for `http://localhost`, OS `curl` for `https://`.
#[derive(Debug, Clone)]
pub struct HttpDownloader {
    pub curl_program: String,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    /// curl `--max-filesize` (refuse absurd responses before writing them to disk).
    pub max_filesize_bytes: u64,
    /// curl `--speed-limit` / `--speed-time`: abort when slower than this many bytes/s for
    /// `stall_seconds` (a stalled CDN connection never hangs the wizard forever).
    pub min_speed_bytes_per_sec: u64,
    pub stall_seconds: u64,
}

impl Default for HttpDownloader {
    fn default() -> Self {
        Self {
            curl_program: system_tool("curl"),
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(120),
            max_filesize_bytes: 64 * GIB,
            min_speed_bytes_per_sec: 1024,
            stall_seconds: 60,
        }
    }
}

impl ModelDownloader for HttpDownloader {
    fn open(&self, url: &str) -> Result<Box<dyn DownloadBody>, String> {
        validate_source_url(url)?;
        if let Some(lb) = parse_loopback_http(url) {
            let resp = loopback_request("GET", &lb, None, self.connect_timeout, self.read_timeout)?;
            if !(200..300).contains(&resp.status) {
                return Err(format!("HTTP {} from {}", resp.status, display_url(url)));
            }
            return Ok(Box::new(resp));
        }
        CurlBody::spawn(self, url).map(|b| Box::new(b) as Box<dyn DownloadBody>)
    }
}

// ---------------------------------------------------------------- std loopback HTTP/1.0 client

pub struct LoopbackResponse {
    pub status: u16,
    pub content_length: Option<u64>,
    reader: Box<dyn Read + Send>,
}

impl Read for LoopbackResponse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl DownloadBody for LoopbackResponse {
    fn content_length(&self) -> Option<u64> {
        self.content_length
    }
}

/// Minimal HTTP/1.0 request to a loopback address. Handles Content-Length, chunked and
/// read-until-close bodies. Redirects are not followed.
pub fn loopback_request(
    method: &str,
    url: &LoopbackUrl,
    body: Option<&[u8]>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<LoopbackResponse, String> {
    loopback_request_with_body(
        method,
        url,
        body.map(|bytes| LoopbackBody { content_type: "application/json", length: bytes.len() as u64, reader: bytes }),
        None,
        connect_timeout,
        read_timeout,
    )
}

pub(crate) struct LoopbackBody<'a, R> {
    pub content_type: &'a str,
    pub length: u64,
    pub reader: R,
}

pub(crate) fn loopback_request_with_body(
    method: &str,
    url: &LoopbackUrl,
    body: Option<LoopbackBody<'_, impl Read>>,
    bearer: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<LoopbackResponse, String> {
    let addr = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}: {}", url.host, e))?
        .next()
        .ok_or_else(|| format!("cannot resolve {}", url.host))?;
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| format!("cannot connect to {}:{}: {}", url.host, url.port, e))?;
    stream.set_read_timeout(Some(read_timeout)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(read_timeout)).map_err(|e| e.to_string())?;
    let host_header = if url.host == "::1" { format!("[::1]:{}", url.port) } else { format!("{}:{}", url.host, url.port) };
    let mut req = format!(
        "{} {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: lectra-desktop\r\nAccept: */*\r\nConnection: close\r\n",
        method, url.path, host_header
    );
    if let Some(key) = bearer {
        req.push_str(&format!("Authorization: Bearer {key}\r\n"));
    }
    if let Some(b) = &body {
        req.push_str(&format!("Content-Type: {}\r\nContent-Length: {}\r\n", b.content_type, b.length));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| format!("request write failed: {}", e))?;
    if let Some(b) = body {
        let sent = io::copy(&mut b.reader.take(b.length), &mut stream).map_err(|e| format!("request write failed: {}", e))?;
        if sent != b.length {
            return Err("request body ended before its Content-Length".into());
        }
    }

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).map_err(|e| format!("response read failed: {}", e))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "malformed HTTP status line".to_string())?;
    let mut content_length = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| format!("response read failed: {}", e))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "content-length" {
                content_length = v.parse().ok();
            } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let reader: Box<dyn Read + Send> = if chunked {
        content_length = None;
        Box::new(ChunkedReader { inner: reader, remaining: 0, done: false })
    } else if let Some(len) = content_length {
        Box::new(reader.take(len))
    } else {
        Box::new(reader)
    };
    Ok(LoopbackResponse { status, content_length, reader })
}

struct ChunkedReader<R: BufRead> {
    inner: R,
    remaining: u64,
    done: bool,
}

impl<R: BufRead + Send> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut line = String::new();
            self.inner.read_line(&mut line)?;
            if line.trim().is_empty() {
                // CRLF after the previous chunk
                line.clear();
                self.inner.read_line(&mut line)?;
            }
            let size_hex = line.trim().split(';').next().unwrap_or("");
            let size = u64::from_str_radix(size_hex, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
            if size == 0 {
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let max = buf.len().min(self.remaining as usize);
        let n = self.inner.read(&mut buf[..max])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunked body truncated"));
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

// ---------------------------------------------------------------- curl (HTTPS)

struct CurlBody {
    /// Shared with the abort handle so a blocked `read` can be interrupted by killing curl.
    child: Arc<Mutex<Child>>,
    stdout: ChildStdout,
    stderr: Option<ChildStderr>,
    finished: bool,
}

impl CurlBody {
    fn spawn(cfg: &HttpDownloader, url: &str) -> Result<Self, String> {
        let program = cfg.curl_program.as_str();
        let connect_timeout = cfg.connect_timeout;
        let mut command = Command::new(program);
        // No console window for curl: a GUI app has no console to share, and spawning a console
        // program without one either flashes a window or fails with 0xc0000142.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        // Filtered networks often block the certificate revocation servers, which Schannel treats
        // as a failure. The certificate itself is still verified.
        #[cfg(windows)]
        command.arg("--ssl-revoke-best-effort");
        let mut child = command
            .args([
                "--speed-limit",
                &cfg.min_speed_bytes_per_sec.max(1).to_string(),
                "--speed-time",
                &cfg.stall_seconds.max(1).to_string(),
                "--max-filesize",
                &cfg.max_filesize_bytes.max(1).to_string(),
                "--silent",
                "--show-error",
                "--fail",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-redirs",
                "10",
                "--connect-timeout",
                &connect_timeout.as_secs().max(1).to_string(),
                "--user-agent",
                "lectra-desktop-model-manager",
                url,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("HTTPS download needs `curl` ({}): {}", program, e))?;
        let stdout = child.stdout.take().ok_or("curl stdout unavailable")?;
        let stderr = child.stderr.take();
        Ok(Self { child: Arc::new(Mutex::new(child)), stdout, stderr, finished: false })
    }
}

impl Read for CurlBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stdout.read(buf)?;
        if n == 0 && !self.finished {
            self.finished = true;
            let status = lock(&self.child).wait()?;
            if !status.success() {
                let mut msg = String::new();
                if let Some(mut e) = self.stderr.take() {
                    let _ = e.read_to_string(&mut msg);
                }
                return Err(io::Error::other(format!(
                    "curl failed ({}): {}",
                    status,
                    redact(msg.trim())
                )));
            }
        }
        Ok(n)
    }
}

impl DownloadBody for CurlBody {
    fn abort_handle(&self) -> Option<AbortHandle> {
        let child = Arc::clone(&self.child);
        Some(Arc::new(move || {
            let _ = lock(&child).kill();
        }))
    }
}

impl Drop for CurlBody {
    fn drop(&mut self) {
        if !self.finished {
            let mut c = lock(&self.child);
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

// ====================================================================== disk helpers

/// Free bytes available to the current user on the filesystem holding `path`.
#[cfg(unix)]
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        probe = probe.parent()?.to_path_buf();
    }
    let c = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a properly sized out-parameter.
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

#[cfg(windows)]
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        probe = probe.parent()?.to_path_buf();
    }
    let wide: Vec<u16> = probe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free_to_caller: u64 = 0;
    // SAFETY: `wide` is NUL-terminated; unused out-parameters may be null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_to_caller, std::ptr::null_mut(), std::ptr::null_mut()) };
    if ok == 0 {
        return None;
    }
    Some(free_to_caller)
}

#[cfg(not(any(unix, windows)))]
pub fn free_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

pub fn dir_writable(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let probe = dir.join(format!(".lectra-write-test-{}", uuid::Uuid::new_v4()));
    let res = File::create(&probe).and_then(|mut f| f.write_all(b"ok").and_then(|_| f.sync_all()));
    let _ = fs::remove_file(&probe);
    res.map_err(|e| e.to_string())
}

pub(crate) fn write_json_atomic(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(value).map_err(io::Error::other)?)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// Remove everything in `dir` except the named entries (files or directories).
fn remove_other_entries(dir: &Path, keep: &[&str]) -> io::Result<()> {
    for it in fs::read_dir(dir)? {
        let it = it?;
        if keep.iter().any(|k| it.file_name() == *k) {
            continue;
        }
        let path = it.path();
        if it.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

pub fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; READ_BUF];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

// ====================================================================== manager

struct Slot {
    status: ModelStatus,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// The single weights file of a direct download. It lands in a `.part` file and is renamed into
/// place only after its SHA-256 is verified, so a failed (re-)download never leaves a
/// half-replaced model directory.
#[derive(Debug, Clone)]
struct FileJob {
    name: String,
    url: String,
}

enum Plan {
    Direct { file: FileJob, display: String, repo_id: Option<String> },
}

struct Failure {
    state: ModelState,
    verification: VerificationStatus,
    message: String,
}

impl Failure {
    fn failed(msg: impl Into<String>) -> Self {
        Self { state: ModelState::Failed, verification: VerificationStatus::NotVerified, message: msg.into() }
    }
    fn cancelled() -> Self {
        Self { state: ModelState::Cancelled, verification: VerificationStatus::NotVerified, message: "download cancelled by user".into() }
    }
}

/// Unregisters a transfer's abort handle when the download ends (any path).
struct AbortGuard<'a> {
    manager: &'a ModelManager,
    model_id: String,
}

impl Drop for AbortGuard<'_> {
    fn drop(&mut self) {
        lock(&self.manager.aborts).remove(&self.model_id);
    }
}

pub struct ModelManager {
    models_dir: PathBuf,
    downloader: Arc<dyn ModelDownloader>,
    /// Space kept free on top of the download size (recording must keep working afterwards).
    disk_reserve_bytes: Mutex<u64>,
    slots: Mutex<HashMap<String, Slot>>,
    /// Base URL for Hugging Face `resolve/main` downloads (`HF_ENDPOINT`, mirrors, tests).
    hf_endpoint: Mutex<String>,
    /// Kill switches of in-flight transfers (M5: cancel interrupts a stalled read).
    aborts: Mutex<HashMap<String, AbortHandle>>,
}

impl ModelManager {
    pub fn new(models_dir: impl Into<PathBuf>, downloader: Arc<dyn ModelDownloader>) -> Arc<Self> {
        let models_dir = models_dir.into();
        let _ = fs::create_dir_all(&models_dir);
        let mut slots = HashMap::new();
        for entry in catalog() {
            let status = Self::load_from_disk(entry, &models_dir);
            slots.insert(entry.model_id.to_string(), Slot { status, cancel: Arc::new(AtomicBool::new(false)), handle: None });
        }
        Arc::new(Self {
            models_dir,
            downloader,
            disk_reserve_bytes: Mutex::new(512 * 1024 * 1024),
            slots: Mutex::new(slots),
            hf_endpoint: Mutex::new(
                std::env::var("HF_ENDPOINT")
                    .ok()
                    .filter(|u| validate_source_url(u).is_ok())
                    .map(|u| u.trim_end_matches('/').to_string())
                    .unwrap_or_else(|| DEFAULT_HF_ENDPOINT.into()),
            ),
            aborts: Mutex::new(HashMap::new()),
        })
    }

    pub fn models_dir(&self) -> &Path {
        &self.models_dir
    }

    pub fn model_dir(&self, model_id: &str) -> PathBuf {
        self.models_dir.join(model_dir_name(model_id))
    }


    /// Override the Hugging Face endpoint (https mirror, or loopback for tests).
    pub fn set_hf_endpoint(&self, url: &str) -> Result<(), String> {
        validate_source_url(url)?;
        *lock(&self.hf_endpoint) = url.trim().trim_end_matches('/').to_string();
        Ok(())
    }

    pub fn hf_endpoint(&self) -> String {
        lock(&self.hf_endpoint).clone()
    }

    pub fn set_disk_reserve_bytes(&self, bytes: u64) {
        *lock(&self.disk_reserve_bytes) = bytes;
    }

    /// Rebuild status from `model.json` (no full re-hash at startup; use `verify`).
    /// Stale `.part` files from a crash are removed.
    fn load_from_disk(entry: &CatalogEntry, models_dir: &Path) -> ModelStatus {
        let mut st = ModelStatus::initial(entry, models_dir);
        let dir = models_dir.join(model_dir_name(entry.model_id));
        if let Ok(items) = fs::read_dir(&dir) {
            for it in items.flatten() {
                if it.path().extension().and_then(|e| e.to_str()) == Some("part") {
                    let _ = fs::remove_file(it.path());
                }
            }
        }
        let Some(manifest) = fs::read(dir.join(MANIFEST_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<ModelManifest>(&b).ok())
        else {
            return st;
        };
        if let Some(reason) = manifest_outdated_reason(entry, &manifest) {
            // Describe the catalog default so "Download" fetches the current format.
            st.state = ModelState::Failed;
            st.verification = VerificationStatus::Outdated;
            st.installed_at = Some(manifest.installed_at.clone());
            st.error = Some(reason);
            return st;
        }
        // Describe the installed variant (manifests from before variants map to the default).
        let variant = manifest
            .quantization
            .as_deref()
            .and_then(|q| entry.variant(q))
            .unwrap_or_else(|| entry.default_variant());
        st = ModelStatus::initial_for(entry, variant, models_dir);
        st.repo_id = manifest.repo_id.clone().or(st.repo_id);
        st.state = ModelState::Installed;
        st.downloaded_bytes = manifest.bytes;
        st.total_bytes = Some(manifest.bytes);
        st.total_is_estimate = false;
        st.progress = 1.0;
        st.source_url = manifest.source_url.clone();
        st.sha256 = manifest.sha256.clone();
        st.expected_sha256 = manifest.expected_sha256.clone().or(st.expected_sha256);
        st.verification = manifest.verification;
        st.installed_at = Some(manifest.installed_at.clone());
        if let Some(file) = &manifest.file_name {
            let p = dir.join(file);
            if p.is_file() {
                st.local_path = Some(p.to_string_lossy().into_owned());
            } else {
                st.state = ModelState::Failed;
                st.verification = VerificationStatus::Missing;
                st.error = Some(format!("weights file '{}' is missing; re-download or delete", file));
            }
        }
        st
    }

    pub fn list(&self) -> Vec<ModelStatus> {
        let slots = lock(&self.slots);
        catalog().iter().filter_map(|e| slots.get(e.model_id).map(|s| s.status.clone())).collect()
    }

    pub fn status(&self, model_id: &str) -> Result<ModelStatus, String> {
        lock(&self.slots)
            .get(model_id)
            .map(|s| s.status.clone())
            .ok_or_else(|| format!("unknown model '{}'", model_id))
    }

    pub fn installed_ids(&self) -> Vec<String> {
        self.list().into_iter().filter(|s| s.state == ModelState::Installed).map(|s| s.model_id).collect()
    }

    fn update(&self, model_id: &str, f: impl FnOnce(&mut ModelStatus)) {
        if let Some(slot) = lock(&self.slots).get_mut(model_id) {
            f(&mut slot.status);
            slot.status.updated_at = now();
        }
    }

    /// Start a background download. Returns immediately with the `downloading` status.
    /// Invalid input (unknown model / quantization, non-HTTPS URL, malformed hash) is an `Err`;
    /// runtime failures become a `failed` status.
    ///
    /// Without `source_url`, a `DirectDownload` model fetches the single weights file of the
    /// selected quantization from its pinned Hugging Face repository, verifying it against
    /// `expected_sha256` or the variant's pinned hash. An explicit `source_url` (mirror, local
    /// test server) downloads that file from there instead.
    pub fn start_download(
        self: &Arc<Self>,
        model_id: &str,
        quantization: Option<&str>,
        source_url: Option<&str>,
        expected_sha256: Option<&str>,
    ) -> Result<ModelStatus, String> {
        let entry = catalog_entry(model_id).ok_or_else(|| format!("unknown model '{}'", model_id))?;
        let variant = entry.resolve_variant(quantization)?;
        let user_expected = match expected_sha256.filter(|s| !s.trim().is_empty()) {
            Some(h) => Some(normalize_sha256(h)?),
            None => None,
        };
        let source = source_url.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if let Some(u) = &source {
            validate_source_url(u)?;
        }
        // The pinned hash describes the pinned repository's file. A custom `source_url` is a
        // user-chosen artifact: only a hash the user supplies is enforced (otherwise the computed
        // hash is recorded as `unpinned`).
        let expected = match &source {
            Some(_) => user_expected,
            None => user_expected.or_else(|| variant.primary_sha256.map(str::to_string)),
        };
        if !safe_file_name(variant.primary_file) {
            return Err(format!("catalog file name '{}' is not a plain file name", variant.primary_file));
        }
        let plan = match (source, entry.install_method, variant.repo_id) {
            (Some(url), _, _) => Some(Plan::Direct {
                display: display_url(&url),
                file: FileJob { name: variant.primary_file.into(), url },
                repo_id: None,
            }),
            (None, InstallMethod::DirectDownload, Some(repo)) => {
                let url = hf_resolve_url(&self.hf_endpoint(), repo, variant.primary_file);
                Some(Plan::Direct {
                    display: url.clone(),
                    file: FileJob { name: variant.primary_file.into(), url },
                    repo_id: Some(repo.into()),
                })
            }
            _ => None,
        };

        let mut slots = lock(&self.slots);
        let slot = slots.get_mut(model_id).expect("catalog slot");
        if slot.status.state.is_active() {
            return Ok(slot.status.clone());
        }
        if let Some(h) = slot.handle.take() {
            let _ = h.join(); // previous job already finished (state is terminal)
        }
        let Some(plan) = plan else {
            slot.status.state = ModelState::Failed;
            slot.status.error = Some(
                "no download URL is pinned for this model yet; provide a source_url (https) or place the weights manually. Recording keeps working without it."
                    .into(),
            );
            slot.status.updated_at = now();
            return Ok(slot.status.clone());
        };

        let was_installed = slot.status.state == ModelState::Installed;
        let prev = slot.status.clone();
        slot.status.reset_for_variant(entry, variant, &self.models_dir);
        if was_installed {
            slot.status.notice = Some("re-downloading; the installed copy is replaced only after verification".into());
            slot.status.installed_at = prev.installed_at;
        }
        slot.status.state = ModelState::Downloading;
        slot.status.expected_sha256 = expected.clone();
        let Plan::Direct { display, repo_id, .. } = &plan;
        slot.status.source_url = Some(display.clone());
        slot.status.repo_id = repo_id.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        slot.cancel = cancel.clone();
        let snapshot = slot.status.clone();

        let me = Arc::clone(self);
        let id = model_id.to_string();
        slot.handle = Some(thread::spawn(move || {
            let result = match &plan {
                Plan::Direct { file, display, repo_id } => {
                    me.run_direct(entry, variant, file, display, repo_id.as_deref(), expected.as_deref(), &cancel)
                }
            };
            if let Err(f) = result {
                me.update(&id, |s| {
                    s.state = f.state;
                    s.verification = f.verification;
                    s.error = if f.state == ModelState::Cancelled { None } else { Some(redact(&f.message)) };
                    s.notice = if f.state == ModelState::Cancelled { Some(f.message.clone()) } else { s.notice.take() };
                    s.local_path = None;
                    s.progress = if f.state == ModelState::Cancelled { 0.0 } else { s.progress };
                    s.downloaded_bytes = if f.state == ModelState::Cancelled { 0 } else { s.downloaded_bytes };
                });
                // A previous valid install (manifest + file) survives a failed re-download.
                let restored = Self::load_from_disk(entry, &me.models_dir);
                if restored.state == ModelState::Installed {
                    let note = match f.state {
                        ModelState::Cancelled => "re-download cancelled; previous installation kept".to_string(),
                        _ => format!("re-download failed ({}); previous installation kept", redact(&f.message)),
                    };
                    me.update(&id, |s| {
                        *s = restored;
                        s.notice = Some(note);
                    });
                }
            }
        }));
        Ok(snapshot)
    }

    fn check_disk(&self, needed: u64) -> Result<(), Failure> {
        let reserve = *lock(&self.disk_reserve_bytes);
        if let Some(free) = free_disk_bytes(&self.models_dir) {
            let required = needed.saturating_add(reserve);
            if free < required {
                return Err(Failure::failed(format!(
                    "insufficient disk space: {} bytes free, {} bytes required (download + reserve for recording)",
                    free, required
                )));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_direct(
        &self,
        entry: &CatalogEntry,
        variant: &QuantizationVariant,
        job: &FileJob,
        display: &str,
        repo_id: Option<&str>,
        expected: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let id = entry.model_id;
        let dir = self.model_dir(id);
        fs::create_dir_all(&dir).map_err(|e| Failure::failed(format!("cannot create {}: {}", dir.display(), e)))?;

        let part = dir.join(format!("{}.part", job.name));
        let final_path = dir.join(&job.name);
        let cleanup = || {
            let _ = fs::remove_file(&part);
            // remove the model dir if nothing else is left in it
            if fs::read_dir(&dir).map(|mut d| d.next().is_none()).unwrap_or(false) {
                let _ = fs::remove_dir(&dir);
            }
        };

        let (actual, bytes) = match self.fetch_part(id, variant, job, &part, cancel) {
            Ok(v) => v,
            Err(f) => {
                cleanup();
                return Err(f);
            }
        };
        if cancel.load(Ordering::SeqCst) {
            cleanup();
            return Err(Failure::cancelled());
        }

        self.update(id, |s| {
            s.state = ModelState::Verifying;
            s.downloaded_bytes = bytes;
            s.total_bytes = Some(bytes);
            s.total_is_estimate = false;
            s.progress = 1.0;
        });
        let verification = match expected {
            Some(exp) if exp != actual => {
                cleanup();
                self.update(id, |s| s.sha256 = Some(actual.clone()));
                return Err(Failure {
                    state: ModelState::Failed,
                    verification: VerificationStatus::Mismatch,
                    message: format!(
                        "SHA-256 mismatch for '{}': expected {}, got {}; partial file removed",
                        variant.primary_file, exp, actual
                    ),
                });
            }
            Some(_) => VerificationStatus::Verified,
            None => VerificationStatus::Unpinned,
        };

        // Atomic install: the verified weights, then the manifest.
        if let Err(e) = fs::rename(&part, &final_path) {
            cleanup();
            return Err(Failure::failed(format!("atomic install failed: {}", e)));
        }
        let installed_at = now();
        let manifest = ModelManifest {
            schema_version: 3,
            model_id: id.into(),
            kind: entry.kind,
            install_method: InstallMethod::DirectDownload,
            file_name: Some(variant.primary_file.into()),
            source_url: Some(display.to_string()),
            bytes,
            sha256: Some(actual.clone()),
            expected_sha256: expected.map(Into::into),
            verification,
            installed_at: installed_at.clone(),
            verified_at: Some(installed_at.clone()),
            quantization: Some(variant.id.into()),
            repo_id: repo_id.map(Into::into),
        };
        if let Err(e) = write_json_atomic(&dir.join(MANIFEST_FILE), &manifest) {
            let _ = fs::remove_file(&final_path);
            cleanup();
            return Err(Failure::failed(format!("cannot write manifest: {}", e)));
        }
        // Each quantization has its own file name, and pre-GGUF installs left MLX weights and
        // companions here: once the new manifest is in place, nothing else in the dir is used.
        let mut notice = (verification == VerificationStatus::Unpinned)
            .then(|| "no expected SHA-256 was pinned; the computed hash was recorded for re-verification".to_string());
        if let Err(e) = remove_other_entries(&dir, &[job.name.as_str(), MANIFEST_FILE]) {
            notice = Some(format!("installed, but old files could not be removed from {}: {}", dir.display(), e));
        }
        self.update(id, |s| {
            s.state = ModelState::Installed;
            s.sha256 = Some(actual);
            s.verification = verification;
            s.local_path = Some(final_path.to_string_lossy().into_owned());
            s.installed_at = Some(installed_at);
            s.error = None;
            s.notice = notice;
        });
        Ok(())
    }

    /// Stream the file into `part`, hashing as it goes. Returns `(sha256, bytes)`. The caller
    /// removes `part` on failure.
    fn fetch_part(
        &self,
        id: &str,
        variant: &QuantizationVariant,
        job: &FileJob,
        part: &Path,
        cancel: &AtomicBool,
    ) -> Result<(String, u64), Failure> {
        let mut body = self
            .downloader
            .open(&job.url)
            .map_err(|e| Failure::failed(format!("download failed for '{}': {}", job.name, e)))?;
        let _abort_guard = self.register_abort(id, body.abort_handle());
        if cancel.load(Ordering::SeqCst) {
            return Err(Failure::cancelled());
        }
        let content_length = body.content_length();
        // Disk check against the real size when known, otherwise the catalog size.
        self.check_disk(content_length.unwrap_or(variant.approx_bytes))?;
        if let Some(len) = content_length {
            self.update(id, |s| {
                s.total_bytes = Some(len);
                s.total_is_estimate = false;
            });
        }

        let mut file = File::create(part).map_err(|e| Failure::failed(format!("cannot write {}: {}", part.display(), e)))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; READ_BUF];
        let mut written = 0u64;
        let mut last_update = Instant::now() - Duration::from_secs(1);
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(Failure::cancelled());
            }
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted && !cancel.load(Ordering::SeqCst) => continue,
                Err(e) => {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(Failure::cancelled());
                    }
                    return Err(Failure::failed(format!("download interrupted ({}): {}", job.name, e)));
                }
            };
            file.write_all(&buf[..n]).map_err(|e| Failure::failed(format!("write failed (disk full?): {}", e)))?;
            hasher.update(&buf[..n]);
            written += n as u64;
            if content_length.is_some_and(|len| written > len) {
                return Err(Failure::failed(format!("server sent more data than Content-Length for '{}'", job.name)));
            }
            if last_update.elapsed() >= Duration::from_millis(100) {
                last_update = Instant::now();
                let done = written;
                self.update(id, |s| {
                    s.downloaded_bytes = done;
                    let total = s.total_bytes.unwrap_or(0).max(done);
                    s.progress = if total > 0 { (done as f64 / total as f64).min(1.0) } else { 0.0 };
                });
            }
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(Failure::cancelled());
        }
        file.sync_all().map_err(|e| Failure::failed(format!("fsync failed: {}", e)))?;
        drop(file);
        drop(body);
        if let Some(len) = content_length {
            if written != len {
                return Err(Failure::failed(format!("download truncated ({}): {} of {} bytes", job.name, written, len)));
            }
        }
        if written == 0 {
            return Err(Failure::failed(format!("download returned an empty file ({})", job.name)));
        }
        self.update(id, |s| s.downloaded_bytes = written);
        Ok((hex::encode(hasher.finalize()), written))
    }

    /// Block until the background job for `model_id` ends (or `timeout` elapses).
    pub fn wait(&self, model_id: &str, timeout: Duration) -> Result<ModelStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let st = self.status(model_id)?;
            if !st.state.is_active() {
                let handle = lock(&self.slots).get_mut(model_id).and_then(|s| s.handle.take());
                if let Some(h) = handle {
                    let _ = h.join();
                }
                return self.status(model_id);
            }
            if Instant::now() >= deadline {
                return Ok(st);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn cancel(&self, model_id: &str) -> Result<ModelStatus, String> {
        let st = self.status(model_id)?;
        if !st.state.is_active() {
            return Ok(st);
        }
        if let Some(slot) = lock(&self.slots).get(model_id) {
            slot.cancel.store(true, Ordering::SeqCst);
        }
        // Kill a transfer that is blocked in `read` (stalled network) right away.
        let abort = lock(&self.aborts).get(model_id).cloned();
        if let Some(abort) = abort {
            abort();
        }
        self.wait(model_id, Duration::from_secs(15))
    }

    fn register_abort(&self, model_id: &str, handle: Option<AbortHandle>) -> AbortGuard<'_> {
        if let Some(h) = handle {
            lock(&self.aborts).insert(model_id.to_string(), h);
        }
        AbortGuard { manager: self, model_id: model_id.to_string() }
    }

    /// Remove local weights and manifest.
    pub fn delete(&self, model_id: &str) -> Result<ModelStatus, String> {
        let entry = catalog_entry(model_id).ok_or_else(|| format!("unknown model '{}'", model_id))?;
        let before = self.cancel(model_id)?;
        if before.state.is_active() {
            return Err("download is still stopping; try again".into());
        }
        let dir = self.model_dir(model_id);
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| format!("cannot delete {}: {}", dir.display(), e))?;
        }
        let mut slots = lock(&self.slots);
        let slot = slots.get_mut(model_id).expect("catalog slot");
        slot.status.reset_to_not_installed(entry, &self.models_dir);
        Ok(slot.status.clone())
    }

    /// Re-hash the installed file against the manifest/expected hash.
    pub fn verify(&self, model_id: &str) -> Result<ModelStatus, String> {
        let entry = catalog_entry(model_id).ok_or_else(|| format!("unknown model '{}'", model_id))?;
        if self.status(model_id)?.state.is_active() {
            return Err("download in progress; verify after it finishes".into());
        }
        let dir = self.model_dir(model_id);
        let manifest: Option<ModelManifest> =
            fs::read(dir.join(MANIFEST_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let Some(mut manifest) = manifest else {
            self.update(model_id, |s| {
                s.reset_to_not_installed(entry, &self.models_dir);
                s.verification = VerificationStatus::Missing;
            });
            return self.status(model_id);
        };

        if let Some(reason) = manifest_outdated_reason(entry, &manifest) {
            self.update(model_id, |s| {
                s.reset_to_not_installed(entry, &self.models_dir);
                s.state = ModelState::Failed;
                s.verification = VerificationStatus::Outdated;
                s.installed_at = Some(manifest.installed_at.clone());
                s.error = Some(reason);
            });
            return self.status(model_id);
        }
        let file = manifest.file_name.clone().unwrap_or_else(|| entry.default_variant().primary_file.into());
        let path = dir.join(&file);
        match sha256_file(&path) {
            Err(_) => self.update(model_id, |s| {
                s.state = ModelState::Failed;
                s.verification = VerificationStatus::Missing;
                s.local_path = None;
                s.error = Some(format!("weights file '{}' is missing", file));
            }),
            Ok((actual, bytes)) => {
                let reference = manifest.expected_sha256.clone().or(manifest.sha256.clone());
                let ok = reference.as_deref() == Some(actual.as_str());
                let verification = if !ok {
                    VerificationStatus::Mismatch
                } else if manifest.expected_sha256.is_some() {
                    VerificationStatus::Verified
                } else {
                    VerificationStatus::Unpinned
                };
                if ok {
                    manifest.verified_at = Some(now());
                    manifest.verification = verification;
                    let _ = write_json_atomic(&dir.join(MANIFEST_FILE), &manifest);
                }
                self.update(model_id, |s| {
                    s.sha256 = Some(actual.clone());
                    s.downloaded_bytes = bytes;
                    s.verification = verification;
                    s.local_path = Some(path.to_string_lossy().into_owned());
                    if ok {
                        s.state = ModelState::Installed;
                        s.error = None;
                    } else {
                        s.state = ModelState::Failed;
                        s.error = Some(format!(
                            "SHA-256 mismatch: expected {}, got {}; the file may be corrupted — delete and re-download",
                            reference.unwrap_or_default(),
                            actual
                        ));
                    }
                });
            }
        }
        self.status(model_id)
    }
}

// ====================================================================== environment precheck

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warning,
    Error,
    Unknown,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrecheckItem {
    pub id: String,
    pub status: CheckStatus,
    /// Blocking items prevent recording itself; model/runtime items never block recording.
    pub blocking: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentPrecheck {
    pub os: String,
    pub arch: String,
    pub os_version: Option<String>,
    pub os_supported: bool,
    pub data_dir: String,
    pub models_dir: String,
    pub free_disk_bytes: Option<u64>,
    pub models_dir_writable: bool,
    pub audio_permission: String,
    #[serde(default)]
    pub audio_capture_permission: bool,
    #[serde(default)]
    pub screen_recording_permission: bool,
    #[serde(default)]
    pub accessibility_permission: bool,
    pub zoom_sdk_available: bool,
    pub zoom_manual_fallback: bool,
    pub worker_available: bool,
    pub installed_models: Vec<String>,
    /// Recording / import / history only need a writable data dir with some free space.
    pub recording_ready: bool,
    pub transcription_ready: bool,
    pub items: Vec<PrecheckItem>,
    pub checked_at: String,
}

pub const MIN_FREE_FOR_RECORDING: u64 = GIB;
pub const RECOMMENDED_FREE_FOR_MODELS: u64 = 12 * GIB;

/// Extract `PRETTY_NAME` from Linux `/etc/os-release` text. Pure, for tests.
pub fn parse_os_release_pretty_name(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("PRETTY_NAME=") {
            let unquoted = val.trim().trim_matches('"').trim_matches('\'').trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

pub(crate) fn os_version() -> Option<String> {
    if cfg!(target_os = "macos") {
        let out = Command::new(system_tool("sw_vers")).arg("-productVersion").output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else if cfg!(target_os = "linux") {
        fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|s| parse_os_release_pretty_name(&s))
    } else {
        None
    }
}

pub(crate) fn macos_at_least(v: &str, major: u32, minor: u32) -> bool {
    let mut it = v.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (a, b) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    (a, b) >= (major, minor)
}

pub struct PrecheckInputs<'a> {
    pub data_dir: &'a Path,
    pub models: &'a ModelManager,
    pub worker: Result<Value, String>,
    pub zoom_sdk_available: bool,
}

/// Whether `os`/`arch` (with the OS version: `sw_vers` on macOS, `/etc/os-release` PRETTY_NAME
/// on Linux) is a supported desktop platform, plus the detail shown in the precheck. Pure.
pub fn platform_support(os: &str, arch: &str, version: Option<&str>) -> (bool, String) {
    let version = version.map(str::to_string);
    match (os, arch) {
        ("macos", "aarch64") => match &version {
            Some(v) if macos_at_least(v, 14, 2) => (true, format!("macOS {} on Apple Silicon", v)),
            Some(v) => (false, format!("macOS {} detected; system audio capture targets 14.2+", v)),
            None => (true, "macOS on Apple Silicon (version unknown)".into()),
        },
        ("macos", "x86_64") => match &version {
            Some(v) if macos_at_least(v, 14, 2) => (true, format!("macOS {} on Intel Mac (CPU mode)", v)),
            Some(v) => (false, format!("macOS {} on Intel Mac; system audio capture targets 14.2+", v)),
            None => (true, "macOS on Intel Mac (CPU mode)".into()),
        },
        ("windows", "x86_64") => (true, "Windows x64 (Windows 11)".into()),
        ("linux", "x86_64") => (
            true,
            version
                .as_deref()
                .map(|v| format!("{} (x86_64)", v))
                .unwrap_or_else(|| "Linux x86_64".into()),
        ),
        ("linux", "aarch64") => (
            true,
            version
                .as_deref()
                .map(|v| format!("{} (ARM64)", v))
                .unwrap_or_else(|| "Linux ARM64".into()),
        ),
        _ => (false, format!("{}/{} is not a supported platform", os, arch)),
    }
}

pub fn run_environment_precheck(inp: PrecheckInputs<'_>) -> EnvironmentPrecheck {
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let version = os_version();
    let mut items = Vec::new();

    let (os_supported, os_detail) = platform_support(&os, &arch, version.as_deref());
    items.push(PrecheckItem {
        id: "os".into(),
        status: if os_supported { CheckStatus::Ok } else { CheckStatus::Warning },
        blocking: false,
        detail: os_detail,
    });

    let models_dir = inp.models.models_dir().to_path_buf();
    let data_writable = dir_writable(inp.data_dir);
    items.push(PrecheckItem {
        id: "data_dir_writable".into(),
        status: if data_writable.is_ok() { CheckStatus::Ok } else { CheckStatus::Error },
        blocking: true,
        detail: match &data_writable {
            Ok(()) => format!("{} is writable", inp.data_dir.display()),
            Err(e) => format!("{} is not writable: {}", inp.data_dir.display(), e),
        },
    });
    let models_writable = dir_writable(&models_dir);
    items.push(PrecheckItem {
        id: "models_dir_writable".into(),
        status: if models_writable.is_ok() { CheckStatus::Ok } else { CheckStatus::Error },
        blocking: false,
        detail: match &models_writable {
            Ok(()) => format!("{} is writable", models_dir.display()),
            Err(e) => format!("{} is not writable: {} (recording still works)", models_dir.display(), e),
        },
    });

    let free = free_disk_bytes(inp.data_dir);
    let (disk_status, disk_detail) = match free {
        None => (CheckStatus::Unknown, "free disk space could not be determined on this platform".to_string()),
        Some(f) if f < MIN_FREE_FOR_RECORDING => (CheckStatus::Error, format!("only {:.1} GiB free; recording needs at least 1 GiB", f as f64 / GIB as f64)),
        Some(f) if f < RECOMMENDED_FREE_FOR_MODELS => (CheckStatus::Warning, format!("{:.1} GiB free; enough to record, but models need up to ~12 GiB", f as f64 / GIB as f64)),
        Some(f) => (CheckStatus::Ok, format!("{:.1} GiB free", f as f64 / GIB as f64)),
    };
    items.push(PrecheckItem { id: "disk_space".into(), status: disk_status, blocking: disk_status == CheckStatus::Error, detail: disk_detail });

    let audio_permission = if os == "macos" {
        crate::permissions::microphone_authorization().as_precheck_str().to_string()
    } else {
        "unknown".to_string()
    };
    let audio_perm_status = match audio_permission.as_str() {
        "granted" => CheckStatus::Ok,
        "denied" => CheckStatus::Warning,
        _ => CheckStatus::Unknown,
    };
    items.push(PrecheckItem {
        id: "audio_permission".into(),
        status: audio_perm_status,
        blocking: false,
        detail: if os == "macos" {
            match audio_permission.as_str() {
                "granted" => "microphone access granted (AVFoundation)".into(),
                "denied" => "microphone access denied (System Settings > Privacy & Security > Microphone)".into(),
                _ => "microphone permission not granted yet (allow via dialog or System Settings)".into(),
            }
        } else if os == "linux" {
            "PulseAudio / PipeWire audio access (checked on capture)".into()
        } else {
            "checked on first capture (Settings > Privacy & security > Microphone for the self track)".into()
        },
    });

    items.push(PrecheckItem {
        id: "zoom_sdk".into(),
        status: if inp.zoom_sdk_available { CheckStatus::Ok } else { CheckStatus::Warning },
        blocking: false,
        detail: if inp.zoom_sdk_available {
            "Zoom SDK ready: meeting join/leave detection available".into()
        } else {
            "Zoom SDK not available/authenticated: automatic detection is off; use manual start/stop (SPEC-01 §3.2)".into()
        },
    });

    let worker_available = inp.worker.is_ok();
    items.push(PrecheckItem {
        id: "python_worker".into(),
        status: if worker_available { CheckStatus::Ok } else { CheckStatus::Warning },
        blocking: false,
        detail: match &inp.worker {
            Ok(h) => format!(
                "local inference worker running (protocol {})",
                h.get("protocol").and_then(Value::as_str).unwrap_or("?")
            ),
            Err(e) => format!("worker unavailable ({}); recording, history and CrispASR are independent of the Python worker", redact(e)),
        },
    });

    let installed = inp.models.installed_ids();
    let asr_installed = inp
        .models
        .list()
        .iter()
        .any(|s| s.kind == ModelKind::Asr && s.state == ModelState::Installed);
    items.push(PrecheckItem {
        id: "asr_model".into(),
        status: if asr_installed { CheckStatus::Ok } else { CheckStatus::Warning },
        blocking: false,
        detail: if asr_installed {
            "an ASR model is installed".into()
        } else {
            "no ASR model installed yet: recording-only mode is available; transcribe later".into()
        },
    });

    let runtime = asr_runtime::installed_runtime(inp.data_dir);
    let asr_runtime_ready = matches!(runtime, Ok(Some(_)));
    items.push(PrecheckItem {
        id: "asr_runtime".into(),
        status: if asr_runtime_ready { CheckStatus::Ok } else { CheckStatus::Warning },
        blocking: false,
        detail: match runtime {
            Ok(Some(runtime)) => runtime_label(&runtime),
            Ok(None) => "CrispASR runtime is not installed".into(),
            Err(e) => redact(&e),
        },
    });

    let recording_ready = items.iter().filter(|i| i.blocking).all(|i| i.status != CheckStatus::Error);
    EnvironmentPrecheck {
        os,
        arch,
        os_version: version,
        os_supported,
        data_dir: inp.data_dir.to_string_lossy().into_owned(),
        models_dir: models_dir.to_string_lossy().into_owned(),
        free_disk_bytes: free,
        models_dir_writable: models_writable.is_ok(),
        audio_permission,
        audio_capture_permission: crate::permissions::audio_capture_permission_granted(),
        screen_recording_permission: crate::permissions::screen_recording_permission_granted(),
        accessibility_permission: crate::permissions::accessibility_permission_granted(),
        zoom_sdk_available: inp.zoom_sdk_available,
        zoom_manual_fallback: !inp.zoom_sdk_available,
        worker_available,
        installed_models: installed,
        recording_ready,
        transcription_ready: recording_ready && asr_runtime_ready && asr_installed,
        items,
        checked_at: now(),
    }
}

// ====================================================================== short audio self-test

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WavInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub data_bytes: u32,
    pub duration_ms: u64,
}

/// 16-bit PCM mono WAV with a quiet sine tone (amplitude 0 = silence).
pub fn test_tone_wav(sample_rate: u32, duration_ms: u32, freq_hz: f32, amplitude: f32) -> Vec<u8> {
    let samples = (sample_rate as u64 * duration_ms as u64 / 1000) as u32;
    let data_len = samples * 2;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes()); // PCM
    v.extend_from_slice(&1u16.to_le_bytes()); // mono
    v.extend_from_slice(&sample_rate.to_le_bytes());
    v.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    let amp = amplitude.clamp(0.0, 1.0) * i16::MAX as f32;
    for i in 0..samples {
        let t = i as f32 / sample_rate as f32;
        let s = (amp * (2.0 * std::f32::consts::PI * freq_hz * t).sin()) as i16;
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

/// Validate a RIFF/WAVE PCM file and return its format.
pub fn inspect_wav(bytes: &[u8]) -> Result<WavInfo, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    let mut pos = 12;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32_at(pos + 4) as usize;
        let body = pos + 8;
        if id == b"fmt " {
            if size < 16 || body + 16 > bytes.len() {
                return Err("truncated fmt chunk".into());
            }
            fmt = Some((u16_at(body), u16_at(body + 2), u32_at(body + 4), u16_at(body + 14)));
        } else if id == b"data" {
            let (format, channels, sample_rate, bits) = fmt.ok_or("data chunk before fmt chunk")?;
            if format != 1 {
                return Err(format!("unsupported WAV format tag {} (PCM required)", format));
            }
            if channels == 0 || sample_rate == 0 || bits == 0 {
                return Err("invalid WAV format fields".into());
            }
            let avail = bytes.len().saturating_sub(body).min(size) as u32;
            let frame = channels as u64 * (bits as u64 / 8).max(1);
            let duration_ms = avail as u64 * 1000 / (frame * sample_rate as u64);
            if avail == 0 {
                return Err("WAV has no audio data".into());
            }
            return Ok(WavInfo { sample_rate, channels, bits_per_sample: bits, data_bytes: avail, duration_ms });
        }
        pos = body + size + (size & 1);
    }
    Err("WAV has no data chunk".into())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfTestReport {
    pub model_id: String,
    pub kind: ModelKind,
    /// True only when a real runtime with installed weights processed the test audio.
    pub passed: bool,
    pub model_state: ModelState,
    pub weights_installed: bool,
    pub audio_valid: bool,
    pub audio: Option<WavInfo>,
    pub worker_available: bool,
    pub runtime_available: Option<bool>,
    /// Retained for consumers of the self-test report. CrispASR does not use a fallback.
    pub fallback_used: bool,
    pub segment_count: usize,
    pub transcript_preview: Option<String>,
    pub adapter: Value,
    pub reasons: Vec<String>,
    pub scratch_cleaned: bool,
    pub duration_ms: u64,
    pub checked_at: String,
}

/// Exercise the selected model without writing to the session archive.
pub(crate) fn run_model_self_test(
    status: &ModelStatus,
    data_dir: &Path,
    engine: &CrispAsrEngine,
) -> SelfTestReport {
    let started = Instant::now();
    let weights_installed = status.state == ModelState::Installed;
    let mut report = SelfTestReport {
        model_id: status.model_id.clone(),
        kind: status.kind,
        passed: false,
        model_state: status.state,
        weights_installed,
        audio_valid: false,
        audio: None,
        worker_available: false,
        runtime_available: None,
        fallback_used: false,
        segment_count: 0,
        transcript_preview: None,
        adapter: Value::Null,
        reasons: Vec::new(),
        scratch_cleaned: true,
        duration_ms: 0,
        checked_at: now(),
    };

    match status.kind {
        ModelKind::Asr => {
            let bytes = test_tone_wav(16_000, 1_000, 440.0, 0.1);
            let audio = inspect_wav(&bytes);
            report.audio_valid = audio.is_ok();
            let runtime = asr_runtime::installed_runtime(data_dir)
                .and_then(|runtime| runtime.ok_or("CrispASR runtime is not installed".to_owned()));
            report.runtime_available = Some(runtime.is_ok());
            let model = AsrModel::installed(status);
            for error in [audio.as_ref().err(), runtime.as_ref().err(), model.as_ref().err()].into_iter().flatten() {
                report.reasons.push(redact(error));
            }
            if let (Ok(info), Ok(runtime), Ok(model)) = (&audio, runtime, model) {
                let audio = AudioInput {
                    extension: "wav",
                    bytes: bytes.len() as u64,
                    duration_ms: info.duration_ms as i64,
                    reader: Cursor::new(bytes),
                };
                match engine.transcribe(&runtime, &model, "auto", audio, 0) {
                    Ok(segments) => {
                        report.passed = true;
                        report.segment_count = segments.len();
                        report.adapter = json!({ "selected": status.model_id, "runtime": runtime_label(&runtime) });
                        if segments.is_empty() {
                            report.reasons.push("CrispASR processed the test tone; no words were recognized".into());
                        } else {
                            report.transcript_preview = Some(segments[0].verbatim.clone());
                        }
                    }
                    Err(e) => report.reasons.push(redact(&e)),
                }
            }
            report.audio = audio.ok();
        }
        ModelKind::Llm => {
            if !weights_installed {
                report.reasons.push(format!("model is {:?}; install it first", status.state).to_ascii_lowercase());
            }
            report.reasons.push("no local runtime binding to exercise for this model yet".into());
        }
    }

    report.duration_ms = started.elapsed().as_millis() as u64;
    report
}
