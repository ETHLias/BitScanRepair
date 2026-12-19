//! Reads with direct I/O (bypassing the OS cache) must not report healthy
//! files as damaged when their size is not a multiple of the sector size.

use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;

use bsr::fsutil::{commit_tmp, copy_to_tmp, hash_file_uncached, read_direct, AlignedBuf, BLOCK, DIRECT_ALIGN, SAME_DISK_CHUNK, VERIFY_CHUNK};
use bsr::hashing::{hash_detailed, hash_file};

/// Behaves like a file opened with FILE_FLAG_NO_BUFFERING on Windows: a read
/// from an unaligned position or into an unaligned length fails with error 87.
struct StrictDirect {
    data: Vec<u8>,
    pos: usize,
}

impl Read for StrictDirect {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos % DIRECT_ALIGN != 0 || buf.len() % DIRECT_ALIGN != 0 {
            return Err(io::Error::from_raw_os_error(87));
        }
        let n = buf.len().min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn read_direct_stops_at_short_tail() {
    for size in [0usize, 1, 4095, 4096, 300_123, BLOCK - 1, BLOCK] {
        let mut r = StrictDirect { data: vec![7u8; size], pos: 0 };
        let mut buf = AlignedBuf::new(BLOCK);
        let n = read_direct(&mut r, buf.as_mut_slice()).unwrap_or_else(|e| panic!("size {size}: {e}"));
        assert_eq!(n, size);
    }
}

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Use Cargo's temp folder for tests (in the build folder): unlike tmpfs it
/// supports O_DIRECT.
fn tmp() -> Tmp {
    let p = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("bsr-direct-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&p).unwrap();
    Tmp(p)
}

#[test]
fn odd_sized_files_verify_clean() {
    let t = tmp();
    for size in [1usize, 4095, 300_123, BLOCK - 1, BLOCK, BLOCK + 1, 3 * BLOCK + 12_345] {
        let p = t.0.join(format!("f{size}.jpg"));
        let data: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&p, &data).unwrap();
        let want = hash_file(&p).unwrap();
        let d = hash_detailed(&p).unwrap();
        assert!(d.blocks.iter().all(|b| b.is_some()), "size {size}: a block was reported unreadable");
        assert_eq!(d.whole.as_deref(), Some(want.hash.as_str()), "size {size}");
        assert_eq!(hash_file_uncached(&p).unwrap(), want, "size {size}");
    }
}

/// A copy on the same disk (bit refresh) reads and writes in large chunks;
/// its hash, block hashes included, must be the same as with 1 MiB reads.
#[test]
fn same_disk_copy_keeps_hashes() {
    let t = tmp();
    let sizes = [0usize, 1, 4095, BLOCK + 1, VERIFY_CHUNK, VERIFY_CHUNK + 7, SAME_DISK_CHUNK - 1, SAME_DISK_CHUNK, SAME_DISK_CHUNK + BLOCK + 4097];
    for size in sizes {
        let p = t.0.join(format!("f{size}.mkv"));
        let data: Vec<u8> = (0..size).map(|i| (i * 131 % 251) as u8).collect();
        fs::write(&p, &data).unwrap();
        let want = hash_file(&p).unwrap();
        let (tmp_file, got) = copy_to_tmp(&p, &p, Some(&want.hash), true).unwrap_or_else(|e| panic!("size {size}: {e:#}"));
        assert_eq!(got, want, "size {size}");
        commit_tmp(&tmp_file, &p).unwrap();
        assert_eq!(fs::read(&p).unwrap(), data, "size {size}: content changed");
        assert_eq!(hash_file_uncached(&p).unwrap(), want, "size {size}");
    }
}
