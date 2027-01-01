//! Bounded, local-only previews. Never hand arbitrary file bytes to an HTML parser.
use serde::Serialize;
use std::io::{Read, Seek, SeekFrom};

#[derive(Serialize)]
pub struct Text {
    content: String,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<u64>,
}

// Align both edges to the same UTF-8 boundary for forward and backward paging.
#[cfg(all(feature = "media-library", any(desktop, mobile, test)))]
pub fn reading_page(mut reader: impl Read + Seek, page: u32) -> Result<Text, String> {
    use rustsync::plugins::library::PAGE_BYTES as BLOCK;
    let start = u64::from(page) * BLOCK;
    let prefix = start.min(3) as usize;
    reader
        .seek(SeekFrom::Start(start - prefix as u64))
        .map_err(super::message)?;
    let mut bytes = Vec::new();
    reader
        .take(BLOCK + prefix as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(super::message)?;
    let edge = |mut i: usize| {
        while i > 0 && bytes.get(i).is_some_and(|b| b & 192 == 128) {
            i -= 1;
        }
        i
    };
    if bytes.len() < prefix {
        return Err("文件已变化，请重新打开".into());
    }
    let end = edge(bytes.len().min(prefix + BLOCK as usize));
    let mut result = text(&bytes[edge(prefix)..end])?;
    result.start = Some(start - prefix as u64 + (end - result.content.len()) as u64);
    result.truncated = end < bytes.len();
    Ok(result)
}

#[cfg(all(test, feature = "media-library"))]
#[test]
fn reading_utf8_pages() {
    let source = "山河🌙".repeat(1500);
    let pages = (0..4)
        .map(|p| {
            reading_page(std::io::Cursor::new(source.as_bytes()), p)
                .unwrap()
                .content
        })
        .collect::<String>();
    assert_eq!(pages, source);
}

pub fn text(reader: impl Read) -> Result<Text, String> {
    const LIMIT: usize = 32 * 1024;
    let mut bytes = Vec::new();
    reader
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(super::message)?;
    let truncated = bytes.len() > LIMIT;
    bytes.truncate(LIMIT);
    let utf8 = match std::str::from_utf8(&bytes) {
        Ok(value) => value,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).map_err(super::message)?
        }
        Err(_) => return Err("不支持此文本编码".into()),
    };
    if utf8
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err("无法预览二进制文件".into());
    }
    Ok(Text {
        content: utf8.trim_start_matches('\u{feff}').into(),
        truncated,
        start: None,
    })
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

// Return a canonical 44-byte PCM header and at most 15 seconds of audio.
// Ignore optional metadata chunks without allocating according to untrusted sizes.
pub fn wav(mut input: impl Read + Seek) -> std::io::Result<Vec<u8>> {
    use std::io::ErrorKind::InvalidData;
    let invalid = || std::io::Error::new(InvalidData, "只支持单声道或双声道的 16 位 PCM WAV");
    let len = input.seek(SeekFrom::End(0))?;
    input.rewind()?;
    let mut header = [0; 12];
    input.read_exact(&mut header)?;
    let end = u64::from(u32_at(&header, 4)) + 8;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" || end > len {
        return Err(invalid());
    }
    let mut format = None;
    for _ in 0..128 {
        let mut chunk = [0; 8];
        input.read_exact(&mut chunk)?;
        let length = u32_at(&chunk, 4);
        let next = input.stream_position()? + u64::from(length);
        if next > end {
            return Err(invalid());
        }
        match &chunk[..4] {
            b"fmt " if length >= 16 => {
                let mut fmt = [0; 16];
                input.read_exact(&mut fmt)?;
                let rate = u32_at(&fmt, 4);
                let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
                if fmt[..2] != [1, 0]
                    || !(1..=2).contains(&channels)
                    || !(8000..=96000).contains(&rate)
                    || fmt[14..] != [16, 0]
                    || fmt[12..14] != (channels * 2).to_le_bytes()
                    || u32_at(&fmt, 8) != rate * u32::from(channels) * 2
                {
                    return Err(invalid());
                }
                format = Some(fmt);
            }
            b"data" => {
                let fmt = format.ok_or_else(invalid)?;
                if length == 0 || !length.is_multiple_of(u32::from(fmt[12])) {
                    return Err(invalid());
                }
                let bytes = length.min(u32_at(&fmt, 8) * 15);
                let mut result = Vec::with_capacity(44 + bytes as usize);
                result.extend(b"RIFF");
                result.extend((36 + bytes).to_le_bytes());
                result.extend(b"WAVEfmt ");
                result.extend(16_u32.to_le_bytes());
                result.extend(fmt);
                result.extend(b"data");
                result.extend(bytes.to_le_bytes());
                result.resize(44 + bytes as usize, 0);
                input.read_exact(&mut result[44..])?;
                return Ok(result);
            }
            _ => {}
        }
        input.seek(SeekFrom::Start(next + u64::from(length % 2)))?;
    }
    Err(invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_handles_utf8_boundaries_empty_and_binary() {
        let data = "中".repeat(12000);
        let preview = text(data.as_bytes()).unwrap();
        assert_eq!(preview.content, "中".repeat(10922));
        assert!(preview.truncated);
        assert_eq!(text(&b""[..]).unwrap().content, "");
        assert!(text(&b"abc\0def"[..]).is_err());
        assert!(text(&[0xff][..]).is_err());
    }
    #[test]
    fn wav_limits_duration_and_rejects_inconsistent_headers() {
        use std::io::Cursor;
        let mut bytes =
            b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data...."
                .to_vec();
        bytes[4..8].copy_from_slice(&320036_u32.to_le_bytes());
        bytes[40..44].copy_from_slice(&320000_u32.to_le_bytes());
        bytes.resize(320044, 0);
        let sample = wav(Cursor::new(&bytes)).unwrap();
        assert_eq!(sample.len(), 240044);
        assert_eq!(u32_at(&sample, 40), 240000);
        assert_eq!(u32_at(&sample, 4), 240036);
        bytes[22] = 10;
        assert!(wav(Cursor::new(&bytes)).is_err());
        bytes[22] = 1;
        bytes.pop();
        assert!(wav(Cursor::new(&bytes)).is_err());
    }
}
