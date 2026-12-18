//! BLAKE3 hashing of whole files and of fixed-size blocks.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use crate::fsutil::{read_full, BLOCK};

/// Result of hashing a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHash {
    pub size: u64,
    /// BLAKE3 of the whole file (hex).
    pub hash: String,
    /// BLAKE3 of each 1 MiB block (hex). Empty when the file is a single block,
    /// because then the block hash equals the whole-file hash.
    pub blocks: Vec<String>,
}

/// Incremental hasher that is fed whole blocks (the last one may be short).
pub struct BlockHasher {
    whole: blake3::Hasher,
    blocks: Vec<String>,
    size: u64,
}

impl Default for BlockHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockHasher {
    pub fn new() -> Self {
        BlockHasher { whole: blake3::Hasher::new(), blocks: Vec::new(), size: 0 }
    }
    pub fn update_block(&mut self, data: &[u8]) {
        self.whole.update(data);
        self.blocks.push(blake3::hash(data).to_hex().to_string());
        self.size += data.len() as u64;
    }
    pub fn finish(self) -> FileHash {
        let blocks = if self.blocks.len() > 1 { self.blocks } else { Vec::new() };
        FileHash { size: self.size, hash: self.whole.finalize().to_hex().to_string(), blocks }
    }
}

pub fn hash_reader<R: Read>(mut r: R) -> io::Result<FileHash> {
    let mut buf = vec![0u8; BLOCK];
    let mut h = BlockHasher::new();
    loop {
        let n = read_full(&mut r, &mut buf)?;
        if n == 0 {
            break;
        }
        h.update_block(&buf[..n]);
        if n < BLOCK {
            break;
        }
    }
    Ok(h.finish())
}

pub fn hash_file(path: &Path) -> io::Result<FileHash> {
    hash_reader(File::open(path)?)
}

/// Hash a file, calling `step(bytes)` after every block. When `step` returns
/// false the hashing stops and `Ok(None)` is returned (pause / cancel).
pub fn hash_file_with(path: &Path, step: &mut dyn FnMut(u64) -> bool) -> io::Result<Option<FileHash>> {
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; BLOCK];
    let mut h = BlockHasher::new();
    loop {
        let n = read_full(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        h.update_block(&buf[..n]);
        if !step(n as u64) {
            return Ok(None);
        }
        if n < BLOCK {
            break;
        }
    }
    Ok(Some(h.finish()))
}

/// Expected per-block hashes for a recorded file.
pub fn expected_blocks(size: u64, hash: &str, blocks: &[String]) -> Vec<String> {
    if !blocks.is_empty() {
        blocks.to_vec()
    } else if size > 0 {
        vec![hash.to_string()]
    } else {
        Vec::new()
    }
}

/// Detailed hashing for verification: every block is hashed separately and a
/// read error on one block does not stop the others (needed for block repair).
#[derive(Debug, Clone)]
pub struct Detailed {
    pub size: u64,
    /// Whole-file hash, `None` if any block was unreadable.
    pub whole: Option<String>,
    /// Hash of each block, `None` where the block could not be read.
    pub blocks: Vec<Option<String>>,
}

pub fn hash_detailed(path: &Path) -> io::Result<Detailed> {
    hash_detailed_with(path, &mut |_| true).map(|d| d.expect("not cancelled"))
}

/// Like [`hash_detailed`], calling `step(bytes)` after every block; stops with
/// `Ok(None)` when `step` returns false.
pub fn hash_detailed_with(path: &Path, step: &mut dyn FnMut(u64) -> bool) -> io::Result<Option<Detailed>> {
    let (mut f, direct) = crate::fsutil::open_uncached(path)?;
    let size = f.metadata()?.len();
    let nblocks = size.div_ceil(BLOCK as u64) as usize;
    let mut buf = crate::fsutil::AlignedBuf::new(BLOCK);
    let mut whole = Some(blake3::Hasher::new());
    let mut blocks = Vec::with_capacity(nblocks);
    // Normal (cached) handle, used once direct I/O fails for any reason.
    let mut fallback: Option<File> = None;
    for i in 0..nblocks {
        let want = (size - i as u64 * BLOCK as u64).min(BLOCK as u64) as usize;
        let read_block = |f: &mut File, buf: &mut [u8], direct: bool| -> io::Result<usize> {
            f.seek(SeekFrom::Start(i as u64 * BLOCK as u64))?;
            if direct {
                crate::fsutil::read_direct(f, &mut buf[..BLOCK])
            } else {
                read_full(f, &mut buf[..BLOCK])
            }
        };
        let mut res = match fallback.as_mut() {
            Some(fb) => read_block(fb, buf.as_mut_slice(), false),
            None => read_block(&mut f, buf.as_mut_slice(), direct),
        };
        // A direct read can fail where a normal read works (alignment rules,
        // filesystems and drivers that refuse it, error 87 on Windows). Before
        // calling a block unreadable, read it again the normal way.
        let short = matches!(res, Ok(n) if n < want);
        if fallback.is_none() && direct && (res.is_err() || short) {
            let fb = File::open(path)?;
            crate::fsutil::drop_cache(&fb);
            fallback = Some(fb);
            res = read_block(fallback.as_mut().unwrap(), buf.as_mut_slice(), false);
        }
        match res {
            Ok(n) if n >= want => {
                let data = &buf.as_mut_slice()[..want];
                if let Some(w) = whole.as_mut() {
                    w.update(data);
                }
                blocks.push(Some(blake3::hash(data).to_hex().to_string()));
            }
            _ => {
                whole = None;
                blocks.push(None);
            }
        }
        if !step(want as u64) {
            return Ok(None);
        }
    }
    let whole = whole.map(|w| w.finalize().to_hex().to_string());
    Ok(Some(Detailed { size, whole, blocks }))
}
