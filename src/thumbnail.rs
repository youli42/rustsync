use std::{
    fs::{self, File},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use cap_std::fs::Dir;
use image::{ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use tempfile::NamedTempFile;

use crate::catalog::{FileEntry, validate_hash};

pub(crate) const MAX_BYTES: usize = 256 * 1024;
pub(crate) const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 8192;
use crate::IndexQuality;

fn image_format(path: &Path) -> Option<ImageFormat> {
    use ImageFormat::*;
    match ImageFormat::from_path(path).ok()? {
        format @ (Jpeg | Png | Gif | WebP | Bmp | Ico | Tiff | Qoi | Pnm) => Some(format),
        _ => None,
    }
}

pub(crate) fn dimensions(root: &Dir, entry: &FileEntry) -> Option<(u32, u32)> {
    let format = image_format(Path::new(&entry.path))?;
    let file = root.open(&entry.path).ok()?;
    ImageReader::with_format(std::io::BufReader::new(file), format)
        .into_dimensions()
        .ok()
}

pub(crate) fn generate(root: &Dir, entry: &FileEntry, quality: IndexQuality) -> Option<Vec<u8>> {
    let format = image_format(Path::new(&entry.path))?;
    if entry.size > MAX_INPUT_BYTES {
        return None;
    }

    let file = root.open(&entry.path).ok()?;
    let mut input = Vec::new();
    file.take(entry.size + 1).read_to_end(&mut input).ok()?;
    if input.len() as u64 != entry.size || blake3::hash(&input).to_hex().as_str() != entry.hash {
        return None;
    }
    encode(&input, format, quality)
}

pub(crate) fn supported(path: &str) -> bool {
    image_format(Path::new(path)).is_some()
}

// Only derive optional data from the exact content named in the current index.
pub(crate) fn derive(
    file: File,
    entry: &FileEntry,
    preview: bool,
    quality: IndexQuality,
) -> Option<([u32; 2], Option<Vec<u8>>)> {
    let format = image_format(Path::new(&entry.path))?;
    if entry.size > MAX_INPUT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(entry.size + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != entry.size || blake3::hash(&bytes).to_hex().as_str() != entry.hash {
        return None;
    }
    let (width, height) = ImageReader::with_format(Cursor::new(&bytes), format)
        .into_dimensions()
        .ok()?;
    Some((
        [width, height],
        if preview {
            encode(&bytes, format, quality)
        } else {
            None
        },
    ))
}

pub(crate) fn offline_path(state: &Path, entry: &FileEntry) -> PathBuf {
    state
        .join("offline-previews")
        .join(format!("{}.jpg", entry.hash))
}

pub(crate) fn store_offline(state: &Path, entry: &FileEntry, bytes: &[u8]) -> Result<()> {
    let directory = state.join("offline-previews");
    fs::create_dir_all(&directory)?;
    ensure!(
        directory.canonicalize()? == directory,
        "invalid thumbnail directory"
    );
    let mut temp = NamedTempFile::new_in(&directory)?;
    temp.write_all(bytes)?;
    temp.persist(offline_path(state, entry))?;
    Ok(())
}

pub fn browser_thumbnail(path: &Path) -> Option<Vec<u8>> {
    let format = image_format(path)?;
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_INPUT_BYTES {
        return None;
    }
    let mut input = Vec::new();
    file.take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut input)
        .ok()?;
    (input.len() as u64 <= MAX_INPUT_BYTES)
        .then(|| encode(&input, format, IndexQuality::Standard))
        .flatten()
}

/// Windows thumbnail providers can return a bitmap instead of an encoded JPEG.
pub fn normalize_cover(bytes: &[u8]) -> Option<Vec<u8>> {
    let format = image::guess_format(bytes).ok()?;
    encode(bytes, format, IndexQuality::High)
}

fn encode(input: &[u8], format: ImageFormat, quality: IndexQuality) -> Option<Vec<u8>> {
    let (edge, jpeg_quality) = match quality {
        IndexQuality::Compact => (128, 55),
        IndexQuality::Standard => (256, 75),
        IndexQuality::High => (512, 90),
    };
    let mut reader = ImageReader::with_format(Cursor::new(input), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let preview = reader.decode().ok()?.thumbnail(edge, edge).to_rgb8();
    for q in [jpeg_quality, 65] {
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, q)
            .encode_image(&preview)
            .ok()?;
        if jpeg.len() <= MAX_BYTES {
            return Some(jpeg);
        }
    }
    None
}

/// 接收端缓存缩略图的目录。
pub(crate) fn directory(state: &Path) -> PathBuf {
    state.join("previews")
}

/// 发布端缩略图单独一个目录：接收端的缓存回收不会碰到它。
pub(crate) fn share_directory(state: &Path) -> PathBuf {
    state.join("share-previews")
}

pub(crate) fn path(state: &Path, hash: &str) -> Result<PathBuf> {
    path_in(&directory(state), hash)
}

fn path_in(directory: &Path, hash: &str) -> Result<PathBuf> {
    validate_hash(hash)?;
    Ok(directory.join(format!("{hash}.jpg")))
}

pub(crate) fn read(state: &Path, hash: &str) -> Result<Vec<u8>> {
    read_in(&directory(state), hash)
}

pub(crate) fn read_in(directory: &Path, hash: &str) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path_in(directory, hash)?)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    verify(hash, &data)?;
    Ok(data)
}

pub(crate) fn store(state: &Path, hash: &str, data: &[u8]) -> Result<()> {
    store_in(&directory(state), hash, data)
}

pub(crate) fn store_in(directory: &Path, hash: &str, data: &[u8]) -> Result<()> {
    verify(hash, data)?;
    let location = path_in(directory, hash)?;
    fs::create_dir_all(directory)?;
    let mut temp = NamedTempFile::new_in(directory)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(location)
        .context("publish verified thumbnail")?;
    Ok(())
}

pub(crate) fn verify(hash: &str, data: &[u8]) -> Result<()> {
    ensure!(
        data.len() <= MAX_BYTES && data.starts_with(&[0xff, 0xd8, 0xff]),
        "invalid JPEG thumbnail"
    );
    ensure!(
        blake3::hash(data).to_hex().as_str() == hash,
        "thumbnail hash mismatch"
    );
    Ok(())
}
