//! Tauri command layer. All business logic lives in `impl AppState` so it is unit-testable
//! without a Tauri runtime; each `#[tauri::command]` is a thin wrapper.
//!
//! Lock discipline (deadlock + crash isolation):
//! - order is always `recorder` -> `capture` -> `store`; live transcript updates also
//!   take `recorder` before `live`. The `worker` lock is never held
//!   together with `recorder`, and the store lock is released before any (potentially slow)
//!   worker call. The worker lock is taken per request only (never across non-worker work).
//! - the audio capture thread persists chunks by taking only the `store` lock, so a command
//!   that waits for a capture flush must not hold `store`.
//! - poisoned mutexes are recovered instead of propagating panics, so a failure in one
//!   command never bricks recording.
//!
//! Threading (Audit B3): every command that touches a lock, the disk, the worker or a native
//! dialog is `async` and runs its blocking body on `tauri::async_runtime::spawn_blocking`, so
//! the WebView/UI thread never waits on SQLite, file IO, the Python worker or a slow flush.

use crate::asr_runtime::{self, AsrRuntimeManager, RuntimeDetection, RuntimeSelfTest, RuntimeStatus};
use crate::audio_capture::{AudioLevelReport, CaptureHandle, CaptureSource, ChunkSink, PcmChunk};
use crate::audio_import::{self, ImportOptions, ImportResult};
use crate::crispasr_engine::{runtime_label, AsrModel, AudioInput, CrispAsrEngine};
use crate::exporter::{
    render_export, suggested_export_filename, write_export, ExportGuard, ExportOptions,
    ExportPreview, ExportWriteResult,
};
use crate::session_audio::{self, SessionAudio};
use crate::local_summary::extractive_summary;
use crate::model_manager::{
    self, EnvironmentPrecheck, HttpDownloader, ModelDownloader, ModelManager, ModelStatus, PrecheckInputs,
    SelfTestReport,
};
use crate::models::{
    AppSettings, AudioChunk, Course, DeleteMode, DeletionReport, ExecutionTarget, Job, JobKind,
    JobStatus, RecordingState, RevisionInfo, SearchHit, Segment, SessionMetadata,
    SessionMetadataPatch, SessionPolicy, SessionSource, Summary, TranscriptMode, TranscriptOrigin,
    TranscriptRevision,
};
use crate::recorder::RecordingController;
use crate::settings;
use crate::storage::LocalStore;
use crate::sync_outbox::{self, OutboxEntry};
use crate::worker_bridge::{SummaryTarget, WorkerBridge, WorkerConfig, WorkerHealth, WorkerStatus};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tauri::{AppHandle, Emitter, Manager, State};

/// Track id used for live microphone chunks.
pub const MIC_TRACK_ID: &str = "mic";
/// Track of Zoom remote audio captured through process loopback (kept separate from the mic).
pub const ZOOM_TRACK_ID: &str = "zoom";

pub struct AppState {
    pub(crate) chat_cancels: CancelMap,
    summary_cancels: CancelMap,
    asr_cancels: CancelMap,
    preview_cache: Mutex<Option<(String, ExportPreview, Vec<usize>)>>,
    /// Shared with the audio capture thread, which persists chunks while recording.
    pub store: Arc<Mutex<LocalStore>>,
    pub recorder: Mutex<RecordingController>,
    pub worker: Mutex<WorkerBridge>,
    /// Model catalog/downloads. Independent of `recorder`/`store` locks: a stuck or failed
    /// download can never block recording (SPEC-01 §4).
    pub models: Arc<ModelManager>,
    /// CrispASR executable install / self-test (DESIGN-crispasr §2). Own lock, like `models`.
    pub asr_runtime: Arc<AsrRuntimeManager>,
    /// Built-in LLM runtime (llama.cpp `llama-server`). Own locks.
    pub llm: Arc<crate::llm_runtime::LlmRuntime>,
    pub(crate) crispasr: CrispAsrEngine,
    /// Fixed app folder: runtimes, temporary files, `storage.json`, default models folder.
    pub(crate) app_dir: PathBuf,
    /// Live capture of the active recording (None when idle or capture disabled).
    pub capture: Mutex<Option<CaptureHandle>>,
    /// Own microphone on the separate `mic` track while recording Zoom audio
    /// (`AppSettings::microphone_enabled`, off by default; SPEC-01 §3.3).
    pub mic_capture: Mutex<Option<CaptureHandle>>,
    /// Why the separate microphone track could not start (the Zoom recording continues).
    mic_capture_error: Mutex<Option<String>>,
    /// Sessions with a `transcribe_session` in progress (duplicate-run guard).
    pub(crate) transcribing: Mutex<HashSet<String>>,
    pub(crate) live: Mutex<crate::live_recording::LiveTranscript>,
    pub(crate) live_inference: Mutex<()>,
    /// Playback files the `lectra-audio` URI scheme may serve, by session id. Only files
    /// prepared through `prepare_session_audio` are reachable from the WebView.
    pub(crate) playback: Mutex<HashMap<String, session_audio::PreparedAudio>>,
    /// Held from preparing a session until it is registered, and while cached files are removed.
    playback_cache: Mutex<()>,
}

/// Removes the session from the in-progress set when the transcription ends (any path).
struct TranscribeGuard<'a> {
    set: &'a Mutex<HashSet<String>>,
    session_id: String,
}

impl Drop for TranscribeGuard<'_> {
    fn drop(&mut self) {
        lock(self.set).remove(&self.session_id);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentEdit {
    pub segment_id: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryOutcome {
    pub summary: Summary,
    /// True when the worker/LLM was unavailable and the local extractive fallback was used.
    pub used_fallback: bool,
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudKeyStatus {
    pub provider: String,
    pub configured: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscribeOutcome {
    pub job: Job,
    pub revision: Option<TranscriptRevision>,
    pub set_as_current: bool,
    pub adapter: serde_json::Value,
    #[serde(default)]
    pub reused_existing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AsrCheckpoint {
    pub job_id: String,
    pub idempotency_key: String,
    pub total_units: usize,
    pub completed: std::collections::BTreeMap<usize, Vec<Segment>>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn err<E: std::fmt::Display>(e: E) -> String {
    crate::policy::redact_log_message(&e.to_string())
}

pub(crate) fn asr_job_key(
    session_id: &str,
    model_id: &str,
    quantization: &str,
    sha256: &str,
    language: &str,
    chunks: &[AudioChunk],
) -> String {
    let mut input = Sha256::new();
    for chunk in chunks {
        input.update(chunk.sha256.as_bytes());
        input.update(chunk.start_ms.to_le_bytes());
        input.update(chunk.end_ms.to_le_bytes());
    }
    format!("asr:{session_id}:{model_id}:{quantization}:{sha256}:{language}:{:x}", input.finalize())
}

const ASR_SLICE_MS: i64 = 30_000;

/// Split a PCM16 WAV into `slice_ms`-long WAV chunks so single-file imports report real
/// incremental progress and can be cancelled mid-way without touching the original file.
pub(crate) fn split_pcm16_wav_slices(
    wav_bytes: &[u8],
    base_start_ms: i64,
    slice_ms: i64,
) -> Option<Vec<(Vec<u8>, i64, i64)>> {
    if slice_ms <= 0 {
        return None;
    }
    let pcm = crate::audio_capture::parse_pcm_wav(wav_bytes)?;
    if pcm.bits_per_sample != 16 || pcm.sample_rate == 0 || pcm.channels == 0 {
        return None;
    }
    let frame_bytes = usize::from(pcm.channels) * 2;
    let total_frames = pcm.data.len() / frame_bytes;
    let slice_frames = ((pcm.sample_rate as u64) * (slice_ms as u64) / 1000) as usize;
    if slice_frames == 0 || total_frames <= slice_frames {
        return None;
    }
    let mut slices = Vec::new();
    let mut frame_offset = 0usize;
    while frame_offset < total_frames {
        let end_frame = (frame_offset + slice_frames).min(total_frames);
        let byte_start = frame_offset * frame_bytes;
        let byte_end = end_frame * frame_bytes;
        let mut samples = Vec::with_capacity((byte_end - byte_start) / 2);
        for chunk in pcm.data[byte_start..byte_end].chunks_exact(2) {
            samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        let encoded = crate::audio_capture::encode_wav_pcm16(&samples, pcm.sample_rate, pcm.channels);
        let start_ms = base_start_ms + ((frame_offset as i64) * 1000 / (pcm.sample_rate as i64));
        let dur_ms = ((end_frame - frame_offset) as i64) * 1000 / (pcm.sample_rate as i64);
        slices.push((encoded, start_ms, dur_ms.max(1)));
        frame_offset = end_frame;
    }
    Some(slices)
}

fn single_chunk_wav_slices(
    chunk: &AudioChunk,
    session_dir: &Path,
    scratch_dir: &Path,
) -> Option<Vec<(Vec<u8>, i64, i64)>> {
    let path = session_audio::chunk_file(session_dir, chunk).ok()?;
    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase();
    let wav_bytes = match extension.as_str() {
        "wav" | "wave" | "opus" => crate::opus_chunk::read_chunk(&path).ok()?,
        "mp3" | "flac" | "ogg" | "m4a" | "mp4" | "mov" | "aac" => {
            session_audio::convert_to_wav(&path, scratch_dir)?
        }
        _ => return None,
    };
    split_pcm16_wav_slices(&wav_bytes, chunk.start_ms, ASR_SLICE_MS)
}

fn asr_audio_input(
    chunk: &AudioChunk,
    session_dir: &Path,
    scratch_dir: &Path,
) -> Result<AudioInput<Box<dyn Read>>, String> {
    let path = session_audio::chunk_file(session_dir, chunk).map_err(err)?;
    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase();
    let duration_ms = chunk.end_ms - chunk.start_ms;
    let extension = match extension.as_str() {
        "wav" | "wave" => "wav",
        "mp3" => "mp3",
        "flac" => "flac",
        "ogg" => "ogg",
        "opus" | "m4a" | "mp4" | "mov" | "aac" => {
            let wav = if extension == "opus" {
                crate::opus_chunk::read_chunk(&path).map_err(err)?
            } else {
                session_audio::convert_to_wav(&path, scratch_dir)
                    .ok_or_else(|| format!("cannot convert .{extension} audio to WAV (afconvert / ffmpeg unavailable)"))?
            };
            return Ok(AudioInput { extension: "wav", bytes: wav.len() as u64, reader: Box::new(Cursor::new(wav)), duration_ms });
        }
        _ => return Err(format!("CrispASR cannot transcribe .{extension} audio on {}; use WAV, MP3, FLAC, or OGG", std::env::consts::OS)),
    };
    let audio = AudioInput::open(&path, extension, duration_ms)?;
    Ok(AudioInput { extension, bytes: audio.bytes, reader: Box::new(audio.reader), duration_ms })
}

impl AppState {
    pub fn new(store: LocalStore, worker: WorkerConfig) -> Self {
        Self::new_with_downloader(store, worker, Arc::new(HttpDownloader::default()))
    }

    /// Same as `new` with a custom model download transport (tests, mirrors).
    pub fn new_with_downloader(store: LocalStore, worker: WorkerConfig, downloader: Arc<dyn ModelDownloader>) -> Self {
        let app_dir = store.data_dir().to_path_buf();
        Self::with_app_dir(store, app_dir, worker, downloader)
    }

    /// `app_dir` holds runtimes, temporary files and the default models folder; the store (database
    /// and recordings) may live elsewhere (`storage_location`).
    pub fn with_app_dir(store: LocalStore, app_dir: PathBuf, mut worker: WorkerConfig, downloader: Arc<dyn ModelDownloader>) -> Self {
        let mut recorder = RecordingController::default();
        let loaded = settings::load_app_settings(&store).unwrap_or_default();
        recorder.set_auto_record(loaded.auto_record_enabled);
        recorder.set_reconnect_grace_ms(loaded.reconnect_grace_ms);
        let models_dir = settings::effective_models_dir(&app_dir, &loaded);
        let data_dir = app_dir.clone();
        // The worker discovers installed weights through LECTRA_MODELS_DIR.
        if !worker.env.iter().any(|(k, _)| k == "LECTRA_MODELS_DIR") {
            worker.env.push(("LECTRA_MODELS_DIR".into(), models_dir.to_string_lossy().into_owned()));
        }
        let crispasr = CrispAsrEngine::new(&data_dir);
        let models = ModelManager::new(models_dir, downloader.clone());
        Self {
            store: Arc::new(Mutex::new(store)),
            recorder: Mutex::new(recorder),
            chat_cancels: Default::default(),
            summary_cancels: Default::default(),
            asr_cancels: Default::default(),
            preview_cache: Default::default(),
            worker: Mutex::new(WorkerBridge::new(worker)),
            models,
            llm: crate::llm_runtime::LlmRuntime::new(data_dir.clone(), downloader.clone()),
            asr_runtime: AsrRuntimeManager::new(data_dir, downloader),
            crispasr,
            app_dir,
            capture: Mutex::new(None),
            live: Mutex::default(),
            live_inference: Mutex::default(),
            mic_capture: Mutex::new(None),
            mic_capture_error: Mutex::new(None),
            transcribing: Mutex::new(HashSet::new()),
            playback: Mutex::new(HashMap::new()),
            playback_cache: Mutex::default(),
        }
    }

    // ------------------------------------------------------------------ recording

    /// Start a session WITHOUT live audio capture (chunks arrive through
    /// `append_recording_chunk`). Used by headless tests and `capture_audio: false`.
    pub fn start_manual_recording(
        &self,
        title: &str,
        course_id: Option<String>,
        tags: Vec<String>,
    ) -> Result<SessionMetadata, String> {
        self.start_recording(title, course_id, tags, None)
    }

    /// Start a manual recording. With `capture = Some(source)` live audio is captured and
    /// persisted as 30 s 16 kHz mono WAV chunks. If capture cannot start (no input device,
    /// microphone permission denied) the half-created session is removed and a clear error is
    /// returned: the app never pretends to record without audio.
    pub fn start_recording(
        &self,
        title: &str,
        course_id: Option<String>,
        tags: Vec<String>,
        capture: Option<CaptureSource>,
    ) -> Result<SessionMetadata, String> {
        let settings = self.get_app_settings()?;
        let locale = settings.language.as_str();
        let mut rec = lock(&self.recorder);
        if *rec.state() != RecordingState::Idle {
            return Err(format!("cannot start: recorder is {:?}", rec.state()));
        }
        let (session_source, track_id) = match capture {
            Some(CaptureSource::ProcessLoopback { .. }) => (SessionSource::Zoom, ZOOM_TRACK_ID),
            _ => (SessionSource::Manual, MIC_TRACK_ID),
        };
        let session = lock(&self.store)
            .create_session(title, session_source, course_id, tags, RecordingState::Recording)
            .map_err(err)?;
        if let Some(source) = capture {
            let sink = self.chunk_sink(session.session_id.clone(), track_id);
            match CaptureHandle::start_localized(source, sink, locale) {
                Ok(handle) => *lock(&self.capture) = Some(handle),
                Err(e) => {
                    let _ = lock(&self.store).delete_session(&session.session_id, DeleteMode::Hard);
                    return Err(crate::messages::start_capture(locale, &err(e)));
                }
            }
            *lock(&self.mic_capture_error) = None;
            let mic_wanted = matches!(source, CaptureSource::ProcessLoopback { .. })
                && settings::load_app_settings(&lock(&self.store)).map(|s| s.microphone_enabled).unwrap_or(false);
            if mic_wanted {
                // The lecture audio matters most: a failing microphone never stops the Zoom track.
                let sink = self.chunk_sink(session.session_id.clone(), MIC_TRACK_ID);
                match CaptureHandle::start_localized(CaptureSource::DefaultInput, sink, locale) {
                    Ok(handle) => *lock(&self.mic_capture) = Some(handle),
                    Err(e) => {
                        *lock(&self.mic_capture_error) = Some(crate::messages::microphone_track(locale, &err(e)))
                    }
                }
            }
        }
        if let Err(e) = rec.start_manual(session.session_id.clone()) {
            if let Some(mut h) = lock(&self.capture).take() {
                let _ = h.stop();
            }
            if let Some(mut h) = lock(&self.mic_capture).take() {
                let _ = h.stop();
            }
            return Err(err(e));
        }
        Ok(session)
    }

    /// Persist captured chunks into the active session (runs on the capture thread).
    fn chunk_sink(&self, session_id: String, track_id: &'static str) -> ChunkSink {
        let store = Arc::clone(&self.store);
        Arc::new(move |c: PcmChunk| {
            // Compressed outside the store lock. If encoding ever fails the WAV is kept instead.
            let (mime, ext, bytes) = match crate::opus_chunk::encode(&c.wav_bytes) {
                Ok(opus) => ("audio/ogg", "opus", opus),
                Err(e) => {
                    eprintln!("{}", crate::policy::redact_log_message(&format!("keeping WAV chunk: {e}")));
                    ("audio/wav", "wav", c.wav_bytes)
                }
            };
            lock(&store)
                .persist_audio_chunk(
                    &session_id,
                    track_id,
                    c.start_ms,
                    c.end_ms,
                    c.sample_rate as i32,
                    c.channels as i32,
                    c.gap_before_ms,
                    mime,
                    ext,
                    &bytes,
                )
                .map(|_| ())
                .map_err(err)
        })
    }

    /// Feed samples into an active capture (synthetic source in tests; harmless otherwise).
    pub fn push_capture_samples(&self, interleaved: &[f32], sample_rate: u32, channels: u16) -> Result<(), String> {
        match lock(&self.capture).as_ref() {
            Some(c) => c.push_samples(interleaved, sample_rate, channels),
            None => Err("no live capture is running".into()),
        }
    }

    pub fn audio_level(&self) -> AudioLevelReport {
        let mut report = lock(&self.capture).as_ref().map(CaptureHandle::level).unwrap_or_default();
        if report.error.is_none() {
            report.error = lock(&self.mic_capture_error)
                .clone()
                .or_else(|| lock(&self.mic_capture).as_ref().and_then(|c| c.level().error));
        }
        report
    }

    fn active_session(rec: &RecordingController) -> Result<String, String> {
        rec.active_session_id()
            .map(str::to_string)
            .ok_or_else(|| "no active recording session".to_string())
    }

    /// recording -> paused. Buffered audio is flushed to disk first (never lost on pause).
    /// A flush failure is surfaced through `get_audio_level().error` and `stop_recording`.
    pub fn pause_recording(&self) -> Result<RecordingState, String> {
        let mut rec = lock(&self.recorder);
        let sid = Self::active_session(&rec)?;
        rec.pause().map_err(err)?;
        if let Some(c) = lock(&self.capture).as_ref() {
            let _ = c.pause(); // store lock is NOT held here (capture thread needs it)
        }
        if let Some(c) = lock(&self.mic_capture).as_ref() {
            let _ = c.pause();
        }
        let store = lock(&self.store);
        store.set_recording_state(&sid, RecordingState::Paused).map_err(err)?;
        Ok(rec.state().clone())
    }

    pub fn resume_recording(&self) -> Result<RecordingState, String> {
        let mut rec = lock(&self.recorder);
        let sid = Self::active_session(&rec)?;
        rec.resume().map_err(err)?;
        if let Some(c) = lock(&self.capture).as_ref() {
            c.resume()?;
        }
        if let Some(c) = lock(&self.mic_capture).as_ref() {
            c.resume()?;
        }
        let store = lock(&self.store);
        store.set_recording_state(&sid, RecordingState::Recording).map_err(err)?;
        Ok(rec.state().clone())
    }

    /// Persist one captured (or simulated) audio chunk for the active session.
    /// Rejected while paused so that a break is never silently recorded.
    #[allow(clippy::too_many_arguments)]
    pub fn append_recording_chunk(
        &self,
        track_id: &str,
        start_ms: i64,
        end_ms: i64,
        sample_rate: i32,
        channels: i32,
        gap_before_ms: i64,
        mime_type: &str,
        ext: &str,
        bytes: &[u8],
    ) -> Result<AudioChunk, String> {
        if end_ms < start_ms || start_ms < 0 {
            return Err("chunk interval must satisfy 0 <= start_ms <= end_ms".into());
        }
        let rec = lock(&self.recorder);
        if !rec.is_capturing() {
            return Err(format!("recorder is {:?}; chunk rejected", rec.state()));
        }
        let sid = Self::active_session(&rec)?;
        let store = lock(&self.store);
        store
            .persist_audio_chunk(&sid, track_id, start_ms, end_ms, sample_rate, channels, gap_before_ms, mime_type, ext, bytes)
            .map_err(err)
    }

    /// Stop: the live capture is flushed (the last partial chunk is ALWAYS persisted and
    /// `duration_ms` updated) before the session is finalized.
    pub fn stop_recording(&self) -> Result<RecordingState, String> {
        self.stop_recording_with_session_id().1
    }

    fn stop_recording_with_session_id(&self) -> (Option<String>, Result<RecordingState, String>) {
        let mut rec = lock(&self.recorder);
        let session_id = rec.active_session_id().map(str::to_string);
        (session_id, self.stop_recording_locked(&mut rec))
    }

    /// Stop an automatic recording only if it is still the session that requested the stop.
    pub(crate) fn stop_recording_for(&self, session_id: &str) -> Result<bool, String> {
        let mut rec = lock(&self.recorder);
        if rec.active_session_id() != Some(session_id) {
            return Ok(false);
        }
        self.stop_recording_locked(&mut rec)?;
        Ok(true)
    }

    fn stop_recording_locked(&self, rec: &mut RecordingController) -> Result<RecordingState, String> {
        let sid = rec.active_session_id().map(str::to_string);
        if !matches!(rec.state(), RecordingState::Recording | RecordingState::Paused) {
            return Err(format!("cannot stop: recorder is {:?}", rec.state()));
        }
        let capture_result = lock(&self.capture).take().map(|mut c| c.stop());
        // The microphone track is secondary: its failures are reported through audio_level.
        if let Some(mut c) = lock(&self.mic_capture).take() {
            let _ = c.stop();
        }
        rec.finalize().map_err(err)?;
        *lock(&self.live) = Default::default();
        if let Some(sid) = sid {
            let store = lock(&self.store);
            store.set_recording_state(&sid, RecordingState::Finalized).map_err(err)?;
        }
        match capture_result {
            Some(Err(e)) => Err(format!("recording stopped, but the final audio could not be saved: {}", err(e))),
            Some(Ok(stats)) if stats.last_error.is_some() => Err(format!(
                "recording stopped; some audio chunks could not be saved: {}",
                err(stats.last_error.unwrap_or_default())
            )),
            _ => Ok(rec.state().clone()),
        }
    }

    pub fn recording_state(&self) -> RecordingState {
        lock(&self.recorder).state().clone()
    }

    pub fn active_session_id(&self) -> Option<String> {
        lock(&self.recorder).active_session_id().map(str::to_string)
    }

    // ------------------------------------------------------------------ save locations

    pub fn storage_locations(&self) -> StorageLocations {
        let recordings_dir = lock(&self.store).data_dir().to_path_buf();
        let models_dir = self.models.models_dir().to_path_buf();
        StorageLocations {
            recordings_free_bytes: model_manager::free_disk_bytes(&recordings_dir),
            models_free_bytes: model_manager::free_disk_bytes(&models_dir),
            recordings_dir: recordings_dir.to_string_lossy().into_owned(),
            models_dir: models_dir.to_string_lossy().into_owned(),
        }
    }

    /// Moving is refused while anything could write into the locations.
    fn ensure_idle_for_move(&self, locale: &str) -> Result<(), String> {
        if *lock(&self.recorder).state() != RecordingState::Idle {
            return Err(crate::messages::stop_recording(locale).into());
        }
        if !lock(&self.transcribing).is_empty() {
            return Err(crate::messages::wait_transcription(locale).into());
        }
        if self.models.list().iter().any(|m| matches!(m.state, model_manager::ModelState::Downloading | model_manager::ModelState::Verifying)) {
            return Err(crate::messages::wait_downloads(locale).into());
        }
        Ok(())
    }

    /// Copy database + recordings + exports to `target` and switch on the next start.
    pub fn change_recordings_dir(&self, target: &str, locale: &str) -> Result<u64, String> {
        self.ensure_idle_for_move(locale)?;
        // Hold the store for the whole copy so nothing writes into the old database meanwhile.
        let store = lock(&self.store);
        crate::storage_location::move_recordings_localized(&self.app_dir, Path::new(target), || store.checkpoint().map_err(err), locale)
    }

    /// Copy the models folder to `target`, save it as the models location, switch on next start.
    pub fn change_models_dir(&self, target: &str, locale: &str) -> Result<u64, String> {
        self.ensure_idle_for_move(locale)?;
        let current = self.models.models_dir().to_path_buf();
        let target_path = Path::new(target);
        let copied = crate::storage_location::copy_models_localized(&current, target_path, locale)?;
        let mut s = self.get_app_settings()?;
        s.models_dir_override = Some(target.to_string());
        if let Err(e) = self.save_app_settings(&s) {
            let _ = std::fs::remove_dir_all(target_path);
            return Err(e);
        }
        crate::storage_location::queue_cleanup(&self.app_dir, crate::storage_location::LocationKind::Models, &current)?;
        Ok(copied)
    }

    pub fn list_courses(&self) -> Result<Vec<Course>, String> {
        lock(&self.store).list_courses().map_err(err)
    }

    pub fn import_audio_file(&self, path: &str, opts: &ImportOptions) -> Result<ImportResult, String> {
        self.import_audio_file_localized(path, opts, "ja")
    }

    pub fn import_audio_file_localized(
        &self,
        path: &str,
        opts: &ImportOptions,
        locale: &str,
    ) -> Result<ImportResult, String> {
        let store = lock(&self.store);
        audio_import::import_audio_file_localized(&store, std::path::Path::new(path), opts, locale)
            .map_err(err)
    }

    // ------------------------------------------------------------------ sessions

    pub fn update_session_policy(&self, session_id: &str, policy: SessionPolicy) -> Result<SessionMetadata, String> {
        let store = lock(&self.store);
        let session = store.update_session_policy(session_id, policy).map_err(err)?;
        // Revoking a permission stops queued transfers immediately.
        sync_outbox::cancel_disallowed_for_session(&store, session_id).map_err(err)?;
        Ok(session)
    }

    pub fn update_session_metadata(&self, session_id: &str, patch: &SessionMetadataPatch) -> Result<SessionMetadata, String> {
        lock(&self.store).update_session_metadata(session_id, patch).map_err(err)
    }

    /// Playable audio for a session (assembled WAV for recordings, original/converted file for
    /// imports). File IO happens without holding the store lock.
    pub fn read_session_audio(&self, session_id: &str) -> Result<SessionAudio, String> {
        let (chunks, session_dir, tmp_dir) = {
            let store = lock(&self.store);
            store.get_session(session_id).map_err(err)?;
            (
                store.list_audio_chunks(session_id).map_err(err)?,
                store.session_dir(session_id),
                store.data_dir().join("tmp"),
            )
        };
        session_audio::assemble(&chunks, &session_dir, &tmp_dir).map_err(err)
    }

    /// Prepare the playable audio of a session and register it for the
    /// `lectra-audio` URI scheme. Returns metadata + waveform peaks only; the audio bytes are
    /// streamed by range requests, so long lectures no longer travel through IPC as base64.
    pub fn prepare_session_audio(&self, session_id: &str) -> Result<session_audio::PreparedAudio, String> {
        let (chunks, session_dir, tmp_dir) = {
            let store = lock(&self.store);
            store.get_session(session_id).map_err(err)?;
            (
                store.list_audio_chunks(session_id).map_err(err)?,
                store.session_dir(session_id),
                store.data_dir().join("tmp"),
            )
        };
        let _cache = lock(&self.playback_cache);
        let prepared =
            session_audio::prepare_playback(&chunks, &session_dir, &self.playback_cache_dir(session_id), &tmp_dir)
                .map_err(err)?;
        lock(&self.playback).insert(session_id.to_string(), prepared.clone());
        Ok(prepared)
    }

    /// Free the disk space of the whole-recording WAVs cached by older versions.
    pub(crate) fn drop_redundant_playback_caches(&self) {
        let entries = std::fs::read_dir(self.app_dir.join("cache").join("playback"));
        for entry in entries.into_iter().flatten().flatten() {
            let Ok(session_id) = entry.file_name().into_string() else { continue };
            let (chunks, session_dir) = {
                let store = lock(&self.store);
                let Ok(chunks) = store.list_audio_chunks(&session_id) else { continue };
                (chunks, store.session_dir(&session_id))
            };
            // Checking the originals takes a while, so playback is not blocked until the removal.
            let Some(files) = session_audio::redundant_cache(&chunks, &session_dir, &entry.path()) else { continue };
            let _cache = lock(&self.playback_cache);
            // Not once this run has prepared the session: the old file may be playing.
            if !lock(&self.playback).contains_key(&session_id) {
                for file in files {
                    let _ = std::fs::remove_file(file);
                }
            }
        }
    }

    pub(crate) fn playback_cache_dir(&self, session_id: &str) -> PathBuf {
        self.app_dir.join("cache").join("playback").join(session_id)
    }

    pub(crate) fn asr_checkpoint_path(&self, job_id: &str) -> PathBuf {
        self.app_dir.join("cache").join("asr_checkpoints").join(format!("{job_id}.json"))
    }

    pub(crate) fn load_asr_checkpoint(
        &self,
        job_id: &str,
        idempotency_key: &str,
        total_units: usize,
    ) -> AsrCheckpoint {
        let path = self.asr_checkpoint_path(job_id);
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(cp) = serde_json::from_slice::<AsrCheckpoint>(&bytes) {
                if cp.job_id == job_id
                    && cp.idempotency_key == idempotency_key
                    && cp.total_units == total_units
                {
                    return cp;
                }
            }
        }
        AsrCheckpoint {
            job_id: job_id.to_string(),
            idempotency_key: idempotency_key.to_string(),
            total_units,
            completed: std::collections::BTreeMap::new(),
        }
    }

    pub(crate) fn save_asr_checkpoint(&self, cp: &AsrCheckpoint) {
        let path = self.asr_checkpoint_path(&cp.job_id);
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                eprintln!("[lectra] failed to create checkpoint dir: {e}");
                return;
            }
        }
        let Ok(bytes) = serde_json::to_vec(cp) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    pub(crate) fn remove_asr_checkpoint(&self, job_id: &str) {
        let path = self.asr_checkpoint_path(job_id);
        let _ = std::fs::remove_file(path);
    }

    /// The prepared playback audio for the URI scheme (None = not prepared / unknown session).
    pub(crate) fn playback_audio(&self, session_id: &str) -> Option<session_audio::PreparedAudio> {
        lock(&self.playback).get(session_id).map(|p| session_audio::PreparedAudio { waveform_peaks: None, ..p.clone() })
    }

    pub fn delete_session(&self, session_id: &str, mode: DeleteMode) -> Result<DeletionReport, String> {
        self.delete_session_localized(session_id, mode, "ja")
    }

    pub fn delete_session_localized(
        &self,
        session_id: &str,
        mode: DeleteMode,
        locale: &str,
    ) -> Result<DeletionReport, String> {
        let rec = lock(&self.recorder);
        if rec.active_session_id() == Some(session_id) {
            return Err("stop the recording before deleting this session".into());
        }
        let store = lock(&self.store);
        self.delete_locked_localized(&store, session_id, mode, locale)
    }

    fn delete_locked(&self, store: &LocalStore, session_id: &str, mode: DeleteMode) -> Result<DeletionReport, String> {
        self.delete_locked_localized(store, session_id, mode, "ja")
    }

    fn delete_locked_localized(
        &self,
        store: &LocalStore,
        session_id: &str,
        mode: DeleteMode,
        locale: &str,
    ) -> Result<DeletionReport, String> {
        let report = store.delete_session_localized(session_id, mode, locale).map_err(err)?;
        // The playback cache is derived data: drop it with the session.
        lock(&self.playback).remove(session_id);
        *lock(&self.preview_cache) = None;
        let path = self.playback_cache_dir(session_id);
        if path.try_exists().map_err(err)? {
            std::fs::remove_dir_all(path).map_err(err)?;
        }
        Ok(report)
    }

    // ------------------------------------------------------------------ transcripts

    pub fn save_manual_edit(
        &self,
        session_id: &str,
        base_revision_id: Option<&str>,
        edits: &[SegmentEdit],
    ) -> Result<TranscriptRevision, String> {
        let pairs: Vec<(String, String)> = edits.iter().map(|e| (e.segment_id.clone(), e.text.clone())).collect();
        lock(&self.store).save_manual_edit(session_id, base_revision_id, &pairs).map_err(err)
    }

    pub fn list_revisions(&self, session_id: &str) -> Result<Vec<RevisionInfo>, String> {
        lock(&self.store).list_revision_infos(session_id).map_err(err)
    }

    pub fn restore_transcript_revision(&self, session_id: &str, revision_id: &str) -> Result<(), String> {
        lock(&self.store).restore_revision(session_id, revision_id).map_err(err)
    }

    /// Transcribe every stored chunk with the local CrispASR server. Failures mark the job
    /// failed and keep the audio; they never affect the recorder.
    pub fn transcribe_session(
        &self,
        session_id: &str,
        model_id: &str,
        language: &str,
    ) -> Result<TranscribeOutcome, String> {
        self.transcribe_session_with_start(session_id, model_id, language, || {})
    }

    pub(crate) fn transcribe_session_with_start(
        &self,
        session_id: &str,
        model_id: &str,
        language: &str,
        on_started: impl FnOnce(),
    ) -> Result<TranscribeOutcome, String> {
        self.transcribe_session_with_hooks(session_id, model_id, language, on_started, || {})
    }

    pub(crate) fn transcribe_session_with_hooks(
        &self,
        session_id: &str,
        model_id: &str,
        language: &str,
        on_started: impl FnOnce(),
        on_progress: impl FnMut(),
    ) -> Result<TranscribeOutcome, String> {
        self.transcribe_session_with_options(session_id, model_id, language, false, on_started, on_progress)
    }

    pub(crate) fn transcribe_session_with_options(
        &self,
        session_id: &str,
        model_id: &str,
        language: &str,
        set_as_current_if_exists: bool,
        on_started: impl FnOnce(),
        mut on_progress: impl FnMut(),
    ) -> Result<TranscribeOutcome, String> {
        if !lock(&self.transcribing).insert(session_id.to_string()) {
            return Err("transcription is already running for this session".into());
        }
        let _guard = TranscribeGuard { set: &self.transcribing, session_id: session_id.to_string() };
        let cancel = CancelGuard::start(&self.asr_cancels, session_id)?;
        let model = self.models.status(model_id).and_then(|status| AsrModel::installed(&status));
        let (quantization, sha256) = model.as_ref()
            .map(|m| (m.quantization.as_str(), m.sha256.as_str()))
            .unwrap_or(("unavailable", ""));
        let (chunks, session_dir, job, imported) = {
            let store = lock(&self.store);
            let session = store.get_session(session_id).map_err(err)?;
            let chunks = store.list_audio_chunks(session_id).map_err(err)?;
            if chunks.is_empty() {
                return Err("session has no audio chunks".into());
            }
            let key = asr_job_key(session_id, model_id, quantization, sha256, language, &chunks);
            let job = store.enqueue_job(&key, session_id, JobKind::Asr, None, ExecutionTarget::Local)
                .map_err(err)?;
            if job.status == JobStatus::Succeeded {
                let revision_id = job.result_ref.as_deref().ok_or("completed ASR job has no result")?;
                let revision = store.get_transcript_revision(revision_id).map_err(err)?;
                let mut switched = false;
                if set_as_current_if_exists && session.current_revision_id.as_deref() != Some(revision_id) {
                    store.restore_revision(session_id, revision_id).map_err(err)?;
                    switched = true;
                }
                return Ok(TranscribeOutcome {
                    job,
                    revision: Some(revision),
                    set_as_current: switched,
                    adapter: serde_json::Value::Null,
                    reused_existing: true,
                });
            }
            let job = store.update_job_status(&job.job_id, JobStatus::Running, None, None).map_err(err)?;
            (chunks, store.session_dir(session_id), job, session.source == SessionSource::File)
        };
        on_started();

        let result = (|| -> Result<TranscribeOutcome, String> {
            cancel.check()?;
            let data_dir = self.data_dir();
            let runtime = asr_runtime::installed_runtime(&data_dir)?
                .ok_or("CrispASR runtime is not installed; install it before transcribing")?;
            let model = model?;
            if imported && chunks.len() != 1 {
                return Err("imported audio session must contain one original file".into());
            }
            let mut segments = Vec::new();
            // Next to a Zoom track, the microphone track is the user's own voice (SPEC-01 §4).
            let has_zoom_track = chunks.iter().any(|c| c.track_id == ZOOM_TRACK_ID);
            let single_slices = if chunks.len() == 1 {
                single_chunk_wav_slices(&chunks[0], &session_dir, &data_dir.join("tmp"))
            } else {
                None
            };
            if let Some(slices) = single_slices {
                let total = slices.len();
                let mut checkpoint = self.load_asr_checkpoint(&job.job_id, &job.idempotency_key, total);
                if !checkpoint.completed.is_empty() {
                    lock(&self.store)
                        .update_job_progress(&job.job_id, checkpoint.completed.len() as f64 / total as f64)
                        .map_err(err)?;
                    on_progress();
                }
                let is_self_mic = has_zoom_track && chunks[0].track_id == MIC_TRACK_ID;
                for (index, (wav, start_ms, duration_ms)) in slices.into_iter().enumerate() {
                    cancel.check()?;
                    if let Some(cached) = checkpoint.completed.get(&index) {
                        segments.extend(cached.iter().cloned());
                        continue;
                    }
                    let transcribe = || {
                        let audio = AudioInput {
                            extension: "wav",
                            bytes: wav.len() as u64,
                            reader: Cursor::new(wav.as_slice()),
                            duration_ms,
                        };
                        self.crispasr.transcribe(&runtime, &model, language, audio, start_ms)
                    };
                    let mut segs = transcribe().or_else(|first| {
                        cancel.check()?;
                        eprintln!("{}", crate::policy::redact_log_message(&format!("CrispASR slice {index} failed, retrying: {first}")));
                        transcribe()
                    })?;
                    cancel.check()?;
                    if is_self_mic {
                        for seg in &mut segs {
                            seg.speaker_kind = "self".into();
                        }
                    }
                    checkpoint.completed.insert(index, segs.clone());
                    self.save_asr_checkpoint(&checkpoint);
                    segments.extend(segs);
                    lock(&self.store)
                        .update_job_progress(&job.job_id, checkpoint.completed.len() as f64 / total as f64)
                        .map_err(err)?;
                    on_progress();
                }
            } else {
                let total = chunks.len();
                let mut checkpoint = self.load_asr_checkpoint(&job.job_id, &job.idempotency_key, total);
                if !checkpoint.completed.is_empty() {
                    lock(&self.store)
                        .update_job_progress(&job.job_id, checkpoint.completed.len() as f64 / total as f64)
                        .map_err(err)?;
                    on_progress();
                }
                for (index, chunk) in chunks.iter().enumerate() {
                    cancel.check()?;
                    if let Some(cached) = checkpoint.completed.get(&index) {
                        segments.extend(cached.iter().cloned());
                        continue;
                    }
                    let transcribe = || {
                        let audio = asr_audio_input(chunk, &session_dir, &data_dir.join("tmp"))?;
                        self.crispasr.transcribe(&runtime, &model, language, audio, chunk.start_ms)
                    };
                    // A failed request stops the server, so one retry runs on a fresh server and a
                    // transient hiccup does not discard every chunk transcribed so far.
                    let mut segs = transcribe().or_else(|first| {
                        cancel.check()?;
                        eprintln!("{}", crate::policy::redact_log_message(&format!("CrispASR chunk {index} failed, retrying: {first}")));
                        transcribe()
                    })?;
                    cancel.check()?;
                    if has_zoom_track && chunk.track_id == MIC_TRACK_ID {
                        for seg in &mut segs {
                            seg.speaker_kind = "self".into();
                        }
                    }
                    checkpoint.completed.insert(index, segs.clone());
                    self.save_asr_checkpoint(&checkpoint);
                    segments.extend(segs);
                    lock(&self.store)
                        .update_job_progress(&job.job_id, checkpoint.completed.len() as f64 / total as f64)
                        .map_err(err)?;
                    on_progress();
                }
            }
            segments.sort_by_key(|segment| segment.start_ms);
            let runtime = runtime_label(&runtime);
            let revision = TranscriptRevision {
                revision_id: uuid::Uuid::new_v4().to_string(),
                session_id: session_id.to_string(),
                parent_revision_id: None,
                created_at: chrono::Utc::now().to_rfc3339(),
                origin: TranscriptOrigin::Asr,
                model_id: Some(model_id.to_owned()),
                model_revision: Some(model.revision()),
                runtime: Some(runtime.clone()),
                transcript_mode: TranscriptMode::Verbatim,
                segments,
            };
            let store = lock(&self.store);
            let set_as_current =
                set_as_current_if_exists || store.get_session(session_id).map_err(err)?.current_revision_id.is_none();
            let job = store.finish_asr_job(&job.job_id, &revision, set_as_current).map_err(err)?;
            self.remove_asr_checkpoint(&job.job_id);
            let adapter = serde_json::json!({ "selected": model_id, "runtime": runtime });
            Ok(TranscribeOutcome {
                job,
                revision: Some(revision),
                set_as_current,
                adapter,
                reused_existing: false,
            })
        })();
        match result {
            Ok(outcome) => Ok(outcome),
            Err(reason) => {
                let is_cancelled = reason.eq_ignore_ascii_case("cancelled");
                let job = lock(&self.store)
                    .update_job_status(
                        &job.job_id,
                        if is_cancelled { JobStatus::Cancelled } else { JobStatus::Failed },
                        None,
                        if is_cancelled { None } else { Some(&reason) },
                    )
                    .map_err(err)?;
                Ok(TranscribeOutcome {
                    job,
                    revision: None,
                    set_as_current: false,
                    adapter: serde_json::Value::Null,
                    reused_existing: false,
                })
            }
        }
    }

    // ------------------------------------------------------------------ summaries

    /// The summarizer chosen in settings. When the user explicitly selects `"cloud"` in settings,
    /// cloud summarization is permitted without requiring a separate hidden per-session flag.
    fn summary_target(&self, settings: &AppSettings, _policy: &SessionPolicy) -> Result<SummaryTarget, String> {
        match settings.summary_engine.as_str() {
            "cloud" => {
                if settings.cloud_provider.is_none() {
                    return Err(crate::messages::provider_missing(&settings.language).to_string());
                }
                self.cloud_target(settings)
            }
            "none" => Err("Summary generation is disabled in Settings".into()),
            "builtin" => Ok(self.builtin_target(settings)),
            _ => Ok(SummaryTarget::extractive()),
        }
    }

    /// The configured built-in (llama.cpp) model. The server is started by `prepare_target`.
    pub(crate) fn builtin_target(&self, settings: &AppSettings) -> SummaryTarget {
        SummaryTarget {
            provider: SummaryTarget::BUILTIN.into(),
            model_id: Some(settings.llm_model_id.clone()),
            base_url: None,
            api_key: None,
            requests_per_minute: None,
        }
    }

    /// Make a local target reachable right before it is used: start the
    /// built-in `llama-server` with the selected GGUF (filling in its URL and key). The lease
    /// keeps the built-in server alive until the request finishes.
    pub(crate) fn prepare_target(
        &self,
        target: SummaryTarget,
    ) -> Result<(SummaryTarget, Option<crate::llm_runtime::LlmLease>), String> {
        let settings = self.get_app_settings()?;
        let locale = settings.language.as_str();
        match target.provider.as_str() {
            SummaryTarget::BUILTIN => {
                let model_id = target.model_id.clone().unwrap_or_default();
                let status = self.models.status(&model_id)?;
                let path = match (status.kind, status.install_method, status.state, status.local_path.as_deref()) {
                    (model_manager::ModelKind::Llm, model_manager::InstallMethod::DirectDownload, model_manager::ModelState::Installed, Some(path)) => PathBuf::from(path),
                    (model_manager::ModelKind::Llm, model_manager::InstallMethod::DirectDownload, _, _) => {
                        return Err(crate::messages::model_missing(locale, &status.display_name))
                    }
                    _ => return Err(crate::messages::invalid_model(locale, &model_id)),
                };
                if !self.llm.status().supported {
                    return Err(crate::messages::builtin_unsupported(locale).to_string());
                }
                let (endpoint, lease) = self.llm.ensure_server(&path)?;
                let target = SummaryTarget { base_url: Some(endpoint.base_url), api_key: Some(endpoint.api_key), ..target };
                Ok((target, Some(lease)))
            }
            _ => Ok((target, None)),
        }
    }

    /// The configured cloud API. Callers MUST first check that cloud use is permitted (`cloud` chosen
    /// in settings, or the session policy; Default Deny): this reads the API key.
    pub(crate) fn cloud_target(&self, settings: &AppSettings) -> Result<SummaryTarget, String> {
        let locale = settings.language.as_str();
        let provider = settings
            .cloud_provider
            .clone()
            .ok_or_else(|| crate::messages::provider_missing(locale).to_string())?;
        let model = settings
            .cloud_model_id
            .clone()
            .filter(|m| !m.trim().is_empty())
            .ok_or_else(|| crate::messages::model_id_missing(locale).to_string())?;
        let base_url = if provider == "custom" {
            let url = settings
                .cloud_base_url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .ok_or_else(|| crate::messages::endpoint_missing(locale).to_string())?;
            crate::settings::validate_cloud_base_url(url, false).map_err(err)?;
            Some(url.to_string())
        } else {
            None
        };
        let key = crate::secrets::get_api_key_localized(&provider, locale)?
            .ok_or_else(|| crate::messages::key_missing(locale, &provider))?;
        Ok(SummaryTarget {
            provider,
            model_id: Some(model),
            base_url,
            api_key: Some(key),
            requests_per_minute: crate::settings::cloud_requests_per_minute(settings),
        })
    }

    /// Summarize the current revision with the engine chosen in settings. When the LLM (built-in /
    /// cloud) fails, the built-in extractive summary is saved instead and reported as a fallback,
    /// so offline use never ends with nothing. Choosing `cloud` in settings is the permission to send.
    pub fn create_local_summary(&self, session_id: &str, template_id: &str, use_worker: bool) -> Result<SummaryOutcome, String> {
        self.create_summary(session_id, template_id, use_worker, None, &|_| {})
    }

    fn create_summary(
        &self,
        session_id: &str,
        template_id: &str,
        use_worker: bool,
        custom_prompt: Option<&str>,
        progress: &dyn Fn(&serde_json::Value),
    ) -> Result<SummaryOutcome, String> {
        let settings = self.get_app_settings()?;
        let locale = settings.language.as_str();
        let custom_prompt = if template_id == "custom" {
            Some(custom_prompt.map(str::trim).filter(|s| !s.is_empty())
                .ok_or_else(|| crate::messages::prompt_missing(locale).to_string())?)
        } else {
            None
        };
        let (revision, mut policy) = self.summary_input(session_id, None)?;
        let target = self.summary_target(&settings, &policy)?;
        if settings.summary_engine == "cloud" {
            policy.cloud_ai_allowed = true;
        }
        self.summarize_revision(&revision, template_id, use_worker, custom_prompt, &policy, &target, progress)
    }

    pub(crate) fn create_automatic_summary(
        &self,
        session_id: &str,
        revision_id: &str,
        template_id: &str,
    ) -> Result<SummaryOutcome, String> {
        let settings = self.get_app_settings()?;
        let (revision, mut policy) = self.summary_input(session_id, Some(revision_id))?;
        let target = self.summary_target(&settings, &policy)?;
        if settings.summary_engine == "cloud" {
            policy.cloud_ai_allowed = true;
        }
        self.summarize_revision(&revision, template_id, true, None, &policy, &target, &|_| {})
    }

    fn summary_input(
        &self,
        session_id: &str,
        revision_id: Option<&str>,
    ) -> Result<(TranscriptRevision, SessionPolicy), String> {
        let store = lock(&self.store);
        let session = store.get_session(session_id).map_err(err)?;
        let revision_id = revision_id.or(session.current_revision_id.as_deref())
            .ok_or_else(|| "session has no transcript to summarize".to_string())?;
        let revision = store.get_transcript_revision(revision_id).map_err(err)?;
        if revision.session_id != session_id {
            return Err("transcript does not belong to this session".into());
        }
        Ok((revision, session.policy))
    }

    fn summarize_revision(
        &self,
        revision: &TranscriptRevision,
        template_id: &str,
        use_worker: bool,
        custom_prompt: Option<&str>,
        policy: &SessionPolicy,
        target: &SummaryTarget,
        progress: &dyn Fn(&serde_json::Value),
    ) -> Result<SummaryOutcome, String> {
        let settings = self.get_app_settings()?;
        let locale = settings.language.as_str();
        if custom_prompt.is_some() && (target.provider == SummaryTarget::EXTRACTIVE || !use_worker) {
            return Err(crate::messages::instructions_unsupported(locale).into());
        }
        // Reject empty transcripts upfront so we never spin up an LLM or save a confusing
        // fallback error for silent recordings.
        let has_utterance = revision.segments.iter().any(|seg| {
            let text = seg
                .edited
                .as_deref()
                .or(seg.clean.as_deref())
                .unwrap_or(seg.verbatim.as_str());
            !text.trim().is_empty()
        });
        if !has_utterance {
            return Err(crate::messages::no_speech(locale).into());
        }
        let cancel = CancelGuard::start(&self.summary_cancels, &revision.session_id)?;
        let mut fallback_reason = None;
        let mut summary = None;
        if target.provider == SummaryTarget::EXTRACTIVE {
            // Chosen explicitly: the extractive summary is the result, not a fallback.
        } else if use_worker {
            progress(&serde_json::json!({
                "stage": "starting",
                "provider": target.provider,
                "model_id": target.model_id,
                "is_cloud": target.is_cloud(),
            }));
            let attempt = self.prepare_target(target.clone()).and_then(|(target, _lease)| {
                lock(&self.worker)
                    .summarize_with_progress(
                        revision,
                        template_id,
                        custom_prompt,
                        policy,
                        &target,
                        Some(&cancel.0),
                        &mut |data| progress(data),
                    )
                    .map_err(err)
            });
            cancel.check()?;
            match attempt {
                Ok(s) => {
                    let store = lock(&self.store);
                    match store.verify_summary_citations(&s) {
                        Ok(()) => summary = Some(s),
                        Err(e) => return Err(crate::messages::citation_failed(locale, &err(e))),
                    }
                }
                Err(e) => return Err(err(e)),
            }
        } else {
            fallback_reason = Some("worker not requested".into());
        }
        let used_fallback = summary.is_none() && fallback_reason.is_some();
        let summary = summary.unwrap_or_else(|| extractive_summary(revision, template_id));

        let store = lock(&self.store);
        store.verify_summary_citations(&summary).map_err(err)?;
        cancel.check()?;
        store.save_summary(&summary).map_err(err)?;
        Ok(SummaryOutcome { summary, used_fallback, fallback_reason: if used_fallback { fallback_reason } else { None } })
    }

    // ------------------------------------------------------------------ export

    fn render_for_session(store: &LocalStore, session_id: &str, options: &ExportOptions) -> Result<(SessionMetadata, ExportPreview), String> {
        let session = store.get_session(session_id).map_err(err)?;
        let rev = match session.current_revision_id.as_deref() {
            Some(rev_id) => Some(store.get_transcript_revision(rev_id).map_err(err)?),
            None => None,
        };
        let summaries = store.list_summaries(session_id).map_err(err)?;
        let preview = render_export(&session, rev.as_ref(), &summaries, options);
        Ok((session, preview))
    }

    pub fn preview_export(&self, session_id: &str, options: &ExportOptions) -> Result<ExportPreview, String> {
        let store = lock(&self.store);
        Ok(Self::render_for_session(&store, session_id, options)?.1)
    }

    /// Write the export using the exact same renderer as the preview. Existing files are never
    /// overwritten unless `allow_overwrite` is true (explicit user confirmation).
    pub fn write_export_file(
        &self,
        session_id: &str,
        options: &ExportOptions,
        dest_path: Option<&str>,
        allow_overwrite: bool,
    ) -> Result<ExportWriteResult, String> {
        let (session, preview, data_dir) = {
            let store = lock(&self.store);
            let (session, preview) = Self::render_for_session(&store, session_id, options)?;
            (session, preview, store.data_dir().to_path_buf())
        };
        let exports_dir = data_dir.join("exports");
        let dest = match dest_path {
            Some(p) if !p.trim().is_empty() => PathBuf::from(p),
            _ => exports_dir.join(suggested_export_filename(&session, options)),
        };
        // M4: the whole data dir (DB, recordings, models, settings) is protected; only
        // `<data_dir>/exports/` may receive exports.
        let guard = ExportGuard { protected_root: &data_dir, allowed_subdir: Some(&exports_dir) };
        write_export(&preview, &dest, allow_overwrite, Some(&guard)).map_err(err)
    }

    // ------------------------------------------------------------------ settings

    pub fn get_app_settings(&self) -> Result<AppSettings, String> {
        settings::load_app_settings(&lock(&self.store)).map_err(err)
    }

    pub fn save_app_settings(&self, new_settings: &AppSettings) -> Result<AppSettings, String> {
        let mut rec = lock(&self.recorder);
        let store = lock(&self.store);
        let saved = settings::save_app_settings(&store, new_settings).map_err(err)?;
        rec.set_auto_record(saved.auto_record_enabled);
        rec.set_reconnect_grace_ms(saved.reconnect_grace_ms);
        Ok(saved)
    }

    // ------------------------------------------------------------------ worker

    pub fn worker_status(&self) -> WorkerStatus {
        lock(&self.worker).status()
    }

    pub fn worker_health(&self) -> Result<WorkerHealth, String> {
        lock(&self.worker).health().map_err(err)
    }

    pub fn worker_reset(&self) -> WorkerStatus {
        let mut w = lock(&self.worker);
        w.reset();
        w.status()
    }

    // ------------------------------------------------------------------ onboarding / models

    fn data_dir(&self) -> PathBuf {
        self.app_dir.clone()
    }

    pub fn environment_precheck(&self) -> EnvironmentPrecheck {
        let zoom_sdk_available = lock(&self.recorder).sdk_available();
        let data_dir = self.data_dir();
        let worker = {
            let mut w = lock(&self.worker);
            w.call("health", serde_json::json!({})).map_err(err)
        };
        model_manager::run_environment_precheck(PrecheckInputs {
            data_dir: &data_dir,
            models: &self.models,
            worker,
            zoom_sdk_available,
        })
    }

    pub fn list_models(&self) -> Vec<ModelStatus> {
        self.models.list()
    }

    /// `quantization` = variant id from `ModelStatus::available_quantizations` (`None` = catalog
    /// default). Without `source_url` the pinned Hugging Face source is used.
    pub fn start_model_download(
        &self,
        model_id: &str,
        quantization: Option<&str>,
        source_url: Option<&str>,
        expected_sha256: Option<&str>,
    ) -> Result<ModelStatus, String> {
        let status = self.models.start_download(model_id, quantization, source_url, expected_sha256).map_err(err)?;
        // A built-in model is useless without llama.cpp: fetch the engine alongside it.
        if status.kind == model_manager::ModelKind::Llm
            && status.install_method == model_manager::InstallMethod::DirectDownload
        {
            let _ = self.llm.start_install();
        }
        Ok(status)
    }

    pub fn model_status(&self, model_id: &str) -> Result<ModelStatus, String> {
        self.models.status(model_id)
    }

    pub fn cancel_model_download(&self, model_id: &str) -> Result<ModelStatus, String> {
        self.models.cancel(model_id)
    }

    pub fn verify_model(&self, model_id: &str) -> Result<ModelStatus, String> {
        self.models.verify(model_id).map_err(err)
    }

    pub fn delete_model(&self, model_id: &str) -> Result<ModelStatus, String> {
        self.models.delete(model_id).map_err(err)
    }

    /// Short synthetic-audio self-test in `<data_dir>/tmp`; never creates or modifies sessions.
    pub fn run_model_self_test(&self, model_id: &str) -> Result<SelfTestReport, String> {
        let status = self.models.status(model_id)?;
        let mut report = model_manager::run_model_self_test(&status, &self.data_dir(), &self.crispasr);
        // Built-in LLM: load the GGUF in llama.cpp and generate a few tokens.
        if status.kind == model_manager::ModelKind::Llm
            && status.install_method == model_manager::InstallMethod::DirectDownload
            && report.weights_installed
        {
            report.reasons.retain(|r| !r.starts_with("no local runtime binding"));
            let started = std::time::Instant::now();
            let messages = serde_json::json!([{ "role": "user", "content": "Reply with only the word OK." }]);
            match self.builtin_chat(model_id, messages, 16, std::time::Duration::from_secs(60)) {
                Ok(text) if !text.trim().is_empty() => {
                    report.runtime_available = Some(true);
                    report.transcript_preview = Some(text.trim().chars().take(80).collect());
                    report.adapter = serde_json::json!({ "selected": model_id, "runtime": format!("llama.cpp {}", crate::llm_runtime::LLAMA_CPP_BUILD) });
                }
                Ok(_) => report.reasons.push("the model returned an empty answer".into()),
                Err(e) => {
                    report.runtime_available = Some(self.llm.status().state == asr_runtime::RuntimeInstallState::Installed);
                    report.reasons.push(crate::policy::redact_log_message(&e));
                }
            }
            report.passed = report.reasons.is_empty();
            report.duration_ms += started.elapsed().as_millis() as u64;
        }
        Ok(report)
    }

    // ------------------------------------------------------------------ CrispASR runtime

    pub fn detect_asr_runtime(&self) -> Result<RuntimeDetection, String> {
        asr_runtime::detect()
    }

    /// `variant` = `RuntimeVariant` id (`None` = the detected variant).
    pub fn start_asr_runtime_install(&self, variant: Option<&str>) -> Result<RuntimeStatus, String> {
        self.asr_runtime.start_install(variant).map_err(err)
    }

    pub fn asr_runtime_status(&self) -> RuntimeStatus {
        self.asr_runtime.status()
    }

    pub fn cancel_asr_runtime_install(&self) -> RuntimeStatus {
        self.asr_runtime.cancel()
    }

    pub fn run_asr_runtime_self_test(&self) -> Result<RuntimeSelfTest, String> {
        self.asr_runtime.self_test().map_err(err)
    }

    pub fn complete_onboarding(&self) -> Result<AppSettings, String> {
        settings::complete_onboarding(&lock(&self.store)).map_err(err)
    }
}

// ====================================================================== Tauri commands
//
// Every command that can block (locks, SQLite, disk, worker IPC, dialogs) is `async` and runs
// its body through `blocking`, i.e. on `tauri::async_runtime::spawn_blocking` (Audit B3).

/// Run `f(&AppState)` on the blocking thread pool, never on the UI thread.
pub(crate) async fn blocking<T, F>(app: AppHandle, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&AppState) -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        f(&state)
    })
    .await
    .map_err(|e| format!("background task failed: {}", e))?
}

#[tauri::command]
pub async fn list_sessions(app: AppHandle) -> Result<Vec<SessionMetadata>, String> {
    blocking(app, |s| lock(&s.store).list_sessions().map_err(err)).await
}

#[tauri::command]
pub async fn list_courses(app: AppHandle) -> Result<Vec<Course>, String> {
    blocking(app, |s| lock(&s.store).list_courses().map_err(err)).await
}

#[tauri::command]
pub async fn create_course(app: AppHandle, name: String, code: Option<String>, tags: Option<Vec<String>>) -> Result<Course, String> {
    blocking(app, move |s| lock(&s.store).create_course(&name, code.as_deref(), tags.unwrap_or_default()).map_err(err)).await
}

/// `capture_audio` defaults to `true`: the default input device is opened and live audio is
/// recorded. If no input device is available or microphone permission is denied, an error is
/// returned and no session is left behind. Pass `capture_audio: false` to create a session that
/// only receives chunks through `append_recording_chunk`.
///
/// `audio_source`: `"mic"` (default) or `"zoom"`. `"zoom"` records only the audio of the running
/// Zoom client (process loopback on Windows, Process Tap on macOS 14.2+, PulseAudio / PipeWire on
/// Linux; track `zoom`); it fails clearly if Zoom is not running. The microphone is never mixed into
/// that track.
#[tauri::command]
pub async fn start_manual_recording(
    app: AppHandle,
    title: String,
    course_id: Option<String>,
    tags: Option<Vec<String>>,
    capture_audio: Option<bool>,
    audio_source: Option<String>,
    locale: Option<String>,
) -> Result<SessionMetadata, String> {
    let locale = locale.unwrap_or_else(|| "ja".into());
    let capture = if capture_audio == Some(false) {
        None
    } else {
        match audio_source.as_deref().unwrap_or("mic") {
            "mic" => Some(CaptureSource::DefaultInput),
            "zoom" => Some(zoom_capture_source(&locale)?),
            other => return Err(format!("unknown audio source {:?} (expected \"mic\" or \"zoom\")", other)),
        }
    };
    blocking(app, move |s| s.start_recording(&title, course_id, tags.unwrap_or_default(), capture)).await
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) fn zoom_capture_source(locale: &str) -> Result<CaptureSource, String> {
    crate::zoom_window::find_zoom_pid()
        .map(|pid| CaptureSource::ProcessLoopback { pid })
        .ok_or_else(|| crate::messages::zoom_missing(locale).to_string())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub(crate) fn zoom_capture_source(locale: &str) -> Result<CaptureSource, String> {
    Err(crate::messages::zoom_unsupported(locale).to_string())
}

#[tauri::command]
pub async fn pause_recording(app: AppHandle) -> Result<RecordingState, String> {
    blocking(app, |s| s.pause_recording()).await
}

#[tauri::command]
pub async fn resume_recording(app: AppHandle) -> Result<RecordingState, String> {
    blocking(app, |s| s.resume_recording()).await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn append_recording_chunk(
    app: AppHandle,
    track_id: String,
    start_ms: i64,
    end_ms: i64,
    sample_rate: i32,
    channels: i32,
    gap_before_ms: Option<i64>,
    mime_type: Option<String>,
    ext: Option<String>,
    bytes: Vec<u8>,
) -> Result<AudioChunk, String> {
    blocking(app, move |s| {
        s.append_recording_chunk(
            &track_id,
            start_ms,
            end_ms,
            sample_rate,
            channels,
            gap_before_ms.unwrap_or(0),
            mime_type.as_deref().unwrap_or("audio/wav"),
            ext.as_deref().unwrap_or("wav"),
            &bytes,
        )
    })
    .await
}

#[tauri::command]
pub async fn stop_recording(app: AppHandle) -> Result<RecordingState, String> {
    let handle = app.clone();
    let (session_id, result) = blocking(app, |s| Ok(s.stop_recording_with_session_id())).await?;
    // Saved (also with some failed chunks): transcribe + summarize in the background. The run
    // itself checks that the session was finalized.
    if let Some(session_id) = session_id {
        crate::auto_process::spawn(handle, session_id);
    }
    result
}

#[tauri::command]
pub async fn get_recording_state(app: AppHandle) -> Result<RecordingState, String> {
    blocking(app, |s| Ok(s.recording_state())).await
}

#[tauri::command]
pub async fn get_active_recording_session_id(app: AppHandle) -> Result<Option<String>, String> {
    blocking(app, |s| Ok(s.active_session_id())).await
}

/// Live input level history for the meter (oldest first, dB-scaled RMS of 80 ms windows).
#[tauri::command]
pub async fn get_audio_level(app: AppHandle) -> Result<Vec<f32>, String> {
    blocking(app, |s| Ok(s.audio_level().history)).await
}

/// Full meter report (level, history, paused, device name, capture error).
#[tauri::command]
pub async fn get_audio_level_report(app: AppHandle) -> Result<AudioLevelReport, String> {
    blocking(app, |s| Ok(s.audio_level())).await
}

/// Base64 of a playable WAV for the session: recorded chunks are concatenated into one 16 kHz
/// mono PCM WAV (gaps filled with silence so transcript timestamps line up); imported files
/// are converted to WAV with `afconvert` (macOS) or `ffmpeg` when possible, otherwise returned as-is.
/// The UI plays through `prepare_session_audio` instead.
#[tauri::command]
pub async fn read_session_audio_wav(app: AppHandle, session_id: String) -> Result<String, String> {
    blocking(app, move |s| {
        let audio = s.read_session_audio(&session_id)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(&audio.bytes))
    })
    .await
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionAudioPayload {
    pub mime_type: String,
    pub base64: String,
    pub bytes: usize,
    pub duration_ms: Option<i64>,
    pub converted: bool,
    pub waveform_peaks: Option<Vec<f32>>,
}

/// Same as `read_session_audio_wav` but also reports the real MIME type.
#[tauri::command]
pub async fn read_session_audio(app: AppHandle, session_id: String) -> Result<SessionAudioPayload, String> {
    blocking(app, move |s| {
        let audio = s.read_session_audio(&session_id)?;
        Ok(SessionAudioPayload {
            mime_type: audio.mime_type.clone(),
            bytes: audio.bytes.len(),
            duration_ms: audio.duration_ms,
            converted: audio.converted,
            waveform_peaks: audio.waveform_peaks(),
            base64: base64::engine::general_purpose::STANDARD.encode(&audio.bytes),
        })
    })
    .await
}

#[tauri::command]
pub async fn prepare_session_audio(app: AppHandle, session_id: String) -> Result<session_audio::PreparedAudio, String> {
    blocking(app, move |s| s.prepare_session_audio(&session_id)).await
}

/// `lectra-audio://localhost/<session_id>` (Windows: `http://lectra-audio.localhost/<id>`):
/// serves the playback file prepared by `prepare_session_audio`, honouring `Range` so the
/// media element can seek in a long lecture without loading it whole.
pub fn serve_playback(state: &AppState, request: &tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    use tauri::http::{header, Response, StatusCode};
    let respond = |status: StatusCode| Response::builder().status(status).header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*").body(Vec::new()).unwrap_or_default();
    let raw = request.uri().path().trim_start_matches('/');
    let session_id = percent_decode(raw);
    let Some(audio) = state.playback_audio(&session_id) else {
        return respond(StatusCode::NOT_FOUND);
    };
    let (path, mime) = (audio.path, audio.mime_type);
    let len = match &audio.timeline {
        Some(timeline) => timeline.len(),
        None => match std::fs::metadata(&path) {
            Ok(m) => m.len(),
            Err(_) => return respond(StatusCode::NOT_FOUND),
        },
    };
    let read = |start: u64, end: u64| match &audio.timeline {
        Some(timeline) => Ok(timeline.read(start, end)),
        None => session_audio::read_range(&path, start, end),
    };
    let builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "no-store");
    let range = request.headers().get(header::RANGE).and_then(|v| v.to_str().ok());
    let result = match range {
        Some(r) => match session_audio::parse_range(r, len) {
            Some((start, end)) => read(start, end).map(|body| {
                builder
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                    .header(header::CONTENT_LENGTH, body.len())
                    .body(body)
            }),
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                    .body(Vec::new())
                    .unwrap_or_default()
            }
        },
        None => read(0, len.saturating_sub(1)).map(|body| builder.status(StatusCode::OK).header(header::CONTENT_LENGTH, body.len()).body(body)),
    };
    match result {
        Ok(Ok(resp)) => resp,
        _ => respond(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[tauri::command]
pub async fn import_audio_file(
    app: AppHandle,
    path: String,
    options: Option<ImportOptions>,
    locale: Option<String>,
) -> Result<ImportResult, String> {
    let handle = app.clone();
    let locale = locale.unwrap_or_else(|| "ja".into());
    let result = blocking(app, move |s| {
        s.import_audio_file_localized(&path, &options.unwrap_or_default(), &locale)
    })
    .await?;
    crate::auto_process::spawn(handle, result.session.session_id.clone());
    Ok(result)
}

#[tauri::command]
pub async fn update_session_policy(app: AppHandle, session_id: String, policy: SessionPolicy) -> Result<SessionMetadata, String> {
    blocking(app, move |s| s.update_session_policy(&session_id, policy)).await
}

#[tauri::command]
pub async fn update_session_metadata(app: AppHandle, session_id: String, patch: SessionMetadataPatch) -> Result<SessionMetadata, String> {
    blocking(app, move |s| s.update_session_metadata(&session_id, &patch)).await
}

#[tauri::command]
pub async fn delete_session(
    app: AppHandle,
    session_id: String,
    mode: DeleteMode,
    locale: Option<String>,
) -> Result<DeletionReport, String> {
    let locale = locale.unwrap_or_else(|| "ja".into());
    blocking(app, move |s| s.delete_session_localized(&session_id, mode, &locale)).await
}

#[tauri::command]
pub async fn get_transcript_revision(app: AppHandle, revision_id: String) -> Result<TranscriptRevision, String> {
    blocking(app, move |s| lock(&s.store).get_transcript_revision(&revision_id).map_err(err)).await
}

#[tauri::command]
pub async fn list_revisions(app: AppHandle, session_id: String) -> Result<Vec<RevisionInfo>, String> {
    blocking(app, move |s| s.list_revisions(&session_id)).await
}

#[tauri::command]
pub async fn save_manual_edit(app: AppHandle, session_id: String, base_revision_id: Option<String>, edits: Vec<SegmentEdit>) -> Result<TranscriptRevision, String> {
    blocking(app, move |s| s.save_manual_edit(&session_id, base_revision_id.as_deref(), &edits)).await
}

#[tauri::command]
pub async fn restore_transcript_revision(app: AppHandle, session_id: String, revision_id: String) -> Result<(), String> {
    blocking(app, move |s| s.restore_transcript_revision(&session_id, &revision_id)).await
}

#[tauri::command]
pub async fn transcribe_session(app: AppHandle, session_id: String, model_id: Option<String>, language: Option<String>) -> Result<TranscribeOutcome, String> {
    let handle = app.clone();
    blocking(app, move |s| {
        let model_id = match model_id {
            Some(model_id) => model_id,
            None => s.get_app_settings()?.asr_model_id,
        };
        let notify = || {
            let _ = handle.emit(
                crate::auto_process::EVENT,
                crate::auto_process::ProcessingEvent { session_id: session_id.clone() },
            );
        };
        let notify_progress = || {
            let _ = handle.emit(
                crate::auto_process::JOB_PROGRESS_EVENT,
                crate::auto_process::ProcessingEvent { session_id: session_id.clone() },
            );
        };
        let result = s.transcribe_session_with_options(
            &session_id,
            &model_id,
            language.as_deref().unwrap_or("auto"),
            true,
            &notify,
            &notify_progress,
        );
        notify();
        result
    })
    .await
}

#[tauri::command]
pub async fn list_summaries(app: AppHandle, session_id: String) -> Result<Vec<Summary>, String> {
    blocking(app, move |s| lock(&s.store).list_summaries(&session_id).map_err(err)).await
}

/// Delete a summary (derived data only; transcripts and audio stay untouched).
#[tauri::command]
pub async fn delete_summary(app: AppHandle, session_id: String, summary_id: String) -> Result<(), String> {
    blocking(app, move |s| lock(&s.store).delete_summary(&session_id, &summary_id).map_err(err)).await
}

#[tauri::command]
pub async fn create_local_summary(
    app: AppHandle,
    session_id: String,
    template_id: Option<String>,
    use_worker: Option<bool>,
    custom_prompt: Option<String>,
) -> Result<SummaryOutcome, String> {
    let handle = app.clone();
    blocking(app, move |s| {
        let template_id = template_id.as_deref().unwrap_or("lecture_summary");
        let notify = || {
            let _ = handle.emit(
                crate::auto_process::EVENT,
                crate::auto_process::ProcessingEvent { session_id: session_id.clone() },
            );
        };
        let notify_progress = || {
            let _ = handle.emit(
                crate::auto_process::JOB_PROGRESS_EVENT,
                crate::auto_process::ProcessingEvent { session_id: session_id.clone() },
            );
        };
        let tracked_job_id = {
            let store = lock(&s.store);
            if let Ok(session) = store.get_session(&session_id) {
                let key = format!("manual-summary:{session_id}:{template_id}:{}", uuid::Uuid::new_v4());
                store
                    .enqueue_job(
                        &key,
                        &session_id,
                        JobKind::Summarize,
                        session.current_revision_id,
                        ExecutionTarget::Local,
                    )
                    .ok()
                    .and_then(|job| {
                        store
                            .update_job_status(&job.job_id, JobStatus::Running, None, None)
                            .ok()
                            .map(|j| j.job_id)
                    })
            } else {
                None
            }
        };
        if tracked_job_id.is_some() {
            notify();
        }
        // Live generation progress for the session screen (stage, streamed text, thinking).
        let emit = |data: &serde_json::Value| {
            let _ = handle.emit(
                "summary-progress",
                serde_json::json!({ "session_id": session_id, "template_id": template_id, "data": data }),
            );
            if let Some(ref job_id) = tracked_job_id {
                if let (Some(part), Some(total)) = (data["part"].as_f64(), data["total"].as_f64()) {
                    if total > 0.0 {
                        let frac = (part / total).clamp(0.0, 1.0);
                        let _ = lock(&s.store).update_job_progress(job_id, frac);
                        notify_progress();
                    }
                }
            }
        };
        let result = s.create_summary(&session_id, template_id, use_worker.unwrap_or(true), custom_prompt.as_deref(), &emit);
        if let Some(ref job_id) = tracked_job_id {
            let store = lock(&s.store);
            match &result {
                Ok(o) => {
                    let status = if o.used_fallback || o.fallback_reason.is_some() {
                        JobStatus::Failed
                    } else {
                        JobStatus::Succeeded
                    };
                    let _ = store.update_job_status(
                        job_id,
                        status,
                        Some(&o.summary.summary_id),
                        o.fallback_reason
                            .as_deref()
                            .map(|r| format!("fallback (extractive): {r}"))
                            .as_deref(),
                    );
                }
                Err(e) => {
                    let is_cancelled = e.to_lowercase().contains("cancel");
                    let _ = store.update_job_status(
                        job_id,
                        if is_cancelled { JobStatus::Cancelled } else { JobStatus::Failed },
                        None,
                        if is_cancelled { None } else { Some(e.as_str()) },
                    );
                }
            }
            drop(store);
            notify();
        }
        result
    })
    .await
}

/// Fixed help pages the UI may open in the browser. Only these ids are accepted, so the UI cannot
/// be used to open arbitrary URLs.
pub(crate) fn help_link_url(id: &str) -> Option<&'static str> {
    Some(match id {
        "openai_keys" => "https://platform.openai.com/api-keys",
        "anthropic_keys" => "https://console.anthropic.com/settings/keys",
        "gemini_keys" => "https://aistudio.google.com/apikey",
        "openrouter_keys" => "https://openrouter.ai/settings/keys",
        "cerebras_keys" => "https://cloud.cerebras.ai/",
        _ => return None,
    })
}

#[tauri::command]
pub fn open_help_link(id: String) -> Result<(), String> {
    let url = help_link_url(&id).ok_or_else(|| format!("unknown help link: {id}"))?;
    #[cfg(windows)]
    let mut cmd = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("/usr/bin/open");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut cmd = std::process::Command::new(crate::model_manager::system_tool("xdg-open"));
    // explorer.exe exits non-zero even on success, so only a failed spawn is an error. The
    // short-lived opener is reaped in the background so no zombie process is left behind.
    let mut child = cmd
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(err)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[tauri::command]
pub async fn get_llm_runtime_status(app: AppHandle) -> Result<crate::llm_runtime::LlmRuntimeStatus, String> {
    blocking(app, |s| Ok(s.llm.status())).await
}

/// Download, verify and install the pinned llama.cpp build for this machine (user-initiated).
#[tauri::command]
pub async fn start_llm_runtime_install(app: AppHandle) -> Result<crate::llm_runtime::LlmRuntimeStatus, String> {
    blocking(app, |s| {
        s.llm.start_install_localized(&s.get_app_settings()?.language)
    })
    .await
}

#[tauri::command]
pub async fn cancel_llm_runtime_install(app: AppHandle) -> Result<crate::llm_runtime::LlmRuntimeStatus, String> {
    blocking(app, |s| Ok(s.llm.cancel())).await
}

#[tauri::command]
pub async fn list_cloud_api_keys() -> Result<Vec<CloudKeyStatus>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        crate::settings::CLOUD_PROVIDERS
            .iter()
            .map(|p| CloudKeyStatus { provider: (*p).into(), configured: crate::secrets::has_api_key(p) })
            .collect()
    })
    .await
    .map_err(err)
}

#[tauri::command]
pub async fn set_cloud_api_key(provider: String, key: String, locale: Option<String>) -> Result<(), String> {
    let locale = locale.unwrap_or_else(|| "ja".into());
    tauri::async_runtime::spawn_blocking(move || crate::secrets::set_api_key_localized(&provider, &key, &locale)).await.map_err(err)?
}

#[tauri::command]
pub async fn delete_cloud_api_key(provider: String, locale: Option<String>) -> Result<(), String> {
    let locale = locale.unwrap_or_else(|| "ja".into());
    tauri::async_runtime::spawn_blocking(move || crate::secrets::delete_api_key_localized(&provider, &locale)).await.map_err(err)?
}

#[tauri::command]
pub async fn search_fulltext(app: AppHandle, query: String, limit: Option<usize>) -> Result<Vec<SearchHit>, String> {
    blocking(app, move |s| lock(&s.store).search_fulltext(&query, limit.unwrap_or(20).min(500)).map_err(err)).await
}

#[tauri::command]
pub async fn list_jobs(app: AppHandle) -> Result<Vec<Job>, String> {
    blocking(app, |s| lock(&s.store).list_jobs().map_err(err)).await
}

#[tauri::command]
pub async fn delete_job(app: AppHandle, job_id: String) -> Result<bool, String> {
    blocking(app, move |s| {
        s.remove_asr_checkpoint(&job_id);
        lock(&s.store).delete_job(&job_id).map_err(err)
    })
    .await
}

#[tauri::command]
pub async fn clear_finished_jobs(app: AppHandle) -> Result<u64, String> {
    blocking(app, |s| lock(&s.store).clear_finished_jobs().map_err(err)).await
}

#[tauri::command]
pub async fn enqueue_local_job(app: AppHandle, idempotency_key: String, session_id: String, kind: JobKind, input_revision_id: Option<String>) -> Result<Job, String> {
    blocking(app, move |s| {
        lock(&s.store)
            .enqueue_job(&idempotency_key, &session_id, kind, input_revision_id, ExecutionTarget::Local)
            .map_err(err)
    })
    .await
}

#[tauri::command]
pub async fn preview_export(app: AppHandle, session_id: String, options: ExportOptions) -> Result<ExportPreview, String> {
    blocking(app, move |s| s.preview_export(&session_id, &options)).await
}

#[tauri::command]
pub async fn write_export_file(app: AppHandle, session_id: String, options: ExportOptions, dest_path: Option<String>, allow_overwrite: Option<bool>) -> Result<ExportWriteResult, String> {
    blocking(app, move |s| s.write_export_file(&session_id, &options, dest_path.as_deref(), allow_overwrite.unwrap_or(false))).await
}

#[tauri::command]
pub async fn get_app_settings(app: AppHandle) -> Result<AppSettings, String> {
    blocking(app, |s| s.get_app_settings()).await
}

#[tauri::command]
pub async fn save_app_settings(app: AppHandle, settings: AppSettings) -> Result<AppSettings, String> {
    blocking(app, move |s| s.save_app_settings(&settings)).await
}

#[tauri::command]
pub async fn list_sync_outbox(app: AppHandle, session_id: Option<String>) -> Result<Vec<OutboxEntry>, String> {
    blocking(app, move |s| sync_outbox::list_entries(&lock(&s.store), session_id.as_deref()).map_err(err)).await
}

#[tauri::command]
pub async fn resolve_sync_conflict(app: AppHandle, outbox_id: String, resolution: sync_outbox::ConflictResolution) -> Result<OutboxEntry, String> {
    blocking(app, move |s| sync_outbox::resolve_conflict(&lock(&s.store), &outbox_id, resolution).map_err(err)).await
}

#[tauri::command]
pub async fn switch_sync_owner(app: AppHandle, binding_id: String, owner: sync_outbox::SyncOwner) -> Result<sync_outbox::OwnerSwitchReport, String> {
    blocking(app, move |s| sync_outbox::switch_sync_owner(&lock(&s.store), &binding_id, owner).map_err(err)).await
}

#[tauri::command]
pub fn evaluate_server_capabilities(capabilities: sync_outbox::ServerCapabilities, requested_features: Vec<String>) -> sync_outbox::CapabilityCheck {
    let refs: Vec<&str> = requested_features.iter().map(String::as_str).collect();
    sync_outbox::evaluate_capabilities(&capabilities, &refs)
}

#[tauri::command]
pub async fn worker_status(app: AppHandle) -> Result<WorkerStatus, String> {
    blocking(app, |s| Ok(s.worker_status())).await
}

#[tauri::command]
pub async fn worker_health(app: AppHandle) -> Result<WorkerHealth, String> {
    blocking(app, |s| s.worker_health()).await
}

#[tauri::command]
pub async fn worker_reset(app: AppHandle) -> Result<WorkerStatus, String> {
    blocking(app, |s| Ok(s.worker_reset())).await
}

// ---------------------------------------------------------------- onboarding / model manager

#[tauri::command]
pub async fn get_environment_precheck(app: AppHandle) -> Result<EnvironmentPrecheck, String> {
    blocking(app, |s| Ok(s.environment_precheck())).await
}

#[tauri::command]
pub async fn list_models(app: AppHandle) -> Result<Vec<ModelStatus>, String> {
    blocking(app, |s| Ok(s.list_models())).await
}

#[tauri::command]
pub async fn start_model_download(
    app: AppHandle,
    model_id: String,
    quantization: Option<String>,
    source_url: Option<String>,
    expected_sha256: Option<String>,
) -> Result<ModelStatus, String> {
    blocking(app, move |s| {
        s.start_model_download(&model_id, quantization.as_deref(), source_url.as_deref(), expected_sha256.as_deref())
    })
    .await
}

#[tauri::command]
pub fn get_model_download_status(state: State<'_, AppState>, model_id: String) -> Result<ModelStatus, String> {
    // Only touches the model manager's own short-lived lock (polled frequently).
    state.model_status(&model_id)
}

#[tauri::command]
pub async fn cancel_model_download(app: AppHandle, model_id: String) -> Result<ModelStatus, String> {
    blocking(app, move |s| s.cancel_model_download(&model_id)).await
}

#[tauri::command]
pub async fn verify_model(app: AppHandle, model_id: String) -> Result<ModelStatus, String> {
    blocking(app, move |s| s.verify_model(&model_id)).await
}

#[tauri::command]
pub async fn delete_model(app: AppHandle, model_id: String) -> Result<ModelStatus, String> {
    blocking(app, move |s| s.delete_model(&model_id)).await
}

#[tauri::command]
pub async fn run_model_self_test(app: AppHandle, model_id: String) -> Result<SelfTestReport, String> {
    blocking(app, move |s| s.run_model_self_test(&model_id)).await
}

// ---------------------------------------------------------------- CrispASR runtime

#[tauri::command]
pub async fn detect_asr_runtime(app: AppHandle) -> Result<RuntimeDetection, String> {
    // Runs nvidia-smi / sysctl: off the UI thread.
    blocking(app, |s| s.detect_asr_runtime()).await
}

#[tauri::command]
pub async fn start_asr_runtime_install(app: AppHandle, variant: Option<String>) -> Result<RuntimeStatus, String> {
    blocking(app, move |s| s.start_asr_runtime_install(variant.as_deref())).await
}

#[tauri::command]
pub fn get_asr_runtime_status(state: State<'_, AppState>) -> RuntimeStatus {
    // Only touches the runtime manager's own short-lived lock (polled frequently).
    state.asr_runtime_status()
}

#[tauri::command]
pub async fn cancel_asr_runtime_install(app: AppHandle) -> Result<RuntimeStatus, String> {
    blocking(app, |s| Ok(s.cancel_asr_runtime_install())).await
}

#[tauri::command]
pub async fn run_asr_runtime_self_test(app: AppHandle) -> Result<RuntimeSelfTest, String> {
    blocking(app, |s| s.run_asr_runtime_self_test()).await
}

#[tauri::command]
pub async fn complete_onboarding(app: AppHandle) -> Result<AppSettings, String> {
    blocking(app, |s| s.complete_onboarding()).await
}

// ---------------------------------------------------------------- native file dialogs (rfd)

/// Native dialog to open an audio or video file. `None` when the user cancels.
#[tauri::command]
pub async fn pick_audio_file() -> Result<Option<String>, String> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("音声・動画ファイルを選択 / Choose an audio or video file")
        .add_filter("Audio / Video (wav, flac, mp3, ogg, m4a, aac, mp4, mov)", &["wav", "wave", "flac", "mp3", "ogg", "m4a", "aac", "mp4", "mov"])
        .pick_file()
        .await;
    Ok(picked.map(|f| f.path().to_string_lossy().into_owned()))
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageLocations {
    pub recordings_dir: String,
    pub models_dir: String,
    pub recordings_free_bytes: Option<u64>,
    pub models_free_bytes: Option<u64>,
}

#[tauri::command]
pub async fn get_storage_locations(app: AppHandle) -> Result<StorageLocations, String> {
    blocking(app, |s| Ok(s.storage_locations())).await
}

/// Native folder picker. `None` when cancelled.
#[tauri::command]
pub async fn pick_folder(title: String) -> Result<Option<String>, String> {
    let picked = rfd::AsyncFileDialog::new().set_title(&title).pick_folder().await;
    Ok(picked.map(|f| f.path().to_string_lossy().into_owned()))
}

/// `kind`: `"recordings"` | `"models"`. Copies the data, then restarts the app to switch over
/// (the old copy is deleted after the restart). Returns the number of bytes copied.
#[tauri::command]
pub async fn change_storage_location(app: AppHandle, kind: String, path: String, locale: Option<String>) -> Result<u64, String> {
    let handle = app.clone();
    let locale = locale.unwrap_or_else(|| "ja".into());
    let copied = blocking(app, move |s| match kind.as_str() {
        "recordings" => s.change_recordings_dir(&path, &locale),
        "models" => s.change_models_dir(&path, &locale),
        other => Err(format!("unknown location kind {:?}", other)),
    })
    .await?;
    // Let the UI show the result first, then restart from the new location.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        handle.restart();
    });
    Ok(copied)
}

/// Native "save export as" dialog pre-filled with `default_name`. `None` when cancelled.
#[tauri::command]
pub async fn pick_export_path(default_name: String) -> Result<Option<String>, String> {
    let name = crate::exporter::sanitize_file_name(&default_name);
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_title("書き出し先を選択 / Export to")
        .set_file_name(&name);
    if let Some(ext) = std::path::Path::new(&name).extension().and_then(|e| e.to_str()) {
        dialog = dialog.add_filter(ext.to_ascii_uppercase(), &[ext]);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let docs = PathBuf::from(home).join("Documents");
        if docs.is_dir() {
            dialog = dialog.set_directory(docs);
        }
    }
    let picked = dialog.save_file().await;
    Ok(picked.map(|f| f.path().to_string_lossy().into_owned()))
}

// ====================================================================== permissions / Zoom

/// Trigger the macOS microphone dialog if the user has not decided yet and report the status
/// (`granted` / `prompted` / `denied` / `unavailable`). Takes no app lock.
#[tauri::command]
pub async fn request_microphone_permission() -> Result<crate::permissions::PermissionActionResult, String> {
    tauri::async_runtime::spawn_blocking(crate::permissions::request_microphone_permission)
        .await
        .map_err(|e| format!("background task failed: {}", e))
}

/// Trigger macOS 14.2+'s native "System Audio Recording Only" dialog via Core Audio Process Tap.
#[tauri::command]
pub async fn request_audio_capture_permission() -> Result<crate::permissions::PermissionActionResult, String> {
    tauri::async_runtime::spawn_blocking(crate::permissions::request_audio_capture_permission)
        .await
        .map_err(|e| format!("background task failed: {}", e))
}

/// Trigger macOS's native Screen Recording permission dialog (`CGRequestScreenCaptureAccess`).
#[tauri::command]
pub async fn request_screen_recording_permission() -> Result<crate::permissions::PermissionActionResult, String> {
    tauri::async_runtime::spawn_blocking(crate::permissions::request_screen_recording_permission)
        .await
        .map_err(|e| format!("background task failed: {}", e))
}

/// Trigger macOS's native Accessibility permission dialog (`AXIsProcessTrustedWithOptions`).
#[tauri::command]
pub async fn request_accessibility_permission() -> Result<crate::permissions::PermissionActionResult, String> {
    tauri::async_runtime::spawn_blocking(crate::permissions::request_accessibility_permission)
        .await
        .map_err(|e| format!("background task failed: {}", e))
}

/// Open System Settings at an allowlisted privacy pane: `microphone`, `audio_capture`,
/// `screen_recording` or `accessibility`. Any other value is rejected (never opens caller-supplied URLs).
#[tauri::command]
pub async fn open_privacy_settings(kind: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || crate::permissions::open_privacy_settings(&kind))
        .await
        .map_err(|e| format!("background task failed: {}", e))?
}

/// Detect an active Zoom meeting from window titles and suggest a title / course. Read-only:
/// never starts recording by itself.
#[tauri::command]
pub async fn detect_zoom_meeting(app: AppHandle) -> Result<crate::zoom_window::ZoomWindowStatus, String> {
    blocking(app, |s| {
        // Course lookup failure must not break detection; match against nothing instead.
        let courses = lock(&s.store).list_courses().unwrap_or_default();
        let mut status = crate::zoom_window::detect_zoom_meeting(&courses);
        if status.in_meeting {
            if let Ok(Some(tt_match)) = s.current_timetable_match(crate::timetable::DEFAULT_LEAD_MINUTES) {
                status.suggested_title = Some(tt_match.suggested_title.clone());
                if let Some(course) = courses.iter().find(|c| c.name == tt_match.course_title) {
                    status.matched_course_id = Some(course.course_id.clone());
                    status.matched_course_name = Some(course.name.clone());
                } else if status.matched_course_name.is_none() {
                    status.matched_course_name = Some(tt_match.course_title);
                }
            }
        }
        Ok(status)
    })
    .await
}

// ====================================================================== timetable

impl AppState {
    pub fn timetable_summary(&self) -> Result<crate::timetable::TimetableSummary, String> {
        let store = lock(&self.store);
        Ok(match crate::timetable::load_timetable(&store)? {
            Some(data) => data.summary_now(),
            None => crate::timetable::TimetableSummary::default(),
        })
    }

    pub fn current_timetable_match(
        &self,
        lead_minutes: i64,
    ) -> Result<Option<crate::timetable::TimetableMatch>, String> {
        let store = lock(&self.store);
        Ok(crate::timetable::load_timetable(&store)?
            .and_then(|data| data.resolve_now(lead_minutes)))
    }

    pub fn import_timetable_json_str(
        &self,
        json_str: &str,
    ) -> Result<crate::timetable::TimetableSummary, String> {
        let data = crate::timetable::parse_timetable_json(json_str)?;
        let store = lock(&self.store);
        crate::timetable::save_timetable(&store, &data)?;
        Ok(data.summary_now())
    }

    pub fn clear_timetable(&self) -> Result<(), String> {
        let store = lock(&self.store);
        crate::timetable::clear_timetable(&store)
    }

    /// Find an existing course with the exact name, or create one so auto-recorded lectures are
    /// neatly grouped under their course.
    pub fn find_or_create_course_by_name(&self, name: &str) -> Result<String, String> {
        let trimmed = name.trim();
        let store = lock(&self.store);
        if let Some(existing) = store
            .list_courses()
            .map_err(err)?
            .into_iter()
            .find(|c| c.name == trimmed)
        {
            return Ok(existing.course_id);
        }
        let created = store
            .create_course(trimmed, None, vec![])
            .map_err(err)?;
        Ok(created.course_id)
    }
}

#[tauri::command]
pub async fn get_timetable_summary(
    app: AppHandle,
) -> Result<crate::timetable::TimetableSummary, String> {
    blocking(app, |s| s.timetable_summary()).await
}

#[tauri::command]
pub async fn import_timetable_json(
    app: AppHandle,
    json: String,
) -> Result<crate::timetable::TimetableSummary, String> {
    blocking(app, move |s| s.import_timetable_json_str(&json)).await
}

#[tauri::command]
pub async fn pick_and_import_timetable(
    app: AppHandle,
) -> Result<Option<crate::timetable::TimetableSummary>, String> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("時間割 JSON を選択 / Choose timetable JSON")
        .add_filter("JSON", &["json"])
        .pick_file()
        .await;
    let Some(file) = picked else {
        return Ok(None);
    };
    let path = file.path().to_path_buf();
    blocking(app, move |s| {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("Failed to read timetable file: {e}"))?;
        s.import_timetable_json_str(&raw).map(Some)
    })
    .await
}

#[tauri::command]
pub async fn clear_timetable(app: AppHandle) -> Result<(), String> {
    blocking(app, |s| s.clear_timetable()).await
}

#[tauri::command]
pub fn vc_runtime_missing() -> bool {
    crate::asr_runtime::require_vc_runtime(true).is_err()
}

/// Download the Visual C++ installer in the default browser (fixed Microsoft URL only).
#[tauri::command]
pub async fn open_vc_runtime_download(app: AppHandle) -> Result<(), String> {
    blocking(app, |s| {
        let locale = s.get_app_settings()?.language;
        crate::timetable::open_online_url(crate::asr_runtime::VC_REDIST_URL, &locale)
    })
    .await
}

/// Open an online class URL from the currently imported timetable in the OS handler (browser / Zoom).
/// Only URLs actually present in the stored timetable are allowed.
#[tauri::command]
pub async fn open_timetable_url(app: AppHandle, url: String) -> Result<(), String> {
    blocking(app, move |s| {
        let store = lock(&s.store);
        let app_settings = settings::load_app_settings(&store).map_err(err)?;
        let locale = app_settings.language.as_str();
        let data = crate::timetable::load_timetable(&store)?.ok_or_else(|| {
            crate::messages::timetable_missing(locale).to_string()
        })?;
        if !data.contains_online_url(&url) {
            return Err(crate::messages::url_missing(locale).to_string());
        }
        drop(store);
        let prefs = crate::zoom_join::ZoomJoinPrefs::from_settings(&app_settings);
        crate::zoom_join::join_online_class(&url, prefs, locale)
    })
    .await
}

/// Explicitly test Zoom auto-join (launch + pre-join dialog confirmation) with a Zoom URL
/// such as `https://zoom.us/test` or a personal meeting link.
#[tauri::command]
pub async fn test_zoom_auto_join(app: AppHandle, url: String) -> Result<(), String> {
    blocking(app, move |s| {
        let app_settings = s.get_app_settings()?;
        let locale = app_settings.language.as_str();
        let clean = crate::timetable::sanitize_online_url(Some(&url)).ok_or_else(|| {
            crate::messages::invalid_zoom(locale).to_string()
        })?;
        if !crate::zoom_join::is_zoom_url(&clean) {
            return Err(crate::messages::test_zoom_only(locale).to_string());
        }
        let prefs = crate::zoom_join::ZoomJoinPrefs::from_settings(&app_settings);
        crate::zoom_join::join_online_class(&clean, prefs, locale)
    })
    .await
}

include!("maintenance.rs");
