use super::*;
use crate::asr_runtime::{RuntimeVariant, CRISPASR_VERSION};
// Only the Windows real-runtime test below uses these; ungated they warn on macOS.
#[cfg(windows)]
use crate::asr_runtime::{installed_runtime, AsrRuntimeManager, RuntimeInstallState};
#[cfg(windows)]
use crate::model_manager::{test_tone_wav, DownloadBody, ModelDownloader};
use std::io::{BufRead, BufReader, Write};

fn timed(word: &str, start: f64, end: f64) -> TimedWord {
    TimedWord {
        word: word.into(),
        start,
        end,
    }
}

fn transcript(language: &str, text: &str, words: Vec<TimedWord>) -> VerboseTranscript {
    VerboseTranscript {
        language: language.into(),
        text: text.into(),
        segments: vec![VerboseSegment {
            text: text.into(),
            words,
        }],
    }
}

#[test]
fn splits_at_punctuation_gap_and_30_seconds_with_chunk_offset() {
    let response = transcript(
        "ja",
        "講義です。次の文長い発話最後！",
        vec![
            timed("義", 0.08, 0.32),
            timed("です", 0.32, 0.9),
            timed("次の文", 0.95, 1.5),
            timed("長い", 2.5, 3.0),
            timed("発話", 3.1, 32.5),
            timed("最後", 32.6, 33.0),
        ],
    );
    let segments = response.into_segments(30_000).unwrap();
    let output: Vec<_> = segments
        .iter()
        .map(|s| (s.verbatim.as_str(), s.start_ms, s.end_ms))
        .collect();
    assert_eq!(
        output,
        [
            ("講義です。", 30_080, 30_900),
            ("次の文", 30_950, 31_500),
            ("長い発話", 32_500, 62_500),
            ("最後！", 62_600, 63_000),
        ]
    );
    let first = &segments[0].words[0];
    assert_eq!(
        (first.text.as_str(), first.start_ms, first.end_ms),
        ("義", 30_080, 30_320)
    );
    for punctuation in ["。", "！", "？", "!", "?"] {
        let text = format!("はい{punctuation}次");
        let s = transcript(
            "ja",
            &text,
            vec![timed("はい", 0.0, 0.5), timed("次", 0.5, 1.0)],
        )
        .into_segments(0)
        .unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].verbatim, format!("はい{punctuation}"));
    }
}

#[test]
fn english_word_spacing_comes_from_the_response() {
    let s = transcript(
        "en",
        "Hello, world! How are you?",
        vec![
            timed("Hello,", 0.0, 0.1),
            timed("world!", 0.2, 0.3),
            timed("How", 0.4, 0.5),
            timed("are", 0.6, 0.7),
            timed("you?", 0.8, 0.9),
        ],
    )
    .into_segments(0)
    .unwrap();
    assert_eq!(s[0].verbatim, "Hello, world!");
    assert_eq!(s[1].verbatim, "How are you?");
    assert_eq!(s[1].words[0].text, "How");
    assert!(transcript("auto", "", vec![])
        .into_segments(0)
        .unwrap()
        .is_empty());
}

#[test]
fn streams_the_expected_multipart_fields_with_exact_length() {
    let bytes = &b"RIFF\0\xff"[..];
    let audio = AudioInput {
        extension: "wav",
        bytes: bytes.len() as u64,
        reader: bytes,
        duration_ms: 500,
    };
    let (length, mut body) = multipart("test-boundary", "auto", audio);
    let mut payload = Vec::new();
    body.read_to_end(&mut payload).unwrap();
    let mut expected = b"--test-boundary\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nauto\r\n\
        --test-boundary\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\nverbose_json\r\n\
        --test-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n\
        Content-Type: application/octet-stream\r\n\r\n".to_vec();
    expected.extend_from_slice(bytes);
    expected.extend_from_slice(b"\r\n--test-boundary--\r\n");
    assert_eq!(length, expected.len() as u64);
    assert_eq!(payload, expected);
    assert!(request_timeout(600_000, 1) > request_timeout(1_000, 1));
}

#[test]
fn reuses_loopback_server_and_reaps_process_on_http_error() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let key = Uuid::new_v4().simple().to_string();
    let bearer = format!("Authorization: Bearer {key}\r\n");
    let responder = thread::spawn(move || {
        for status in [200, 200, 500] {
            for (method, path, code, body) in [
                (
                    "GET",
                    "/health",
                    200,
                    r#"{"status":"ok","backend":"cohere_v2"}"#,
                ),
                (
                    "POST",
                    "/v1/audio/transcriptions",
                    status,
                    r#"{"language":"ja","text":"","segments":[]}"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(CONNECT_TIMEOUT)).unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                assert!(request.starts_with(&format!("{method} {path} ")));
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line);
                }
                if method == "POST" {
                    assert!(headers.contains(&bearer));
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("Content-Length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    reader.read_exact(&mut vec![0; length]).unwrap();
                } else {
                    assert!(!headers.contains("Authorization:"));
                }
                write!(
                    stream,
                    "HTTP/1.0 {code} status\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        }
    });

    #[cfg(windows)]
    let mut command = Command::new("powershell.exe");
    #[cfg(windows)]
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Start-Sleep -Seconds 30",
    ]);
    #[cfg(unix)]
    let mut command = Command::new("/bin/sleep");
    #[cfg(unix)]
    command.arg("30");
    let process = ServerProcess::spawn(&mut command).unwrap();
    let runtime = InstalledRuntime {
        variant: if cfg!(windows) {
            RuntimeVariant::WindowsCpu
        } else {
            RuntimeVariant::MacosArm64
        },
        version: CRISPASR_VERSION.into(),
        exe_path: command.get_program().into(),
        threads: 1,
    };
    let weights = tempfile::NamedTempFile::new().unwrap();
    let model = AsrModel::from_file(weights.path(), "q8_0", &"a".repeat(64)).unwrap();
    let engine = CrispAsrEngine::default();
    let server = Arc::new(Server {
        runtime: runtime.clone(),
        model: model.clone(),
        port,
        key: key.clone(),
        process: Mutex::new(Some(process)),
        stderr: Arc::new(Mutex::new(format!("diagnostic key: {key}").into_bytes())),
    });
    lock(&engine.state).server = Some(Arc::clone(&server));
    let run = || {
        engine.transcribe(
            &runtime,
            &model,
            "ja",
            AudioInput {
                extension: "wav",
                bytes: 4,
                reader: &b"RIFF"[..],
                duration_ms: 1000,
            },
            0,
        )
    };
    for _ in 0..2 {
        assert!(run().unwrap().is_empty());
        assert!(Arc::ptr_eq(
            lock(&engine.state).server.as_ref().unwrap(),
            &server
        ));
    }
    let error = run().unwrap_err();
    assert!(
        error.contains("HTTP 500") && !error.contains(&key),
        "{error}"
    );
    assert!(lock(&server.process).is_none());
    assert!(lock(&engine.state).server.is_none());
    responder.join().unwrap();
    engine.shutdown();
    assert!(run().unwrap_err().contains("shutting down"));
}

#[cfg(windows)]
#[test]
#[ignore = "requires the pinned CPU archive, Nano GGUF, and Japanese WAV files"]
fn real_cpu_crispasr_transcribes_japanese_lecture() {
    struct CachedRuntimeArchive(PathBuf);
    struct Archive(File);
    impl Read for Archive {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl DownloadBody for Archive {
        fn content_length(&self) -> Option<u64> {
            self.0.metadata().ok().map(|m| m.len())
        }
    }
    impl ModelDownloader for CachedRuntimeArchive {
        fn open(&self, url: &str) -> Result<Box<dyn DownloadBody>, String> {
            assert_eq!(url, RuntimeVariant::WindowsCpu.download_url());
            let file = File::open(&self.0).map_err(|e| e.to_string())?;
            Ok(Box::new(Archive(file)))
        }
    }

    let fixture =
        |name: &str| PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")));
    let archive = fixture("LECTRA_TEST_CRISPASR_CPU_ARCHIVE");
    let weights = fixture("LECTRA_TEST_CRISPASR_GGUF");
    let wav = fixture("LECTRA_TEST_CRISPASR_JA_WAV");
    let data = tempfile::tempdir().unwrap();
    let manager = AsrRuntimeManager::new(data.path(), Arc::new(CachedRuntimeArchive(archive)));
    manager.start_install(Some("windows-cpu")).unwrap();
    let installed = manager.wait(Duration::from_secs(60));
    assert_eq!(
        installed.state,
        RuntimeInstallState::Installed,
        "{:?}",
        installed.error
    );
    let runtime = installed_runtime(data.path()).unwrap().unwrap();
    let model = AsrModel::from_file(
        &weights,
        "q8_0",
        "190d17c4cc5eb57cea55d4b8dae41ec1c033c6f7e8a7bd1efcd526d0cc4e9037",
    )
    .unwrap();
    let engine = CrispAsrEngine::default();
    let started = Instant::now();
    let segments = engine
        .transcribe(
            &runtime,
            &model,
            "ja",
            AudioInput::open(&wav, "wav", 51_800).unwrap(),
            0,
        )
        .unwrap();
    let elapsed = started.elapsed();
    let all_text = segments
        .iter()
        .map(|s| s.verbatim.as_str())
        .collect::<String>();
    assert!(
        all_text.starts_with("本日の講義では、科学技術と社会の関係について考えます。"),
        "{all_text}"
    );
    assert!(segments
        .iter()
        .all(|s| !s.words.is_empty() && s.end_ms >= s.start_ms && s.end_ms <= 51_800));
    println!(
        "{} ({}) {} segments, {}..{} ms, elapsed {:.2}s including startup; first segment: {}",
        runtime_label(&runtime),
        model.revision(),
        segments.len(),
        segments[0].start_ms,
        segments.last().unwrap().end_ms,
        elapsed.as_secs_f64(),
        segments[0].verbatim,
    );

    let tone = test_tone_wav(16_000, 1_000, 440.0, 0.1);
    let result = engine
        .transcribe(
            &runtime,
            &model,
            "auto",
            AudioInput {
                extension: "wav",
                bytes: tone.len() as u64,
                reader: Cursor::new(tone),
                duration_ms: 1000,
            },
            0,
        )
        .unwrap();
    assert!(result.is_empty(), "the test tone returned words");
    let server = Arc::clone(lock(&engine.state).server.as_ref().unwrap());
    engine.shutdown();
    assert!(lock(&server.process).is_none());
}

#[cfg(unix)]
mod orphan_reaping {
    use super::super::{reap_orphaned_server, write_pid_file};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    fn exited_within(child: &mut Child, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn fake_server_script(dir: &std::path::Path) -> std::path::PathBuf {
        let script = dir.join("fake-crispasr");
        std::fs::write(&script, "while :; do sleep 1; done\n").unwrap();
        script
    }

    fn is_running(pid: libc::pid_t) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn stops_recorded_orphan_server_and_removes_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_server_script(dir.path());
        // The intermediate shell exits, so the fake server is reparented away from it like a server
        // whose app crashed. `set -m` makes it lead its own process group, as the real one does.
        // bash, because dash (`/bin/sh` on Ubuntu) turns job control off without a terminal.
        let output = Command::new("/bin/bash")
            .arg("-c")
            .arg("set -m; /bin/sh \"$0\" --server </dev/null >/dev/null 2>&1 & echo $!")
            .arg(&script)
            .output()
            .unwrap();
        assert!(output.status.success());
        let pid: libc::pid_t = String::from_utf8(output.stdout).unwrap().trim().parse().unwrap();
        let pid_file = dir.path().join("runtimes").join("crispasr-server.pid");
        write_pid_file(&pid_file, pid as u32, &script).unwrap();
        assert!(is_running(pid));
        assert_eq!(unsafe { libc::getpgid(pid) }, pid, "fake server does not lead its process group");

        reap_orphaned_server(&pid_file).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while is_running(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!is_running(pid), "orphan server was not stopped");
        assert!(!pid_file.exists());
    }

    #[test]
    fn leaves_server_owned_by_a_live_app_running() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_server_script(dir.path());
        let mut child = Command::new("/bin/sh")
            .arg(&script)
            .arg("--server")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid_file = dir.path().join("crispasr-server.pid");
        write_pid_file(&pid_file, child.id(), &script).unwrap();

        reap_orphaned_server(&pid_file).unwrap();

        assert!(!exited_within(&mut child, Duration::from_millis(300)), "live app's server was killed");
        assert!(pid_file.exists(), "live app's server record was removed");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn leaves_unrelated_process_with_reused_pid_running() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_server_script(dir.path());
        let mut unrelated = Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
        let pid_file = dir.path().join("crispasr-server.pid");
        write_pid_file(&pid_file, unrelated.id(), &script).unwrap();

        reap_orphaned_server(&pid_file).unwrap();

        assert!(!exited_within(&mut unrelated, Duration::from_millis(300)), "unrelated process was killed");
        assert!(!pid_file.exists());
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
    }

    #[test]
    fn missing_pid_file_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        reap_orphaned_server(&dir.path().join("crispasr-server.pid")).unwrap();
    }
}
