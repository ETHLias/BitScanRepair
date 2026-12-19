//! Low-level, power-loss-safe file helpers: path mapping, verified copies,
//! uncached (from-disk) reads, trash/quarantine and atomic commits.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

use crate::hashing::{BlockHasher, FileHash};

/// Block size for block hashes and I/O.
pub const BLOCK: usize = 1 << 20;
/// I/O size of a copy whose source and target are on the same disk (a bit
/// refresh). A hard disk then moves its head between the old file and the
/// new copy once per 32 MiB instead of once per block, which saves most of
/// the seeking. Hashes are still made per [`BLOCK`].
pub const SAME_DISK_CHUNK: usize = 32 * BLOCK;
/// I/O size of an uncached read-back: large direct reads keep a hard disk
/// streaming instead of losing a turn of the platter between small ones.
pub const VERIFY_CHUNK: usize = 8 * BLOCK;
/// Suffix of temporary files written before an atomic rename.
pub const TMP_SUFFIX: &str = ".bsr-tmp";
/// Metadata folder at the root of every pool member.
pub const META_DIR: &str = ".bitscanrepair";

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

pub fn now_secs() -> i64 {
    now_ns() / 1_000_000_000
}

/// Folder-name stamp for trash/quarantine sessions.
pub fn stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// Relative pool path ("a/b/c.txt") -> absolute path under a member root.
pub fn rel_to_abs(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for c in rel.split('/') {
        if !c.is_empty() {
            p.push(c);
        }
    }
    p
}

/// Absolute path -> relative pool path, if it lies under root.
pub fn abs_to_rel(root: &Path, abs: &Path) -> Option<String> {
    let r = abs.strip_prefix(root).ok()?;
    let parts: Vec<String> = r
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

/// True if `p` equals `prefix` or lies below it ("" is the root and covers everything).
pub fn is_under(p: &str, prefix: &str) -> bool {
    prefix.is_empty() || p == prefix || (p.len() > prefix.len() && p.starts_with(prefix) && p.as_bytes()[prefix.len()] == b'/')
}

/// Is this a folder the operating system keeps at the root of a drive
/// (trash bins, indexes, recovery data)? They appear inside a pool when the
/// pool is a whole drive and must never be mirrored.
pub fn is_system_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == ".trash"                       // Linux (shared trash)
        || n.starts_with(".trash-")      // Linux (per-user trash: .Trash-1000)
        || n == "$recycle.bin"           // Windows Recycle Bin
        || n == "recycler"               // old Windows Recycle Bin
        || n == "system volume information" // Windows restore points, indexing
        || n == "lost+found"             // Linux fsck recovery
        || n == ".trashes"               // macOS trash on external drives
        || n == ".spotlight-v100"        // macOS search index
        || n == ".fseventsd"             // macOS change log
        || n == ".temporaryitems"
        || n == ".documentrevisions-v100"
}

/// Paths the app never tracks: its own metadata (also another pool's, at any
/// depth), temp files, and the operating system's trash/system folders at the
/// top of the pool.
pub fn is_ignored(rel: &str) -> bool {
    let top = rel.split('/').next().unwrap_or("");
    is_system_name(top) || rel.ends_with(TMP_SUFFIX) || rel.split('/').any(|c| c == META_DIR)
}

pub fn parent_rel(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(i) => &rel[..i],
        None => "",
    }
}

pub fn name_of(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(i) => &rel[i + 1..],
        None => rel,
    }
}

pub fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// Check that a single path component is safe to use as a file/folder name.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != META_DIR
        && !is_system_name(name)
        && !name.contains('/')
        && !name.contains('\\')
        && !name.ends_with(TMP_SUFFIX)
}

/// When a file's data was written onto this drive (unix seconds): its
/// creation time on this file system (a copy is created when it is written),
/// or, where the file system keeps none, its last status change; the later
/// of that and the modification time (a file edited in place was rewritten
/// then). 0 if unknown.
pub fn written_secs(md: &fs::Metadata) -> i64 {
    let secs = |t: std::time::SystemTime| t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let born = match md.created() {
        Ok(t) => secs(t),
        #[cfg(unix)]
        Err(_) => std::os::unix::fs::MetadataExt::ctime(md),
        #[cfg(not(unix))]
        Err(_) => 0,
    };
    born.max(md.modified().map(secs).unwrap_or(0))
}

/// A duration in seconds in words: "5 minutes", "3 days", "1.4 years".
pub fn fmt_age(secs: i64) -> String {
    let s = secs.max(0);
    let plural = |n: i64, w: &str| if n == 1 { format!("1 {w}") } else { format!("{n} {w}s") };
    match s {
        0..=59 => "less than a minute".to_string(),
        60..=3_599 => plural(s / 60, "minute"),
        3_600..=86_399 => plural(s / 3_600, "hour"),
        86_400..=5_183_999 => plural(s / 86_400, "day"),
        5_184_000..=31_535_999 => plural(s / 2_592_000, "month"),
        _ => format!("{:.1} years", s as f64 / 31_536_000.0),
    }
}

/// A unix time as a local date: "2026-12-17".
pub fn fmt_date(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default()
}

pub fn mtime_ns(md: &fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[allow(deprecated)]
pub fn set_mtime(path: &Path, ns: i64) -> io::Result<()> {
    let secs = ns.div_euclid(1_000_000_000);
    let nanos = ns.rem_euclid(1_000_000_000) as u32;
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(secs, nanos))
}

/// Flush a directory entry (needed after rename for power-loss safety on Unix).
pub fn fsync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(f) = File::open(dir) {
            let _ = f.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

pub fn tmp_path(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_owned();
    s.push(TMP_SUFFIX);
    PathBuf::from(s)
}

/// Read until `buf` is full or EOF. Returns the number of bytes read.
pub fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

// ---------------------------------------------------------------------------
// Uncached reads: make sure a verification reads the disk, not the page cache.
// ---------------------------------------------------------------------------

/// A heap buffer aligned to 4 KiB, as required by O_DIRECT / NO_BUFFERING.
/// Alignment that direct I/O needs for offsets, lengths and buffers.
pub const DIRECT_ALIGN: usize = 4096;

/// Like [`read_full`], for a file opened with direct I/O (O_DIRECT /
/// FILE_FLAG_NO_BUFFERING). A read that ends off the alignment grid is the end
/// of the file: asking for more from there is refused by Windows (error 87)
/// and Linux (EINVAL) instead of returning 0.
pub fn read_direct<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => {
                n += k;
                if n % DIRECT_ALIGN != 0 {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

pub struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> Self {
        let layout = std::alloc::Layout::from_size_align(len, 4096).expect("layout");
        // SAFETY: layout has non-zero size.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "out of memory");
        AlignedBuf { ptr, len }
    }
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: ptr is valid for len bytes for the lifetime of self.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        let layout = std::alloc::Layout::from_size_align(self.len, 4096).expect("layout");
        // SAFETY: allocated with the same layout.
        unsafe { std::alloc::dealloc(self.ptr, layout) }
    }
}

/// Open a file so that reads bypass the OS cache where the platform allows.
/// Returns (file, direct) where `direct` says whether true direct I/O is used.
pub fn open_uncached(path: &Path) -> io::Result<(File, bool)> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        if let Ok(f) = OpenOptions::new().read(true).custom_flags(libc::O_DIRECT).open(path) {
            return Ok((f, true));
        }
        // Filesystem without O_DIRECT (e.g. tmpfs): evict cached pages instead.
        let f = File::open(path)?;
        // SAFETY: valid fd for the lifetime of f.
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
        return Ok((f, false));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        if let Ok(f) = OpenOptions::new().read(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(path) {
            return Ok((f, true));
        }
        return Ok((File::open(path)?, false));
    }
    #[allow(unreachable_code)]
    Ok((File::open(path)?, false))
}

/// Ask the OS to drop cached pages of a file (best effort).
pub fn drop_cache(f: &File) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: valid fd.
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = f;
    }
}

/// Hash bytes read in one go (several blocks; only the last may be short)
/// block by block, so the hash is the same however large the reads are.
fn hash_blocks(h: &mut BlockHasher, data: &[u8]) {
    for block in data.chunks(BLOCK) {
        h.update_block(block);
    }
}

/// Are `a` and `b` on the same disk (file system)?
pub fn same_disk(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((fs::metadata(a), fs::metadata(b)), (Ok(x), Ok(y)) if x.dev() == y.dev())
    }
    #[cfg(not(unix))]
    {
        matches!((mount_point(a), mount_point(b)), (Some(x), Some(y)) if x == y)
    }
}

/// Put the `len` bytes just written at `off` on the disk and wait for them,
/// so a copy on the same disk alternates whole chunks of reading and
/// writing instead of the OS writing in the background while it reads.
fn write_out(f: &File, off: u64, len: usize) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let flags = libc::SYNC_FILE_RANGE_WAIT_BEFORE | libc::SYNC_FILE_RANGE_WRITE | libc::SYNC_FILE_RANGE_WAIT_AFTER;
        // SAFETY: valid fd for the lifetime of f.
        let done = unsafe { libc::sync_file_range(f.as_raw_fd(), off as libc::off64_t, len as libc::off64_t, flags) } == 0;
        if !done {
            // Not supported by this file system: a data sync does the same.
            f.sync_data()?;
        }
        // The copy is read back from the disk anyway; keeping it in the
        // cache would only push out what the rest of the system uses.
        // SAFETY: valid fd.
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), off as libc::off_t, len as libc::off_t, libc::POSIX_FADV_DONTNEED);
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (off, len);
        f.sync_data()
    }
}

/// Hash a file reading from the disk (not the page cache) where possible.
pub fn hash_file_uncached(path: &Path) -> io::Result<FileHash> {
    let (mut f, direct) = open_uncached(path)?;
    let mut buf = AlignedBuf::new(VERIFY_CHUNK);
    let mut h = BlockHasher::new();
    let res: io::Result<()> = (|| {
        loop {
            let n = if direct { read_direct(&mut f, buf.as_mut_slice())? } else { read_full(&mut f, buf.as_mut_slice())? };
            if n == 0 {
                break;
            }
            hash_blocks(&mut h, &buf.as_mut_slice()[..n]);
            if n < VERIFY_CHUNK {
                break;
            }
        }
        Ok(())
    })();
    match res {
        Ok(()) => Ok(h.finish()),
        Err(e) if direct => {
            // Some filesystems accept O_DIRECT at open but refuse the reads.
            let _ = e;
            let f = File::open(path)?;
            drop_cache(&f);
            crate::hashing::hash_reader(f)
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Verified copy: write to a temp file, fsync, re-read from disk, compare.
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum CopyError {
    /// The source did not match the expected hash (source is damaged).
    SourceMismatch,
    /// The written copy did not read back identically.
    VerifyFailed,
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CopyError::SourceMismatch => write!(f, "source does not match its recorded hash"),
            CopyError::VerifyFailed => write!(f, "written copy failed read-back verification"),
        }
    }
}
impl std::error::Error for CopyError {}

/// Copy `src` into a temp file next to `dst`, verifying it on the way.
///
/// * the source bytes are hashed while copying; if `expected` is given and differs,
///   the copy is aborted with [`CopyError::SourceMismatch`];
/// * the temp file is fsynced and then re-read from disk (bypassing the cache) and
///   must hash identically, otherwise [`CopyError::VerifyFailed`];
/// * permissions and mtime of the source are applied.
///
/// Returns the temp path (to be committed with [`commit_tmp`]) and the hash.
pub fn copy_to_tmp(src: &Path, dst: &Path, expected: Option<&str>, src_uncached: bool) -> Result<(PathBuf, FileHash)> {
    let src_md = fs::metadata(src).with_context(|| format!("stat {}", src.display()))?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create folder {}", parent.display()))?;
    }
    let tmp = tmp_path(dst);
    let result = (|| -> Result<FileHash> {
        let (mut input, direct): (Box<dyn Read>, bool) = if src_uncached {
            let (f, direct) = open_uncached(src)?;
            (Box::new(f), direct)
        } else {
            (Box::new(File::open(src).with_context(|| format!("open {}", src.display()))?), false)
        };
        let mut out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        // On one disk (a bit refresh) read and write in large chunks, each
        // written out before the next is read; see [`SAME_DISK_CHUNK`].
        let same = dst.parent().map(|d| same_disk(src, d)).unwrap_or(false);
        let size = if same { SAME_DISK_CHUNK } else { BLOCK };
        let mut buf = AlignedBuf::new(size);
        let mut h = BlockHasher::new();
        let mut off = 0u64;
        loop {
            let read = if direct { read_direct(&mut input, buf.as_mut_slice()) } else { read_full(&mut input, buf.as_mut_slice()) };
            let n = match read {
                Ok(n) => n,
                Err(e) if src_uncached => {
                    // Direct I/O refused mid-way: restart buffered.
                    let _ = e;
                    drop(out);
                    let _ = fs::remove_file(&tmp);
                    return copy_to_tmp(src, dst, expected, false).map(|(_, fh)| fh);
                }
                Err(e) => return Err(e).with_context(|| format!("read {}", src.display())),
            };
            if n == 0 {
                break;
            }
            let chunk = &buf.as_mut_slice()[..n];
            hash_blocks(&mut h, chunk);
            out.write_all(chunk).with_context(|| format!("write {}", tmp.display()))?;
            if same {
                write_out(&out, off, n).with_context(|| format!("write {}", tmp.display()))?;
            }
            off += n as u64;
            if n < size {
                break;
            }
        }
        out.sync_all().context("fsync")?;
        drop(out);
        let fh = h.finish();
        if let Some(exp) = expected {
            if fh.hash != exp {
                bail!(CopyError::SourceMismatch);
            }
        }
        let back = hash_file_uncached(&tmp).with_context(|| format!("re-read {}", tmp.display()))?;
        if back.hash != fh.hash || back.size != fh.size {
            bail!(CopyError::VerifyFailed);
        }
        let _ = fs::set_permissions(&tmp, src_md.permissions());
        let _ = set_mtime(&tmp, mtime_ns(&src_md));
        Ok(fh)
    })();
    match result {
        Ok(fh) => Ok((tmp, fh)),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Does this pool member's filesystem ignore capitals in names (Windows,
/// exFAT, FAT, NTFS)? Then "IMG.jpg" and "img.jpg" are the same file.
pub fn case_insensitive(root: &Path) -> bool {
    let meta = root.join(META_DIR);
    meta.exists() && root.join(META_DIR.to_uppercase()).exists()
}

/// Rename, also when only capitals change. That goes through a temporary
/// name, because some drivers (exFAT on Linux) silently ignore a direct
/// case-only rename.
pub fn rename_any(from: &Path, to: &Path) -> io::Result<()> {
    let same_ignoring_case = from != to && from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase();
    if !same_ignoring_case {
        return fs::rename(from, to);
    }
    let mid = tmp_path(to);
    fs::rename(from, &mid)?;
    if let Err(e) = fs::rename(&mid, to) {
        let _ = fs::rename(&mid, from);
        return Err(e);
    }
    Ok(())
}

/// Atomically move a verified temp file into place.
pub fn commit_tmp(tmp: &Path, dst: &Path) -> Result<()> {
    fs::rename(tmp, dst).with_context(|| format!("rename into {}", dst.display()))?;
    if let Some(parent) = dst.parent() {
        fsync_dir(parent);
    }
    Ok(())
}

/// A size for people: "1.5 GB" (powers of 1000, as drives are sold).
pub fn fmt_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Free and total bytes of the file system that holds `path` (free: what
/// this user may still write). None when the system does not tell.
pub fn free_space(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        let unit = st.f_frsize as u64;
        Some((st.f_bavail as u64 * unit, st.f_blocks as u64 * unit))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let (mut free, mut total, mut all_free) = (0u64, 0u64, 0u64);
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut all_free) };
        if ok == 0 {
            return None;
        }
        Some((free, total))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// The disk (file system) a folder is on: its mount point ("D:\\" on
/// Windows). Folders with the same mount point share one disk's free space.
pub fn mount_point(path: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mut at = fs::canonicalize(path).ok()?;
        let dev = fs::metadata(&at).ok()?.dev();
        while let Some(up) = at.parent().map(Path::to_path_buf) {
            if fs::metadata(&up).map(|m| m.dev() != dev).unwrap_or(true) {
                break;
            }
            at = up;
        }
        Some(at)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut buf = vec![0u16; 1024];
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if ok == 0 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Free space a bit refresh always leaves on a drive: 2% of it, at least
/// 1 GB (a tenth of very small drives) and at most 20 GB.
pub fn refresh_reserve(total: u64) -> u64 {
    const GB: u64 = 1_000_000_000;
    (total / 50).max(GB.min(total / 10)).min(20 * GB)
}

/// Can a file of `size` bytes be rewritten (a second copy of it written
/// next to it first) and still leave the reserve free?
pub fn room_to_rewrite(size: u64, free: u64, total: u64) -> bool {
    free >= size.saturating_add(refresh_reserve(total))
}

/// Move a file or folder of a member into `.bitscanrepair/<bin>/<session>/<rel>`.
/// Nothing is ever deleted outright by sync or repair.
pub fn move_to_bin(root: &Path, rel: &str, bin: &str, session: &str) -> Result<PathBuf> {
    let src = rel_to_abs(root, rel);
    let dst = rel_to_abs(&root.join(META_DIR).join(bin).join(session), rel);
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    let dst = if dst.exists() { unique_path(&dst) } else { dst };
    fs::rename(&src, &dst).with_context(|| format!("move {} to {bin}", src.display()))?;
    Ok(dst)
}

fn unique_path(p: &Path) -> PathBuf {
    for i in 2.. {
        let mut s = p.as_os_str().to_owned();
        s.push(format!(".{i}"));
        let c = PathBuf::from(s);
        if !c.exists() {
            return c;
        }
    }
    unreachable!()
}

/// The two holding folders under `.bitscanrepair`: replaced/deleted files and
/// damaged copies. Nothing is ever removed from them automatically.
pub const BINS: [&str; 2] = ["trash", "quarantine"];

fn bin_dir(root: &Path, bin: &str) -> io::Result<PathBuf> {
    if !BINS.contains(&bin) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("unknown folder {bin:?}")));
    }
    Ok(root.join(META_DIR).join(bin))
}

fn tree_usage(dir: &Path, acc: &mut (u64, u64)) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(md) = fs::symlink_metadata(e.path()) else { continue };
        if md.is_dir() {
            tree_usage(&e.path(), acc);
        } else {
            acc.0 += 1;
            acc.1 += md.len();
        }
    }
}

/// Files and bytes in a drive's trash or quarantine.
pub fn bin_usage(root: &Path, bin: &str) -> (u64, u64) {
    let mut acc = (0, 0);
    if let Ok(d) = bin_dir(root, bin) {
        tree_usage(&d, &mut acc);
    }
    acc
}

/// One file kept in a drive's trash or quarantine.
#[derive(Clone, Debug)]
pub struct BinFile {
    /// The pool path it had ("a.jpg.2": the second one of that name put
    /// there in the same session).
    pub rel: String,
    /// When it was put there (unix seconds; 0 if unknown).
    pub at: i64,
    pub size: u64,
    /// Where it is now.
    pub abs: PathBuf,
}

/// The files in a drive's trash or quarantine, newest first, at most `limit`
/// (the second value says whether there were more).
pub fn list_bin(root: &Path, bin: &str, limit: usize) -> (Vec<BinFile>, bool) {
    let mut out = Vec::new();
    let mut more = false;
    let Ok(dir) = bin_dir(root, bin) else { return (out, more) };
    let Ok(rd) = fs::read_dir(&dir) else { return (out, more) };
    let mut sessions: Vec<(i64, PathBuf)> = rd
        .flatten()
        .map(|s| {
            let name = s.file_name().to_string_lossy().into_owned();
            let at = chrono::NaiveDateTime::parse_from_str(name.get(..15).unwrap_or(&name), "%Y%m%d-%H%M%S")
                .ok()
                .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
                .map(|t| t.timestamp())
                .unwrap_or(0);
            (at, s.path())
        })
        .collect();
    sessions.sort_by(|a, b| b.0.cmp(&a.0));
    'sessions: for (at, s) in sessions {
        for e in walkdir::WalkDir::new(&s).min_depth(1).follow_links(false).into_iter().flatten() {
            if !e.file_type().is_file() {
                continue;
            }
            if out.len() >= limit {
                more = true;
                break 'sessions;
            }
            let Some(rel) = abs_to_rel(&s, e.path()) else { continue };
            out.push(BinFile { rel, at, size: e.metadata().map(|m| m.len()).unwrap_or(0), abs: e.path().to_path_buf() });
        }
    }
    (out, more)
}

/// Permanently delete everything in a drive's trash or quarantine. Only ever
/// called on the user's explicit request. Returns the files and bytes removed.
pub fn empty_bin(root: &Path, bin: &str) -> io::Result<(u64, u64)> {
    let dir = bin_dir(root, bin)?;
    let mut acc = (0, 0);
    let rd = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(acc),
        Err(e) => return Err(e),
    };
    // List first: anything put in the bin after this call started is kept.
    let paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    for path in paths {
        let mut one = (0, 0);
        let md = fs::symlink_metadata(&path)?;
        if md.is_dir() {
            tree_usage(&path, &mut one);
            fs::remove_dir_all(&path)?;
        } else {
            one = (1, md.len());
            fs::remove_file(&path)?;
        }
        acc.0 += one.0;
        acc.1 += one.1;
    }
    Ok(acc)
}

/// "name.ext" -> "name (2).ext", the first one for which `taken` is false.
pub fn unique_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    for i in 2.. {
        let c = format!("{stem} ({i}){ext}");
        if !taken(&c) {
            return c;
        }
    }
    unreachable!()
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// Name for a conflicting version: "photo (conflict Backup 2026-12-16 1930).jpg".
pub fn conflict_name(name: &str, label: &str) -> String {
    let (stem, ext) = split_ext(name);
    let when = chrono::Local::now().format("%Y-%m-%d %H%M%S");
    let label: String = label.chars().filter(|c| !matches!(c, '/' | '\\' | ':')).collect();
    format!("{stem} (conflict {label} {when}){ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    #[test]
    fn refresh_keeps_a_reserve_free() {
        assert_eq!(refresh_reserve(4000 * GB), 20 * GB);
        assert_eq!(refresh_reserve(500 * GB), 10 * GB);
        assert_eq!(refresh_reserve(32 * GB), GB);
        assert_eq!(refresh_reserve(5 * GB), GB / 2);
        // 2 TB drive, reserve 20 GB: 30 GB free fits a 10 GB file, not an 11 GB one.
        assert!(room_to_rewrite(10 * GB, 30 * GB, 2000 * GB));
        assert!(!room_to_rewrite(11 * GB, 30 * GB, 2000 * GB));
        assert!(!room_to_rewrite(u64::MAX, 30 * GB, 2000 * GB));
    }

    #[test]
    fn the_disk_a_folder_is_on() {
        let d = std::env::temp_dir();
        let m = mount_point(&d).expect("mount point");
        assert!(d.canonicalize().unwrap().starts_with(&m));
        assert_eq!(mount_point(&m), Some(m.clone()));
    }

    #[test]
    fn free_space_of_a_folder() {
        let (free, total) = free_space(&std::env::temp_dir()).unwrap();
        assert!(total > 0 && free <= total);
    }
}
