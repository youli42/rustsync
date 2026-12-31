//! Host-only, read-only grants. Never pass a token, OS path or file handle to QuickJS.
use crate::plugins::Access;
use anyhow::{Result, anyhow, bail, ensure};
use http::{Method, Response, header};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

const MAX_FILE: u64 = 64 << 20;
const MAX_ENTRIES: usize = 4096;
const CHUNK: u64 = 64 << 10;
const WINDOW: u64 = 1024 * 1024;
const TTL: Duration = Duration::from_secs(1800);

#[derive(Serialize, Clone)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    #[serde(skip)]
    slot: usize,
}
#[derive(Serialize)]
pub struct Opened {
    pub token: String,
    pub entries: Vec<Entry>,
    pub mime: Option<&'static str>,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum ReadRequest {
    Page {
        index: usize,
        thumbnail: bool,
    },
    Bytes {
        index: usize,
        offset: u64,
        length: u64,
    },
}

struct Grant {
    plugin: String,
    repo: String,
    touched: Instant,
    data: Arc<Mutex<Resource>>,
}
struct Resource {
    access: Access,
    file: File,
    entries: Vec<Entry>,
    mime: Option<&'static str>,
    cache: Option<(usize, Vec<u8>)>,
    format: Option<Format>,
}
#[derive(Clone, Copy)]
enum Format {
    Zip,
    Rar,
}
static GRANTS: LazyLock<Mutex<HashMap<String, Grant>>> = LazyLock::new(Default::default);
pub static DECODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

fn extension(path: &str) -> String {
    path.rsplit_once('.')
        .map_or(String::new(), |(_, s)| s.to_ascii_lowercase())
}
fn media_type(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        _ => return None,
    })
}
fn entry(name: &str, size: u64, slot: usize, comic: bool) -> Option<Entry> {
    let name = name.replace('\\', "/");
    if name.len() > 1024
        || name.contains([':', '\0'])
        || name
            .split('/')
            .any(|p| matches!(p, "" | "." | ".." | "__MACOSX") || p.starts_with("._"))
    {
        return None;
    }
    if comic
        && !matches!(
            extension(&name).as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif"
        )
    {
        return None;
    }
    Some(Entry { name, size, slot })
}
fn rar(input: &mut File) -> Result<rar_reader::Archive<&mut File>> {
    let mut limits = rar_reader::Limits::default();
    limits.max_entries = MAX_ENTRIES as u32;
    limits.max_entry_size = MAX_FILE;
    limits.max_memory = 96 << 20;
    limits.max_total_size = 2 << 30;
    limits.max_volumes = 1;
    limits.sfx_search = 0;
    input.rewind()?;
    Ok(rar_reader::Archive::with_limits(input, limits)?)
}
fn zip_reader(input: &mut File) -> Result<zip::ZipArchive<&mut File>> {
    // Bound the central directory before allocating its entry table. No ZIP64 or split volumes.
    let size = input.metadata()?.len();
    let tail = size.min(65557);
    input.seek(SeekFrom::End(-(tail as i64)))?;
    let mut buf = vec![0; tail as usize];
    input.read_exact(&mut buf)?;
    let pos = buf
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .ok_or_else(|| anyhow!("缺少 ZIP 目录"))?;
    let e = &buf[pos..];
    ensure!(
        e.len() >= 22
            && e[4..8] == [0; 4]
            && u16::from_le_bytes([e[10], e[11]]) as usize <= MAX_ENTRIES
            && u32::from_le_bytes(e[12..16].try_into()?) <= 8 << 20
            && (pos < 20 || &buf[pos - 20..pos - 16] != b"PK\x06\x07"),
        "不支持分卷、ZIP64 或超大目录"
    );
    input.rewind()?;
    let archive = zip::ZipArchive::new(input)?;
    ensure!(archive.len() <= MAX_ENTRIES, "压缩包条目过多");
    Ok(archive)
}
fn list(file: &mut File, kind: Format, comic: bool) -> Result<Vec<Entry>> {
    ensure!(file.metadata()?.len() <= 2 << 30, "压缩包超过 2 GiB");
    let mut entries = Vec::new();
    match kind {
        Format::Zip => {
            let mut z = zip_reader(file)?;
            for i in 0..z.len() {
                let member = z.by_index_raw(i)?;
                if !member.is_file() || member.is_symlink() {
                    continue;
                }
                if let Some(item) = entry(member.name(), member.size(), i, comic) {
                    ensure!(!member.encrypted(), "不支持加密 ZIP");
                    entries.push(item);
                }
            }
        }
        Format::Rar => {
            let a = rar(file)?;
            ensure!(!a.is_multi_volume(), "不支持分卷 RAR");
            for (i, m) in a.entries().iter().enumerate() {
                if m.is_file()
                    && !m.is_link()
                    && let Some(item) = entry(&m.name, m.size, i, comic)
                {
                    ensure!(!m.encrypted, "不支持加密 RAR");
                    entries.push(item);
                }
            }
        }
    }
    ensure!(!entries.is_empty(), "压缩包中没有可读取的条目");
    ensure!(
        entries.iter().all(|e| e.size <= MAX_FILE),
        "单个条目超过 64 MiB"
    );
    ensure!(
        entries.iter().map(|e| e.size).sum::<u64>() <= 2 << 30,
        "解压总量超过 2 GiB"
    );
    ensure!(
        entries.iter().map(|e| e.name.len()).sum::<usize>() <= 768 * 1024,
        "文件名清单过大"
    );
    Ok(entries)
}
fn extract(file: &mut File, format: Format, item: &Entry) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    match format {
        Format::Zip => {
            let mut a = zip_reader(file)?;
            let member = a.by_index(item.slot)?;
            ensure!(
                member.is_file()
                    && !member.is_symlink()
                    && member.name().replace('\\', "/") == item.name
                    && member.size() == item.size,
                "压缩包已改变"
            );
            member.take(item.size + 1).read_to_end(&mut output)?;
        }
        Format::Rar => {
            let mut a = rar(file)?;
            let member = a
                .entries()
                .get(item.slot)
                .ok_or_else(|| anyhow!("条目不存在"))?;
            ensure!(
                member.is_file()
                    && !member.is_link()
                    && member.name.replace('\\', "/") == item.name
                    && member.size == item.size,
                "压缩包已改变"
            );
            a.extract(item.slot, &mut output)?;
        }
    }
    ensure!(output.len() as u64 == item.size, "压缩包数据长度不符");
    Ok(output)
}

/// Read one small metadata member without extracting paths or modifying the archive.
#[cfg(feature = "media-library")]
pub fn comic_info(mut file: File, path: &str) -> Result<String> {
    let kind = match extension(path).as_str() {
        "cbz" => Format::Zip,
        "cbr" => Format::Rar,
        _ => anyhow::bail!("仅支持 CBZ 或 CBR"),
    };
    let mut matches = list(&mut file, kind, false)?.into_iter().filter(|item| {
        item.name
            .rsplit('/')
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case("ComicInfo.xml"))
    });
    let item = matches
        .next()
        .ok_or_else(|| anyhow!("没有 ComicInfo.xml"))?;
    ensure!(
        matches.next().is_none() && item.size <= 131072,
        "存在多个或过大的 ComicInfo.xml"
    );
    Ok(String::from_utf8(extract(&mut file, kind, &item)?)?)
}

fn read_range(f: &mut File, offset: u64, len: u64) -> Result<Vec<u8>> {
    let mut data = vec![0; len as usize];
    f.seek(SeekFrom::Start(offset))?;
    f.read_exact(&mut data)?;
    Ok(data)
}

impl Resource {
    fn read(&mut self, request: ReadRequest) -> Result<Vec<u8>> {
        match request {
            ReadRequest::Page { index, thumbnail } => {
                ensure!(self.access == Access::Comic, "无漫画读取权限");
                let item = self.entries.get(index).ok_or_else(|| anyhow!("页码无效"))?;
                let bytes = extract(
                    &mut self.file,
                    self.format.ok_or_else(|| anyhow!("不是压缩包"))?,
                    item,
                )?;
                if thumbnail {
                    return crate::normalize_cover(&bytes).ok_or_else(|| anyhow!("无法生成缩略图"));
                }
                Ok(bytes)
            }
            ReadRequest::Bytes {
                index,
                offset,
                length,
            } => {
                ensure!(
                    matches!(self.access, Access::File | Access::Archive),
                    "未授权字节读取"
                );
                let item = self
                    .entries
                    .get(index)
                    .ok_or_else(|| anyhow!("文件编号无效"))?;
                ensure!(
                    offset <= item.size && (1..=CHUNK).contains(&length),
                    "读取范围无效"
                );
                let len = length.min(item.size - offset);
                if let Some(kind) = self.format {
                    if !self.cache.as_ref().is_some_and(|(i, _)| *i == index) {
                        self.cache = None;
                        self.cache = Some((index, extract(&mut self.file, kind, item)?));
                    }
                    Ok(
                        self.cache.as_ref().unwrap().1[offset as usize..(offset + len) as usize]
                            .to_vec(),
                    )
                } else {
                    read_range(&mut self.file, offset, len)
                }
            }
        }
    }
}

pub fn open(
    plugin: String,
    repo: String,
    access: Access,
    name: String,
    mut file: File,
) -> Result<Opened> {
    let ext = extension(&name);
    let format = match access {
        Access::Archive | Access::Comic => Some(match ext.as_str() {
            "cbz" | "zip" | "epub" => Format::Zip,
            "cbr" | "rar" => Format::Rar,
            _ => bail!("压缩格式不受支持"),
        }),
        Access::Gallery => bail!("画廊不能打开文件"),
        _ => None,
    };
    let mime = if access == Access::Media {
        Some(media_type(&ext).ok_or_else(|| anyhow!("媒体格式不受支持"))?)
    } else {
        None
    };
    let entries = if let Some(kind) = format {
        list(&mut file, kind, access == Access::Comic)?
    } else {
        vec![Entry {
            name,
            size: file.metadata()?.len(),
            slot: 0,
        }]
    };
    let data = Resource {
        access,
        file,
        entries: entries.clone(),
        mime,
        format,
        cache: None,
    };
    use ring::rand::SecureRandom;
    let mut random = [0; 32];
    ring::rand::SystemRandom::new().fill(&mut random)?;
    let token = blake3::Hash::from_bytes(random).to_string();
    let mut map = GRANTS.lock().unwrap();
    map.retain(|_, g| g.touched.elapsed() < TTL);
    ensure!(map.len() < 12, "打开的资源过多，请先关闭其他阅读窗口");
    map.insert(
        token.clone(),
        Grant {
            plugin,
            repo,
            touched: Instant::now(),
            data: Arc::new(Mutex::new(data)),
        },
    );
    Ok(Opened {
        token,
        entries,
        mime,
    })
}

fn lookup(token: &str) -> Result<Arc<Mutex<Resource>>> {
    let mut map = GRANTS.lock().unwrap();
    map.retain(|_, g| g.touched.elapsed() < TTL);
    let g = map
        .get_mut(token)
        .ok_or_else(|| anyhow!("授权已过期，请重新打开"))?;
    g.touched = Instant::now();
    Ok(g.data.clone())
}
pub fn close(token: &str) {
    GRANTS.lock().unwrap().remove(token);
}
pub fn revoke_scoped(id: &str, keep: impl Fn(&str) -> bool) {
    GRANTS
        .lock()
        .unwrap()
        .retain(|_, g| g.plugin != id || keep(&g.repo));
}
pub fn revoke_plugin(id: &str) {
    GRANTS.lock().unwrap().retain(|_, g| g.plugin != id);
}
pub fn revoke_repo(id: &str) {
    GRANTS.lock().unwrap().retain(|_, g| g.repo != id);
}
pub fn read(token: &str, request: ReadRequest) -> Result<Vec<u8>> {
    let data = lookup(token)?;
    let bytes = data
        .lock()
        .map_err(|_| anyhow!("资源不可用"))?
        .read(request)?;
    lookup(token)?;
    Ok(bytes)
}

fn range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (a, b) = value.strip_prefix("bytes=")?.split_once('-')?;
    let start = if a.is_empty() {
        size.saturating_sub(b.parse().ok()?)
    } else {
        a.parse().ok()?
    };
    let end = if b.is_empty() || a.is_empty() {
        size.checked_sub(1)?
    } else {
        b.parse::<u64>().ok()?.min(size.checked_sub(1)?)
    };
    if start > end {
        return None;
    }
    Some((start, (end - start + 1).min(WINDOW)))
}
pub fn media(token: &str, method: &Method, headers: &http::HeaderMap) -> Response<Vec<u8>> {
    let fail = |status| Response::builder().status(status).body(vec![]).unwrap();
    if !matches!(*method, Method::GET | Method::HEAD) {
        return fail(405);
    }
    let Ok(data) = lookup(token) else {
        return fail(404);
    };
    let Ok(mut r) = data.lock() else {
        return fail(410);
    };
    let Some(mime) = r.mime else { return fail(403) };
    let size = r.entries[0].size;
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("X-Content-Type-Options", "nosniff");
    if *method == Method::HEAD {
        return builder
            .header(header::CONTENT_LENGTH, size)
            .body(vec![])
            .unwrap();
    }
    let requested = headers.get(header::RANGE);
    let Some((offset, len)) = range(
        requested.map_or("bytes=0-", |h| h.to_str().unwrap_or("")),
        size,
    ) else {
        return builder
            .status(416)
            .header(header::CONTENT_RANGE, format!("bytes */{size}"))
            .body(vec![])
            .unwrap();
    };
    if requested.is_some() || len < size {
        builder = builder.status(206).header(
            header::CONTENT_RANGE,
            format!("bytes {offset}-{}/{size}", offset + len - 1),
        );
    }
    let Ok(bytes) = read_range(&mut r.file, offset, len) else {
        return fail(410);
    };
    if lookup(token).is_err() {
        return fail(410);
    }
    builder
        .header(header::CONTENT_LENGTH, len)
        .body(bytes)
        .unwrap()
}
