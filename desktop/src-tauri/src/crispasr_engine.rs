//! Local, persistent CrispASR server. See DESIGN-crispasr §4.

use crate::asr_runtime::InstalledRuntime;
use crate::model_manager::{
    loopback_request, loopback_request_with_body, LoopbackBody, LoopbackUrl, ModelKind, ModelState,
    ModelStatus,
};
use crate::models::{Segment, Word};
use crate::policy::redact_log_message;
use serde::Deserialize;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

const BACKEND: &str = "cohere_v2";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// Loopback connects normally take under a millisecond, but on a busy Windows host a dropped
/// SYN is retransmitted only after 1-3 s; 2 s turned such a hiccup into a failed job.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LOG_TAIL_BYTES: usize = 4096;
/// Unix only. Windows ties the server to the app with a kill-on-close job object instead.
#[cfg(unix)]
const SERVER_PID_FILE: &str = "crispasr-server.pid";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AsrModel {
    path: PathBuf,
    pub(crate) quantization: String,
    pub(crate) sha256: String,
    len: u64,
    modified: SystemTime,
}

impl AsrModel {
    pub(crate) fn installed(status: &ModelStatus) -> Result<Self, String> {
        let unavailable = || {
            format!(
                "ASR model {} is not installed: {}",
                status.model_id,
                status
                    .error
                    .as_deref()
                    .unwrap_or("install the GGUF model first")
            )
        };
        if status.kind != ModelKind::Asr {
            return Err(format!("{} is not an ASR model", status.model_id));
        }
        if status.state != ModelState::Installed {
            return Err(unavailable());
        }
        let path = status.local_path.as_deref().ok_or_else(unavailable)?;
        let sha = status
            .sha256
            .as_deref()
            .filter(|sha| sha.len() == 64 && sha.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| {
                format!(
                    "ASR model {} has no valid SHA-256; verify or reinstall it",
                    status.model_id
                )
            })?;
        Self::from_file(Path::new(path), &status.selected_quantization, sha)
    }

    fn from_file(path: &Path, quantization: &str, sha256: &str) -> Result<Self, String> {
        let metadata = fs::metadata(path).map_err(|e| format!("cannot access ASR model: {e}"))?;
        Ok(Self {
            path: path.to_path_buf(),
            quantization: quantization.to_owned(),
            sha256: sha256.to_owned(),
            len: metadata.len(),
            modified: metadata
                .modified()
                .map_err(|e| format!("cannot inspect ASR model: {e}"))?,
        })
    }

    pub(crate) fn revision(&self) -> String {
        format!("{}@{}", self.quantization, &self.sha256[..12])
    }

    fn unchanged(&self) -> Result<(), String> {
        let current = Self::from_file(&self.path, &self.quantization, &self.sha256)?;
        if current != *self {
            return Err(
                "ASR model file changed during transcription; retry with the installed model"
                    .into(),
            );
        }
        Ok(())
    }
}

pub(crate) fn runtime_label(runtime: &InstalledRuntime) -> String {
    format!("crispasr-{}/{}", runtime.version, runtime.variant.id())
}

pub(crate) struct AudioInput<R> {
    pub(crate) extension: &'static str,
    pub(crate) bytes: u64,
    pub(crate) reader: R,
    pub(crate) duration_ms: i64,
}

impl AudioInput<File> {
    pub(crate) fn open(
        path: &Path,
        extension: &'static str,
        duration_ms: i64,
    ) -> Result<Self, String> {
        let reader = File::open(path).map_err(|e| format!("cannot open ASR audio: {e}"))?;
        let bytes = reader.metadata().map_err(|e| e.to_string())?.len();
        Ok(Self {
            extension,
            bytes,
            reader,
            duration_ms,
        })
    }
}

fn multipart<R: Read>(boundary: &str, language: &str, audio: AudioInput<R>) -> (u64, impl Read) {
    let header = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{language}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\nverbose_json\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.{}\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n",
        audio.extension,
    );
    let footer = format!("\r\n--{boundary}--\r\n");
    let bytes = header.len() as u64 + audio.bytes + footer.len() as u64;
    (
        bytes,
        Cursor::new(header)
            .chain(audio.reader.take(audio.bytes))
            .chain(Cursor::new(footer)),
    )
}

fn request_timeout(duration_ms: i64, bytes: u64) -> Duration {
    // Some older imports have no duration. Bound their estimate by an 8 kbps audio bitrate.
    let estimated_ms = if duration_ms > 0 {
        duration_ms as u64
    } else {
        bytes
    };
    STARTUP_TIMEOUT + Duration::from_millis((estimated_ms / 2).max(60_000))
}

#[derive(Default)]
pub(crate) struct CrispAsrEngine {
    request: Mutex<()>,
    state: Mutex<EngineState>,
    /// Records the running server so one orphaned by a crash or SIGKILL of the app (which
    /// skips `shutdown`) is stopped on the next launch.
    #[cfg(unix)]
    pid_file: Option<PathBuf>,
}

#[derive(Default)]
struct EngineState {
    server: Option<Arc<Server>>,
    closed: bool,
}

impl CrispAsrEngine {
    /// Engine for the app's data directory. On Unix this first stops a server left running by
    /// a previous app process that died without shutting it down.
    pub(crate) fn new(data_dir: &Path) -> Self {
        #[cfg(unix)]
        {
            let pid_file = data_dir.join("runtimes").join(SERVER_PID_FILE);
            if let Err(e) = reap_orphaned_server(&pid_file) {
                eprintln!("{}", redact_log_message(&e));
            }
            Self { pid_file: Some(pid_file), ..Self::default() }
        }
        #[cfg(not(unix))]
        {
            let _ = data_dir;
            Self::default()
        }
    }

    pub(crate) fn shutdown(&self) {
        let server = {
            let mut state = lock(&self.state);
            state.closed = true;
            state.server.take()
        };
        if let Some(server) = server {
            server.stop();
        }
    }

    pub(crate) fn transcribe(
        &self,
        runtime: &InstalledRuntime,
        model: &AsrModel,
        language: &str,
        audio: AudioInput<impl Read>,
        offset_ms: i64,
    ) -> Result<Vec<Segment>, String> {
        if !matches!(language, "ja" | "en" | "auto") {
            return Err("ASR language must be ja, en, or auto".into());
        }
        let _request = lock(&self.request);
        let server = {
            let mut state = lock(&self.state);
            if state.closed {
                return Err("CrispASR is shutting down".into());
            }
            let model_check = model.unchanged();
            if model_check.is_err()
                || state
                    .server
                    .as_ref()
                    .is_some_and(|s| s.runtime != *runtime || s.model != *model)
            {
                state.server.take();
            }
            model_check?;
            if let Some(server) = &state.server {
                Arc::clone(server)
            } else {
                #[cfg(unix)]
                let server = Arc::new(Server::spawn(runtime, model, self.pid_file.as_deref())?);
                #[cfg(not(unix))]
                let server = Arc::new(Server::spawn(runtime, model)?);
                state.server = Some(Arc::clone(&server));
                server
            }
        };
        let result = server
            .wait_ready()
            .and_then(|()| model.unchanged())
            .and_then(|()| server.transcribe(language, audio))
            .and_then(|response| response.into_segments(offset_ms));
        result.map_err(|reason| {
            lock(&self.state).server.take();
            server.stop();
            server.diagnostic(&reason)
        })
    }
}

struct Server {
    runtime: InstalledRuntime,
    model: AsrModel,
    port: u16,
    key: String,
    process: Mutex<Option<ServerProcess>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Server {
    fn spawn(
        runtime: &InstalledRuntime,
        model: &AsrModel,
        #[cfg(unix)] pid_file: Option<&Path>,
    ) -> Result<Self, String> {
        crate::asr_runtime::require_vc_runtime(true)?;
        let port = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.local_addr())
            .map_err(|e| format!("cannot allocate a CrispASR loopback port: {e}"))?
            .port();
        let key = Uuid::new_v4().simple().to_string();
        let mut command = Command::new(&runtime.exe_path);
        command
            .args(["--backend", BACKEND, "-m"])
            .arg(&model.path)
            .args(["--server", "--host", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .arg("-t")
            .arg(runtime.threads.to_string())
            .env("CRISPASR_API_KEYS", &key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(dir) = runtime.exe_path.parent() {
            command.current_dir(dir);
            #[cfg(target_os = "linux")]
            {
                let mut paths = vec![dir.to_path_buf()];
                if let Some(prev) = std::env::var_os("LD_LIBRARY_PATH") {
                    paths.extend(std::env::split_paths(&prev));
                }
                if let Ok(joined) = std::env::join_paths(paths) {
                    command.env("LD_LIBRARY_PATH", joined);
                }
            }
        }
        let mut process = ServerProcess::spawn(&mut command)
            .map_err(|e| format!("cannot start CrispASR: {e}"))?;
        #[cfg(unix)]
        if let Some(path) = pid_file {
            // Dropping `process` on error kills the server, so no unrecorded orphan remains.
            write_pid_file(path, process.child.id(), &runtime.exe_path)?;
            process.pid_file = Some(path.to_path_buf());
        }
        let mut pipe = process.child.stderr.take().expect("stderr was piped");
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&stderr);
        process.drain = Some(
            thread::Builder::new()
                .name("crispasr-stderr".into())
                .spawn(move || {
                    let mut buf = [0; 1024];
                    while let Ok(n @ 1..) = pipe.read(&mut buf) {
                        let mut tail = lock(&log);
                        let excess = (tail.len() + n).saturating_sub(LOG_TAIL_BYTES);
                        tail.drain(..excess);
                        tail.extend_from_slice(&buf[..n]);
                    }
                })
                .map_err(|e| format!("cannot capture CrispASR stderr: {e}"))?,
        );
        Ok(Self {
            runtime: runtime.clone(),
            model: model.clone(),
            port,
            key,
            process: Mutex::new(Some(process)),
            stderr,
        })
    }

    fn url(&self, path: &str) -> LoopbackUrl {
        LoopbackUrl {
            host: "127.0.0.1".into(),
            port: self.port,
            path: path.into(),
        }
    }

    fn check_running(&self) -> Result<(), String> {
        let mut process = lock(&self.process);
        let process = process.as_mut().ok_or("CrispASR was stopped")?;
        match process
            .child
            .try_wait()
            .map_err(|e| format!("cannot inspect CrispASR process: {e}"))?
        {
            Some(status) => Err(format!("CrispASR exited ({status})")),
            None => Ok(()),
        }
    }

    fn wait_ready(&self) -> Result<(), String> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let url = self.url("/health");
        loop {
            self.check_running()?;
            let timeout =
                Duration::from_millis(500).min(deadline.saturating_duration_since(Instant::now()));
            if timeout.is_zero() {
                return Err("CrispASR did not become ready within 60 seconds".into());
            }
            if let Ok(response) = loopback_request("GET", &url, None, timeout, timeout) {
                if response.status == 200 {
                    let health: Value = serde_json::from_reader(response.take(4096))
                        .map_err(|e| format!("invalid CrispASR health response: {e}"))?;
                    if health["status"] == "ok" && health["backend"] == BACKEND {
                        return self.check_running();
                    }
                    return Err(
                        "CrispASR health response reported an unexpected status or backend".into(),
                    );
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn transcribe(
        &self,
        language: &str,
        audio: AudioInput<impl Read>,
    ) -> Result<VerboseTranscript, String> {
        let timeout = request_timeout(audio.duration_ms, audio.bytes);
        let boundary = Uuid::new_v4().simple().to_string();
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let (length, reader) = multipart(&boundary, language, audio);
        let response = loopback_request_with_body(
            "POST",
            &self.url("/v1/audio/transcriptions"),
            Some(LoopbackBody {
                content_type: &content_type,
                length,
                reader,
            }),
            Some(&self.key),
            CONNECT_TIMEOUT,
            timeout,
        )
        .map_err(|e| format!("CrispASR transcription request failed: {e}"))?;
        if response.status != 200 {
            return Err(format!(
                "CrispASR transcription failed (HTTP {})",
                response.status
            ));
        }
        serde_json::from_reader(io::BufReader::new(response))
            .map_err(|e| format!("invalid CrispASR transcription JSON: {e}"))
    }

    fn stop(&self) {
        lock(&self.process).take();
    }

    fn diagnostic(&self, reason: &str) -> String {
        let tail = lock(&self.stderr);
        let safe =
            redact_log_message(&String::from_utf8_lossy(&tail).replace(&self.key, "[REDACTED]"));
        if safe.trim().is_empty() {
            reason.to_owned()
        } else {
            format!("{reason}\n{}", safe.trim())
        }
    }
}

pub(crate) struct ServerProcess {
    child: Child,
    drain: Option<JoinHandle<()>>,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    #[cfg(unix)]
    pid_file: Option<PathBuf>,
}

impl ServerProcess {
    pub(crate) fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    #[cfg(unix)]
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        Ok(Self {
            child: command.process_group(0).spawn()?,
            drain: None,
            pid_file: None,
        })
    }

    #[cfg(windows)]
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::{JobObjects::*, Threading::CREATE_NO_WINDOW};

        // Closing the job handle kills the server and any descendants, even on abrupt app exit.
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let job = unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(handle);
            if SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            job
        };
        let mut child = command.creation_flags(CREATE_NO_WINDOW).spawn()?;
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            let error = io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok(Self {
            child,
            drain: None,
            job: Some(job),
        })
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        #[cfg(windows)]
        drop(self.job.take());
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(unix)]
        if let Some(path) = self.pid_file.take() {
            let _ = fs::remove_file(path);
        }
        if let Some(drain) = self.drain.take() {
            let _ = drain.join();
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct VerboseTranscript {
    language: String,
    text: String,
    segments: Vec<VerboseSegment>,
}

#[derive(Deserialize)]
struct VerboseSegment {
    text: String,
    #[serde(default)]
    words: Vec<TimedWord>,
}

#[derive(Deserialize)]
struct TimedWord {
    word: String,
    start: f64,
    end: f64,
}

impl VerboseTranscript {
    pub(crate) fn into_segments(self, offset_ms: i64) -> Result<Vec<Segment>, String> {
        let timed = split_words(&self, offset_ms)?;
        Ok(timed
            .into_iter()
            .map(|(verbatim, words)| Segment {
                segment_id: Uuid::new_v4().to_string(),
                start_ms: words.first().expect("nonempty segment").start_ms,
                end_ms: words.last().expect("nonempty segment").end_ms,
                speaker_id: None,
                speaker_kind: "unknown".into(),
                language: Some(self.language.clone()),
                verbatim,
                clean: None,
                edited: None,
                words,
            })
            .collect())
    }
}

const SENTENCE_END: [char; 5] = ['。', '！', '？', '!', '?'];

/// Associate each timed word with a slice of the actual server text. v0.8.58 reports English
/// spaces and some Japanese punctuation and characters only in `text`. Keep the timed words
/// intact and retain those original untimed characters in the surface text.
fn word_spans(segment: &VerboseSegment) -> Result<Vec<&str>, String> {
    if segment.words.is_empty() && !segment.text.trim().is_empty() {
        return Err("CrispASR segment text has no timed words".into());
    }
    let mut start = 0;
    let mut matched_end = 0;
    let mut spans = Vec::new();
    for word in &segment.words {
        let matched_start = matched_end
            + segment.text[matched_end..]
                .find(&word.word)
                .ok_or("CrispASR timed words do not align with the segment text")?;
        if matched_end != 0 {
            let gap = &segment.text[matched_end..matched_start];
            let boundary = gap
                .char_indices()
                .rev()
                .find(|(_, c)| SENTENCE_END.contains(c))
                .map_or(matched_start, |(i, c)| matched_end + i + c.len_utf8());
            spans.push(&segment.text[start..boundary]);
            start = boundary;
        }
        matched_end = matched_start + word.word.len();
    }
    if !segment.words.is_empty() {
        spans.push(&segment.text[start..]);
    }
    Ok(spans)
}

fn split_words(
    response: &VerboseTranscript,
    offset_ms: i64,
) -> Result<Vec<(String, Vec<Word>)>, String> {
    let mut segments = Vec::new();
    let mut text = String::new();
    let mut words = Vec::new();
    let mut start = 0.0;
    let mut end = 0.0;
    for input in &response.segments {
        for (word, span) in input.words.iter().zip(word_spans(input)?) {
            if word.start < 0.0 || word.end < word.start {
                return Err("CrispASR returned invalid word timestamps".into());
            }
            if !words.is_empty() && word.start >= end + 1.0 {
                text.truncate(text.trim_end().len());
                segments.push((std::mem::take(&mut text), std::mem::take(&mut words)));
            }
            if words.is_empty() {
                start = word.start;
                text.push_str(span.trim_start());
            } else {
                text.push_str(span);
            }
            end = word.end;
            words.push(Word {
                text: word.word.clone(),
                start_ms: offset_ms + (word.start * 1000.0).round() as i64,
                end_ms: offset_ms + (word.end * 1000.0).round() as i64,
                confidence: None,
            });
            if span.trim_end().ends_with(SENTENCE_END) || end >= start + 30.0 {
                text.truncate(text.trim_end().len());
                segments.push((std::mem::take(&mut text), std::mem::take(&mut words)));
            }
        }
    }
    if !words.is_empty() {
        text.truncate(text.trim_end().len());
        segments.push((text, words));
    }
    if segments.is_empty() && !response.text.trim().is_empty() {
        return Err("CrispASR returned text without timed words".into());
    }
    Ok(segments)
}

/// `<pid>\n<exe path>\n<owning app pid>\n`, written atomically.
#[cfg(unix)]
fn write_pid_file(path: &Path, pid: u32, exe: &Path) -> Result<(), String> {
    let fail = |e: io::Error| format!("cannot record the CrispASR server pid in {}: {e}", path.display());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(fail)?;
    }
    let tmp = path.with_extension("pid.tmp");
    fs::write(&tmp, format!("{pid}\n{}\n{}\n", exe.display(), std::process::id())).map_err(fail)?;
    fs::rename(&tmp, path).map_err(fail)
}

/// Stops the server recorded in `pid_file` if that pid is still an orphaned CrispASR server,
/// then removes the file. A server still owned by a live app keeps its record.
#[cfg(unix)]
fn reap_orphaned_server(pid_file: &Path) -> Result<(), String> {
    let text = match fs::read_to_string(pid_file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot read {}: {e}", pid_file.display())),
    };
    let mut lines = text.lines();
    let record = lines
        .next()
        .and_then(|l| l.trim().parse::<libc::pid_t>().ok())
        .filter(|pid| *pid > 1)
        .zip(lines.next().filter(|exe| !exe.is_empty()));
    // Records written by older versions have no owner line.
    let owner = lines.next().and_then(|l| l.trim().parse::<libc::pid_t>().ok());
    if let Some((pid, exe)) = record {
        match recorded_server_state(pid, exe, owner)? {
            RecordedServer::Orphaned => {
                // The server leads its own process group (`process_group(0)`).
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            // Keep the record so the server is still reaped if its owning app crashes later.
            RecordedServer::OwnedByLiveApp => return Ok(()),
            RecordedServer::Gone => {}
        }
    }
    fs::remove_file(pid_file).map_err(|e| format!("cannot remove {}: {e}", pid_file.display()))
}

#[cfg(unix)]
enum RecordedServer {
    /// The pid is dead or was reused by an unrelated process.
    Gone,
    Orphaned,
    OwnedByLiveApp,
}

#[cfg(unix)]
fn recorded_server_state(
    pid: libc::pid_t,
    exe: &str,
    owner: Option<libc::pid_t>,
) -> Result<RecordedServer, String> {
    let output = Command::new(crate::model_manager::system_tool("ps"))
        .args(["-ww", "-p", &pid.to_string(), "-o", "ppid=,command="])
        .output()
        .map_err(|e| format!("cannot inspect process {pid}: {e}"))?;
    if !output.status.success() {
        return Ok(RecordedServer::Gone); // `ps` exits non-zero when no such process exists.
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let (ppid, command) = line.trim_start().split_once(char::is_whitespace).unwrap_or(("", ""));
    if !(command.contains(exe) && command.contains("--server")) {
        return Ok(RecordedServer::Gone);
    }
    // A server whose app died gets a new parent: launchd/init, or on Linux a subreaper such as
    // `systemd --user`. While the parent is still the owner, a live app instance sharing this data
    // dir is using the server and it must not be killed.
    let ppid = ppid.parse::<libc::pid_t>().ok();
    let orphaned = match owner {
        Some(owner) => ppid != Some(owner),
        None => ppid == Some(1),
    };
    Ok(if orphaned { RecordedServer::Orphaned } else { RecordedServer::OwnedByLiveApp })
}

#[cfg(test)]
#[path = "tests_crispasr_engine.rs"]
mod tests;
