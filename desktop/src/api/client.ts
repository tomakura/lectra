import {
  Course,
  ExportOptions,
  ExportPreset,
  Job,
  RecordingState,
  SCHEMA_VERSION,
  SearchHit,
  SessionMetadata,
  Summary,
  TranscriptRevision,
  createDefaultPolicy,
  formatMsShort,
  formatMsToTimestamp,
} from "@lectra/schema";

import { activeLocale, getMessages, type Locale } from "../i18n";

const activeMessages = () => getMessages(activeLocale());
// Seed fixtures are stored in the base language and re-resolved for the active locale
// when returned, so language switches update demo copy without resetting state.
const seedMessages = getMessages("ja");
type DemoKey = keyof typeof seedMessages.demo;

function localizeSeedText(value: string, keys: readonly DemoKey[]): string {
  const ja = getMessages("ja").demo;
  const en = getMessages("en").demo;
  const current = activeMessages().demo;
  for (const key of keys) {
    if (value === ja[key] || value === en[key]) return current[key];
  }
  return value;
}
const asLocale = (value: string): Locale => (value === "en" ? "en" : "ja");

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
  }
}

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && Boolean(window.__TAURI_INTERNALS__);
}

export const LIVE_ASR_MODEL_ID = "moonshine-small-ja";

export interface LiveTranscriptSnapshot {
  session_id: string;
  status: "listening" | "missing_model" | "missing_runtime" | "busy" | "no_capture";
  segments: { start_ms: number; text: string }[];
  active?: {
    start_ms: number;
    confirmed: string;
    tentative: string;
  } | null;
  skipped_audio: boolean;
}

async function tauriInvoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke<T>(cmd, args);
}

export type StorageLocationKind = "recordings" | "models";

export interface StorageLocations {
  recordings_dir: string;
  models_dir: string;
  recordings_free_bytes: number | null;
  models_free_bytes: number | null;
}

/** Emitted by the Rust Zoom / timetable auto-recorder (`zoom_auto.rs`). */
export interface ZoomAutoRecordEvent {
  kind: "started" | "waiting_for_reconnect" | "reconnected" | "resumed" | "stopped" | "joined" | "error";
  source?: "zoom" | "timetable";
  session_id: string | null;
  message: string | null;
}

/** Subscribe to automatic Zoom recording events. Returns an unsubscribe function. */
export async function onZoomAutoRecord(cb: (e: ZoomAutoRecordEvent) => void): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen<ZoomAutoRecordEvent>("zoom-auto-record", (ev) => cb(ev.payload));
}

/** Files dragged from the OS onto the window. Tauri delivers their paths here, not as HTML5 drops. */
export async function onFileDrop(handlers: {
  onHover: (hovering: boolean) => void;
  onDrop: (paths: string[]) => void;
}): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  const { getCurrentWebview } = await import("@tauri-apps/api/webview");
  return getCurrentWebview().onDragDropEvent(({ payload }) => {
    if (payload.type === "enter") handlers.onHover(payload.paths.length > 0);
    else if (payload.type === "leave") handlers.onHover(false);
    else if (payload.type === "drop") {
      handlers.onHover(false);
      if (payload.paths.length > 0) handlers.onDrop(payload.paths);
    }
  });
}

/** Subscribe to Zoom meeting detection updates pushed from the Rust monitor thread. */
export async function onZoomDetectionUpdated(cb: (d: ZoomWindowStatus) => void): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen<ZoomWindowStatus>("zoom-detection-updated", (ev) => cb(ev.payload));
}

export async function onSessionProcessingUpdated(cb: (sessionId: string) => void): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen<{ session_id: string }>("session-processing-updated", (event) => cb(event.payload.session_id));
}

export async function onJobProgressUpdated(cb: (sessionId: string) => void): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen<{ session_id: string }>("job-progress-updated", (event) => cb(event.payload.session_id));
}

export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
}

/** Live generation progress of a summary / chat answer (stage, streamed text, thinking). */
export interface GenerationProgress {
  stage: "starting" | "searching" | "tool" | "retrieved" | "generate" | "part" | "merge" | "answer" | "done" | string;
  part?: number;
  total?: number;
  provider?: string;
  model_id?: string;
  is_cloud?: boolean;
  passage_count?: number;
  sources?: string[];
  /** Everything the model looked up so far (cloud chat), in order. */
  tool_steps?: { tool: string; detail: string | null }[];
  /** Tokens used so far, as reported by the provider. */
  usage?: TokenUsage | null;
  text?: string;
  thinking?: string;
  /** Stage `rate_wait`: seconds until the next request may be sent. */
  wait_seconds?: number;
}

export async function onSummaryProgress(
  cb: (sessionId: string, templateId: string, progress: GenerationProgress) => void
): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen<{ session_id: string; template_id: string; data: GenerationProgress }>("summary-progress", (event) =>
    cb(event.payload.session_id, event.payload.template_id, event.payload.data)
  );
}

export async function onChatProgress(
  cb: (requestId: string, progress: GenerationProgress) => void
): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen<{ request_id: string; data: GenerationProgress }>("chat-progress", (event) =>
    cb(event.payload.request_id, event.payload.data)
  );
}

export interface ChatCitation {
  session_id: string;
  title: string;
  segment_id: string | null;
  start_ms: number;
}

export interface ChatNote {
  type: "warning" | "information";
  text: string;
}

/** Time an answer took and its tokens (no `usage`: the provider reported none). */
export interface ChatStats {
  elapsed_ms: number;
  usage?: TokenUsage | null;
}

export interface StoredChatMessage {
  id: string;
  role: "user" | "assistant";
  content: string;
  thinking?: string | null;
  citations?: ChatCitation[];
  note?: ChatNote | null;
  model_label?: string | null;
  stats?: ChatStats | null;
  created_at?: string;
}

export interface ChatSessionSummary {
  chat_id: string;
  title: string;
  course_id: string | null;
  provider: "local" | "cloud";
  message_count: number;
  created_at: string;
  updated_at: string;
}

export interface ChatSessionDetail {
  session: ChatSessionSummary;
  messages: StoredChatMessage[];
}

export interface ChatAnswer {
  answer: string;
  thinking?: string | null;
  usage?: TokenUsage | null;
  citations: ChatCitation[];
  provider: string;
  model_id: string | null;
  /** No LLM answered: `answer` lists the relevant passages verbatim. */
  fallback: boolean;
  /** `no_passages` | `cloud_not_allowed` | engine error text. */
  fallback_reason: string | null;
  withheld_sessions: number;
}

export const EXPORT_PRESETS: ExportPreset[] = [
  {
    id: "notebooklm",
    name: "NotebookLM / Gemini Notebook",
    description: seedMessages.export.presets.notebooklm.description,
    options: {
      format: "md",
      include_transcript: true,
      include_summary: true,
      include_assignments: true,
      include_metadata: true,
      timestamp_style: "start",
      include_speaker: true,
      remove_fillers: true,
      remove_repetitions: true,
      use_edited_if_available: true,
      filename_template: "{date}_{title}_notebooklm",
    },
  },
  {
    id: "research_verbatim",
    name: seedMessages.export.presets.research_verbatim.name,
    description: seedMessages.export.presets.research_verbatim.description,
    options: {
      format: "json",
      include_transcript: true,
      include_summary: false,
      include_assignments: false,
      include_metadata: true,
      timestamp_style: "word",
      include_speaker: true,
      remove_fillers: false,
      remove_repetitions: false,
      use_edited_if_available: false,
      filename_template: "{date}_{title}_verbatim",
    },
  },
  {
    id: "subtitles_srt",
    name: seedMessages.export.presets.subtitles_srt.name,
    description: seedMessages.export.presets.subtitles_srt.description,
    options: {
      format: "srt",
      include_transcript: true,
      include_summary: false,
      include_assignments: false,
      include_metadata: false,
      timestamp_style: "start_end",
      include_speaker: false,
      remove_fillers: true,
      remove_repetitions: false,
      use_edited_if_available: true,
      filename_template: "{date}_{title}",
    },
  },
  {
    id: "lecture_summary",
    name: seedMessages.export.presets.lecture_summary.name,
    description: seedMessages.export.presets.lecture_summary.description,
    options: {
      format: "md",
      include_transcript: false,
      include_summary: true,
      include_assignments: true,
      include_metadata: true,
      timestamp_style: "none",
      include_speaker: false,
      remove_fillers: false,
      remove_repetitions: false,
      use_edited_if_available: true,
      filename_template: "{date}_{title}_summary",
    },
  },
];

export type AiProfile = "local_standard" | "local_light" | "cloud_api" | "recording_only" | "custom";

export interface LocalSettingsState {
  onboardingCompleted: boolean;
  language: "ja" | "en";
  theme: "light" | "dark";
  aiProfile: AiProfile;
  cloudProvider: string;
  cloudModelId: string;
  cloudBaseUrl: string;
  /** null: the known limit of the endpoint, if any. */
  cloudRequestsPerMinute: number | null;
  /** Summarizer: built-in AI (llama.cpp), a cloud API, or the built-in extractive summary. */
  summaryEngine: SummaryEngine;
  autoRecordZoom: boolean;
  zoomAutoFillTitle: boolean;
  zoomAutoStart: boolean;
  zoomAutoStop: boolean;
  timetableAutoStart: boolean;
  timetableAutoJoin: boolean;
  timetableAutoJoinLeadMinutes: number;
  timetableAutoJoinExcludedCourses: string[];
  zoomJoinAutoConfirm: boolean;
  zoomJoinMic: "mute" | "unmute";
  zoomJoinVideo: "off" | "on";
  zoomGraceSeconds: number;
  captureMic: boolean;
  defaultAsrModel: string;
  /** ASR model for the live preview while recording. */
  liveAsrModel: string;
  /** Enable real-time live transcription while recording. */
  liveTranscriptionEnabled: boolean;
  /** Automatically transcribe after a recording finishes. */
  autoTranscribeAfterRecording: boolean;
  /** Automatically transcribe when an audio file is imported. */
  autoTranscribeOnImport: boolean;
  defaultLlmModel: string;
  asrTarget: "local" | "server_preferred" | "server_only";
  summaryTarget: "local" | "server_preferred" | "server_only";
  googleConnected: boolean;
  serverConnected: boolean;
  serverUrl: string;
  retentionDays: number;
  rawBackend?: Record<string, unknown>;
}

export type SummaryEngine = "builtin" | "cloud" | "extractive" | "none";

/** Default built-in summary LLM (GGUF run by llama.cpp). */
export const defaultLlmFor = (light: boolean): string => (light ? "qwen3.5-4b-gguf" : "qwen3.5-9b-gguf");
export type CloudProvider = "openai" | "anthropic" | "gemini" | "openrouter" | "cerebras" | "custom";
export const CLOUD_PROVIDERS: CloudProvider[] = ["openai", "anthropic", "gemini", "openrouter", "cerebras", "custom"];
/** Starting model id per provider; the user can type any model the provider offers. */
export const DEFAULT_CLOUD_MODEL: Record<CloudProvider, string> = {
  openai: "gpt-5.4-mini",
  anthropic: "claude-sonnet-5-5",
  gemini: "gemini-3.8-flash",
  openrouter: "openai/gpt-5.4-mini",
  cerebras: "qwen-3.8-27b",
  custom: "text-standard",
};

export type LlmRuntimeState =
  | "not_installed"
  | "downloading"
  | "verifying"
  | "extracting"
  | "installed"
  | "failed"
  | "cancelled";

/** The built-in llama.cpp runtime (`llama-server`). */
export interface LlmRuntimeStatus {
  state: LlmRuntimeState;
  build: string;
  /** This OS has a llama.cpp build Lectra can install. */
  supported: boolean;
  variant: string | null;
  /** The GPU build did not work here, so the CPU build is used. */
  cpu_fallback: boolean;
  downloaded_bytes: number;
  total_bytes: number;
  error: string | null;
}

export const isLlmRuntimeActive = (s: LlmRuntimeStatus | null): boolean =>
  !!s && (s.state === "downloading" || s.state === "verifying" || s.state === "extracting");

export interface CloudKeyStatus {
  provider: CloudProvider;
  configured: boolean;
}

export type HelpLinkId = `${Exclude<CloudProvider, "custom">}_keys`;

export interface PermissionActionResult {
  kind?: string;
  status: "granted" | "prompted" | "denied" | "unavailable";
  reason: string;
  settings_kind?: string | null;
}

export interface ZoomWindowStatus {
  zoom_running: boolean;
  in_meeting: boolean;
  raw_window_title: string | null;
  suggested_title: string | null;
  matched_course_id: string | null;
  matched_course_name: string | null;
  detection_method: string;
  note: string | null;
  /** True where Lectra can record the Zoom audio itself (Windows, macOS 14.2+, Linux with PulseAudio tools). */
  audio_capture_supported: boolean;
}

export interface TimetableMatch {
  occurrence_key: string;
  course_title: string;
  session_number: number;
  suggested_title: string;
  term_name: string;
  period_start: number;
  period_end: number;
  start_time: string;
  end_time: string;
  room: string | null;
  is_online: boolean;
  online_url: string | null;
}

export interface TimetableOnlineCourse {
  title: string;
  terms: string[];
  online_url: string;
  schedule_label: string;
}

export interface TimetableSummary {
  loaded: boolean;
  source_app: string | null;
  timetable_name: string | null;
  year: number | null;
  course_count: number;
  active_term: string | null;
  current_match: TimetableMatch | null;
  next_match: TimetableMatch | null;
  online_courses: TimetableOnlineCourse[];
}

/** `mic`: default input device. `zoom`: only the Zoom client's audio. */
export type RecordingAudioSource = "mic" | "zoom";

export type ModelInstallState =
  | "not_installed"
  | "downloading"
  | "verifying"
  | "installed"
  | "failed"
  | "cancelled";

export type AsrRuntimeVariant =
  | "windows-cuda13"
  | "windows-vulkan"
  | "windows-cpu"
  | "macos-arm64"
  | "macos-x86_64"
  | "linux-cuda13"
  | "linux-vulkan"
  | "linux-cpu"
  | "linux-arm64";

export interface AsrRuntimeGpuInfo {
  name: string;
  driver_version: string;
  compute_cap: string;
  /** Why this GPU cannot use the CUDA 13 build (null = it can). */
  cuda_unsupported_reason: string | null;
}

export interface AsrRuntimeVariantInfo {
  variant: AsrRuntimeVariant;
  asset: string;
  download_bytes: number;
  gpu: boolean;
  recommended: boolean;
}

/** `detect_asr_runtime` (DESIGN-crispasr §2.2). */
export interface AsrRuntimeDetection {
  version: string;
  variant: AsrRuntimeVariant;
  reason: string;
  gpus: AsrRuntimeGpuInfo[];
  nvidia_smi_error: string | null;
  vulkan_loader_present: boolean | null;
  performance_cores: number | null;
  performance_cores_error: string | null;
  /** 2B q8_0 on GPU variants, Nano q8_0 on CPU. */
  recommended_model_id: string;
  recommended_quantization: string;
  /** Variants selectable on this OS. */
  variants: AsrRuntimeVariantInfo[];
}

export type AsrRuntimeInstallState =
  | "not_installed"
  | "downloading"
  | "verifying"
  | "extracting"
  | "installed"
  | "failed"
  | "cancelled";

export interface AsrRuntimeDevice {
  kind: string;
  name: string;
  description: string;
}

export interface AsrRuntimeSelfTest {
  passed: boolean;
  variant: AsrRuntimeVariant;
  version: string | null;
  backends: string | null;
  devices: AsrRuntimeDevice[];
  summary: string;
  error: string | null;
  duration_ms: number;
  checked_at: string;
}

export interface AsrRuntimeStatus {
  state: AsrRuntimeInstallState;
  version: string;
  variant: AsrRuntimeVariant | null;
  downloaded_bytes: number;
  total_bytes: number;
  progress: number;
  install_dir: string | null;
  exe_path: string | null;
  sha256: string | null;
  installed_at: string | null;
  error: string | null;
  notice: string | null;
  self_test: AsrRuntimeSelfTest | null;
  updated_at: string;
}

export interface QuantizationOption {
  id: string;
  label: string;
  /** Download size in bytes (exact for pinned GGUF files). */
  approx_bytes: number;
  is_default: boolean;
  /** Approximate peak memory while running, in bytes (null = unknown). */
  peak_memory_bytes: number | null;
  /** Published overall WER in percent (null = not published). */
  wer_percent: number | null;
  /** Published overall CER in percent for Japanese/character-based ASR (null = not published). */
  cer_percent?: number | null;
  /** Published share of outputs identical to the fp32 reference, in percent (null = not published). */
  same_as_reference_percent: number | null;
  /** Published primary benchmark score for LLMs (e.g. MMLU-Pro, 0..100). */
  benchmark_score?: number | null;
  /** Published secondary benchmark score for LLMs (e.g. GPQA Diamond, 0..100). */
  secondary_score?: number | null;
  /** Provenance of the numbers (publisher-measured, not third-party verified). */
  source_note: string | null;
}

export interface ModelItem {
  model_id: string;
  display_name: string;
  category: "asr" | "llm";
  runtime: string;
  recommended_profile: string;
  is_default_recommended: boolean;
  total_bytes: number;
  downloaded_bytes: number;
  progress: number;
  state: ModelInstallState;
  selected_quantization: string;
  available_quantizations: QuantizationOption[];
  sha256_short?: string | null;
  verification?: string;
  has_default_source?: boolean;
  error?: string | null;
}

export type PrivacySettingsKind =
  | "microphone"
  | "audio_capture"
  | "screen_recording"
  | "accessibility";

export interface EnvironmentPrecheck {
  platform_label: string;
  /** macOS-only permission panes (mic dialog, audio capture, screen recording, accessibility) apply. */
  is_macos: boolean;
  recommended_tier_hint: string;
  models_dir: string;
  disk_free_gb: number;
  audio_permission_ok: boolean;
  audio_capture_permission_ok: boolean;
  screen_recording_permission_ok: boolean;
  accessibility_permission_ok: boolean;
  zoom_sdk_ready: boolean;
  worker_available: boolean;
  recording_ready: boolean;
  transcription_ready: boolean;
}

export interface SelfTestResult {
  model_id: string;
  ok: boolean;
  message: string;
  elapsed_ms: number;
}

export interface ExportPreviewResult {
  format: ExportOptions["format"];
  content: string;
  warnings: string[];
  suggestedFilename: string;
}

export interface DeletionNotice {
  session_id: string;
  mode: "soft" | "hard";
  residual_copies: string[];
  notice: string;
}

export type DeletedSessionItem = SessionMetadata & {
  deleted_at: string;
};

export interface RevisionInfo {
  revision_id: string;
  session_id: string;
  parent_revision_id: string | null;
  created_at: string;
  origin: "asr" | "manual" | "clean" | "server_asr" | string;
  model_id: string | null;
  language?: string | null;
  segment_count?: number;
}

export interface ExportPreviewChunk {
  format: ExportOptions["format"];
  content: string;
  warnings: string[];
  suggestedFilename: string;
  offsetLines: number;
  returnedLines: number;
  totalLines: number;
  totalBytes: number;
  hasMore: boolean;
}

export type WriteExportResult =
  | { status: "written"; path: string; bytes: number }
  | { status: "exists"; destPath: string }
  | { status: "cancelled" };

export interface RetentionCleanupReport {
  retention_days: number;
  sessions_cleaned: number;
  files_removed: number;
  bytes_freed: number;
}

export interface CloudTestResult {
  ok: boolean;
  provider: string;
  model_id: string;
  latency_ms: number;
  message: string;
}

export interface TranscribeResult {
  reused_existing?: boolean;
  job: Job;
  revision: TranscriptRevision | null;
}

export const EMPTY_METER_LEVELS = Array<number>(128).fill(0);

export interface SessionAudio {
  /** Streamed playback URL (`lectra-audio` URI scheme, byte ranges). */
  src: string;
  waveformPeaks: number[] | null;
  /** Stored chunks that cannot be read and play as silence. */
  damagedChunks: number;
}

// ---------- Browser-only Demo State (NEVER used when isTauriRuntime() is true) ----------

const DEMO_RUNTIME_VARIANTS: AsrRuntimeVariantInfo[] = [
  { variant: "windows-cuda13", asset: "crispasr-windows-x86_64-cuda13.zip", download_bytes: 615_309_198, gpu: true, recommended: true },
  { variant: "windows-vulkan", asset: "crispasr-windows-x86_64-vulkan.zip", download_bytes: 38_348_609, gpu: true, recommended: false },
  { variant: "windows-cpu", asset: "crispasr-windows-x86_64-cpu.zip", download_bytes: 10_057_571, gpu: false, recommended: false },
];

let demoRuntimeStatus: AsrRuntimeStatus = {
  state: "not_installed",
  version: "0.8.61",
  variant: null,
  downloaded_bytes: 0,
  total_bytes: 0,
  progress: 0,
  install_dir: null,
  exe_path: null,
  sha256: null,
  installed_at: null,
  error: null,
  notice: null,
  self_test: null,
  updated_at: new Date().toISOString(),
};
let demoRuntimeTimer: number | null = null;

function demoRuntimeSelfTest(variant: AsrRuntimeVariant): AsrRuntimeSelfTest {
  return {
    passed: true,
    variant,
    version: "0.8.61",
    backends: variant === "windows-cpu" ? "cpu" : "cpu,cuda",
    devices: [],
    summary: activeMessages().demo.browserCrispAsr.replace("{variant}", variant),
    error: null,
    duration_ms: 180,
    checked_at: new Date().toISOString(),
  };
}

const COURSE_STS = "c1111111-1111-4111-8111-111111111111";
const COURSE_ML = "c2222222-2222-4222-8222-222222222222";
const SESSION_1 = "a19cbf88-d61b-4ed5-9781-8794a9112ca5";
const REV_1_ORIG = "r1111111-1111-4111-8111-111111111111";
const SEG_1 = "s1111111-1111-4111-8111-111111111111";
const SEG_2 = "s2222222-2222-4222-8222-222222222222";

let demoCourses: Course[] = [
  {
    course_id: COURSE_STS,
    name: seedMessages.demo.courseSts,
    code: "STS-204",
    tags: ["lecture", "governance"],
    default_policy: createDefaultPolicy(),
    export_preset_id: "notebooklm",
    created_at: "2026-10-01T00:00:00Z",
    updated_at: "2026-12-08T00:00:00Z",
  },
  {
    course_id: COURSE_ML,
    name: seedMessages.demo.courseMl,
    code: "CS-412",
    tags: ["speech", "asr"],
    default_policy: createDefaultPolicy(),
    export_preset_id: "research_verbatim",
    created_at: "2026-10-01T00:00:00Z",
    updated_at: "2026-12-07T00:00:00Z",
  },
];

let demoDeletedSessions: DeletedSessionItem[] = [];

let demoSessions: SessionMetadata[] = [
  {
    schema_version: SCHEMA_VERSION,
    session_id: SESSION_1,
    device_id: "65d0d711-48cb-4097-9f9c-6c19cb0277df",
    source: "zoom",
    title: seedMessages.demo.sessionTitle,
    course_id: COURSE_STS,
    started_at: "2026-12-08T00:00:00Z",
    ended_at: "2026-12-08T01:30:00Z",
    duration_ms: 5_400_000,
    recording_state: "finalized",
    tags: [],
    policy: createDefaultPolicy(),
    version: 1,
    current_revision_id: REV_1_ORIG,
  },
];

const demoRevisions: Record<string, TranscriptRevision[]> = {
  [SESSION_1]: [
    {
      revision_id: REV_1_ORIG,
      session_id: SESSION_1,
      parent_revision_id: null,
      created_at: "2026-12-08T01:32:10Z",
      origin: "asr",
      model_id: "cohere-transcribe-2.0",
      model_revision: "demo",
      runtime: "browser-demo",
      transcript_mode: "verbatim",
      segments: [
        {
          segment_id: SEG_1,
          start_ms: 12_000,
          end_ms: 34_000,
          speaker_id: "Prof. Takahashi",
          speaker_kind: "inferred",
          language: "ja",
          verbatim: seedMessages.demo.segment1,
          clean: null,
          edited: null,
          words: [],
        },
        {
          segment_id: SEG_2,
          start_ms: 35_000,
          end_ms: 68_000,
          speaker_id: "Prof. Takahashi",
          speaker_kind: "inferred",
          language: "ja",
          verbatim: seedMessages.demo.segment2,
          clean: null,
          edited: null,
          words: [],
        },
      ],
    },
  ],
};

const demoSummaries: Record<string, Summary[]> = {
  [SESSION_1]: [
    {
      summary_id: "sum-demo-1",
      session_id: SESSION_1,
      revision_id: REV_1_ORIG,
      created_at: "2026-12-08T01:34:00Z",
      provider: "browser-demo",
      model_id: "local-extractive",
      template_id: "講義要約",
      markdown: seedMessages.demo.summaryMarkdown,
      citations: [
        { revision_id: REV_1_ORIG, segment_id: SEG_1, start_ms: 12_000, end_ms: 34_000 },
        { revision_id: REV_1_ORIG, segment_id: SEG_2, start_ms: 35_000, end_ms: 68_000 },
      ],
    },
  ],
};

let demoJobs: Job[] = [];
let demoRecordingState: RecordingState = "idle";
let demoMeterLevels = EMPTY_METER_LEVELS;
let demoSettings: LocalSettingsState = {
  onboardingCompleted: false,
  language: "ja",
  theme: "light",
  aiProfile: "local_standard",
  cloudProvider: "openai",
  cloudModelId: "gpt-5.4-mini",
  cloudBaseUrl: "",
  cloudRequestsPerMinute: null,
  summaryEngine: "builtin",
  autoRecordZoom: false,
  zoomAutoFillTitle: true,
  zoomAutoStart: false,
  zoomAutoStop: true,
  timetableAutoStart: false,
  timetableAutoJoin: false,
  timetableAutoJoinLeadMinutes: 5,
  timetableAutoJoinExcludedCourses: [],
  zoomJoinAutoConfirm: true,
  zoomJoinMic: "mute",
  zoomJoinVideo: "off",
  zoomGraceSeconds: 30,
  captureMic: false,
  defaultAsrModel: "cohere-transcribe-2.0",
  liveAsrModel: LIVE_ASR_MODEL_ID,
  liveTranscriptionEnabled: true,
  autoTranscribeAfterRecording: true,
  autoTranscribeOnImport: true,
  defaultLlmModel: "qwen3.5-9b-gguf",
  asrTarget: "local",
  summaryTarget: "local",
  googleConnected: false,
  serverConnected: false,
  serverUrl: "",
  retentionDays: 365,
};

const DEMO_CSTR_NOTE = seedMessages.demo.cstrNote;
const DEMO_LLM_NOTE = seedMessages.demo.llmBenchmarkNote;

let demoModels: ModelItem[] = [
  {
    model_id: "cohere-transcribe-2.0",
    display_name: "Cohere Transcribe 2.0 (2B)",
    category: "asr",
    runtime: "Hugging Face",
    recommended_profile: "RAM 8GB+",
    is_default_recommended: true,
    total_bytes: 2_313_732_064,
    downloaded_bytes: 0,
    progress: 0,
    state: "not_installed",
    selected_quantization: "q8_0",
    available_quantizations: [
      { id: "q8_0", label: seedMessages.demo.quantQ8Reference, approx_bytes: 2_313_732_064, is_default: true, peak_memory_bytes: 2_500_000_000, wer_percent: 4.98, same_as_reference_percent: 99.0, source_note: DEMO_CSTR_NOTE },
      { id: "q6_k", label: "Q6_K", approx_bytes: 1_799_415_776, is_default: false, peak_memory_bytes: 2_000_000_000, wer_percent: 4.99, same_as_reference_percent: 96.6, source_note: DEMO_CSTR_NOTE },
      { id: "q5_k", label: "Q5_K", approx_bytes: 1_517_371_360, is_default: false, peak_memory_bytes: 1_800_000_000, wer_percent: 4.98, same_as_reference_percent: 94.8, source_note: DEMO_CSTR_NOTE },
      { id: "q4_k", label: seedMessages.demo.quantQ4Capacity, approx_bytes: 1_251_917_792, is_default: false, peak_memory_bytes: 1_500_000_000, wer_percent: 5.0, same_as_reference_percent: 89.2, source_note: DEMO_CSTR_NOTE },
    ],
    has_default_source: true,
  },
  {
    model_id: "cohere-transcribe-2.0-nano",
    display_name: "Cohere Transcribe 2.0 Nano (450M)",
    category: "asr",
    runtime: "Hugging Face",
    recommended_profile: seedMessages.demo.recommendedLowMemory,
    is_default_recommended: false,
    total_bytes: 504_498_240,
    downloaded_bytes: 0,
    progress: 0,
    state: "not_installed",
    selected_quantization: "q8_0",
    available_quantizations: [
      { id: "q8_0", label: seedMessages.demo.quantQ8Reference, approx_bytes: 504_498_240, is_default: true, peak_memory_bytes: 790_000_000, wer_percent: 5.97, same_as_reference_percent: 98.6, source_note: DEMO_CSTR_NOTE },
      { id: "q5_k", label: "Q5_K", approx_bytes: 338_856_000, is_default: false, peak_memory_bytes: 640_000_000, wer_percent: 6.01, same_as_reference_percent: 91.6, source_note: DEMO_CSTR_NOTE },
      { id: "q4_k", label: seedMessages.demo.quantQ4Lightest, approx_bytes: 283_641_920, is_default: false, peak_memory_bytes: 500_000_000, wer_percent: null, same_as_reference_percent: null, source_note: seedMessages.demo.cstrNoteNanoQ4 },
    ],
    has_default_source: true,
  },
  {
    model_id: "qwen3.5-9b-gguf",
    display_name: "Qwen 3.5 9B",
    category: "llm",
    runtime: "llama.cpp",
    recommended_profile: "RAM 16GB+",
    is_default_recommended: true,
    total_bytes: 5_680_522_464,
    downloaded_bytes: 0,
    progress: 0,
    state: "not_installed",
    selected_quantization: "q4_k_m",
    available_quantizations: [
      { id: "q8_0", label: seedMessages.demo.quantQ8High, approx_bytes: 9_527_502_048, is_default: false, peak_memory_bytes: 11_027_502_048, wer_percent: null, same_as_reference_percent: null, benchmark_score: 82.5, secondary_score: 81.7, source_note: DEMO_LLM_NOTE },
      { id: "q4_k_m", label: seedMessages.demo.quantQ4Balanced, approx_bytes: 5_680_522_464, is_default: true, peak_memory_bytes: 7_180_522_464, wer_percent: null, same_as_reference_percent: null, benchmark_score: 82.5, secondary_score: 81.7, source_note: DEMO_LLM_NOTE },
      { id: "q3_k_m", label: seedMessages.demo.quantQ3LowMemory, approx_bytes: 4_673_643_744, is_default: false, peak_memory_bytes: 6_173_643_744, wer_percent: null, same_as_reference_percent: null, benchmark_score: 82.5, secondary_score: 81.7, source_note: DEMO_LLM_NOTE },
      { id: "q2_k", label: seedMessages.demo.quantQ2Ultra, approx_bytes: 4_121_781_472, is_default: false, peak_memory_bytes: 5_621_781_472, wer_percent: null, same_as_reference_percent: null, benchmark_score: 82.5, secondary_score: 81.7, source_note: DEMO_LLM_NOTE },
    ],
    has_default_source: true,
  },
  {
    model_id: "qwen3.5-4b-gguf",
    display_name: "Qwen 3.5 4B",
    category: "llm",
    runtime: "llama.cpp",
    recommended_profile: seedMessages.demo.recommendedLowMemory,
    is_default_recommended: false,
    total_bytes: 2_740_937_888,
    downloaded_bytes: 0,
    progress: 0,
    state: "not_installed",
    selected_quantization: "q4_k_m",
    available_quantizations: [
      { id: "q8_0", label: seedMessages.demo.quantQ8High, approx_bytes: 4_482_403_488, is_default: false, peak_memory_bytes: 5_982_403_488, wer_percent: null, same_as_reference_percent: null, benchmark_score: 79.1, secondary_score: 76.2, source_note: DEMO_LLM_NOTE },
      { id: "q4_k_m", label: seedMessages.demo.quantQ4Balanced, approx_bytes: 2_740_937_888, is_default: true, peak_memory_bytes: 4_240_937_888, wer_percent: null, same_as_reference_percent: null, benchmark_score: 79.1, secondary_score: 76.2, source_note: DEMO_LLM_NOTE },
      { id: "q3_k_m", label: seedMessages.demo.quantQ3LowMemory, approx_bytes: 2_293_388_448, is_default: false, peak_memory_bytes: 3_793_388_448, wer_percent: null, same_as_reference_percent: null, benchmark_score: 79.1, secondary_score: 76.2, source_note: DEMO_LLM_NOTE },
      { id: "q2_k", label: seedMessages.demo.quantQ2Ultra, approx_bytes: 1_940_825_248, is_default: false, peak_memory_bytes: 3_440_825_248, wer_percent: null, same_as_reference_percent: null, benchmark_score: 79.1, secondary_score: 76.2, source_note: DEMO_LLM_NOTE },
    ],
    has_default_source: true,
  },
  {
    model_id: "gemma-4-e4b-gguf",
    display_name: "Gemma 4 E4B",
    category: "llm",
    runtime: "llama.cpp",
    recommended_profile: seedMessages.demo.recommendedLowMemory,
    is_default_recommended: false,
    total_bytes: 4_977_171_584,
    downloaded_bytes: 0,
    progress: 0,
    state: "not_installed",
    selected_quantization: "q4_k_m",
    available_quantizations: [
      { id: "q8_0", label: seedMessages.demo.quantQ8High, approx_bytes: 8_192_953_472, is_default: false, peak_memory_bytes: 9_692_953_472, wer_percent: null, same_as_reference_percent: null, benchmark_score: 69.4, secondary_score: 58.6, source_note: DEMO_LLM_NOTE },
      { id: "q4_k_m", label: seedMessages.demo.quantQ4Balanced, approx_bytes: 4_977_171_584, is_default: true, peak_memory_bytes: 6_477_171_584, wer_percent: null, same_as_reference_percent: null, benchmark_score: 69.4, secondary_score: 58.6, source_note: DEMO_LLM_NOTE },
      { id: "q3_k_m", label: seedMessages.demo.quantQ3LowMemory, approx_bytes: 4_058_137_728, is_default: false, peak_memory_bytes: 5_558_137_728, wer_percent: null, same_as_reference_percent: null, benchmark_score: 69.4, secondary_score: 58.6, source_note: DEMO_LLM_NOTE },
      { id: "q2_k", label: seedMessages.demo.quantQ2Ultra, approx_bytes: 3_757_419_648, is_default: false, peak_memory_bytes: 5_257_419_648, wer_percent: null, same_as_reference_percent: null, benchmark_score: 69.4, secondary_score: 58.6, source_note: DEMO_LLM_NOTE },
    ],
    has_default_source: true,
  },
  {
    model_id: "gemma-4-12b-gguf",
    display_name: "Gemma 4 12B",
    category: "llm",
    runtime: "llama.cpp",
    recommended_profile: "RAM 16GB+",
    is_default_recommended: false,
    total_bytes: 7_121_861_440,
    downloaded_bytes: 0,
    progress: 0,
    state: "not_installed",
    selected_quantization: "q4_k_m",
    available_quantizations: [
      { id: "q5_k_m", label: seedMessages.demo.quantQ5High, approx_bytes: 8_413_576_000, is_default: false, peak_memory_bytes: 9_913_576_000, wer_percent: null, same_as_reference_percent: null, benchmark_score: 77.2, secondary_score: 78.8, source_note: DEMO_LLM_NOTE },
      { id: "q4_k_m", label: seedMessages.demo.quantQ4Balanced, approx_bytes: 7_121_861_440, is_default: true, peak_memory_bytes: 8_621_861_440, wer_percent: null, same_as_reference_percent: null, benchmark_score: 77.2, secondary_score: 78.8, source_note: DEMO_LLM_NOTE },
      { id: "q3_k_m", label: seedMessages.demo.quantQ3LowMemory, approx_bytes: 5_693_872_960, is_default: false, peak_memory_bytes: 7_193_872_960, wer_percent: null, same_as_reference_percent: null, benchmark_score: 77.2, secondary_score: 78.8, source_note: DEMO_LLM_NOTE },
      { id: "q2_k", label: seedMessages.demo.quantQ2Ultra, approx_bytes: 4_661_419_840, is_default: false, peak_memory_bytes: 6_161_419_840, wer_percent: null, same_as_reference_percent: null, benchmark_score: 77.2, secondary_score: 78.8, source_note: DEMO_LLM_NOTE },
    ],
    has_default_source: true,
  },
];

const DEMO_QUANT_LABEL_KEYS: readonly DemoKey[] = [
  "quantQ8Reference",
  "quantQ8High",
  "quantQ4Capacity",
  "quantQ4Lightest",
  "quantQ4Balanced",
  "quantQ3LowMemory",
  "quantQ2Ultra",
  "quantQ5High",
];
const DEMO_NOTE_KEYS: readonly DemoKey[] = ["cstrNote", "cstrNoteNanoQ4", "llmBenchmarkNote"];

function localizedDemoCourses(): Course[] {
  return demoCourses.map((course) => {
    if (course.course_id === COURSE_STS) {
      return { ...course, name: localizeSeedText(course.name, ["courseSts"]) };
    }
    if (course.course_id === COURSE_ML) {
      return { ...course, name: localizeSeedText(course.name, ["courseMl"]) };
    }
    return { ...course };
  });
}

// Project only the two fixture segments. Keep stored ASR and manual edits intact.
function localizedDemoRevision(revision: TranscriptRevision): TranscriptRevision {
  if (revision.session_id !== SESSION_1) return revision;
  const language = activeLocale();
  const { segment1, segment2 } = getMessages(language).demo;
  return {
    ...revision,
    segments: revision.segments.map((segment) => {
      const verbatim = segment.segment_id === SEG_1 ? segment1 : segment.segment_id === SEG_2 ? segment2 : null;
      return verbatim === null ? segment : { ...segment, language, verbatim };
    }),
  };
}

let demoTitleEdited = false;

function localizedDemoSession<T extends SessionMetadata>(session: T): T {
  return session.session_id === SESSION_1 && !demoTitleEdited
    ? { ...session, title: activeMessages().demo.sessionTitle }
    : { ...session };
}

function localizedDemoModels(): ModelItem[] {
  return demoModels.map((model) => ({
    ...model,
    recommended_profile: localizeSeedText(model.recommended_profile, ["recommendedLowMemory"]),
    available_quantizations: model.available_quantizations.map((q) => ({
      ...q,
      label: localizeSeedText(q.label, DEMO_QUANT_LABEL_KEYS),
      source_note: q.source_note === null ? null : localizeSeedText(q.source_note, DEMO_NOTE_KEYS),
    })),
  }));
}

let demoMicGranted = false;
let demoScreenGranted = false;
let demoAccessibilityGranted = false;

const activeDownloadTimers = new Map<string, number>();
const demoCloudKeys = new Set<CloudProvider>();
let demoLlmRuntime: LlmRuntimeStatus = {
  state: "not_installed",
  build: "demo",
  supported: true,
  variant: "windows-vulkan",
  cpu_fallback: false,
  downloaded_bytes: 0,
  total_bytes: 38_599_391,
  error: null,
};
function mapBackendSettings(raw: Record<string, any>): LocalSettingsState {
  return {
    onboardingCompleted: Boolean(raw.onboarding_completed),
    language: raw.language === "en" ? "en" : "ja",
    theme: raw.theme === "dark" ? "dark" : "light",
    aiProfile: (raw.ai_profile as AiProfile) ?? "local_standard",
    cloudProvider: String(raw.cloud_provider ?? "openai"),
    cloudModelId: String(raw.cloud_model_id ?? "gpt-5.4-mini"),
    cloudBaseUrl: String(raw.cloud_base_url ?? ""),
    cloudRequestsPerMinute: raw.cloud_requests_per_minute ?? null,
    summaryEngine:
      raw.summary_engine === "none" ||
      raw.summary_engine === "cloud" ||
      raw.summary_engine === "extractive" ||
      raw.summary_engine === "builtin"
        ? raw.summary_engine
        : raw.ai_profile === "cloud_api"
          ? "cloud"
          : "builtin",
    autoRecordZoom: Boolean(raw.auto_record_enabled),
    zoomAutoFillTitle: raw.zoom_auto_fill_title !== undefined ? Boolean(raw.zoom_auto_fill_title) : true,
    zoomAutoStart: Boolean(raw.zoom_auto_start ?? false),
    zoomAutoStop: raw.zoom_auto_stop !== undefined ? Boolean(raw.zoom_auto_stop) : true,
    timetableAutoStart: Boolean(raw.timetable_auto_start ?? false),
    timetableAutoJoin: Boolean(raw.timetable_auto_join ?? false),
    timetableAutoJoinLeadMinutes: Number(raw.timetable_auto_join_lead_minutes ?? 5),
    timetableAutoJoinExcludedCourses: Array.isArray(raw.timetable_auto_join_excluded_courses)
      ? raw.timetable_auto_join_excluded_courses.filter((x): x is string => typeof x === "string")
      : [],
    zoomJoinAutoConfirm:
      raw.zoom_join_auto_confirm !== undefined ? Boolean(raw.zoom_join_auto_confirm) : true,
    zoomJoinMic: raw.zoom_join_mic === "unmute" ? "unmute" : "mute",
    zoomJoinVideo: raw.zoom_join_video === "on" ? "on" : "off",
    zoomGraceSeconds: Math.round(Number(raw.reconnect_grace_ms ?? 30_000) / 1000),
    captureMic: Boolean(raw.microphone_enabled ?? false),
    defaultAsrModel: String(raw.asr_model_id ?? "cohere-transcribe-2.0"),
    liveAsrModel: String(raw.live_asr_model_id ?? LIVE_ASR_MODEL_ID),
    liveTranscriptionEnabled:
      raw.live_transcription_enabled !== undefined
        ? Boolean(raw.live_transcription_enabled)
        : raw.ai_profile !== "recording_only",
    autoTranscribeAfterRecording:
      raw.auto_transcribe_after_recording !== undefined
        ? Boolean(raw.auto_transcribe_after_recording)
        : raw.ai_profile !== "recording_only",
    autoTranscribeOnImport:
      raw.auto_transcribe_on_import !== undefined
        ? Boolean(raw.auto_transcribe_on_import)
        : raw.ai_profile !== "recording_only",
    defaultLlmModel: String(raw.llm_model_id ?? "qwen3.5-9b-gguf"),
    asrTarget: (raw.asr_execution_target as LocalSettingsState["asrTarget"]) ?? "local",
    summaryTarget: (raw.summarize_execution_target as LocalSettingsState["summaryTarget"]) ?? "local",
    googleConnected: false,
    serverConnected: false,
    serverUrl: String(raw.server_url ?? ""),
    retentionDays: Number(raw.retention_days ?? 365),
    rawBackend: raw,
  };
}

function toBackendSettings(s: LocalSettingsState): Record<string, unknown> {
  return {
    ...(s.rawBackend ?? {}),
    onboarding_completed: s.onboardingCompleted,
    language: s.language,
    theme: s.theme,
    ai_profile: s.aiProfile,
    cloud_provider: s.cloudProvider || null,
    cloud_model_id: s.cloudModelId || null,
    cloud_base_url: s.cloudBaseUrl.trim() || null,
    cloud_requests_per_minute: s.cloudRequestsPerMinute,
    summary_engine: s.summaryEngine,
    auto_record_enabled: s.autoRecordZoom,
    zoom_auto_fill_title: s.zoomAutoFillTitle,
    zoom_auto_start: s.zoomAutoStart,
    zoom_auto_stop: s.zoomAutoStop,
    timetable_auto_start: s.timetableAutoStart,
    timetable_auto_join: s.timetableAutoJoin,
    timetable_auto_join_lead_minutes: s.timetableAutoJoinLeadMinutes,
    timetable_auto_join_excluded_courses: s.timetableAutoJoinExcludedCourses,
    zoom_join_auto_confirm: s.zoomJoinAutoConfirm,
    zoom_join_mic: s.zoomJoinMic,
    zoom_join_video: s.zoomJoinVideo,
    reconnect_grace_ms: s.zoomGraceSeconds * 1000,
    asr_model_id: s.defaultAsrModel,
    live_asr_model_id: s.liveAsrModel,
    live_transcription_enabled: s.liveTranscriptionEnabled,
    auto_transcribe_after_recording: s.autoTranscribeAfterRecording,
    auto_transcribe_on_import: s.autoTranscribeOnImport,
    llm_model_id: s.defaultLlmModel,
    asr_execution_target: s.asrTarget,
    microphone_enabled: s.captureMic,
    summarize_execution_target: s.summaryTarget,
    server_url: s.serverUrl.trim() ? s.serverUrl.trim() : null,
    retention_days: s.retentionDays,
  };
}

function stripFillers(text: string): string {
  return text
    .replace(/(^|[\s、。])(?:えーと|えっと|えー+|あのー+|あー+|うーん)[、,\s]*/g, "$1")
    .replace(/\s{2,}/g, " ")
    .trim();
}

function renderDemoExport(
  session: SessionMetadata,
  revision: TranscriptRevision | null,
  summaries: Summary[],
  options: ExportOptions
): ExportPreviewResult {
  const warnings: string[] = [];
  const segments = revision?.segments ?? [];
  if ((options.format === "srt" || options.format === "vtt") && options.timestamp_style === "none") {
    warnings.push(activeMessages().demo.exportTimestampWarning.replace("{format}", options.format.toUpperCase()));
  }
  const getText = (seg: TranscriptRevision["segments"][number]) => {
    const base = options.use_edited_if_available && seg.edited ? seg.edited : seg.verbatim;
    return options.remove_fillers ? stripFillers(base) : base;
  };
  const getSpeaker = (seg: TranscriptRevision["segments"][number]) =>
    seg.speaker_id ?? (seg.speaker_kind === "self" ? "Me" : "Unknown");

  let content = "";
  if (options.format === "srt") {
    content = segments
      .map(
        (seg, i) =>
          `${i + 1}\n${formatMsToTimestamp(seg.start_ms, ",")} --> ${formatMsToTimestamp(seg.end_ms, ",")}\n${
            options.include_speaker ? `${getSpeaker(seg)}: ` : ""
          }${getText(seg)}`
      )
      .join("\n\n");
  } else if (options.format === "vtt") {
    content = [
      "WEBVTT",
      ...segments.map(
        (seg) =>
          `${formatMsToTimestamp(seg.start_ms, ".")} --> ${formatMsToTimestamp(seg.end_ms, ".")}\n${
            options.include_speaker ? `${getSpeaker(seg)}: ` : ""
          }${getText(seg)}`
      ),
    ].join("\n\n");
  } else if (options.format === "csv") {
    content = [
      "segment_id,start_ms,end_ms,speaker,text",
      ...segments.map(
        (seg) =>
          `${seg.segment_id},${seg.start_ms},${seg.end_ms},"${options.include_speaker ? getSpeaker(seg) : ""}","${getText(seg).replace(/"/g, '""')}"`
      ),
    ].join("\n");
  } else if (options.format === "json") {
    content = JSON.stringify({ schema_version: session.schema_version, session, revision, summaries }, null, 2);
  } else {
    const lines: string[] = [];
    if (options.include_metadata) lines.push(`# ${session.title}`, "", `- Date: ${session.started_at}`, "");
    if (options.include_summary && summaries.length > 0) {
      lines.push("## Summary", "", ...summaries.map((s) => s.markdown), "");
    }
    if (options.include_transcript) {
      lines.push("## Transcript", "");
      for (const seg of segments) {
        const ts =
          options.timestamp_style === "start"
            ? `[${formatMsShort(seg.start_ms)}] `
            : options.timestamp_style === "start_end" || options.timestamp_style === "word"
              ? `[${formatMsShort(seg.start_ms)} - ${formatMsShort(seg.end_ms)}] `
              : "";
        const spk = options.include_speaker ? `**${getSpeaker(seg)}**: ` : "";
        lines.push(`- ${ts}${spk}${getText(seg)}`);
      }
    }
    content = lines.join("\n");
  }

  const dateStr = session.started_at.slice(0, 10);
  const safeTitle = session.title.replace(/[/\\:*?"<>|]/g, "_");
  const base = options.filename_template.replace("{date}", dateStr).replace("{title}", safeTitle);
  return { format: options.format, content, warnings, suggestedFilename: `${base}.${options.format}` };
}

const demoMoonshine = new Set<string>();
let demoPythonReady = false;

export const desktopApi = {
  async pythonReady(): Promise<boolean> {
    if (!isTauriRuntime()) return demoPythonReady;
    return tauriInvoke("worker_health").then(() => true, () => false);
  },

  async installPythonRuntime(update: (stage: number) => void): Promise<void> {
    if (!isTauriRuntime()) {
      for (let i = 0; i < 4; i++) {
        update(i);
        await new Promise((resolve) => setTimeout(resolve, 350));
      }
      demoPythonReady = true;
      return;
    }
    const { Channel } = await import("@tauri-apps/api/core");
    const progress = new Channel<number>();
    progress.onmessage = update;
    return tauriInvoke<void>("install_python_runtime", { progress });
  },

  async loadSettings(): Promise<LocalSettingsState> {
    if (isTauriRuntime()) {
      const raw = await tauriInvoke<Record<string, any>>("get_app_settings");
      return mapBackendSettings(raw);
    }
    return { ...demoSettings };
  },

  async saveSettings(next: LocalSettingsState): Promise<LocalSettingsState> {
    if (isTauriRuntime()) {
      const saved = await tauriInvoke<Record<string, any>>("save_app_settings", {
        settings: toBackendSettings(next),
      });
      return mapBackendSettings(saved);
    }
    demoSettings = { ...next };
    return { ...demoSettings };
  },

  async completeOnboarding(): Promise<LocalSettingsState> {
    if (isTauriRuntime()) {
      const saved = await tauriInvoke<Record<string, any>>("complete_onboarding");
      return mapBackendSettings(saved);
    }
    demoSettings = { ...demoSettings, onboardingCompleted: true };
    return { ...demoSettings };
  },

  async listCourses(): Promise<Course[]> {
    if (isTauriRuntime()) {
      return tauriInvoke<Course[]>("list_courses");
    }
    return localizedDemoCourses();
  },

  async createCourse(name: string, code: string | null): Promise<Course> {
    if (isTauriRuntime()) {
      return tauriInvoke<Course>("create_course", { name, code, tags: [] });
    }
    const course: Course = {
      course_id: crypto.randomUUID(),
      name,
      code,
      tags: [],
      default_policy: createDefaultPolicy(),
      export_preset_id: "notebooklm",
      created_at: new Date().toISOString(),
      updated_at: new Date().toISOString(),
    };
    demoCourses = [...demoCourses, course];
    return course;
  },

  async updateCourse(courseId: string, name: string): Promise<Course> {
    if (isTauriRuntime()) {
      return tauriInvoke<Course>("update_course", { courseId, name });
    }
    const trimmed = name.trim();
    if (!trimmed) throw new Error("Course name is required");
    const found = demoCourses.find((c) => c.course_id === courseId);
    if (!found) throw new Error("Course not found");
    const updated: Course = { ...found, name: trimmed, updated_at: new Date().toISOString() };
    demoCourses = demoCourses.map((c) => (c.course_id === courseId ? updated : c));
    return updated;
  },

  async deleteCourse(courseId: string): Promise<boolean> {
    if (isTauriRuntime()) {
      return tauriInvoke<boolean>("delete_course", { courseId });
    }
    const before = demoCourses.length;
    demoCourses = demoCourses.filter((c) => c.course_id !== courseId);
    demoSessions = demoSessions.map((s) =>
      s.course_id === courseId ? { ...s, course_id: null, version: s.version + 1 } : s
    );
    return demoCourses.length < before;
  },

  async listSessions(): Promise<SessionMetadata[]> {
    if (isTauriRuntime()) {
      return tauriInvoke<SessionMetadata[]>("list_sessions");
    }
    return demoSessions.map(localizedDemoSession);
  },

  async updateSessionMetadata(
    sessionId: string,
    patch: { title?: string; courseId?: string | null }
  ): Promise<SessionMetadata> {
    if (isTauriRuntime()) {
      const rustPatch: Record<string, unknown> = {};
      if (patch.title !== undefined) rustPatch.title = patch.title;
      if (patch.courseId === null) {
        rustPatch.clear_course_id = true;
      } else if (patch.courseId !== undefined) {
        rustPatch.course_id = patch.courseId;
      }
      return tauriInvoke<SessionMetadata>("update_session_metadata", { sessionId, patch: rustPatch });
    }
    const session = demoSessions.find((item) => item.session_id === sessionId);
    if (!session) throw new Error("Session not found");
    const nextTitle = patch.title !== undefined ? patch.title.trim() : session.title;
    if (!nextTitle || [...nextTitle].length > 512) throw new Error("Title must be 1–512 characters");
    const nextCourseId = patch.courseId !== undefined ? patch.courseId : session.course_id;
    const updated = { ...session, title: nextTitle, course_id: nextCourseId, version: session.version + 1 };
    demoSessions = demoSessions.map((item) => (item.session_id === sessionId ? updated : item));
    if (sessionId === SESSION_1 && patch.title !== undefined) demoTitleEdited = true;
    return localizedDemoSession(updated);
  },

  async renameSession(sessionId: string, title: string): Promise<SessionMetadata> {
    return desktopApi.updateSessionMetadata(sessionId, { title });
  },

  async deleteSession(sessionId: string, mode: "soft" | "hard", locale: Locale = activeLocale()): Promise<DeletionNotice> {
    if (isTauriRuntime()) {
      const report = await tauriInvoke<any>("delete_session", { sessionId, mode, locale });
      return {
        session_id: report.session_id ?? sessionId,
        mode,
        residual_copies: Array.isArray(report.synced_destinations)
          ? report.synced_destinations
          : [],
        notice: (report.residual_notices as string[]).join(" "),
      };
    }
    const target = demoSessions.find((s) => s.session_id === sessionId);
    demoSessions = demoSessions.filter((s) => s.session_id !== sessionId);
    if (mode === "soft" && target) {
      demoDeletedSessions = [{ ...target, deleted_at: new Date().toISOString() }, ...demoDeletedSessions];
    } else {
      demoDeletedSessions = demoDeletedSessions.filter((s) => s.session_id !== sessionId);
    }
    const library = getMessages(locale).library;
    return {
      session_id: sessionId,
      mode,
      residual_copies: [],
      notice: mode === "hard" ? library.demoHardDeleted : library.demoSoftDeleted,
    };
  },

  async listDeletedSessions(): Promise<DeletedSessionItem[]> {
    if (isTauriRuntime()) {
      return tauriInvoke<DeletedSessionItem[]>("list_deleted_sessions");
    }
    return demoDeletedSessions.map(localizedDemoSession);
  },

  async restoreSession(sessionId: string): Promise<SessionMetadata> {
    if (isTauriRuntime()) {
      return tauriInvoke<SessionMetadata>("restore_session", { sessionId });
    }
    const found = demoDeletedSessions.find((s) => s.session_id === sessionId);
    if (!found) throw new Error("Deleted session not found");
    const { deleted_at: _deletedAt, ...rest } = found;
    demoDeletedSessions = demoDeletedSessions.filter((s) => s.session_id !== sessionId);
    demoSessions = [rest, ...demoSessions];
    return localizedDemoSession(rest);
  },

  async emptyTrash(): Promise<number> {
    if (isTauriRuntime()) {
      return tauriInvoke<number>("empty_trash");
    }
    const count = demoDeletedSessions.length;
    demoDeletedSessions = [];
    return count;
  },

  async runAudioRetentionCleanup(): Promise<RetentionCleanupReport> {
    if (isTauriRuntime()) {
      return tauriInvoke<RetentionCleanupReport>("run_audio_retention_cleanup");
    }
    return { retention_days: 0, sessions_cleaned: 0, files_removed: 0, bytes_freed: 0 };
  },

  async testCloudLlmConnection(
    provider: string,
    modelId: string,
    baseUrl: string | null,
    locale: string
  ): Promise<CloudTestResult> {
    if (isTauriRuntime()) {
      return tauriInvoke<CloudTestResult>("test_cloud_llm_connection", {
        provider,
        modelId,
        baseUrl: baseUrl?.trim() || null,
        locale,
      });
    }
    return {
      ok: true,
      provider,
      model_id: modelId,
      latency_ms: 42,
      message: getMessages(asLocale(locale)).demo.connectionTestOk,
    };
  },

  async getRecordingState(): Promise<RecordingState> {
    if (isTauriRuntime()) {
      return tauriInvoke<RecordingState>("get_recording_state");
    }
    return demoRecordingState;
  },

  async getActiveRecordingSessionId(): Promise<string | null> {
    if (isTauriRuntime()) {
      return tauriInvoke<string | null>("get_active_recording_session_id");
    }
    if (demoRecordingState === "idle") return null;
    const active = demoSessions.find(
      (s) => s.recording_state === "recording" || s.recording_state === "paused"
    );
    return active?.session_id ?? null;
  },

  async moonshineModels(): Promise<string[]> {
    return isTauriRuntime() ? tauriInvoke<string[]>("moonshine_models") : [...demoMoonshine];
  },
  async downloadMoonshine(id: string, update: (progress: number) => void): Promise<void> {
    if (!isTauriRuntime()) {
      demoMoonshine.add(id);
      return;
    }
    const { Channel } = await import("@tauri-apps/api/core");
    const progress = new Channel<number>();
    progress.onmessage = update;
    return tauriInvoke<void>("download_moonshine", { id, progress });
  },
  async manageMoonshine(id: string, action: "cancel" | "delete" | "verify" | "test"): Promise<void> {
    if (!isTauriRuntime()) {
      if (action === "delete") demoMoonshine.delete(id);
      return;
    }
    return tauriInvoke<void>("manage_moonshine", { id, action });
  },
  async pollLiveTranscript(): Promise<LiveTranscriptSnapshot | null> {
    if (!isTauriRuntime()) return null;
    return tauriInvoke("poll_live_transcript");
  },

  async askLiveRecording(sessionId: string, question: string, locale: string): Promise<string> {
    if (!isTauriRuntime()) throw new Error("Live recording questions require the desktop app");
    return tauriInvoke("ask_live_recording", { sessionId, question, locale });
  },

  async getAudioLevels(): Promise<number[]> {
    if (isTauriRuntime()) {
      return tauriInvoke<number[]>("get_audio_level");
    }
    if (demoRecordingState !== "recording") return demoMeterLevels;
    demoMeterLevels = [...demoMeterLevels.slice(3), ...Array.from({ length: 3 }, () => Math.random() * 0.85)];
    return demoMeterLevels;
  },

  async startManualRecording(
    title: string,
    courseId: string | null,
    audioSource: RecordingAudioSource = "mic",
    locale: Locale = activeLocale()
  ): Promise<SessionMetadata> {
    if (isTauriRuntime()) {
      return tauriInvoke<SessionMetadata>("start_manual_recording", {
        title: title.trim() || getMessages(locale).demo.newRecordingTitle,
        courseId,
        tags: [],
        audioSource,
        locale,
      });
    }
    demoRecordingState = "recording";
    demoMeterLevels = EMPTY_METER_LEVELS;
    const id = crypto.randomUUID();
    const session: SessionMetadata = {
      schema_version: SCHEMA_VERSION,
      session_id: id,
      device_id: "browser-demo",
      source: audioSource === "zoom" ? "zoom" : "manual",
      title: title.trim() || activeMessages().demo.newRecordingTitle,
      course_id: courseId,
      started_at: new Date().toISOString(),
      ended_at: null,
      duration_ms: 0,
      recording_state: "recording",
      tags: [],
      policy: createDefaultPolicy(),
      version: 1,
      current_revision_id: null,
    };
    demoSessions = [session, ...demoSessions];
    demoRevisions[id] = [];
    demoSummaries[id] = [];
    return session;
  },

  async pauseRecording(): Promise<RecordingState> {
    if (isTauriRuntime()) {
      return tauriInvoke<RecordingState>("pause_recording");
    }
    demoRecordingState = "paused";
    return demoRecordingState;
  },

  async resumeRecording(): Promise<RecordingState> {
    if (isTauriRuntime()) {
      return tauriInvoke<RecordingState>("resume_recording");
    }
    demoRecordingState = "recording";
    return demoRecordingState;
  },

  async stopRecording(durationMs: number): Promise<RecordingState> {
    if (isTauriRuntime()) {
      return tauriInvoke<RecordingState>("stop_recording");
    }
    demoRecordingState = "idle";
    const active = demoSessions.find((s) => s.recording_state === "recording" || s.recording_state === "paused");
    if (active) {
      active.recording_state = "finalized";
      active.ended_at = new Date().toISOString();
      active.duration_ms = Math.max(durationMs, 5_000);
    }
    return demoRecordingState;
  },

  async getLlmRuntimeStatus(): Promise<LlmRuntimeStatus> {
    if (isTauriRuntime()) return tauriInvoke<LlmRuntimeStatus>("get_llm_runtime_status");
    return demoLlmRuntime;
  },

  /** Installs the pinned llama.cpp build for this machine (hash-checked) for the built-in AI. */
  async startLlmRuntimeInstall(): Promise<LlmRuntimeStatus> {
    if (isTauriRuntime()) return tauriInvoke<LlmRuntimeStatus>("start_llm_runtime_install");
    demoLlmRuntime = { ...demoLlmRuntime, state: "installed", downloaded_bytes: demoLlmRuntime.total_bytes };
    return demoLlmRuntime;
  },

  async cancelLlmRuntimeInstall(): Promise<LlmRuntimeStatus> {
    if (isTauriRuntime()) return tauriInvoke<LlmRuntimeStatus>("cancel_llm_runtime_install");
    return demoLlmRuntime;
  },

  async listCloudApiKeys(): Promise<CloudKeyStatus[]> {
    if (isTauriRuntime()) return tauriInvoke<CloudKeyStatus[]>("list_cloud_api_keys");
    return CLOUD_PROVIDERS.map((provider) => ({ provider, configured: demoCloudKeys.has(provider) }));
  },

  /** Stores the key in the OS secure store; it can never be read back by the UI. */
  async setCloudApiKey(provider: CloudProvider, key: string, locale: Locale = activeLocale()): Promise<void> {
    if (isTauriRuntime()) return tauriInvoke<void>("set_cloud_api_key", { provider, key, locale });
    demoCloudKeys.add(provider);
  },

  async deleteCloudApiKey(provider: CloudProvider, locale: Locale = activeLocale()): Promise<void> {
    if (isTauriRuntime()) return tauriInvoke<void>("delete_cloud_api_key", { provider, locale });
    demoCloudKeys.delete(provider);
  },

  async openHelpLink(id: HelpLinkId): Promise<void> {
    if (isTauriRuntime()) return tauriInvoke<void>("open_help_link", { id });
  },

  async getStorageLocations(): Promise<StorageLocations> {
    if (isTauriRuntime()) return tauriInvoke<StorageLocations>("get_storage_locations");
    return {
      recordings_dir: "~/Library/Application Support/Lectra",
      models_dir: "~/Library/Application Support/Lectra/models",
      recordings_free_bytes: 250_000_000_000,
      models_free_bytes: 250_000_000_000,
    };
  },

  /** Native folder picker; `null` when cancelled (or outside the desktop app). */
  async pickFolder(title: string): Promise<string | null> {
    if (!isTauriRuntime()) return null;
    return tauriInvoke<string | null>("pick_folder", { title });
  },

  /** Copy the data to `path`; the app then restarts from the new location. Returns bytes copied. */
  async changeStorageLocation(kind: StorageLocationKind, path: string, locale: Locale = activeLocale()): Promise<number> {
    if (!isTauriRuntime()) throw new Error(getMessages(locale).demo.storageDesktopOnly);
    return tauriInvoke<number>("change_storage_location", { kind, path, locale });
  },

  async pickAndImportAudioFile(courseId: string | null, locale: Locale = activeLocale()): Promise<{ session: SessionMetadata; warnings: string[] } | null> {
    if (!isTauriRuntime()) {
      throw new Error(activeMessages().demo.nativePickerDesktopOnly);
    }
    const picked = await tauriInvoke<string | null>("pick_audio_file");
    return picked ? this.importAudioFile(picked, courseId, locale) : null;
  },

  async importAudioFile(path: string, courseId: string | null, locale: Locale = activeLocale()): Promise<{ session: SessionMetadata; warnings: string[] }> {
    const res = await tauriInvoke<{ session: SessionMetadata; warnings: string[] }>("import_audio_file", {
      path,
      options: { course_id: courseId, tags: [] },
      locale,
    });
    return { session: res.session, warnings: res.warnings ?? [] };
  },

  async importAudioDemoFile(fileName: string, courseId: string | null): Promise<SessionMetadata> {
    const id = crypto.randomUUID();
    const session: SessionMetadata = {
      schema_version: SCHEMA_VERSION,
      session_id: id,
      device_id: "browser-demo",
      source: "file",
      title: fileName.replace(/\.[^.]+$/, ""),
      course_id: courseId,
      started_at: new Date().toISOString(),
      ended_at: new Date().toISOString(),
      duration_ms: 60_000,
      recording_state: "finalized",
      tags: [],
      policy: createDefaultPolicy(),
      version: 1,
      current_revision_id: null,
    };
    demoSessions = [session, ...demoSessions];
    demoRevisions[id] = [];
    demoSummaries[id] = [];
    return session;
  },

  /**
   * Prepare the session's playback audio and return a streamed
   * URL. The bytes are never sent through IPC, so a 90-minute lecture opens instantly.
   */
  async readSessionAudio(sessionId: string): Promise<SessionAudio | null> {
    if (!isTauriRuntime()) return null;
    const audio = await tauriInvoke<{
      mime_type: string;
      bytes: number;
      version: string;
      waveform_peaks: number[] | null;
      damaged_chunks: number;
    }>("prepare_session_audio", { sessionId });
    if (!audio.bytes) return null;
    const { convertFileSrc } = await import("@tauri-apps/api/core");
    return {
      src: `${convertFileSrc(sessionId, "lectra-audio")}?v=${encodeURIComponent(audio.version)}`,
      waveformPeaks: audio.waveform_peaks,
      damagedChunks: audio.damaged_chunks,
    };
  },

  async transcribeSession(sessionId: string, modelId?: string): Promise<TranscribeResult> {
    if (isTauriRuntime()) {
      const outcome = await tauriInvoke<{
        job: Job;
        revision: TranscriptRevision | null;
        reused_existing?: boolean;
      }>("transcribe_session", {
        sessionId,
        modelId: modelId ?? null,
        language: "auto",
      });
      return outcome;
    }
    throw new Error(activeMessages().demo.transcribeDesktopOnly);
  },

  async listRevisionInfos(sessionId: string): Promise<RevisionInfo[]> {
    if (isTauriRuntime()) {
      return tauriInvoke<RevisionInfo[]>("list_revisions", { sessionId });
    }
    return (demoRevisions[sessionId] ?? []).map((r) => ({
      revision_id: r.revision_id,
      session_id: r.session_id,
      parent_revision_id: r.parent_revision_id,
      created_at: r.created_at,
      origin: r.origin,
      model_id: r.model_id,
      segment_count: r.segments.length,
    }));
  },

  async getRevision(revisionId: string): Promise<TranscriptRevision> {
    if (isTauriRuntime()) {
      return tauriInvoke<TranscriptRevision>("get_transcript_revision", { revisionId });
    }
    for (const list of Object.values(demoRevisions)) {
      const found = list.find((r) => r.revision_id === revisionId);
      if (found) return localizedDemoRevision(found);
    }
    throw new Error("Revision not found");
  },

  async getRevisions(sessionId: string): Promise<TranscriptRevision[]> {
    if (isTauriRuntime()) {
      const infos = await tauriInvoke<{ revision_id: string }[]>("list_revisions", { sessionId });
      if (infos.length === 0) return [];
      return await Promise.all(
        infos.map((info) =>
          tauriInvoke<TranscriptRevision>("get_transcript_revision", { revisionId: info.revision_id })
        )
      );
    }
    return (demoRevisions[sessionId] ?? []).map(localizedDemoRevision);
  },

  async saveDerivedEdit(
    sessionId: string,
    parentRevId: string,
    segmentId: string,
    editedText: string
  ): Promise<TranscriptRevision> {
    if (isTauriRuntime()) {
      return tauriInvoke<TranscriptRevision>("save_manual_edit", {
        sessionId,
        baseRevisionId: parentRevId,
        edits: [{ segment_id: segmentId, text: editedText }],
      });
    }
    const list = demoRevisions[sessionId] ?? [];
    const parent = list.find((r) => r.revision_id === parentRevId);
    if (!parent) throw new Error("Parent revision not found");
    const newRev: TranscriptRevision = {
      ...parent,
      revision_id: crypto.randomUUID(),
      parent_revision_id: parent.revision_id,
      created_at: new Date().toISOString(),
      origin: "manual",
      segments: parent.segments.map((s) =>
        s.segment_id === segmentId ? { ...s, edited: editedText } : { ...s }
      ),
    };
    demoRevisions[sessionId] = [...list, newRev];
    demoSessions = demoSessions.map((s) =>
      s.session_id === sessionId ? { ...s, current_revision_id: newRev.revision_id, version: s.version + 1 } : s
    );
    return localizedDemoRevision(newRev);
  },

  async restoreRevision(sessionId: string, revisionId: string): Promise<void> {
    if (isTauriRuntime()) {
      await tauriInvoke("restore_transcript_revision", { sessionId, revisionId });
      return;
    }
    demoSessions = demoSessions.map((s) =>
      s.session_id === sessionId ? { ...s, current_revision_id: revisionId, version: s.version + 1 } : s
    );
  },

  async listSummaries(sessionId: string): Promise<Summary[]> {
    if (isTauriRuntime()) {
      return tauriInvoke<Summary[]>("list_summaries", { sessionId });
    }
    return (demoSummaries[sessionId] ?? []).map((summary) =>
      summary.summary_id === "sum-demo-1"
        ? { ...summary, markdown: activeMessages().demo.summaryMarkdown }
        : summary
    );
  },

  /** Delete a derived summary. Transcripts and audio are never affected. */
  async deleteSummary(sessionId: string, summaryId: string): Promise<void> {
    if (isTauriRuntime()) {
      await tauriInvoke<void>("delete_summary", { sessionId, summaryId });
      return;
    }
    demoSummaries[sessionId] = (demoSummaries[sessionId] ?? []).filter((s) => s.summary_id !== summaryId);
  },

  async generateLocalSummary(
    sessionId: string,
    templateId: string,
    customPrompt?: string
  ): Promise<{ summary: Summary; fallbackReason: string | null }> {
    if (isTauriRuntime()) {
      const outcome = await tauriInvoke<{
        summary: Summary;
        used_fallback: boolean;
        fallback_reason?: string | null;
      }>("create_local_summary", { sessionId, templateId, useWorker: true, customPrompt });
      return {
        summary: outcome.summary,
        fallbackReason: outcome.used_fallback ? outcome.fallback_reason ?? "worker unavailable" : null,
      };
    }
    if (templateId === "custom") {
      throw new Error(activeMessages().demo.customSummaryDesktopOnly);
    }
    const revs = await desktopApi.getRevisions(sessionId);
    const current = revs[revs.length - 1];
    if (!current) throw new Error(activeMessages().demo.noTranscriptToSummarize);
    const summary: Summary = {
      summary_id: crypto.randomUUID(),
      session_id: sessionId,
      revision_id: current.revision_id,
      created_at: new Date().toISOString(),
      provider: "browser-demo",
      model_id: "local-extractive",
      template_id: templateId,
      markdown: current.segments.map((s) => `- [${formatMsShort(s.start_ms)}] ${s.edited ?? s.verbatim}`).join("\n"),
      citations: current.segments.map((s) => ({
        revision_id: current.revision_id,
        segment_id: s.segment_id,
        start_ms: s.start_ms,
        end_ms: s.end_ms,
      })),
    };
    demoSummaries[sessionId] = [summary, ...(demoSummaries[sessionId] ?? [])];
    return { summary, fallbackReason: null };
  },

  async searchFulltext(query: string): Promise<SearchHit[]> {
    const q = query.trim();
    if (!q) return [];
    if (isTauriRuntime()) {
      return tauriInvoke<SearchHit[]>("search_fulltext", { query: q, limit: 25 });
    }
    const lower = q.toLowerCase();
    const hits: SearchHit[] = [];
    for (const session of demoSessions.map(localizedDemoSession)) {
      const revs = demoRevisions[session.session_id] ?? [];
      const active = revs.find((r) => r.revision_id === session.current_revision_id) ?? revs[0];
      if (!active) continue;
      for (const seg of localizedDemoRevision(active).segments) {
        const body = seg.edited ?? seg.verbatim;
        if (body.toLowerCase().includes(lower) || session.title.toLowerCase().includes(lower)) {
          hits.push({
            session_id: session.session_id,
            revision_id: active.revision_id,
            segment_id: seg.segment_id,
            title: session.title,
            start_ms: seg.start_ms,
            end_ms: seg.end_ms,
            excerpt: body,
            score: 0.9,
          });
        }
      }
    }
    return hits;
  },

  async cancelSessionSummary(sessionId: string): Promise<boolean> {
    if (isTauriRuntime()) {
      return tauriInvoke<boolean>("cancel_session_summary", { sessionId });
    }
    return false;
  },

  async cancelSessionTranscription(sessionId: string): Promise<boolean> {
    if (isTauriRuntime()) {
      return tauriInvoke<boolean>("cancel_session_transcription", { sessionId });
    }
    return false;
  },

  async cancelChatStream(requestId: string): Promise<boolean> {
    if (isTauriRuntime()) {
      return tauriInvoke<boolean>("cancel_chat_stream", { requestId });
    }
    return false;
  },

  /**
   * Ask a question about the recorded lectures. A cloud model searches and reads the lectures
   * itself (all of them when the cloud engine is chosen in settings); the built-in AI is given
   * the utterances matching the question. When no LLM can answer, the matching utterances are
   * returned as an explicit fallback.
   */
  async askLectures(
    requestId: string,
    question: string,
    courseId: string | null,
    provider: "local" | "cloud",
    chatId?: string | null,
    locale?: string
  ): Promise<ChatAnswer> {
    if (isTauriRuntime()) {
      return tauriInvoke<ChatAnswer>("ask_lectures", {
        requestId,
        question,
        courseId,
        provider,
        chatId: chatId ?? null,
        locale: locale ?? activeLocale(),
      });
    }
    // Browser demo: no LLM. Search each content term and show the passages honestly.
    const terms = (question.toLowerCase().match(/[\u4e00-\u9fff々〆]{2,}|[\u30a0-\u30ffー]{2,}|[a-z0-9]{2,}/g) ?? []);
    const seen = new Set<string>();
    const hits: SearchHit[] = [];
    for (const term of terms) {
      for (const hit of await desktopApi.searchFulltext(term)) {
        const session = demoSessions.find((s) => s.session_id === hit.session_id);
        if (courseId && session?.course_id !== courseId) continue;
        if (seen.has(hit.segment_id)) continue;
        seen.add(hit.segment_id);
        hits.push(hit);
      }
    }
    const top = hits.slice(0, 6);
    return {
      answer: top.map((h) => `- **${h.title}**: ${h.excerpt}`).join("\n"),
      citations: top.map((h) => ({ session_id: h.session_id, title: h.title, segment_id: h.segment_id, start_ms: h.start_ms })),
      provider: "local-search",
      model_id: null,
      fallback: true,
      fallback_reason: top.length ? "browser demo" : "no_passages",
      withheld_sessions: 0,
    };
  },

  async listChatSessions(): Promise<ChatSessionSummary[]> {
    if (isTauriRuntime()) {
      return tauriInvoke<ChatSessionSummary[]>("list_chat_sessions");
    }
    return readDemoChatSessions()
      .map((d) => ({ ...d.session, message_count: d.messages.length }))
      .sort((a, b) => b.updated_at.localeCompare(a.updated_at));
  },

  async getChatSession(chatId: string): Promise<ChatSessionDetail> {
    if (isTauriRuntime()) {
      return tauriInvoke<ChatSessionDetail>("get_chat_session", { chatId });
    }
    const found = readDemoChatSessions().find((d) => d.session.chat_id === chatId);
    if (!found) throw new Error("Chat session not found");
    return found;
  },

  async createChatSession(
    title: string,
    courseId: string | null,
    provider: "local" | "cloud",
    locale: Locale = activeLocale()
  ): Promise<ChatSessionSummary> {
    if (isTauriRuntime()) {
      return tauriInvoke<ChatSessionSummary>("create_chat_session", { title, courseId, provider, locale });
    }
    const now = new Date().toISOString();
    const session: ChatSessionSummary = {
      chat_id: crypto.randomUUID(),
      title: title.trim() || getMessages(locale).demo.newChatTitle,
      course_id: courseId,
      provider,
      message_count: 0,
      created_at: now,
      updated_at: now,
    };
    const all = readDemoChatSessions();
    writeDemoChatSessions([{ session, messages: [] }, ...all]);
    return session;
  },

  async updateChatSession(
    chatId: string,
    patch: { title?: string; courseId?: string | null; provider?: "local" | "cloud" }
  ): Promise<ChatSessionSummary> {
    if (isTauriRuntime()) {
      return tauriInvoke<ChatSessionSummary>("update_chat_session", {
        chatId,
        title: patch.title ?? null,
        courseId: patch.courseId ?? null,
        clearCourseId: patch.courseId === null ? true : null,
        provider: patch.provider ?? null,
      });
    }
    const all = readDemoChatSessions();
    const idx = all.findIndex((d) => d.session.chat_id === chatId);
    if (idx < 0) throw new Error("Chat session not found");
    const cur = all[idx];
    const updated: ChatSessionSummary = {
      ...cur.session,
      title: patch.title !== undefined ? patch.title : cur.session.title,
      course_id: patch.courseId !== undefined ? patch.courseId : cur.session.course_id,
      provider: patch.provider !== undefined ? patch.provider : cur.session.provider,
      updated_at: new Date().toISOString(),
    };
    all[idx] = { ...cur, session: updated };
    writeDemoChatSessions(all);
    return updated;
  },

  async appendChatMessage(
    chatId: string,
    message: StoredChatMessage
  ): Promise<ChatSessionSummary> {
    if (isTauriRuntime()) {
      return tauriInvoke<ChatSessionSummary>("append_chat_message", { chatId, message });
    }
    const all = readDemoChatSessions();
    const idx = all.findIndex((d) => d.session.chat_id === chatId);
    if (idx < 0) throw new Error("Chat session not found");
    const cur = all[idx];
    const now = new Date().toISOString();
    const nextMessages = [...cur.messages, { ...message, created_at: message.created_at ?? now }];
    const updated: ChatSessionSummary = {
      ...cur.session,
      message_count: nextMessages.length,
      updated_at: now,
    };
    all[idx] = { session: updated, messages: nextMessages };
    writeDemoChatSessions(all);
    return updated;
  },

  async deleteChatSession(chatId: string): Promise<boolean> {
    if (isTauriRuntime()) {
      return tauriInvoke<boolean>("delete_chat_session", { chatId });
    }
    const all = readDemoChatSessions();
    const next = all.filter((d) => d.session.chat_id !== chatId);
    writeDemoChatSessions(next);
    return next.length < all.length;
  },

  async listJobs(): Promise<Job[]> {
    if (isTauriRuntime()) {
      return tauriInvoke<Job[]>("list_jobs");
    }
    return [...demoJobs];
  },

  async deleteJob(jobId: string): Promise<boolean> {
    if (isTauriRuntime()) {
      return tauriInvoke<boolean>("delete_job", { jobId });
    }
    const before = demoJobs.length;
    demoJobs = demoJobs.filter((j) => j.job_id !== jobId);
    return demoJobs.length < before;
  },

  async clearFinishedJobs(): Promise<number> {
    if (isTauriRuntime()) {
      return tauriInvoke<number>("clear_finished_jobs");
    }
    const before = demoJobs.length;
    demoJobs = demoJobs.filter((j) => j.status === "queued" || j.status === "running");
    return before - demoJobs.length;
  },

  async retryJob(jobId: string): Promise<Job> {
    if (isTauriRuntime()) {
      return tauriInvoke<Job>("retry_job", { jobId });
    }
    const found = demoJobs.find((j) => j.job_id === jobId);
    if (!found) throw new Error("Job not found");
    const updated: Job = {
      ...found,
      status: "succeeded",
      progress: 1,
      error: null,
      updated_at: new Date().toISOString(),
    };
    demoJobs = demoJobs.map((j) => (j.job_id === jobId ? updated : j));
    return updated;
  },

  async previewExportChunk(
    session: SessionMetadata,
    revision: TranscriptRevision | null,
    summaries: Summary[],
    options: ExportOptions,
    offsetLines = 0,
    limitLines = 200
  ): Promise<ExportPreviewChunk> {
    if (isTauriRuntime()) {
      const res = await tauriInvoke<{
        format: ExportOptions["format"];
        content: string;
        warnings: string[];
        suggested_filename?: string;
        offset_lines: number;
        returned_lines: number;
        total_lines: number;
        total_bytes: number;
        has_more: boolean;
      }>("preview_export_chunk", {
        sessionId: session.session_id,
        options: {
          format: options.format,
          include_transcript: options.include_transcript,
          include_summary: options.include_summary,
          include_metadata: options.include_metadata,
          timestamp_style: options.timestamp_style,
          include_speaker: options.include_speaker,
          use_edited_if_available: options.use_edited_if_available,
          remove_fillers: options.remove_fillers,
          remove_repetitions: options.remove_repetitions,
          filename_template: options.filename_template,
        },
        offsetLines,
        limitLines,
      });
      const fallbackName = `${session.started_at.slice(0, 10)}_${session.title.replace(/[/\\:*?"<>|]/g, "_")}.${options.format}`;
      return {
        format: res.format,
        content: res.content,
        warnings: res.warnings ?? [],
        suggestedFilename: res.suggested_filename || fallbackName,
        offsetLines: res.offset_lines,
        returnedLines: res.returned_lines,
        totalLines: res.total_lines,
        totalBytes: res.total_bytes,
        hasMore: res.has_more,
      };
    }
    const full = renderDemoExport(session, revision, summaries, options);
    const lines = full.content ? full.content.split(/\r?\n/) : [];
    const slice = lines.slice(offsetLines, offsetLines + limitLines);
    const hasMore = offsetLines + slice.length < lines.length;
    return {
      format: full.format,
      content: slice.join("\n") + (hasMore ? "\n" : ""),
      warnings: full.warnings,
      suggestedFilename: full.suggestedFilename,
      offsetLines,
      returnedLines: slice.length,
      totalLines: lines.length,
      totalBytes: new TextEncoder().encode(full.content).length,
      hasMore,
    };
  },

  async previewExport(
    session: SessionMetadata,
    revision: TranscriptRevision | null,
    summaries: Summary[],
    options: ExportOptions
  ): Promise<ExportPreviewResult> {
    if (isTauriRuntime()) {
      const res = await tauriInvoke<{
        format: ExportOptions["format"];
        content: string;
        warnings: string[];
        suggested_filename?: string;
      }>("preview_export", {
        sessionId: session.session_id,
        options: {
          format: options.format,
          include_transcript: options.include_transcript,
          include_summary: options.include_summary,
          include_metadata: options.include_metadata,
          timestamp_style: options.timestamp_style,
          include_speaker: options.include_speaker,
          use_edited_if_available: options.use_edited_if_available,
          remove_fillers: options.remove_fillers,
          remove_repetitions: options.remove_repetitions,
          filename_template: options.filename_template,
        },
      });
      const fallbackName = `${session.started_at.slice(0, 10)}_${session.title.replace(/[/\\:*?"<>|]/g, "_")}.${options.format}`;
      return {
        format: res.format,
        content: res.content,
        warnings: res.warnings ?? [],
        suggestedFilename: res.suggested_filename || fallbackName,
      };
    }
    return renderDemoExport(session, revision, summaries, options);
  },

  async pickExportPath(suggestedFilename: string): Promise<string | null> {
    if (!isTauriRuntime()) return null;
    return tauriInvoke<string | null>("pick_export_path", {
      defaultName: suggestedFilename,
    });
  },

  async writeExportFileAtPath(
    session: SessionMetadata,
    options: ExportOptions,
    destPath: string,
    allowOverwrite: boolean
  ): Promise<WriteExportResult> {
    if (!isTauriRuntime()) return { status: "cancelled" };
    const payload = {
      sessionId: session.session_id,
      options: {
        format: options.format,
        include_transcript: options.include_transcript,
        include_summary: options.include_summary,
        include_metadata: options.include_metadata,
        timestamp_style: options.timestamp_style,
        include_speaker: options.include_speaker,
        use_edited_if_available: options.use_edited_if_available,
        remove_fillers: options.remove_fillers,
        remove_repetitions: options.remove_repetitions,
        filename_template: options.filename_template,
      },
      destPath,
      allowOverwrite,
    };

    try {
      const res = await tauriInvoke<{ path: string; bytes_written: number }>("write_export_file", payload);
      return { status: "written", path: res.path, bytes: res.bytes_written };
    } catch (err) {
      const msg = String(err);
      if (!allowOverwrite && (msg.toLowerCase().includes("already exists") || msg.toLowerCase().includes("overwrite"))) {
        return { status: "exists", destPath };
      }
      throw err;
    }
  },

  async getEnvironmentPrecheck(): Promise<EnvironmentPrecheck> {
    if (isTauriRuntime()) {
      const res = await tauriInvoke<{
        os: string;
        arch: string;
        os_version?: string | null;
        models_dir: string;
        free_disk_bytes?: number | null;
        audio_permission: string;
        audio_capture_permission?: boolean;
        screen_recording_permission?: boolean;
        accessibility_permission?: boolean;
        zoom_sdk_available: boolean;
        worker_available: boolean;
        recording_ready: boolean;
        transcription_ready: boolean;
      }>("get_environment_precheck");
      return {
        platform_label: `${res.os}${res.os_version ? ` ${res.os_version}` : ""} (${res.arch})`,
        is_macos: res.os === "macos",
        recommended_tier_hint: activeMessages().demo.precheckRecommendedHint,
        models_dir: res.models_dir,
        disk_free_gb: res.free_disk_bytes ? res.free_disk_bytes / 1_000_000_000 : 0,
        audio_permission_ok: res.audio_permission === "granted",
        audio_capture_permission_ok: Boolean(res.audio_capture_permission),
        screen_recording_permission_ok: Boolean(res.screen_recording_permission),
        accessibility_permission_ok: Boolean(res.accessibility_permission),
        zoom_sdk_ready: Boolean(res.zoom_sdk_available),
        worker_available: Boolean(res.worker_available),
        recording_ready: Boolean(res.recording_ready),
        transcription_ready: Boolean(res.transcription_ready),
      };
    }
    return {
      platform_label: "Browser Preview Mode",
      is_macos: true,
      recommended_tier_hint: activeMessages().demo.precheckBrowserHint,
      models_dir: "(browser demo)",
      disk_free_gb: 64.5,
      audio_permission_ok: demoMicGranted,
      audio_capture_permission_ok: false,
      screen_recording_permission_ok: demoScreenGranted,
      accessibility_permission_ok: demoAccessibilityGranted,
      zoom_sdk_ready: false,
      worker_available: demoPythonReady,
      recording_ready: true,
      transcription_ready: false,
    };
  },

  async listModels(): Promise<ModelItem[]> {
    if (isTauriRuntime()) {
      const backendList = await tauriInvoke<
        Array<{
          model_id: string;
          display_name: string;
          kind: "asr" | "llm";
          install_method: "direct_download";
          recommended_ram_gb?: number | null;
          low_memory: boolean;
          approx_bytes: number;
          total_bytes?: number | null;
          downloaded_bytes: number;
          progress: number;
          state: ModelInstallState;
          selected_quantization?: string;
          available_quantizations?: QuantizationOption[];
          sha256?: string | null;
          verification?: string;
          has_default_source?: boolean;
          error?: string | null;
        }>
      >("list_models");
      return backendList.map((b) => ({
        model_id: b.model_id,
        display_name: b.display_name,
        category: b.kind,
        runtime: b.kind === "llm" ? "llama.cpp" : "Hugging Face",
        recommended_profile: b.low_memory
          ? activeMessages().demo.recommendedLowMemory
          : b.recommended_ram_gb
            ? `RAM ${b.recommended_ram_gb}GB+`
            : "",
        is_default_recommended:
          b.model_id === "cohere-transcribe-2.0" ||
          b.model_id === "qwen3.5-9b-gguf",
        total_bytes: b.total_bytes ?? b.approx_bytes,
        downloaded_bytes: b.downloaded_bytes,
        progress: b.progress,
        state: b.state,
        selected_quantization: b.selected_quantization ?? "default",
        available_quantizations: b.available_quantizations ?? [],
        sha256_short: b.sha256 ? b.sha256.slice(0, 12) : null,
        verification: b.verification,
        has_default_source: b.has_default_source,
        error: b.error ?? null,
      }));
    }
    return localizedDemoModels();
  },

  startModelDownload(
    modelId: string,
    onProgress: (models: ModelItem[]) => void,
    onError: (msg: string) => void,
    quantization?: string,
    sourceUrl?: string,
    expectedSha256?: string
  ): void {
    if (isTauriRuntime()) {
      void tauriInvoke("start_model_download", {
        modelId,
        quantization: quantization || null,
        sourceUrl: sourceUrl || null,
        expectedSha256: expectedSha256 || null,
      })
        .then(() => {
          const poll = async () => {
            try {
              const list = await desktopApi.listModels();
              onProgress(list);
              const item = list.find((m) => m.model_id === modelId);
              if (!item || (item.state !== "downloading" && item.state !== "verifying")) {
                if (item?.state === "failed") onError(`${modelId}: ${item.error ?? "download failed"}`);
                return;
              }
            } catch {
              // The native transfer owns its lifetime. Keep waiting after a failed status read.
            }
            window.setTimeout(() => void poll(), 450);
          };
          void poll();
        })
        .catch((err) => {
          onError(String(err));
        });
      return;
    }

    const existing = activeDownloadTimers.get(modelId);
    if (existing) window.clearInterval(existing);
    demoModels = demoModels.map((m) =>
      m.model_id === modelId
        ? { ...m, state: "downloading", selected_quantization: quantization ?? m.selected_quantization, progress: 0.1, downloaded_bytes: Math.round(m.total_bytes * 0.1), error: null }
        : m
    );
    onProgress(localizedDemoModels());

    const timer = window.setInterval(() => {
      const target = demoModels.find((m) => m.model_id === modelId);
      if (!target || target.state === "cancelled") {
        window.clearInterval(timer);
        activeDownloadTimers.delete(modelId);
        return;
      }
      if (target.state === "downloading") {
        const next = Math.min(1, target.progress + 0.25);
        demoModels = demoModels.map((m) =>
          m.model_id === modelId
            ? { ...m, progress: next, downloaded_bytes: Math.round(m.total_bytes * next), state: next >= 1 ? "verifying" : "downloading" }
            : m
        );
        onProgress(localizedDemoModels());
      } else if (target.state === "verifying") {
        window.clearInterval(timer);
        activeDownloadTimers.delete(modelId);
        demoModels = demoModels.map((m) =>
          m.model_id === modelId
            ? { ...m, state: "installed", progress: 1, downloaded_bytes: m.total_bytes, sha256_short: "demo7f4e91c2", error: null }
            : m
        );
        onProgress(localizedDemoModels());
      }
    }, 300);
    activeDownloadTimers.set(modelId, timer);
  },

  async cancelModelDownload(modelId: string): Promise<ModelItem[]> {
    if (isTauriRuntime()) {
      await tauriInvoke("cancel_model_download", { modelId });
      return desktopApi.listModels();
    }
    const existing = activeDownloadTimers.get(modelId);
    if (existing) {
      window.clearInterval(existing);
      activeDownloadTimers.delete(modelId);
    }
    demoModels = demoModels.map((m) =>
      m.model_id === modelId ? { ...m, state: "cancelled", progress: 0, downloaded_bytes: 0 } : m
    );
    return localizedDemoModels();
  },

  async verifyModel(modelId: string): Promise<ModelItem[]> {
    if (isTauriRuntime()) {
      await tauriInvoke("verify_model", { modelId });
      return desktopApi.listModels();
    }
    return localizedDemoModels();
  },

  async deleteModel(modelId: string): Promise<ModelItem[]> {
    if (isTauriRuntime()) {
      await tauriInvoke("delete_model", { modelId });
      return desktopApi.listModels();
    }
    demoModels = demoModels.map((m) =>
      m.model_id === modelId
        ? { ...m, state: "not_installed", progress: 0, downloaded_bytes: 0, sha256_short: null, error: null }
        : m
    );
    return localizedDemoModels();
  },

  async runModelSelfTest(modelId: string): Promise<SelfTestResult> {
    if (isTauriRuntime()) {
      const res = await tauriInvoke<{
        passed: boolean;
        reasons: string[];
        duration_ms: number;
        transcript_preview?: string | null;
      }>("run_model_self_test", { modelId });
      return {
        model_id: modelId,
        ok: res.passed,
        message: res.passed
          ? res.transcript_preview || res.reasons.join(" / ") || activeMessages().demo.selfTestPassed
          : res.reasons.join(" / ") || activeMessages().demo.selfTestFailed,
        elapsed_ms: res.duration_ms,
      };
    }
    return {
      model_id: modelId,
      ok: true,
      message: activeMessages().demo.selfTestBrowserDemo,
      elapsed_ms: 120,
    };
  },

  async detectAsrRuntime(): Promise<AsrRuntimeDetection> {
    if (isTauriRuntime()) {
      return tauriInvoke<AsrRuntimeDetection>("detect_asr_runtime");
    }
    return {
      version: "0.8.61",
      variant: "windows-cuda13",
      reason: activeMessages().demo.runtimeDemoReason,
      gpus: [
        { name: "NVIDIA GeForce RTX 4070 Ti", driver_version: "621.40", compute_cap: "8.9", cuda_unsupported_reason: null },
      ],
      nvidia_smi_error: null,
      vulkan_loader_present: true,
      performance_cores: 8,
      performance_cores_error: null,
      recommended_model_id: "cohere-transcribe-2.0",
      recommended_quantization: "q8_0",
      variants: DEMO_RUNTIME_VARIANTS.map((v) => ({ ...v })),
    };
  },

  /** `variant` omitted = the detected variant. Poll `getAsrRuntimeStatus` for progress. */
  async startAsrRuntimeInstall(variant?: AsrRuntimeVariant): Promise<AsrRuntimeStatus> {
    if (isTauriRuntime()) {
      return tauriInvoke<AsrRuntimeStatus>("start_asr_runtime_install", { variant: variant ?? null });
    }
    if (demoRuntimeTimer !== null) return { ...demoRuntimeStatus };
    const chosen = variant ?? "windows-cuda13";
    const total = DEMO_RUNTIME_VARIANTS.find((v) => v.variant === chosen)?.download_bytes ?? 0;
    demoRuntimeStatus = {
      ...demoRuntimeStatus,
      state: "downloading",
      variant: chosen,
      total_bytes: total,
      downloaded_bytes: 0,
      progress: 0,
      error: null,
      notice: null,
      self_test: null,
      updated_at: new Date().toISOString(),
    };
    demoRuntimeTimer = window.setInterval(() => {
      const s = demoRuntimeStatus;
      if (s.state === "downloading") {
        const progress = Math.min(1, s.progress + 0.25);
        demoRuntimeStatus = {
          ...s,
          progress,
          downloaded_bytes: Math.round(s.total_bytes * progress),
          state: progress >= 1 ? "verifying" : "downloading",
        };
      } else if (s.state === "verifying") {
        demoRuntimeStatus = { ...s, state: "extracting" };
      } else {
        if (demoRuntimeTimer !== null) window.clearInterval(demoRuntimeTimer);
        demoRuntimeTimer = null;
        if (s.state === "extracting") {
          demoRuntimeStatus = {
            ...s,
            state: "installed",
            install_dir: `demo/runtimes/crispasr-0.8.61/${chosen}`,
            exe_path: `demo/runtimes/crispasr-0.8.61/${chosen}/crispasr.exe`,
            sha256: "demo",
            installed_at: new Date().toISOString(),
            self_test: demoRuntimeSelfTest(chosen),
          };
        }
      }
    }, 300);
    return { ...demoRuntimeStatus };
  },

  async getAsrRuntimeStatus(): Promise<AsrRuntimeStatus> {
    if (isTauriRuntime()) {
      return tauriInvoke<AsrRuntimeStatus>("get_asr_runtime_status");
    }
    return { ...demoRuntimeStatus };
  },

  async cancelAsrRuntimeInstall(): Promise<AsrRuntimeStatus> {
    if (isTauriRuntime()) {
      return tauriInvoke<AsrRuntimeStatus>("cancel_asr_runtime_install");
    }
    if (demoRuntimeTimer !== null) {
      window.clearInterval(demoRuntimeTimer);
      demoRuntimeTimer = null;
      demoRuntimeStatus = { ...demoRuntimeStatus, state: "cancelled", progress: 0, downloaded_bytes: 0, notice: "install cancelled by user" };
    }
    return { ...demoRuntimeStatus };
  },

  async runAsrRuntimeSelfTest(): Promise<AsrRuntimeSelfTest> {
    if (isTauriRuntime()) {
      return tauriInvoke<AsrRuntimeSelfTest>("run_asr_runtime_self_test");
    }
    if (demoRuntimeStatus.state !== "installed" || !demoRuntimeStatus.variant) {
      throw new Error("CrispASR runtime is not installed");
    }
    const report = demoRuntimeSelfTest(demoRuntimeStatus.variant);
    demoRuntimeStatus = { ...demoRuntimeStatus, self_test: report };
    return report;
  },

  async requestMicrophonePermission(): Promise<PermissionActionResult> {
    if (isTauriRuntime()) {
      return tauriInvoke<PermissionActionResult>("request_microphone_permission");
    }
    demoMicGranted = true;
    return {
      kind: "microphone",
      status: "granted",
      reason: "granted",
      settings_kind: null,
    };
  },

  async requestAudioCapturePermission(): Promise<PermissionActionResult> {
    if (isTauriRuntime()) {
      return tauriInvoke<PermissionActionResult>("request_audio_capture_permission");
    }
    return {
      kind: "audio_capture",
      status: "prompted",
      reason: "prompted",
      settings_kind: "audio_capture",
    };
  },

  async requestScreenRecordingPermission(): Promise<PermissionActionResult> {
    if (isTauriRuntime()) {
      return tauriInvoke<PermissionActionResult>("request_screen_recording_permission");
    }
    return {
      kind: "screen_recording",
      status: "prompted",
      reason: "prompted",
      settings_kind: "screen_recording",
    };
  },

  async requestAccessibilityPermission(): Promise<PermissionActionResult> {
    if (isTauriRuntime()) {
      return tauriInvoke<PermissionActionResult>("request_accessibility_permission");
    }
    return {
      kind: "accessibility",
      status: "prompted",
      reason: "prompted",
      settings_kind: "accessibility",
    };
  },

  async openPrivacySettings(kind: PrivacySettingsKind): Promise<void> {
    if (isTauriRuntime()) {
      await tauriInvoke("open_privacy_settings", { kind });
    }
  },

  async detectZoomMeeting(): Promise<ZoomWindowStatus> {
    if (isTauriRuntime()) {
      return tauriInvoke<ZoomWindowStatus>("detect_zoom_meeting");
    }
    return {
      zoom_running: true,
      in_meeting: true,
      raw_window_title: activeMessages().demo.zoomRawTitle,
      suggested_title: activeMessages().demo.zoomSuggestedTitle,
      matched_course_id: COURSE_STS,
      matched_course_name: activeMessages().demo.courseSts,
      detection_method: "browser-demo",
      note: null,
      audio_capture_supported: true,
    };
  },

  async getTimetableSummary(): Promise<TimetableSummary> {
    if (isTauriRuntime()) {
      return tauriInvoke<TimetableSummary>("get_timetable_summary");
    }
    return { ...demoTimetableSummary };
  },

  async pickAndImportTimetable(): Promise<TimetableSummary | null> {
    if (isTauriRuntime()) {
      return tauriInvoke<TimetableSummary | null>("pick_and_import_timetable");
    }
    return null;
  },

  async importTimetableJson(json: string): Promise<TimetableSummary> {
    if (isTauriRuntime()) {
      return tauriInvoke<TimetableSummary>("import_timetable_json", { json });
    }
    const parsed = JSON.parse(json) as {
      app?: string;
      timetables?: {
        year?: number;
        name?: string;
        courses?: { title?: string; terms?: string[]; onlineUrl?: string }[];
      }[];
    };
    const first = parsed.timetables?.[0];
    const onlineCourses: TimetableOnlineCourse[] = (first?.courses ?? [])
      .filter((c): c is { title: string; terms?: string[]; onlineUrl: string } =>
        Boolean(c.title && c.onlineUrl && /^(https?|zoommtg):\/\//i.test(c.onlineUrl.trim()))
      )
      .map((c) => ({
        title: c.title.trim(),
        terms: Array.isArray(c.terms) ? c.terms : [],
        online_url: c.onlineUrl.trim(),
        schedule_label: "",
      }));
    demoTimetableSummary = {
      loaded: Boolean(first),
      source_app: parsed.app ?? null,
      timetable_name: first?.name ?? null,
      year: first?.year ?? null,
      course_count: first?.courses?.length ?? 0,
      active_term: null,
      current_match: null,
      next_match: null,
      online_courses: onlineCourses,
    };
    return { ...demoTimetableSummary };
  },

  async clearTimetable(): Promise<void> {
    if (isTauriRuntime()) {
      await tauriInvoke("clear_timetable");
      return;
    }
    demoTimetableSummary = { ...EMPTY_TIMETABLE_SUMMARY };
  },

  async vcRuntimeMissing(): Promise<boolean> {
    return isTauriRuntime() ? tauriInvoke<boolean>("vc_runtime_missing") : false;
  },

  async openVcRuntimeDownload(): Promise<void> {
    if (isTauriRuntime()) await tauriInvoke("open_vc_runtime_download");
  },

  async openTimetableUrl(url: string): Promise<void> {
    if (isTauriRuntime()) {
      await tauriInvoke("open_timetable_url", { url });
      return;
    }
    window.open(url, "_blank", "noopener,noreferrer");
  },

  async testZoomAutoJoin(url: string): Promise<void> {
    if (isTauriRuntime()) {
      await tauriInvoke("test_zoom_auto_join", { url });
      return;
    }
    window.open(url, "_blank", "noopener,noreferrer");
  },
};

const EMPTY_TIMETABLE_SUMMARY: TimetableSummary = {
  loaded: false,
  source_app: null,
  timetable_name: null,
  year: null,
  course_count: 0,
  active_term: null,
  current_match: null,
  next_match: null,
  online_courses: [],
};
let demoTimetableSummary: TimetableSummary = { ...EMPTY_TIMETABLE_SUMMARY };

const DEMO_CHAT_STORAGE_KEY = "lectra.demo.chatSessions.v1";

function readDemoChatSessions(): ChatSessionDetail[] {
  try {
    const raw = window.localStorage.getItem(DEMO_CHAT_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? (parsed as ChatSessionDetail[]) : [];
  } catch {
    return [];
  }
}

function writeDemoChatSessions(sessions: ChatSessionDetail[]): void {
  try {
    window.localStorage.setItem(DEMO_CHAT_STORAGE_KEY, JSON.stringify(sessions));
  } catch {
    // Ignore storage quota errors in demo mode
  }
}
