//! Assemble a playable audio file for a session (desktop `<audio>` playback).
//!
//! - Recorded sessions: PCM WAV chunks are concatenated in timeline order into ONE WAV; gaps
//!   between chunks (`start_ms` beyond the previous end) are filled with silence so transcript
//!   timestamps line up with the player position.
//! - Imported sessions (single audio or video file): converted to 16 kHz mono WAV with
//!   `/usr/bin/afconvert` on macOS or an installed `ffmpeg` elsewhere; when that is not possible the
//!   original bytes are returned with their real MIME type.

use crate::audio_capture::{encode_wav_pcm16, parse_pcm_wav};
use crate::models::AudioChunk;
use crate::playback_timeline::{Layout, Timeline};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use thiserror::Error;

/// Upper bound for the assembled payload (it is built in memory before being cached on disk).
pub const MAX_PLAYBACK_BYTES: u64 = 768 * 1024 * 1024;
/// Silence inserted for a single gap is capped (corrupt metadata must not allocate GBs).
pub(crate) const MAX_GAP_MS: i64 = 6 * 60 * 60 * 1000;
const WAVEFORM_POINTS: usize = 4_096;

#[derive(Debug, Error)]
pub enum SessionAudioError {
    #[error("session has no audio")]
    NoAudio,
    #[error("audio chunk path is invalid: {0}")]
    InvalidPath(String),
    #[error("session audio is too large for in-app playback ({0} bytes)")]
    TooLarge(u64),
    #[error("cannot assemble session audio: {0}")]
    Unsupported(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct SessionAudio {
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub duration_ms: Option<i64>,
    /// True when the bytes were produced by conversion/assembly (not the stored original).
    pub converted: bool,
}

impl SessionAudio {
    /// Summarize the exact PCM16 playback timeline without allocating another audio buffer.
    /// Other formats are decoded by the WebView.
    pub fn waveform_peaks(&self) -> Option<Vec<f32>> {
        let pcm = parse_pcm_wav(&self.bytes)?;
        if pcm.bits_per_sample != 16 {
            return None;
        }
        let frame_bytes = usize::from(pcm.channels) * 2;
        let frames = pcm.data.len() / frame_bytes;
        let count = frames.min(WAVEFORM_POINTS);
        let peaks = (0..count)
            .map(|i| {
                let start = i * frames / count * frame_bytes;
                let end = (i + 1) * frames / count * frame_bytes;
                let peak = pcm.data[start..end]
                    .chunks_exact(2)
                    .map(|sample| i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs())
                    .max()
                    .unwrap_or_default();
                f32::from(peak) / 32_768.0
            })
            .collect();
        Some(peaks)
    }
}

pub(crate) fn chunk_file(session_dir: &Path, chunk: &AudioChunk) -> Result<PathBuf, SessionAudioError> {
    let rel = Path::new(&chunk.relative_path);
    let safe = !rel.is_absolute() && rel.components().all(|c| matches!(c, Component::Normal(_)));
    if !safe {
        return Err(SessionAudioError::InvalidPath(chunk.relative_path.clone()));
    }
    Ok(session_dir.join(rel))
}

/// Build the playable audio for `chunks` (as stored under `session_dir`).
pub fn assemble(chunks: &[AudioChunk], session_dir: &Path, tmp_dir: &Path) -> Result<SessionAudio, SessionAudioError> {
    if chunks.is_empty() {
        return Err(SessionAudioError::NoAudio);
    }
    // An imported MP4/MOV may be far larger than its audio: extract the audio before the size check
    // (which `convert_to_wav` applies to its result) and without loading the video into memory.
    if let [chunk] = chunks {
        let src = chunk_file(session_dir, chunk)?;
        if src.extension().is_some_and(|e| e == "m4a" || e == "mov") {
            if let Some(wav) = convert_to_wav(&src, tmp_dir) {
                let duration_ms = parse_pcm_wav(&wav).map(|p| pcm_duration_ms(&p));
                return Ok(SessionAudio { mime_type: "audio/wav".into(), bytes: wav, duration_ms, converted: true });
            }
        }
    }
    let total: u64 = chunks.iter().map(|c| c.bytes.max(0) as u64).sum();
    if total > MAX_PLAYBACK_BYTES {
        return Err(SessionAudioError::TooLarge(total));
    }
    let mut ordered: Vec<&AudioChunk> = chunks.iter().collect();
    ordered.sort_by_key(|c| (c.start_ms, c.end_ms));

    // Stored chunks may be compressed: apply the limit to the decoded size while reading.
    let mut files: Vec<Vec<u8>> = Vec::with_capacity(ordered.len());
    let mut decoded: u64 = 0;
    for c in &ordered {
        let bytes = crate::opus_chunk::read_chunk(&chunk_file(session_dir, c)?)?;
        decoded += bytes.len() as u64;
        if decoded > MAX_PLAYBACK_BYTES {
            return Err(SessionAudioError::TooLarge(decoded));
        }
        files.push(bytes);
    }

    if files.iter().all(|b| parse_pcm_wav(b).is_some()) {
        let mut tracks: Vec<&str> = ordered.iter().map(|c| c.track_id.as_str()).collect();
        tracks.sort_unstable();
        tracks.dedup();
        if tracks.len() > 1 {
            return mix_tracks(&tracks, &ordered, &files);
        }
        return concat_wavs(&ordered, &files);
    }
    if ordered.len() == 1 {
        let chunk = ordered[0];
        let src = chunk_file(session_dir, chunk)?;
        if let Some(wav) = convert_to_wav(&src, tmp_dir) {
            let duration_ms = parse_pcm_wav(&wav).map(|p| pcm_duration_ms(&p));
            return Ok(SessionAudio { mime_type: "audio/wav".into(), bytes: wav, duration_ms, converted: true });
        }
        let bytes = files.into_iter().next().unwrap_or_default();
        return Ok(SessionAudio {
            mime_type: chunk.mime_type.clone(),
            bytes,
            duration_ms: Some(chunk.end_ms - chunk.start_ms).filter(|d| *d > 0),
            converted: false,
        });
    }
    Err(SessionAudioError::Unsupported(
        "multiple chunks in compressed or non-PCM formats cannot be concatenated".into(),
    ))
}

fn pcm_duration_ms(p: &crate::audio_capture::PcmWav<'_>) -> i64 {
    let frame = (p.channels as u64 * (p.bits_per_sample as u64 / 8).max(1)).max(1);
    (p.data.len() as u64 / frame * 1000 / p.sample_rate.max(1) as u64) as i64
}

fn concat_wavs(ordered: &[&AudioChunk], files: &[Vec<u8>]) -> Result<SessionAudio, SessionAudioError> {
    let parsed: Vec<_> = files.iter().filter_map(|b| parse_pcm_wav(b)).collect();
    let first = &parsed[0];
    let (rate, channels, bits) = (first.sample_rate, first.channels, first.bits_per_sample);
    if bits != 16 || parsed.iter().any(|p| (p.sample_rate, p.channels, p.bits_per_sample) != (rate, channels, bits)) {
        if parsed.len() == 1 {
            return Ok(SessionAudio {
                mime_type: "audio/wav".into(),
                duration_ms: Some(pcm_duration_ms(first)),
                bytes: files[0].clone(),
                converted: false,
            });
        }
        return Err(SessionAudioError::Unsupported("chunks use different PCM formats".into()));
    }
    let frame_bytes = channels as usize * 2;
    let mut samples: Vec<i16> = Vec::new();
    let mut cursor_ms: i64 = ordered[0].start_ms.max(0);
    let leading = ms_to_frames(cursor_ms.min(MAX_GAP_MS), rate) * channels as usize;
    samples.resize(leading, 0);
    for (chunk, pcm) in ordered.iter().zip(parsed.iter()) {
        let gap = chunk.start_ms - cursor_ms;
        if gap > 20 {
            let add = ms_to_frames(gap.min(MAX_GAP_MS), rate) * channels as usize;
            if (samples.len() + add) as u64 * 2 > MAX_PLAYBACK_BYTES {
                return Err(SessionAudioError::TooLarge((samples.len() + add) as u64 * 2));
            }
            samples.resize(samples.len() + add, 0);
            cursor_ms = chunk.start_ms;
        }
        let usable = pcm.data.len() / frame_bytes * frame_bytes;
        samples.extend(pcm.data[..usable].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
        cursor_ms += (usable / frame_bytes) as i64 * 1000 / rate as i64;
    }
    let duration_ms = (samples.len() / channels as usize) as i64 * 1000 / rate as i64;
    Ok(SessionAudio {
        mime_type: "audio/wav".into(),
        bytes: encode_wav_pcm16(&samples, rate, channels),
        duration_ms: Some(duration_ms),
        converted: ordered.len() > 1,
    })
}

/// Several tracks recorded at the same time (e.g. Zoom + own microphone): lay out each track on
/// the session timeline and sum them (clipped) so playback hears both, in sync.
fn mix_tracks(tracks: &[&str], ordered: &[&AudioChunk], files: &[Vec<u8>]) -> Result<SessionAudio, SessionAudioError> {
    let mut mixed: Vec<i32> = Vec::new();
    let mut format: Option<(u32, u16)> = None;
    for track in tracks {
        let (chunks, bytes): (Vec<&AudioChunk>, Vec<Vec<u8>>) = ordered
            .iter()
            .zip(files)
            .filter(|(c, _)| c.track_id == *track)
            .map(|(c, b)| (*c, b.clone()))
            .unzip();
        let one = concat_wavs(&chunks, &bytes)?;
        let pcm = parse_pcm_wav(&one.bytes).ok_or_else(|| SessionAudioError::Unsupported("track is not PCM".into()))?;
        let fmt = (pcm.sample_rate, pcm.channels);
        if *format.get_or_insert(fmt) != fmt || pcm.bits_per_sample != 16 {
            return Err(SessionAudioError::Unsupported("tracks use different PCM formats".into()));
        }
        let samples = pcm.data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as i32);
        for (i, v) in samples.enumerate() {
            if i < mixed.len() {
                mixed[i] += v;
            } else {
                mixed.push(v);
            }
        }
    }
    let (rate, channels) = format.ok_or(SessionAudioError::NoAudio)?;
    let samples: Vec<i16> = mixed.into_iter().map(|v| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16).collect();
    let duration_ms = (samples.len() / channels.max(1) as usize) as i64 * 1000 / rate.max(1) as i64;
    Ok(SessionAudio {
        mime_type: "audio/wav".into(),
        bytes: encode_wav_pcm16(&samples, rate, channels),
        duration_ms: Some(duration_ms),
        converted: true,
    })
}

pub(crate) fn ms_to_frames(ms: i64, rate: u32) -> usize {
    (ms.max(0) as u64 * rate as u64 / 1000) as usize
}

/// Decode mp3/m4a/flac/etc. to 16 kHz mono PCM WAV: macOS uses `/usr/bin/afconvert`,
/// other OSes try system `ffmpeg` when installed (best effort; `None` falls back to original).
pub(crate) fn convert_to_wav(src: &Path, tmp_dir: &Path) -> Option<Vec<u8>> {
    if cfg!(target_os = "macos") {
        convert_with_afconvert(src, tmp_dir)
    } else {
        convert_with_ffmpeg(src, tmp_dir)
    }
}

/// macOS only: decode mp3/m4a/flac/etc. to 16 kHz mono PCM WAV with the system `afconvert`.
pub(crate) fn convert_with_afconvert(src: &Path, tmp_dir: &Path) -> Option<Vec<u8>> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let tool = Path::new("/usr/bin/afconvert");
    if !tool.is_file() {
        return None;
    }
    fs::create_dir_all(tmp_dir).ok()?;
    let out = tmp_dir.join(format!("playback-{}.wav", uuid::Uuid::new_v4()));
    let status = Command::new(tool)
        .arg("-f")
        .arg("WAVE")
        .arg("-d")
        .arg("LEI16@16000")
        .arg("-c")
        .arg("1")
        .arg(src)
        .arg(&out)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok();
    let bytes = if status.map(|s| s.success()).unwrap_or(false) { fs::read(&out).ok() } else { None };
    let _ = fs::remove_file(&out);
    bytes.filter(|b| parse_pcm_wav(b).is_some() && (b.len() as u64) <= MAX_PLAYBACK_BYTES)
}

/// Linux / Windows fallback: decode m4a/mp4/aac with `ffmpeg` if available on PATH.
fn convert_with_ffmpeg(src: &Path, tmp_dir: &Path) -> Option<Vec<u8>> {
    fs::create_dir_all(tmp_dir).ok()?;
    let out = tmp_dir.join(format!("playback-{}.wav", uuid::Uuid::new_v4()));
    let status = crate::asr_runtime::hidden_command("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(src)
        .args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
        .arg(&out)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok();
    let bytes = if status.map(|s| s.success()).unwrap_or(false) { fs::read(&out).ok() } else { None };
    let _ = fs::remove_file(&out);
    bytes.filter(|b| parse_pcm_wav(b).is_some() && (b.len() as u64) <= MAX_PLAYBACK_BYTES)
}

/// Playable audio, served to the WebView by the `lectra-audio` URI scheme (byte ranges).
/// Recordings are decoded on demand (`timeline`) and only their layout and waveform are cached;
/// imports are served from `path`: the original, or its cached WAV conversion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PreparedAudio {
    #[serde(skip)]
    pub path: PathBuf,
    #[serde(skip)]
    pub timeline: Option<Arc<Timeline>>,
    /// Stored chunks that cannot be read and are played as silence.
    pub damaged_chunks: usize,
    pub mime_type: String,
    pub bytes: u64,
    pub duration_ms: Option<i64>,
    pub converted: bool,
    /// Cache key of the chunk set: changes whenever the stored audio changes.
    pub version: String,
    pub waveform_peaks: Option<Vec<f32>>,
}

#[derive(Serialize, Deserialize)]
struct CacheMeta {
    #[serde(default)]
    timeline: Option<Layout>,
    file: String,
    mime_type: String,
    bytes: u64,
    duration_ms: Option<i64>,
    converted: bool,
    waveform_peaks: Option<Vec<f32>>,
}

/// Stable fingerprint of the stored chunks (ids, hashes, sizes, timeline).
pub fn chunks_fingerprint(chunks: &[AudioChunk]) -> String {
    let mut ordered: Vec<&AudioChunk> = chunks.iter().collect();
    ordered.sort_by(|a, b| (a.start_ms, a.end_ms, &a.chunk_id).cmp(&(b.start_ms, b.end_ms, &b.chunk_id)));
    let mut h = Sha256::new();
    for c in ordered {
        h.update(format!(
            "{}|{}|{}|{}|{}|{}|{}\n",
            c.chunk_id, c.track_id, c.start_ms, c.end_ms, c.bytes, c.sha256, c.relative_path
        ));
    }
    h.finalize().iter().take(12).map(|b| format!("{:02x}", b)).collect()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

fn write_meta(path: &Path, meta: &CacheMeta) -> Result<(), SessionAudioError> {
    let json = serde_json::to_vec(meta).map_err(|e| SessionAudioError::Unsupported(e.to_string()))?;
    Ok(write_atomic(path, &json)?)
}

/// Empty the session's cache folder: files for an older chunk set are no longer valid.
fn reset_cache(cache_dir: &Path) -> std::io::Result<()> {
    // Never follow a link: the files behind it are not ours to delete.
    if fs::symlink_metadata(cache_dir).is_ok_and(|m| m.is_dir()) {
        for entry in fs::read_dir(cache_dir)?.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    fs::create_dir_all(cache_dir)
}

fn extension(chunk: &AudioChunk) -> Option<&str> {
    Path::new(&chunk.relative_path).extension()?.to_str()
}

/// Recorded audio is played on demand. A single WAV is an import (or a very short old
/// recording) and plays as it is; other imports are converted.
fn is_recorded(chunks: &[AudioChunk]) -> bool {
    chunks.iter().all(|c| matches!(extension(c), Some("opus" | "wav")))
        && (chunks.len() > 1 || chunks.first().is_some_and(|c| extension(c) == Some("opus")))
}

/// Delete the whole-recording WAV an older version cached, but only when every original is
/// still exactly what was recorded. Otherwise the copy may be the last complete audio.
pub fn drop_redundant_cache(chunks: &[AudioChunk], session_dir: &Path, cache_dir: &Path) -> bool {
    // Never follow a link: the files behind it are not ours to delete.
    if !is_recorded(chunks) || !fs::symlink_metadata(cache_dir).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let version = chunks_fingerprint(chunks);
    let (meta_path, wav) = (cache_dir.join(format!("{version}.json")), cache_dir.join(format!("{version}.wav")));
    let Some(meta) = fs::read(&meta_path).ok().and_then(|b| serde_json::from_slice::<CacheMeta>(&b).ok()) else {
        return false;
    };
    let intact = |c: &AudioChunk| {
        chunk_file(session_dir, c).ok().and_then(|p| fs::read(p).ok()).is_some_and(|bytes| {
            bytes.len() as i64 == c.bytes && crate::storage::sha256_hex(&bytes) == c.sha256
        })
    };
    if meta.timeline.is_some()
        || meta.file != format!("{version}.wav")
        || !chunks.iter().all(intact)
        || !matches!(Timeline::build(chunks, session_dir), Ok((_, 0)))
    {
        return false;
    }
    // The next playback lays the recording out again.
    fs::remove_file(wav).is_ok() && fs::remove_file(meta_path).is_ok()
}

fn prepared_timeline(timeline: Timeline, version: String, peaks: Option<Vec<f32>>, damaged: usize) -> PreparedAudio {
    PreparedAudio {
        path: PathBuf::new(),
        damaged_chunks: damaged,
        mime_type: "audio/wav".into(),
        bytes: timeline.len(),
        duration_ms: Some(timeline.duration_ms()),
        converted: true,
        version,
        waveform_peaks: peaks,
        timeline: Some(Arc::new(timeline)),
    }
}

/// Playable audio for `chunks`; the layout, waveform and any conversion are cached.
/// `cache_dir` is the per-session cache folder (derived data; safe to delete at any time).
/// The original chunks are only read, never modified.
pub fn prepare_playback(
    chunks: &[AudioChunk],
    session_dir: &Path,
    cache_dir: &Path,
    tmp_dir: &Path,
) -> Result<PreparedAudio, SessionAudioError> {
    if chunks.is_empty() {
        return Err(SessionAudioError::NoAudio);
    }
    let version = chunks_fingerprint(chunks);
    let meta_path = cache_dir.join(format!("{version}.json"));
    if let Some(hit) = fs::read(&meta_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<CacheMeta>(&b).ok())
    {
        let readable = |c: &AudioChunk| {
            chunk_file(session_dir, c).is_ok_and(|p| crate::playback_timeline::chunk_format(&p).is_ok())
        };
        if let Some(layout) = hit.timeline {
            // Otherwise rebuild below, which counts the damaged chunks.
            if chunks.iter().all(readable) {
                return Ok(prepared_timeline(Timeline::new(layout, session_dir), version, hit.waveform_peaks, 0));
            }
        } else {
            let path = if hit.file.is_empty() {
                // Served straight from the original (compressed import): no copy was made.
                chunk_file(session_dir, &chunks[0])?
            } else {
                cache_dir.join(&hit.file)
            };
            if fs::metadata(&path).map(|m| m.len() == hit.bytes).unwrap_or(false) {
                return Ok(PreparedAudio {
                    path,
                    timeline: None,
                    damaged_chunks: 0,
                    mime_type: hit.mime_type,
                    bytes: hit.bytes,
                    duration_ms: hit.duration_ms,
                    converted: hit.converted,
                    version,
                    waveform_peaks: hit.waveform_peaks.map(|v| {
                        let n = v.len();
                        if n <= WAVEFORM_POINTS {
                            return v;
                        }
                        (0..WAVEFORM_POINTS)
                            .map(|i| {
                                v[i * n / WAVEFORM_POINTS..(i + 1) * n / WAVEFORM_POINTS]
                                    .iter()
                                    .copied()
                                    .fold(0., f32::max)
                            })
                            .collect()
                    }),
                });
            }
        }
    }

    if is_recorded(chunks) {
        let (timeline, damaged) = Timeline::build(chunks, session_dir)?;
        let peaks = Some(timeline.waveform_peaks(WAVEFORM_POINTS));
        // Not cached while something is unreadable: the drive or sync client may recover.
        if damaged == 0 {
            reset_cache(cache_dir)?;
            write_meta(&meta_path, &CacheMeta {
                timeline: Some(timeline.layout.clone()),
                file: String::new(),
                mime_type: "audio/wav".into(),
                bytes: timeline.len(),
                duration_ms: Some(timeline.duration_ms()),
                converted: true,
                waveform_peaks: peaks.clone(),
            })?;
        }
        return Ok(prepared_timeline(timeline, version, peaks, damaged));
    }

    let audio = assemble(chunks, session_dir, tmp_dir)?;
    let peaks = audio.waveform_peaks();
    let is_original_import = !audio.converted && chunks.len() == 1 && chunks[0].start_ms <= 0;
    reset_cache(cache_dir)?;
    let (path, file) = if is_original_import {
        (chunk_file(session_dir, &chunks[0])?, String::new())
    } else {
        let name = format!("{version}.wav");
        let path = cache_dir.join(&name);
        write_atomic(&path, &audio.bytes)?;
        (path, name)
    };
    let bytes = fs::metadata(&path)?.len();
    let meta = CacheMeta {
        timeline: None,
        file,
        mime_type: audio.mime_type.clone(),
        bytes,
        duration_ms: audio.duration_ms,
        converted: audio.converted,
        waveform_peaks: peaks.clone(),
    };
    write_meta(&meta_path, &meta)?;
    Ok(PreparedAudio {
        path,
        timeline: None,
        damaged_chunks: 0,
        mime_type: audio.mime_type,
        bytes,
        duration_ms: audio.duration_ms,
        converted: audio.converted,
        version,
        waveform_peaks: peaks,
    })
}

/// Largest body returned for one open-ended range request (the media element asks again).
pub const MAX_RANGE_BYTES: u64 = 4 * 1024 * 1024;

/// Parse a single `Range: bytes=a-b` header against a file of `len` bytes. Returns the
/// inclusive byte range to send, `None` for an unsatisfiable range.
pub fn parse_range(header: &str, len: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (a, b) = first.split_once('-')?;
    if len == 0 {
        return None;
    }
    let (start, end) = if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        (len.saturating_sub(suffix.max(1)), len - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() { len - 1 } else { b.parse::<u64>().ok()?.min(len - 1) };
        (start, end)
    };
    if start > end || start >= len {
        return None;
    }
    Some((start, end.min(start + MAX_RANGE_BYTES - 1)))
}

/// Read `[start, end]` (inclusive) of a file.
pub fn read_range(path: &Path, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((end - start + 1) as usize);
    f.take(end - start + 1).read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(start: i64, end: i64, rel: &str, bytes: i64) -> AudioChunk {
        AudioChunk {
            chunk_id: rel.into(),
            session_id: "s".into(),
            track_id: "mic".into(),
            start_ms: start,
            end_ms: end,
            sha256: String::new(),
            bytes,
            mime_type: "audio/wav".into(),
            sample_rate: 16_000,
            channels: 1,
            gap_before_ms: 0,
            relative_path: rel.into(),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn afconvert_output_is_accepted_as_pcm() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("in.wav");
        fs::write(&src, encode_wav_pcm16(&vec![1_000; 44_100], 44_100, 1)).unwrap();
        let wav = convert_to_wav(&src, dir.path()).expect("afconvert output must parse");
        let pcm = parse_pcm_wav(&wav).unwrap();
        assert_eq!((pcm.sample_rate, pcm.channels, pcm.bits_per_sample), (16_000, 1, 16));
        assert_eq!(pcm_duration_ms(&pcm), 1_000);
    }

    #[test]
    fn concatenates_with_silence_for_gaps_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("audio/mic")).unwrap();
        let a = encode_wav_pcm16(&vec![1000i16; 16_000], 16_000, 1); // 1 s
        let b = encode_wav_pcm16(&vec![-1000i16; 8_000], 16_000, 1); // 0.5 s
        fs::write(dir.path().join("audio/mic/a.wav"), &a).unwrap();
        fs::write(dir.path().join("audio/mic/b.wav"), &b).unwrap();
        let chunks = vec![chunk(2_000, 2_500, "audio/mic/b.wav", b.len() as i64), chunk(0, 1_000, "audio/mic/a.wav", a.len() as i64)];
        let out = assemble(&chunks, dir.path(), &dir.path().join("tmp")).unwrap();
        assert_eq!(out.mime_type, "audio/wav");
        assert_eq!(out.duration_ms, Some(2_500));
        let p = parse_pcm_wav(&out.bytes).unwrap();
        assert_eq!(p.data.len(), 40_000 * 2);
        let peaks = out.waveform_peaks().unwrap();
        assert_eq!(peaks.len(), WAVEFORM_POINTS);
        assert_eq!(peaks[0], 1000.0 / 32_768.0);
        assert_eq!(peaks[WAVEFORM_POINTS / 2], 0.0);
        assert_eq!(peaks[WAVEFORM_POINTS - 1], peaks[0]);

        let evil = vec![chunk(0, 1, "../../etc/passwd", 1)];
        assert!(matches!(assemble(&evil, dir.path(), dir.path()), Err(SessionAudioError::InvalidPath(_))));
        assert!(matches!(assemble(&[], dir.path(), dir.path()), Err(SessionAudioError::NoAudio)));
    }

    #[test]
    fn waveform_preserves_peaks_in_either_channel_and_short_audio() {
        let audio = SessionAudio {
            mime_type: "audio/wav".into(),
            bytes: encode_wav_pcm16(&[0, i16::MIN, 8192, 0, 0, 0], 16_000, 2),
            duration_ms: None,
            converted: false,
        };
        assert_eq!(audio.waveform_peaks().unwrap(), vec![1.0, 0.25, 0.0]);
    }

    #[test]
    fn simultaneous_tracks_are_mixed_on_one_timeline() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("audio/zoom")).unwrap();
        fs::create_dir_all(dir.path().join("audio/mic")).unwrap();
        let z = encode_wav_pcm16(&vec![1000i16; 16_000], 16_000, 1); // 0..1 s
        let m = encode_wav_pcm16(&vec![500i16; 8_000], 16_000, 1); // 0..0.5 s
        fs::write(dir.path().join("audio/zoom/z.wav"), &z).unwrap();
        fs::write(dir.path().join("audio/mic/m.wav"), &m).unwrap();
        let mut zc = chunk(0, 1_000, "audio/zoom/z.wav", z.len() as i64);
        zc.track_id = "zoom".into();
        let mc = chunk(0, 500, "audio/mic/m.wav", m.len() as i64);
        let out = assemble(&[zc, mc], dir.path(), &dir.path().join("tmp")).unwrap();
        // not concatenated (1.5 s) but overlaid (1 s)
        assert_eq!(out.duration_ms, Some(1_000));
        let p = parse_pcm_wav(&out.bytes).unwrap();
        let s: Vec<i16> = p.data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        assert_eq!((s[0], s[7_999], s[8_000], s[15_999]), (1500, 1500, 1000, 1000));
    }

    #[test]
    fn playback_is_cached_on_disk_and_reassembled_when_chunks_change() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("audio/mic")).unwrap();
        let a = encode_wav_pcm16(&vec![1000i16; 16_000], 16_000, 1);
        fs::write(dir.path().join("audio/mic/a.wav"), &a).unwrap();
        let cache = dir.path().join("cache");
        let chunks = vec![chunk(0, 1_000, "audio/mic/a.wav", a.len() as i64)];
        let first = prepare_playback(&chunks, dir.path(), &cache, &dir.path().join("tmp")).unwrap();
        assert_eq!(first.path, dir.path().join("audio/mic/a.wav"), "one WAV is played as it is");
        assert_eq!(fs::metadata(&first.path).unwrap().len(), first.bytes);
        assert!(first.waveform_peaks.is_some());
        let again = prepare_playback(&chunks, dir.path(), &cache, &dir.path().join("tmp")).unwrap();
        assert_eq!(again, first);
        let meta_path = cache.join(format!("{}.json", first.version));
        let mut meta: CacheMeta = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        let mut old = vec![0.0; 32_768];
        old[7] = 0.9;
        meta.waveform_peaks = Some(old);
        fs::write(meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
        let hit = prepare_playback(&chunks, dir.path(), &cache, &dir.path().join("tmp")).unwrap();
        let peaks = hit.waveform_peaks.unwrap();
        assert_eq!(peaks.len(), 4096);
        assert_eq!(peaks[0], 0.9);
        // New chunk set → new version, old cache files removed.
        fs::write(cache.join("old.wav"), b"pcm").unwrap();
        let mut more = chunks.clone();
        more.push(chunk(2_000, 3_000, "audio/mic/a.wav", a.len() as i64));
        let next = prepare_playback(&more, dir.path(), &cache, &dir.path().join("tmp")).unwrap();
        assert_ne!(next.version, first.version);
        assert_eq!(next.duration_ms, Some(3_000));
        let files: Vec<_> = fs::read_dir(&cache).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(files, [format!("{}.json", next.version).as_str()], "no audio is written");
        let hit = prepare_playback(&more, dir.path(), &cache, &dir.path().join("tmp")).unwrap();
        assert_eq!(hit, next);
    }

    /// Two tracks with a gap, a rounding step, an old WAV chunk and clipping.
    fn recorded_session(dir: &Path) -> Vec<AudioChunk> {
        let mut chunks = Vec::new();
        for (track, start, samples, ext) in [
            ("mic", 0, 16_000usize, "opus"),
            ("mic", 1_000, 8_005, "opus"),
            ("mic", 1_510, 4_000, "wav"),
            ("mic", 3_000, 16_000, "opus"),
            ("zoom", 500, 40_000, "opus"),
        ] {
            let pcm: Vec<i16> = (0..samples).map(|i| ((i as f32 * 0.17).sin() * 30_000.0) as i16).collect();
            let wav = encode_wav_pcm16(&pcm, 16_000, 1);
            let bytes = if ext == "opus" { crate::opus_chunk::encode(&wav).unwrap() } else { wav };
            let rel = format!("audio/{track}/{start}.{ext}");
            fs::create_dir_all(dir.join("audio").join(track)).unwrap();
            fs::write(dir.join(&rel), &bytes).unwrap();
            let mut c = chunk(start, start + samples as i64 / 16, &rel, bytes.len() as i64);
            c.track_id = track.into();
            chunks.push(c);
        }
        chunks
    }

    #[test]
    fn on_demand_playback_equals_the_assembled_wav() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = recorded_session(dir.path());
        for chunks in [&chunks[..], &chunks[..4], &chunks[4..]] {
            let whole = assemble(chunks, dir.path(), dir.path()).unwrap();
            let (timeline, damaged) = Timeline::build(chunks, dir.path()).unwrap();
            assert_eq!((timeline.len(), damaged), (whole.bytes.len() as u64, 0));
            assert_eq!(Some(timeline.duration_ms()), whole.duration_ms);
            assert!(timeline.read(0, timeline.len() - 1) == whole.bytes, "same bytes");
            assert_eq!(timeline.waveform_peaks(WAVEFORM_POINTS), whole.waveform_peaks().unwrap());
            let end = timeline.len() - 1;
            for (a, b) in [(0, 1), (3, 43), (40, 47), (44, 44), (45, 46), (31_999, 33_001), (47_001, 60_000), (end, end)] {
                assert!(timeline.read(a, b) == whole.bytes[a as usize..=b as usize], "{a}-{b}");
            }
        }
    }

    #[test]
    fn a_damaged_chunk_is_silent_reported_and_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = &recorded_session(dir.path())[..4];
        let path = dir.path().join(&chunks[1].relative_path);
        let good = fs::read(&path).unwrap();
        let mut bad = good.clone();
        let middle = bad.len() / 2;
        bad[middle] ^= 1;
        fs::write(&path, &bad).unwrap();
        let cache = dir.path().join("cache");
        let audio = prepare_playback(chunks, dir.path(), &cache, dir.path()).unwrap();
        assert_eq!(audio.damaged_chunks, 1);
        let wav = audio.timeline.unwrap().read(0, audio.bytes - 1);
        let data = parse_pcm_wav(&wav).unwrap().data;
        assert!(data[32_000..48_000].iter().all(|b| *b == 0));
        assert!(data[..32_000].iter().any(|b| *b != 0) && data[96_000..].iter().any(|b| *b != 0));
        fs::write(&path, &good).unwrap();
        assert_eq!(prepare_playback(chunks, dir.path(), &cache, dir.path()).unwrap().damaged_chunks, 0);
        for c in chunks {
            fs::remove_file(dir.path().join(&c.relative_path)).unwrap();
        }
        assert!(Timeline::build(chunks, dir.path()).is_err(), "nothing readable is an error");
    }

    #[test]
    fn a_cached_timeline_never_falls_back_to_the_first_track_file() {
        // Two equally long tracks: the mixed WAV has the same size as either original.
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(dir.path().join("audio")).unwrap();
        let wav = encode_wav_pcm16(&vec![100i16; 16_000], 16_000, 1);
        let chunks: Vec<AudioChunk> = ["mic", "zoom"]
            .iter()
            .map(|track| {
                let rel = format!("audio/{track}.wav");
                fs::write(dir.path().join(&rel), &wav).unwrap();
                let mut c = chunk(0, 1_000, &rel, wav.len() as i64);
                c.track_id = (*track).into();
                c
            })
            .collect();
        assert_eq!(prepare_playback(&chunks, dir.path(), &cache, dir.path()).unwrap().damaged_chunks, 0);
        fs::remove_file(dir.path().join("audio/zoom.wav")).unwrap();
        let again = prepare_playback(&chunks, dir.path(), &cache, dir.path()).unwrap();
        assert_eq!(again.damaged_chunks, 1);
        assert!(again.timeline.is_some());
    }

    #[test]
    fn a_whole_recording_cached_by_an_older_version_survives_damaged_originals() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        // The originals are gone; the cached copy is all that is left to listen to.
        let chunks = vec![
            chunk(0, 1_000, "audio/mic/a.wav", 32_044),
            chunk(1_000, 2_000, "audio/mic/b.wav", 32_044),
        ];
        let version = chunks_fingerprint(&chunks);
        fs::write(cache.join(format!("{version}.wav")), b"whole").unwrap();
        let meta = format!(
            r#"{{"file":"{version}.wav","mime_type":"audio/wav","bytes":5,"duration_ms":2000,"converted":true,"waveform_peaks":null}}"#
        );
        fs::write(cache.join(format!("{version}.json")), meta).unwrap();

        let audio = prepare_playback(&chunks, dir.path(), &cache, &dir.path().join("tmp")).unwrap();
        assert_eq!(audio.path, cache.join(format!("{version}.wav")));
        assert_eq!(fs::read(&audio.path).unwrap(), b"whole");
    }

    #[cfg(unix)]
    #[test]
    fn resetting_the_cache_does_not_follow_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (elsewhere, cache) = (dir.path().join("elsewhere"), dir.path().join("cache"));
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("original.wav"), b"x").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &cache).unwrap();
        reset_cache(&cache).unwrap();
        assert!(elsewhere.join("original.wav").exists());
    }

    #[test]
    fn an_old_cache_is_dropped_only_while_every_original_is_intact() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("audio/mic")).unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let bytes = encode_wav_pcm16(&[1; 16_000], 16_000, 1);
        let chunks: Vec<_> = ["audio/mic/a.wav", "audio/mic/b.wav"]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                fs::write(dir.path().join(name), &bytes).unwrap();
                let mut c = chunk(i as i64 * 1_000, (i as i64 + 1) * 1_000, name, bytes.len() as i64);
                c.sha256 = crate::storage::sha256_hex(&bytes);
                c
            })
            .collect();
        let version = chunks_fingerprint(&chunks);
        let (wav, meta) = (cache.join(format!("{version}.wav")), cache.join(format!("{version}.json")));
        fs::write(&wav, b"whole").unwrap();
        fs::write(&meta, format!(
            r#"{{"file":"{version}.wav","mime_type":"audio/wav","bytes":5,"duration_ms":2000,"converted":true,"waveform_peaks":null}}"#
        )).unwrap();

        // Same size, different content.
        let mut changed = bytes.clone();
        *changed.last_mut().unwrap() ^= 1;
        fs::write(dir.path().join("audio/mic/b.wav"), &changed).unwrap();
        assert!(!drop_redundant_cache(&chunks, dir.path(), &cache));
        assert!(wav.exists() && meta.exists());

        fs::write(dir.path().join("audio/mic/b.wav"), &bytes).unwrap();
        assert!(drop_redundant_cache(&chunks, dir.path(), &cache));
        assert!(!wav.exists() && !meta.exists());
        assert!(prepare_playback(&chunks, dir.path(), &cache, dir.path()).unwrap().timeline.is_some());
    }

    #[test]
    fn compressed_import_is_served_from_the_original_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("audio/import")).unwrap();
        fs::write(dir.path().join("audio/import/a.mp3"), b"ID3-not-really-mp3").unwrap();
        let mut c = chunk(0, 60_000, "audio/import/a.mp3", 18);
        c.mime_type = "audio/mpeg".into();
        let cache = dir.path().join("cache");
        let out = prepare_playback(&[c.clone()], dir.path(), &cache, &dir.path().join("tmp"));
        // On macOS afconvert fails on garbage too, so both OSes serve the original.
        let out = out.unwrap();
        assert_eq!(out.path, dir.path().join("audio/import/a.mp3"));
        assert_eq!(out.mime_type, "audio/mpeg");
        assert!(out.waveform_peaks.is_none());
        let hit = prepare_playback(&[c], dir.path(), &cache, &dir.path().join("tmp")).unwrap();
        assert_eq!(hit.path, out.path);
    }

    #[test]
    fn range_header_parsing() {
        assert_eq!(parse_range("bytes=0-", 10), Some((0, 9)));
        assert_eq!(parse_range("bytes=2-4", 10), Some((2, 4)));
        assert_eq!(parse_range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(parse_range("bytes=5-100", 10), Some((5, 9)));
        assert_eq!(parse_range("bytes=10-", 10), None);
        assert_eq!(parse_range("items=0-1", 10), None);
        let big = MAX_RANGE_BYTES * 3;
        assert_eq!(parse_range("bytes=0-", big), Some((0, MAX_RANGE_BYTES - 1)));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        fs::write(&p, b"0123456789").unwrap();
        assert_eq!(read_range(&p, 2, 4).unwrap(), b"234");
    }
}
