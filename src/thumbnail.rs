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
const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 8192;
const PREVIEW_DIMENSION: u32 = 256;

pub(crate) fn generate(root: &Dir, entry: &FileEntry) -> Option<Vec<u8>> {
    let format = ImageFormat::from_path(&entry.path).ok()?;
    if !matches!(format, ImageFormat::Jpeg | ImageFormat::Png) || entry.size > MAX_INPUT_BYTES {
        return None;
    }

    let file = root.open(&entry.path).ok()?;
    let mut input = Vec::new();
    file.take(entry.size + 1).read_to_end(&mut input).ok()?;
    if input.len() as u64 != entry.size || blake3::hash(&input).to_hex().as_str() != entry.hash {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(input), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let preview = reader
        .decode()
        .ok()?
        .thumbnail(PREVIEW_DIMENSION, PREVIEW_DIMENSION);
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 75)
        .encode_image(&preview.to_rgb8())
        .ok()?;
    Some(jpeg)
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

pub(crate) fn is_cached(state: &Path, hash: &str) -> bool {
    path(state, hash).is_ok_and(|path| path.is_file())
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

fn verify(hash: &str, data: &[u8]) -> Result<()> {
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
