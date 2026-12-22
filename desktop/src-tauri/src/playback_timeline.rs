//! Playback of recorded chunks as one WAV that is never written to disk: the layout is computed
//! from the sample counts, and only the chunks overlapping a requested byte range are decoded.
//! The bytes equal what `session_audio::assemble` builds, so transcript timestamps line up.

use crate::audio_capture::{encode_wav_pcm16, parse_pcm_wav};
use crate::models::AudioChunk;
use crate::opus_chunk;
use crate::session_audio::{chunk_file, ms_to_frames, SessionAudioError, MAX_GAP_MS};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const HEADER_BYTES: u64 = 44;
/// Decoded chunks kept in memory (30 s of 16 kHz mono is about 1 MB). The media element reads
/// in small steps, so the same chunk is needed many times in a row.
const DECODED_CHUNKS: usize = 8;

/// Shared by every timeline, so opening more sessions does not use more memory.
static DECODED: Mutex<VecDeque<(PathBuf, Arc<Vec<i16>>)>> = Mutex::new(VecDeque::new());

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Placed {
    /// Position on the timeline and length, in frames.
    start: u64,
    frames: u64,
    path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Layout {
    sample_rate: u32,
    channels: u16,
    frames: u64,
    /// One time-ordered list per track; tracks are summed.
    tracks: Vec<Vec<Placed>>,
}

pub struct Timeline {
    pub(crate) layout: Layout,
    session_dir: PathBuf,
}

impl std::fmt::Debug for Timeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.layout.fmt(f)
    }
}

impl PartialEq for Timeline {
    fn eq(&self, other: &Self) -> bool {
        self.layout == other.layout && self.session_dir == other.session_dir
    }
}

/// `(sample rate, channels, frames)` of a stored chunk, without decoding Opus.
pub(crate) fn chunk_format(path: &Path) -> Result<(u32, u16, u64), SessionAudioError> {
    let bytes = std::fs::read(path)?;
    if path.extension().is_some_and(|e| e == "opus") {
        return Ok((crate::audio_capture::TARGET_SAMPLE_RATE, 1, opus_chunk::sample_count(&bytes)?));
    }
    let pcm = parse_pcm_wav(&bytes)
        .filter(|p| p.bits_per_sample == 16)
        .ok_or_else(|| SessionAudioError::Unsupported("chunk is not PCM16".into()))?;
    Ok((pcm.sample_rate, pcm.channels, pcm.data.len() as u64 / (u64::from(pcm.channels) * 2)))
}

impl Timeline {
    pub(crate) fn new(layout: Layout, session_dir: &Path) -> Self {
        Self { layout, session_dir: session_dir.to_path_buf() }
    }

    /// Lay out `chunks`. Also returns how many of them cannot be read; those play as silence.
    pub(crate) fn build(chunks: &[AudioChunk], session_dir: &Path) -> Result<(Self, usize), SessionAudioError> {
        let mut ordered: Vec<&AudioChunk> = chunks.iter().collect();
        ordered.sort_by_key(|c| (c.start_ms, c.end_ms));
        let mut read = Vec::with_capacity(ordered.len());
        let mut format = None;
        let mut first_error = None;
        for chunk in &ordered {
            match chunk_format(&chunk_file(session_dir, chunk)?) {
                Ok((rate, channels, frames)) => {
                    if *format.get_or_insert((rate, channels)) != (rate, channels) {
                        return Err(SessionAudioError::Unsupported("chunks use different PCM formats".into()));
                    }
                    read.push(Some(frames));
                }
                Err(e) => {
                    eprintln!("[lectra] unreadable audio chunk {}: {e}", chunk.chunk_id);
                    first_error.get_or_insert(e);
                    read.push(None);
                }
            }
        }
        let Some((sample_rate, channels)) = format else {
            return Err(first_error.unwrap_or(SessionAudioError::NoAudio));
        };
        let damaged = read.iter().filter(|frames| frames.is_none()).count();

        let mut names: Vec<&str> = ordered.iter().map(|c| c.track_id.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let mut frames = 0;
        let mut tracks = Vec::new();
        for name in names {
            // Same rules as `concat_wavs`: gaps up to 20 ms are rounding, not silence.
            let mut placed = Vec::new();
            let (mut cursor_ms, mut end) = (0, 0u64);
            for (chunk, known) in ordered.iter().zip(&read).filter(|(c, _)| c.track_id == name) {
                let gap = chunk.start_ms - cursor_ms;
                if gap > 20 || (placed.is_empty() && gap > 0) {
                    end += ms_to_frames(gap.min(MAX_GAP_MS), sample_rate) as u64;
                    cursor_ms = chunk.start_ms;
                }
                let length = known
                    .unwrap_or_else(|| ms_to_frames((chunk.end_ms - chunk.start_ms).min(MAX_GAP_MS), sample_rate) as u64);
                placed.push(Placed { start: end, frames: length, path: chunk.relative_path.clone() });
                end += length;
                cursor_ms += (length * 1000 / u64::from(sample_rate)) as i64;
            }
            frames = frames.max(end);
            tracks.push(placed);
        }
        let layout = Layout { sample_rate, channels, frames, tracks };
        let timeline = Self::new(layout, session_dir);
        // WAV sizes are 32-bit.
        if timeline.len() > u64::from(u32::MAX) {
            return Err(SessionAudioError::TooLarge(timeline.len()));
        }
        Ok((timeline, damaged))
    }

    fn frame_bytes(&self) -> u64 {
        u64::from(self.layout.channels) * 2
    }

    /// Size of the whole WAV in bytes.
    pub fn len(&self) -> u64 {
        HEADER_BYTES + self.layout.frames * self.frame_bytes()
    }

    pub fn duration_ms(&self) -> i64 {
        (self.layout.frames * 1000 / u64::from(self.layout.sample_rate)) as i64
    }

    fn header(&self) -> Vec<u8> {
        let mut header = encode_wav_pcm16(&[], self.layout.sample_rate, self.layout.channels);
        let data = (self.len() - HEADER_BYTES) as u32;
        header[4..8].copy_from_slice(&data.saturating_add(36).to_le_bytes());
        header[40..44].copy_from_slice(&data.to_le_bytes());
        header
    }

    /// Samples of a chunk; empty (silence) when it cannot be read.
    fn chunk(&self, path: &str) -> Arc<Vec<i16>> {
        let lock = || DECODED.lock().unwrap_or_else(|e| e.into_inner());
        let file = self.session_dir.join(path);
        if let Some((_, samples)) = lock().iter().find(|(p, _)| *p == file) {
            return Arc::clone(samples);
        }
        let samples = match opus_chunk::read_samples(&file) {
            Ok(samples) => Arc::new(samples),
            // Not kept: a disconnected drive may come back.
            Err(e) => {
                eprintln!("[lectra] unreadable audio chunk {path}: {e}");
                return Arc::default();
            }
        };
        let mut decoded = lock();
        decoded.push_back((file, Arc::clone(&samples)));
        if decoded.len() > DECODED_CHUNKS {
            decoded.pop_front();
        }
        samples
    }

    /// Mixed samples of the frames `[from, to)`.
    fn samples(&self, from: u64, to: u64) -> Vec<i16> {
        let channels = usize::from(self.layout.channels);
        let mut mixed = vec![0i32; (to - from) as usize * channels];
        for track in &self.layout.tracks {
            let first = track.partition_point(|p| p.start + p.frames <= from);
            for placed in track[first..].iter().take_while(|p| p.start < to) {
                let (start, end) = (placed.start.max(from), (placed.start + placed.frames).min(to));
                let source = self.chunk(&placed.path);
                let source = source.get((start - placed.start) as usize * channels..).unwrap_or_default();
                let target = &mut mixed[(start - from) as usize * channels..(end - from) as usize * channels];
                for (sum, sample) in target.iter_mut().zip(source) {
                    *sum += i32::from(*sample);
                }
            }
        }
        mixed.into_iter().map(|v| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16).collect()
    }

    /// Bytes `[start, end]` (inclusive, within `len`) of the WAV.
    pub fn read(&self, start: u64, end: u64) -> Vec<u8> {
        let end = (end + 1).min(self.len());
        let mut out = Vec::with_capacity(end.saturating_sub(start) as usize);
        if start < HEADER_BYTES {
            out.extend_from_slice(&self.header()[start as usize..end.min(HEADER_BYTES) as usize]);
        }
        let from = start.max(HEADER_BYTES) - HEADER_BYTES;
        let to = end.max(HEADER_BYTES) - HEADER_BYTES;
        if from < to {
            let first = from / self.frame_bytes();
            let samples = self.samples(first, to.div_ceil(self.frame_bytes()));
            let skip = (from - first * self.frame_bytes()) as usize;
            out.extend(samples.iter().flat_map(|s| s.to_le_bytes()).skip(skip).take((to - from) as usize));
        }
        out
    }

    /// Peak level of `points` equal parts, decoding about 30 s at a time.
    pub(crate) fn waveform_peaks(&self, points: usize) -> Vec<f32> {
        let frames = self.layout.frames;
        let count = frames.min(points as u64);
        let mut peaks = vec![0u16; count as usize];
        let step = u64::from(self.layout.sample_rate) * 30;
        let mut index = 0;
        for from in (0..frames).step_by(step as usize) {
            let to = (from + step).min(frames);
            for (offset, frame) in self.samples(from, to).chunks_exact(usize::from(self.layout.channels)).enumerate() {
                while (index + 1) * frames / count <= from + offset as u64 {
                    index += 1;
                }
                let level = frame.iter().map(|s| s.unsigned_abs()).max().unwrap_or_default();
                peaks[index as usize] = peaks[index as usize].max(level);
            }
        }
        peaks.into_iter().map(|p| f32::from(p) / 32_768.0).collect()
    }
}
