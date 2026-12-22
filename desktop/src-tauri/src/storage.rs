use crate::chat::{
    ChatCitation, ChatNote, ChatSessionDetail, ChatSessionSummary, StoredChatMessage,
};
use crate::models::{
    AudioChunk, Course, DeleteMode, DeletionReport, ExecutionTarget, Job, JobErrorEntry, JobKind,
    JobStatus, RecordingManifest, RecordingState, RevisionInfo, SearchHit, Segment,
    SessionMetadata, SessionMetadataPatch, SessionPolicy, SessionSource, Summary, TranscriptMode,
    TranscriptOrigin, TranscriptRevision, SCHEMA_VERSION,
};
use std::io::{Read, Write};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Conflict: {0}")]
    Conflict(String),
    #[error("Invalid input: {0}")]
    Invalid(String),
}

pub type StorageResult<T> = Result<T, StorageError>;

pub struct LocalStore {
    data_dir: PathBuf,
    conn: Connection,
    device_id: String,
}

impl LocalStore {
    pub fn open(data_dir: impl AsRef<Path>) -> StorageResult<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        fs::create_dir_all(data_dir.join("recordings"))?;
        fs::create_dir_all(data_dir.join("exports"))?;

        let db_path = data_dir.join("archive.sqlite3");
        let conn = Connection::open(&db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        Self::migrate(&conn)?;
        let device_id = Self::ensure_local_device(&conn)?;

        Ok(Self {
            data_dir,
            conn,
            device_id,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Fold the WAL into the main database file (before copying it elsewhere).
    pub fn checkpoint(&self) -> StorageResult<()> {
        self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    fn migrate(conn: &Connection) -> StorageResult<()> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS devices (
                device_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                platform TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS courses (
                course_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                code TEXT,
                tags_json TEXT NOT NULL,
                default_policy_json TEXT NOT NULL,
                export_preset_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                device_id TEXT NOT NULL,
                source TEXT NOT NULL,
                title TEXT NOT NULL,
                course_id TEXT,
                started_at TEXT NOT NULL,
                ended_at TEXT,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                recording_state TEXT NOT NULL,
                tags_json TEXT NOT NULL,
                policy_json TEXT NOT NULL,
                version INTEGER NOT NULL DEFAULT 1,
                current_revision_id TEXT,
                deleted_at TEXT
            );

            CREATE TABLE IF NOT EXISTS audio_chunks (
                chunk_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                track_id TEXT NOT NULL,
                start_ms INTEGER NOT NULL,
                end_ms INTEGER NOT NULL,
                sha256 TEXT NOT NULL,
                bytes INTEGER NOT NULL,
                mime_type TEXT NOT NULL,
                sample_rate INTEGER NOT NULL,
                channels INTEGER NOT NULL,
                gap_before_ms INTEGER NOT NULL DEFAULT 0,
                relative_path TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(session_id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS transcript_revisions (
                revision_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                parent_revision_id TEXT,
                created_at TEXT NOT NULL,
                origin TEXT NOT NULL,
                model_id TEXT,
                model_revision TEXT,
                runtime TEXT,
                transcript_mode TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(session_id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS segments (
                segment_id TEXT PRIMARY KEY,
                revision_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                start_ms INTEGER NOT NULL,
                end_ms INTEGER NOT NULL,
                speaker_id TEXT,
                speaker_kind TEXT NOT NULL,
                language TEXT,
                verbatim TEXT NOT NULL,
                clean TEXT,
                edited TEXT,
                words_json TEXT NOT NULL,
                FOREIGN KEY (revision_id) REFERENCES transcript_revisions(revision_id) ON DELETE CASCADE
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS segments_fts USING fts5(
                segment_id UNINDEXED,
                revision_id UNINDEXED,
                session_id UNINDEXED,
                body,
                tokenize = 'trigram'
            );

            CREATE TABLE IF NOT EXISTS summaries (
                summary_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                revision_id TEXT NOT NULL,
                created_at TEXT NOT NULL,
                provider TEXT NOT NULL,
                model_id TEXT NOT NULL,
                template_id TEXT NOT NULL,
                markdown TEXT NOT NULL,
                citations_json TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(session_id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS jobs (
                job_id TEXT PRIMARY KEY,
                idempotency_key TEXT NOT NULL UNIQUE,
                session_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                input_revision_id TEXT,
                status TEXT NOT NULL,
                execution_target TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                progress REAL,
                result_ref TEXT,
                error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sync_outbox (
                outbox_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                entity_type TEXT NOT NULL,
                entity_id TEXT NOT NULL,
                payload_hash TEXT NOT NULL,
                status TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_retry_at TEXT,
                last_error TEXT,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS connector_bindings (
                binding_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                connector_kind TEXT NOT NULL,
                account_id TEXT NOT NULL,
                external_file_id TEXT,
                last_synced_revision_id TEXT,
                sync_owner TEXT NOT NULL DEFAULT 'desktop',
                status TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        )?;

        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
            params![Utc::now().to_rfc3339()],
        )?;

        // v2: local settings, outbox scheduling/conflict columns, connector remote versions.
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS app_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        )?;
        Self::ensure_column(conn, "sync_outbox", "target", "TEXT NOT NULL DEFAULT 'server'")?;
        Self::ensure_column(conn, "sync_outbox", "revision_id", "TEXT")?;
        Self::ensure_column(conn, "sync_outbox", "base_remote_version", "TEXT")?;
        Self::ensure_column(conn, "sync_outbox", "updated_at", "TEXT")?;
        Self::ensure_column(conn, "sync_outbox", "resolution", "TEXT")?;
        Self::ensure_column(conn, "connector_bindings", "last_remote_version", "TEXT")?;
        Self::ensure_column(conn, "connector_bindings", "last_error", "TEXT")?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (2, ?1)",
            params![Utc::now().to_rfc3339()],
        )?;

        // v3: persistent AI chat sessions and messages for resume support.
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS chat_sessions (
                chat_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                course_id TEXT,
                provider TEXT NOT NULL DEFAULT 'local',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chat_messages (
                message_id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                thinking TEXT,
                citations_json TEXT NOT NULL DEFAULT '[]',
                note_json TEXT,
                model_label TEXT,
                created_at TEXT NOT NULL,
                FOREIGN KEY (chat_id) REFERENCES chat_sessions(chat_id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_chat_messages_chat_id
                ON chat_messages(chat_id, created_at);
            "#,
        )?;
        Self::ensure_column(conn, "chat_messages", "stats_json", "TEXT")?;
        Self::ensure_column(conn, "jobs", "error_history_json", "TEXT NOT NULL DEFAULT '[]'")?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (3, ?1)",
            params![Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> StorageResult<()> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
        let exists = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|name| name == column);
        if !exists {
            conn.execute_batch(&format!("ALTER TABLE {} ADD COLUMN {} {};", table, column, decl))?;
        }
        Ok(())
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn schema_version(&self) -> StorageResult<i64> {
        Ok(self
            .conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r.get(0))?)
    }

    fn ensure_local_device(conn: &Connection) -> StorageResult<String> {
        let existing: Option<String> = conn
            .query_row("SELECT device_id FROM devices LIMIT 1", [], |r| r.get(0))
            .optional()?;
        if let Some(id) = existing {
            return Ok(id);
        }
        let id = Uuid::new_v4().to_string();
        let platform = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "linux"
        };
        conn.execute(
            "INSERT INTO devices (device_id, name, platform, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![id, "Lectra Local Device", platform, Utc::now().to_rfc3339()],
        )?;
        Ok(id)
    }

    pub fn create_course(
        &self,
        name: &str,
        code: Option<&str>,
        tags: Vec<String>,
    ) -> StorageResult<Course> {
        let now = Utc::now().to_rfc3339();
        let course = Course {
            course_id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            code: code.map(|s| s.to_string()),
            tags,
            default_policy: SessionPolicy::default(),
            export_preset_id: Some("notebooklm".to_string()),
            created_at: now.clone(),
            updated_at: now,
        };
        self.conn.execute(
            "INSERT INTO courses (course_id, name, code, tags_json, default_policy_json, export_preset_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                course.course_id,
                course.name,
                course.code,
                serde_json::to_string(&course.tags)?,
                serde_json::to_string(&course.default_policy)?,
                course.export_preset_id,
                course.created_at,
                course.updated_at
            ],
        )?;
        Ok(course)
    }

    pub fn list_courses(&self) -> StorageResult<Vec<Course>> {
        let mut stmt = self.conn.prepare(
            "SELECT course_id, name, code, tags_json, default_policy_json, export_preset_id, created_at, updated_at
             FROM courses ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let tags_json: String = row.get(3)?;
            let policy_json: String = row.get(4)?;
            Ok(Course {
                course_id: row.get(0)?,
                name: row.get(1)?,
                code: row.get(2)?,
                tags: serde_json::from_str(&tags_json).unwrap_or_default(),
                default_policy: serde_json::from_str(&policy_json).unwrap_or_default(),
                export_preset_id: row.get(5)?,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
    }

    pub fn create_session(
        &self,
        title: &str,
        source: SessionSource,
        course_id: Option<String>,
        tags: Vec<String>,
        recording_state: RecordingState,
    ) -> StorageResult<SessionMetadata> {
        let session = SessionMetadata {
            schema_version: SCHEMA_VERSION.to_string(),
            session_id: Uuid::new_v4().to_string(),
            device_id: self.device_id.clone(),
            source,
            title: title.to_string(),
            course_id,
            started_at: Utc::now().to_rfc3339(),
            ended_at: None,
            duration_ms: 0,
            recording_state,
            tags,
            policy: SessionPolicy::default(),
            version: 1,
            current_revision_id: None,
        };
        self.save_session(&session)?;
        self.init_session_dirs(&session.session_id)?;
        Ok(session)
    }

    pub fn save_session(&self, session: &SessionMetadata) -> StorageResult<()> {
        self.conn.execute(
            "INSERT INTO sessions
             (session_id, device_id, source, title, course_id, started_at, ended_at, duration_ms, recording_state, tags_json, policy_json, version, current_revision_id, deleted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL)
             ON CONFLICT(session_id) DO UPDATE SET
                device_id = excluded.device_id,
                source = excluded.source,
                title = excluded.title,
                course_id = excluded.course_id,
                started_at = excluded.started_at,
                ended_at = excluded.ended_at,
                duration_ms = excluded.duration_ms,
                recording_state = excluded.recording_state,
                tags_json = excluded.tags_json,
                policy_json = excluded.policy_json,
                version = excluded.version,
                current_revision_id = excluded.current_revision_id",
            params![
                session.session_id,
                session.device_id,
                serde_json::to_string(&session.source)?.trim_matches('"'),
                session.title,
                session.course_id,
                session.started_at,
                session.ended_at,
                session.duration_ms,
                serde_json::to_string(&session.recording_state)?.trim_matches('"'),
                serde_json::to_string(&session.tags)?,
                serde_json::to_string(&session.policy)?,
                session.version,
                session.current_revision_id
            ],
        )?;
        Ok(())
    }

    pub fn get_session(&self, session_id: &str) -> StorageResult<SessionMetadata> {
        self.conn
            .query_row(
                "SELECT session_id, device_id, source, title, course_id, started_at, ended_at, duration_ms, recording_state, tags_json, policy_json, version, current_revision_id
                 FROM sessions WHERE session_id = ?1 AND deleted_at IS NULL",
                params![session_id],
                Self::row_to_session,
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("session {}", session_id)))
    }

    pub fn list_sessions(&self) -> StorageResult<Vec<SessionMetadata>> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, device_id, source, title, course_id, started_at, ended_at, duration_ms, recording_state, tags_json, policy_json, version, current_revision_id
             FROM sessions WHERE deleted_at IS NULL ORDER BY started_at DESC",
        )?;
        let rows = stmt.query_map([], Self::row_to_session)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
    }

    fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionMetadata> {
        let source_raw: String = row.get(2)?;
        let state_raw: String = row.get(8)?;
        let tags_json: String = row.get(9)?;
        let policy_json: String = row.get(10)?;
        Ok(SessionMetadata {
            schema_version: SCHEMA_VERSION.to_string(),
            session_id: row.get(0)?,
            device_id: row.get(1)?,
            source: serde_json::from_str(&format!("\"{}\"", source_raw))
                .unwrap_or(SessionSource::Manual),
            title: row.get(3)?,
            course_id: row.get(4)?,
            started_at: row.get(5)?,
            ended_at: row.get(6)?,
            duration_ms: row.get(7)?,
            recording_state: serde_json::from_str(&format!("\"{}\"", state_raw))
                .unwrap_or(RecordingState::Idle),
            tags: serde_json::from_str(&tags_json).unwrap_or_default(),
            policy: serde_json::from_str(&policy_json).unwrap_or_default(),
            version: row.get(11)?,
            current_revision_id: row.get(12)?,
        })
    }

    pub fn session_dir(&self, session_id: &str) -> PathBuf {
        self.data_dir.join("recordings").join(session_id)
    }

    fn init_session_dirs(&self, session_id: &str) -> StorageResult<()> {
        let base = self.session_dir(session_id);
        fs::create_dir_all(base.join("audio"))?;
        fs::create_dir_all(base.join("transcript"))?;
        fs::create_dir_all(base.join("summaries"))?;
        Ok(())
    }

    /// Validated `audio/<track_id>/<chunk_id>.<ext>` path that is guaranteed to stay inside the
    /// session directory (M1 path traversal guard). Creates the track directory.
    fn chunk_path(&self, session_id: &str, track_id: &str, chunk_id: &str, ext: &str) -> StorageResult<(String, PathBuf)> {
        validate_session_id(session_id)?;
        validate_track_id(track_id)?;
        let ext = validate_audio_ext(ext)?;
        let session_dir = self.session_dir(session_id);
        let rel_path = format!("audio/{}/{}.{}", track_id, chunk_id, ext);
        let full_path = session_dir.join(&rel_path);
        let parent = full_path
            .parent()
            .ok_or_else(|| StorageError::Invalid("chunk path has no parent".into()))?
            .to_path_buf();
        fs::create_dir_all(&parent)?;
        let root = fs::canonicalize(&session_dir)?;
        let resolved_parent = fs::canonicalize(&parent)?;
        if !resolved_parent.starts_with(&root) {
            return Err(StorageError::Invalid(format!(
                "audio chunk path escapes the session directory: {}",
                rel_path
            )));
        }
        Ok((rel_path, full_path))
    }

    /// Persist an audio chunk and atomically update manifest.json (SPEC-01 §3.3).
    /// The chunk file is fsynced before the atomic rename (M2) and the session's
    /// `duration_ms` is advanced to the chunk end.
    #[allow(clippy::too_many_arguments)]
    pub fn persist_audio_chunk(
        &self,
        session_id: &str,
        track_id: &str,
        start_ms: i64,
        end_ms: i64,
        sample_rate: i32,
        channels: i32,
        gap_before_ms: i64,
        mime_type: &str,
        ext: &str,
        bytes: &[u8],
    ) -> StorageResult<AudioChunk> {
        if end_ms < start_ms || start_ms < 0 {
            return Err(StorageError::Invalid("chunk interval must satisfy 0 <= start_ms <= end_ms".into()));
        }
        self.get_session(session_id)?;
        let chunk_id = Uuid::new_v4().to_string();
        let (rel_path, full_path) = self.chunk_path(session_id, track_id, &chunk_id, ext)?;

        // Write temp file, fsync, then atomically rename: no half-written chunks on power loss.
        write_file_durable(&full_path, bytes)?;

        let sha256 = sha256_hex(bytes);

        let chunk = AudioChunk {
            chunk_id: chunk_id.clone(),
            session_id: session_id.to_string(),
            track_id: track_id.to_string(),
            start_ms,
            end_ms,
            sha256,
            bytes: bytes.len() as i64,
            mime_type: mime_type.to_string(),
            sample_rate,
            channels,
            gap_before_ms,
            relative_path: rel_path,
        };

        self.conn.execute(
            "INSERT INTO audio_chunks
             (chunk_id, session_id, track_id, start_ms, end_ms, sha256, bytes, mime_type, sample_rate, channels, gap_before_ms, relative_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                chunk.chunk_id,
                chunk.session_id,
                chunk.track_id,
                chunk.start_ms,
                chunk.end_ms,
                chunk.sha256,
                chunk.bytes,
                chunk.mime_type,
                chunk.sample_rate,
                chunk.channels,
                chunk.gap_before_ms,
                chunk.relative_path
            ],
        )?;
        self.conn.execute(
            "UPDATE sessions SET duration_ms = MAX(duration_ms, ?1) WHERE session_id = ?2",
            params![end_ms, session_id],
        )?;

        self.write_manifest_atomic(session_id, sample_rate, channels)?;
        Ok(chunk)
    }

    pub fn list_audio_chunks(&self, session_id: &str) -> StorageResult<Vec<AudioChunk>> {
        let mut stmt = self.conn.prepare(
            "SELECT chunk_id, session_id, track_id, start_ms, end_ms, sha256, bytes, mime_type, sample_rate, channels, gap_before_ms, relative_path
             FROM audio_chunks WHERE session_id = ?1 ORDER BY start_ms ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            Ok(AudioChunk {
                chunk_id: row.get(0)?,
                session_id: row.get(1)?,
                track_id: row.get(2)?,
                start_ms: row.get(3)?,
                end_ms: row.get(4)?,
                sha256: row.get(5)?,
                bytes: row.get(6)?,
                mime_type: row.get(7)?,
                sample_rate: row.get(8)?,
                channels: row.get(9)?,
                gap_before_ms: row.get(10)?,
                relative_path: row.get(11)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
    }

    pub fn write_manifest_atomic(
        &self,
        session_id: &str,
        sample_rate: i32,
        channels: i32,
    ) -> StorageResult<PathBuf> {
        let session = self.get_session(session_id)?;
        let chunks = self.list_audio_chunks(session_id)?;
        let manifest = RecordingManifest {
            schema_version: SCHEMA_VERSION.to_string(),
            session_id: session_id.to_string(),
            recording_state: session.recording_state,
            sample_rate,
            channels,
            chunks,
            updated_at: Utc::now().to_rfc3339(),
        };
        let manifest_path = self.session_dir(session_id).join("manifest.json");
        write_file_durable(&manifest_path, &serde_json::to_vec_pretty(&manifest)?)?;
        Ok(manifest_path)
    }

    /// Recover finalized chunks after an unexpected crash, verifying SHA-256 integrity.
    pub fn recover_chunks_from_manifest(&self, session_id: &str) -> StorageResult<Vec<AudioChunk>> {
        let manifest_path = self.session_dir(session_id).join("manifest.json");
        if !manifest_path.exists() {
            return Ok(vec![]);
        }
        let manifest: RecordingManifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        let mut verified = Vec::new();
        for chunk in manifest.chunks {
            let file_path = self.session_dir(session_id).join(&chunk.relative_path);
            if !file_path.exists() {
                continue;
            }
            let bytes = fs::read(&file_path)?;
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            if hex::encode(hasher.finalize()) == chunk.sha256 {
                verified.push(chunk);
            }
        }
        Ok(verified)
    }

    /// Append an immutable transcript revision (original verbatim is never mutated).
    pub fn save_transcript_revision(
        &self,
        revision: &TranscriptRevision,
        set_current: bool,
    ) -> StorageResult<()> {
        self.save_revision(revision, set_current, None)
    }

    pub(crate) fn finish_asr_job(
        &self,
        job_id: &str,
        revision: &TranscriptRevision,
        set_current: bool,
    ) -> StorageResult<Job> {
        self.save_revision(revision, set_current, Some(job_id))?;
        self.get_job(job_id)
    }

    fn save_revision(
        &self,
        revision: &TranscriptRevision,
        set_current: bool,
        asr_job_id: Option<&str>,
    ) -> StorageResult<()> {
        let exists: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM transcript_revisions WHERE revision_id = ?1",
                params![revision.revision_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if exists {
            return Err(StorageError::Conflict(format!(
                "transcript revision {} is immutable and already exists",
                revision.revision_id
            )));
        }

        // M2: all rows + the JSON mirror commit together or not at all.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO transcript_revisions
             (revision_id, session_id, parent_revision_id, created_at, origin, model_id, model_revision, runtime, transcript_mode)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                revision.revision_id,
                revision.session_id,
                revision.parent_revision_id,
                revision.created_at,
                serde_json::to_string(&revision.origin)?.trim_matches('"'),
                revision.model_id,
                revision.model_revision,
                revision.runtime,
                serde_json::to_string(&revision.transcript_mode)?.trim_matches('"'),
            ],
        )?;

        for seg in &revision.segments {
            tx.execute(
                "INSERT INTO segments
                 (segment_id, revision_id, session_id, start_ms, end_ms, speaker_id, speaker_kind, language, verbatim, clean, edited, words_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    seg.segment_id,
                    revision.revision_id,
                    revision.session_id,
                    seg.start_ms,
                    seg.end_ms,
                    seg.speaker_id,
                    seg.speaker_kind,
                    seg.language,
                    seg.verbatim,
                    seg.clean,
                    seg.edited,
                    serde_json::to_string(&seg.words)?
                ],
            )?;

            let body = seg.edited.as_deref().unwrap_or(&seg.verbatim);
            tx.execute(
                "INSERT INTO segments_fts (segment_id, revision_id, session_id, body) VALUES (?1, ?2, ?3, ?4)",
                params![seg.segment_id, revision.revision_id, revision.session_id, body],
            )?;
        }

        let rev_path = self
            .session_dir(&revision.session_id)
            .join("transcript")
            .join(format!("{}.json", revision.revision_id));
        if set_current {
            tx.execute(
                "UPDATE sessions SET current_revision_id = ?1, version = version + 1 WHERE session_id = ?2",
                params![revision.revision_id, revision.session_id],
            )?;
        }
        if let Some(job_id) = asr_job_id {
            self.update_job_status(job_id, JobStatus::Succeeded, Some(&revision.revision_id), None)?;
        }
        validate_session_id(&revision.session_id)?;
        write_file_durable(&rev_path, &serde_json::to_vec_pretty(revision)?)?;
        if let Err(e) = tx.commit() {
            let _ = fs::remove_file(&rev_path);
            return Err(e.into());
        }
        Ok(())
    }

    pub fn get_transcript_revision(&self, revision_id: &str) -> StorageResult<TranscriptRevision> {
        let mut rev = self
            .conn
            .query_row(
                "SELECT revision_id, session_id, parent_revision_id, created_at, origin, model_id, model_revision, runtime, transcript_mode
                 FROM transcript_revisions WHERE revision_id = ?1",
                params![revision_id],
                |row| {
                    let origin_raw: String = row.get(4)?;
                    let mode_raw: String = row.get(8)?;
                    Ok(TranscriptRevision {
                        revision_id: row.get(0)?,
                        session_id: row.get(1)?,
                        parent_revision_id: row.get(2)?,
                        created_at: row.get(3)?,
                        origin: serde_json::from_str(&format!("\"{}\"", origin_raw))
                            .unwrap_or(TranscriptOrigin::Asr),
                        model_id: row.get(5)?,
                        model_revision: row.get(6)?,
                        runtime: row.get(7)?,
                        transcript_mode: serde_json::from_str(&format!("\"{}\"", mode_raw))
                            .unwrap_or(TranscriptMode::Verbatim),
                        segments: vec![],
                    })
                },
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("revision {}", revision_id)))?;

        let mut stmt = self.conn.prepare(
            "SELECT segment_id, start_ms, end_ms, speaker_id, speaker_kind, language, verbatim, clean, edited, words_json
             FROM segments WHERE revision_id = ?1 ORDER BY start_ms ASC",
        )?;
        let segs = stmt.query_map(params![revision_id], |row| {
            let words_json: String = row.get(9)?;
            Ok(Segment {
                segment_id: row.get(0)?,
                start_ms: row.get(1)?,
                end_ms: row.get(2)?,
                speaker_id: row.get(3)?,
                speaker_kind: row.get(4)?,
                language: row.get(5)?,
                verbatim: row.get(6)?,
                clean: row.get(7)?,
                edited: row.get(8)?,
                words: serde_json::from_str(&words_json).unwrap_or_default(),
            })
        })?;
        rev.segments = segs.collect::<Result<Vec<_>, _>>()?;
        Ok(rev)
    }

    pub fn list_revisions(&self, session_id: &str) -> StorageResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT revision_id FROM transcript_revisions WHERE session_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| r.get(0))?;
        rows.collect::<Result<Vec<String>, _>>()
            .map_err(StorageError::from)
    }

    /// Create a derived manual edit revision without touching the original ASR revision.
    pub fn create_edited_revision(
        &self,
        parent_revision_id: &str,
        segment_edits: &[(String, String)],
    ) -> StorageResult<TranscriptRevision> {
        let parent = self.get_transcript_revision(parent_revision_id)?;
        let new_rev_id = Uuid::new_v4().to_string();
        let updated_segments = parent
            .segments
            .iter()
            .map(|seg| {
                let mut cloned = seg.clone();
                cloned.segment_id = Uuid::new_v4().to_string();
                if let Some((_, new_text)) = segment_edits.iter().find(|(id, _)| id == &seg.segment_id)
                {
                    cloned.edited = Some(new_text.clone());
                }
                cloned
            })
            .collect();

        let derived = TranscriptRevision {
            revision_id: new_rev_id,
            session_id: parent.session_id.clone(),
            parent_revision_id: Some(parent.revision_id),
            created_at: Utc::now().to_rfc3339(),
            origin: TranscriptOrigin::Manual,
            model_id: parent.model_id,
            model_revision: parent.model_revision,
            runtime: parent.runtime,
            transcript_mode: parent.transcript_mode,
            segments: updated_segments,
        };
        self.save_transcript_revision(&derived, true)?;
        Ok(derived)
    }

    /// Restore an earlier (e.g., original verbatim) revision as the session's active revision.
    pub fn restore_revision(&self, session_id: &str, revision_id: &str) -> StorageResult<()> {
        let rev = self.get_transcript_revision(revision_id)?;
        if rev.session_id != session_id {
            return Err(StorageError::NotFound(format!(
                "revision {} does not belong to session {}",
                revision_id, session_id
            )));
        }
        self.conn.execute(
            "UPDATE sessions SET current_revision_id = ?1, version = version + 1 WHERE session_id = ?2",
            params![revision_id, session_id],
        )?;
        Ok(())
    }

    pub fn save_summary(&self, summary: &Summary) -> StorageResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO summaries
             (summary_id, session_id, revision_id, created_at, provider, model_id, template_id, markdown, citations_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                summary.summary_id,
                summary.session_id,
                summary.revision_id,
                summary.created_at,
                summary.provider,
                summary.model_id,
                summary.template_id,
                summary.markdown,
                serde_json::to_string(&summary.citations)?
            ],
        )?;
        let path = self
            .session_dir(&summary.session_id)
            .join("summaries")
            .join(format!("{}.json", summary.summary_id));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_vec_pretty(summary)?)?;
        Ok(())
    }

    pub fn list_summaries(&self, session_id: &str) -> StorageResult<Vec<Summary>> {
        let mut stmt = self.conn.prepare(
            "SELECT summary_id, session_id, revision_id, created_at, provider, model_id, template_id, markdown, citations_json
             FROM summaries WHERE session_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            let citations_json: String = row.get(8)?;
            Ok(Summary {
                summary_id: row.get(0)?,
                session_id: row.get(1)?,
                revision_id: row.get(2)?,
                created_at: row.get(3)?,
                provider: row.get(4)?,
                model_id: row.get(5)?,
                template_id: row.get(6)?,
                markdown: row.get(7)?,
                citations: serde_json::from_str(&citations_json).unwrap_or_default(),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
    }

    /// Delete one summary (derived data). Transcript revisions and audio are never touched
    /// (Verbatim First): only the `summaries` row and its JSON copy are removed.
    pub fn delete_summary(&self, session_id: &str, summary_id: &str) -> StorageResult<()> {
        let removed = self.conn.execute(
            "DELETE FROM summaries WHERE summary_id = ?1 AND session_id = ?2",
            params![summary_id, session_id],
        )?;
        if removed == 0 {
            return Err(StorageError::NotFound(format!("summary {}", summary_id)));
        }
        let path = self.session_dir(session_id).join("summaries").join(format!("{}.json", summary_id));
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Fulltext search combining FTS5 trigram and short-query LIKE fallback (Japanese 1-2 char terms).
    pub fn search_fulltext(&self, query: &str, limit: usize) -> StorageResult<Vec<SearchHit>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(vec![]);
        }
        let char_count = trimmed.chars().count();
        let mut hits = Vec::new();

        if char_count >= 3 {
            let mut stmt = self.conn.prepare(
                "SELECT s.session_id, seg.revision_id, seg.segment_id, s.title, seg.start_ms, seg.end_ms, COALESCE(seg.edited, seg.verbatim), bm25(segments_fts)
                 FROM segments_fts
                 JOIN segments seg ON seg.segment_id = segments_fts.segment_id
                 JOIN sessions s ON s.session_id = seg.session_id
                 WHERE segments_fts MATCH ?1 AND s.deleted_at IS NULL AND s.current_revision_id = seg.revision_id
                 ORDER BY bm25(segments_fts) ASC
                 LIMIT ?2",
            )?;
            let escaped = format!("\"{}\"", trimmed.replace('"', "\"\""));
            let rows = stmt.query_map(params![escaped, limit as i64], |row| {
                let raw_bm25: f64 = row.get(7)?;
                Ok(SearchHit {
                    session_id: row.get(0)?,
                    revision_id: row.get(1)?,
                    segment_id: row.get(2)?,
                    title: row.get(3)?,
                    start_ms: row.get(4)?,
                    end_ms: row.get(5)?,
                    excerpt: row.get(6)?,
                    score: 1.0 / (1.0 + raw_bm25.abs()),
                })
            })?;
            for r in rows {
                hits.push(r?);
            }
        }

        // Complement short terms (< 3 chars, common in Japanese e.g. "課題", "AI") via LIKE
        if hits.is_empty() {
            let like_pattern = format!("%{}%", trimmed);
            let mut stmt = self.conn.prepare(
                "SELECT s.session_id, seg.revision_id, seg.segment_id, s.title, seg.start_ms, seg.end_ms, COALESCE(seg.edited, seg.verbatim)
                 FROM segments seg
                 JOIN sessions s ON s.session_id = seg.session_id
                 WHERE COALESCE(seg.edited, seg.verbatim) LIKE ?1 AND s.deleted_at IS NULL AND s.current_revision_id = seg.revision_id
                 ORDER BY seg.start_ms ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![like_pattern, limit as i64], |row| {
                Ok(SearchHit {
                    session_id: row.get(0)?,
                    revision_id: row.get(1)?,
                    segment_id: row.get(2)?,
                    title: row.get(3)?,
                    start_ms: row.get(4)?,
                    end_ms: row.get(5)?,
                    excerpt: row.get(6)?,
                    score: 0.75,
                })
            })?;
            for r in rows {
                hits.push(r?);
            }
        }

        Ok(hits)
    }

    /// Idempotent persistent job enqueue (same idempotency_key returns existing job).
    pub fn enqueue_job(
        &self,
        idempotency_key: &str,
        session_id: &str,
        kind: JobKind,
        input_revision_id: Option<String>,
        execution_target: ExecutionTarget,
    ) -> StorageResult<Job> {
        let existing: Option<Job> = self
            .conn
            .query_row(
                "SELECT job_id, idempotency_key, session_id, kind, input_revision_id, status, execution_target, attempts, progress, result_ref, error, created_at, updated_at, error_history_json
                 FROM jobs WHERE idempotency_key = ?1",
                params![idempotency_key],
                Self::row_to_job,
            )
            .optional()?;
        if let Some(job) = existing {
            return Ok(job);
        }

        let now = Utc::now().to_rfc3339();
        let job = Job {
            job_id: Uuid::new_v4().to_string(),
            idempotency_key: idempotency_key.to_string(),
            session_id: session_id.to_string(),
            kind,
            input_revision_id,
            status: JobStatus::Queued,
            execution_target,
            attempts: 0,
            progress: Some(0.0),
            result_ref: None,
            error: None,
            error_history: Vec::new(),
            created_at: now.clone(),
            updated_at: now,
        };
        self.conn.execute(
            "INSERT INTO jobs
             (job_id, idempotency_key, session_id, kind, input_revision_id, status, execution_target, attempts, progress, result_ref, error, created_at, updated_at, error_history_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, '[]')",
            params![
                job.job_id,
                job.idempotency_key,
                job.session_id,
                serde_json::to_string(&job.kind)?.trim_matches('"'),
                job.input_revision_id,
                serde_json::to_string(&job.status)?.trim_matches('"'),
                serde_json::to_string(&job.execution_target)?.trim_matches('"'),
                job.attempts,
                job.progress,
                job.result_ref,
                job.error,
                job.created_at,
                job.updated_at
            ],
        )?;
        Ok(job)
    }

    pub fn list_jobs(&self) -> StorageResult<Vec<Job>> {
        let mut stmt = self.conn.prepare(
            "SELECT job_id, idempotency_key, session_id, kind, input_revision_id, status, execution_target, attempts, progress, result_ref, error, created_at, updated_at, error_history_json
             FROM jobs ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], Self::row_to_job)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
    }

    fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
        let kind_raw: String = row.get(3)?;
        let status_raw: String = row.get(5)?;
        let target_raw: String = row.get(6)?;
        let history_raw: String = row.get(13).unwrap_or_else(|_| "[]".into());
        let error_history: Vec<JobErrorEntry> =
            serde_json::from_str(&history_raw).unwrap_or_default();
        Ok(Job {
            job_id: row.get(0)?,
            idempotency_key: row.get(1)?,
            session_id: row.get(2)?,
            kind: serde_json::from_str(&format!("\"{}\"", kind_raw)).unwrap_or(JobKind::Asr),
            input_revision_id: row.get(4)?,
            status: serde_json::from_str(&format!("\"{}\"", status_raw))
                .unwrap_or(JobStatus::Queued),
            execution_target: serde_json::from_str(&format!("\"{}\"", target_raw))
                .unwrap_or(ExecutionTarget::Local),
            attempts: row.get(7)?,
            progress: row.get(8)?,
            result_ref: row.get(9)?,
            error: row.get(10)?,
            error_history,
            created_at: row.get(11)?,
            updated_at: row.get(12)?,
        })
    }
}

/// Outbox statuses considered "not yet delivered" (cancelled on delete / policy revoke).
pub(crate) const UNDELIVERED_OUTBOX_STATUSES: &str =
    "('pending','in_flight','needs_reauth','permission_denied','conflict')";

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Allowed stored audio container extensions (M1: never derived from untrusted free text).
pub const ALLOWED_AUDIO_EXTS: &[&str] = &["flac", "wav", "mp3", "ogg", "opus", "m4a", "mov", "aac"];

/// `track_id` must match `^[a-zA-Z0-9_-]{1,32}$` (it becomes a directory name).
pub fn validate_track_id(track_id: &str) -> StorageResult<()> {
    let ok = !track_id.is_empty()
        && track_id.len() <= 32
        && track_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(StorageError::Invalid(format!(
            "invalid track_id {:?}: must match ^[a-zA-Z0-9_-]{{1,32}}$",
            track_id
        )))
    }
}

/// Normalize and allowlist an audio extension.
pub fn validate_audio_ext(ext: &str) -> StorageResult<String> {
    let lower = ext.trim_start_matches('.').to_ascii_lowercase();
    if ALLOWED_AUDIO_EXTS.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(StorageError::Invalid(format!(
            "unsupported audio extension {:?} (allowed: {})",
            ext,
            ALLOWED_AUDIO_EXTS.join("|")
        )))
    }
}

/// Session ids are generated UUIDs; reject anything that could escape `recordings/`.
fn validate_session_id(session_id: &str) -> StorageResult<()> {
    let ok = !session_id.is_empty()
        && session_id.len() <= 64
        && session_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(StorageError::Invalid(format!("invalid session id {:?}", session_id)))
    }
}

/// fsync a directory so a completed rename survives power loss (best effort, unix only).
pub(crate) fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// On Windows a scanner or sync client can hold a just-written file for a moment.
fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempts = 0;
    loop {
        match fs::rename(from, to) {
            // 5 = access denied, 32 = sharing violation.
            Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32)) && attempts < 10 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

/// Durable atomic write: temp file → write → `sync_all` → rename → fsync parent dir (M2).
pub(crate) fn write_file_durable(path: &Path, bytes: &[u8]) -> StorageResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| StorageError::Invalid(format!("no parent directory for {}", path.display())))?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = parent.join(format!(".{}.{}.tmp", file_name, Uuid::new_v4()));
    let res = (|| -> StorageResult<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        rename_retrying(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res?;
    sync_dir(parent);
    Ok(())
}

impl LocalStore {
    fn enum_wire<T: serde::Serialize>(v: &T) -> StorageResult<String> {
        Ok(serde_json::to_string(v)?.trim_matches('"').to_string())
    }

    /// Session lookup that also returns soft-deleted sessions (for restore / hard delete).
    pub fn get_session_any(&self, session_id: &str) -> StorageResult<(SessionMetadata, Option<String>)> {
        self.conn
            .query_row(
                "SELECT session_id, device_id, source, title, course_id, started_at, ended_at, duration_ms, recording_state, tags_json, policy_json, version, current_revision_id, deleted_at
                 FROM sessions WHERE session_id = ?1",
                params![session_id],
                |row| Ok((Self::row_to_session(row)?, row.get::<_, Option<String>>(13)?)),
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("session {}", session_id)))
    }

    fn manifest_format(&self, session_id: &str) -> StorageResult<(i32, i32)> {
        let chunks = self.list_audio_chunks(session_id)?;
        Ok(chunks
            .first()
            .map(|c| (c.sample_rate, c.channels))
            .unwrap_or((16_000, 1)))
    }

    /// Persist the recording state on the session and mirror it into manifest.json atomically.
    pub fn set_recording_state(
        &self,
        session_id: &str,
        state: RecordingState,
    ) -> StorageResult<SessionMetadata> {
        let mut session = self.get_session(session_id)?;
        session.recording_state = state;
        if matches!(
            session.recording_state,
            RecordingState::Finalized | RecordingState::Interrupted
        ) && session.ended_at.is_none()
        {
            session.ended_at = Some(Utc::now().to_rfc3339());
        }
        if let Some(max_end) = self.max_chunk_end_ms(session_id)? {
            session.duration_ms = session.duration_ms.max(max_end);
        }
        session.version += 1;
        self.save_session(&session)?;
        let (sr, ch) = self.manifest_format(session_id)?;
        self.write_manifest_atomic(session_id, sr, ch)?;
        Ok(session)
    }

    pub fn max_chunk_end_ms(&self, session_id: &str) -> StorageResult<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MAX(end_ms) FROM audio_chunks WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )?)
    }

    pub fn update_session_policy(
        &self,
        session_id: &str,
        policy: SessionPolicy,
    ) -> StorageResult<SessionMetadata> {
        let mut session = self.get_session(session_id)?;
        session.policy = policy;
        session.version += 1;
        self.save_session(&session)?;
        Ok(session)
    }

    pub fn update_session_metadata(
        &self,
        session_id: &str,
        patch: &SessionMetadataPatch,
    ) -> StorageResult<SessionMetadata> {
        let mut session = self.get_session(session_id)?;
        if let Some(title) = &patch.title {
            let trimmed = title.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 512 {
                return Err(StorageError::Invalid(
                    "title must be 1..=512 characters".into(),
                ));
            }
            session.title = trimmed.to_string();
        }
        if patch.clear_course_id {
            session.course_id = None;
        } else if let Some(course_id) = &patch.course_id {
            let exists: bool = self
                .conn
                .query_row(
                    "SELECT 1 FROM courses WHERE course_id = ?1",
                    params![course_id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !exists {
                return Err(StorageError::NotFound(format!("course {}", course_id)));
            }
            session.course_id = Some(course_id.clone());
        }
        if let Some(tags) = &patch.tags {
            let mut cleaned: Vec<String> = Vec::new();
            for t in tags.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
                if !cleaned.iter().any(|c| c == t) {
                    cleaned.push(t.to_string());
                }
            }
            session.tags = cleaned;
        }
        session.version += 1;
        self.save_session(&session)?;
        Ok(session)
    }

    pub fn list_revision_infos(&self, session_id: &str) -> StorageResult<Vec<RevisionInfo>> {
        let current = self.get_session_any(session_id)?.0.current_revision_id;
        let mut stmt = self.conn.prepare(
            "SELECT r.revision_id, r.session_id, r.parent_revision_id, r.created_at, r.origin, r.model_id, r.runtime, r.transcript_mode,
                    (SELECT COUNT(*) FROM segments s WHERE s.revision_id = r.revision_id)
             FROM transcript_revisions r WHERE r.session_id = ?1 ORDER BY r.created_at ASC, r.rowid ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            let origin_raw: String = row.get(4)?;
            let mode_raw: String = row.get(7)?;
            let revision_id: String = row.get(0)?;
            Ok(RevisionInfo {
                is_current: current.as_deref() == Some(revision_id.as_str()),
                revision_id,
                session_id: row.get(1)?,
                parent_revision_id: row.get(2)?,
                created_at: row.get(3)?,
                origin: serde_json::from_str(&format!("\"{}\"", origin_raw))
                    .unwrap_or(TranscriptOrigin::Asr),
                model_id: row.get(5)?,
                runtime: row.get(6)?,
                transcript_mode: serde_json::from_str(&format!("\"{}\"", mode_raw))
                    .unwrap_or(TranscriptMode::Verbatim),
                segment_count: row.get(8)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(StorageError::from)
    }

    /// Save a manual transcript edit as a NEW derived revision (the base revision is never mutated).
    ///
    /// `base_revision_id` is an optimistic-concurrency guard: if provided it must equal the
    /// session's current revision, otherwise the edit is rejected instead of silently applied
    /// on top of a revision the user was not looking at.
    pub fn save_manual_edit(
        &self,
        session_id: &str,
        base_revision_id: Option<&str>,
        segment_edits: &[(String, String)],
    ) -> StorageResult<TranscriptRevision> {
        if segment_edits.is_empty() {
            return Err(StorageError::Invalid("no segment edits supplied".into()));
        }
        let session = self.get_session(session_id)?;
        let current = session.current_revision_id.clone().ok_or_else(|| {
            StorageError::NotFound(format!("session {} has no transcript yet", session_id))
        })?;
        if let Some(base) = base_revision_id {
            if base != current {
                return Err(StorageError::Conflict(format!(
                    "edit was based on revision {} but current revision is {}",
                    base, current
                )));
            }
        }
        let parent = self.get_transcript_revision(&current)?;
        for (seg_id, _) in segment_edits {
            if !parent.segments.iter().any(|s| &s.segment_id == seg_id) {
                return Err(StorageError::NotFound(format!(
                    "segment {} not in revision {}",
                    seg_id, current
                )));
            }
        }
        self.create_edited_revision(&current, segment_edits)
    }

    pub fn get_job(&self, job_id: &str) -> StorageResult<Job> {
        self.conn
            .query_row(
                "SELECT job_id, idempotency_key, session_id, kind, input_revision_id, status, execution_target, attempts, progress, result_ref, error, created_at, updated_at, error_history_json
                 FROM jobs WHERE job_id = ?1",
                params![job_id],
                Self::row_to_job,
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("job {}", job_id)))
    }

    fn append_error_history_json(
        existing_json: &str,
        attempt: i32,
        error: &str,
        occurred_at: &str,
    ) -> StorageResult<String> {
        const MAX_ERROR_HISTORY: usize = 20;
        let mut history: Vec<JobErrorEntry> =
            serde_json::from_str(existing_json).unwrap_or_default();
        history.push(JobErrorEntry {
            attempt,
            error: error.to_string(),
            occurred_at: occurred_at.to_string(),
        });
        if history.len() > MAX_ERROR_HISTORY {
            let drain = history.len() - MAX_ERROR_HISTORY;
            history.drain(0..drain);
        }
        Ok(serde_json::to_string(&history)?)
    }

    /// Update persistent job state. `Running` increments the attempt counter.
    /// Any error recorded is also appended to `error_history_json` so retries never erase
    /// the diagnostic reason of earlier attempts.
    pub fn update_job_status(
        &self,
        job_id: &str,
        status: JobStatus,
        result_ref: Option<&str>,
        error: Option<&str>,
    ) -> StorageResult<Job> {
        let attempts_inc = if status == JobStatus::Running { 1 } else { 0 };
        let progress: Option<f64> = match status {
            JobStatus::Running => Some(0.0),
            JobStatus::Succeeded => Some(1.0),
            _ => None,
        };
        let now = Utc::now().to_rfc3339();
        let safe_error = error.map(crate::policy::redact_log_message);
        let next_history_json = if let Some(ref err_msg) = safe_error {
            let (cur_attempts, cur_history): (i32, String) = self
                .conn
                .query_row(
                    "SELECT attempts, error_history_json FROM jobs WHERE job_id = ?1",
                    params![job_id],
                    |r| Ok((r.get(0)?, r.get::<_, String>(1).unwrap_or_else(|_| "[]".into()))),
                )
                .optional()?
                .unwrap_or((0, "[]".into()));
            Some(Self::append_error_history_json(
                &cur_history,
                cur_attempts + attempts_inc,
                err_msg,
                &now,
            )?)
        } else {
            None
        };
        self.conn.execute(
            "UPDATE jobs SET status = ?1, attempts = attempts + ?2, progress = COALESCE(?3, progress),
                    result_ref = COALESCE(?4, result_ref), error = ?5,
                    error_history_json = COALESCE(?6, error_history_json), updated_at = ?7
             WHERE job_id = ?8",
            params![
                Self::enum_wire(&status)?,
                attempts_inc,
                progress,
                result_ref,
                safe_error,
                next_history_json,
                now,
                job_id
            ],
        )?;
        self.get_job(job_id)
    }

    pub(crate) fn update_job_progress(&self, job_id: &str, progress: f64) -> StorageResult<()> {
        self.conn.execute(
            "UPDATE jobs SET progress = ?1, updated_at = ?2 WHERE job_id = ?3",
            params![progress, Utc::now().to_rfc3339(), job_id],
        )?;
        Ok(())
    }

    /// Mark jobs left in `queued` or `running` from a previous process as `failed` on startup
    /// so they never appear stuck forever and can be retried by the user.
    pub fn recover_interrupted_jobs(&self) -> StorageResult<usize> {
        let now = Utc::now().to_rfc3339();
        let default_msg = "前回のアプリ終了により中断されました / Interrupted by app shutdown";
        let rows: Vec<(String, i32, Option<String>, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT job_id, attempts, error, error_history_json
                 FROM jobs WHERE status IN ('queued', 'running')",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, String>(3).unwrap_or_else(|_| "[]".into()),
                ))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };
        let mut updated = 0usize;
        for (job_id, attempts, existing_err, history_json) in rows {
            let msg = existing_err.unwrap_or_else(|| default_msg.to_string());
            let next_history = Self::append_error_history_json(&history_json, attempts, &msg, &now)?;
            updated += self.conn.execute(
                "UPDATE jobs
                 SET status = 'failed',
                     error = ?1,
                     error_history_json = ?2,
                     updated_at = ?3
                 WHERE job_id = ?4",
                params![msg, next_history, now, job_id],
            )?;
        }
        Ok(updated)
    }

    pub fn delete_job(&self, job_id: &str) -> StorageResult<bool> {
        let deleted = self
            .conn
            .execute("DELETE FROM jobs WHERE job_id = ?1", params![job_id])?;
        Ok(deleted > 0)
    }

    pub fn clear_finished_jobs(&self) -> StorageResult<u64> {
        let deleted = self.conn.execute(
            "DELETE FROM jobs WHERE status IN ('succeeded', 'failed', 'cancelled')",
            [],
        )?;
        Ok(deleted as u64)
    }

    // ---------------------------------------------------------------- settings (key-value)

    pub fn get_setting_raw(&self, key: &str) -> StorageResult<Option<serde_json::Value>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match raw {
            Some(s) => Some(serde_json::from_str(&s)?),
            None => None,
        })
    }

    /// Low-level setter. Callers should go through `settings::set_setting`, which rejects secrets.
    pub(crate) fn set_setting_raw(&self, key: &str, value: &serde_json::Value) -> StorageResult<()> {
        self.conn.execute(
            "INSERT INTO app_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![key, serde_json::to_string(value)?, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn list_settings_raw(&self) -> StorageResult<Vec<(String, serde_json::Value)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value_json FROM app_settings ORDER BY key ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (k, v) = row?;
            out.push((k, serde_json::from_str(&v)?));
        }
        Ok(out)
    }

    // ---------------------------------------------------------------- audio file registration

    fn insert_chunk_row(&self, chunk: &AudioChunk) -> StorageResult<()> {
        self.conn.execute(
            "INSERT INTO audio_chunks
             (chunk_id, session_id, track_id, start_ms, end_ms, sha256, bytes, mime_type, sample_rate, channels, gap_before_ms, relative_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                chunk.chunk_id,
                chunk.session_id,
                chunk.track_id,
                chunk.start_ms,
                chunk.end_ms,
                chunk.sha256,
                chunk.bytes,
                chunk.mime_type,
                chunk.sample_rate,
                chunk.channels,
                chunk.gap_before_ms,
                chunk.relative_path
            ],
        )?;
        Ok(())
    }

    /// Stream-copy an existing audio file into the session store, hashing while copying.
    /// The copy is written to a temp file and atomically renamed only after the SHA-256 of the
    /// bytes written matches `expected_sha256` (when given). The source file is never modified.
    #[allow(clippy::too_many_arguments)]
    pub fn register_audio_file(
        &self,
        session_id: &str,
        track_id: &str,
        src: &Path,
        start_ms: i64,
        end_ms: i64,
        sample_rate: i32,
        channels: i32,
        mime_type: &str,
        ext: &str,
        expected_sha256: Option<&str>,
    ) -> StorageResult<AudioChunk> {
        self.get_session(session_id)?;
        let chunk_id = Uuid::new_v4().to_string();
        let (rel_path, full_path) = self.chunk_path(session_id, track_id, &chunk_id, ext)?;
        let tmp_path = full_path.with_extension("part.tmp");

        let copy_result = (|| -> StorageResult<(String, i64)> {
            let mut reader = fs::File::open(src)?;
            let mut writer = fs::File::create(&tmp_path)?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 1 << 20];
            let mut total: i64 = 0;
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                writer.write_all(&buf[..n])?;
                total += n as i64;
            }
            writer.sync_all()?;
            Ok((hex::encode(hasher.finalize()), total))
        })();
        let (sha256, total) = match copy_result {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
        };
        if let Some(expected) = expected_sha256 {
            if !expected.eq_ignore_ascii_case(&sha256) {
                let _ = fs::remove_file(&tmp_path);
                return Err(StorageError::Conflict(format!(
                    "SHA-256 mismatch: expected {}, got {}",
                    expected.to_ascii_lowercase(),
                    sha256
                )));
            }
        }
        fs::rename(&tmp_path, &full_path)?;
        if let Some(parent) = full_path.parent() {
            sync_dir(parent);
        }

        let chunk = AudioChunk {
            chunk_id,
            session_id: session_id.to_string(),
            track_id: track_id.to_string(),
            start_ms,
            end_ms,
            sha256,
            bytes: total,
            mime_type: mime_type.to_string(),
            sample_rate,
            channels,
            gap_before_ms: 0,
            relative_path: rel_path,
        };
        self.insert_chunk_row(&chunk)?;
        self.write_manifest_atomic(session_id, sample_rate, channels)?;
        Ok(chunk)
    }

    /// Re-hash a stored chunk and compare against its registered SHA-256.
    pub fn verify_chunk(&self, chunk: &AudioChunk) -> StorageResult<bool> {
        let path = self.session_dir(&chunk.session_id).join(&chunk.relative_path);
        let mut reader = fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()) == chunk.sha256)
    }

    // ---------------------------------------------------------------- deletion

    fn synced_destinations(&self, session_id: &str) -> StorageResult<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        let mut stmt = self.conn.prepare(
            "SELECT connector_kind, account_id, external_file_id FROM connector_bindings
             WHERE session_id = ?1 AND (external_file_id IS NOT NULL OR last_synced_revision_id IS NOT NULL)",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (kind, account, file) = row?;
            out.push(match file {
                Some(f) => format!("{} ({}) file {}", kind, account, f),
                None => format!("{} ({})", kind, account),
            });
        }
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT target FROM sync_outbox WHERE session_id = ?1 AND status = 'sent'",
        )?;
        let rows = stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            let target = row?;
            if !out.iter().any(|d| d.starts_with(&target)) {
                out.push(target);
            }
        }
        Ok(out)
    }

    /// Soft- or hard-delete a session. Never deletes anything on remote destinations
    /// (no automatic remote deletion); the report spells out which copies may remain.
    pub fn delete_session(&self, session_id: &str, mode: DeleteMode) -> StorageResult<DeletionReport> {
        self.delete_session_localized(session_id, mode, "ja")
    }

    /// Locale-aware variant: `locale == "en"` emits English residual notices.
    pub fn delete_session_localized(
        &self,
        session_id: &str,
        mode: DeleteMode,
        locale: &str,
    ) -> StorageResult<DeletionReport> {
        let (_session, deleted_at) = self.get_session_any(session_id)?;
        let synced = self.synced_destinations(session_id)?;
        let now = Utc::now().to_rfc3339();

        let cancelled = self.conn.execute(
            &format!(
                "UPDATE sync_outbox SET status = 'cancelled', updated_at = ?1, last_error = 'session deleted locally'
                 WHERE session_id = ?2 AND status IN {}",
                UNDELIVERED_OUTBOX_STATUSES
            ),
            params![now, session_id],
        )?;

        let mut notices = vec![crate::messages::backup_copies(locale).into(), crate::messages::export_copies(locale).into()];
        for dest in &synced {
            notices.push(crate::messages::sync_copy(locale, &dest));
        }

        let local_files_removed = match mode {
            DeleteMode::Soft => {
                if deleted_at.is_none() {
                    self.conn.execute(
                        "UPDATE sessions SET deleted_at = ?1, version = version + 1 WHERE session_id = ?2",
                        params![now, session_id],
                    )?;
                }
                notices.push(
                    crate::messages::trashed(locale)
                    .to_string(),
                );
                false
            }
            DeleteMode::Hard => {
                let tx = self.conn.unchecked_transaction()?;
                tx.execute("DELETE FROM segments_fts WHERE session_id = ?1", params![session_id])?;
                tx.execute("DELETE FROM segments WHERE session_id = ?1", params![session_id])?;
                tx.execute(
                    "DELETE FROM transcript_revisions WHERE session_id = ?1",
                    params![session_id],
                )?;
                tx.execute("DELETE FROM summaries WHERE session_id = ?1", params![session_id])?;
                tx.execute("DELETE FROM audio_chunks WHERE session_id = ?1", params![session_id])?;
                tx.execute("DELETE FROM jobs WHERE session_id = ?1", params![session_id])?;
                tx.execute("DELETE FROM sync_outbox WHERE session_id = ?1", params![session_id])?;
                tx.execute(
                    "DELETE FROM connector_bindings WHERE session_id = ?1",
                    params![session_id],
                )?;
                tx.execute("DELETE FROM sessions WHERE session_id = ?1", params![session_id])?;
                tx.commit()?;
                let dir = self.session_dir(session_id);
                if dir.exists() {
                    fs::remove_dir_all(&dir)?;
                }
                notices.push(
                    crate::messages::deleted(locale)
                    .to_string(),
                );
                true
            }
        };

        Ok(DeletionReport {
            session_id: session_id.to_string(),
            mode,
            local_files_removed,
            cancelled_outbox_entries: cancelled,
            synced_destinations: synced,
            residual_notices: notices,
        })
    }

    /// Undo a soft delete.
    pub fn restore_deleted_session(&self, session_id: &str) -> StorageResult<SessionMetadata> {
        let (_s, deleted_at) = self.get_session_any(session_id)?;
        if deleted_at.is_none() {
            return Err(StorageError::Conflict(format!("session {} is not deleted", session_id)));
        }
        self.conn.execute(
            "UPDATE sessions SET deleted_at = NULL, version = version + 1 WHERE session_id = ?1",
            params![session_id],
        )?;
        self.get_session(session_id)
    }

    /// Verify summary citations reference real segments of the cited revision (SPEC-01 §5).
    pub fn verify_summary_citations(&self, summary: &Summary) -> StorageResult<()> {
        let rev = self.get_transcript_revision(&summary.revision_id)?;
        if rev.session_id != summary.session_id {
            return Err(StorageError::Invalid("summary revision belongs to another session".into()));
        }
        for c in &summary.citations {
            if c.revision_id != rev.revision_id {
                return Err(StorageError::Invalid(format!(
                    "citation revision {} does not match {}",
                    c.revision_id, rev.revision_id
                )));
            }
            let seg = rev
                .segments
                .iter()
                .find(|s| s.segment_id == c.segment_id)
                .ok_or_else(|| {
                    StorageError::Invalid(format!("citation references unknown segment {}", c.segment_id))
                })?;
            if seg.start_ms != c.start_ms || seg.end_ms != c.end_ms {
                return Err(StorageError::Invalid(format!(
                    "citation time range for segment {} does not match source",
                    c.segment_id
                )));
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ AI chat sessions

    pub fn list_chat_sessions(&self) -> StorageResult<Vec<ChatSessionSummary>> {
        let mut stmt = self.conn.prepare(
            r#"
            SELECT s.chat_id, s.title, s.course_id, s.provider,
                   (SELECT COUNT(*) FROM chat_messages m WHERE m.chat_id = s.chat_id) AS msg_count,
                   s.created_at, s.updated_at
            FROM chat_sessions s
            ORDER BY s.updated_at DESC, s.created_at DESC
            "#,
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ChatSessionSummary {
                    chat_id: r.get(0)?,
                    title: r.get(1)?,
                    course_id: r.get(2)?,
                    provider: r.get(3)?,
                    message_count: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_chat_session_summary(&self, chat_id: &str) -> StorageResult<ChatSessionSummary> {
        self.conn
            .query_row(
                r#"
                SELECT s.chat_id, s.title, s.course_id, s.provider,
                       (SELECT COUNT(*) FROM chat_messages m WHERE m.chat_id = s.chat_id) AS msg_count,
                       s.created_at, s.updated_at
                FROM chat_sessions s
                WHERE s.chat_id = ?1
                "#,
                params![chat_id],
                |r| {
                    Ok(ChatSessionSummary {
                        chat_id: r.get(0)?,
                        title: r.get(1)?,
                        course_id: r.get(2)?,
                        provider: r.get(3)?,
                        message_count: r.get(4)?,
                        created_at: r.get(5)?,
                        updated_at: r.get(6)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("chat session {chat_id}")))
    }

    pub fn get_chat_session(&self, chat_id: &str) -> StorageResult<ChatSessionDetail> {
        let session = self.get_chat_session_summary(chat_id)?;
        let mut stmt = self.conn.prepare(
            r#"
            SELECT message_id, role, content, thinking, citations_json, note_json, model_label, created_at, stats_json
            FROM chat_messages
            WHERE chat_id = ?1
            ORDER BY created_at ASC, rowid ASC
            "#,
        )?;
        let messages = stmt
            .query_map(params![chat_id], |r| {
                let citations_raw: String = r.get(4)?;
                let note_raw: Option<String> = r.get(5)?;
                let citations: Vec<ChatCitation> =
                    serde_json::from_str(&citations_raw).unwrap_or_default();
                let note: Option<ChatNote> =
                    note_raw.and_then(|s| serde_json::from_str(&s).ok());
                Ok(StoredChatMessage {
                    id: r.get(0)?,
                    role: r.get(1)?,
                    content: r.get(2)?,
                    thinking: r.get(3)?,
                    citations,
                    note,
                    model_label: r.get(6)?,
                    created_at: r.get(7)?,
                    stats: r.get::<_, Option<String>>(8)?.and_then(|s| serde_json::from_str(&s).ok()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ChatSessionDetail { session, messages })
    }

    pub fn create_chat_session(
        &self,
        title: &str,
        course_id: Option<&str>,
        provider: &str,
    ) -> StorageResult<ChatSessionSummary> {
        let clean_title: String = title.trim().chars().take(120).collect();
        let clean_title = if clean_title.is_empty() {
            "New Chat".to_string()
        } else {
            clean_title
        };
        let clean_provider = if provider == "cloud" { "cloud" } else { "local" };
        let now = Utc::now().to_rfc3339();
        let chat_id = Uuid::new_v4().to_string();
        self.conn.execute(
            r#"
            INSERT INTO chat_sessions (chat_id, title, course_id, provider, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
            params![chat_id, clean_title, course_id, clean_provider, now, now],
        )?;
        Ok(ChatSessionSummary {
            chat_id,
            title: clean_title,
            course_id: course_id.map(str::to_string),
            provider: clean_provider.to_string(),
            message_count: 0,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub fn update_chat_session(
        &self,
        chat_id: &str,
        title: Option<&str>,
        course_id: Option<Option<&str>>,
        provider: Option<&str>,
    ) -> StorageResult<ChatSessionSummary> {
        let mut current = self.get_chat_session_summary(chat_id)?;
        if let Some(t) = title {
            let trimmed: String = t.trim().chars().take(120).collect();
            if !trimmed.is_empty() {
                current.title = trimmed;
            }
        }
        if let Some(c) = course_id {
            current.course_id = c.map(str::to_string);
        }
        if let Some(p) = provider {
            current.provider = if p == "cloud" { "cloud".into() } else { "local".into() };
        }
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            r#"
            UPDATE chat_sessions
            SET title = ?2, course_id = ?3, provider = ?4, updated_at = ?5
            WHERE chat_id = ?1
            "#,
            params![chat_id, current.title, current.course_id, current.provider, now],
        )?;
        self.get_chat_session_summary(chat_id)
    }

    pub fn append_chat_message(
        &self,
        chat_id: &str,
        msg: &StoredChatMessage,
    ) -> StorageResult<ChatSessionSummary> {
        if !matches!(msg.role.as_str(), "user" | "assistant") {
            return Err(StorageError::Invalid("chat message role must be user or assistant".into()));
        }
        // Verify parent session exists before inserting.
        let _ = self.get_chat_session_summary(chat_id)?;
        let message_id = if msg.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            msg.id.clone()
        };
        let created_at = if msg.created_at.trim().is_empty() {
            Utc::now().to_rfc3339()
        } else {
            msg.created_at.clone()
        };
        let citations_json = serde_json::to_string(&msg.citations)?;
        let note_json = msg.note.as_ref().map(serde_json::to_string).transpose()?;
        self.conn.execute(
            r#"
            INSERT OR REPLACE INTO chat_messages
                (message_id, chat_id, role, content, thinking, citations_json, note_json, model_label, created_at, stats_json)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            "#,
            params![
                message_id,
                chat_id,
                msg.role,
                msg.content,
                msg.thinking,
                citations_json,
                note_json,
                msg.model_label,
                created_at,
                msg.stats.as_ref().and_then(|s| serde_json::to_string(s).ok())
            ],
        )?;
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE chat_sessions SET updated_at = ?2 WHERE chat_id = ?1",
            params![chat_id, now],
        )?;
        self.get_chat_session_summary(chat_id)
    }

    pub fn delete_chat_session(&self, chat_id: &str) -> StorageResult<bool> {
        let rows = self.conn.execute(
            "DELETE FROM chat_sessions WHERE chat_id = ?1",
            params![chat_id],
        )?;
        Ok(rows > 0)
    }
}

use crate::models::{DeletedSessionItem, RetentionCleanupReport};
impl LocalStore {
    pub fn update_course(&self, id: &str, name: &str) -> StorageResult<Course> {
        let name = name.trim();
        if name.is_empty() {
            return Err(StorageError::Invalid("empty course name".into()));
        }
        self.conn.execute(
            "UPDATE courses SET name=?1,updated_at=?2 WHERE course_id=?3",
            params![name, Utc::now().to_rfc3339(), id],
        )?;
        self.list_courses()?
            .into_iter()
            .find(|c| c.course_id == id)
            .ok_or_else(|| StorageError::Invalid("unknown course".into()))
    }
    pub fn delete_course(&self, id: &str) -> StorageResult<bool> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE sessions SET course_id=NULL WHERE course_id=?1",
            [id],
        )?;
        tx.execute(
            "UPDATE chat_sessions SET course_id=NULL WHERE course_id=?1",
            [id],
        )?;
        let count = tx.execute("DELETE FROM courses WHERE course_id=?1", [id])?;
        tx.commit()?;
        Ok(count > 0)
    }
    pub fn list_deleted_sessions(&self) -> StorageResult<Vec<DeletedSessionItem>> {
        let mut q=self.conn.prepare("SELECT session_id, device_id, source, title, course_id, started_at, ended_at, duration_ms, recording_state, tags_json, policy_json, version, current_revision_id, deleted_at FROM sessions WHERE deleted_at IS NOT NULL ORDER BY deleted_at DESC")?;
        let rows = q.query_map([], |r| {
            Ok(DeletedSessionItem {
                session: Self::row_to_session(r)?,
                deleted_at: r.get(13)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn purge_expired_audio(
        &self,
        days: u32,
        active: Option<&str>,
    ) -> StorageResult<RetentionCleanupReport> {
        self.purge_with_cache(days, active, |_, _| Ok(()))
    }
    pub(crate) fn purge_with_cache(
        &self,
        days: u32,
        active: Option<&str>,
        mut cleanup: impl FnMut(&str, &mut RetentionCleanupReport) -> StorageResult<()>,
    ) -> StorageResult<RetentionCleanupReport> {
        let mut report = RetentionCleanupReport {
            retention_days: days,
            ..Default::default()
        };
        if days == 0 {
            return Ok(report);
        }
        let mut q=self.conn.prepare("SELECT session_id FROM sessions WHERE julianday(COALESCE(ended_at,started_at)) < julianday('now')-?1 AND session_id IS NOT ?2 AND EXISTS(SELECT 1 FROM audio_chunks WHERE audio_chunks.session_id=sessions.session_id)")?;
        let ids = q
            .query_map(params![days, active], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for id in ids {
            validate_session_id(&id)?;
            let dir = self.session_dir(&id);
            let chunks = self.list_audio_chunks(&id)?;
            for rel in chunks
                .iter()
                .map(|c| c.relative_path.as_str())
                .chain(["manifest.json"])
            {
                let path = dir.join(rel);
                let meta = match fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                let root = dir.canonicalize()?;
                if !meta.is_file()
                    || root.parent() != Some(dir.parent().unwrap().canonicalize()?.as_path())
                    || (rel != "manifest.json"
                        && !path.canonicalize()?.starts_with(root.join("audio")))
                {
                    return Err(StorageError::Invalid("invalid audio path".into()));
                }
                fs::remove_file(path)?;
                report.files_removed += 1;
                report.bytes_freed += meta.len();
            }
            cleanup(&id, &mut report)?;
            self.conn
                .execute("DELETE FROM audio_chunks WHERE session_id=?1", [&id])?;
            report.sessions_cleaned += 1;
        }
        Ok(report)
    }
}
