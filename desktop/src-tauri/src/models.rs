use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: &str = "1.0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSource {
    Zoom,
    Manual,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    Idle,
    Detecting,
    Recording,
    Paused,
    Finalizing,
    Finalized,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptOrigin {
    Asr,
    CleanAsr,
    Manual,
    Postprocess,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptMode {
    Verbatim,
    Clean,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerKind {
    SelfSpeaker,
    Inferred,
    Unknown,
}

impl SpeakerKind {
    pub fn as_wire(&self) -> &'static str {
        match self {
            SpeakerKind::SelfSpeaker => "self",
            SpeakerKind::Inferred => "inferred",
            SpeakerKind::Unknown => "unknown",
        }
    }

    pub fn from_wire(v: &str) -> Self {
        match v {
            "self" => SpeakerKind::SelfSpeaker,
            "inferred" => SpeakerKind::Inferred,
            _ => SpeakerKind::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionPolicy {
    #[serde(default)]
    pub server_sync_allowed: bool,
    #[serde(default)]
    pub remote_audio_allowed: bool,
    #[serde(default)]
    pub remote_transcript_allowed: bool,
    #[serde(default)]
    pub remote_summary_allowed: bool,
    #[serde(default)]
    pub cloud_ai_allowed: bool,
    #[serde(default)]
    pub cloud_storage_allowed: bool,
    #[serde(default)]
    pub mcp_allowed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Course {
    pub course_id: String,
    pub name: String,
    pub code: Option<String>,
    pub tags: Vec<String>,
    pub default_policy: SessionPolicy,
    pub export_preset_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub schema_version: String,
    pub session_id: String,
    pub device_id: String,
    pub source: SessionSource,
    pub title: String,
    pub course_id: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_ms: i64,
    pub recording_state: RecordingState,
    pub tags: Vec<String>,
    pub policy: SessionPolicy,
    pub version: i64,
    pub current_revision_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioChunk {
    pub chunk_id: String,
    pub session_id: String,
    pub track_id: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub sha256: String,
    pub bytes: i64,
    pub mime_type: String,
    pub sample_rate: i32,
    pub channels: i32,
    pub gap_before_ms: i64,
    pub relative_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Word {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Segment {
    pub segment_id: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub speaker_id: Option<String>,
    pub speaker_kind: String,
    pub language: Option<String>,
    pub verbatim: String,
    pub clean: Option<String>,
    pub edited: Option<String>,
    pub words: Vec<Word>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptRevision {
    pub revision_id: String,
    pub session_id: String,
    pub parent_revision_id: Option<String>,
    pub created_at: String,
    pub origin: TranscriptOrigin,
    pub model_id: Option<String>,
    pub model_revision: Option<String>,
    pub runtime: Option<String>,
    pub transcript_mode: TranscriptMode,
    pub segments: Vec<Segment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Citation {
    pub revision_id: String,
    pub segment_id: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    pub summary_id: String,
    pub session_id: String,
    pub revision_id: String,
    pub created_at: String,
    pub provider: String,
    pub model_id: String,
    pub template_id: String,
    pub markdown: String,
    pub citations: Vec<Citation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Asr,
    Summarize,
    Embed,
    ExportSync,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTarget {
    Local,
    ServerPreferred,
    ServerOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobErrorEntry {
    pub attempt: i32,
    pub error: String,
    pub occurred_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub job_id: String,
    pub idempotency_key: String,
    pub session_id: String,
    pub kind: JobKind,
    pub input_revision_id: Option<String>,
    pub status: JobStatus,
    pub execution_target: ExecutionTarget,
    pub attempts: i32,
    pub progress: Option<f64>,
    pub result_ref: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub error_history: Vec<JobErrorEntry>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub session_id: String,
    pub revision_id: String,
    pub segment_id: String,
    pub title: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub excerpt: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingManifest {
    pub schema_version: String,
    pub session_id: String,
    pub recording_state: RecordingState,
    pub sample_rate: i32,
    pub channels: i32,
    pub chunks: Vec<AudioChunk>,
    pub updated_at: String,
}

/// Lightweight listing entry for transcript revision history (SPEC-01 §6: 編集前の版へ戻せる).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevisionInfo {
    pub revision_id: String,
    pub session_id: String,
    pub parent_revision_id: Option<String>,
    pub created_at: String,
    pub origin: TranscriptOrigin,
    pub model_id: Option<String>,
    pub runtime: Option<String>,
    pub transcript_mode: TranscriptMode,
    pub segment_count: i64,
    pub is_current: bool,
}

/// Partial metadata update. `None` fields are left unchanged.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionMetadataPatch {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub course_id: Option<String>,
    /// Explicitly detach the session from its course (since `course_id: None` means "unchanged").
    #[serde(default)]
    pub clear_course_id: bool,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteMode {
    /// Hide from library/search; all local files are kept and can be restored.
    Soft,
    /// Permanently remove local DB rows and audio/transcript/summary files.
    Hard,
}

/// Result of a delete, always carrying an explicit notice about copies that this app
/// does NOT delete (SPEC-01 §9 自動削除なし, §11 削除済みデータの残存を明示).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeletionReport {
    pub session_id: String,
    pub mode: DeleteMode,
    pub local_files_removed: bool,
    pub cancelled_outbox_entries: usize,
    pub synced_destinations: Vec<String>,
    pub residual_notices: Vec<String>,
}

/// Non-secret local application settings stored in SQLite `app_settings`.
/// Credentials (API keys, OAuth tokens, server secrets) MUST live in the OS secure store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub language: String,
    pub theme: String,
    pub auto_record_enabled: bool,
    pub microphone_enabled: bool,
    pub reconnect_grace_ms: i64,
    pub chunk_duration_ms: i64,
    pub asr_execution_target: ExecutionTarget,
    pub summarize_execution_target: ExecutionTarget,
    pub embed_execution_target: ExecutionTarget,
    pub cloud_asr_fallback_enabled: bool,
    pub asr_model_id: String,
    /// ASR model for the live preview while recording; the saved transcript still uses `asr_model_id`.
    pub live_asr_model_id: String,
    /// Enable real-time live transcription while recording.
    pub live_transcription_enabled: bool,
    /// Automatically transcribe after a recording finishes.
    pub auto_transcribe_after_recording: bool,
    /// Automatically transcribe when an audio file is imported.
    pub auto_transcribe_on_import: bool,
    pub server_url: Option<String>,
    /// First-run onboarding (SPEC-01 §3.1) finished or explicitly skipped.
    pub onboarding_completed: bool,
    /// Absolute directory for model weights; `None` = `<data_dir>/models`. Applied at startup.
    pub models_dir_override: Option<String>,
    /// Local LLM (catalog id of a built-in GGUF) used for summaries and assignment extraction.
    pub llm_model_id: String,
    /// `local_standard` | `local_light` | `cloud_api` | `recording_only` | `custom`.
    pub ai_profile: String,
    /// `openai` | `anthropic` | `gemini` | `openrouter` | `cerebras` | `custom`. The API key itself
    /// lives in the OS secure store, never here.
    pub cloud_provider: Option<String>,
    pub cloud_model_id: Option<String>,
    /// OpenAI-compatible Base URL used when `cloud_provider` is `"custom"` (e.g. `https://api.reality-science.com/v1`).
    pub cloud_base_url: Option<String>,
    /// Requests per minute the cloud API accepts. `None`: the known limit of the endpoint, if any.
    #[serde(default)]
    pub cloud_requests_per_minute: Option<u32>,
    /// Summarizer: `builtin` (llama.cpp, default) | `cloud` (`cloud_provider`; choosing it
    /// permits sending every session) | `extractive` (built-in, no LLM) | `none` (disabled).
    pub summary_engine: String,
    /// Fill the session title from the detected Zoom meeting window title.
    pub zoom_auto_fill_title: bool,
    /// Start recording automatically when a Zoom meeting is detected (off by default).
    pub zoom_auto_start: bool,
    /// Stop recording automatically when the Zoom meeting ends (on by default when auto-start is used).
    pub zoom_auto_stop: bool,
    /// Start/stop recording automatically on imported timetable class hours (off by default).
    pub timetable_auto_start: bool,
    /// Automatically open the class's online URL (e.g. Zoom) when class time approaches (off by default).
    pub timetable_auto_join: bool,
    /// Minutes before class start to automatically open the online URL (0..=30).
    pub timetable_auto_join_lead_minutes: i64,
    /// Course titles excluded from timetable auto-join (empty = all online courses enabled).
    #[serde(default)]
    pub timetable_auto_join_excluded_courses: Vec<String>,
    /// Automatically click through Zoom's pre-join / computer audio confirmation dialogs (Windows / macOS).
    pub zoom_join_auto_confirm: bool,
    /// Preferred microphone state when joining Zoom via Lectra (`"mute"` | `"unmute"`).
    pub zoom_join_mic: String,
    /// Preferred video state when joining Zoom via Lectra (`"off"` | `"on"`).
    pub zoom_join_video: String,
    /// Retention period in days (0 = unlimited, SPEC-01 §11). Expired local audio is removed, preserving transcripts and summaries.
    pub retention_days: i64,
}

/// Live preview model for fresh installs: Moonshine where its wheels run, else Cohere Nano.
pub(crate) fn default_live_asr_model_id() -> &'static str {
    static ID: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let macos = if cfg!(target_os = "macos") { crate::model_manager::os_version() } else { None };
        let issue = crate::python_runtime::moonshine_platform_issue_localized(
            std::env::consts::OS,
            std::env::consts::ARCH,
            macos.as_deref(),
            "ja",
        );
        if issue.is_none() { "moonshine-small-ja" } else { "cohere-transcribe-2.0-nano" }
    })
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: "ja".into(),
            theme: "system".into(),
            auto_record_enabled: false, // SPEC-01 §3.1 初期状態は自動録音OFF
            microphone_enabled: false,  // SPEC-01 §3.3 マイクは初期OFF
            reconnect_grace_ms: 30_000,
            chunk_duration_ms: 30_000,
            asr_execution_target: ExecutionTarget::Local,
            summarize_execution_target: ExecutionTarget::Local,
            embed_execution_target: ExecutionTarget::Local,
            cloud_asr_fallback_enabled: false, // SPEC-01 §4.1 クラウドASRへの自動切替は既定OFF
            asr_model_id: "cohere-transcribe-2.0".into(),
            live_asr_model_id: default_live_asr_model_id().into(),
            live_transcription_enabled: true,
            auto_transcribe_after_recording: true,
            auto_transcribe_on_import: true,
            server_url: None, // SPEC-01 §10 接続なしが既定
            onboarding_completed: false,
            models_dir_override: None,
            llm_model_id: "qwen3.5-9b-gguf".into(),
            ai_profile: "local_standard".into(),
            cloud_provider: None,
            cloud_model_id: None,
            cloud_base_url: None,
            cloud_requests_per_minute: None,
            summary_engine: "builtin".into(),
            zoom_auto_fill_title: true,
            zoom_auto_start: false, // SPEC-01 §3.1 自動録音は既定OFF
            zoom_auto_stop: true,
            timetable_auto_start: false, // SPEC-01 §3.1 自動録音は既定OFF
            timetable_auto_join: false, // Default Deny: URL の自動オープンは既定OFF
            timetable_auto_join_lead_minutes: 5,
            timetable_auto_join_excluded_courses: Vec::new(),
            zoom_join_auto_confirm: true,
            zoom_join_mic: "mute".into(),
            zoom_join_video: "off".into(),
            retention_days: 365,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RetentionCleanupReport {
    pub retention_days: u32,
    pub sessions_cleaned: usize,
    pub files_removed: usize,
    pub bytes_freed: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeletedSessionItem {
    #[serde(flatten)]
    pub session: SessionMetadata,
    pub deleted_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudTestResult {
    pub ok: bool,
    pub provider: String,
    pub model_id: String,
    pub latency_ms: u64,
    pub message: String,
}
