use std::{collections::HashMap, fs::File, io::Read, path::Path};

use anyhow::{Result, bail, ensure};
use fastcdc::v2020::{AsyncStreamCDC, StreamCDC};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, SeekFrom};

pub(crate) const MIN_FILE_SIZE: u64 = 128 * 1024;
const MIN_SHIFT: u8 = 16;
const MAX_SHIFT: u8 = 20;
const MAX_BLOCKS: usize = 65_536;
const HASH_LEN: usize = 32;
pub(crate) const SIGNATURE_LIMIT: usize = 1 + MAX_BLOCKS * HASH_LEN;
pub(crate) const COPY_FLAG: u32 = 1 << 31;

#[derive(Clone, Copy)]
struct ChunkSizes {
    min: usize,
    avg: usize,
    max: usize,
}

impl ChunkSizes {
    fn at_shift(shift: u8) -> Self {
        let avg = 1 << shift;
        Self {
            min: avg / 4,
            avg,
            max: avg * 4,
        }
    }
}

pub(crate) struct Basis {
    file: tokio::fs::File,
    blocks: Vec<(u64, usize)>,
    signature: Vec<u8>,
    pub(crate) max_chunk: usize,
}

impl Basis {
    pub(crate) fn open(path: &Path) -> Result<Option<Self>> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        if size < MIN_FILE_SIZE {
            return Ok(None);
        }
        let Some(shift) = (MIN_SHIFT..=MAX_SHIFT)
            .find(|&shift| size <= ChunkSizes::at_shift(shift).min as u64 * MAX_BLOCKS as u64)
        else {
            return Ok(None);
        };
        let sizes = ChunkSizes::at_shift(shift);
        let mut blocks = Vec::new();
        let mut signature = vec![shift];
        let mut basis_hash = blake3::Hasher::new();
        for chunk in StreamCDC::new((&mut file).take(size), sizes.min, sizes.avg, sizes.max) {
            let chunk = chunk?;
            blocks.push((chunk.offset, chunk.length));
            signature.extend_from_slice(blake3::hash(&chunk.data).as_bytes());
            basis_hash.update(&chunk.data);
        }
        if blocks.is_empty()
            || blocks.len() > MAX_BLOCKS
            || path.file_name().and_then(|name| name.to_str())
                != Some(basis_hash.finalize().to_hex().as_str())
        {
            return Ok(None);
        }
        Ok(Some(Self {
            file: tokio::fs::File::from_std(file),
            blocks,
            signature,
            max_chunk: sizes.max,
        }))
    }

    pub(crate) fn signature(&self) -> &[u8] {
        &self.signature
    }

    pub(crate) async fn copy_block(&mut self, index: u32, buffer: &mut [u8]) -> Result<usize> {
        let Some(&(offset, len)) = self.blocks.get(index as usize) else {
            bail!("invalid delta block index");
        };
        self.file.seek(SeekFrom::Start(offset)).await?;
        self.file.read_exact(&mut buffer[..len]).await?;
        Ok(len)
    }
}

pub(crate) struct Signature {
    sizes: ChunkSizes,
    blocks: HashMap<[u8; HASH_LEN], u32>,
}

impl Signature {
    pub(crate) fn decode(data: &[u8]) -> Result<Self> {
        let Some((&shift, hashes)) = data.split_first() else {
            bail!("empty delta signature");
        };
        let (blocks, trailing) = hashes.as_chunks::<HASH_LEN>();
        ensure!(
            (MIN_SHIFT..=MAX_SHIFT).contains(&shift)
                && !blocks.is_empty()
                && blocks.len() <= MAX_BLOCKS
                && trailing.is_empty(),
            "invalid delta signature"
        );
        Ok(Self {
            sizes: ChunkSizes::at_shift(shift),
            blocks: blocks.iter().copied().zip(0..).collect(),
        })
    }

    pub(crate) fn chunks<R: AsyncRead + Unpin>(&self, source: R) -> AsyncStreamCDC<R> {
        let ChunkSizes { min, avg, max } = self.sizes;
        AsyncStreamCDC::new(source, min, avg, max)
    }

    pub(crate) fn find(&self, data: &[u8]) -> Option<u32> {
        self.blocks.get(blake3::hash(data).as_bytes()).copied()
    }
}
