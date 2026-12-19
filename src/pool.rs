//! Pools: folders on several drives kept as verified mirrors of each other.
//!
//! Every member (drive + folder) carries `.bitscanrepair/pool.json` (identity)
//! and its own manifest. The manifest of a member describes what that member's
//! disk looked like after the last sync. Comparing disk vs. own manifest tells
//! us what changed *on that drive*; merging manifests (newest change wins)
//! tells us what the pool should look like. Sync then makes every connected
//! drive match, copying only verified data and never deleting anything outright
//! (old versions go to `.bitscanrepair/trash`, damaged ones to `quarantine`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::fsutil::*;
use crate::hashcache::{self, Cached};
use crate::hashing::{expected_blocks, hash_detailed_with, hash_file_with, Detailed};
use crate::layout::{Added, Joined, Layout};
use crate::manifest::{self, newer, Entry, Kind};

pub const POOL_FILE: &str = "pool.json";

/// Held while one file is rewritten by a bit refresh (see `refresh_paths`).
static REWRITE: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Identity file
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberRef {
    pub id: Uuid,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolFile {
    pub format: u32,
    pub pool_id: Uuid,
    pub pool_name: String,
    pub member_id: Uuid,
    pub label: String,
    #[serde(default)]
    pub members: Vec<MemberRef>,
    #[serde(default)]
    pub created: i64,
    /// Which folders the pool protects (None: the whole folder, as before
    /// layouts existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
    /// The last finished bit refresh job on this drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<RefreshRecord>,
}

/// A finished bit refresh job on one drive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshRecord {
    /// When it finished (unix seconds).
    pub at: i64,
    /// The folder it covered ("" = the whole pool).
    #[serde(default)]
    pub scope: String,
    /// Files rewritten.
    pub files: usize,
    /// Only files not refreshed for this many days were rewritten (0 = all).
    #[serde(default)]
    pub min_age_days: u64,
}

/// How long ago the data on one drive was last written or bit refreshed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefreshAge {
    /// The oldest "last written or refreshed" time of its files (unix
    /// seconds; 0 when no file's time is known).
    pub oldest: i64,
    /// The file it belongs to.
    pub oldest_path: String,
    /// Files counted.
    pub files: usize,
    /// Files whose write time is not known yet (filled in by the next scan).
    pub unknown: usize,
    /// The last finished bit refresh job.
    pub last: Option<RefreshRecord>,
}

impl PoolFile {
    /// The layout this drive knows.
    pub fn layout(&self) -> Layout {
        self.layout.clone().unwrap_or_else(|| Layout::whole(self.members.iter().map(|m| m.id).chain(std::iter::once(self.member_id))))
    }
}

/// How to join the pool whose folder is `at` (for messages).
pub fn join_how(at: &str, name: &str) -> String {
    let parent = parent_rel(at);
    let open = if parent.is_empty() { "the pool's top folder".to_string() } else { format!("\"{parent}\"") };
    format!(
        "How to join it: 1) in the explorer, open {open}; 2) right-click \"{}\" and choose \"Join this pool into this one…\" (or click \"Join it into this pool…\" in the yellow bar above the file list); 3) confirm. Pool \"{name}\" becomes a sub-pool: its hashes are reused (nothing is hashed again) and no file is changed. Then try again. Command line: bsr join --path \"{at}\" <this pool's folder>",
        name_of(at)
    )
}

/// A folder inside a pool that is the folder of another pool.
#[derive(Clone, Debug)]
pub struct NestedPool {
    pub pool_id: Uuid,
    pub name: String,
    /// Drives (labels of this pool) where it was found.
    pub drives: Vec<String>,
}

/// The nearest folder at or above `rel` (inside `root`) that holds another
/// pool's identity file.
pub fn pool_at_or_above(root: &Path, rel: &str) -> Option<String> {
    let mut d = rel.to_string();
    while !d.is_empty() {
        if rel_to_abs(root, &d).join(META_DIR).join(POOL_FILE).is_file() {
            return Some(d);
        }
        d = parent_rel(&d).to_string();
    }
    None
}

/// The pool folder (member root) that contains `path`, if any (not `path` itself).
pub fn enclosing_pool(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    while let Some(c) = cur {
        if c.join(META_DIR).join(POOL_FILE).is_file() {
            return Some(c.to_path_buf());
        }
        cur = c.parent();
    }
    None
}

/// Creating a pool inside the folder of another pool: make it a sub-pool there instead.
#[derive(Debug)]
pub struct InsidePool {
    pub outer: PathBuf,
    pub pool_name: String,
}
impl std::fmt::Display for InsidePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this folder is inside pool \"{}\" ({}): add it to that pool or make it a sub-pool there instead of creating a second pool",
            self.pool_name,
            self.outer.display()
        )
    }
}
impl std::error::Error for InsidePool {}

pub fn read_pool_file(root: &Path) -> Result<PoolFile> {
    let p = root.join(META_DIR).join(POOL_FILE);
    let s = fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
    serde_json::from_str(&s).with_context(|| format!("parse {}", p.display()))
}

pub fn write_pool_file(root: &Path, pf: &PoolFile) -> Result<()> {
    let dir = root.join(META_DIR);
    fs::create_dir_all(&dir)?;
    let tmp = dir.join("pool.json.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(serde_json::to_string_pretty(pf)?.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, dir.join(POOL_FILE))?;
    fsync_dir(&dir);
    Ok(())
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Ok,
    Warn,
    Error,
}

/// Receives log lines and progress; can request cancellation.
/// Shared by the reading threads, hence `Sync`.
pub trait Reporter: Sync {
    /// A message for the activity log (and the job log).
    fn log(&self, level: Level, msg: &str);
    /// A per-file message for the job log only (e.g. "hashed a/b.jpg").
    fn detail(&self, _msg: &str) {}
    /// A new phase starts. `total` is 0 when unknown; `bytes` says whether
    /// progress counts bytes (otherwise items).
    fn phase(&self, _name: &str, _total: u64, _bytes: bool) {}
    /// Progress within the current phase.
    fn advance(&self, _n: u64) {}
    fn cancelled(&self) -> bool {
        false
    }
}

pub struct NullReporter;
impl Reporter for NullReporter {
    fn log(&self, _: Level, _: &str) {}
}

#[derive(Default, Debug, Clone)]
pub struct Report {
    pub hashed: usize,
    pub copied: usize,
    pub deleted: usize,
    pub conflicts: usize,
    pub verified: usize,
    pub repaired: usize,
    pub records_repaired: usize,
    pub unrecoverable: usize,
    pub refreshed: usize,
    pub errors: usize,
    /// Paths that were busy (changing while read); try again later.
    pub retry: Vec<String>,
}

impl Report {
    pub fn absorb(&mut self, o: Report) {
        self.hashed += o.hashed;
        self.copied += o.copied;
        self.deleted += o.deleted;
        self.conflicts += o.conflicts;
        self.verified += o.verified;
        self.repaired += o.repaired;
        self.records_repaired += o.records_repaired;
        self.unrecoverable += o.unrecoverable;
        self.refreshed += o.refreshed;
        self.errors += o.errors;
        self.retry.extend(o.retry);
    }
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        let mut add = |n: usize, s: &str| {
            if n > 0 {
                parts.push(format!("{n} {s}"));
            }
        };
        add(self.hashed, "hashed");
        add(self.copied, "copied");
        add(self.deleted, "moved to trash");
        add(self.conflicts, "conflicts kept");
        add(self.verified, "verified OK");
        add(self.repaired, "repaired");
        add(self.records_repaired, "records repaired");
        add(self.unrecoverable, "UNRECOVERABLE");
        add(self.refreshed, "refreshed");
        add(self.errors, "errors");
        if parts.is_empty() {
            "nothing to do".into()
        } else {
            parts.join(", ")
        }
    }
}

/// Returned when a sync would delete/overwrite unusually many files
/// (ransomware, wrong drive, failing controller...). Nothing was changed.
#[derive(Debug)]
pub struct SyncPaused {
    pub pending: usize,
    pub limit: usize,
}
impl std::fmt::Display for SyncPaused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sync paused for safety: {} file(s) would be deleted or overwritten on the other drive(s) (limit {}). Review the drives, then approve to continue.",
            self.pending, self.limit
        )
    }
}
impl std::error::Error for SyncPaused {}

/// A drive of the pool disappeared while an operation was running. Nothing
/// was changed after that point; run the operation again when it is back.
#[derive(Debug)]
pub struct Disconnected(pub String);
impl std::fmt::Display for Disconnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "drive \"{}\" was disconnected", self.0)
    }
}
impl std::error::Error for Disconnected {}

#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cancelled")
    }
}
impl std::error::Error for Cancelled {}

// ---------------------------------------------------------------------------
// Pool
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum Scope {
    All,
    Paths(Vec<String>),
}

#[derive(Clone, Debug, Default)]
pub struct Opts {
    /// Skip the mass-change safety check (user-initiated actions).
    pub force: bool,
    /// A member that was just linked: its differing files are kept as conflict
    /// copies instead of overwriting the pool's version.
    pub linking: Option<Uuid>,
}

pub struct Member {
    pub id: Uuid,
    pub label: String,
    pub root: PathBuf,
    /// This member's own manifest.
    pub own: BTreeMap<String, Entry>,
    pub issues: Vec<String>,
    /// Hashes from an unfinished scan (see `hashcache`).
    pub cache: HashMap<String, Cached>,
    /// No manifest was ever saved on this member (just linked, or its
    /// first scan never finished): its differing files never overwrite the
    /// pool's version; they are kept as conflict copies.
    pub fresh: bool,
    /// The last finished bit refresh job on this drive (from its pool file).
    pub last_refresh: Option<RefreshRecord>,
}

pub struct Pool {
    pub id: Uuid,
    pub name: String,
    /// All members ever linked (connected or not).
    pub known: Vec<MemberRef>,
    /// Connected members.
    pub members: Vec<Member>,
    /// Merged view: what the pool should contain.
    pub canon: BTreeMap<String, Entry>,
    /// Paths with unresolved damage, with a description.
    pub problems: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    /// Files read at the same time on each drive (scan & hash check).
    /// All drives are read in parallel. 1 suits hard disks with big files,
    /// more helps with many small files and with SSDs.
    pub read_lanes: usize,
    /// Which folders are protected, sub-pools, left-out folders, joined pools.
    pub layout: Layout,
    /// Folders of other pools found inside this one by the last scan. They
    /// are not touched until they are joined or left out.
    pub nested: BTreeMap<String, NestedPool>,
    version: u64,
    window: Vec<(Instant, usize)>,
}

/// Run `f` over every item of every group. Each group (one drive) is worked
/// on by `lanes` threads; all groups run at the same time.
fn run_lanes<I: Sync, O: Send>(groups: &[Vec<I>], lanes: usize, f: impl Fn(usize, &I) -> Option<O> + Sync) -> Vec<Vec<Option<O>>> {
    let out: Vec<Mutex<Vec<Option<O>>>> = groups.iter().map(|g| Mutex::new((0..g.len()).map(|_| None).collect())).collect();
    let next: Vec<AtomicUsize> = groups.iter().map(|_| AtomicUsize::new(0)).collect();
    std::thread::scope(|s| {
        for (gi, g) in groups.iter().enumerate() {
            for _ in 0..lanes.max(1).min(g.len()) {
                let (out, next, f) = (&out, &next, &f);
                s.spawn(move || loop {
                    let i = next[gi].fetch_add(1, Ordering::Relaxed);
                    if i >= g.len() {
                        break;
                    }
                    let r = f(gi, &g[i]);
                    out[gi].lock().unwrap()[i] = r;
                });
            }
        }
    });
    out.into_iter().map(|m| m.into_inner().unwrap()).collect()
}

#[derive(Clone, Copy, Debug)]
struct DiskInfo {
    kind: Kind,
    size: u64,
    mtime: i64,
    /// When the file was written onto this drive (unix seconds, 0 = unknown).
    written: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Content {
    None,
    Dir,
    File { h: String, b: Vec<String>, sz: u64 },
}

struct Decision {
    p: String,
    target: Option<Entry>,
    contents: Vec<Content>,
    hashed_now: Vec<bool>,
    conflicts: Vec<usize>,
    /// Drives where this path must not be touched (inside another pool's folder).
    blocked: Vec<bool>,
}

/// A verified copy of the pool's version of `p` onto one drive.
#[derive(Clone)]
struct CopyTask {
    p: String,
    t: Entry,
    /// Drives holding an intact copy, in the order to try them.
    sources: Vec<usize>,
    /// Something else is at `p` on the drive: it goes to the trash first.
    replace: bool,
}

/// How a copy went: the file's metadata on the drive, or why it failed
/// (and which source drives turned out damaged).
struct CopyDone {
    res: std::result::Result<fs::Metadata, String>,
    from: usize,
    damaged: Vec<usize>,
}

fn device_of(p: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(p).ok().map(|m| m.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        None
    }
}

fn file_entry(p: &str, size: u64, hash: &str, blocks: &[String], mt: i64, c: i64) -> Entry {
    Entry {
        p: p.to_string(),
        k: Kind::File,
        del: false,
        sz: size,
        mt,
        h: hash.to_string(),
        b: blocks.to_vec(),
        c,
        v: now_secs(),
        r: 0,
        w: 0,
    }
}

impl Pool {
    /// Turn a folder into the first member of a new pool and hash everything.
    pub fn create(root: &Path, name: &str, label: &str, rep: &dyn Reporter) -> Result<(Pool, Report)> {
        let root = Self::init(root, name, label, true)?;
        let mut pool = Pool::open(&[root])?;
        rep.log(Level::Info, &format!("Pool \"{name}\" created; creating hashes…"));
        let r = pool.reconcile(&Scope::All, &Opts { force: true, linking: None }, rep)?;
        Ok((pool, r))
    }

    /// Write the identity file that makes `root` the first member of a new
    /// pool. Returns the canonical root. Hashing is done by the first sync.
    /// With `whole` false nothing is protected yet: folders are added later.
    pub fn init(root: &Path, name: &str, label: &str, whole: bool) -> Result<PathBuf> {
        let root = root.canonicalize().with_context(|| format!("open {}", root.display()))?;
        if !root.is_dir() {
            bail!("{} is not a folder", root.display());
        }
        if root.join(META_DIR).join(POOL_FILE).exists() {
            bail!("{} already belongs to a pool", root.display());
        }
        if root.components().any(|c| c.as_os_str() == META_DIR) {
            bail!("cannot use BitScanRepair's own data folder as a pool");
        }
        if let Some(outer) = enclosing_pool(&root) {
            let pool_name = read_pool_file(&outer).map(|p| p.pool_name).unwrap_or_default();
            return Err(InsidePool { outer, pool_name }.into());
        }
        let mid = Uuid::new_v4();
        let mut layout = if whole { Layout::whole([mid]) } else { Layout::default() };
        layout.touch();
        let pf = PoolFile {
            format: 1,
            pool_id: Uuid::new_v4(),
            pool_name: name.to_string(),
            member_id: mid,
            label: label.to_string(),
            members: vec![MemberRef { id: mid, label: label.to_string() }],
            created: now_secs(),
            layout: Some(layout),
            last_refresh: None,
        };
        write_pool_file(&root, &pf)?;
        Ok(root)
    }

    /// Open a pool from the member folders that are currently available.
    pub fn open(roots: &[PathBuf]) -> Result<Pool> {
        if roots.is_empty() {
            bail!("no member folder given");
        }
        let limit = crate::edition::max_copies();
        let mut members: Vec<Member> = Vec::new();
        let mut known: Vec<MemberRef> = Vec::new();
        let mut id = None;
        let mut name = String::new();
        let mut version = 0;
        let mut warnings = Vec::new();
        let mut layouts: Vec<(Option<Layout>, Layout)> = Vec::new();
        for r in roots {
            let root = r.canonicalize().with_context(|| format!("open {}", r.display()))?;
            let pf = read_pool_file(&root)?;
            match id {
                None => {
                    id = Some(pf.pool_id);
                    name = pf.pool_name.clone();
                }
                Some(i) if i != pf.pool_id => bail!("{} belongs to a different pool", root.display()),
                _ => {}
            }
            if members.iter().any(|m| m.id == pf.member_id) {
                warnings.push(format!("{} is a duplicate of an already open member; ignored", root.display()));
                continue;
            }
            if members.len() >= limit {
                warnings.push(format!(
                    "drive \"{}\" ({}) is not used: BitScanRepair keeps up to {} drives of a pool live at the same time; unplug one to use another",
                    pf.label,
                    root.display(),
                    crate::edition::FREE_MAX_COPIES
                ));
                continue;
            }
            for mr in pf.members.iter().chain(std::iter::once(&MemberRef { id: pf.member_id, label: pf.label.clone() })) {
                if !known.iter().any(|k| k.id == mr.id) {
                    known.push(mr.clone());
                }
            }
            let loaded = manifest::load(&root.join(META_DIR));
            if let Some(h) = &loaded.header {
                version = version.max(h.version);
            }
            let fresh = loaded.header.is_none() && loaded.entries.is_empty();
            let cache = hashcache::load(&root.join(META_DIR));
            layouts.push((pf.layout.clone(), pf.layout()));
            members.push(Member { id: pf.member_id, label: pf.label, root, own: loaded.entries, issues: loaded.issues, cache, fresh, last_refresh: pf.last_refresh });
        }
        let devs: Vec<Option<u64>> = members.iter().map(|m| device_of(&m.root)).collect();
        for i in 0..members.len() {
            for j in i + 1..members.len() {
                if devs[i].is_some() && devs[i] == devs[j] {
                    warnings.push(format!(
                        "\"{}\" and \"{}\" are on the same drive: this does not protect against drive failure",
                        members[i].label, members[j].label
                    ));
                }
            }
        }
        let layout = Layout::merge(layouts.iter().map(|l| &l.1)).unwrap_or_default();
        // Renamed while a drive was offline: the newest names win.
        if let Some(n) = &layout.pool_name {
            name = n.clone();
        }
        for (id, l) in &layout.labels {
            for m in members.iter_mut().filter(|m| m.id == *id) {
                m.label = l.clone();
            }
            for k in known.iter_mut().filter(|k| k.id == *id) {
                k.label = l.clone();
            }
        }
        let mut pool = Pool {
            id: id.unwrap(),
            name,
            known,
            members,
            canon: BTreeMap::new(),
            problems: BTreeMap::new(),
            warnings,
            read_lanes: 2,
            layout,
            nested: BTreeMap::new(),
            version,
            window: Vec::new(),
        };
        // Drives that missed a change of the layout get the newest one. A
        // drive without a layout (made before layouts existed) keeps none
        // as long as the pool protects its whole folder.
        let stale: Vec<usize> = layouts
            .iter()
            .enumerate()
            .filter(|(_, (stored, implied))| *implied != pool.layout || (stored.is_some() && stored.as_ref() != Some(&pool.layout)))
            .map(|(i, _)| i)
            .collect();
        if !stale.is_empty() {
            if let Err(e) = pool.write_layout() {
                pool.warnings.push(format!("cannot update the pool layout on every drive: {e:#}"));
            }
        }
        if let Err(e) = pool.write_names() {
            pool.warnings.push(format!("cannot update the names on every drive: {e:#}"));
        }
        pool.purge();
        pool.rebuild_canon();
        Ok(pool)
    }

    /// Write the pool's and drives' names to every connected drive that has
    /// other ones (it was offline when they were renamed).
    fn write_names(&self) -> Result<()> {
        for m in &self.members {
            let mut pf = read_pool_file(&m.root)?;
            // Only names change: which drives the list holds stays as it is.
            let members: Vec<MemberRef> = pf
                .members
                .iter()
                .map(|mr| MemberRef { id: mr.id, label: self.known.iter().find(|k| k.id == mr.id).map(|k| k.label.clone()).unwrap_or_else(|| mr.label.clone()) })
                .collect();
            if pf.pool_name != self.name || pf.label != m.label || pf.members != members {
                pf.pool_name = self.name.clone();
                pf.label = m.label.clone();
                pf.members = members;
                write_pool_file(&m.root, &pf).with_context(|| format!("save the names on \"{}\"", m.label))?;
            }
        }
        Ok(())
    }

    /// Rename the pool. Drives that are not connected get the new name when
    /// they are next opened with one that has it.
    pub fn rename_pool(&mut self, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            bail!("a pool needs a name");
        }
        self.need_members()?;
        let n = name.to_string();
        self.set_layout(|l| l.pool_name = Some(n))?;
        self.name = name.to_string();
        self.write_names()
    }

    /// Rename a drive of the pool (connected or not). Names are per pool: the
    /// same disk can have another name in another pool.
    pub fn rename_drive(&mut self, id: Uuid, label: &str) -> Result<()> {
        let label = label.trim();
        if label.is_empty() {
            bail!("a drive needs a name");
        }
        self.need_members()?;
        if !self.known.iter().any(|k| k.id == id) && !self.members.iter().any(|m| m.id == id) {
            bail!("no such drive in this pool");
        }
        if let Some(o) = self.known.iter().find(|k| k.id != id && k.label.to_lowercase() == label.to_lowercase()) {
            bail!("another drive of this pool is already called \"{}\"", o.label);
        }
        let l = label.to_string();
        self.set_layout(|lay| {
            lay.labels.insert(id, l);
        })?;
        for m in self.members.iter_mut().filter(|m| m.id == id) {
            m.label = label.to_string();
        }
        for k in self.known.iter_mut().filter(|k| k.id == id) {
            k.label = label.to_string();
        }
        self.write_names()
    }

    /// Add another folder (usually on another drive) as a mirror of this pool.
    /// Existing files there are kept: identical ones are adopted, different
    /// ones are kept as conflict copies, missing ones are copied.
    pub fn link(&mut self, root: &Path, label: &str, rep: &dyn Reporter) -> Result<Report> {
        let root = root.canonicalize().with_context(|| format!("open {}", root.display()))?;
        if !root.is_dir() {
            bail!("{} is not a folder", root.display());
        }
        for m in &self.members {
            if root.starts_with(&m.root) || m.root.starts_with(&root) {
                bail!("{} overlaps with member \"{}\" ({})", root.display(), m.label, m.root.display());
            }
        }
        if let Some(outer) = enclosing_pool(&root) {
            let name = read_pool_file(&outer).map(|p| p.pool_name).unwrap_or_default();
            bail!("{} is inside the folder of pool \"{name}\" ({}); choose a folder outside it", root.display(), outer.display());
        }
        if let Ok(pf) = read_pool_file(&root) {
            if pf.pool_id == self.id {
                bail!("{} is already a member of this pool", root.display());
            }
            bail!("{} belongs to another pool (\"{}\")", root.display(), pf.pool_name);
        }
        // The limit is on copies kept live at the same time: a pool may have
        // more drives, used in turn (unplug one, connect another).
        if self.members.len() >= crate::edition::max_copies() {
            bail!(
                "{} drives of this pool are connected; BitScanRepair keeps up to {} copies live at the same time. Unplug one of them first: the pool keeps it and brings it up to date when it is connected again.",
                self.members.len(),
                crate::edition::FREE_MAX_COPIES
            );
        }
        let mid = Uuid::new_v4();
        self.known.push(MemberRef { id: mid, label: label.to_string() });
        let pf = PoolFile {
            format: 1,
            pool_id: self.id,
            pool_name: self.name.clone(),
            member_id: mid,
            label: label.to_string(),
            members: self.known.clone(),
            created: now_secs(),
            layout: Some(self.layout.clone()),
            last_refresh: None,
        };
        write_pool_file(&root, &pf)?;
        self.write_known()?;
        if let Some(d) = device_of(&root) {
            for m in &self.members {
                if device_of(&m.root) == Some(d) {
                    let w = format!("\"{}\" and \"{}\" are on the same drive: this does not protect against drive failure", m.label, label);
                    rep.log(Level::Warn, &w);
                    self.warnings.push(w);
                }
            }
        }
        self.members.push(Member { id: mid, label: label.to_string(), root, own: BTreeMap::new(), issues: Vec::new(), cache: HashMap::new(), fresh: true, last_refresh: None });
        rep.log(Level::Info, &format!("Linking \"{label}\": hashing and comparing…"));
        self.reconcile(&Scope::All, &Opts { force: true, linking: Some(mid) }, rep)
    }

    /// Remove a drive that is not connected (e.g. failed or retired) from the
    /// pool, so a replacement can be linked. Its files are not touched.
    pub fn remove_member(&mut self, id: Uuid) -> Result<()> {
        if self.members.iter().any(|m| m.id == id) {
            bail!("disconnect the drive before removing it from the pool");
        }
        let before = self.known.len();
        self.known.retain(|k| k.id != id);
        if self.known.len() == before {
            bail!("no such drive in this pool");
        }
        self.write_known()
    }

    fn write_known(&self) -> Result<()> {
        for m in &self.members {
            let mut pf = read_pool_file(&m.root)?;
            pf.members = self.known.clone();
            write_pool_file(&m.root, &pf)?;
        }
        Ok(())
    }

    /// Write the layout to every connected drive.
    pub fn write_layout(&self) -> Result<()> {
        for m in &self.members {
            let mut pf = read_pool_file(&m.root)?;
            pf.layout = Some(self.layout.clone());
            write_pool_file(&m.root, &pf).with_context(|| format!("save the pool layout on \"{}\"", m.label))?;
        }
        Ok(())
    }

    /// Forget records of paths the pool no longer protects (a folder was
    /// removed from the pool or left out). Their files are not touched.
    fn purge(&mut self) {
        let layout = &self.layout;
        for m in self.members.iter_mut() {
            m.own.retain(|k, _| layout.covered(k));
        }
        self.problems.retain(|k, _| layout.covered(k));
    }

    pub fn member_index(&self, id: Uuid) -> Option<usize> {
        self.members.iter().position(|m| m.id == id)
    }

    fn rebuild_canon(&mut self) {
        let mut canon: BTreeMap<String, Entry> = BTreeMap::new();
        for m in &self.members {
            for e in m.own.values() {
                match canon.get(&e.p) {
                    Some(c) if !newer(e, c) => {}
                    _ => {
                        canon.insert(e.p.clone(), e.clone());
                    }
                }
            }
        }
        self.canon = canon;
    }

    /// Run the copies of a sync. Every destination drive works through its
    /// own list with its own threads, all drives at the same time; each copy
    /// is read back from disk and checked against the hash before it replaces
    /// anything. Records are updated afterwards, in order.
    fn copy_all(&mut self, copies: &[Vec<CopyTask>], session: &str, chatty: bool, report: &mut Report, rep: &dyn Reporter) {
        let bytes: u64 = copies.iter().flatten().map(|c| c.t.sz).sum();
        if bytes == 0 && copies.iter().all(|c| c.is_empty()) {
            return;
        }
        rep.phase("Copying", bytes, true);
        let roots: Vec<PathBuf> = self.members.iter().map(|m| m.root.clone()).collect();
        let labels: Vec<String> = self.members.iter().map(|m| m.label.clone()).collect();
        let results = run_lanes(copies, self.read_lanes, |m, task| {
            if rep.cancelled() {
                return None;
            }
            let abs = rel_to_abs(&roots[m], &task.p);
            let mut damaged = Vec::new();
            let mut last = String::from("no source could be read");
            for &s in &task.sources {
                let src = rel_to_abs(&roots[s], &task.p);
                match copy_to_tmp(&src, &abs, Some(&task.t.h), false) {
                    Ok((tmp, _)) => {
                        if task.replace {
                            if let Err(err) = move_to_bin(&roots[m], &task.p, "trash", session) {
                                let _ = fs::remove_file(&tmp);
                                rep.advance(task.t.sz);
                                return Some(CopyDone { res: Err(format!("cannot move old \"{}\" to trash on \"{}\": {err:#}", task.p, labels[m])), from: s, damaged });
                            }
                        }
                        if let Err(err) = commit_tmp(&tmp, &abs) {
                            let _ = fs::remove_file(&tmp);
                            rep.advance(task.t.sz);
                            return Some(CopyDone { res: Err(format!("{err:#}")), from: s, damaged });
                        }
                        rep.advance(task.t.sz);
                        rep.detail(&format!("copied \"{}\" from \"{}\" to \"{}\" (verified)", task.p, labels[s], labels[m]));
                        let res = fs::metadata(&abs).map_err(|e| format!("{e}"));
                        return Some(CopyDone { res, from: s, damaged });
                    }
                    Err(err) => {
                        if matches!(err.downcast_ref::<CopyError>(), Some(CopyError::SourceMismatch)) {
                            rep.log(Level::Warn, &format!("\"{}\" on \"{}\" does not match its hash (damaged?); trying another copy", task.p, labels[s]));
                            damaged.push(s);
                        } else {
                            rep.log(Level::Warn, &format!("copy \"{}\" from \"{}\" to \"{}\" failed: {err:#}", task.p, labels[s], labels[m]));
                        }
                        last = format!("{err:#}");
                    }
                }
            }
            rep.advance(task.t.sz);
            Some(CopyDone { res: Err(last), from: usize::MAX, damaged })
        });
        let now = now_secs();
        for (m, res) in results.into_iter().enumerate() {
            for (task, done) in copies[m].iter().zip(res) {
                let Some(done) = done else { continue }; // cancelled before it started
                for s in &done.damaged {
                    self.problems.insert(task.p.clone(), format!("damaged on \"{}\"", labels[*s]));
                }
                match done.res {
                    Ok(md) => {
                        let mut e = task.t.clone();
                        e.mt = mtime_ns(&md);
                        e.sz = md.len();
                        e.v = now;
                        e.r = now;
                        e.w = written_secs(&md);
                        self.members[m].own.insert(task.p.clone(), e);
                        if done.damaged.is_empty() {
                            self.problems.remove(&task.p);
                        }
                        report.copied += 1;
                        if chatty {
                            rep.log(Level::Ok, &format!("Mirrored \"{}\" to \"{}\" (from \"{}\")", task.p, labels[m], labels[done.from]));
                        }
                    }
                    Err(msg) => {
                        rep.log(Level::Error, &format!("\"{}\" was not copied to \"{}\": {msg}", task.p, labels[m]));
                        report.errors += 1;
                    }
                }
            }
        }
    }

    /// Write every connected member's manifest.
    pub fn save(&mut self) -> Result<()> {
        self.check_present()?;
        self.purge();
        self.version += 1;
        for m in self.members.iter_mut() {
            manifest::save(&m.root.join(META_DIR), self.id, m.id, self.version, &m.own)
                .with_context(|| format!("save manifest on \"{}\"", m.label))?;
            m.fresh = false;
        }
        self.rebuild_canon();
        Ok(())
    }

    /// Fail with [`Disconnected`] if a member's folder is gone (drive unplugged).
    pub fn check_present(&self) -> Result<()> {
        for m in &self.members {
            if !m.root.join(META_DIR).join(POOL_FILE).is_file() {
                return Err(Disconnected(m.label.clone()).into());
            }
        }
        Ok(())
    }

    /// Forget hashes saved by an unfinished scan (used to restart from scratch).
    pub fn clear_hash_cache(&mut self) {
        for m in self.members.iter_mut() {
            m.cache.clear();
            let _ = hashcache::rewrite(&m.root.join(META_DIR), std::iter::empty());
        }
    }

    /// Drop cached hashes that are now in the manifest (all of them after a
    /// full scan) and rewrite the cache files.
    fn prune_cache(&mut self, all: bool) {
        for m in self.members.iter_mut() {
            if m.cache.is_empty() {
                continue;
            }
            let before = m.cache.len();
            if all {
                m.cache.clear();
            } else {
                let own = &m.own;
                m.cache.retain(|p, c| !own.get(p).map(|o| o.live() && o.h == c.h && o.sz == c.sz).unwrap_or(false));
            }
            if m.cache.len() != before {
                let _ = hashcache::rewrite(&m.root.join(META_DIR), m.cache.values());
            }
        }
    }

    /// Number of connected members holding the current version of `p`.
    pub fn copies(&self, p: &str) -> usize {
        let Some(c) = self.canon.get(p) else { return 0 };
        self.members
            .iter()
            .filter(|m| m.own.get(p).map(|e| e.live() && e.same_content(c)).unwrap_or(false))
            .count()
    }

    pub fn live_files(&self) -> usize {
        self.canon.values().filter(|e| e.live() && e.k == Kind::File).count()
    }

    // -----------------------------------------------------------------------
    // Scanning
    // -----------------------------------------------------------------------

    /// Walk `prefix` on one drive. Only protected paths are recorded; folders
    /// on the way to protected ones are walked through. A folder holding
    /// another pool's identity file is not entered: it goes to `nested`.
    fn scan_into(root: &Path, prefix: &str, layout: &Layout, map: &mut BTreeMap<String, DiskInfo>, nested: &mut BTreeSet<String>, tmps: &mut Vec<String>, rep: &dyn Reporter) {
        let info = |md: &fs::Metadata| DiskInfo {
            kind: if md.is_dir() { Kind::Dir } else { Kind::File },
            size: if md.is_dir() { 0 } else { md.len() },
            mtime: if md.is_dir() { 0 } else { mtime_ns(md) },
            written: if md.is_dir() { 0 } else { written_secs(md) },
        };
        let base = rel_to_abs(root, prefix);
        // A scan of single files: the walk below never passes their temp files.
        if !prefix.is_empty() && !is_ignored(prefix) && layout.covered(prefix) && tmp_path(&base).is_file() {
            tmps.push(format!("{prefix}{TMP_SUFFIX}"));
        }
        let Ok(md) = fs::symlink_metadata(&base) else { return };
        if !prefix.is_empty() {
            if is_ignored(prefix) || md.file_type().is_symlink() || !(md.is_dir() || md.is_file()) {
                return;
            }
            if let Some(n) = pool_at_or_above(root, prefix) {
                nested.insert(n);
                return;
            }
            if layout.covered(prefix) {
                map.insert(prefix.to_string(), info(&md));
            }
            if !md.is_dir() {
                return;
            }
        }
        let mut found: Vec<String> = Vec::new();
        {
            let found = &mut found;
            let tmps = &mut *tmps;
            let walker = WalkDir::new(&base).min_depth(1).follow_links(false).into_iter().filter_entry(move |e| {
                let Some(rel) = abs_to_rel(root, e.path()) else { return false };
                if e.file_name() == META_DIR {
                    // Another pool's folder (our own is at the top).
                    if rel != META_DIR && e.path().join(POOL_FILE).is_file() {
                        found.push(parent_rel(&rel).to_string());
                    }
                    return false;
                }
                // Left by a copy that was cut off (power loss, unplugged
                // drive): see [`Pool::recover_tmps`].
                if rel.ends_with(TMP_SUFFIX) && e.file_type().is_file() && layout.covered(&rel[..rel.len() - TMP_SUFFIX.len()]) {
                    tmps.push(rel.clone());
                }
                !is_ignored(&rel) && (layout.covered(&rel) || layout.structural(&rel))
            });
            for e in walker {
                if rep.cancelled() {
                    return;
                }
                rep.advance(1);
                match e {
                    Ok(e) => {
                        let ft = e.file_type();
                        if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
                            continue;
                        }
                        let Some(rel) = abs_to_rel(root, e.path()) else { continue };
                        if !layout.covered(&rel) {
                            continue;
                        }
                        match e.metadata() {
                            Ok(md) => {
                                map.insert(rel, info(&md));
                            }
                            Err(err) => rep.log(Level::Warn, &format!("cannot read {}: {err}", e.path().display())),
                        }
                    }
                    Err(err) => rep.log(Level::Warn, &format!("scan error: {err}")),
                }
            }
        }
        for n in found {
            map.retain(|k, _| !is_under(k, &n));
            nested.insert(n);
        }
    }

    /// The folders a scan of `scope` walks: protected folders only.
    fn prefixes(&self, scope: &Scope) -> Vec<String> {
        let wanted: Vec<String> = match scope {
            Scope::All => vec![String::new()],
            Scope::Paths(v) => v.iter().filter(|p| !is_ignored(p)).cloned().collect(),
        };
        let mut all: Vec<String> = wanted.iter().flat_map(|p| self.layout.expand(p)).collect();
        all.sort();
        all.dedup();
        let mut minimal: Vec<String> = Vec::new();
        for p in all {
            if !minimal.iter().any(|m| is_under(&p, m)) {
                minimal.push(p);
            }
        }
        minimal
    }

    /// Scan the drives. Returns per drive what is on its disk, every path to
    /// decide on, the scanned prefixes, and per drive the folders it must not
    /// touch: other pools' folders, and protected folders that are missing on
    /// it (renamed or deleted outside the app: never read as "delete
    /// everything in it", the other drives' copy is put back instead), and
    /// per drive the temp files left by interrupted copies.
    #[allow(clippy::type_complexity)]
    fn collect(&mut self, scope: &Scope, rep: &dyn Reporter) -> (Vec<BTreeMap<String, DiskInfo>>, Vec<String>, Vec<String>, Vec<BTreeSet<String>>, Vec<BTreeSet<String>>, Vec<Vec<String>>) {
        let minimal = self.prefixes(scope);
        rep.phase("Scanning folders", 0, false);
        let layout = &self.layout;
        // Every drive is walked by its own thread.
        let scanned: Vec<(BTreeMap<String, DiskInfo>, (BTreeSet<String>, Vec<String>))> = std::thread::scope(|s| {
            let hs: Vec<_> = self
                .members
                .iter()
                .map(|m| {
                    let minimal = &minimal;
                    s.spawn(move || {
                        let mut map = BTreeMap::new();
                        let mut nested = BTreeSet::new();
                        let mut tmps = Vec::new();
                        for pre in minimal {
                            Self::scan_into(&m.root, pre, layout, &mut map, &mut nested, &mut tmps, rep);
                        }
                        (map, (nested, tmps))
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        let (disk, found): (Vec<_>, Vec<_>) = scanned.into_iter().unzip();
        let (blocked, tmps): (Vec<BTreeSet<String>>, Vec<Vec<String>>) = found.into_iter().unzip();
        // Leftover temp files inside another pool's folder are that pool's.
        let tmps: Vec<Vec<String>> = tmps
            .into_iter()
            .zip(&blocked)
            .map(|(t, b)| {
                let mut t: Vec<String> = t.into_iter().filter(|p| !b.iter().any(|n| is_under(p, n))).collect();
                t.sort();
                t.dedup();
                t
            })
            .collect();
        let full = minimal.iter().any(|p| p.is_empty()) || matches!(scope, Scope::All);
        if full {
            self.nested.clear();
        }
        for (mi, nest) in blocked.iter().enumerate() {
            for n in nest {
                let pf = read_pool_file(&rel_to_abs(&self.members[mi].root, n)).ok();
                let e = self.nested.entry(n.clone()).or_insert_with(|| NestedPool {
                    pool_id: pf.as_ref().map(|p| p.pool_id).unwrap_or_default(),
                    name: pf.as_ref().map(|p| p.pool_name.clone()).unwrap_or_default(),
                    drives: Vec::new(),
                });
                if !e.drives.contains(&self.members[mi].label) {
                    e.drives.push(self.members[mi].label.clone());
                }
            }
        }
        // Protected folders missing on a drive that knew them.
        let mut lost: Vec<BTreeSet<String>> = vec![BTreeSet::new(); self.members.len()];
        for (mi, m) in self.members.iter().enumerate() {
            for a in self.layout.tops() {
                if a.is_empty() || !minimal.iter().any(|pre| is_under(&a, pre) || is_under(pre, &a)) {
                    continue;
                }
                let knew = m.own.get(&a).map(|e| e.live()).unwrap_or(false);
                if knew && !rel_to_abs(&m.root, &a).is_dir() && pool_at_or_above(&m.root, &a).is_none() {
                    lost[mi].insert(a);
                }
            }
        }
        let mut paths: BTreeSet<String> = BTreeSet::new();
        for (mi, m) in self.members.iter().enumerate() {
            paths.extend(disk[mi].keys().cloned());
            for pre in &minimal {
                let keys = m.own.range(pre.clone()..).take_while(|(k, _)| pre.is_empty() || k.starts_with(pre.as_str())).filter(|(k, _)| is_under(k, pre)).map(|(k, _)| k);
                paths.extend(keys.filter(|k| self.layout.covered(k)).cloned());
            }
        }
        (disk, paths.into_iter().collect(), minimal, blocked, lost, tmps)
    }

    // -----------------------------------------------------------------------
    // Sync
    // -----------------------------------------------------------------------

    /// Deal with the temp files (`name.bsr-tmp`) that copies, repairs and bit
    /// refreshes left behind when they were cut off by a power loss, a crash
    /// or an unplugged drive. A file is only ever replaced by renaming its
    /// verified temp copy over it, so:
    ///
    /// * the file is still there: the copy never finished, or did but was not
    ///   renamed in yet; the old file is intact, and the temp file is deleted;
    /// * the file is missing and the temp copy holds a version the pool knows
    ///   (recorded on a drive, or just hashed on one): it was cut off between
    ///   moving the old version to the trash and renaming the new one in, so
    ///   the rename is finished now; otherwise the missing file would read as
    ///   deleted on this drive and be deleted on the others too;
    /// * the file is missing and the temp copy is unknown (a new file whose
    ///   copy was cut off halfway): moved to the trash under its temp name,
    ///   never deleted, as it cannot be proven to be a copy.
    ///
    /// When a missing file cannot be settled (unreadable temp copy, failed
    /// rename), nothing is decided for its path in this scan.
    fn recover_tmps(&mut self, tmps: &[Vec<String>], disk: &mut [BTreeMap<String, DiskInfo>], paths: &mut Vec<String>, report: &mut Report, rep: &dyn Reporter) {
        let session = stamp();
        let mut unsettled: BTreeSet<String> = BTreeSet::new();
        let mut added = false;
        for (m, list) in tmps.iter().enumerate() {
            let root = self.members[m].root.clone();
            let label = self.members[m].label.clone();
            for t in list {
                let p = &t[..t.len() - TMP_SUFFIX.len()];
                let tmp = rel_to_abs(&root, t);
                let abs = rel_to_abs(&root, p);
                if fs::symlink_metadata(&abs).is_ok() {
                    match fs::remove_file(&tmp) {
                        Ok(()) => rep.detail(&format!("removed the unfinished copy \"{t}\" on \"{label}\" (the file itself is intact)")),
                        Err(e) => rep.log(Level::Warn, &format!("cannot remove the unfinished copy \"{t}\" on \"{label}\": {e}")),
                    }
                    continue;
                }
                let fh = match hash_file_uncached(&tmp) {
                    Ok(fh) => fh,
                    Err(e) => {
                        rep.log(Level::Warn, &format!("\"{p}\" is missing on \"{label}\" and its unfinished copy cannot be read ({e}); it is left as it is for now"));
                        unsettled.insert(p.to_string());
                        continue;
                    }
                };
                let live = |e: &Entry| e.live() && e.k == Kind::File && e.h == fh.hash && e.sz == fh.size;
                let known = self.canon.get(p).map(live).unwrap_or(false)
                    || self.members.iter().any(|k| k.own.get(p).map(live).unwrap_or(false) || k.cache.get(p).map(|c| c.h == fh.hash && c.sz == fh.size).unwrap_or(false));
                if !known {
                    match move_to_bin(&root, t, "trash", &session) {
                        Ok(_) => rep.log(Level::Warn, &format!("an unfinished copy of \"{p}\" on \"{label}\" (cut off by a power loss or an unplugged drive?) was moved to the drive's trash")),
                        Err(e) => rep.log(Level::Warn, &format!("cannot move the unfinished copy \"{t}\" on \"{label}\" to the trash: {e:#}")),
                    }
                    continue;
                }
                let md = match commit_tmp(&tmp, &abs).and_then(|_| Ok(fs::metadata(&abs)?)) {
                    Ok(md) => md,
                    Err(e) => {
                        rep.log(Level::Warn, &format!("\"{p}\" is missing on \"{label}\" and its verified copy cannot be put in place: {e:#}"));
                        unsettled.insert(p.to_string());
                        continue;
                    }
                };
                rep.log(Level::Warn, &format!("\"{p}\" on \"{label}\": finished a copy that was cut off (power loss or unplugged drive?)"));
                let mt = mtime_ns(&md);
                disk[m].insert(p.to_string(), DiskInfo { kind: Kind::File, size: md.len(), mtime: mt, written: written_secs(&md) });
                self.members[m].cache.insert(p.to_string(), Cached { p: p.to_string(), sz: fh.size, mt, h: fh.hash.clone(), b: fh.blocks.clone() });
                if paths.binary_search_by(|x| x.as_str().cmp(p)).is_err() {
                    paths.push(p.to_string());
                    added = true;
                }
            }
        }
        if added {
            paths.sort();
        }
        if !unsettled.is_empty() {
            paths.retain(|p| !unsettled.contains(p));
            report.retry.extend(unsettled);
        }
    }

    /// Hash every file that is new or changed on a drive (and not already in
    /// the hash cache). Drives are read in parallel, `read_lanes` files at a
    /// time each. Results go to the in-memory cache and are appended to the
    /// drive's cache file every few seconds, so a pause or an unplugged drive
    /// loses at most a few seconds of work. Returns the (member, path) pairs
    /// that could not be hashed.
    fn hash_changed(&mut self, paths: &[String], disk: &[BTreeMap<String, DiskInfo>], report: &mut Report, rep: &dyn Reporter) -> Result<BTreeSet<(usize, String)>> {
        let n = self.members.len();
        let mut tasks: Vec<Vec<(String, DiskInfo)>> = vec![Vec::new(); n];
        let mut bytes = 0u64;
        for p in paths {
            for m in 0..n {
                let Some(di) = disk[m].get(p) else { continue };
                if di.kind != Kind::File {
                    continue;
                }
                let mem = &self.members[m];
                let known = mem.own.get(p).map(|o| o.live() && o.k == Kind::File && o.sz == di.size && o.mt == di.mtime).unwrap_or(false);
                let cached = mem.cache.get(p).map(|c| c.sz == di.size && c.mt == di.mtime).unwrap_or(false);
                if !known && !cached {
                    bytes += di.size;
                    tasks[m].push((p.clone(), *di));
                }
            }
        }
        let resumed: usize = self.members.iter().map(|m| m.cache.len()).sum();
        let todo: usize = tasks.iter().map(|t| t.len()).sum();
        if resumed > 0 && todo > 0 {
            rep.log(Level::Info, &format!("Continuing an unfinished scan: {resumed} file(s) were already hashed, {todo} to go"));
        }
        rep.phase("Hashing", bytes, true);
        let failed: Mutex<BTreeSet<(usize, String)>> = Mutex::new(BTreeSet::new());
        let pending: Vec<Mutex<(Vec<Cached>, Instant)>> = (0..n).map(|_| Mutex::new((Vec::new(), Instant::now()))).collect();
        let metas: Vec<PathBuf> = self.members.iter().map(|m| m.root.join(META_DIR)).collect();
        let roots: Vec<PathBuf> = self.members.iter().map(|m| m.root.clone()).collect();
        let labels: Vec<String> = self.members.iter().map(|m| m.label.clone()).collect();
        let results = run_lanes(&tasks, self.read_lanes, |m, (p, di)| {
            if rep.cancelled() {
                return None;
            }
            let abs = rel_to_abs(&roots[m], p);
            let res = hash_file_with(&abs, &mut |k| {
                rep.advance(k);
                !rep.cancelled()
            });
            let fh = match res {
                Ok(Some(fh)) => fh,
                Ok(None) => return None,
                Err(err) => {
                    rep.log(Level::Warn, &format!("cannot read \"{p}\" on \"{}\": {err}; will retry", labels[m]));
                    failed.lock().unwrap().insert((m, p.clone()));
                    return None;
                }
            };
            // The file must not have changed while we read it.
            let still = fs::metadata(&abs).map(|md| md.len() == di.size && mtime_ns(&md) == di.mtime).unwrap_or(false);
            if !still || fh.size != di.size {
                rep.log(Level::Info, &format!("\"{p}\" is being written; will retry"));
                failed.lock().unwrap().insert((m, p.clone()));
                return None;
            }
            rep.detail(&format!("hashed \"{p}\" on \"{}\"", labels[m]));
            let c = Cached { p: p.clone(), sz: fh.size, mt: di.mtime, h: fh.hash, b: fh.blocks };
            let mut g = pending[m].lock().unwrap();
            g.0.push(c.clone());
            if g.1.elapsed() > Duration::from_secs(3) {
                let batch = std::mem::take(&mut g.0);
                g.1 = Instant::now();
                drop(g);
                if let Err(e) = hashcache::append(&metas[m], &batch) {
                    rep.log(Level::Warn, &format!("cannot save scan progress on \"{}\": {e}", labels[m]));
                }
            }
            Some(c)
        });
        for (m, p) in pending.into_iter().enumerate() {
            let batch = p.into_inner().unwrap().0;
            let _ = hashcache::append(&metas[m], &batch);
        }
        for (m, res) in results.into_iter().enumerate() {
            for c in res.into_iter().flatten() {
                report.hashed += 1;
                self.members[m].cache.insert(c.p.clone(), c);
            }
        }
        if rep.cancelled() {
            bail!(Cancelled);
        }
        self.check_present()?;
        Ok(failed.into_inner().unwrap())
    }

    fn breaker(&mut self, destructive: usize, force: bool) -> Result<()> {
        if destructive == 0 {
            return Ok(());
        }
        let now = Instant::now();
        self.window.retain(|(t, _)| now.duration_since(*t) < Duration::from_secs(600));
        let recent: usize = self.window.iter().map(|x| x.1).sum();
        let limit = (self.live_files() / 10).max(50);
        if !force && recent + destructive > limit {
            return Err(SyncPaused { pending: destructive, limit }.into());
        }
        self.window.push((now, destructive));
        Ok(())
    }

    /// Bring every connected member in line with the pool for `scope`.
    pub fn reconcile(&mut self, scope: &Scope, opts: &Opts, rep: &dyn Reporter) -> Result<Report> {
        let mut report = Report::default();
        let now = now_ns();
        // Drives of joined pools that were not connected when they were joined.
        self.absorb_pending(rep)?;
        // Members whose files must not overwrite the pool's version.
        let linking: Vec<usize> = (0..self.members.len()).filter(|&m| self.members[m].fresh || Some(self.members[m].id) == opts.linking).collect();
        let (mut disk, mut paths, prefixes, blocked, lost, tmps) = self.collect(scope, rep);
        if rep.cancelled() {
            bail!(Cancelled);
        }
        // A drive that vanished during the scan would look empty: stop before
        // that turns into deletions.
        self.check_present()?;
        let n = self.members.len();

        // ---- Phase 1a: hash new and changed files (all drives in parallel) ----
        let failed = self.hash_changed(&paths, &disk, &mut report, rep)?;

        // ---- Phase 1a': finish or clear copies cut off by a power loss or
        // an unplugged drive, before a missing file can read as deleted ----
        self.recover_tmps(&tmps, &mut disk, &mut paths, &mut report, rep);

        // ---- Phase 1b: decide (reads only) ----
        rep.phase("Comparing", paths.len() as u64, false);
        let mut decisions: Vec<Decision> = Vec::new();
        let mut destructive = 0usize;
        'paths: for p in paths.iter() {
            if rep.cancelled() {
                bail!(Cancelled);
            }
            rep.advance(1);
            let mut contents = Vec::with_capacity(n);
            let mut hashed_now = vec![false; n];
            // Inside another pool's folder on this drive: not ours to touch.
            let blk: Vec<bool> = (0..n).map(|m| blocked[m].iter().any(|b| is_under(p, b))).collect();
            // A protected folder missing on this drive: its deletion is not mirrored.
            let gone: Vec<bool> = (0..n).map(|m| lost[m].iter().any(|a| is_under(p, a))).collect();
            if (0..n).all(|m| blk[m] || gone[m]) {
                continue;
            }
            // Drives not yet synced on the folder protecting `p` (just added,
            // or joined from another pool): what their records say is not the
            // pool's version; their files are compared like those of a drive
            // being linked.
            let unseen: Vec<bool> = (0..n).map(|m| !self.layout.seen(p, self.members[m].id)).collect();
            // (member, proposed entry, file mtime)
            let mut props: Vec<(usize, Entry, i64)> = Vec::new();
            for m in 0..n {
                if blk[m] {
                    contents.push(Content::None);
                    continue;
                }
                let raw = self.members[m].own.get(p).filter(|e| e.live()).filter(|_| !gone[m]);
                let own = raw.filter(|_| !unseen[m]);
                let d = disk[m].get(p);
                let c = match (d, own) {
                    (None, None) => Content::None,
                    (None, Some(o)) => {
                        props.push((m, Entry::tombstone(p, o.k, now), 0));
                        Content::None
                    }
                    (Some(di), o) if di.kind == Kind::Dir => {
                        if !matches!(o, Some(e) if e.k == Kind::Dir) {
                            props.push((m, Entry::dir(p, now), 0));
                        }
                        Content::Dir
                    }
                    (Some(di), Some(o)) if o.k == Kind::File && o.sz == di.size && o.mt == di.mtime => {
                        Content::File { h: o.h.clone(), b: o.b.clone(), sz: o.sz }
                    }
                    (Some(di), o) => {
                        let cached = self.members[m].cache.get(p).filter(|c| c.sz == di.size && c.mt == di.mtime && !failed.contains(&(m, p.clone())));
                        // An unseen drive's own record of its unchanged file still tells its content.
                        let recorded = raw.filter(|r| r.k == Kind::File && r.sz == di.size && r.mt == di.mtime).map(|r| Cached { p: p.clone(), sz: r.sz, mt: r.mt, h: r.h.clone(), b: r.b.clone() });
                        let fh = match (cached, &recorded) {
                            (Some(c), _) => {
                                hashed_now[m] = true;
                                c
                            }
                            (None, Some(r)) => r,
                            (None, None) => {
                                // Unreadable or changing while read (already logged).
                                report.retry.push(p.clone());
                                continue 'paths;
                            }
                        };
                        let same = matches!(o, Some(e) if e.k == Kind::File && e.h == fh.h);
                        if !same {
                            props.push((m, file_entry(p, fh.sz, &fh.h, &fh.b, di.mtime, now), di.mtime));
                        }
                        Content::File { h: fh.h.clone(), b: fh.b.clone(), sz: fh.sz }
                    }
                };
                contents.push(c);
            }

            let base: Option<Entry> = self
                .members
                .iter()
                .enumerate()
                .filter(|(m, _)| !unseen[*m])
                .filter_map(|(_, m)| m.own.get(p))
                .fold(None::<&Entry>, |acc, e| match acc {
                    Some(a) if !newer(e, a) => Some(a),
                    _ => Some(e),
                })
                .cloned();
            let mut conflicts: Vec<usize> = Vec::new();
            // Drives not yet synced on the folder protecting `p` (just added,
            // or joined from another pool) are treated like a drive being linked.
            let mut linking_here = linking.clone();
            for m in 0..n {
                if !linking_here.contains(&m) && unseen[m] {
                    linking_here.push(m);
                }
            }

            for &li in &linking_here {
                if let Some(pos) = props.iter().position(|x| x.0 == li) {
                    if let Some(b) = base.as_ref().filter(|b| b.live()) {
                        if props[pos].1.same_content(b) {
                            props.remove(pos);
                        } else if props[pos].1.live() {
                            // Keep the pool's version; keep the new drive's one as a conflict copy.
                            conflicts.push(li);
                            props.remove(pos);
                        }
                    }
                }
            }

            let target = if props.is_empty() {
                base.clone()
            } else {
                let live: Vec<&(usize, Entry, i64)> = props.iter().filter(|x| x.1.live()).collect();
                if live.is_empty() {
                    Some(props[0].1.clone())
                } else {
                    let w = *live.iter().max_by(|a, b| (a.2, a.1.c, b.0).cmp(&(b.2, b.1.c, a.0))).unwrap();
                    for x in &live {
                        if !x.1.same_content(&w.1) && !conflicts.contains(&x.0) {
                            conflicts.push(x.0);
                        }
                    }
                    Some(w.1.clone())
                }
            };

            if let Some(t) = &target {
                for (m, c) in contents.iter().enumerate() {
                    if conflicts.contains(&m) {
                        continue;
                    }
                    let lose = match (t.live(), t.k, c) {
                        (false, _, c) => *c != Content::None,
                        (true, Kind::File, Content::File { h, .. }) => *h != t.h,
                        (true, Kind::File, Content::Dir) => true,
                        (true, Kind::Dir, Content::File { .. }) => true,
                        _ => false,
                    };
                    if lose {
                        destructive += 1;
                    }
                }
            }
            decisions.push(Decision { p: p.clone(), target, contents, hashed_now, conflicts, blocked: blk });
        }

        self.breaker(destructive, opts.force)?;
        let chatty = matches!(scope, Scope::Paths(_)) && decisions.len() <= 30;

        // ---- Phase 2: apply ----
        let session = stamp();
        // Drives that ignore capitals in names: there "IMG.jpg" and "img.jpg"
        // are one file. `twins` maps a lower-case path to its name on the
        // drive (found by the scan or placed by this sync); `taken` holds (lower-case) every path the pool
        // keeps, which no deletion of a differently written path may touch.
        let ci: Vec<bool> = self.members.iter().map(|m| case_insensitive(&m.root)).collect();
        let mut twins: Vec<HashMap<String, String>> = (0..n)
            .map(|m| if ci[m] { disk[m].keys().map(|k| (k.to_lowercase(), k.clone())).collect() } else { HashMap::new() })
            .collect();
        let doomed: BTreeSet<String> = decisions.iter().filter(|d| matches!(&d.target, Some(t) if !t.live())).map(|d| d.p.clone()).collect();
        let taken: BTreeSet<String> = if ci.iter().any(|&c| c) {
            decisions.iter().filter(|d| matches!(&d.target, Some(t) if t.live())).map(|d| d.p.to_lowercase()).collect()
        } else {
            BTreeSet::new()
        };
        let mut deletes: Vec<(usize, String)> = Vec::new();
        let mut copies: Vec<Vec<CopyTask>> = vec![Vec::new(); n];
        let mut followups: Vec<String> = Vec::new();
        let total = decisions.len() as u64;
        rep.phase("Mirroring", total, false);
        self.check_present()?;
        for d in decisions.iter_mut() {
            if rep.cancelled() {
                self.save()?;
                self.prune_cache(false);
                bail!(Cancelled);
            }
            rep.advance(1);
            let p = d.p.clone();

            let mut skip = false;
            for &m in &d.conflicts.clone() {
                let root = self.members[m].root.clone();
                let label = self.members[m].label.clone();
                let new_rel = join_rel(parent_rel(&p), &conflict_name(name_of(&p), &label));
                match fs::rename(rel_to_abs(&root, &p), rel_to_abs(&root, &new_rel)) {
                    Ok(()) => {
                        rep.log(Level::Warn, &format!("Conflict: \"{p}\" differs on \"{label}\"; kept both (renamed to \"{}\")", name_of(&new_rel)));
                        report.conflicts += 1;
                        followups.push(new_rel);
                        d.contents[m] = Content::None;
                        self.members[m].own.remove(&p);
                    }
                    Err(err) => {
                        rep.log(Level::Error, &format!("cannot rename conflicting \"{p}\" on \"{label}\": {err}"));
                        report.errors += 1;
                        skip = true;
                    }
                }
            }
            if skip {
                continue;
            }
            let Some(t) = d.target.clone() else { continue };

            if !t.live() {
                for m in 0..n {
                    if d.blocked[m] {
                        continue;
                    }
                    if d.contents[m] != Content::None {
                        deletes.push((m, p.clone()));
                    }
                    self.members[m].own.insert(p.clone(), t.clone());
                }
                continue;
            }

            // On a drive that ignores capitals, the path may already be there
            // under a differently written name.
            let mut clash = d.blocked.clone();
            for m in 0..n {
                if clash[m] || !ci[m] || d.contents[m] != Content::None {
                    continue;
                }
                let Some(tw) = twins[m].get(&p.to_lowercase()).filter(|tw| **tw != p).cloned() else { continue };
                let root = self.members[m].root.clone();
                let label = self.members[m].label.clone();
                if !doomed.contains(&tw) {
                    // Two different items whose names differ only in capitals.
                    let why = format!("\"{p}\" and \"{tw}\" differ only in capital letters; \"{label}\" cannot hold both");
                    rep.log(Level::Error, &why);
                    self.problems.insert(p.clone(), why);
                    report.errors += 1;
                    clash[m] = true;
                    continue;
                }
                // Renamed elsewhere by changing capitals only: rename here too.
                let abs = rel_to_abs(&root, &p);
                if let Err(err) = rename_any(&rel_to_abs(&root, &tw), &abs) {
                    rep.log(Level::Error, &format!("cannot rename \"{tw}\" to \"{p}\" on \"{label}\": {err}"));
                    report.errors += 1;
                    clash[m] = true;
                    continue;
                }
                if chatty {
                    rep.log(Level::Info, &format!("Renamed \"{tw}\" to \"{p}\" on \"{label}\""));
                }
                d.contents[m] = match fs::symlink_metadata(&abs) {
                    Ok(md) if md.is_dir() => Content::Dir,
                    Ok(_) => match crate::hashing::hash_file(&abs) {
                        Ok(fh) => {
                            d.hashed_now[m] = true;
                            Content::File { h: fh.hash, b: fh.blocks, sz: fh.size }
                        }
                        Err(_) => Content::File { h: String::new(), b: Vec::new(), sz: 0 },
                    },
                    Err(_) => Content::None,
                };
            }
            for m in 0..n {
                if ci[m] && !clash[m] {
                    twins[m].insert(p.to_lowercase(), p.clone());
                }
            }

            match t.k {
                Kind::Dir => {
                    for m in 0..n {
                        if clash[m] {
                            continue;
                        }
                        let root = self.members[m].root.clone();
                        let abs = rel_to_abs(&root, &p);
                        let res = match d.contents[m] {
                            Content::Dir => Ok(()),
                            Content::File { .. } => move_to_bin(&root, &p, "trash", &session).and_then(|_| fs::create_dir_all(&abs).map_err(Into::into)),
                            Content::None => fs::create_dir_all(&abs).map_err(Into::into),
                        };
                        match res {
                            Ok(()) => {
                                self.members[m].own.insert(p.clone(), Entry { mt: 0, v: 0, r: 0, w: 0, ..t.clone() });
                            }
                            Err(err) => {
                                rep.log(Level::Error, &format!("cannot create folder \"{p}\" on \"{}\": {err:#}", self.members[m].label));
                                report.errors += 1;
                            }
                        }
                    }
                }
                Kind::File => {
                    let sources: Vec<usize> = (0..n).filter(|&s| matches!(&d.contents[s], Content::File { h, .. } if *h == t.h)).collect();
                    for m in 0..n {
                        if clash[m] {
                            continue;
                        }
                        let root = self.members[m].root.clone();
                        let label = self.members[m].label.clone();
                        let abs = rel_to_abs(&root, &p);
                        let old = self.members[m].own.get(&p).cloned().filter(|o| o.live() && o.h == t.h);
                        if sources.contains(&m) {
                            let Ok(md) = fs::metadata(&abs) else { continue };
                            let mut e = t.clone();
                            e.mt = mtime_ns(&md);
                            e.sz = md.len();
                            e.w = 0;
                            match &old {
                                Some(o) => {
                                    e.v = o.v;
                                    e.r = o.r;
                                    e.w = o.w;
                                }
                                None if d.hashed_now[m] => {
                                    e.v = now_secs();
                                    e.r = 0;
                                }
                                None => {
                                    e.v = 0;
                                    e.r = 0;
                                }
                            }
                            if e.w == 0 {
                                e.w = written_secs(&md);
                            }
                            self.members[m].own.insert(p.clone(), e);
                            continue;
                        }
                        if sources.is_empty() {
                            self.problems.insert(p.clone(), "no intact copy available".into());
                            rep.log(Level::Error, &format!("\"{p}\": no intact copy available to copy to \"{label}\""));
                            report.errors += 1;
                            continue;
                        }
                        // Copied below, every drive by its own threads.
                        copies[m].push(CopyTask { p: p.clone(), t: t.clone(), sources: sources.clone(), replace: d.contents[m] != Content::None });
                    }
                }
            }
        }

        // ---- Copies: all destination drives at the same time ----
        self.copy_all(&copies, &session, chatty, &mut report, rep);
        if rep.cancelled() {
            self.save()?;
            self.prune_cache(false);
            bail!(Cancelled);
        }

        deletes.sort_by(|a, b| b.1.cmp(&a.1));
        for (m, p) in deletes {
            if ci[m] && taken.contains(&p.to_lowercase()) {
                // Same item as a path the pool keeps (only capitals differ).
                continue;
            }
            let root = self.members[m].root.clone();
            let abs = rel_to_abs(&root, &p);
            let Ok(md) = fs::symlink_metadata(&abs) else { continue };
            let res = if md.is_dir() && fs::remove_dir(&abs).is_ok() {
                Ok(())
            } else {
                move_to_bin(&root, &p, "trash", &session).map(|_| ())
            };
            match res {
                Ok(()) => {
                    report.deleted += 1;
                    if chatty {
                        rep.log(Level::Info, &format!("Removed \"{p}\" from \"{}\" (kept in trash)", self.members[m].label));
                    }
                }
                Err(err) => {
                    report.errors += 1;
                    rep.log(Level::Error, &format!("cannot remove \"{p}\" on \"{}\": {err:#}", self.members[m].label));
                }
            }
        }

        // When each unchanged file was written onto each drive: the starting
        // point of its bit refresh age (see `refresh_ages`).
        for (m, d) in disk.iter().enumerate().take(self.members.len()) {
            for (p, di) in d.iter().filter(|(_, di)| di.kind == Kind::File && di.written > 0) {
                if let Some(o) = self.members[m].own.get_mut(p).filter(|o| o.live() && o.sz == di.size && o.mt == di.mtime && di.written > o.w) {
                    o.w = di.written;
                }
            }
        }
        self.save()?;
        self.prune_cache(matches!(scope, Scope::All) && report.retry.is_empty());
        let ids: Vec<(Uuid, Vec<String>)> = self.members.iter().enumerate().map(|(mi, m)| (m.id, blocked[mi].iter().chain(lost[mi].iter()).cloned().collect())).collect();
        if self.layout.mark_seen(&prefixes, &ids) {
            if let Err(e) = self.write_layout() {
                rep.log(Level::Warn, &format!("cannot save the pool layout: {e:#}"));
            }
        }
        for (a, ms) in self.lost_report(&lost) {
            rep.log(Level::Warn, &format!("Protected folder \"{a}\" is missing on {ms}; it was not removed from the other drives. If you deleted or renamed it on purpose, remove it from the pool."));
        }
        for (rel, np) in &self.nested {
            if !self.layout.joined.contains_key(&np.pool_id) {
                rep.log(Level::Warn, &format!("\"{rel}\" is the folder of another pool (\"{}\") on {}; it is left alone until you join it into this pool or leave it out. {}", np.name, np.drives.join(", "), join_how(rel, &np.name)));
            }
        }
        if !followups.is_empty() {
            let r = self.reconcile(&Scope::Paths(followups), &Opts { force: true, linking: None }, rep)?;
            report.absorb(r);
        }
        Ok(report)
    }

    // -----------------------------------------------------------------------
    // Hash check & repair
    // -----------------------------------------------------------------------

    /// Sync, then read every file on every connected member and compare it with
    /// its record. Damaged copies are rebuilt block by block from intact ones.
    pub fn verify(&mut self, rep: &dyn Reporter) -> Result<Report> {
        self.verify_since(0, rep)
    }

    /// Hash check that skips files already checked at or after `since` (unix
    /// seconds) on every drive holding them: used to resume a paused or
    /// interrupted check. `since` 0 checks everything.
    pub fn verify_since(&mut self, since: i64, rep: &dyn Reporter) -> Result<Report> {
        self.verify_at(since, "", rep)
    }

    /// The scope of a job focused on folder `at` ("" = the whole pool).
    pub fn scope_at(at: &str) -> Scope {
        if at.is_empty() {
            Scope::All
        } else {
            Scope::Paths(vec![at.to_string()])
        }
    }

    /// Hash check of the files in folder `at` (a sub-pool; "" = all).
    pub fn verify_at(&mut self, since: i64, at: &str, rep: &dyn Reporter) -> Result<Report> {
        let mut report = self.reconcile(&Self::scope_at(at), &Opts::default(), rep)?;
        let all = self.canon.values().filter(|e| e.live() && e.k == Kind::File && is_under(&e.p, at)).count();
        let files: Vec<String> = self
            .canon
            .values()
            .filter(|e| e.live() && e.k == Kind::File && is_under(&e.p, at))
            .filter(|e| since == 0 || !self.verified_since(&e.p, since))
            .map(|e| e.p.clone())
            .collect();
        if files.len() < all {
            rep.log(Level::Info, &format!("Continuing the hash check: {} of {all} file(s) were already checked", all - files.len()));
        }
        let bytes: u64 = files.iter().map(|p| self.canon[p].sz * self.copies(p) as u64).sum();
        rep.phase("Checking hashes", bytes, true);
        let session = stamp();
        let mut last_save = Instant::now();
        // Batches keep memory small and give regular points to save progress.
        for chunk in files.chunks(128) {
            let (dets, complete, unreadable) = match self.read_details(chunk, rep) {
                Ok(d) => d,
                Err(e) => {
                    let _ = self.save();
                    return Err(e);
                }
            };
            report.retry.extend(unreadable);
            // When paused mid-batch, files read completely are still judged and saved.
            for ((p, d), ok) in chunk.iter().zip(dets).zip(complete) {
                if ok {
                    self.judge(p, d, &session, &mut report, rep);
                }
            }
            if rep.cancelled() {
                self.save()?;
                bail!(Cancelled);
            }
            if last_save.elapsed() > Duration::from_secs(30) {
                self.save()?;
                last_save = Instant::now();
            }
        }
        self.save()?;
        Ok(report)
    }

    /// Every copy of `p` that matches the pool's version was checked at or after `since`.
    fn verified_since(&self, p: &str, since: i64) -> bool {
        let Some(e) = self.canon.get(p) else { return false };
        let mut any = false;
        for m in &self.members {
            if let Some(o) = m.own.get(p).filter(|o| o.live() && o.h == e.h) {
                if o.v < since {
                    return false;
                }
                any = true;
            }
        }
        any
    }

    /// Read every eligible copy of each file block by block (all drives in
    /// parallel). Result: per file, per member (`None`: not checked); per file
    /// whether every copy was read (false for files left unread when paused);
    /// and the files with a copy that could not be opened at all. Such a copy
    /// (locked by another program, access denied) is left unchecked, not
    /// judged damaged: unreadable sectors show up as unreadable blocks instead.
    #[allow(clippy::type_complexity)]
    fn read_details(&self, files: &[String], rep: &dyn Reporter) -> Result<(Vec<Vec<Option<Detailed>>>, Vec<bool>, Vec<String>)> {
        let n = self.members.len();
        let mut tasks: Vec<Vec<(usize, PathBuf)>> = vec![Vec::new(); n];
        for (i, p) in files.iter().enumerate() {
            let Some(e) = self.canon.get(p) else { continue };
            if !e.live() || e.k != Kind::File {
                continue;
            }
            for (m, mem) in self.members.iter().enumerate() {
                let Some(o) = mem.own.get(p) else { continue };
                if !o.live() || o.h != e.h {
                    continue;
                }
                let abs = rel_to_abs(&mem.root, p);
                let Ok(md) = fs::metadata(&abs) else { continue };
                if md.len() != o.sz || mtime_ns(&md) != o.mt {
                    continue; // changed since last sync; sync handles it
                }
                tasks[m].push((i, abs));
            }
        }
        let labels: Vec<&str> = self.members.iter().map(|m| m.label.as_str()).collect();
        let results = run_lanes(&tasks, self.read_lanes, |m, (i, abs)| {
            if rep.cancelled() {
                return None;
            }
            let res = hash_detailed_with(abs, &mut |k| {
                rep.advance(k);
                !rep.cancelled()
            });
            match res {
                Ok(Some(d)) => {
                    rep.detail(&format!("read \"{}\" on \"{}\"", files[*i], labels[m]));
                    Some(Some(d))
                }
                Ok(None) => None,
                Err(err) => {
                    rep.log(Level::Warn, &format!("cannot open \"{}\" on \"{}\" to check it: {err}; not checked, will try again next time", files[*i], labels[m]));
                    Some(None)
                }
            }
        });
        self.check_present()?;
        let mut out: Vec<Vec<Option<Detailed>>> = vec![vec![None; n]; files.len()];
        let mut complete = vec![true; files.len()];
        let mut unreadable: BTreeSet<String> = BTreeSet::new();
        for (m, res) in results.into_iter().enumerate() {
            for (k, d) in res.into_iter().enumerate() {
                let i = tasks[m][k].0;
                match d {
                    None => complete[i] = false,
                    Some(None) => {
                        unreadable.insert(files[i].clone());
                    }
                    Some(d) => out[i][m] = d,
                }
            }
        }
        Ok((out, complete, unreadable.into_iter().collect()))
    }

    fn check_path(&mut self, p: &str, session: &str, report: &mut Report, rep: &dyn Reporter) {
        let files = [p.to_string()];
        if let Ok((mut d, ok, unreadable)) = self.read_details(&files, rep) {
            report.retry.extend(unreadable);
            if ok[0] {
                self.judge(p, d.remove(0), session, report, rep);
            }
        }
    }

    /// Compare the copies read by [`read_details`] with the record and repair.
    fn judge(&mut self, p: &str, dets: Vec<Option<Detailed>>, session: &str, report: &mut Report, rep: &dyn Reporter) {
        let Some(e) = self.canon.get(p).cloned() else { return };
        if !e.live() || e.k != Kind::File {
            return;
        }
        let n = self.members.len();
        let checked: Vec<usize> = (0..n).filter(|&m| dets[m].is_some()).collect();
        if checked.is_empty() {
            return;
        }
        let is_good = |m: usize| dets[m].as_ref().unwrap().whole.as_deref() == Some(e.h.as_str());
        let good: Vec<usize> = checked.iter().copied().filter(|&m| is_good(m)).collect();
        let bad: Vec<usize> = checked.iter().copied().filter(|&m| !is_good(m)).collect();
        let now = now_secs();
        for &m in &good {
            if let Some(o) = self.members[m].own.get_mut(p) {
                o.v = now;
            }
        }
        if bad.is_empty() {
            report.verified += 1;
            self.problems.remove(p);
            rep.detail(&format!("OK \"{p}\""));
            return;
        }

        // All copies agree with each other but not with the record: the record is damaged.
        if good.is_empty() && checked.len() >= 2 {
            let first = dets[checked[0]].as_ref().unwrap().whole.clone();
            if first.is_some() && checked.iter().all(|&m| dets[m].as_ref().unwrap().whole == first) {
                let d0 = dets[checked[0]].as_ref().unwrap();
                let h = first.unwrap();
                let blocks: Vec<String> = if d0.blocks.len() > 1 { d0.blocks.iter().map(|b| b.clone().unwrap_or_default()).collect() } else { Vec::new() };
                let c = now_ns();
                for &m in &checked {
                    if let Some(o) = self.members[m].own.get_mut(p) {
                        o.h = h.clone();
                        o.b = blocks.clone();
                        o.c = c;
                        o.v = now;
                    }
                }
                rep.log(Level::Warn, &format!("Record repaired for \"{p}\": all copies agree, the stored hash was damaged"));
                report.records_repaired += 1;
                self.problems.remove(p);
                return;
            }
        }

        let expected = expected_blocks(e.sz, &e.h, &e.b);
        let mut unrecoverable = false;
        for &m in &bad {
            let label = self.members[m].label.clone();
            let mut srcs = Vec::with_capacity(expected.len());
            let mut missing = None;
            for (i, eh) in expected.iter().enumerate() {
                let s = checked.iter().copied().find(|&s| dets[s].as_ref().unwrap().blocks.get(i).and_then(|x| x.as_deref()) == Some(eh.as_str()));
                match s {
                    Some(s) => srcs.push(s),
                    None => {
                        missing = Some(i);
                        break;
                    }
                }
            }
            if let Some(i) = missing {
                let why = if n == 1 { "no second copy connected".to_string() } else { format!("block {i} is damaged in every copy") };
                self.problems.insert(p.to_string(), format!("damaged on \"{label}\": {why}"));
                rep.log(Level::Error, &format!("\"{p}\" is damaged on \"{label}\" and cannot be repaired: {why}"));
                unrecoverable = true;
                continue;
            }
            let replaced = (0..expected.len()).filter(|&i| dets[m].as_ref().unwrap().blocks.get(i).and_then(|x| x.as_deref()) != Some(expected[i].as_str())).count().max(1);
            match self.rebuild(m, p, &e, &expected, &srcs, session) {
                Ok(()) => {
                    report.repaired += 1;
                    rep.log(Level::Ok, &format!("Repaired \"{p}\" on \"{label}\" ({replaced} of {} block(s) restored; damaged file kept in quarantine)", expected.len().max(1)));
                }
                Err(err) => {
                    report.errors += 1;
                    unrecoverable = true;
                    self.problems.insert(p.to_string(), format!("repair failed on \"{label}\": {err:#}"));
                    rep.log(Level::Error, &format!("repair of \"{p}\" on \"{label}\" failed: {err:#}"));
                }
            }
        }
        if unrecoverable {
            report.unrecoverable += 1;
        } else {
            self.problems.remove(p);
        }
    }

    /// Rebuild member `m`'s copy of `p` from the given source of each block.
    fn rebuild(&mut self, m: usize, p: &str, e: &Entry, expected: &[String], srcs: &[usize], session: &str) -> Result<()> {
        let root = self.members[m].root.clone();
        let abs = rel_to_abs(&root, p);
        let tmp = tmp_path(&abs);
        let own_mt = self.members[m].own.get(p).map(|o| o.mt).unwrap_or(0);
        let res = (|| -> Result<()> {
            let mut out = File::create(&tmp)?;
            let mut files: HashMap<usize, File> = HashMap::new();
            let mut buf = vec![0u8; BLOCK];
            for (i, &s) in srcs.iter().enumerate() {
                let f = match files.entry(s) {
                    std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                    std::collections::hash_map::Entry::Vacant(v) => v.insert(File::open(rel_to_abs(&self.members[s].root, p))?),
                };
                let off = i as u64 * BLOCK as u64;
                let len = (e.sz - off).min(BLOCK as u64) as usize;
                f.seek(SeekFrom::Start(off))?;
                f.read_exact(&mut buf[..len])?;
                if blake3::hash(&buf[..len]).to_hex().as_str() != expected[i] {
                    bail!("block {i} changed while reading");
                }
                out.write_all(&buf[..len])?;
            }
            out.sync_all()?;
            drop(out);
            let back = hash_file_uncached(&tmp)?;
            if back.hash != e.h {
                bail!("rebuilt file failed read-back verification");
            }
            if let Ok(md) = fs::metadata(&abs) {
                let _ = fs::set_permissions(&tmp, md.permissions());
            }
            if own_mt != 0 {
                set_mtime(&tmp, own_mt)?;
            }
            if abs.exists() {
                move_to_bin(&root, p, "quarantine", session)?;
            }
            commit_tmp(&tmp, &abs)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
            return res;
        }
        let md = fs::metadata(&abs)?;
        let now = now_secs();
        let entry = self.members[m].own.entry(p.to_string()).or_insert_with(|| e.clone());
        entry.mt = mtime_ns(&md);
        entry.sz = md.len();
        entry.v = now;
        entry.r = now;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Bit refresh
    // -----------------------------------------------------------------------

    /// Rewrite every file of one member whose last refresh is older than
    /// `min_age_days` (0 = all). The other members stay untouched as reference.
    /// Each file is read from disk, checked against its record, written to a
    /// temp file, re-read from disk and checked again before it replaces the old one.
    pub fn refresh(&mut self, member: Uuid, min_age_days: u64, rep: &dyn Reporter) -> Result<Report> {
        self.refresh_since(member, min_age_days, 0, rep)
    }

    /// Bit refresh; with `min_age_days` 0 ("all files"), files refreshed at or
    /// after `since` are skipped (resume of a paused refresh).
    pub fn refresh_since(&mut self, member: Uuid, min_age_days: u64, since: i64, rep: &dyn Reporter) -> Result<Report> {
        self.refresh_at(member, min_age_days, since, "", rep)
    }

    /// Bit refresh of the files in folder `at` (a sub-pool; "" = all).
    pub fn refresh_at(&mut self, member: Uuid, min_age_days: u64, since: i64, at: &str, rep: &dyn Reporter) -> Result<Report> {
        self.refresh_paths(member, min_age_days, since, &[at.to_string()], rep)
    }

    /// Bit refresh of the chosen files and folders (a folder with everything
    /// in it; "" or none = the whole pool). One file at a time: a second copy
    /// is written next to it, checked, and then replaces it, so only that
    /// file's size is needed on top of the reserve a refresh always leaves
    /// free on the drive ([`refresh_reserve`]). Files that do not fit are
    /// skipped and named in the log.
    pub fn refresh_paths(&mut self, member: Uuid, min_age_days: u64, since: i64, paths: &[String], rep: &dyn Reporter) -> Result<Report> {
        let whole = paths.is_empty() || paths.iter().any(|p| p.is_empty());
        let scope = if whole { Scope::All } else { Scope::Paths(paths.to_vec()) };
        let inside = |p: &str| whole || paths.iter().any(|a| is_under(p, a));
        let mut report = self.reconcile(&scope, &Opts::default(), rep)?;
        let Some(m) = self.member_index(member) else { bail!("drive is not connected") };
        let label = self.members[m].label.clone();
        let root = self.members[m].root.clone();
        // A file that turns out rotten is written back from another drive's
        // good copy, so a refresh needs that other drive.
        if self.members.len() < 2 {
            bail!("a bit refresh of \"{label}\" needs a second drive of this pool connected: it is the reference that a damaged file is repaired from");
        }
        let cutoff = match (min_age_days, since) {
            (0, 0) => i64::MAX,
            (0, s) => s,
            (d, _) => now_secs() - d as i64 * 86_400,
        };
        let files: Vec<String> = self
            .canon
            .values()
            .filter(|e| e.live() && e.k == Kind::File && inside(&e.p))
            // "Older than N days" counts from the last refresh or, for files
            // never refreshed, from when they were written onto this drive.
            .filter(|e| self.members[m].own.get(&e.p).map(|o| o.live() && o.h == e.h && (if min_age_days > 0 { o.r.max(o.w) } else { o.r }) < cutoff).unwrap_or(false))
            .map(|e| e.p.clone())
            .collect();
        // Only secured files: hashed, not damaged, and with the same content
        // on another connected drive to repair from.
        let (files, unsecured): (Vec<String>, Vec<String>) = files.into_iter().partition(|p| self.secured_besides(p, m));
        if !unsecured.is_empty() {
            rep.log(
                Level::Warn,
                &format!(
                    "{} file(s) are left out of the bit refresh of \"{label}\": they are not secured (damaged, not hashed yet, or not on another connected drive). Run Scan & sync or Hash check & repair first.",
                    unsecured.len()
                ),
            );
            for p in unsecured.iter().take(200) {
                rep.detail(&format!("not secured, left out: \"{p}\""));
            }
        }
        rep.log(Level::Info, &format!("Bit refresh of \"{label}\": {} file(s)", files.len()));
        let session = stamp();
        let bytes: u64 = files.iter().map(|p| self.canon[p].sz).sum();
        rep.phase("Refreshing", bytes, true);
        let mut last_save = Instant::now();
        let mut no_room: Vec<String> = Vec::new();
        for p in files.iter() {
            if rep.cancelled() {
                self.save()?;
                bail!(Cancelled);
            }
            self.check_present()?;
            let Some(e) = self.canon.get(p).cloned() else { continue };
            rep.advance(e.sz);
            let Some(o) = self.members[m].own.get(p).cloned() else { continue };
            let abs = rel_to_abs(&root, p);
            let Ok(md) = fs::metadata(&abs) else { continue };
            if md.len() != o.sz || mtime_ns(&md) != o.mt {
                continue;
            }
            // One file at a time in the whole app, so refreshes of pools that
            // share a disk never count on the same free space.
            let _one = REWRITE.lock().unwrap_or_else(|e| e.into_inner());
            // Never fill the drive: the second copy must fit with the reserve left free.
            if let Some((free, total)) = free_space(&root) {
                if !room_to_rewrite(e.sz, free, total) {
                    if no_room.is_empty() {
                        rep.log(
                            Level::Warn,
                            &format!(
                                "skipping \"{p}\" ({}): rewriting it needs that much free space on \"{label}\" besides the {} a bit refresh always leaves free, and only {} is free",
                                fmt_size(e.sz),
                                fmt_size(refresh_reserve(total)),
                                fmt_size(free)
                            ),
                        );
                    } else {
                        rep.detail(&format!("skipped \"{p}\": not enough free space"));
                    }
                    no_room.push(p.clone());
                    continue;
                }
            }
            match copy_to_tmp(&abs, &abs, Some(&e.h), true) {
                Ok((tmp, _)) => {
                    commit_tmp(&tmp, &abs)?;
                    let md = fs::metadata(&abs)?;
                    let now = now_secs();
                    if let Some(o) = self.members[m].own.get_mut(p) {
                        o.mt = mtime_ns(&md);
                        o.sz = md.len();
                        o.v = now;
                        o.r = now;
                    }
                    report.refreshed += 1;
                    rep.detail(&format!("refreshed \"{p}\""));
                }
                Err(err) if matches!(err.downcast_ref::<CopyError>(), Some(CopyError::SourceMismatch)) => {
                    rep.log(Level::Warn, &format!("\"{p}\" on \"{label}\" is damaged; repairing from the other copy"));
                    self.check_path(p, &session, &mut report, rep);
                }
                Err(err) => {
                    report.errors += 1;
                    rep.log(Level::Error, &format!("refresh of \"{p}\" failed: {err:#}"));
                    let out_of_space = err.chain().any(|c| c.downcast_ref::<std::io::Error>().map(|io| io.raw_os_error() == Some(28) || io.raw_os_error() == Some(112)).unwrap_or(false));
                    if out_of_space {
                        self.save()?;
                        bail!("not enough free space on \"{label}\" to refresh \"{p}\"");
                    }
                }
            }
            if last_save.elapsed() > Duration::from_secs(30) {
                self.save()?;
                last_save = Instant::now();
            }
        }
        self.save()?;
        // Keep the date on the drive itself, so it travels with it.
        if !no_room.is_empty() {
            let bytes: u64 = no_room.iter().filter_map(|p| self.canon.get(p)).map(|e| e.sz).sum();
            rep.log(
                Level::Warn,
                &format!(
                    "{} file(s) ({}) on \"{label}\" were not refreshed: not enough free space to rewrite them safely. Make room on the drive and refresh them again.",
                    no_room.len(),
                    fmt_size(bytes)
                ),
            );
        }
        let scope_text = match paths {
            _ if whole => String::new(),
            [one] => one.clone(),
            many => format!("{} and {} more", many[0], many.len() - 1),
        };
        let rec = RefreshRecord { at: now_secs(), scope: scope_text, files: report.refreshed, min_age_days };
        match read_pool_file(&root).and_then(|mut pf| {
            pf.last_refresh = Some(rec.clone());
            write_pool_file(&root, &pf)
        }) {
            Ok(()) => self.members[m].last_refresh = Some(rec),
            Err(e) => rep.log(Level::Warn, &format!("cannot record the bit refresh date on \"{label}\": {e:#}")),
        }
        let age = self.refresh_age(m, "");
        let since = if age.oldest > 0 { format!("; its oldest data was written or refreshed {} ago", fmt_age(now_secs() - age.oldest)) } else { String::new() };
        rep.log(Level::Ok, &format!("Bit refresh of \"{label}\" finished on {}: {} file(s) rewritten{since}", fmt_date(now_secs()), report.refreshed));
        Ok(report)
    }

    /// When file `rel` was last written or bit refreshed: the oldest of its
    /// copies on the connected drives (unix seconds; 0 = not known yet).
    /// Is file `p` secured apart from member `m`: hashed, not damaged, and
    /// the same content recorded on another connected member?
    pub fn secured_besides(&self, p: &str, m: usize) -> bool {
        let Some(e) = self.canon.get(p) else { return false };
        e.live() && !e.h.is_empty() && !self.problems.contains_key(p) && self.members.iter().enumerate().any(|(k, o)| k != m && o.own.get(p).map(|x| x.live() && x.same_content(e)).unwrap_or(false))
    }

    pub fn write_age(&self, rel: &str) -> i64 {
        (0..self.members.len()).map(|m| self.member_age(m, rel)).filter(|&t| t > 0).min().unwrap_or(0)
    }

    /// When the copy of `rel` on connected member `m` was last written or
    /// bit refreshed (0 = not known).
    pub fn member_age(&self, m: usize, rel: &str) -> i64 {
        self.members[m].own.get(rel).filter(|e| e.live()).map(|e| e.r.max(e.w)).unwrap_or(0)
    }

    /// How long ago the files of connected member `m` (in folder `at`, ""
    /// = all) were last written or bit refreshed. A file the app wrote or
    /// refreshed counts from then; any other from when it was written onto
    /// the drive (its creation time there).
    pub fn refresh_age(&self, m: usize, at: &str) -> RefreshAge {
        let mem = &self.members[m];
        let mut age = RefreshAge { last: mem.last_refresh.clone(), ..Default::default() };
        for e in mem.own.values().filter(|e| e.live() && e.k == Kind::File && is_under(&e.p, at)) {
            age.files += 1;
            let t = e.r.max(e.w);
            if t == 0 {
                age.unknown += 1;
            } else if age.oldest == 0 || t < age.oldest {
                age.oldest = t;
                age.oldest_path = e.p.clone();
            }
        }
        age
    }

    // -----------------------------------------------------------------------
    // Explorer operations: change the first connected member, then sync.
    // -----------------------------------------------------------------------

    fn need_members(&self) -> Result<()> {
        if self.members.is_empty() {
            bail!("no drive of this pool is connected");
        }
        Ok(())
    }

    fn exists_anywhere(&self, rel: &str) -> bool {
        self.canon.get(rel).map(|e| e.live()).unwrap_or(false) || self.members.iter().any(|m| fs::symlink_metadata(rel_to_abs(&m.root, rel)).is_ok())
    }

    fn check_dir(&self, dir: &str) -> Result<()> {
        if !dir.is_empty() && !self.canon.get(dir).map(|e| e.live() && e.k == Kind::Dir).unwrap_or(false) {
            bail!("folder \"{dir}\" is not in the pool");
        }
        Ok(())
    }

    /// New items may only be put where the pool protects them.
    fn check_target(&self, rel: &str) -> Result<()> {
        if !self.layout.covered(rel) {
            let dir = parent_rel(rel);
            let dir = if dir.is_empty() { "the top of the pool folder".to_string() } else { format!("\"{dir}\"") };
            bail!("{dir} is not protected by the pool: protect that folder first, or choose a protected one");
        }
        Ok(())
    }

    pub fn mkdir(&mut self, dir: &str, name: &str, rep: &dyn Reporter) -> Result<Report> {
        self.need_members()?;
        self.check_dir(dir)?;
        if !valid_name(name) {
            bail!("invalid name \"{name}\"");
        }
        let rel = join_rel(dir, name);
        self.check_target(&rel)?;
        if self.exists_anywhere(&rel) {
            bail!("\"{rel}\" already exists");
        }
        for m in &self.members {
            fs::create_dir_all(rel_to_abs(&m.root, &rel))?;
        }
        self.reconcile(&Scope::Paths(vec![rel]), &Opts { force: true, linking: None }, rep)
    }

    /// Copy outside files/folders into the pool folder `dest`.
    pub fn import(&mut self, srcs: &[PathBuf], dest: &str, rep: &dyn Reporter) -> Result<Report> {
        self.need_members()?;
        self.check_dir(dest)?;
        let root0 = self.members[0].root.clone();
        let dest_abs = rel_to_abs(&root0, dest);
        let now = now_ns();
        let mut targets = Vec::new();
        let mut failed = 0;
        for src in srcs {
            let src = src.canonicalize().with_context(|| format!("open {}", src.display()))?;
            if self.members.iter().any(|m| m.root.starts_with(&src)) {
                bail!("cannot add {}: it contains a pool folder", src.display());
            }
            if src.is_dir() && dest_abs.starts_with(&src) {
                bail!("cannot copy a folder into itself");
            }
            if src.components().any(|c| c.as_os_str() == META_DIR) {
                bail!("cannot add BitScanRepair's own data");
            }
            let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "imported".into());
            let name = unique_name(&name, |c| self.exists_anywhere(&join_rel(dest, c)) || targets.contains(&join_rel(dest, c)));
            let target = join_rel(dest, &name);
            self.check_target(&target)?;
            if self.members.iter().any(|m| src.starts_with(&m.root) && src.join(META_DIR).join(POOL_FILE).is_file()) || src.join(META_DIR).join(POOL_FILE).is_file() {
                bail!("cannot add {}: it is the folder of a pool; join it into this pool instead", src.display());
            }
            let items: Vec<(PathBuf, String)> = if src.is_dir() {
                let mut v = vec![(src.clone(), target.clone())];
                for e in WalkDir::new(&src).min_depth(1).follow_links(false).into_iter().filter_entry(|e| e.file_name() != META_DIR).flatten() {
                    if e.file_type().is_symlink() {
                        continue;
                    }
                    if let Some(sub) = abs_to_rel(&src, e.path()) {
                        v.push((e.path().to_path_buf(), join_rel(&target, &sub)));
                    }
                }
                v
            } else {
                vec![(src.clone(), target.clone())]
            };
            failed += self.add_items(&items, now, rep)?;
            rep.log(Level::Ok, &format!("Added \"{target}\""));
            targets.push(target);
        }
        let mut r = self.reconcile(&Scope::Paths(targets), &Opts { force: true, linking: None }, rep)?;
        r.errors += failed;
        Ok(r)
    }

    /// Copy outside items into the pool on every connected drive at the same
    /// time. Each drive writes its own copy (with its own threads), read back
    /// from disk and checked; a file is committed only once every drive has a
    /// verified copy with the same hash (a source that changed while being
    /// copied is left out and reported).
    fn add_items(&mut self, items: &[(PathBuf, String)], now: i64, rep: &dyn Reporter) -> Result<usize> {
        let n = self.members.len();
        let roots: Vec<PathBuf> = self.members.iter().map(|m| m.root.clone()).collect();
        let labels: Vec<String> = self.members.iter().map(|m| m.label.clone()).collect();
        let bytes: u64 = items.iter().filter(|(f, _)| f.is_file()).filter_map(|(f, _)| fs::metadata(f).ok()).map(|md| md.len()).sum::<u64>() * n as u64;
        rep.phase("Adding", bytes, true);
        // Folders first, on every drive.
        for (_, rel) in items.iter().filter(|(f, _)| f.is_dir()) {
            for m in 0..n {
                fs::create_dir_all(rel_to_abs(&roots[m], rel)).with_context(|| format!("create \"{rel}\" on \"{}\"", labels[m]))?;
                self.members[m].own.insert(rel.clone(), Entry::dir(rel, now));
            }
        }
        let mut errors = 0;
        let files: Vec<(PathBuf, String)> = items.iter().filter(|(f, _)| f.is_file()).cloned().collect();
        // Batches keep the number of temp files small.
        for chunk in files.chunks(64) {
            if rep.cancelled() {
                let _ = self.save();
                bail!(Cancelled);
            }
            let groups: Vec<Vec<(PathBuf, String)>> = vec![chunk.to_vec(); n];
            let results = run_lanes(&groups, self.read_lanes, |m, (from, rel)| {
                if rep.cancelled() {
                    return None;
                }
                let to = rel_to_abs(&roots[m], rel);
                let size = fs::metadata(from).map(|md| md.len()).unwrap_or(0);
                let r = copy_to_tmp(from, &to, None, false).map_err(|e| format!("{e:#}"));
                rep.advance(size);
                Some(r)
            });
            for (i, (from, rel)) in chunk.iter().enumerate() {
                let outs: Vec<Option<&std::result::Result<(PathBuf, crate::hashing::FileHash), String>>> = (0..n).map(|m| results[m][i].as_ref()).collect();
                let hashes: BTreeSet<&str> = outs.iter().filter_map(|o| o.and_then(|r| r.as_ref().ok()).map(|(_, fh)| fh.hash.as_str())).collect();
                if hashes.len() != 1 {
                    // Nothing copied, or the copies differ: the source changed while being read.
                    for o in outs.iter().flatten() {
                        if let Ok((t, _)) = o {
                            let _ = fs::remove_file(t);
                        }
                    }
                    let why = if hashes.len() > 1 {
                        "it changed while it was being copied; add it again".to_string()
                    } else {
                        outs.iter().enumerate().find_map(|(m, o)| o.and_then(|r| r.as_ref().err()).map(|e| format!("on \"{}\": {e}", labels[m]))).unwrap_or_else(|| "cancelled".into())
                    };
                    if !rep.cancelled() {
                        rep.log(Level::Error, &format!("\"{}\" was not added: {why}", from.display()));
                        errors += 1;
                    }
                    continue;
                }
                for m in 0..n {
                    match outs[m] {
                        Some(Ok((tmp, fh))) => {
                            let to = rel_to_abs(&roots[m], rel);
                            if let Err(e) = commit_tmp(tmp, &to) {
                                let _ = fs::remove_file(tmp);
                                rep.log(Level::Warn, &format!("\"{rel}\" could not be written on \"{}\": {e:#}; it is copied there by the next sync", labels[m]));
                                continue;
                            }
                            let Ok(md) = fs::metadata(&to) else { continue };
                            let mut e = file_entry(rel, fh.size, &fh.hash, &fh.blocks, mtime_ns(&md), now);
                            e.r = now_secs();
                            self.members[m].own.insert(rel.clone(), e);
                        }
                        Some(Err(e)) => rep.log(Level::Warn, &format!("\"{rel}\" could not be written on \"{}\": {e}; it is copied there by the next sync", labels[m])),
                        None => {}
                    }
                }
                rep.detail(&format!("added \"{rel}\" (verified on every drive)"));
            }
            if rep.cancelled() {
                let _ = self.save();
                bail!(Cancelled);
            }
        }
        Ok(errors)
    }

    /// Copy pool items into another pool folder.
    pub fn copy_within(&mut self, rels: &[String], dest: &str, rep: &dyn Reporter) -> Result<Report> {
        self.need_members()?;
        let srcs: Vec<PathBuf> = rels.iter().map(|r| rel_to_abs(&self.members[0].root, r)).collect();
        self.import(&srcs, dest, rep)
    }

    /// Delete pool items on every connected drive (they go to the trash).
    pub fn delete(&mut self, rels: &[String], rep: &dyn Reporter) -> Result<Report> {
        self.need_members()?;
        for rel in rels {
            if !rel.is_empty() && !is_ignored(rel) && !self.layout.covered(rel) {
                bail!("\"{rel}\" is not protected by the pool; delete it in your file manager");
            }
        }
        let session = stamp();
        for rel in rels {
            if rel.is_empty() || is_ignored(rel) {
                continue;
            }
            for m in &self.members {
                if fs::symlink_metadata(rel_to_abs(&m.root, rel)).is_ok() {
                    move_to_bin(&m.root, rel, "trash", &session)?;
                }
            }
            rep.log(Level::Info, &format!("Deleted \"{rel}\" (kept in the trash until you empty it)"));
        }
        let r = self.reconcile(&Scope::Paths(rels.to_vec()), &Opts { force: true, linking: None }, rep)?;
        // A deleted protected folder (added by itself) leaves the pool too.
        let gone: Vec<String> = self.layout.tops().into_iter().filter(|a| !a.is_empty() && rels.iter().any(|r| is_under(a, r))).collect();
        if !gone.is_empty() {
            self.set_layout(|l| {
                l.added.retain(|k, _| !gone.iter().any(|g| is_under(k, g)));
            })?;
        }
        let subs: Vec<String> = self.layout.subpools.keys().filter(|k| rels.iter().any(|r| is_under(k, r))).cloned().collect();
        if !subs.is_empty() {
            self.set_layout(|l| l.subpools.retain(|k, _| !subs.contains(k)))?;
            self.save()?;
        }
        Ok(r)
    }

    /// Rename/move pool items: (from, to) pairs of pool paths.
    pub fn move_paths(&mut self, pairs: &[(String, String)], rep: &dyn Reporter) -> Result<Report> {
        self.need_members()?;
        let now = now_ns();
        let mut scope = Vec::new();
        for (from, to) in pairs {
            if from == to {
                continue;
            }
            if !valid_name(name_of(to)) {
                bail!("invalid name \"{}\"", name_of(to));
            }
            if is_under(to, from) {
                bail!("cannot move a folder into itself");
            }
            if self.exists_anywhere(to) {
                bail!("\"{to}\" already exists");
            }
            if !self.layout.covered(from) {
                bail!("\"{from}\" is not protected by the pool; rename it in your file manager");
            }
            // A protected folder (or sub-pool) carries its place in the pool along.
            let mut moved = self.layout.clone();
            let relayout = moved.rename(from, to);
            if !moved.covered(to) {
                let dir = parent_rel(to);
                bail!("\"{}\" is not protected by the pool: protect it first, or choose a protected folder", if dir.is_empty() { "the top of the pool folder" } else { dir });
            }
            if !relayout {
                self.check_dir(parent_rel(to))?;
            }
            for m in self.members.iter_mut() {
                let a = rel_to_abs(&m.root, from);
                if fs::symlink_metadata(&a).is_err() {
                    continue;
                }
                let b = rel_to_abs(&m.root, to);
                if let Some(parent) = b.parent() {
                    fs::create_dir_all(parent)?;
                }
                rename_any(&a, &b).with_context(|| format!("rename on \"{}\"", m.label))?;
                let keys: Vec<String> = m.own.keys().filter(|k| is_under(k, from)).cloned().collect();
                for k in keys {
                    let mut e = m.own.remove(&k).unwrap();
                    if e.live() {
                        let nk = format!("{to}{}", &k[from.len()..]);
                        m.own.insert(k.clone(), Entry::tombstone(&k, e.k, now));
                        e.p = nk.clone();
                        e.c = now;
                        m.own.insert(nk, e);
                    } else {
                        m.own.insert(k, e);
                    }
                }
            }
            if relayout {
                moved.touch();
                self.layout = moved;
                self.write_layout()?;
            }
            rep.log(Level::Info, &format!("Moved \"{from}\" to \"{to}\""));
            scope.push(from.clone());
            scope.push(to.clone());
        }
        self.reconcile(&Scope::Paths(scope), &Opts { force: true, linking: None }, rep)
    }
}

// ---------------------------------------------------------------------------
// The pool tree: protected folders, sub-pools, left-out folders, joined pools
// ---------------------------------------------------------------------------

/// The path `inner` (relative to a folder at `rel`) as a path of this pool
/// ("" is the folder itself).
fn below(rel: &str, inner: &str) -> String {
    if inner.is_empty() {
        rel.to_string()
    } else {
        join_rel(rel, inner)
    }
}

impl Pool {
    /// Protected folders missing on some drive: (folder, drive labels).
    fn lost_report(&self, lost: &[BTreeSet<String>]) -> Vec<(String, String)> {
        let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (mi, l) in lost.iter().enumerate() {
            for a in l {
                by.entry(a.clone()).or_default().push(format!("\"{}\"", self.members[mi].label));
            }
        }
        by.into_iter().map(|(a, v)| (a, v.join(", "))).collect()
    }

    fn check_rel(&self, rel: &str) -> Result<()> {
        if rel.starts_with('/') || rel.ends_with('/') || rel.split('/').any(|c| c == ".." || c == ".") || rel.contains('\\') {
            bail!("invalid folder \"{rel}\"");
        }
        if !rel.is_empty() && is_ignored(rel) {
            bail!("\"{rel}\" is a system or BitScanRepair folder and cannot be used");
        }
        Ok(())
    }

    /// Is `rel` a folder on at least one connected drive?
    fn is_dir_anywhere(&self, rel: &str) -> bool {
        self.members.iter().any(|m| fs::symlink_metadata(rel_to_abs(&m.root, rel)).map(|md| md.is_dir()).unwrap_or(false))
    }

    /// `rel` spelled as it is on the drives: on drives that ignore capitals,
    /// "photos" may name the folder "Photos", and the pool must use the
    /// name the files really have.
    pub fn disk_name(&self, rel: &str) -> String {
        if rel.is_empty() {
            return String::new();
        }
        for m in &self.members {
            let mut dir = m.root.clone();
            let mut out: Vec<String> = Vec::new();
            let mut ok = true;
            for c in rel.split('/') {
                let exact = dir.join(c);
                let name = if fs::symlink_metadata(&exact).is_ok() && fs::read_dir(&dir).map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy() == c)).unwrap_or(false) {
                    Some(c.to_string())
                } else {
                    fs::read_dir(&dir).ok().and_then(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|n| n.to_lowercase() == c.to_lowercase()))
                };
                match name {
                    Some(n) => {
                        dir = dir.join(&n);
                        out.push(n);
                    }
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return out.join("/");
            }
        }
        rel.to_string()
    }

    /// Another pool's folder at or above `rel` on a connected drive.
    fn other_pool_at(&self, rel: &str) -> Option<(String, PoolFile)> {
        self.members.iter().find_map(|m| {
            let n = pool_at_or_above(&m.root, rel)?;
            let pf = read_pool_file(&rel_to_abs(&m.root, &n)).ok()?;
            Some((n, pf))
        })
    }

    fn set_layout(&mut self, f: impl FnOnce(&mut Layout)) -> Result<()> {
        let mut l = self.layout.clone();
        f(&mut l);
        l.touch();
        self.layout = l;
        self.write_layout()
    }

    /// Protect a folder of the pool ("" = the whole pool folder) and hash it.
    /// It belongs to the nearest sub-pool above it. A folder that is another
    /// pool's folder is joined instead.
    pub fn protect(&mut self, rel: &str, rep: &dyn Reporter) -> Result<Report> {
        self.need_members()?;
        self.check_rel(rel)?;
        let rel_on_disk = self.disk_name(rel);
        let rel = rel_on_disk.as_str();
        if !self.is_dir_anywhere(rel) {
            bail!("\"{rel}\" is not a folder on any connected drive");
        }
        if let Some((at, pf)) = self.other_pool_at(rel) {
            if at == rel {
                return self.join(rel, rep);
            }
            bail!("\"{rel}\" is inside \"{at}\", the folder of pool \"{}\": join that pool first. {}", pf.pool_name, join_how(&at, &pf.pool_name));
        }
        if let Some(x) = self.layout.excluded.iter().find(|x| is_under(rel, x)).cloned() {
            if x != rel {
                bail!("\"{rel}\" is inside \"{x}\", which is left out of the pool: include that folder again first");
            }
            return self.include_again(rel, rep);
        }
        if self.layout.covered(rel) {
            let by = self.layout.tops().into_iter().find(|a| is_under(rel, a)).unwrap_or_default();
            let by = if by.is_empty() { "the whole pool folder is protected".to_string() } else { format!("it is part of \"{by}\"") };
            bail!("\"{rel}\" is already protected ({by})");
        }
        let since = now_ns();
        self.set_layout(|l| {
            l.added.insert(rel.to_string(), Added { since, seen: BTreeSet::new() });
        })?;
        let what = if rel.is_empty() { "the whole pool folder".to_string() } else { format!("\"{rel}\"") };
        rep.log(Level::Info, &format!("Protecting {what}: hashing its files…"));
        self.reconcile(&Scope::Paths(vec![rel.to_string()]), &Opts { force: true, linking: None }, rep)
    }

    /// Stop protecting a folder that was added to the pool. Its files stay
    /// on every drive, untouched; the pool just forgets them.
    pub fn unprotect(&mut self, rel: &str) -> Result<()> {
        self.check_rel(rel)?;
        let tops = self.layout.tops();
        if !tops.iter().any(|a| a == rel) {
            match tops.iter().find(|a| is_under(rel, a)) {
                Some(a) => bail!("\"{rel}\" was not added by itself: it is part of \"{a}\". Leave it out instead, or remove \"{a}\""),
                None => bail!("\"{rel}\" is not protected"),
            }
        }
        self.set_layout(|l| {
            l.added.retain(|k, _| !is_under(k, rel));
            l.excluded.retain(|k| !is_under(k, rel));
            l.joined.retain(|_, j| !is_under(&j.rel, rel));
        })?;
        self.purge();
        self.save()
    }

    /// Leave a folder inside a protected one out of the pool (or a folder of
    /// another pool found inside it). Its files are not touched.
    pub fn leave_out(&mut self, rel: &str) -> Result<()> {
        self.check_rel(rel)?;
        let rel_on_disk = self.disk_name(rel);
        let rel = rel_on_disk.as_str();
        if rel.is_empty() {
            bail!("the pool folder itself cannot be left out");
        }
        if !self.layout.covered(rel) && !self.nested.contains_key(rel) {
            bail!("\"{rel}\" is not protected by the pool");
        }
        self.set_layout(|l| {
            l.excluded.retain(|k| !is_under(k, rel));
            l.excluded.insert(rel.to_string());
            l.added.retain(|k, _| !is_under(k, rel));
            l.joined.retain(|_, j| !is_under(&j.rel, rel));
        })?;
        self.nested.remove(rel);
        self.purge();
        self.save()
    }

    /// Take a left-out folder back into the pool. Its files are compared with
    /// the other drives like a newly added folder: nothing is overwritten,
    /// differing versions are kept as conflict copies.
    pub fn include_again(&mut self, rel: &str, rep: &dyn Reporter) -> Result<Report> {
        self.need_members()?;
        if !self.layout.excluded.contains(rel) {
            bail!("\"{rel}\" is not left out");
        }
        if let Some((at, _)) = self.other_pool_at(rel) {
            if at == rel {
                self.set_layout(|l| {
                    l.excluded.remove(rel);
                })?;
                return self.join(rel, rep);
            }
        }
        let since = now_ns();
        self.set_layout(|l| {
            l.excluded.remove(rel);
            if !l.covered(rel) || l.added.keys().any(|a| is_under(rel, a)) {
                l.added.insert(rel.to_string(), Added { since, seen: BTreeSet::new() });
            }
        })?;
        self.reconcile(&Scope::Paths(vec![rel.to_string()]), &Opts { force: true, linking: None }, rep)
    }

    /// Name a folder of the pool as a sub-pool (or rename one). Jobs can then
    /// focus on it; its files are still kept by this pool.
    pub fn make_subpool(&mut self, rel: &str, name: &str) -> Result<()> {
        self.check_rel(rel)?;
        let rel_on_disk = self.disk_name(rel);
        let rel = rel_on_disk.as_str();
        if rel.is_empty() {
            bail!("the pool folder itself is the pool, not a sub-pool");
        }
        let name = name.trim();
        if name.is_empty() {
            bail!("a sub-pool needs a name");
        }
        if !self.is_dir_anywhere(rel) {
            bail!("\"{rel}\" is not a folder on any connected drive");
        }
        if let Some(x) = self.layout.excluded.iter().find(|x| is_under(rel, x)) {
            bail!("\"{rel}\" is left out of the pool (\"{x}\")");
        }
        if let Some((at, pf)) = self.other_pool_at(rel) {
            bail!("\"{at}\" already is the folder of pool \"{}\": join it into this pool first. {}", pf.pool_name, join_how(&at, &pf.pool_name));
        }
        self.set_layout(|l| {
            l.subpools.insert(rel.to_string(), name.to_string());
        })
    }

    /// The folder stops being a sub-pool; its files stay protected (by the
    /// pool above it).
    pub fn remove_subpool(&mut self, rel: &str) -> Result<()> {
        if !self.layout.subpools.contains_key(rel) {
            bail!("\"{rel}\" is not a sub-pool");
        }
        self.set_layout(|l| {
            l.subpools.remove(rel);
        })
    }

    /// Join the pool whose folder is `rel` (inside this pool) into this pool.
    /// Its records and hashes are taken over (nothing is hashed again), its
    /// trash and quarantine move into this pool's, and it becomes a sub-pool.
    /// Its drives that are at the same place inside another drive of this
    /// pool are joined too, now or when they are connected.
    pub fn join(&mut self, rel: &str, rep: &dyn Reporter) -> Result<Report> {
        self.need_members()?;
        self.check_rel(rel)?;
        let rel_on_disk = self.disk_name(rel);
        let rel = rel_on_disk.as_str();
        if rel.is_empty() {
            bail!("a pool cannot be joined into itself");
        }
        let mut found: Vec<(usize, PoolFile)> = Vec::new();
        for (mi, m) in self.members.iter().enumerate() {
            if let Some(at) = pool_at_or_above(&m.root, rel) {
                if at != rel {
                    let name = read_pool_file(&rel_to_abs(&m.root, &at)).map(|p| p.pool_name).unwrap_or_default();
                    bail!("\"{rel}\" is inside \"{at}\", the folder of pool \"{name}\" (drive \"{}\"): join that one first", m.label);
                }
                found.push((mi, read_pool_file(&rel_to_abs(&m.root, rel))?));
            }
        }
        let Some((_, first)) = found.first().cloned() else { bail!("there is no pool folder at \"{rel}\" on the connected drives") };
        if found.iter().any(|(_, pf)| pf.pool_id != first.pool_id) {
            bail!("the drives hold different pools at \"{rel}\"; join or leave them out one drive at a time is not possible: move one of them first");
        }
        if first.pool_id == self.id {
            bail!("\"{rel}\" holds a copy of this pool's own identity; remove \"{rel}/{META_DIR}\" by hand after checking it");
        }
        if let Some(j) = self.layout.joined.get(&first.pool_id).filter(|j| j.rel != *rel) {
            bail!(
                "pool \"{}\" was already joined at \"{}\": its folder on this drive is at \"{rel}\" instead. Move that folder to \"{}\" so the two copies line up, or leave it out",
                first.pool_name,
                j.rel,
                j.rel
            );
        }
        if let Some(x) = self.layout.excluded.iter().find(|x| is_under(rel, x) && **x != rel) {
            bail!("\"{rel}\" is inside \"{x}\", which is left out of the pool");
        }
        // The joined pool's newest layout (one of its drives may have missed a change).
        let inner_copies: Vec<Layout> = found.iter().map(|(_, pf)| pf.layout()).collect();
        let inner = Layout::merge(inner_copies.iter()).unwrap_or_else(|| first.layout());
        let since = now_ns();
        let (id, name) = (first.pool_id, first.pool_name.clone());
        self.set_layout(|l| {
            l.excluded.remove(rel);
            l.joined.insert(id, Joined { rel: rel.to_string(), name: name.clone() });
            l.subpools.entry(rel.to_string()).or_insert_with(|| name.clone());
            for k in inner.added.keys() {
                let key = below(rel, k);
                if !l.excluded.iter().any(|x| is_under(&key, x)) {
                    l.added.insert(key, Added { since, seen: BTreeSet::new() });
                }
            }
            for (k, v) in &inner.subpools {
                l.subpools.entry(below(rel, k)).or_insert_with(|| v.clone());
            }
            for k in &inner.excluded {
                l.excluded.insert(below(rel, k));
            }
            for (jid, j) in &inner.joined {
                l.joined.insert(*jid, Joined { rel: below(rel, &j.rel), name: j.name.clone() });
            }
        })?;
        rep.log(Level::Info, &format!("Joining pool \"{name}\" (folder \"{rel}\") into \"{}\"…", self.name));
        let mut absorbed = Vec::new();
        for (mi, _) in &found {
            self.absorb_member(*mi, id, rel, rep)?;
            absorbed.push(self.members[*mi].id);
        }
        // Its drives that are not here (yet).
        let here: Vec<Uuid> = found.iter().map(|(_, pf)| pf.member_id).collect();
        for mr in first.members.iter().filter(|mr| !here.contains(&mr.id)) {
            rep.log(
                Level::Warn,
                &format!(
                    "Drive \"{}\" of pool \"{name}\" is not connected. If its folder is at \"{rel}\" on a drive of this pool, it is joined when connected; anywhere else it is no longer kept in sync.",
                    mr.label
                ),
            );
        }
        self.nested.remove(rel);
        self.save()?;
        let r = self.reconcile(&Scope::Paths(vec![rel.to_string()]), &Opts { force: true, linking: None }, rep)?;
        rep.log(Level::Ok, &format!("Pool \"{name}\" is now the sub-pool \"{rel}\" of \"{}\"", self.name));
        Ok(r)
    }

    /// Join the folders of joined pools found on drives that were not
    /// connected when the pool was joined.
    fn absorb_pending(&mut self, rep: &dyn Reporter) -> Result<()> {
        let joined: Vec<(Uuid, String)> = self.layout.joined.iter().map(|(id, j)| (*id, j.rel.clone())).collect();
        let mut any = false;
        for (id, rel) in joined {
            for mi in 0..self.members.len() {
                let inner = rel_to_abs(&self.members[mi].root, &rel);
                if read_pool_file(&inner).map(|pf| pf.pool_id == id).unwrap_or(false) {
                    self.absorb_member(mi, id, &rel, rep)?;
                    any = true;
                }
            }
        }
        if any {
            self.write_layout()?;
            self.save()?;
        }
        Ok(())
    }

    /// Take over one drive's folder of a joined pool: its records and hashes
    /// (paths prefixed with `rel`), its trash and quarantine. Its own data
    /// folder is then kept in `.bitscanrepair/joined/` (it is no longer a pool).
    fn absorb_member(&mut self, mi: usize, id: Uuid, rel: &str, rep: &dyn Reporter) -> Result<()> {
        let root = self.members[mi].root.clone();
        let label = self.members[mi].label.clone();
        let meta = rel_to_abs(&root, rel).join(META_DIR);
        let loaded = manifest::load(&meta);
        for i in &loaded.issues {
            rep.log(Level::Warn, &format!("joined records on \"{label}\": {i}"));
        }
        let now = now_ns();
        let n = loaded.entries.len();
        {
            let m = &mut self.members[mi];
            for (k, mut e) in loaded.entries {
                let np = join_rel(rel, &k);
                e.p = np.clone();
                match m.own.get(&np) {
                    Some(o) if !newer(&e, o) => {}
                    _ => {
                        m.own.insert(np, e);
                    }
                }
            }
            if !m.own.get(rel).map(|e| e.live()).unwrap_or(false) {
                m.own.insert(rel.to_string(), Entry::dir(rel, now));
            }
            // An unfinished scan of the joined pool continues here.
            let cached: Vec<Cached> = hashcache::load(&meta)
                .into_values()
                .map(|mut c| {
                    c.p = join_rel(rel, &c.p);
                    c
                })
                .collect();
            if !cached.is_empty() {
                let _ = hashcache::append(&root.join(META_DIR), &cached);
                for c in cached {
                    m.cache.insert(c.p.clone(), c);
                }
            }
        }
        // Trash and quarantine sessions move to the same session here, under `rel`.
        for bin in BINS {
            let Ok(rd) = fs::read_dir(meta.join(bin)) else { continue };
            for s in rd.flatten() {
                let dst = rel_to_abs(&root.join(META_DIR).join(bin).join(s.file_name()), rel);
                if dst.exists() {
                    continue;
                }
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                if let Err(e) = fs::rename(s.path(), &dst) {
                    rep.log(Level::Warn, &format!("could not move the {bin} of the joined pool on \"{label}\": {e} (it stays in {})", meta.display()));
                }
            }
        }
        // The joined pool's data folder: kept for reference, out of the way.
        let keep = root.join(META_DIR).join("joined").join(format!("{}-{}-{}", id, self.members[mi].id, stamp()));
        fs::create_dir_all(keep.parent().unwrap())?;
        fs::rename(&meta, &keep).with_context(|| format!("move {} to {}", meta.display(), keep.display()))?;
        fsync_dir(&rel_to_abs(&root, rel));
        // This drive now has the joined pool's records for these folders.
        let mid = self.members[mi].id;
        for (k, a) in self.layout.added.iter_mut() {
            if is_under(k, rel) {
                a.seen.insert(mid);
            }
        }
        rep.log(Level::Ok, &format!("Joined \"{rel}\" on \"{label}\": {n} record(s) taken over, no need to hash them again"));
        Ok(())
    }
}
