//! Backend integration-style unit tests (no Tauri runtime, no network, no server).

use crate::audio_import::{import_audio_file, probe_audio_file, AudioFormat, ImportError, ImportOptions};
use crate::commands::{AppState, SegmentEdit};
use crate::exporter::ExportOptions;
use crate::models::*;
use crate::settings;
use crate::storage::{sha256_hex, LocalStore};
use crate::sync_outbox::{self as so, ConflictResolution, OutboxEntry, OutboxStatus, ServerCapabilities, SyncEntity, SyncError, SyncOutcome, SyncOwner, SyncTarget, SyncTransport};
use crate::worker_bridge::WorkerConfig;
#[cfg(unix)]
use crate::worker_bridge::WorkerState;
use chrono::{Duration, Utc};
use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use tempfile::tempdir;
use uuid::Uuid;

const CHUNK_MS: i64 = 30_000;
const NINETY_MIN_MS: i64 = 90 * 60 * 1000;

fn unavailable_worker() -> WorkerConfig {
    WorkerConfig {
        program: "lectra-worker-binary-that-does-not-exist".into(),
        args: vec![],
        cwd: None,
        env: vec![],
        request_timeout_ms: 2_000,
        max_restarts: 1,
    }
}

#[cfg(unix)]
fn sh_worker(script: &str, timeout_ms: u64, max_restarts: u32) -> WorkerConfig {
    WorkerConfig {
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        env: vec![],
        request_timeout_ms: timeout_ms,
        max_restarts,
    }
}

fn md_opts(format: &str) -> ExportOptions {
    ExportOptions {
        format: format.into(),
        include_transcript: true,
        include_summary: true,
        include_metadata: true,
        timestamp_style: "start".into(),
        include_speaker: false,
        use_edited_if_available: true,
        ..Default::default()
    }
}

fn simulated_asr_revision(session_id: &str, chunks: &[AudioChunk]) -> TranscriptRevision {
    // Stands in for worker output; one segment per 30 s chunk with real chunk offsets.
    let segments = chunks
        .iter()
        .enumerate()
        .map(|(i, c)| Segment {
            segment_id: Uuid::new_v4().to_string(),
            start_ms: c.start_ms,
            end_ms: c.end_ms,
            speaker_id: None,
            speaker_kind: "unknown".into(),
            language: Some("ja".into()),
            verbatim: if i % 45 == 0 {
                format!("第{}区間では技術ガバナンスと今週の課題について詳しく説明します。", i)
            } else {
                format!("第{}区間の講義内容です。", i)
            },
            clean: None,
            edited: None,
            words: vec![],
        })
        .collect();
    TranscriptRevision {
        revision_id: Uuid::new_v4().to_string(),
        session_id: session_id.into(),
        parent_revision_id: None,
        created_at: Utc::now().to_rfc3339(),
        origin: TranscriptOrigin::Asr,
        model_id: Some("cohere-transcribe-2.0".into()),
        model_revision: Some("simulated".into()),
        runtime: Some("test".into()),
        transcript_mode: TranscriptMode::Verbatim,
        segments,
    }
}

// ---------------------------------------------------------------- 1. 90-minute offline lifecycle

#[test]
fn offline_90_minute_chunked_session_lifecycle() {
    let dir = tempdir().unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());

    let session = state.start_manual_recording("第10回 科学技術社会論", None, vec!["lecture".into()]).unwrap();
    let sid = session.session_id.clone();
    assert_eq!(state.recording_state(), RecordingState::Recording);

    let total_chunks = (NINETY_MIN_MS / CHUNK_MS) as usize; // 180
    let mut paused_once = false;
    for i in 0..total_chunks {
        if i == 90 && !paused_once {
            assert_eq!(state.pause_recording().unwrap(), RecordingState::Paused);
            // Break: captured audio is rejected while paused.
            assert!(state
                .append_recording_chunk("remote", 0, 1, 16_000, 1, 0, "audio/wav", "wav", b"x")
                .is_err());
            assert_eq!(lock_store(&state).get_session(&sid).unwrap().recording_state, RecordingState::Paused);
            assert_eq!(state.resume_recording().unwrap(), RecordingState::Recording);
            paused_once = true;
        }
        let start = i as i64 * CHUNK_MS;
        let payload = format!("pcm-chunk-{:04}", i).into_bytes();
        state
            .append_recording_chunk("remote", start, start + CHUNK_MS, 16_000, 1, 0, "audio/wav", "wav", &payload)
            .unwrap();
    }
    assert_eq!(state.stop_recording().unwrap(), RecordingState::Idle);

    {
        let store = lock_store(&state);
        let s = store.get_session(&sid).unwrap();
        assert_eq!(s.recording_state, RecordingState::Finalized);
        assert_eq!(s.duration_ms, NINETY_MIN_MS);
        assert!(s.ended_at.is_some());
        // Session upserts must not cascade-delete chunks (regression for INSERT OR REPLACE).
        let chunks = store.list_audio_chunks(&sid).unwrap();
        assert_eq!(chunks.len(), total_chunks);
        let recovered = store.recover_chunks_from_manifest(&sid).unwrap();
        assert_eq!(recovered.len(), total_chunks, "all chunks recoverable + SHA-256 verified");
        let manifest: RecordingManifest =
            serde_json::from_slice(&fs::read(store.session_dir(&sid).join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest.recording_state, RecordingState::Finalized);
    }

    // Missing local ASR runtime fails the job and preserves recorded audio.
    let outcome = state.transcribe_session(&sid, "cohere-transcribe-2.0", "ja").unwrap();
    assert_eq!(outcome.job.status, JobStatus::Failed);
    assert!(outcome.revision.is_none());
    assert!(outcome.job.error.as_deref().unwrap().contains("CrispASR runtime is not installed"));
    assert_eq!(state.recording_state(), RecordingState::Idle);
    assert_eq!(lock_store(&state).list_audio_chunks(&sid).unwrap().len(), total_chunks);

    // Simulated ASR result for the full 90 minutes.
    let revision = {
        let store = lock_store(&state);
        let rev = simulated_asr_revision(&sid, &store.list_audio_chunks(&sid).unwrap());
        store.save_transcript_revision(&rev, true).unwrap();
        rev
    };
    assert_eq!(revision.segments.last().unwrap().end_ms, NINETY_MIN_MS);

    // Summarize: when worker is requested and unavailable, fail clearly instead of saving a bogus extractive summary.
    assert!(state.create_local_summary(&sid, "lecture_summary", true).is_err());
    assert_eq!(lock_store(&state).list_summaries(&sid).unwrap().len(), 0);

    // Explicit non-worker extractive summary still produces verified citations.
    let summary = state.create_local_summary(&sid, "lecture_summary", false).unwrap();
    assert!(summary.used_fallback);
    assert!(summary.fallback_reason.is_some());
    assert!(!summary.summary.citations.is_empty());
    for c in &summary.summary.citations {
        let seg = revision.segments.iter().find(|s| s.segment_id == c.segment_id).expect("cited segment exists");
        assert_eq!((seg.start_ms, seg.end_ms), (c.start_ms, c.end_ms));
        assert!(!summary.summary.markdown.contains(&c.segment_id), "notes show times, not raw ids");
    }
    assert_eq!(lock_store(&state).list_summaries(&sid).unwrap().len(), 1);

    // Summaries are derived data: deleting one leaves the verbatim revision intact.
    {
        let store = lock_store(&state);
        let extra = state_summary_copy(&summary.summary);
        store.save_summary(&extra).unwrap();
        assert!(store.delete_summary("other-session", &extra.summary_id).is_err());
        store.delete_summary(&sid, &extra.summary_id).unwrap();
        assert!(store.delete_summary(&sid, &extra.summary_id).is_err());
        assert!(!store.session_dir(&sid).join("summaries").join(format!("{}.json", extra.summary_id)).exists());
        assert_eq!(store.list_summaries(&sid).unwrap().len(), 1);
        assert_eq!(store.get_transcript_revision(&revision.revision_id).unwrap().segments.len(), revision.segments.len());
    }

    // Search (trigram + short-term fallback) with time positions.
    {
        let store = lock_store(&state);
        let hits = store.search_fulltext("技術ガバナンス", 50).unwrap();
        assert_eq!(hits.len(), 4); // segments 0, 45, 90, 135
        assert!(hits.iter().any(|h| h.start_ms == 90 * CHUNK_MS));
        assert_eq!(store.search_fulltext("課題", 50).unwrap().len(), 4);
    }

    // Manual edit -> new revision; restore original.
    let target_seg = revision.segments[45].segment_id.clone();
    let edited = state
        .save_manual_edit(&sid, Some(&revision.revision_id), &[SegmentEdit { segment_id: target_seg.clone(), text: "修正済みテキスト".into() }])
        .unwrap();
    assert_eq!(edited.parent_revision_id.as_deref(), Some(revision.revision_id.as_str()));
    // Stale base revision is rejected (no silent overwrite of a newer edit).
    assert!(state
        .save_manual_edit(&sid, Some(&revision.revision_id), &[SegmentEdit { segment_id: target_seg, text: "x".into() }])
        .is_err());
    let revs = state.list_revisions(&sid).unwrap();
    assert_eq!(revs.len(), 2);
    assert!(revs[1].is_current && revs[1].origin == TranscriptOrigin::Manual);
    state.restore_transcript_revision(&sid, &revision.revision_id).unwrap();
    assert!(state.list_revisions(&sid).unwrap()[0].is_current);
    // Original verbatim is untouched.
    let orig = lock_store(&state).get_transcript_revision(&revision.revision_id).unwrap();
    assert!(orig.segments.iter().all(|s| s.edited.is_none()));

    // Export: identical bytes for preview and file, for MD and TXT.
    for fmt in ["md", "txt", "srt"] {
        let opts = md_opts(fmt);
        let preview = state.preview_export(&sid, &opts).unwrap();
        let written = state.write_export_file(&sid, &opts, None, false).unwrap();
        assert_eq!(fs::read_to_string(&written.path).unwrap(), preview.content);
        assert_eq!(written.sha256, sha256_hex(preview.content.as_bytes()));
        assert!(written.path.contains("exports"));
    }
    let txt = state.preview_export(&sid, &md_opts("txt")).unwrap().content;
    assert!(txt.contains("[01:29:30]"), "last 30s chunk start timestamp present");
}

fn lock_store(state: &AppState) -> std::sync::MutexGuard<'_, LocalStore> {
    state.store.lock().unwrap()
}

// ---------------------------------------------------------------- 2. sync outbox

struct MockTransport {
    remote_version: Option<String>,
    outcomes: VecDeque<SyncOutcome>,
    sent: Vec<String>,
    counter: u32,
}

impl MockTransport {
    fn new() -> Self {
        Self { remote_version: None, outcomes: VecDeque::new(), sent: vec![], counter: 0 }
    }
}

impl SyncTransport for MockTransport {
    fn remote_version(&mut self, _e: &OutboxEntry, _b: Option<&so::ConnectorBinding>) -> Result<Option<String>, SyncOutcome> {
        Ok(self.remote_version.clone())
    }
    fn send(&mut self, entry: &OutboxEntry, _b: Option<&so::ConnectorBinding>) -> SyncOutcome {
        self.sent.push(entry.outbox_id.clone());
        if let Some(o) = self.outcomes.pop_front() {
            return o;
        }
        self.counter += 1;
        let v = format!("v{}", self.counter);
        self.remote_version = Some(v.clone());
        SyncOutcome::Delivered { external_id: Some("drive-file-1".into()), remote_version: Some(v) }
    }
}

#[test]
fn sync_outbox_policy_denial_and_no_bulk_send_on_connect() {
    let dir = tempdir().unwrap();
    let store = LocalStore::open(dir.path()).unwrap();
    let s = store.create_session("L1", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
    let sid = s.session_id.clone();

    // Default policy: everything external is denied.
    for (t, e) in [
        (SyncTarget::Server, SyncEntity::SessionMetadata),
        (SyncTarget::Server, SyncEntity::Audio),
        (SyncTarget::GoogleDrive, SyncEntity::Transcript),
    ] {
        assert!(matches!(so::enqueue_change(&store, &sid, t, e, &sid, None, "h"), Err(SyncError::PolicyDenied(_))));
    }

    // Allow server sync for an existing session BEFORE connecting -> connecting still sends nothing.
    store
        .update_session_policy(&sid, SessionPolicy { server_sync_allowed: true, remote_transcript_allowed: true, ..Default::default() })
        .unwrap();
    let caps = ServerCapabilities {
        api_version: "1.2".into(),
        features: [("sync".to_string(), true), ("remote_asr".to_string(), true), ("mcp".to_string(), false)].into_iter().collect(),
        ..Default::default()
    };
    let conn = so::on_server_connected(&store, "https://lectra.example.ac.jp", &caps, &["sync", "mcp"]).unwrap();
    assert_eq!(conn.enqueued_on_connect, 0);
    assert_eq!(conn.capability_check.enabled_features, vec!["sync".to_string()]);
    assert_eq!(conn.capability_check.missing_features, vec!["mcp".to_string()]);
    assert!(so::list_entries(&store, None).unwrap().is_empty());
    assert_eq!(settings::load_app_settings(&store).unwrap().server_url.as_deref(), Some("https://lectra.example.ac.jp"));

    // Incompatible server is rejected.
    let bad = ServerCapabilities { api_version: "2.0".into(), ..Default::default() };
    assert!(!so::evaluate_capabilities(&bad, &[]).compatible);
    assert!(so::on_server_connected(&store, "https://x.example", &bad, &[]).is_err());

    // Audio still denied (remote_audio_allowed false); summary denied; transcript allowed.
    assert!(so::enqueue_change(&store, &sid, SyncTarget::Server, SyncEntity::Audio, "c1", None, "h").is_err());
    assert!(so::enqueue_change(&store, &sid, SyncTarget::Server, SyncEntity::Summary, "s1", None, "h").is_err());
    let e1 = so::enqueue_change(&store, &sid, SyncTarget::Server, SyncEntity::Transcript, "r1", Some("r1"), "hash-a").unwrap();
    let e1b = so::enqueue_change(&store, &sid, SyncTarget::Server, SyncEntity::Transcript, "r1", Some("r1"), "hash-a").unwrap();
    assert_eq!(e1.outbox_id, e1b.outbox_id, "idempotent enqueue prevents duplicates");

    // Revoking the permission cancels queued transfers (AppState path).
    let state = AppState::new(store, unavailable_worker());
    state.update_session_policy(&sid, SessionPolicy::default()).unwrap();
    let st = state.store.lock().unwrap();
    assert_eq!(so::get_entry(&st, &e1.outbox_id).unwrap().status, OutboxStatus::Cancelled);
}

#[test]
fn sync_outbox_exponential_backoff_reauth_and_permission_errors() {
    assert_eq!(so::backoff_delay(1, None), Duration::seconds(5));
    assert_eq!(so::backoff_delay(2, None), Duration::seconds(10));
    assert_eq!(so::backoff_delay(3, None), Duration::seconds(20));
    assert_eq!(so::backoff_delay(6, None), Duration::seconds(160));
    assert_eq!(so::backoff_delay(30, None), Duration::seconds(so::BACKOFF_MAX_SECS));
    assert_eq!(so::backoff_delay(1, Some(120)), Duration::seconds(120), "Retry-After honored");

    let dir = tempdir().unwrap();
    let store = LocalStore::open(dir.path()).unwrap();
    let s = store.create_session("L2", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
    store.update_session_policy(&s.session_id, SessionPolicy { server_sync_allowed: true, ..Default::default() }).unwrap();
    let e = so::enqueue_change(&store, &s.session_id, SyncTarget::Server, SyncEntity::SessionMetadata, &s.session_id, None, "m1").unwrap();
    let now = Utc::now();

    let r = so::record_outcome(&store, &e.outbox_id, &SyncOutcome::Http { status: 503, retry_after_secs: None, message: None }, now).unwrap();
    assert_eq!((r.status, r.attempts), (OutboxStatus::Pending, 1));
    assert!(so::due_entries(&store, now + Duration::seconds(4), 10).unwrap().is_empty());
    assert_eq!(so::due_entries(&store, now + Duration::seconds(6), 10).unwrap().len(), 1);

    let r = so::record_outcome(&store, &e.outbox_id, &SyncOutcome::Http { status: 429, retry_after_secs: Some(60), message: None }, now).unwrap();
    assert_eq!(r.attempts, 2);
    assert!(so::due_entries(&store, now + Duration::seconds(59), 10).unwrap().is_empty());
    assert_eq!(so::due_entries(&store, now + Duration::seconds(61), 10).unwrap().len(), 1);

    let r = so::record_outcome(&store, &e.outbox_id, &SyncOutcome::Network { message: "offline".into() }, now).unwrap();
    assert_eq!((r.status, r.attempts), (OutboxStatus::Pending, 3));

    // 401 -> parked until re-auth (not due), then resumes.
    let r = so::record_outcome(&store, &e.outbox_id, &SyncOutcome::Http { status: 401, retry_after_secs: None, message: Some("token=abc123".into()) }, now).unwrap();
    assert_eq!(r.status, OutboxStatus::NeedsReauth);
    assert!(!r.last_error.unwrap().contains("abc123"), "secrets redacted from stored errors");
    assert!(so::due_entries(&store, now + Duration::days(1), 10).unwrap().is_empty());
    assert_eq!(so::on_reauthenticated(&store, SyncTarget::Server).unwrap(), 1);
    assert_eq!(so::get_entry(&store, &e.outbox_id).unwrap().status, OutboxStatus::Pending);

    // 403 -> permission error, no retry.
    let r = so::record_outcome(&store, &e.outbox_id, &SyncOutcome::Http { status: 403, retry_after_secs: None, message: None }, now).unwrap();
    assert_eq!(r.status, OutboxStatus::PermissionDenied);
    assert!(so::due_entries(&store, now + Duration::days(1), 10).unwrap().is_empty());

    // Repeated 5xx eventually gives up as Failed.
    let e2 = so::enqueue_change(&store, &s.session_id, SyncTarget::Server, SyncEntity::SessionMetadata, &s.session_id, None, "m2").unwrap();
    let mut last = None;
    for _ in 0..so::MAX_SEND_ATTEMPTS {
        last = Some(so::record_outcome(&store, &e2.outbox_id, &SyncOutcome::Http { status: 500, retry_after_secs: None, message: None }, now).unwrap());
    }
    assert_eq!(last.unwrap().status, OutboxStatus::Failed);

    // Crash recovery: in-flight entries become pending again.
    let e3 = so::enqueue_change(&store, &s.session_id, SyncTarget::Server, SyncEntity::SessionMetadata, &s.session_id, None, "m3").unwrap();
    so::mark_in_flight(&store, &e3.outbox_id).unwrap();
    assert_eq!(so::recover_in_flight(&store).unwrap(), 1);
}

#[test]
fn sync_outbox_conflict_detection_and_single_owner() {
    let dir = tempdir().unwrap();
    let store = LocalStore::open(dir.path()).unwrap();
    let s = store.create_session("L3", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
    let sid = s.session_id.clone();
    store.update_session_policy(&sid, SessionPolicy { cloud_storage_allowed: true, ..Default::default() }).unwrap();
    let binding = so::bind_connector(&store, &sid, SyncTarget::GoogleDrive, "student-account-sub-123").unwrap();
    assert_eq!(binding.sync_owner, SyncOwner::Desktop);
    assert!(so::bind_connector(&store, &sid, SyncTarget::GoogleDrive, "sk-livekey").is_err());

    let mut transport = MockTransport::new();
    // Drain clock slightly ahead of enqueue times (entries are due at their enqueue instant).
    let now = Utc::now() + Duration::seconds(5);
    so::enqueue_change(&store, &sid, SyncTarget::GoogleDrive, SyncEntity::ExportFile, "doc", Some("rev1"), "p1").unwrap();
    let rep = so::process_due(&store, &mut transport, now, 10).unwrap();
    assert_eq!(rep.delivered, 1);
    let b = so::get_binding(&store, &sid, SyncTarget::GoogleDrive).unwrap().unwrap();
    assert_eq!(b.external_file_id.as_deref(), Some("drive-file-1"));
    assert_eq!(b.last_remote_version.as_deref(), Some("v1"));

    // User edits the Google Doc externally -> remote version changes -> conflict, nothing sent.
    transport.remote_version = Some("v1-edited-by-user".into());
    let e = so::enqueue_change(&store, &sid, SyncTarget::GoogleDrive, SyncEntity::ExportFile, "doc", Some("rev2"), "p2").unwrap();
    let sent_before = transport.sent.len();
    let rep = so::process_due(&store, &mut transport, now, 10).unwrap();
    assert_eq!(rep.conflicts, 1);
    assert_eq!(transport.sent.len(), sent_before, "no upload over an external edit");
    assert_eq!(so::get_entry(&store, &e.outbox_id).unwrap().status, OutboxStatus::Conflict);
    // Conflicts are not retried automatically.
    assert!(so::due_entries(&store, now + Duration::days(1), 10).unwrap().is_empty());

    // Explicit resolution -> sent as a new version.
    so::resolve_conflict(&store, &e.outbox_id, ConflictResolution::CreateNewRemoteVersion).unwrap();
    let rep = so::process_due(&store, &mut transport, now, 10).unwrap();
    assert_eq!(rep.delivered, 1);
    assert_eq!(so::get_entry(&store, &e.outbox_id).unwrap().status, OutboxStatus::Sent);

    // HTTP 409 from the destination is also a conflict.
    let e409 = so::enqueue_change(&store, &sid, SyncTarget::GoogleDrive, SyncEntity::ExportFile, "doc", Some("rev3"), "p3").unwrap();
    transport.outcomes.push_back(SyncOutcome::Http { status: 409, retry_after_secs: None, message: None });
    so::process_due(&store, &mut transport, now, 10).unwrap();
    assert_eq!(so::get_entry(&store, &e409.outbox_id).unwrap().status, OutboxStatus::Conflict);

    // Switch owner to server: desktop queue stops, external id is carried over.
    let pending = so::enqueue_change(&store, &sid, SyncTarget::GoogleDrive, SyncEntity::Summary, "sum", None, "p4").unwrap();
    let report = so::switch_sync_owner(&store, &binding.binding_id, SyncOwner::Server).unwrap();
    assert_eq!(report.previous_owner, SyncOwner::Desktop);
    assert_eq!(report.external_file_id_carried_over.as_deref(), Some("drive-file-1"));
    assert!(report.cancelled_desktop_entries >= 1);
    assert_eq!(so::get_entry(&store, &pending.outbox_id).unwrap().status, OutboxStatus::Cancelled);
    assert!(matches!(
        so::enqueue_change(&store, &sid, SyncTarget::GoogleDrive, SyncEntity::Summary, "sum", None, "p5"),
        Err(SyncError::NotOwner { owner: SyncOwner::Server })
    ));

    // Delete never deletes remotely and says so explicitly.
    let rep = store.delete_session(&sid, DeleteMode::Hard).unwrap();
    assert!(rep.local_files_removed);
    assert!(rep.synced_destinations.iter().any(|d| d.contains("google_drive")));
    assert!(rep.residual_notices.iter().any(|n| n.contains("自動削除されません") && n.contains("google_drive")));
}

// ---------------------------------------------------------------- 3. audio import

fn wav_bytes(sr: u32, ch: u16, secs: u32) -> Vec<u8> {
    let byte_rate = sr * ch as u32 * 2;
    let data_len = byte_rate * secs;
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&ch.to_le_bytes());
    v.extend_from_slice(&sr.to_le_bytes());
    v.extend_from_slice(&byte_rate.to_le_bytes());
    v.extend_from_slice(&(ch * 2).to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    v.extend((0..data_len).map(|i| (i % 251) as u8));
    v
}

fn flac_bytes(sr: u32, ch: u8, total_samples: u64) -> Vec<u8> {
    let mut v = b"fLaC".to_vec();
    v.extend_from_slice(&[0x80, 0, 0, 34]); // last-block flag, STREAMINFO, len 34
    let mut si = [0u8; 34];
    si[0..2].copy_from_slice(&4096u16.to_be_bytes());
    si[2..4].copy_from_slice(&4096u16.to_be_bytes());
    si[10] = (sr >> 12) as u8;
    si[11] = (sr >> 4) as u8;
    let bps_minus1: u8 = 15;
    si[12] = (((sr & 0x0F) as u8) << 4) | ((ch - 1) << 1) | (bps_minus1 >> 4);
    si[13] = ((bps_minus1 & 0x0F) << 4) | ((total_samples >> 32) as u8 & 0x0F);
    si[14..18].copy_from_slice(&(total_samples as u32).to_be_bytes());
    v.extend_from_slice(&si);
    v.extend(std::iter::repeat_n(0u8, 64));
    v
}

fn m4a_bytes(timescale: u32, duration: u32) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&20u32.to_be_bytes());
    v.extend_from_slice(b"ftypM4A ");
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(b"M4A ");
    let mut mvhd = vec![0u8; 100];
    mvhd[12..16].copy_from_slice(&timescale.to_be_bytes());
    mvhd[16..20].copy_from_slice(&duration.to_be_bytes());
    let mvhd_box_len = 8 + mvhd.len() as u32;
    v.extend_from_slice(&(8 + mvhd_box_len).to_be_bytes());
    v.extend_from_slice(b"moov");
    v.extend_from_slice(&mvhd_box_len.to_be_bytes());
    v.extend_from_slice(b"mvhd");
    v.extend_from_slice(&mvhd);
    v
}

/// Append a second `moov` holding one `trak/mdia/hdlr` per handler type.
fn with_tracks(base: &[u8], handlers: &[&[u8; 4]]) -> Vec<u8> {
    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = (8 + body.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }
    let traks: Vec<u8> = handlers
        .iter()
        .flat_map(|kind| {
            let mut hdlr = vec![0u8; 24];
            hdlr[8..12].copy_from_slice(*kind);
            boxed(b"trak", &boxed(b"mdia", &boxed(b"hdlr", &hdlr)))
        })
        .collect();
    let mut v = base.to_vec();
    v.extend(boxed(b"moov", &traks));
    v
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).unwrap();
    p
}

#[test]
fn audio_import_validation_and_sha256_verification() {
    let data = tempdir().unwrap();
    let inbox = tempdir().unwrap();
    let store = LocalStore::open(data.path()).unwrap();

    let wav = wav_bytes(16_000, 1, 2);
    let wav_path = write(inbox.path(), "lecture.wav", &wav);
    let probe = probe_audio_file(&wav_path, u64::MAX).unwrap();
    assert_eq!((probe.format, probe.sample_rate, probe.channels, probe.duration_ms), (AudioFormat::Wav, Some(16_000), Some(1), Some(2_000)));

    let res = import_audio_file(&store, &wav_path, &ImportOptions { expected_sha256: Some(sha256_hex(&wav).to_uppercase()), ..Default::default() }).unwrap();
    assert_eq!(res.session.source, SessionSource::File);
    assert_eq!(res.session.recording_state, RecordingState::Finalized);
    assert_eq!(res.session.duration_ms, 2_000);
    assert_eq!(res.session.title, "lecture");
    assert_eq!(res.chunk.sha256, sha256_hex(&wav));
    assert_eq!(res.chunk.bytes as usize, wav.len());
    assert!(store.verify_chunk(&res.chunk).unwrap());
    assert_eq!(fs::read(&wav_path).unwrap(), wav, "source file untouched");
    assert_eq!(store.recover_chunks_from_manifest(&res.session.session_id).unwrap().len(), 1);

    // Tampering with the stored copy is detected.
    let stored = store.session_dir(&res.session.session_id).join(&res.chunk.relative_path);
    fs::write(&stored, b"tampered").unwrap();
    assert!(!store.verify_chunk(&res.chunk).unwrap());

    // Wrong expected hash -> import aborted, no half-imported session left behind.
    let before = store.list_sessions().unwrap().len();
    let bad = import_audio_file(&store, &wav_path, &ImportOptions { expected_sha256: Some("0".repeat(64)), ..Default::default() });
    assert!(bad.is_err());
    assert_eq!(store.list_sessions().unwrap().len(), before);

    // Extension/header mismatch, unsupported, too small, too large.
    let fake_mp3 = write(inbox.path(), "fake.mp3", &wav);
    assert!(matches!(probe_audio_file(&fake_mp3, u64::MAX), Err(ImportError::HeaderMismatch { expected: AudioFormat::Mp3 })));
    let fake_ogg = write(inbox.path(), "fake.ogg", &wav);
    assert!(matches!(probe_audio_file(&fake_ogg, u64::MAX), Err(ImportError::HeaderMismatch { expected: AudioFormat::Ogg })));
    let mut ogg = [0u8; 64];
    ogg[..4].copy_from_slice(b"OggS");
    ogg[26..28].copy_from_slice(&[1, 30]);
    ogg[28..35].copy_from_slice(b"\x01vorbis");
    ogg[39] = 1;
    ogg[40..44].copy_from_slice(&16_000u32.to_le_bytes());
    let ogg = write(inbox.path(), "a.ogg", &ogg);
    let p = probe_audio_file(&ogg, u64::MAX).unwrap();
    assert_eq!((p.format, p.sample_rate, p.channels), (AudioFormat::Ogg, Some(16_000), Some(1)));
    let unsupported = write(inbox.path(), "a.opus", &wav);
    assert!(matches!(probe_audio_file(&unsupported, u64::MAX), Err(ImportError::UnsupportedExtension(_))));
    let tiny = write(inbox.path(), "tiny.wav", b"RIFF\0\0\0\0WAVE");
    assert!(matches!(probe_audio_file(&tiny, u64::MAX), Err(ImportError::TooSmall(_))));
    assert!(matches!(probe_audio_file(&wav_path, 100), Err(ImportError::TooLarge { .. })));
    let garbage = write(inbox.path(), "garbage.flac", &[0x42u8; 256]);
    assert!(matches!(probe_audio_file(&garbage, u64::MAX), Err(ImportError::HeaderMismatch { .. })));

    // FLAC STREAMINFO.
    let flac = write(inbox.path(), "a.flac", &flac_bytes(44_100, 2, 441_000));
    let p = probe_audio_file(&flac, u64::MAX).unwrap();
    assert_eq!((p.sample_rate, p.channels, p.duration_ms), (Some(44_100), Some(2), Some(10_000)));

    // MP3: rate/channels from frame header; duration unknown -> not invented, warning emitted.
    let mut mp3 = vec![0xFF, 0xFB, 0x90, 0x44];
    mp3.extend(std::iter::repeat_n(0u8, 400));
    let mp3_path = write(inbox.path(), "a.mp3", &mp3);
    let r = import_audio_file(&store, &mp3_path, &ImportOptions { title: Some("MP3 import".into()), ..Default::default() }).unwrap();
    assert_eq!((r.probe.sample_rate, r.probe.channels, r.probe.duration_ms), (Some(44_100), Some(2), None));
    assert!(!r.warnings.is_empty());

    // M4A mvhd duration.
    let m4a = write(inbox.path(), "a.m4a", &m4a_bytes(1000, 3_000));
    let p = probe_audio_file(&m4a, u64::MAX).unwrap();
    assert_eq!((p.format, p.duration_ms), (AudioFormat::M4a, Some(3_000)));

    // Videos: MOV keeps its own extension, and a video without an audio track is refused.
    let mut mov = m4a_bytes(1000, 3_000);
    mov[8..12].copy_from_slice(b"qt  ");
    let silent = with_tracks(&mov, &[b"vide"]);
    let mov = write(inbox.path(), "a.mov", &with_tracks(&mov, &[b"vide", b"soun"]));
    let r = import_audio_file(&store, &mov, &ImportOptions::default()).unwrap();
    assert_eq!((r.probe.format, r.probe.duration_ms), (AudioFormat::Mov, Some(3_000)));
    assert!(r.chunk.relative_path.ends_with(".mov"));
    let mp4 = write(inbox.path(), "a.mp4", &with_tracks(&m4a_bytes(1000, 3_000), &[b"vide", b"soun"]));
    assert_eq!(probe_audio_file(&mp4, u64::MAX).unwrap().format, AudioFormat::M4a);
    let silent = write(inbox.path(), "silent.mov", &silent);
    assert!(matches!(probe_audio_file(&silent, u64::MAX), Err(ImportError::NoAudioTrack)));
}

// ---------------------------------------------------------------- 4. export overwrite protection

#[test]
fn export_file_overwrite_protection_and_preview_parity() {
    let dir = tempdir().unwrap();
    let out = tempdir().unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());
    let sid = {
        let store = lock_store(&state);
        let s = store.create_session("Export/Test: 1", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
        let chunk = store.persist_audio_chunk(&s.session_id, "remote", 0, 30_000, 16_000, 1, 0, "audio/wav", "wav", b"pcm").unwrap();
        store.save_transcript_revision(&simulated_asr_revision(&s.session_id, &[chunk]), true).unwrap();
        s.session_id
    };
    let dest = out.path().join("lecture.md");
    let dest_s = dest.to_string_lossy().to_string();

    let opts = md_opts("md");
    let preview = state.preview_export(&sid, &opts).unwrap();
    let first = state.write_export_file(&sid, &opts, Some(&dest_s), false).unwrap();
    assert!(!first.overwritten);
    assert_eq!(fs::read_to_string(&dest).unwrap(), preview.content);

    // Different content, no overwrite permission -> refused, original file intact.
    fs::write(&dest, "user notes").unwrap();
    let e = state.write_export_file(&sid, &md_opts("txt"), Some(&dest_s), false).unwrap_err();
    assert!(e.contains("already exists"), "{}", e);
    assert_eq!(fs::read_to_string(&dest).unwrap(), "user notes");

    // Explicit confirmation -> overwritten with exactly the preview.
    let second = state.write_export_file(&sid, &opts, Some(&dest_s), true).unwrap();
    assert!(second.overwritten);
    assert_eq!(fs::read_to_string(&dest).unwrap(), preview.content);

    // SRT preview & file share the renderer, including the forced-timestamp warning.
    let mut srt = md_opts("srt");
    srt.timestamp_style = "none".into();
    let srt_prev = state.preview_export(&sid, &srt).unwrap();
    let srt_file = state.write_export_file(&sid, &srt, Some(&out.path().join("a.srt").to_string_lossy()), false).unwrap();
    assert_eq!(srt_file.warnings, srt_prev.warnings);
    assert!(!srt_file.warnings.is_empty());
    assert_eq!(fs::read_to_string(&srt_file.path).unwrap(), srt_prev.content);

    // Default name is sanitized; originals store is protected.
    let default = state.write_export_file(&sid, &opts, None, false).unwrap();
    assert!(default.path.ends_with("_Export_Test_ 1.md"), "{}", default.path);
    let into_originals = dir.path().join("recordings").join(&sid).join("hack.md");
    assert!(state.write_export_file(&sid, &opts, Some(&into_originals.to_string_lossy()), true).is_err());
    // No temp files left behind.
    assert!(fs::read_dir(out.path()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains("lectra-tmp")));
}

// ---------------------------------------------------------------- 5. worker crash isolation

#[cfg(unix)]
#[test]
fn worker_crash_does_not_affect_recorder() {
    let dir = tempdir().unwrap();
    // Worker reads one request then dies with exit code 7.
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), sh_worker("read line; exit 7", 5_000, 1));
    let s = state.start_manual_recording("Crash test", None, vec![]).unwrap();
    state.append_recording_chunk("remote", 0, 30_000, 16_000, 1, 0, "audio/wav", "wav", b"a").unwrap();

    let e = state.worker_health().unwrap_err();
    assert!(e.contains("crashed"), "{}", e);
    assert_eq!(state.worker_status().state, WorkerState::Crashed);

    // Recorder keeps recording and persisting chunks.
    assert_eq!(state.recording_state(), RecordingState::Recording);
    state.append_recording_chunk("remote", 30_000, 60_000, 16_000, 1, 0, "audio/wav", "wav", b"b").unwrap();

    // One restart allowed, then the worker is reported unavailable (no restart storm).
    assert!(state.worker_health().is_err());
    let e = state.worker_health().unwrap_err();
    assert!(e.contains("unavailable"), "{}", e);
    assert_eq!(state.worker_status().state, WorkerState::Unavailable);

    state.pause_recording().unwrap();
    state.resume_recording().unwrap();
    state.append_recording_chunk("remote", 60_000, 90_000, 16_000, 1, 0, "audio/wav", "wav", b"c").unwrap();
    assert_eq!(state.stop_recording().unwrap(), RecordingState::Idle);
    let store = lock_store(&state);
    assert_eq!(store.recover_chunks_from_manifest(&s.session_id).unwrap().len(), 3);
    assert_eq!(store.get_session(&s.session_id).unwrap().duration_ms, 90_000);
    drop(store);

    // Transcription fails cleanly; summary still works via local fallback.
    let t = state.transcribe_session(&s.session_id, "cohere-transcribe-2.0", "ja").unwrap();
    assert_eq!(t.job.status, JobStatus::Failed);
    {
        let store = lock_store(&state);
        let chunks = store.list_audio_chunks(&s.session_id).unwrap();
        store.save_transcript_revision(&simulated_asr_revision(&s.session_id, &chunks), true).unwrap();
    }
    assert!(state.create_local_summary(&s.session_id, "lecture_summary", true).is_err());

    // Manual reset re-enables starts.
    assert_eq!(state.worker_reset().state, WorkerState::NotStarted);
}

#[cfg(unix)]
#[test]
fn worker_bridge_roundtrip_timeout_and_spawn_failure() {
    use crate::worker_bridge::{WorkerBridge, WorkerError};
    // Minimal JSON-lines echo worker written in POSIX sh.
    let script = r#"while IFS= read -r line; do id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/'); echo 'noise line'; printf '{"id":"%s","ok":true,"result":{"llm_provider":"sh-test","embedding_model":"none"}}\n' "$id"; done"#;
    let mut w = WorkerBridge::new(sh_worker(script, 5_000, 0));
    let h = w.health().unwrap();
    assert_eq!(h.llm_provider.as_deref(), Some("sh-test"));
    assert!(w.health().is_ok(), "second request reuses the same process");
    assert_eq!(w.status().state, WorkerState::Running);
    w.shutdown();
    assert_eq!(w.status().state, WorkerState::Stopped);

    // Error responses are mapped (policy denial is distinguishable).
    let deny = r#"while IFS= read -r line; do id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/'); printf '{"id":"%s","ok":false,"error":{"code":"POLICY_DENIED","message":"cloud_ai_allowed is False"}}\n' "$id"; done"#;
    let mut w = WorkerBridge::new(sh_worker(deny, 5_000, 0));
    assert!(matches!(w.health(), Err(WorkerError::PolicyDenied(_))));

    // Hung worker is killed after the timeout.
    let mut w = WorkerBridge::new(sh_worker("sleep 30", 300, 0));
    let t0 = std::time::Instant::now();
    assert!(matches!(w.health(), Err(WorkerError::Timeout(_))));
    assert!(t0.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(w.status().state, WorkerState::Crashed);

    // Missing runtime -> Unavailable, never a panic.
    let mut w = WorkerBridge::new(unavailable_worker());
    assert!(matches!(w.health(), Err(WorkerError::Unavailable(_))));
}

// ---------------------------------------------------------------- 6. settings, metadata, delete

#[test]
fn settings_keep_secrets_out_of_sqlite() {
    let dir = tempdir().unwrap();
    let store = LocalStore::open(dir.path()).unwrap();
    assert!(store.schema_version().unwrap() >= 2);
    let defaults = settings::load_app_settings(&store).unwrap();
    assert!(!defaults.auto_record_enabled && !defaults.microphone_enabled && !defaults.cloud_asr_fallback_enabled);
    assert_eq!(defaults.server_url, None);
    assert_eq!(defaults.asr_execution_target, ExecutionTarget::Local);

    let mut s = defaults.clone();
    s.theme = "dark".into();
    s.language = "en".into();
    s.summarize_execution_target = ExecutionTarget::ServerPreferred;
    settings::save_app_settings(&store, &s).unwrap();
    assert_eq!(settings::load_app_settings(&store).unwrap(), s);

    let secret = "sk-live-SUPERSECRET123";
    assert!(settings::set_setting(&store, "openai_api_key", &serde_json::json!("x")).is_err());
    assert!(settings::set_setting(&store, "provider", &serde_json::json!({"base_url": "http://localhost:11434", "key": secret})).is_err());
    let mut bad = s.clone();
    bad.server_url = Some("https://user:pass@lectra.example".into());
    assert!(settings::save_app_settings(&store, &bad).is_err());
    bad.theme = "neon".into();
    assert!(settings::save_app_settings(&store, &bad).is_err());
    settings::set_setting(&store, "llm_base_url", &serde_json::json!("http://127.0.0.1:11434")).unwrap();

    drop(store);
    let mut raw = Vec::new();
    for entry in fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            raw.extend(fs::read(p).unwrap());
        }
    }
    assert!(!String::from_utf8_lossy(&raw).contains("SUPERSECRET"));
}

#[test]
fn metadata_policy_updates_and_soft_hard_delete() {
    let dir = tempdir().unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());
    let (sid, course_id) = {
        let store = lock_store(&state);
        let c = store.create_course("情報倫理", None, vec![]).unwrap();
        let s = store.create_session("old", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
        let chunk = store.persist_audio_chunk(&s.session_id, "remote", 0, 30_000, 16_000, 1, 0, "audio/wav", "wav", b"pcm").unwrap();
        store.save_transcript_revision(&simulated_asr_revision(&s.session_id, &[chunk]), true).unwrap();
        (s.session_id, c.course_id)
    };

    let v0 = lock_store(&state).get_session(&sid).unwrap().version;
    let s = state
        .update_session_metadata(&sid, &SessionMetadataPatch { title: Some("  新タイトル ".into()), course_id: Some(course_id.clone()), tags: Some(vec!["a".into(), "a".into(), " ".into(), "b".into()]), ..Default::default() })
        .unwrap();
    assert_eq!((s.title.as_str(), s.course_id.as_deref(), s.tags.clone()), ("新タイトル", Some(course_id.as_str()), vec!["a".to_string(), "b".to_string()]));
    assert!(s.version > v0);
    assert!(state.update_session_metadata(&sid, &SessionMetadataPatch { title: Some("".into()), ..Default::default() }).is_err());
    assert!(state.update_session_metadata(&sid, &SessionMetadataPatch { course_id: Some("nope".into()), ..Default::default() }).is_err());
    let s = state.update_session_metadata(&sid, &SessionMetadataPatch { clear_course_id: true, ..Default::default() }).unwrap();
    assert!(s.course_id.is_none());
    let s = state.update_session_policy(&sid, SessionPolicy { cloud_storage_allowed: true, ..Default::default() }).unwrap();
    assert!(s.policy.cloud_storage_allowed && !s.policy.server_sync_allowed);

    // Soft delete hides from list + search, keeps files, can be restored.
    let rep = state.delete_session(&sid, DeleteMode::Soft).unwrap();
    assert!(!rep.local_files_removed);
    assert!(!rep.residual_notices.is_empty());
    {
        let store = lock_store(&state);
        assert!(store.list_sessions().unwrap().is_empty());
        assert!(store.search_fulltext("ガバナンス", 10).unwrap().is_empty());
        assert!(store.session_dir(&sid).exists());
        store.restore_deleted_session(&sid).unwrap();
        assert_eq!(store.list_sessions().unwrap().len(), 1);
    }

    // Hard delete removes rows and files; cannot delete the session being recorded.
    let rec = state.start_manual_recording("live", None, vec![]).unwrap();
    assert!(state.delete_session(&rec.session_id, DeleteMode::Hard).is_err());
    let rep = state.delete_session(&sid, DeleteMode::Hard).unwrap();
    assert!(rep.local_files_removed);
    let store = lock_store(&state);
    assert!(!store.session_dir(&sid).exists());
    assert!(store.get_session_any(&sid).is_err());
    assert!(store.list_audio_chunks(&sid).unwrap().is_empty());
    assert!(store.search_fulltext("ガバナンス", 10).unwrap().is_empty());
}

// ---------------------------------------------------------------- 7. Rust bridge <-> real Python worker

/// Runs against `desktop/worker/.venv` when it exists (`uv sync --extra dev`); skipped otherwise.
#[test]
fn real_python_worker_schema_compatibility() {
    use crate::worker_bridge::{SummaryTarget, WorkerBridge};
    let worker_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../worker");
    let python = if cfg!(windows) {
        worker_dir.join(".venv/Scripts/python.exe")
    } else {
        worker_dir.join(".venv/bin/python")
    };
    if !python.exists() {
        eprintln!("skipping: {} not found", python.display());
        return;
    }
    let models = tempdir().unwrap();
    let mut w = WorkerBridge::new(WorkerConfig {
        program: python.to_string_lossy().into_owned(),
        args: vec!["-m".into(), "lectra_worker.main".into()],
        cwd: Some(worker_dir),
        env: vec![("LECTRA_MODELS_DIR".into(), models.path().to_string_lossy().into_owned())],
        request_timeout_ms: 30_000,
        max_restarts: 0,
    });
    let health = w.health().unwrap();
    assert_eq!(health.offline, Some(true));
    assert_eq!(health.installed_models, serde_json::json!([]));

    let sid = Uuid::new_v4().to_string();
    let chunks: Vec<AudioChunk> = (0..3)
        .map(|i| AudioChunk {
            chunk_id: Uuid::new_v4().to_string(),
            session_id: sid.clone(),
            track_id: "remote".into(),
            start_ms: i * CHUNK_MS,
            end_ms: (i + 1) * CHUNK_MS,
            sha256: "0".repeat(64),
            bytes: 1,
            mime_type: "audio/wav".into(),
            sample_rate: 16_000,
            channels: 1,
            gap_before_ms: 0,
            relative_path: String::new(),
        })
        .collect();
    let rev = simulated_asr_revision(&sid, &chunks);
    let summary = w.summarize(&rev, "lecture_summary", None, &SessionPolicy::default(), &SummaryTarget::extractive()).unwrap();
    assert_eq!(summary.revision_id, rev.revision_id);
    assert!(!summary.citations.is_empty());
    assert!(matches!(
        w.summarize(
            &rev,
            "lecture_summary",
            None,
            &SessionPolicy::default(),
            &SummaryTarget { provider: "openai".into(), model_id: Some("m".into()), base_url: None, api_key: Some("k".into()), requests_per_minute: None },
        ),
        Err(crate::worker_bridge::WorkerError::PolicyDenied(_))
    ));
    let emb = w.embed(&["技術".to_string(), "ガバナンス".to_string()]).unwrap();
    assert_eq!(emb.vectors.len(), 2);
}

// ---------------------------------------------------------------- B2: capabilities contract parity

#[test]
fn server_capabilities_contract_matches_server_response() {
    // Exact shape produced by server/src/lectra_server/main.py `GET /v1/capabilities`.
    let raw = serde_json::json!({
        "api_version": "1.0",
        "schema_version": "1.0.0",
        "features": {"sync": true, "remote_asr": false, "remote_summarize": true, "search": true, "mcp": false, "drive_sync": false},
        "models": {"asr": ["x"], "llm": [], "embedding": []},
        "workers": [{"worker_id": "w1", "status": "online"}],
        "limits": {"max_audio_chunk_bytes": 26214400u64}
    });
    let caps: ServerCapabilities = serde_json::from_value(raw).unwrap();
    assert_eq!(caps.limits.max_audio_chunk_bytes, 26_214_400);
    assert!(caps.feature_enabled("sync"));
    assert!(!caps.feature_enabled("remote_asr"));
    assert!(!caps.feature_enabled("unknown"));
    let check = so::evaluate_capabilities(&caps, &["sync", "remote_asr", "search"]);
    assert!(check.compatible);
    assert_eq!(check.enabled_features, vec!["sync".to_string(), "search".to_string()]);
    assert_eq!(check.missing_features, vec!["remote_asr".to_string()]);

    // Round-trip keeps the server shape (map + limits).
    let back = serde_json::to_value(&caps).unwrap();
    assert_eq!(back["features"]["sync"], serde_json::json!(true));
    assert_eq!(back["limits"]["max_audio_chunk_bytes"], serde_json::json!(26_214_400u64));

    // Legacy list form is still accepted.
    let legacy: ServerCapabilities = serde_json::from_value(serde_json::json!({"api_version": "1.0", "features": ["sync"]})).unwrap();
    assert!(legacy.feature_enabled("sync"));
    let minimal: ServerCapabilities = serde_json::from_value(serde_json::json!({"api_version": "1.0"})).unwrap();
    assert_eq!(minimal.limits.max_audio_chunk_bytes, 0);
}

// ---------------------------------------------------------------- real-capture pipeline (headless)

#[test]
fn live_capture_persists_chunks_on_pause_and_stop_and_plays_back() {
    use crate::audio_capture::{parse_pcm_wav, CaptureSource};
    let dir = tempdir().unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());
    let s = state.start_recording("mic", None, vec![], Some(CaptureSource::Synthetic)).unwrap();

    let second = |rate: u32| -> Vec<f32> { (0..rate).map(|i| 0.3 * (i as f32 * 0.05).sin()).collect() };
    for _ in 0..35 {
        state.push_capture_samples(&second(48_000), 48_000, 1).unwrap();
    }
    assert_eq!(state.pause_recording().unwrap(), RecordingState::Paused);
    {
        let store = lock_store(&state);
        let chunks = store.list_audio_chunks(&s.session_id).unwrap();
        assert_eq!(chunks.len(), 2, "30 s chunk + flushed 5 s tail on pause");
        assert!(chunks.iter().all(|c| c.track_id == "mic" && c.sample_rate == 16_000 && c.channels == 1));
        assert!((store.get_session(&s.session_id).unwrap().duration_ms - 35_000).abs() <= 5);
    }
    // Discarded while paused.
    let _ = state.push_capture_samples(&second(16_000), 16_000, 1);
    state.resume_recording().unwrap();
    state.push_capture_samples(&second(16_000), 16_000, 1).unwrap();
    assert!(state.audio_level().history.iter().all(|l| (0.0..=1.0).contains(l)));
    assert!(!state.stop_recording_for("previous-zoom-session").unwrap());
    assert_eq!(state.recording_state(), RecordingState::Recording);
    assert!(state.stop_recording_for(&s.session_id).unwrap());
    assert_eq!(state.recording_state(), RecordingState::Idle);

    let store = lock_store(&state);
    let session = store.get_session(&s.session_id).unwrap();
    assert_eq!(session.recording_state, RecordingState::Finalized);
    assert!((session.duration_ms - 36_000).abs() <= 10, "{}", session.duration_ms);
    let chunks = store.list_audio_chunks(&s.session_id).unwrap();
    assert_eq!(chunks.len(), 3);
    assert!(chunks.iter().all(|c| store.verify_chunk(c).unwrap()));
    assert_eq!(store.recover_chunks_from_manifest(&s.session_id).unwrap().len(), 3);
    drop(store);

    let audio = state.read_session_audio(&s.session_id).unwrap();
    assert_eq!(audio.mime_type, "audio/wav");
    let pcm = parse_pcm_wav(&audio.bytes).unwrap();
    assert_eq!((pcm.sample_rate, pcm.channels), (16_000, 1));
    assert!((audio.duration_ms.unwrap() - 36_000).abs() <= 10);
    // The URI scheme serves the same bytes without writing an audio file.
    let prepared = state.prepare_session_audio(&s.session_id).unwrap();
    assert_eq!((prepared.bytes, prepared.damaged_chunks), (audio.bytes.len() as u64, 0));
    let get = |range: Option<&str>| {
        let mut request = tauri::http::Request::builder().uri(format!("lectra-audio://localhost/{}", s.session_id));
        if let Some(range) = range {
            request = request.header("range", range);
        }
        crate::commands::serve_playback(&state, &request.body(Vec::new()).unwrap())
    };
    let whole = get(None);
    assert_eq!(whole.status(), 200);
    assert!(whole.body() == &audio.bytes);
    let part = get(Some("bytes=959000-970000")); // across the first chunk boundary
    assert_eq!(part.status(), 206);
    assert_eq!(part.headers()["content-range"], format!("bytes 959000-970000/{}", audio.bytes.len()));
    assert!(part.body()[..] == audio.bytes[959_000..=970_000]);
    assert_eq!(get(Some(&format!("bytes={}-", audio.bytes.len()))).status(), 416);
    assert!(state.audio_level().history.iter().all(|&level| level == 0.0), "no capture after stop");
}

#[test]
#[ignore = "opens the real default input device (may trigger the macOS microphone prompt); run with --ignored"]
fn capture_start_failure_leaves_no_session_and_no_fake_recording() {
    let dir = tempdir().unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());
    // Without a microphone in CI the default device either works (then we stop it) or fails
    // with a clear error; in both cases nothing fake is left behind.
    match state.start_recording("dev", None, vec![], Some(crate::audio_capture::CaptureSource::DefaultInput)) {
        Ok(_) => {
            let _ = state.stop_recording();
        }
        Err(e) => {
            assert!(e.contains("could not start audio capture"), "{}", e);
            assert!(lock_store(&state).list_sessions().unwrap().is_empty());
            assert_eq!(state.recording_state(), RecordingState::Idle);
        }
    }
}

#[test]
fn read_session_audio_returns_imported_original_or_wav() {
    let dir = tempdir().unwrap();
    let src = tempdir().unwrap();
    let wav = crate::audio_capture::encode_wav_pcm16(&vec![0i16; 16_000], 16_000, 1);
    let path = src.path().join("lecture.wav");
    fs::write(&path, &wav).unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());
    let imported = state.import_audio_file(&path.to_string_lossy(), &ImportOptions::default()).unwrap();
    let audio = state.read_session_audio(&imported.session.session_id).unwrap();
    assert_eq!(audio.bytes, wav);
    assert_eq!(audio.duration_ms, Some(1_000));
}

// ---------------------------------------------------------------- M1 / M2

#[test]
fn chunk_paths_reject_traversal_and_unknown_extensions() {
    let dir = tempdir().unwrap();
    let store = LocalStore::open(dir.path()).unwrap();
    let s = store.create_session("t", SessionSource::Manual, None, vec![], RecordingState::Recording).unwrap();
    for bad_track in ["../../evil", "a/b", "", "x".repeat(33).as_str(), "trä"] {
        assert!(store.persist_audio_chunk(&s.session_id, bad_track, 0, 1, 16_000, 1, 0, "audio/wav", "wav", b"x").is_err(), "{}", bad_track);
    }
    for bad_ext in ["sh", "wav/../../x", "", "exe"] {
        assert!(store.persist_audio_chunk(&s.session_id, "mic", 0, 1, 16_000, 1, 0, "audio/wav", bad_ext, b"x").is_err(), "{}", bad_ext);
    }
    assert!(store.persist_audio_chunk("../../etc", "mic", 0, 1, 16_000, 1, 0, "audio/wav", "wav", b"x").is_err());
    assert!(store.list_audio_chunks(&s.session_id).unwrap().is_empty());
    let ok = store.persist_audio_chunk(&s.session_id, "mic_1-A", 0, 1, 16_000, 1, 0, "audio/wav", "WAV", b"x").unwrap();
    assert!(ok.relative_path.starts_with("audio/mic_1-A/") && ok.relative_path.ends_with(".wav"));
    // No stray temp files next to the chunk.
    let track_dir = store.session_dir(&s.session_id).join("audio/mic_1-A");
    assert_eq!(fs::read_dir(track_dir).unwrap().count(), 1);
}

#[test]
fn transcript_revision_save_is_transactional() {
    let dir = tempdir().unwrap();
    let store = LocalStore::open(dir.path()).unwrap();
    let s = store.create_session("t", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
    let chunk = store.persist_audio_chunk(&s.session_id, "remote", 0, 30_000, 16_000, 1, 0, "audio/wav", "wav", b"pcm").unwrap();
    let mut rev = simulated_asr_revision(&s.session_id, &[chunk.clone(), chunk]);
    // Duplicate segment id -> second INSERT fails mid-way.
    rev.segments[1].segment_id = rev.segments[0].segment_id.clone();
    assert!(store.save_transcript_revision(&rev, true).is_err());
    assert!(store.list_revisions(&s.session_id).unwrap().is_empty(), "no partial revision row");
    assert!(store.search_fulltext(&rev.segments[0].verbatim, 5).unwrap().is_empty(), "no orphan FTS rows");
    assert!(store.get_session(&s.session_id).unwrap().current_revision_id.is_none());
    let json = store.session_dir(&s.session_id).join("transcript").join(format!("{}.json", rev.revision_id));
    assert!(!json.exists());
}

// ---------------------------------------------------------------- M4 + exporter parity

#[test]
fn exports_cannot_target_any_part_of_the_data_dir_except_exports() {
    let dir = tempdir().unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());
    let sid = {
        let store = lock_store(&state);
        let s = store.create_session("Lec", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
        s.session_id
    };
    let opts = md_opts("md");
    for target in [
        dir.path().join("archive.sqlite3"),
        dir.path().join("models").join("x.md"),
        dir.path().join("new-protected-dir").join("deep").join("x.md"),
        dir.path().join("exports").join("..").join("archive.md"),
    ] {
        let e = state.write_export_file(&sid, &opts, Some(&target.to_string_lossy()), true).unwrap_err();
        assert!(e.contains("protected"), "{} -> {}", target.display(), e);
    }
    assert!(!dir.path().join("new-protected-dir").exists(), "check must run before create_dir_all");
    let ok = state
        .write_export_file(&sid, &opts, Some(&dir.path().join("exports").join("sub").join("a.md").to_string_lossy()), false)
        .unwrap();
    assert_eq!(ok.bytes, ok.bytes_written);
}

#[test]
fn csv_export_filler_and_repetition_removal_and_suggested_filename() {
    use crate::exporter::{collapse_repetitions, render_export, strip_fillers};
    assert_eq!(strip_fillers("えーと、今日は えー 技術の話です"), "今日は 技術の話です");
    assert_eq!(strip_fillers("あのー、うーん そうですね"), "そうですね");
    assert_eq!(strip_fillers("あの本は um, good"), "あの本は good");
    assert_eq!(collapse_repetitions("これは、これは重要です"), "これは重要です");
    assert_eq!(collapse_repetitions("the the point"), "the point");
    assert_eq!(collapse_repetitions("いろいろ まだまだ"), "いろいろ まだまだ");
    assert_eq!(collapse_repetitions("theme the"), "theme the");

    let dir = tempdir().unwrap();
    let store = LocalStore::open(dir.path()).unwrap();
    let s = store.create_session("Lec: 1", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
    let chunk = store.persist_audio_chunk(&s.session_id, "remote", 0, 30_000, 16_000, 1, 0, "audio/wav", "wav", b"pcm").unwrap();
    let mut rev = simulated_asr_revision(&s.session_id, &[chunk]);
    rev.segments[0].verbatim = "えーと、=SUM(A1) \"quoted\"".into();
    let opts = ExportOptions {
        format: "csv".into(),
        include_speaker: true,
        remove_fillers: true,
        filename_template: Some("{date}_{title}_notes".into()),
        ..Default::default()
    };
    let p = render_export(&s, Some(&rev), &[], &opts);
    assert!(p.content.starts_with("\u{feff}segment_id,start_ms,end_ms,start,end,speaker,text\r\n"));
    assert!(p.content.contains("\"'=SUM(A1) \"\"quoted\"\"\""), "{}", p.content);
    assert!(p.suggested_filename.ends_with("_Lec_ 1_notes.csv"), "{}", p.suggested_filename);
    assert_eq!(crate::exporter::file_extension("csv"), "csv");
}

// ---------------------------------------------------------------- B3 / M9 / M7

#[test]
fn duplicate_transcription_of_same_session_is_rejected() {
    let dir = tempdir().unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());
    state.transcribing.lock().unwrap().insert("sess-1".into());
    let e = state.transcribe_session("sess-1", "m", "auto").unwrap_err();
    assert!(e.contains("already running"), "{}", e);
}

#[test]
fn asr_idempotency_key_includes_model_quantization_digest_language_and_all_chunks() {
    use crate::commands::asr_job_key;

    let dir = tempdir().unwrap();
    let store = LocalStore::open(dir.path()).unwrap();
    let session = store.create_session("t", SessionSource::Manual, None, vec![], RecordingState::Finalized).unwrap();
    let sid = &session.session_id;
    for i in 0..2 {
        store.persist_audio_chunk(sid, "mic", i * 1000, (i + 1) * 1000, 16_000, 1, 0, "audio/wav", "wav", b"pcm").unwrap();
    }
    let mut chunks = store.list_audio_chunks(sid).unwrap();
    let key = asr_job_key(sid, "nano", "q8_0", "aaa", "ja", &chunks);
    for (model, quant, sha, lang) in [
        ("2b", "q8_0", "aaa", "ja"),
        ("nano", "q4_k", "aaa", "ja"),
        ("nano", "q8_0", "bbb", "ja"),
        ("nano", "q8_0", "aaa", "en"),
    ] {
        assert_ne!(key, asr_job_key(sid, model, quant, sha, lang, &chunks));
    }
    assert_eq!(key, asr_job_key(sid, "nano", "q8_0", "aaa", "ja", &chunks));
    chunks[0].sha256 = "different audio in the first chunk".into();
    assert_ne!(key, asr_job_key(sid, "nano", "q8_0", "aaa", "ja", &chunks));
}

#[cfg(unix)]
#[test]
fn worker_timeout_kills_the_whole_process_group() {
    let dir = tempdir().unwrap();
    let pid_file = dir.path().join("grandchild.pid");
    let script = format!("sleep 60 & echo $! > '{}'; read line; sleep 60", pid_file.display());
    let mut w = crate::worker_bridge::WorkerBridge::new(sh_worker(&script, 400, 0));
    assert!(w.call("health", serde_json::json!({})).is_err());
    let pid: i32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    let mut gone = false;
    for _ in 0..100 {
        // SAFETY: signal 0 only checks for existence.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            gone = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(gone, "grandchild {} survived the worker timeout", pid);
}

fn state_summary_copy(s: &crate::models::Summary) -> crate::models::Summary {
    crate::models::Summary { summary_id: uuid::Uuid::new_v4().to_string(), ..s.clone() }
}

/// Progress lines (`"event": "progress"`) reach the callback in order; the response is still the
/// result. Uses a tiny Python stand-in for the worker (skipped when Python is not installed).
#[test]
fn worker_bridge_forwards_progress_events_before_the_response() {
    let python = if cfg!(windows) { "python" } else { "python3" };
    if std::process::Command::new(python).arg("--version").output().is_err() {
        return;
    }
    let script = r###"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    rid = req["id"]
    for t in ["## 概", "## 概要"]:
        print(json.dumps({"id": rid, "event": "progress", "data": {"stage": "generate", "text": t}}), flush=True)
    print(json.dumps({"id": rid, "ok": True, "result": {"answer": "ok", "cited": ["C1"], "provider": "llamacpp", "model_id": "m"}}), flush=True)
"###;
    let mut w = crate::worker_bridge::WorkerBridge::new(WorkerConfig {
        program: python.into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        env: vec![],
        request_timeout_ms: 10_000,
        max_restarts: 0,
    });
    let mut seen: Vec<String> = Vec::new();
    let target = crate::worker_bridge::SummaryTarget {
        provider: "llamacpp".into(),
        model_id: Some("m".into()),
        base_url: Some("http://127.0.0.1:11434".into()),
        api_key: None,
        requests_per_minute: None,
    };
    let passages = vec![crate::worker_bridge::AnswerPassage { reference: "C1".into(), label: "x".into(), text: "y".into() }];
    let out = w
        .answer("q", &passages, &SessionPolicy::default(), &target, &[],None, &mut |d| {
            seen.push(d["text"].as_str().unwrap_or_default().to_string())
        })
        .unwrap();
    assert_eq!(seen, vec!["## 概", "## 概要"]);
    assert_eq!(out.cited, vec!["C1"]);
    w.shutdown();
}

/// Requests sent before a worker restart still count towards the provider's limit.
#[test]
fn worker_bridge_remembers_cloud_requests_across_restarts() {
    let python = if cfg!(windows) { "python" } else { "python3" };
    if std::process::Command::new(python).arg("--version").output().is_err() {
        return;
    }
    let script = r###"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    rid = req["id"]
    print(json.dumps({"id": rid, "event": "request_sent", "data": {"provider": "openai", "at": 1000.5}}), flush=True)
    print(json.dumps({"id": rid, "ok": True, "result": {"answer": json.dumps(req["params"]["rate_limit"]), "provider": "openai", "model_id": "m"}}), flush=True)
"###;
    let mut w = crate::worker_bridge::WorkerBridge::new(WorkerConfig {
        program: python.into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        env: vec![],
        request_timeout_ms: 10_000,
        max_restarts: 0,
    });
    let target = crate::worker_bridge::SummaryTarget {
        provider: "openai".into(),
        model_id: Some("m".into()),
        base_url: None,
        api_key: Some("k".into()),
        requests_per_minute: Some(6),
    };
    let mut ask = || {
        let out = w.answer("q", &[], &SessionPolicy::default(), &target, &[], None, &mut |_| {}).unwrap();
        w.reset();
        serde_json::from_str::<serde_json::Value>(&out.answer).unwrap()
    };
    assert_eq!(ask(), serde_json::json!({"per_minute": 6, "recent": []}));
    assert_eq!(ask(), serde_json::json!({"per_minute": 6, "recent": [1000.5]}));
}

// ---------------------------------------------------------------- built-in LLM (live)

/// End to end with the real llama.cpp runtime, a real GGUF and the Python worker (uv):
/// `LECTRA_TEST_HF_ENDPOINT=http://127.0.0.1:<port> cargo test -- --ignored builtin_llm_summary_live`
/// where the endpoint serves `unsloth/Qwen3.5-4B-GGUF/resolve/main/Qwen3.5-4B-Q4_K_M.gguf`.
#[test]
#[ignore]
fn builtin_llm_summary_live() {
    let endpoint = std::env::var("LECTRA_TEST_HF_ENDPOINT").expect("LECTRA_TEST_HF_ENDPOINT");
    let dir = tempdir().unwrap();
    let worker_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../worker");
    let state = AppState::with_app_dir(
        LocalStore::open(dir.path()).unwrap(),
        dir.path().to_path_buf(),
        WorkerConfig::for_app(&worker_dir, dir.path()),
        std::sync::Arc::new(crate::model_manager::HttpDownloader::default()),
    );
    state.llm.start_install().unwrap();
    state.models.set_hf_endpoint(&endpoint).unwrap();
    state.models.start_download("qwen3.5-4b-gguf", None, None, None).unwrap();
    let model = state.models.wait("qwen3.5-4b-gguf", std::time::Duration::from_secs(600)).unwrap();
    assert_eq!(model.state, crate::model_manager::ModelState::Installed, "{:?}", model.error);
    let runtime = state.llm.wait(std::time::Duration::from_secs(600));
    assert_eq!(runtime.state, crate::asr_runtime::RuntimeInstallState::Installed, "{:?}", runtime.error);

    let mut settings = state.get_app_settings().unwrap();
    settings.summary_engine = "builtin".into();
    settings.llm_model_id = "qwen3.5-4b-gguf".into();
    state.save_app_settings(&settings).unwrap();

    let self_test = state.run_model_self_test("qwen3.5-4b-gguf").unwrap();
    assert!(self_test.passed, "{:?}", self_test.reasons);

    let session = state.start_manual_recording("第3回 情報倫理", None, vec![]).unwrap();
    let sid = session.session_id.clone();
    state.stop_recording().unwrap();
    let lines = [
        "今日は個人情報保護法の基本的な考え方について説明します。",
        "個人情報とは、生存する個人を識別できる情報のことです。",
        "氏名だけでなく、顔写真やメールアドレスも含まれる場合があります。",
        "事業者は利用目的をできる限り特定し、本人に通知または公表する必要があります。",
        "来週までの課題として、身近なアプリのプライバシーポリシーを一つ読んで、利用目的を三つ書き出してください。",
        "提出は授業支援システムから、来週の月曜日正午までです。",
    ];
    let revision = TranscriptRevision {
        revision_id: Uuid::new_v4().to_string(),
        session_id: sid.clone(),
        parent_revision_id: None,
        created_at: Utc::now().to_rfc3339(),
        origin: TranscriptOrigin::Asr,
        model_id: Some("test".into()),
        model_revision: None,
        runtime: None,
        transcript_mode: TranscriptMode::Verbatim,
        segments: lines
            .iter()
            .enumerate()
            .map(|(i, text)| Segment {
                segment_id: Uuid::new_v4().to_string(),
                start_ms: i as i64 * 20_000,
                end_ms: i as i64 * 20_000 + 15_000,
                speaker_id: None,
                speaker_kind: "unknown".into(),
                language: Some("ja".into()),
                verbatim: (*text).into(),
                clean: None,
                edited: None,
                words: vec![],
            })
            .collect(),
    };
    lock_store(&state).save_transcript_revision(&revision, true).unwrap();

    for template in ["講義要約", "課題・試験情報"] {
        let started = std::time::Instant::now();
        let out = state.create_local_summary(&sid, template, true).unwrap();
        println!("--- {template} ({} ms)\n{}", started.elapsed().as_millis(), out.summary.markdown);
        assert!(!out.used_fallback, "{:?}", out.fallback_reason);
        assert_eq!(out.summary.provider, "llamacpp");
        assert!(!out.summary.citations.is_empty());
    }
    assert!(state.llm.server_running());
    state.llm.shutdown();
}

#[test]
fn retention_preserves_revisions_summaries_and_course_sessions() {
    let dir = tempdir().unwrap();
    let state = AppState::new(LocalStore::open(dir.path()).unwrap(), unavailable_worker());
    let course = lock_store(&state)
        .create_course("course", None, vec![])
        .unwrap();
    let sid = state
        .start_manual_recording("lecture", Some(course.course_id.clone()), vec![])
        .unwrap()
        .session_id;
    state
        .append_recording_chunk("remote", 0, 1000, 16000, 1, 0, "audio/wav", "wav", b"pcm")
        .unwrap();
    state.stop_recording().unwrap();
    let rev = {
        let store = lock_store(&state);
        assert!(store.update_course(&course.course_id, " ").is_err());
        assert_eq!(
            store
                .update_course(&course.course_id, " new ")
                .unwrap()
                .name,
            "new"
        );
        assert!(store.delete_course(&course.course_id).unwrap());
        let mut session = store.get_session(&sid).unwrap();
        assert!(session.course_id.is_none());
        session.ended_at = Some("2000-01-01T00:00:00Z".into());
        store.save_session(&session).unwrap();
        let rev = simulated_asr_revision(&sid, &store.list_audio_chunks(&sid).unwrap());
        store.save_transcript_revision(&rev, true).unwrap();
        rev
    };
    let summary = state
        .create_local_summary(&sid, "lecture_summary", false)
        .unwrap();
    let opts = md_opts("md");
    let preview = state.preview_export(&sid, &opts).unwrap();
    let first = state.chunk(&sid, &opts, 0, 1).unwrap();
    let rest = state.chunk(&sid, &opts, 1, usize::MAX).unwrap();
    assert!(first.has_more);
    assert!(!rest.has_more);
    assert_eq!(first.content + &rest.content, preview.content);
    {
        let store = lock_store(&state);
        assert_eq!(
            store.purge_expired_audio(0, None).unwrap().sessions_cleaned,
            0
        );
        assert_eq!(
            store
                .purge_expired_audio(1, Some(&sid))
                .unwrap()
                .sessions_cleaned,
            0
        );
        let report = store.purge_expired_audio(1, None).unwrap();
        assert_eq!(report.sessions_cleaned, 1);
        assert!(report.bytes_freed >= 3);
        assert!(store.list_audio_chunks(&sid).unwrap().is_empty());
        assert_eq!(
            store
                .get_transcript_revision(&rev.revision_id)
                .unwrap()
                .segments
                .len(),
            1
        );
        assert_eq!(
            store.list_summaries(&sid).unwrap()[0].summary_id,
            summary.summary.summary_id
        );
        store.delete_session(&sid, DeleteMode::Soft).unwrap();
        assert_eq!(store.list_deleted_sessions().unwrap().len(), 1);
        store.restore_deleted_session(&sid).unwrap();
        assert!(store.list_deleted_sessions().unwrap().is_empty());
    }
    state.delete_session(&sid, DeleteMode::Soft).unwrap();
    let cache = state.playback_cache_dir(&sid);
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("test.wav"), b"pcm").unwrap();
    assert_eq!(state.empty_trash().unwrap(), 1);
    assert!(!cache.exists());
    assert_eq!(state.empty_trash().unwrap(), 0);
}
