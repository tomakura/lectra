//! Recorded chunks are stored as Ogg Opus (16 kHz mono, 48 kbps) and decoded back to PCM WAV for
//! transcription and playback. The sample count is preserved, so timestamps stay aligned.

use crate::audio_capture::{encode_wav_pcm16, parse_pcm_wav, TARGET_SAMPLE_RATE};
use ogg::{PacketReader, PacketWriteEndInfo, PacketWriter};
use opusic_sys as opus;
use std::io::{Cursor, Error, ErrorKind};
use std::path::Path;

const BITRATE: i32 = 48_000;
/// 20 ms at 16 kHz.
const FRAME: usize = 320;
/// Ogg Opus positions are always counted at 48 kHz.
const GRANULE_PER_SAMPLE: u64 = 48_000 / TARGET_SAMPLE_RATE as u64;
/// Largest packet the decoder can return (120 ms at 16 kHz).
const MAX_DECODED: usize = 1_920;

fn invalid(what: &str) -> Error {
    Error::new(ErrorKind::InvalidData, format!("Opus: {what}"))
}

struct Encoder(*mut opus::OpusEncoder);
impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by `opus_encoder_create` and destroyed once.
        unsafe { opus::opus_encoder_destroy(self.0) }
    }
}

struct Decoder(*mut opus::OpusDecoder);
impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by `opus_decoder_create` and destroyed once.
        unsafe { opus::opus_decoder_destroy(self.0) }
    }
}

/// Encode a 16 kHz mono PCM16 WAV as Ogg Opus.
pub fn encode(wav: &[u8]) -> std::io::Result<Vec<u8>> {
    let pcm = parse_pcm_wav(wav)
        .filter(|p| (p.sample_rate, p.channels, p.bits_per_sample) == (TARGET_SAMPLE_RATE, 1, 16))
        .ok_or_else(|| invalid("expected 16 kHz mono PCM16"))?;
    let mut samples: Vec<i16> = pcm.data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    let length = samples.len() as u64;

    let mut error = 0;
    // SAFETY: valid rate/channel arguments; `error` outlives the call.
    let raw = unsafe {
        opus::opus_encoder_create(TARGET_SAMPLE_RATE as i32, 1, opus::OPUS_APPLICATION_AUDIO, &mut error)
    };
    if raw.is_null() || error != opus::OPUS_OK {
        return Err(invalid("cannot create encoder"));
    }
    let encoder = Encoder(raw);
    let mut lookahead: i32 = 0;
    // SAFETY: live encoder; each request gets the argument type libopus documents for it.
    unsafe {
        if opus::opus_encoder_ctl(encoder.0, opus::OPUS_SET_BITRATE_REQUEST, BITRATE) != opus::OPUS_OK
            || opus::opus_encoder_ctl(encoder.0, opus::OPUS_GET_LOOKAHEAD_REQUEST, &mut lookahead as *mut i32)
                != opus::OPUS_OK
        {
            return Err(invalid("cannot configure encoder"));
        }
    }
    let pre_skip = lookahead as u64 * GRANULE_PER_SAMPLE;
    let end = pre_skip + length * GRANULE_PER_SAMPLE;
    // Flush the encoder delay so the last samples are not lost, then fill the final frame.
    samples.resize((samples.len() + lookahead as usize).div_ceil(FRAME).max(1) * FRAME, 0);

    let mut head = b"OpusHead\x01\x01".to_vec();
    head.extend_from_slice(&(pre_skip as u16).to_le_bytes());
    head.extend_from_slice(&TARGET_SAMPLE_RATE.to_le_bytes());
    head.extend_from_slice(&[0, 0, 0]); // gain, mapping family
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&6u32.to_le_bytes());
    tags.extend_from_slice(b"lectra");
    tags.extend_from_slice(&0u32.to_le_bytes());

    let mut out = Vec::new();
    let mut writer = PacketWriter::new(&mut out);
    writer.write_packet(head, 1, PacketWriteEndInfo::EndPage, 0)?;
    writer.write_packet(tags, 1, PacketWriteEndInfo::EndPage, 0)?;
    let frames = samples.len() / FRAME;
    let mut packet = [0u8; 1500];
    for (index, frame) in samples.chunks_exact(FRAME).enumerate() {
        // SAFETY: `frame` holds FRAME mono samples and `packet` advertises its real capacity.
        let written = unsafe {
            opus::opus_encode(encoder.0, frame.as_ptr(), FRAME as i32, packet.as_mut_ptr(), packet.len() as i32)
        };
        if written <= 0 {
            return Err(invalid("encoding failed"));
        }
        let (info, granule) = if index + 1 == frames {
            (PacketWriteEndInfo::EndStream, end)
        } else {
            (PacketWriteEndInfo::NormalPacket, (index as u64 + 1) * FRAME as u64 * GRANULE_PER_SAMPLE)
        };
        writer.write_packet(packet[..written as usize].to_vec(), 1, info, granule)?;
    }
    drop(writer);
    Ok(out)
}

/// Read the two header packets; returns the pre-skip (48 kHz samples).
fn read_headers(reader: &mut PacketReader<Cursor<&[u8]>>) -> std::io::Result<u64> {
    let mut next = || reader.read_packet().map_err(|e| invalid(&e.to_string()));
    let head = next()?.ok_or_else(|| invalid("missing header"))?;
    if head.data.len() < 19 || !head.data.starts_with(b"OpusHead") || head.data[9] != 1 {
        return Err(invalid("not a mono Opus stream"));
    }
    let pre_skip = u64::from(u16::from_le_bytes([head.data[10], head.data[11]]));
    next()?.ok_or_else(|| invalid("missing tags"))?;
    Ok(pre_skip)
}

/// Samples in a chunk, from the container alone (page checksums are verified, nothing is decoded).
pub fn sample_count(bytes: &[u8]) -> std::io::Result<u64> {
    let mut reader = PacketReader::new(Cursor::new(bytes));
    let pre_skip = read_headers(&mut reader)?;
    while let Some(packet) = reader.read_packet().map_err(|e| invalid(&e.to_string()))? {
        if packet.last_in_stream() {
            return Ok(packet.absgp_page().saturating_sub(pre_skip) / GRANULE_PER_SAMPLE);
        }
    }
    Err(invalid("truncated stream"))
}

/// Decode a chunk written by [`encode`] to 16 kHz mono PCM16 WAV.
pub fn decode(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    Ok(encode_wav_pcm16(&decode_samples(bytes)?, TARGET_SAMPLE_RATE, 1))
}

fn decode_samples(bytes: &[u8]) -> std::io::Result<Vec<i16>> {
    let mut reader = PacketReader::new(Cursor::new(bytes));
    let pre_skip = read_headers(&mut reader)?;
    let mut next = || reader.read_packet().map_err(|e| invalid(&e.to_string()));

    let mut error = 0;
    // SAFETY: valid rate/channel arguments; `error` outlives the call.
    let raw = unsafe { opus::opus_decoder_create(TARGET_SAMPLE_RATE as i32, 1, &mut error) };
    if raw.is_null() || error != opus::OPUS_OK {
        return Err(invalid("cannot create decoder"));
    }
    let decoder = Decoder(raw);
    let mut samples = Vec::new();
    let mut frame = [0i16; MAX_DECODED];
    let mut end = None;
    while let Some(packet) = next()? {
        // SAFETY: `packet.data` and `frame` are passed with their real lengths.
        let count = unsafe {
            opus::opus_decode(
                decoder.0,
                packet.data.as_ptr(),
                packet.data.len() as i32,
                frame.as_mut_ptr(),
                MAX_DECODED as i32,
                0,
            )
        };
        if count < 0 {
            return Err(invalid("corrupt packet"));
        }
        samples.extend_from_slice(&frame[..count as usize]);
        if packet.last_in_stream() {
            end = Some(packet.absgp_page());
        }
    }
    let end = end.ok_or_else(|| invalid("truncated stream"))?;
    let skip = (pre_skip / GRANULE_PER_SAMPLE) as usize;
    let length = (end.saturating_sub(pre_skip) / GRANULE_PER_SAMPLE) as usize;
    let audio = samples.get(skip..skip + length).ok_or_else(|| invalid("truncated stream"))?;
    Ok(audio.to_vec())
}

/// Read a stored chunk, decoding `.opus` to WAV; other formats are returned as they are.
pub fn read_chunk(path: &Path) -> std::io::Result<Vec<u8>> {
    let bytes = std::fs::read(path)?;
    if path.extension().is_some_and(|e| e == "opus") {
        decode(&bytes)
    } else {
        Ok(bytes)
    }
}

/// Interleaved PCM16 samples of a stored `.opus` or `.wav` chunk.
pub fn read_samples(path: &Path) -> std::io::Result<Vec<i16>> {
    let bytes = std::fs::read(path)?;
    if path.extension().is_some_and(|e| e == "opus") {
        return decode_samples(&bytes);
    }
    let pcm = parse_pcm_wav(&bytes)
        .filter(|p| p.bits_per_sample == 16)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "not a PCM16 WAV"))?;
    Ok(pcm.data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_keeps_length_and_signal() {
        for length in [1usize, 319, 320, 16_000, 480_000] {
            let input: Vec<i16> = (0..length)
                .map(|i| ((i as f32 * 440.0 * std::f32::consts::TAU / 16_000.0).sin() * 8_000.0) as i16)
                .collect();
            let wav = encode_wav_pcm16(&input, 16_000, 1);
            let opus = encode(&wav).unwrap();
            assert_eq!(sample_count(&opus).unwrap(), length as u64);
            let out = decode(&opus).unwrap();
            let pcm = parse_pcm_wav(&out).unwrap();
            assert_eq!(pcm.data.len(), length * 2);
            if length >= 16_000 {
                assert!(opus.len() < wav.len() / 3, "{} vs {}", opus.len(), wav.len());
                let error: f64 = pcm
                    .data
                    .chunks_exact(2)
                    .zip(&input)
                    .map(|(b, &x)| (f64::from(i16::from_le_bytes([b[0], b[1]])) - f64::from(x)).powi(2))
                    .sum();
                assert!((error / length as f64).sqrt() < 800.0, "decoded audio is shifted or damaged");
            }
        }
        assert!(decode(b"not ogg").is_err());
    }
}
