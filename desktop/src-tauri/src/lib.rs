mod messages;
pub mod asr_runtime;
mod crispasr_engine;
pub mod audio_capture;
pub mod audio_import;
pub mod auto_process;
pub mod chat;
mod chat_tools;
pub mod commands;
pub mod exporter;
pub mod llm_runtime;
pub mod local_summary;
mod live_recording;
mod moonshine;
mod opus_chunk;
mod playback_timeline;
mod python_runtime;
pub mod model_manager;
pub mod models;
pub mod permissions;
pub mod policy;
pub mod recorder;
pub mod session_audio;
pub mod settings;
pub mod storage;
pub mod sync_outbox;
pub mod worker_bridge;
pub mod secrets;
pub mod storage_location;
pub mod timetable;
pub mod zoom_auto;
pub mod zoom_join;
pub mod zoom_window;

#[cfg(test)]
mod tests_asr_runtime;
#[cfg(test)]
mod tests_auto_process;
#[cfg(test)]
mod tests_backend;
#[cfg(test)]
mod tests_model_manager;

use crate::commands::AppState;
use crate::storage::LocalStore;
use crate::worker_bridge::WorkerConfig;
use std::path::{Path, PathBuf};
use tauri::Manager;

const APP_IDENTIFIER: &str = "app.lectra.desktop";

/// Location of the Python worker. Packaged `.app`: `<Resources>/worker` (bundled `src/`,
/// `pyproject.toml` and vendored `lectra_core`). Dev builds: the source tree. Overridable via
/// `LECTRA_WORKER_DIR` / `LECTRA_WORKER_PROGRAM`. The worker is started lazily, so the app
/// launches and records even when Python/uv is not installed.
fn resolve_worker_dir(app: &tauri::App) -> PathBuf {
    let bundled = app
        .path()
        .resource_dir()
        .ok()
        .map(|d| d.join("worker"))
        .filter(|d| d.join("src").join("lectra_worker").is_dir());
    bundled.unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../worker")))
}

/// Per-user data directory candidates, best first. Never a path relative to the CWD (which is
/// `/` for a Finder-launched `.app`).
fn data_dir_candidates(app: &tauri::App) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(env) = std::env::var("LECTRA_DATA_DIR") {
        if !env.trim().is_empty() {
            out.push(PathBuf::from(env));
        }
    }
    if let Ok(d) = app.path().app_data_dir() {
        out.push(d);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        if cfg!(target_os = "macos") {
            out.push(home.join("Library").join("Application Support").join(APP_IDENTIFIER));
        } else if cfg!(target_os = "linux") {
            let xdg = std::env::var_os("XDG_DATA_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local").join("share"));
            out.push(xdg.join(APP_IDENTIFIER));
        }
        out.push(home.join(".lectra"));
    }
    out
}

/// Open the store in the first usable app folder. The database and recordings may live in a
/// user-chosen location recorded in `<app folder>/storage.json`. Returns (store, app folder).
fn open_store(candidates: &[PathBuf]) -> Result<(LocalStore, PathBuf), String> {
    let mut errors = Vec::new();
    for dir in candidates {
        let recordings = storage_location::recordings_dir(dir);
        let chosen = storage_location::read_pointer(dir).recordings_dir.is_some();
        if chosen && !recordings.is_dir() {
            return Err(unavailable_storage(&recordings));
        }
        match LocalStore::open(&recordings) {
            Ok(store) => return Ok((store, dir.clone())),
            Err(e) if chosen => return Err(format!("{}\n{e}", unavailable_storage(&recordings))),
            Err(e) => errors.push(format!("{}: {}", recordings.display(), e)),
        }
    }
    if errors.is_empty() {
        errors.push("no user data directory could be determined".into());
    }
    Err(errors.join("\n"))
}

fn unavailable_storage(path: &Path) -> String {
    format!(
        "保存先のフォルダが見つかりません。外付けドライブやネットワーク接続を確認し、Lectraを再起動してください。\nThe storage folder is unavailable. Reconnect the drive or network, then start Lectra again.\n{}",
        path.display()
    )
}

/// Fatal start-up error: tell the user with a native dialog instead of panicking.
fn fatal_startup_error(message: &str) -> ! {
    fatal_error(
        "Lectra could not open its local data store.\nLectra のローカルデータを開けませんでした。",
        message,
    )
}

fn fatal_error(headline: &str, message: &str) -> ! {
    let text = format!("{}\n\n{}", headline, policy::redact_log_message(message));
    eprintln!("{}", text);
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Lectra")
        .set_description(&text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
    std::process::exit(1);
}

fn worker_config(worker_dir: &Path, data_dir: &Path) -> WorkerConfig {
    WorkerConfig::for_app(worker_dir, data_dir)
}

pub fn run() {
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let (store, data_dir) = match open_store(&data_dir_candidates(app)) {
                Ok(v) => v,
                Err(e) => fatal_startup_error(&e),
            };
            let _ = sync_outbox::recover_in_flight(&store);
            let _ = store.recover_interrupted_jobs();
            let worker = worker_config(&resolve_worker_dir(app), &data_dir);
            if let Err(e) = settings::migrate_to_builtin_llm(&store) {
                eprintln!("[lectra] settings migration skipped: {e}");
            }
            let state = AppState::with_app_dir(
                store,
                data_dir.clone(),
                worker,
                std::sync::Arc::new(model_manager::HttpDownloader::default()),
            );
            // Old copies of moved locations are deleted only now, after the new ones opened.
            let recordings_dir = storage_location::recordings_dir(&data_dir);
            storage_location::run_cleanup(&data_dir, &recordings_dir, state.models.models_dir());
            if let Err(e) = state.asr_runtime.update_on_startup() {
                eprintln!("[lectra] CrispASR update check failed: {e}");
            }
            app.manage(state);
            let cleanup = app.handle().clone();
            std::thread::Builder::new().name("lectra-retention".into()).spawn(move || {
                let state = cleanup.state::<AppState>();
                if let Err(e) = state.cleanup_audio() { eprintln!("Audio retention: {e}"); }
                state.drop_redundant_playback_caches();
            })?;
            let handle = app.handle().clone();
            std::thread::Builder::new()
                .name("lectra-zoom-auto".into())
                .spawn(move || zoom_auto::run_loop(handle))?;
            Ok(())
        })
        .register_asynchronous_uri_scheme_protocol("lectra-audio", |ctx, request, responder| {
            let handle = ctx.app_handle().clone();
            // File IO off the WebView thread; ranges are capped so each response stays small.
            tauri::async_runtime::spawn_blocking(move || {
                let state = handle.state::<AppState>();
                responder.respond(commands::serve_playback(&state, &request));
            });
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_sessions,
            commands::list_courses,
            commands::create_course,
            commands::start_manual_recording,
            commands::pause_recording,
            commands::resume_recording,
            commands::append_recording_chunk,
            commands::stop_recording,
            commands::get_recording_state,
            commands::get_active_recording_session_id,
            commands::get_audio_level,
            commands::get_audio_level_report,
            moonshine::moonshine_models,
            moonshine::download_moonshine,
            moonshine::manage_moonshine,
            live_recording::poll_live_transcript,
            live_recording::ask_live_recording,
            commands::read_session_audio_wav,
            commands::read_session_audio,
            commands::prepare_session_audio,
            commands::pick_audio_file,
            commands::pick_folder,
            commands::get_storage_locations,
            commands::change_storage_location,
            commands::pick_export_path,
            commands::import_audio_file,
            commands::update_session_policy,
            commands::update_session_metadata,
            commands::delete_session,
            commands::get_transcript_revision,
            commands::list_revisions,
            commands::save_manual_edit,
            commands::restore_transcript_revision,
            commands::transcribe_session,
            commands::list_summaries,
            commands::create_local_summary,
            commands::delete_summary,
            commands::get_llm_runtime_status,
            commands::start_llm_runtime_install,
            commands::cancel_llm_runtime_install,
            commands::open_help_link,
            commands::list_cloud_api_keys,
            commands::set_cloud_api_key,
            commands::delete_cloud_api_key,
            commands::search_fulltext,
            chat::ask_lectures,
            chat::list_chat_sessions,
            chat::get_chat_session,
            chat::create_chat_session,
            chat::update_chat_session,
            chat::append_chat_message,
            chat::delete_chat_session,
            commands::list_jobs,
            commands::delete_job,
            commands::clear_finished_jobs,
            commands::enqueue_local_job,
            commands::preview_export_chunk,
            commands::run_audio_retention_cleanup,
            commands::update_course,
            commands::delete_course,
            commands::list_deleted_sessions,
            commands::restore_session,
            commands::empty_trash,
            commands::cancel_chat_stream,
            commands::cancel_session_summary,
            commands::cancel_session_transcription,
            commands::retry_job,
            commands::test_cloud_llm_connection,
            commands::preview_export,
            commands::write_export_file,
            commands::get_app_settings,
            commands::save_app_settings,
            commands::list_sync_outbox,
            commands::resolve_sync_conflict,
            commands::switch_sync_owner,
            commands::evaluate_server_capabilities,
            python_runtime::install_python_runtime,
            commands::worker_status,
            commands::worker_health,
            commands::worker_reset,
            commands::get_environment_precheck,
            commands::list_models,
            commands::start_model_download,
            commands::get_model_download_status,
            commands::cancel_model_download,
            commands::verify_model,
            commands::delete_model,
            commands::run_model_self_test,
            commands::detect_asr_runtime,
            commands::start_asr_runtime_install,
            commands::get_asr_runtime_status,
            commands::cancel_asr_runtime_install,
            commands::run_asr_runtime_self_test,
            commands::complete_onboarding,
            commands::request_microphone_permission,
            commands::request_audio_capture_permission,
            commands::request_screen_recording_permission,
            commands::request_accessibility_permission,
            commands::open_privacy_settings,
            commands::detect_zoom_meeting,
            commands::get_timetable_summary,
            commands::pick_and_import_timetable,
            commands::import_timetable_json,
            commands::clear_timetable,
            commands::open_timetable_url,
            commands::vc_runtime_missing,
            commands::open_vc_runtime_download,
            commands::test_zoom_auto_join,
        ])
        .build(tauri::generate_context!());
    match result {
        Ok(app) => app.run(|handle, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                handle.state::<AppState>().crispasr.shutdown();
                handle.state::<AppState>().llm.shutdown();
            }
        }),
        Err(e) => fatal_error("Lectra failed to start.\nLectra を起動できませんでした。", &e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::exporter::{render_export, ExportOptions};
    use super::models::*;
    use super::policy::{assert_allowed, redact_log_message, PolicyAction};
    use super::recorder::{RecordingController, ZoomDetectorAction, ZoomMeetingEvent};
    use super::storage::LocalStore;
    use chrono::Utc;
    use tempfile::tempdir;
    use uuid::Uuid;

    #[test]
    fn standalone_offline_lifecycle_and_verbatim_restore() {
        let dir = tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();

        let course = store
            .create_course("科学技術社会論", Some("STS101"), vec!["lecture".into()])
            .unwrap();
        let session = store
            .create_session(
                "第10回 ガバナンス",
                SessionSource::Manual,
                Some(course.course_id),
                vec!["lecture".into()],
                RecordingState::Recording,
            )
            .unwrap();
        assert!(!session.policy.server_sync_allowed);
        assert!(!session.policy.cloud_ai_allowed);

        // Persist audio chunk atomically and verify crash recovery
        let chunk = store
            .persist_audio_chunk(
                &session.session_id,
                "remote",
                0,
                30_000,
                16_000,
                1,
                0,
                "audio/flac",
                "flac",
                b"dummy-flac-frame-data",
            )
            .unwrap();
        let recovered = store.recover_chunks_from_manifest(&session.session_id).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].sha256, chunk.sha256);

        // Save immutable original verbatim ASR revision
        let orig_seg_id = Uuid::new_v4().to_string();
        let orig_rev = TranscriptRevision {
            revision_id: Uuid::new_v4().to_string(),
            session_id: session.session_id.clone(),
            parent_revision_id: None,
            created_at: Utc::now().to_rfc3339(),
            origin: TranscriptOrigin::Asr,
            model_id: Some("cohere-transcribe-2.0".into()),
            model_revision: Some("v2.0".into()),
            runtime: Some("mlx-audio".into()),
            transcript_mode: TranscriptMode::Verbatim,
            segments: vec![Segment {
                segment_id: orig_seg_id.clone(),
                start_ms: 0,
                end_ms: 5_000,
                speaker_id: None,
                speaker_kind: "unknown".into(),
                language: Some("ja".into()),
                verbatim: "えーと、技術ガバナンスと課題について説明します。".into(),
                clean: None,
                edited: None,
                words: vec![],
            }],
        };
        store.save_transcript_revision(&orig_rev, true).unwrap();

        // Immutability check: re-saving same revision fails with conflict
        assert!(store.save_transcript_revision(&orig_rev, false).is_err());

        // Japanese fulltext search (both trigram >= 3 chars and short term 2 chars)
        let hits_long = store.search_fulltext("技術ガバナンス", 10).unwrap();
        assert_eq!(hits_long.len(), 1);
        let hits_short = store.search_fulltext("課題", 10).unwrap();
        assert_eq!(hits_short.len(), 1);

        // Derived manual edit keeps original intact and allows restoring original verbatim
        let edited_rev = store
            .create_edited_revision(
                &orig_rev.revision_id,
                &[(orig_seg_id, "技術ガバナンスと課題について説明します。".into())],
            )
            .unwrap();
        assert_eq!(
            store.get_session(&session.session_id).unwrap().current_revision_id.as_deref(),
            Some(edited_rev.revision_id.as_str())
        );
        store
            .restore_revision(&session.session_id, &orig_rev.revision_id)
            .unwrap();
        assert_eq!(
            store.get_session(&session.session_id).unwrap().current_revision_id.as_deref(),
            Some(orig_rev.revision_id.as_str())
        );

        // Export preview & SRT timestamp override warning
        let loaded_session = store.get_session(&session.session_id).unwrap();
        let preview = render_export(
            &loaded_session,
            Some(&orig_rev),
            &[],
            &ExportOptions {
                format: "srt".into(),
                include_transcript: true,
                include_summary: false,
                include_metadata: false,
                timestamp_style: "none".into(),
                include_speaker: false,
                use_edited_if_available: true,
                ..Default::default()
            },
        );
        assert!(!preview.warnings.is_empty());
        assert!(preview.content.contains("00:00:00,000 --> 00:00:05,000"));
    }

    #[test]
    fn job_idempotency_policy_guard_and_zoom_reconnect_grace() {
        let dir = tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        let session = store
            .create_session("Zoom Lecture", SessionSource::Zoom, None, vec![], RecordingState::Idle)
            .unwrap();

        let j1 = store
            .enqueue_job("asr-key-1", &session.session_id, JobKind::Asr, None, ExecutionTarget::Local)
            .unwrap();
        let j2 = store
            .enqueue_job("asr-key-1", &session.session_id, JobKind::Asr, None, ExecutionTarget::Local)
            .unwrap();
        assert_eq!(j1.job_id, j2.job_id);

        // Policy denies all external actions by default
        assert!(assert_allowed(&session.policy, PolicyAction::CloudAi).is_err());
        assert!(assert_allowed(&session.policy, PolicyAction::ServerSync).is_err());
        assert!(assert_allowed(&session.policy, PolicyAction::McpExpose).is_err());

        // Diagnostic log redaction
        let redacted = redact_log_message("auth failed api_key=sk-1234567890 token=lct_secret");
        assert!(!redacted.contains("sk-1234567890"));
        assert!(!redacted.contains("lct_secret"));

        // Zoom detector: SDK unavailable falls back to manual; reconnect grace prevents double session
        let mut ctrl = RecordingController::default();
        let join_ev = ZoomMeetingEvent {
            meeting_id: "m-100".into(),
            title: Some("CS101".into()),
            in_meeting: true,
            recording_permitted: true,
            timestamp_ms: 1_000,
        };
        assert!(matches!(
            ctrl.handle_zoom_event(&join_ev),
            ZoomDetectorAction::FallbackToManual { .. }
        ));

        ctrl.set_sdk_available(true);
        ctrl.set_auto_record(true);
        assert!(matches!(
            ctrl.handle_zoom_event(&join_ev),
            ZoomDetectorAction::StartNewSession { .. }
        ));
        ctrl.start_manual(session.session_id.clone()).unwrap();
        // Duplicate join event is ignored
        assert_eq!(ctrl.handle_zoom_event(&join_ev), ZoomDetectorAction::NoOp);

        // Short disconnect (10s < 30s grace) pauses then resumes same session
        let leave_ev = ZoomMeetingEvent {
            in_meeting: false,
            timestamp_ms: 10_000,
            ..join_ev.clone()
        };
        assert!(matches!(
            ctrl.handle_zoom_event(&leave_ev),
            ZoomDetectorAction::PauseForReconnectGrace { .. }
        ));
        let rejoin_ev = ZoomMeetingEvent {
            in_meeting: true,
            timestamp_ms: 20_000,
            ..join_ev
        };
        assert!(matches!(
            ctrl.handle_zoom_event(&rejoin_ev),
            ZoomDetectorAction::ResumeCurrentSession { .. }
        ));
    }
}
