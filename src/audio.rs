//! Decode a bounded prefix for the inspector and waveform cards. Keep seeking
//! available for MP4 track metadata at the end of an otherwise large file.
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
};
use symphonia::core::{
    audio::SampleBuffer,
    errors::Error,
    io::{MediaSource, MediaSourceStream},
    probe::Hint,
};

struct Source {
    file: File,
    remaining: usize,
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = buf.len().min(self.remaining);
        let n = self.file.read(&mut buf[..limit])?;
        self.remaining -= n;
        Ok(n)
    }
}

impl Seek for Source {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

impl MediaSource for Source {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.file.metadata().ok()?.len())
    }
}

/// Return at most 15 seconds of mono/stereo audio as 16-bit PCM WAV.
pub fn audio_clip(file: File, extension: &str) -> Result<Vec<u8>> {
    ensure!(
        matches!(extension, "mp3" | "flac" | "ogg" | "oga" | "m4a" | "aac"),
        "unsupported audio"
    );
    let mut hint = Hint::new();
    hint.with_extension(extension);
    let source = Source {
        file,
        remaining: 16 * 1024 * 1024,
    };
    let stream = MediaSourceStream::new(Box::new(source), Default::default());
    let mut format = symphonia::default::get_probe()
        .format(&hint, stream, &Default::default(), &Default::default())?
        .format;
    let track = format.default_track().context("missing audio track")?;
    let id = track.id;
    let mut decoder =
        symphonia::default::get_codecs().make(&track.codec_params, &Default::default())?;
    let mut spec = None;
    let mut bytes = vec![0; 44];
    for _ in 0..8192 {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error.into()),
        };
        if packet.track_id() != id {
            continue;
        }
        let decoded = decoder.decode(&packet)?;
        // Vorbis may prime its overlap window without yielding any samples.
        if decoded.frames() == 0 {
            continue;
        }
        let current = *decoded.spec();
        let channels = current.channels.count();
        ensure!(
            (1..=2).contains(&channels)
                && (8000..=96000).contains(&current.rate)
                && decoded.frames() <= 131072
                && *spec.get_or_insert(current) == current,
            "unsupported audio layout"
        );
        let mut samples = SampleBuffer::<i16>::new(decoded.frames() as u64, current);
        samples.copy_interleaved_ref(decoded);
        let limit = 44 + 15 * current.rate as usize * channels * 2;
        for value in samples.samples().iter().take((limit - bytes.len()) / 2) {
            bytes.extend(value.to_le_bytes());
        }
        if bytes.len() == limit {
            break;
        }
    }
    let spec = spec.context("empty audio")?;
    let channels = spec.channels.count() as u16;
    let size = bytes.len() as u32 - 44;
    ensure!(size > 0, "empty audio");
    bytes[..4].copy_from_slice(b"RIFF");
    bytes[4..8].copy_from_slice(&(size + 36).to_le_bytes());
    bytes[8..16].copy_from_slice(b"WAVEfmt ");
    bytes[16..20].copy_from_slice(&16u32.to_le_bytes());
    bytes[20..22].copy_from_slice(&1u16.to_le_bytes());
    bytes[22..24].copy_from_slice(&channels.to_le_bytes());
    bytes[24..28].copy_from_slice(&spec.rate.to_le_bytes());
    bytes[28..32].copy_from_slice(&(spec.rate * u32::from(channels) * 2).to_le_bytes());
    bytes[32..34].copy_from_slice(&(channels * 2).to_le_bytes());
    bytes[34..36].copy_from_slice(&16u16.to_le_bytes());
    bytes[36..40].copy_from_slice(b"data");
    bytes[40..44].copy_from_slice(&size.to_le_bytes());
    Ok(bytes)
}
