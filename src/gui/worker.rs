//! Background worker: owns all pools, detects drives, watches folders and runs
//! every operation as a *job*. The UI talks to it through channels.
//!
//! A job runs on its own thread with the pool moved into it, so the worker
//! (and the window) stay responsive while a scan or hash check runs for hours.
//! Each pool has a queue: one job at a time per pool (two jobs reading the same
//! hard disk at once would only slow each other down), different pools run in
//! parallel. Inside a job every drive is read by its own threads.
//!
//! Scans, hash checks and bit refreshes keep a record and a log on the pool's
//! drives (`.bitscanrepair/jobs`), so a paused or interrupted job can be
//! resumed later, also after the drive was unplugged or the app restarted.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use bsr::fsutil::{name_of, now_secs, parent_rel};
use bsr::jobs::{self, JobKind, JobLog, JobRecord, JobState};
use bsr::manifest::Kind;
use bsr::pool::{read_pool_file, Cancelled, Disconnected, Level, Opts, Pool, Report, Reporter, Scope, SyncPaused};
use bsr::registry::{discover, probe, volume_signature, Registry};
use bsr::watch::{rel_in, watch, Dirty, FsWatch};
use uuid::Uuid;

pub enum Cmd {
    /// `whole`: protect everything in the folder (else only folders added later).
    CreatePool { root: PathBuf, name: String, label: String, whole: bool },
    Link { pool: Uuid, root: PathBuf, label: String },
    Attach { root: PathBuf },
    Forget { pool: Uuid },
    /// `at`: the folder (sub-pool) to focus on; "" = the whole pool.
    Sync { pool: Uuid, force: bool, at: String },
    Verify { pool: Uuid, at: String },
    /// `paths`: only these files and folders (none: all of `at`).
    Refresh { pool: Uuid, member: Uuid, days: u64, at: String, paths: Vec<String> },
    /// Protect a folder of the pool and hash it.
    Protect { pool: Uuid, rel: String },
    /// Stop protecting a folder (its files stay).
    RenamePool { pool: Uuid, name: String },
    RenameDrive { pool: Uuid, member: Uuid, label: String },
    Unprotect { pool: Uuid, rel: String },
    LeaveOut { pool: Uuid, rel: String },
    IncludeAgain { pool: Uuid, rel: String },
    /// Make a folder a sub-pool (`name` Some) or stop it being one (None).
    Subpool { pool: Uuid, rel: String, name: Option<String> },
    /// Join the pool whose folder is `rel` into this pool.
    Join { pool: Uuid, rel: String },
    Mkdir { pool: Uuid, dir: String, name: String },
    Import { pool: Uuid, srcs: Vec<PathBuf>, dest: String },
    Delete { pool: Uuid, rels: Vec<String> },
    Move { pool: Uuid, pairs: Vec<(String, String)> },
    Copy { pool: Uuid, rels: Vec<String>, dest: String },
    /// Open every pool again (after the edition changed).
    #[cfg_attr(not(feature = "pro"), allow(dead_code))]
    ReopenAll,
    /// Remove a disconnected drive from the pool (to replace a failed one).
    RemoveMember { pool: Uuid, member: Uuid },
    /// Pause a job at the next safe point; it can be resumed later.
    PauseJob(Uuid),
    /// Stop a job at the next safe point.
    StopJob(Uuid),
    /// Continue a paused or interrupted job where it stopped.
    ResumeJob(Uuid),
    /// Run a paused or interrupted job again from the beginning.
    RestartJob(Uuid),
    /// Forget a paused or interrupted job.
    DiscardJob(Uuid),
    /// Remove finished jobs from the list.
    ClearFinished,
    /// Files read at the same time per drive.
    SetLanes(usize),
    /// Measure the trash and quarantine on each connected drive (answered with Ev::Bins).
    BinUsage { pool: Uuid },
    /// List the files in the trash and quarantine of each connected drive (answered with Ev::BinFiles).
    BinFiles { pool: Uuid },
    /// Permanently delete one drive's trash or quarantine (`bin` is "trash" or "quarantine").
    EmptyBin { pool: Uuid, member: Uuid, bin: &'static str },
    /// Pro: write an integrity report (HTML).
    #[cfg(feature = "pro")]
    Report { pool: Uuid, path: PathBuf },
    /// Pro: list earlier versions (answered with Ev::Versions).
    #[cfg(feature = "pro")]
    ListVersions { pool: Uuid },
    /// Pro: restore an earlier version.
    #[cfg(feature = "pro")]
    Restore { pool: Uuid, version: bsr::pro::history::Version },
    /// Stop the worker (app exit).
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct EntrySnap {
    /// Protected by the pool (false: a folder on the way to protected ones,
    /// a left-out folder, or another pool's folder).
    pub protected: bool,
    pub path: String,
    pub name: String,
    pub parent: String,
    pub is_dir: bool,
    /// A file's size; for a folder, the total of the protected files in it
    /// (in all its subfolders).
    pub size: u64,
    /// For a folder: how many protected files it holds (in all its subfolders).
    pub files: u64,
    /// When the data was last written or bit refreshed on each drive (unix
    /// seconds, in the order of `PoolSnap::members`; 0 = not known, or not
    /// connected); for a folder, its oldest file there.
    pub ages: Box<[i64]>,
    pub mtime: i64,
    pub copies: usize,
    pub problem: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MemberSnap {
    pub id: Uuid,
    pub label: String,
    pub root: Option<PathBuf>,
    pub connected: bool,
    pub issues: Vec<String>,
    /// How long ago its data was last written or bit refreshed (connected drives).
    pub refresh: Option<bsr::pool::RefreshAge>,
    /// Free and total bytes (connected drives).
    pub space: Option<(u64, u64)>,
    /// The disk it is on: its mount point (connected drives). Pools whose
    /// drives share a disk share its free space.
    pub disk: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct PoolSnap {
    pub id: Uuid,
    pub name: String,
    pub members: Vec<MemberSnap>,
    pub entries: Arc<Vec<EntrySnap>>,
    /// Folder → indices into `entries`, folders first, sorted by name.
    pub index: Arc<HashMap<String, Vec<usize>>>,
    pub paused: Option<String>,
    pub warnings: Vec<String>,
    pub problems: usize,
    /// A job is running on this pool.
    pub busy: bool,
    pub layout: Arc<bsr::layout::Layout>,
    /// Folders of other pools inside this one (not touched until joined or left out).
    pub nested: Vec<NestedSnap>,
}

#[derive(Clone, Debug)]
pub struct NestedSnap {
    pub rel: String,
    pub name: String,
    pub drives: String,
}

impl PoolSnap {
    pub fn connected(&self) -> usize {
        self.members.iter().filter(|m| m.connected).count()
    }
    pub fn first_root(&self) -> Option<PathBuf> {
        self.members.iter().find(|m| m.connected).and_then(|m| m.root.clone())
    }
}

/// Live progress of a running job, read by the window every frame (no
/// messages per file: that is what made the old progress bar flicker).
pub struct JobLive {
    pub phase: Mutex<String>,
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub bytes: AtomicBool,
    pub phase_start: Mutex<Instant>,
    /// 0 run, 1 pause, 2 stop, 3 interrupted by app exit.
    stop: AtomicU8,
}

impl JobLive {
    fn new() -> Self {
        JobLive {
            phase: Mutex::new(String::new()),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            bytes: AtomicBool::new(false),
            phase_start: Mutex::new(Instant::now()),
            stop: AtomicU8::new(0),
        }
    }
    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed) != 0
    }
}

#[derive(Clone)]
pub struct JobSnap {
    pub id: Uuid,
    pub pool_name: String,
    pub title: String,
    pub state: JobState,
    pub live: Arc<JobLive>,
    pub summary: String,
    pub log: Option<PathBuf>,
    /// Can be paused and resumed (scan, hash check, bit refresh).
    pub resumable: bool,
    /// A drive of its pool is connected (needed to resume).
    pub connected: bool,
}

/// Trash and quarantine of one connected drive: (files, bytes) each.
#[derive(Clone, Debug)]
pub struct BinInfo {
    pub member: Uuid,
    pub label: String,
    pub root: PathBuf,
    pub trash: (u64, u64),
    pub quarantine: (u64, u64),
}

/// A file in the trash or quarantine of one drive.
#[derive(Clone, Debug)]
pub struct BinEntry {
    pub label: String,
    /// "trash" or "quarantine".
    pub bin: &'static str,
    pub file: bsr::fsutil::BinFile,
}

pub enum Ev {
    Pools(Vec<PoolSnap>),
    Jobs(Vec<JobSnap>),
    Log(Level, String),
    Bins(Uuid, Vec<BinInfo>),
    /// (pool, files, more than listed).
    BinFiles(Uuid, Vec<BinEntry>, bool),
    #[cfg(feature = "pro")]
    Versions(Uuid, Vec<bsr::pro::history::Version>),
}

type OpFn = Box<dyn FnOnce(&mut Pool, &dyn Reporter) -> Result<Report> + Send>;

enum Msg {
    Cmd(Cmd),
    Fs(Uuid, PathBuf),
    Found(Vec<(PathBuf, bsr::pool::PoolFile)>),
    JobDone { id: Uuid, pool: Box<Pool>, res: Result<Report> },
    /// Live monitoring is set up (on its own thread: a folder with many
    /// subfolders takes a while on Linux, where each one is watched).
    Watching { pool: Uuid, gen: u64, res: Result<FsWatch, String>, secs: u64 },
}

type CtxSlot = Arc<Mutex<Option<eframe::egui::Context>>>;

pub struct Handle {
    tx: Sender<Msg>,
    pub rx: Receiver<Ev>,
    ctx: CtxSlot,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Handle {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(Msg::Cmd(c));
    }
    /// The window to wake up when something happens (None while in the tray).
    pub fn set_ctx(&self, ctx: Option<eframe::egui::Context>) {
        *self.ctx.lock().unwrap() = ctx;
    }
    /// Interrupt running jobs (they save their progress) and wait (up to 30 s).
    pub fn shutdown(&mut self) {
        self.send(Cmd::Shutdown);
        if let Some(j) = self.join.take() {
            let start = Instant::now();
            while !j.is_finished() && start.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(50));
            }
            if j.is_finished() {
                let _ = j.join();
            }
        }
    }
}

fn repaint(ctx: &CtxSlot) {
    if let Some(c) = ctx.lock().unwrap().as_ref() {
        c.request_repaint();
    }
}

/// The reporter a job's thread uses: progress into `JobLive`, messages to the
/// activity log and the job log on the drives.
struct JobRep {
    live: Arc<JobLive>,
    log: JobLog,
    ev: Sender<Ev>,
    ctx: CtxSlot,
}

impl Reporter for JobRep {
    fn log(&self, level: Level, msg: &str) {
        self.log.line(Some(level), msg);
        let _ = self.ev.send(Ev::Log(level, msg.to_string()));
        repaint(&self.ctx);
    }
    fn detail(&self, msg: &str) {
        self.log.line(None, msg);
    }
    fn phase(&self, name: &str, total: u64, bytes: bool) {
        *self.live.phase.lock().unwrap() = name.to_string();
        self.live.done.store(0, Ordering::Relaxed);
        self.live.total.store(total, Ordering::Relaxed);
        self.live.bytes.store(bytes, Ordering::Relaxed);
        *self.live.phase_start.lock().unwrap() = Instant::now();
        self.log.line(None, &format!("--- {name} ---"));
    }
    fn advance(&self, n: u64) {
        self.live.done.fetch_add(n, Ordering::Relaxed);
    }
    fn cancelled(&self) -> bool {
        self.live.stopping()
    }
}

struct Job {
    id: Uuid,
    pool: Uuid,
    title: String,
    state: JobState,
    /// Resumable jobs have a kind and a record on the drives.
    kind: Option<JobKind>,
    created: i64,
    since: i64,
    /// Clear the hash cache before starting (restart from scratch).
    from_scratch: bool,
    /// Folder (sub-pool) the job is focused on; "" = whole pool.
    at: String,
    /// Automatic sync: hidden once finished.
    auto: bool,
    op: Option<OpFn>,
    live: Arc<JobLive>,
    summary: String,
    log: Option<PathBuf>,
    started: Option<Instant>,
}

impl Job {
    fn new(pool: Uuid, title: impl Into<String>) -> Job {
        Job {
            id: Uuid::new_v4(),
            pool,
            title: title.into(),
            state: JobState::Queued,
            kind: None,
            created: now_secs(),
            since: now_secs(),
            from_scratch: false,
            at: String::new(),
            auto: false,
            op: None,
            live: Arc::new(JobLive::new()),
            summary: String::new(),
            log: None,
            started: None,
        }
    }
    fn kind(pool: Uuid, title: impl Into<String>, kind: JobKind) -> Job {
        Job { kind: Some(kind), ..Job::new(pool, title) }
    }
    fn op(pool: Uuid, title: impl Into<String>, f: impl FnOnce(&mut Pool, &dyn Reporter) -> Result<Report> + Send + 'static) -> Job {
        Job { op: Some(Box::new(f)), ..Job::new(pool, title) }
    }
    fn record(&self) -> Option<JobRecord> {
        let kind = self.kind.clone()?;
        let live = &self.live;
        Some(JobRecord {
            id: self.id,
            pool: self.pool,
            kind,
            title: self.title.clone(),
            state: self.state,
            created: self.created,
            since: self.since,
            updated: now_secs(),
            phase: live.phase.lock().unwrap().clone(),
            done: live.done.load(Ordering::Relaxed),
            total: live.total.load(Ordering::Relaxed),
            summary: self.summary.clone(),
            at: self.at.clone(),
        })
    }
}

#[derive(Default)]
struct Rt {
    /// None while a job has it, or when no drive is connected.
    pool: Option<Pool>,
    /// The job that has the pool.
    busy: Option<Uuid>,
    queue: VecDeque<Uuid>,
    watch: Option<FsWatch>,
    /// Counts watch setups; a watcher that comes back for an older one is dropped.
    watch_gen: u64,
    /// The drives watched (or being set up): kept as they are when the pool
    /// reopens on the same drives, as walking a big folder again takes long.
    watch_roots: Vec<PathBuf>,
    dirty: Dirty,
    paused: Option<String>,
    roots: Vec<PathBuf>,
    /// Reopen once the running job is done (drives or edition changed).
    reopen_pending: bool,
    /// Cached snapshot for the window (rebuilt only when the pool changed).
    snap: Option<PoolSnap>,
    /// Being joined into another pool by this job: kept closed until it ends.
    joining: Option<Uuid>,
    /// Last hash check of this session: (start, seconds, result).
    #[cfg_attr(not(feature = "pro"), allow(dead_code))]
    last_check: Option<(i64, u64, Report)>,
}

impl Rt {
    /// Stop watching (a setup still under way is dropped when it comes back).
    fn unwatch(&mut self) {
        self.watch = None;
        self.watch_gen += 1;
        self.watch_roots.clear();
    }
}

struct Worker {
    reg: Registry,
    rts: HashMap<Uuid, Rt>,
    jobs: Vec<Job>,
    found: Vec<(PathBuf, bsr::pool::PoolFile)>,
    lanes: usize,
    me: Sender<Msg>,
    ev: Sender<Ev>,
    ctx: CtxSlot,
}

pub fn spawn() -> Handle {
    let (tx, rx) = mpsc::channel::<Msg>();
    let (etx, erx) = mpsc::channel::<Ev>();
    let ctx: CtxSlot = Arc::new(Mutex::new(None));
    let me = tx.clone();
    let c2 = ctx.clone();
    let join = std::thread::Builder::new()
        .name("bsr-worker".into())
        .spawn(move || {
            let mut w = Worker { reg: Registry::load(), rts: HashMap::new(), jobs: Vec::new(), found: Vec::new(), lanes: 2, me, ev: etx, ctx: c2 };
            w.run(rx);
        })
        .expect("spawn worker");
    // Drive detection on its own thread: the full search only runs when the
    // set of mounted drives changed (or every 2 minutes), so it does not keep
    // the disks busy while they are being hashed.
    let dtx = tx.clone();
    let _ = std::thread::Builder::new().name("bsr-detect".into()).spawn(move || {
        let mut sig: Option<Vec<PathBuf>> = None;
        let mut last = Instant::now() - Duration::from_secs(600);
        loop {
            let s = volume_signature();
            if sig.as_ref() != Some(&s) || last.elapsed() > Duration::from_secs(120) {
                if dtx.send(Msg::Found(discover())).is_err() {
                    break;
                }
                sig = Some(s);
                last = Instant::now();
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });
    Handle { tx, rx: erx, ctx, join: Some(join) }
}

fn sorted_index(entries: &[EntrySnap]) -> HashMap<String, Vec<usize>> {
    let mut idx: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        idx.entry(e.parent.clone()).or_default().push(i);
    }
    for v in idx.values_mut() {
        v.sort_by_cached_key(|&i| (!entries[i].is_dir, entries[i].name.to_lowercase()));
    }
    idx
}

impl Worker {
    fn send(&self, e: Ev) {
        let _ = self.ev.send(e);
        repaint(&self.ctx);
    }

    fn log(&self, level: Level, msg: impl Into<String>) {
        self.send(Ev::Log(level, msg.into()));
    }

    fn run(&mut self, rx: Receiver<Msg>) {
        self.publish();
        let mut last_detect = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(Msg::Cmd(Cmd::Shutdown)) => {
                    self.shutdown(&rx);
                    break;
                }
                Ok(Msg::Cmd(c)) => {
                    self.handle(c);
                    self.publish();
                }
                Ok(Msg::Fs(id, p)) => {
                    if let Some(rt) = self.rts.get_mut(&id) {
                        if let Some(rel) = rel_in(&rt.roots, &p) {
                            rt.dirty.add(rel);
                        }
                    }
                    continue;
                }
                Ok(Msg::Found(f)) => {
                    self.found = f;
                    self.detect();
                    last_detect = Instant::now();
                }
                Ok(Msg::JobDone { id, pool, res }) => {
                    self.job_done(id, *pool, res);
                    self.publish();
                }
                Ok(Msg::Watching { pool, gen, res, secs }) => self.watching(pool, gen, res, secs),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if last_detect.elapsed() > Duration::from_secs(4) {
                self.detect();
                last_detect = Instant::now();
            }
            self.process_dirty();
        }
    }

    /// App exit: interrupt running jobs and wait for them to save their progress.
    fn shutdown(&mut self, rx: &Receiver<Msg>) {
        for j in &self.jobs {
            if j.state == JobState::Running {
                j.live.stop.store(3, Ordering::Relaxed);
            }
        }
        let start = Instant::now();
        while self.jobs.iter().any(|j| j.state == JobState::Running) && start.elapsed() < Duration::from_secs(25) {
            if let Ok(Msg::JobDone { id, pool, res }) = rx.recv_timeout(Duration::from_millis(200)) {
                self.job_done(id, *pool, res);
            }
        }
    }

    // ---- drives -----------------------------------------------------------

    fn detect(&mut self) {
        let found = self.found.clone();
        let mut changed = false;
        for (root, pf) in &found {
            if self.reg.pool_mut(pf.pool_id).is_none() {
                self.log(Level::Info, format!("Found pool \"{}\" on {}", pf.pool_name, root.display()));
            }
            changed |= self.reg.note_member(root, pf);
        }
        let pools: Vec<(Uuid, Vec<(Uuid, PathBuf)>)> = self
            .reg
            .pools
            .iter()
            .map(|p| (p.id, p.members.iter().map(|m| (m.id, m.last_root.clone())).collect()))
            .collect();
        for (pid, members) in pools {
            let mut roots = Vec::new();
            for (mid, last) in members {
                let hit = found.iter().find(|(_, pf)| pf.member_id == mid).map(|(r, _)| r.clone()).or_else(|| {
                    (!last.as_os_str().is_empty())
                        .then(|| probe(&last).filter(|pf| pf.member_id == mid && pf.pool_id == pid).map(|_| last.clone()))
                        .flatten()
                });
                if let Some(r) = hit {
                    roots.push(r);
                }
            }
            let rt = self.rts.get(&pid);
            if rt.map(|rt| rt.busy.is_some() || rt.joining.is_some()).unwrap_or(false) {
                // A job has the pool: it notices a missing drive itself; reopen afterwards.
                continue;
            }
            let current = rt.map(|rt| rt.roots.clone()).unwrap_or_default();
            if roots != current {
                self.reopen(pid, roots, true);
                changed = true;
            }
        }
        if changed {
            self.reg.save();
            self.publish();
        }
    }

    fn label_of(&self, root: &PathBuf) -> String {
        read_pool_file(root).map(|p| p.label).unwrap_or_else(|_| root.display().to_string())
    }

    /// (Re)open a pool from the given drives. With `sync`, a full sync is
    /// queued, unless an unfinished scan waits to be resumed by the user.
    fn reopen(&mut self, pid: Uuid, roots: Vec<PathBuf>, sync: bool) {
        let old = self.rts.get(&pid).map(|rt| rt.roots.clone()).unwrap_or_default();
        for r in roots.iter().filter(|r| !old.contains(r)) {
            self.log(Level::Info, format!("Drive connected: \"{}\" ({})", self.label_of(r), r.display()));
        }
        for r in old.iter().filter(|r| !roots.contains(r)) {
            self.log(Level::Warn, format!("Drive disconnected: {}", r.display()));
        }
        let rt = self.rts.entry(pid).or_default();
        rt.pool = None;
        rt.snap = None;
        rt.reopen_pending = false;
        rt.roots = roots.clone();
        if roots.is_empty() {
            rt.unwatch();
            return;
        }
        match Pool::open(&roots) {
            Ok(pool) => {
                let names = (pool.name.clone(), pool.known.iter().map(|k| (k.id, k.label.clone())).chain(pool.members.iter().map(|m| (m.id, m.label.clone()))).collect());
                for m in &pool.members {
                    for i in &m.issues {
                        let _ = self.ev.send(Ev::Log(Level::Warn, format!("\"{}\": {i} (repaired from the other drive's records on next save)", m.label)));
                    }
                }
                for w in &pool.warnings {
                    let _ = self.ev.send(Ev::Log(Level::Warn, w.clone()));
                }
                // Only the drives the pool actually uses (the free edition up to 2 at a time).
                let used: Vec<PathBuf> = pool.members.iter().map(|m| m.root.clone()).collect();
                if rt.watch_roots != used {
                    rt.unwatch();
                    rt.watch_roots = used.clone();
                    let (tx, gen, roots) = (self.me.clone(), rt.watch_gen, used.clone());
                    let _ = std::thread::Builder::new().name("bsr-watch-setup".into()).spawn(move || {
                        let start = Instant::now();
                        let events = tx.clone();
                        let res = watch(&roots, move |p| {
                            let _ = events.send(Msg::Fs(pid, p));
                        })
                        .map_err(|e| e.to_string());
                        let _ = tx.send(Msg::Watching { pool: pid, gen, res, secs: start.elapsed().as_secs() });
                    });
                }
                let name = pool.name.clone();
                rt.pool = Some(pool);
                self.sync_names(pid, names);
                self.load_records(pid, &name, &used);
                if sync {
                    let waiting = self.jobs.iter().find(|j| j.pool == pid && j.state.resumable() && j.kind.as_ref().map(|k| k.is_scan()).unwrap_or(false));
                    match waiting {
                        Some(j) => {
                            let msg = format!("\"{name}\": \"{}\" was not finished. Resume it in the Jobs list (automatic sync waits until then).", j.title);
                            self.log(Level::Warn, msg);
                        }
                        None => {
                            let mut j = Job::op(pid, format!("Sync \"{name}\""), |p, r| p.reconcile(&Scope::All, &Opts::default(), r));
                            j.auto = true;
                            self.enqueue(j);
                        }
                    }
                }
            }
            Err(e) => {
                rt.unwatch();
                self.log(Level::Error, format!("Cannot open pool: {e:#}"));
            }
        }
    }

    /// A watcher set up for `pool` came back: keep it if the pool is still
    /// open on the same drives.
    fn watching(&mut self, pool: Uuid, gen: u64, res: Result<FsWatch, String>, secs: u64) {
        let name = self.pool_name(pool);
        let Some(rt) = self.rts.get_mut(&pool).filter(|rt| rt.watch_gen == gen) else { return };
        match res {
            Ok(w) => {
                rt.watch = Some(w);
                if secs >= 5 {
                    self.log(Level::Info, format!("Live monitoring of \"{name}\" is on (setting it up took {})", bsr::fsutil::fmt_age(secs as i64)));
                }
            }
            Err(e) => {
                rt.watch_roots.clear();
                self.log(Level::Error, format!("Live monitoring of \"{name}\" unavailable: {e}"));
            }
        }
    }

    /// Show unfinished jobs recorded on the pool's drives.
    fn load_records(&mut self, pid: Uuid, pool_name: &str, roots: &[PathBuf]) {
        for r in roots {
            for rec in jobs::load_records(r) {
                if rec.pool != pid || self.jobs.iter().any(|j| j.id == rec.id) {
                    continue;
                }
                let state = match rec.state {
                    JobState::Running | JobState::Queued => JobState::Interrupted,
                    s => s,
                };
                if !state.resumable() {
                    continue;
                }
                let pct = if rec.total > 0 { format!(" at {}% of {}", rec.done * 100 / rec.total, rec.phase.to_lowercase()) } else { String::new() };
                let what = if state == JobState::Paused { "paused" } else { "interrupted" };
                self.log(Level::Info, format!("\"{pool_name}\": unfinished job \"{}\" ({what}{pct}). Resume or restart it in the Jobs list.", rec.title));
                self.jobs.push(Job {
                    id: rec.id,
                    pool: pid,
                    title: rec.title,
                    state,
                    kind: Some(rec.kind),
                    created: rec.created,
                    since: rec.since,
                    from_scratch: false,
                    at: rec.at,
                    auto: false,
                    op: None,
                    live: Arc::new(JobLive::new()),
                    summary: if rec.summary.is_empty() { format!("{what}{pct}") } else { rec.summary },
                    log: Some(jobs::log_path(r, rec.id)),
                    started: None,
                });
            }
        }
    }

    fn process_dirty(&mut self) {
        let ids: Vec<Uuid> = self.rts.keys().copied().collect();
        for id in ids {
            let paths = {
                let rt = self.rts.get_mut(&id).unwrap();
                if rt.paused.is_some() || rt.pool.is_none() || rt.busy.is_some() || !rt.queue.is_empty() {
                    continue;
                }
                rt.dirty.take_if_quiet(Duration::from_millis(1500))
            };
            if let Some(paths) = paths {
                let mut j = Job::op(id, "Auto-sync", move |p, r| p.reconcile(&Scope::Paths(paths), &Opts::default(), r));
                j.auto = true;
                self.enqueue(j);
                self.publish();
            }
        }
    }

    // ---- jobs ---------------------------------------------------------------

    fn job(&mut self, id: Uuid) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }

    fn save_record(&self, job: &Job) {
        let Some(rec) = job.record() else { return };
        let roots = self.rts.get(&job.pool).map(|rt| rt.roots.clone()).unwrap_or_default();
        for r in roots {
            let _ = jobs::save_record(&r, &rec);
        }
    }

    fn enqueue(&mut self, mut job: Job) {
        job.state = JobState::Queued;
        let (id, pid) = (job.id, job.pool);
        if let Some(i) = self.jobs.iter().position(|j| j.id == id) {
            self.jobs[i] = job;
        } else {
            self.jobs.push(job);
        }
        self.rts.entry(pid).or_default().queue.push_back(id);
        self.start_next(pid);
    }

    fn start_next(&mut self, pid: Uuid) {
        loop {
            // The window keeps this picture of the pool while the job has it.
            self.ensure_snap(pid);
            let Some(rt) = self.rts.get_mut(&pid) else { return };
            if rt.busy.is_some() {
                return;
            }
            let Some(id) = rt.queue.pop_front() else { return };
            let Some(mut pool) = rt.pool.take() else {
                if let Some(j) = self.job(id) {
                    j.state = if j.kind.is_some() { JobState::Interrupted } else { JobState::Failed };
                    j.summary = "no drive of this pool is connected".into();
                }
                continue;
            };
            rt.busy = Some(id);
            let lanes = self.lanes;
            let roots: Vec<PathBuf> = pool.members.iter().map(|m| m.root.clone()).collect();
            let (ev, ctx) = (self.ev.clone(), self.ctx.clone());
            let tx = self.me.clone();
            let Some(j) = self.job(id) else {
                self.rts.get_mut(&pid).unwrap().pool = Some(pool);
                self.rts.get_mut(&pid).unwrap().busy = None;
                continue;
            };
            j.state = JobState::Running;
            j.started = Some(Instant::now());
            j.summary.clear();
            j.live.stop.store(0, Ordering::Relaxed);
            let op: OpFn = match (j.op.take(), j.kind.clone()) {
                (Some(op), _) => op,
                (None, Some(kind)) => {
                    let (since, scratch, at) = (j.since, j.from_scratch, j.at.clone());
                    j.from_scratch = false;
                    Box::new(move |p: &mut Pool, r: &dyn Reporter| {
                        if scratch && kind.is_scan() && at.is_empty() {
                            p.clear_hash_cache();
                        }
                        match kind {
                            JobKind::Create => p.reconcile(&Scope::All, &Opts { force: true, linking: None }, r),
                            JobKind::Sync { force } => p.reconcile(&Pool::scope_at(&at), &Opts { force, linking: None }, r),
                            JobKind::Link { member, root, label } => {
                                if p.member_index(member).is_some() {
                                    p.reconcile(&Scope::All, &Opts { force: true, linking: Some(member) }, r)
                                } else {
                                    p.link(&root, &label, r)
                                }
                            }
                            JobKind::Verify => p.verify_at(since, &at, r),
                            JobKind::Refresh { member, days, paths } if !paths.is_empty() => p.refresh_paths(member, days, since, &paths, r),
                            JobKind::Refresh { member, days, .. } => p.refresh_at(member, days, since, &at, r),
                        }
                    })
                }
                (None, None) => {
                    j.state = JobState::Failed;
                    let rt = self.rts.get_mut(&pid).unwrap();
                    rt.pool = Some(pool);
                    rt.busy = None;
                    continue;
                }
            };
            let log = JobLog::open(&roots, id);
            j.log = roots.first().map(|r| jobs::log_path(r, id));
            log.line(Some(Level::Info), &format!("Job \"{}\" started", j.title));
            let rep = JobRep { live: j.live.clone(), log, ev, ctx };
            let rec_job = j.record();
            if let Some(rec) = rec_job {
                for r in &roots {
                    let _ = jobs::save_record(r, &rec);
                }
            }
            pool.read_lanes = lanes;
            let spawned = std::thread::Builder::new().name("bsr-job".into()).spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&mut pool, &rep)))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("internal error (the job crashed)")));
                rep.log.flush();
                drop(rep);
                let _ = tx.send(Msg::JobDone { id, pool: Box::new(pool), res });
            });
            if let Err(e) = spawned {
                self.log(Level::Error, format!("cannot start job: {e}"));
            }
            return;
        }
    }

    fn job_done(&mut self, id: Uuid, pool: Pool, res: Result<Report>) {
        let pid = pool.id;
        let Some(idx) = self.jobs.iter().position(|j| j.id == id) else { return };
        let stop = self.jobs[idx].live.stop.load(Ordering::Relaxed);
        let title = self.jobs[idx].title.clone();
        let auto = self.jobs[idx].auto;
        let resumable = self.jobs[idx].kind.is_some();
        let secs = self.jobs[idx].started.map(|s| s.elapsed().as_secs()).unwrap_or(0);
        let gone = pool.check_present().is_err();
        let mut paused_msg = None;
        let (state, summary, level) = match &res {
            Ok(r) => {
                let s = r.summary();
                let lvl = if r.unrecoverable > 0 || r.errors > 0 {
                    Level::Error
                } else if r.conflicts > 0 {
                    Level::Warn
                } else {
                    Level::Ok
                };
                (JobState::Done, s, lvl)
            }
            Err(e) if e.downcast_ref::<Cancelled>().is_some() => match stop {
                1 if resumable => (JobState::Paused, "paused: click Resume to continue".into(), Level::Info),
                3 if resumable => (JobState::Interrupted, "interrupted (app closed): click Resume to continue".into(), Level::Info),
                _ => (JobState::Stopped, "stopped".into(), Level::Warn),
            },
            Err(e) if e.downcast_ref::<SyncPaused>().is_some() => {
                paused_msg = Some(e.to_string());
                (JobState::Failed, e.to_string(), Level::Warn)
            }
            Err(e) if e.downcast_ref::<Disconnected>().is_some() || gone => {
                let s = format!("{e:#}");
                if resumable {
                    (JobState::Interrupted, format!("{s}: reconnect it, then click Resume"), Level::Warn)
                } else {
                    (JobState::Failed, s, Level::Warn)
                }
            }
            Err(e) => (JobState::Failed, format!("failed: {e:#}"), Level::Error),
        };
        if !(auto && summary == "nothing to do") {
            self.log(level, format!("{title}: {summary}"));
        }

        // Link: remember the new drive and its id (to resume as a link).
        let mut reopen = false;
        if let Some(JobKind::Link { member, root, .. }) = self.jobs[idx].kind.as_mut() {
            if let Ok(canon) = root.canonicalize() {
                if let Some(m) = pool.members.iter().find(|m| m.root == canon) {
                    *member = m.id;
                    if let Ok(pf) = read_pool_file(&canon) {
                        self.reg.note_member(&canon, &pf);
                        for m in &pool.members {
                            if let Ok(pf) = read_pool_file(&m.root) {
                                self.reg.note_member(&m.root, &pf);
                            }
                        }
                        self.reg.save();
                    }
                    reopen = true;
                }
            }
        }
        let kind = self.jobs[idx].kind.clone();
        let focused = !self.jobs[idx].at.is_empty();
        {
            let j = &mut self.jobs[idx];
            j.state = state;
            j.summary = summary;
            j.live.stop.store(0, Ordering::Relaxed);
        }
        let roots: Vec<PathBuf> = pool.members.iter().map(|m| m.root.clone()).collect();
        let rt = self.rts.entry(pid).or_default();
        rt.busy = None;
        rt.snap = None;
        if let Some(m) = paused_msg {
            rt.paused = Some(m);
        }
        if let Ok(r) = &res {
            rt.dirty.add_later(r.retry.clone());
            if kind == Some(JobKind::Verify) {
                rt.last_check = Some((now_secs() - secs as i64, secs, r.clone()));
            }
        }
        reopen |= rt.reopen_pending || gone;
        let joined: Vec<(Uuid, String)> = pool.layout.joined.iter().map(|(id, j)| (*id, j.name.clone())).collect();
        // Names may have changed (renamed by this job, or on a drive that was offline).
        let names: (String, Vec<(Uuid, String)>) = (pool.name.clone(), pool.known.iter().map(|k| (k.id, k.label.clone())).chain(pool.members.iter().map(|m| (m.id, m.label.clone()))).collect());
        rt.pool = Some(pool);
        if reopen {
            rt.roots = roots.clone();
        }

        self.sync_names(pid, names);

        // Save the record (finished ones stay on the drive with their log).
        let job = &self.jobs[idx];
        if let Some(rec) = job.record() {
            for r in &roots {
                if state == JobState::Stopped {
                    jobs::remove_record(r, id);
                } else {
                    let _ = jobs::save_record(r, &rec);
                }
            }
        }
        // A finished full scan also completes any other unfinished scan of this pool.
        if !focused && (state == JobState::Done && kind.as_ref().map(|k| k.is_scan()).unwrap_or(false) || (state == JobState::Done && auto && matches!(res, Ok(_)) && title.starts_with("Sync"))) {
            let ids: Vec<Uuid> = self.jobs.iter().filter(|j| j.pool == pid && j.id != id && j.state.resumable() && j.kind.as_ref().map(|k| k.is_scan()).unwrap_or(false)).map(|j| j.id).collect();
            for oid in ids {
                if let Some(j) = self.job(oid) {
                    j.state = JobState::Done;
                    j.summary = format!("completed by \"{title}\"");
                }
                if let Some(j) = self.jobs.iter().find(|j| j.id == oid) {
                    self.save_record(j);
                }
            }
        }
        if auto && state == JobState::Done {
            self.jobs.retain(|j| j.id != id);
        }
        if reopen {
            let current: Vec<PathBuf> = if gone { roots.into_iter().filter(|r| probe(r).is_some()).collect() } else { roots };
            self.reopen(pid, current, false);
        }
        // A pool this job was joining: detection may open it again if it is still a pool.
        for other in self.rts.values_mut().filter(|o| o.joining == Some(id)) {
            other.joining = None;
            other.roots.clear();
        }
        self.cleanup_joined(pid, &joined);
        self.start_next(pid);
    }

    /// Pools joined into another one disappear from the list once none of
    /// their drives' folders is a pool of its own any more.
    fn cleanup_joined(&mut self, into: Uuid, joined: &[(Uuid, String)]) {
        let mut changed = false;
        for (id, name) in joined {
            let Some(rp) = self.reg.pools.iter().find(|p| p.id == *id) else { continue };
            let alive = rp.members.iter().any(|m| !m.last_root.as_os_str().is_empty() && probe(&m.last_root).map(|pf| pf.pool_id == *id).unwrap_or(false));
            let busy = self.rts.get(id).map(|rt| rt.busy.is_some()).unwrap_or(false);
            if alive || busy {
                continue;
            }
            self.reg.pools.retain(|p| p.id != *id);
            self.rts.remove(id);
            self.jobs.retain(|j| j.pool != *id);
            self.found.retain(|(_, pf)| pf.pool_id != *id);
            let into_name = self.pool_name(into);
            self.log(Level::Ok, format!("Pool \"{name}\" is now a sub-pool of \"{into_name}\""));
            changed = true;
        }
        if changed {
            self.reg.save();
        }
    }

    /// Run a change of the pool tree as a job (it needs the pool, which a
    /// running job may have).
    fn tree_op(&mut self, pool: Uuid, title: String, f: impl FnOnce(&mut Pool, &dyn Reporter) -> Result<Report> + Send + 'static) {
        // The snapshot is rebuilt when the job gives the pool back: dropping
        // it now would show the pool without drives while the job runs.
        self.submit(Job::op(pool, title, f));
    }

    fn pause_job(&mut self, id: Uuid, how: u8) {
        let Some(idx) = self.jobs.iter().position(|j| j.id == id) else { return };
        match self.jobs[idx].state {
            JobState::Running => {
                let how = if how == 1 && self.jobs[idx].kind.is_none() { 2 } else { how };
                self.jobs[idx].live.stop.store(how, Ordering::Relaxed);
            }
            JobState::Queued => {
                let pid = self.jobs[idx].pool;
                if let Some(rt) = self.rts.get_mut(&pid) {
                    rt.queue.retain(|q| *q != id);
                }
                let j = &mut self.jobs[idx];
                if how == 1 && j.kind.is_some() {
                    j.state = JobState::Paused;
                    j.summary = "paused before it started".into();
                } else {
                    j.state = JobState::Stopped;
                    j.summary = "cancelled before it started".into();
                }
                let j = &self.jobs[idx];
                self.save_record(j);
            }
            _ => {}
        }
    }

    fn resume_job(&mut self, id: Uuid, scratch: bool) {
        let Some(idx) = self.jobs.iter().position(|j| j.id == id) else { return };
        let pid = self.jobs[idx].pool;
        if !self.jobs[idx].state.resumable() && !(scratch && self.jobs[idx].state.finished() && self.jobs[idx].kind.is_some()) {
            return;
        }
        if self.rts.get(&pid).map(|rt| rt.pool.is_none() && rt.busy.is_none()).unwrap_or(true) {
            self.log(Level::Error, "Connect a drive of this pool first");
            return;
        }
        let j = &mut self.jobs[idx];
        if scratch {
            j.since = now_secs();
            j.from_scratch = true;
        }
        j.summary.clear();
        j.state = JobState::Queued;
        self.rts.entry(pid).or_default().queue.push_back(id);
        let j = &self.jobs[idx];
        self.save_record(j);
        self.start_next(pid);
    }

    fn discard_job(&mut self, id: Uuid) {
        let Some(j) = self.jobs.iter().find(|j| j.id == id) else { return };
        if matches!(j.state, JobState::Running | JobState::Queued) {
            return;
        }
        let roots = self.rts.get(&j.pool).map(|rt| rt.roots.clone()).unwrap_or_default();
        for r in roots {
            jobs::remove_record(&r, id);
        }
        self.jobs.retain(|j| j.id != id);
    }

    /// Queue a job, or say why it cannot run.
    fn submit(&mut self, job: Job) {
        let pid = job.pool;
        match self.rts.get(&pid) {
            Some(rt) if rt.pool.is_some() || rt.busy.is_some() => self.enqueue(job),
            _ => self.log(Level::Error, "No drive of this pool is connected"),
        }
    }

    /// "Pool" or "Pool › Sub-pool" for job titles.
    fn node_name(&self, pid: Uuid, at: &str) -> String {
        let pool = self.pool_name(pid);
        if at.is_empty() {
            return pool;
        }
        let sub = self.rts.get(&pid).and_then(|rt| rt.snap.as_ref()).and_then(|s| s.layout.subpools.get(at).cloned()).unwrap_or_else(|| at.to_string());
        format!("{pool} › {sub}")
    }

    fn pool_name(&self, pid: Uuid) -> String {
        self.reg.pools.iter().find(|p| p.id == pid).map(|p| p.name.clone()).unwrap_or_default()
    }

    fn note_root(&mut self, root: &PathBuf) {
        if let Ok(pf) = read_pool_file(root) {
            self.reg.note_member(root, &pf);
            self.reg.save();
        }
    }

    /// The pool, if no job has it right now.
    fn idle_pool(&mut self, pid: Uuid) -> Result<&mut Pool> {
        match self.rts.get_mut(&pid) {
            Some(rt) if rt.busy.is_some() => Err(anyhow::anyhow!("a job is running on this pool; pause it or wait until it is done")),
            Some(Rt { pool: Some(p), .. }) => Ok(p),
            _ => Err(anyhow::anyhow!("connect a drive of this pool first")),
        }
    }

    fn handle(&mut self, c: Cmd) {
        match c {
            Cmd::CreatePool { root, name, label, whole } => match Pool::init(&root, &name, &label, whole) {
                Err(e) if e.downcast_ref::<bsr::pool::InsidePool>().is_some() => {
                    let outer = e.downcast_ref::<bsr::pool::InsidePool>().map(|i| i.outer.clone()).unwrap_or_default();
                    let root = root.canonicalize().unwrap_or(root);
                    let owner = read_pool_file(&outer).ok().filter(|pf| self.reg.pools.iter().any(|p| p.id == pf.pool_id));
                    match (owner, bsr::fsutil::abs_to_rel(&outer, &root)) {
                        (Some(pf), Some(rel)) => {
                            self.log(Level::Info, format!("“{}” is inside pool “{}”: it becomes a sub-pool there (one pool keeps the files, so nothing is synced twice)", rel, pf.pool_name));
                            let title = format!("Sub-pool \"{name}\" in \"{}\"", pf.pool_name);
                            self.tree_op(pf.pool_id, title, move |p, r| {
                                if whole && !p.layout.covered(&rel) {
                                    let rep = p.protect(&rel, r)?;
                                    p.make_subpool(&rel, &name)?;
                                    Ok(rep)
                                } else {
                                    p.make_subpool(&rel, &name)?;
                                    Ok(Report::default())
                                }
                            });
                        }
                        _ => self.log(Level::Error, format!("Create pool failed: {e:#}. Open that pool first (📂 Open…) to add this folder to it.")),
                    }
                }
                Ok(root) => {
                    let Ok(pf) = read_pool_file(&root) else { return };
                    self.note_root(&root);
                    self.reopen(pf.pool_id, vec![root], false);
                    self.log(Level::Info, format!("Pool \"{name}\" created; hashing its files (you can pause this job and resume it later)"));
                    self.submit(Job::kind(pf.pool_id, format!("Create pool \"{name}\": hash all files"), JobKind::Create));
                }
                Err(e) => self.log(Level::Error, format!("Create pool failed: {e:#}")),
            },
            Cmd::Link { pool, root, label } => {
                let title = format!("Link \"{label}\" to \"{}\"", self.pool_name(pool));
                self.submit(Job::kind(pool, title, JobKind::Link { member: Uuid::nil(), root, label }));
            }
            Cmd::Attach { root } => match probe(&root) {
                Some(pf) => {
                    let root = root.canonicalize().unwrap_or(root);
                    self.reg.note_member(&root, &pf);
                    self.reg.save();
                    self.log(Level::Info, format!("Added pool \"{}\" (drive \"{}\")", pf.pool_name, pf.label));
                    self.found.push((root, pf));
                    self.detect();
                }
                None => self.log(Level::Error, format!("{} is not a pool folder (no .bitscanrepair/pool.json)", root.display())),
            },
            Cmd::Forget { pool } => {
                if self.rts.get(&pool).map(|rt| rt.busy.is_some()).unwrap_or(false) {
                    self.log(Level::Error, "A job is running on this pool: pause or stop it first");
                    return;
                }
                self.reg.pools.retain(|p| p.id != pool);
                self.reg.save();
                self.rts.remove(&pool);
                self.jobs.retain(|j| j.pool != pool);
                self.log(Level::Info, "Pool removed from this app (files on the drives are untouched)");
            }
            Cmd::Sync { pool, force, at } => {
                if let Some(rt) = self.rts.get_mut(&pool) {
                    rt.paused = None;
                }
                let title = format!("Sync \"{}\"", self.node_name(pool, &at));
                self.submit(Job { at, ..Job::kind(pool, title, JobKind::Sync { force }) });
            }
            Cmd::Verify { pool, at } => {
                let title = format!("Hash check & repair \"{}\"", self.node_name(pool, &at));
                self.submit(Job { at, ..Job::kind(pool, title, JobKind::Verify) });
            }
            Cmd::Refresh { pool, member, days, at, paths } => {
                let label = self.reg.pools.iter().find(|p| p.id == pool).and_then(|p| p.members.iter().find(|m| m.id == member)).map(|m| m.label.clone()).unwrap_or_default();
                // Which pool: one disk can hold drives of several pools.
                let what = match paths.as_slice() {
                    [] => format!(" ({})", self.node_name(pool, &at)),
                    [one] => format!(" ({}: \"{}\")", self.pool_name(pool), name_of(one)),
                    many => format!(" ({}: {} items)", self.pool_name(pool), many.len()),
                };
                // The job belongs to the folder that holds all the chosen items.
                let at = if paths.is_empty() { at } else { common_folder(&paths) };
                self.submit(Job { at, ..Job::kind(pool, format!("Bit refresh \"{label}\"{what}"), JobKind::Refresh { member, days, paths }) });
            }
            Cmd::Protect { pool, rel } => {
                let what = if rel.is_empty() { "the whole pool folder".to_string() } else { format!("\"{rel}\"") };
                // Pausable: the folder is protected first, then hashed. Resume
                // continues with a scan of that folder (the hashes done are kept).
                let at = rel.clone();
                let job = Job::op(pool, format!("Protect {what}"), move |p, r| p.protect(&rel, r));
                self.submit(Job { at, kind: Some(JobKind::Sync { force: true }), ..job });
            }
            Cmd::RenamePool { pool, name } => self.tree_op(pool, format!("Rename pool to \"{name}\""), move |p, _| {
                p.rename_pool(&name)?;
                Ok(Report::default())
            }),
            Cmd::RenameDrive { pool, member, label } => self.tree_op(pool, format!("Rename drive to \"{label}\""), move |p, _| {
                p.rename_drive(member, &label)?;
                Ok(Report::default())
            }),
            Cmd::Unprotect { pool, rel } => {
                let what = if rel.is_empty() { "the whole pool folder".to_string() } else { format!("\"{rel}\"") };
                self.tree_op(pool, format!("Stop protecting {what}"), move |p, r| {
                    p.unprotect(&rel)?;
                    r.log(Level::Ok, &format!("No longer protecting {what}; its files were not touched"));
                    Ok(Report::default())
                });
            }
            Cmd::LeaveOut { pool, rel } => self.tree_op(pool, format!("Leave out \"{rel}\""), move |p, r| {
                p.leave_out(&rel)?;
                r.log(Level::Ok, &format!("\"{rel}\" is left out of the pool; its files were not touched"));
                Ok(Report::default())
            }),
            Cmd::IncludeAgain { pool, rel } => self.tree_op(pool, format!("Include \"{rel}\" again"), move |p, r| p.include_again(&rel, r)),
            Cmd::Subpool { pool, rel, name } => {
                let title = match &name {
                    Some(n) => format!("Sub-pool \"{n}\""),
                    None => format!("Remove sub-pool \"{rel}\""),
                };
                self.tree_op(pool, title, move |p, _| {
                    match name {
                        Some(n) => p.make_subpool(&rel, &n)?,
                        None => p.remove_subpool(&rel)?,
                    }
                    Ok(Report::default())
                });
            }
            Cmd::Join { pool, rel } => {
                // The pool being joined must not be in use, and stops being watched.
                let inner = self.rts.get(&pool).map(|rt| rt.roots.clone()).unwrap_or_default().iter().find_map(|r| read_pool_file(&bsr::fsutil::rel_to_abs(r, &rel)).ok());
                if let Some(pf) = &inner {
                    if self.rts.get(&pf.pool_id).map(|rt| rt.busy.is_some()).unwrap_or(false) {
                        self.log(Level::Error, format!("A job is running on pool \"{}\": pause or stop it before joining", pf.pool_name));
                        return;
                    }
                }
                let name = inner.as_ref().map(|pf| pf.pool_name.clone()).unwrap_or_else(|| rel.clone());
                let job = Job::op(pool, format!("Join pool \"{name}\""), move |p, r| p.join(&rel, r));
                if let Some(rt) = inner.and_then(|pf| self.rts.get_mut(&pf.pool_id)) {
                    rt.unwatch();
                    rt.pool = None;
                    rt.snap = None;
                    rt.joining = Some(job.id);
                }
                self.submit(job);
            }
            Cmd::Mkdir { pool, dir, name } => self.submit(Job::op(pool, format!("New folder \"{name}\""), move |p, r| p.mkdir(&dir, &name, r))),
            Cmd::Import { pool, srcs, dest } => {
                let what = match srcs.as_slice() {
                    [one] => format!("Add \"{}\"", one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
                    v => format!("Add {} items", v.len()),
                };
                self.submit(Job::op(pool, what, move |p, r| p.import(&srcs, &dest, r)))
            }
            Cmd::Delete { pool, rels } => self.submit(Job::op(pool, format!("Delete {} item(s)", rels.len()), move |p, r| p.delete(&rels, r))),
            Cmd::Move { pool, pairs } => {
                let what = match pairs.as_slice() {
                    [(_, to)] => format!("Move to \"{to}\""),
                    v => format!("Move {} items", v.len()),
                };
                self.submit(Job::op(pool, what, move |p, r| p.move_paths(&pairs, r)))
            }
            Cmd::Copy { pool, rels, dest } => self.submit(Job::op(pool, format!("Copy {} item(s)", rels.len()), move |p, r| p.copy_within(&rels, &dest, r))),
            Cmd::ReopenAll => {
                let all: Vec<(Uuid, Vec<PathBuf>, bool)> = self.rts.iter().map(|(id, rt)| (*id, rt.roots.clone(), rt.busy.is_some())).collect();
                for (id, roots, busy) in all {
                    if busy {
                        self.rts.get_mut(&id).unwrap().reopen_pending = true;
                    } else {
                        self.reopen(id, roots, true);
                    }
                }
            }
            Cmd::RemoveMember { pool, member } => {
                let res = self.idle_pool(pool).and_then(|p| p.remove_member(member));
                match res {
                    Ok(()) => {
                        if let Some(rp) = self.reg.pool_mut(pool) {
                            rp.members.retain(|m| m.id != member);
                        }
                        self.reg.save();
                        if let Some(rt) = self.rts.get_mut(&pool) {
                            rt.snap = None;
                        }
                        self.log(Level::Ok, "Drive removed from the pool (its files were not touched). You can now link a replacement drive.");
                    }
                    Err(e) => self.log(Level::Error, format!("Remove drive failed: {e:#}")),
                }
            }
            Cmd::PauseJob(id) => self.pause_job(id, 1),
            Cmd::StopJob(id) => self.pause_job(id, 2),
            Cmd::ResumeJob(id) => self.resume_job(id, false),
            Cmd::RestartJob(id) => self.resume_job(id, true),
            Cmd::DiscardJob(id) => self.discard_job(id),
            Cmd::ClearFinished => self.jobs.retain(|j| !j.state.finished()),
            Cmd::SetLanes(n) => self.lanes = n.clamp(1, 32),
            #[cfg(feature = "pro")]
            Cmd::Report { pool, path } => {
                if !bsr::edition::is_pro() {
                    self.log(Level::Error, "Integrity reports need BitScanRepair Pro");
                    return;
                }
                let who = bsr::pro::license::current().map(|l| l.name).unwrap_or_default();
                let check = self.rts.get(&pool).and_then(|rt| rt.last_check.clone()).map(|(started, secs, report)| bsr::pro::report::CheckRun { started, secs, report });
                let res = self.idle_pool(pool).and_then(|p| bsr::pro::report::write_html(p, check.as_ref(), &who, &path));
                match res {
                    Ok(()) => self.log(Level::Ok, format!("Integrity report saved: {}", path.display())),
                    Err(e) => self.log(Level::Error, format!("Report failed: {e:#}")),
                }
            }
            Cmd::BinUsage { pool } => self.bin_usage(pool, None),
            Cmd::BinFiles { pool } => {
                let roots = self.rts.get(&pool).map(|rt| rt.roots.clone()).unwrap_or_default();
                let (ev, ctx) = (self.ev.clone(), self.ctx.clone());
                let _ = std::thread::Builder::new().name("bsr-binfiles".into()).spawn(move || {
                    const LIMIT: usize = 20_000;
                    let mut out = Vec::new();
                    let mut more = false;
                    for root in roots {
                        let label = read_pool_file(&root).map(|p| p.label).unwrap_or_else(|_| root.display().to_string());
                        for bin in bsr::fsutil::BINS {
                            let (files, m) = bsr::fsutil::list_bin(&root, bin, LIMIT);
                            more |= m;
                            out.extend(files.into_iter().map(|file| BinEntry { label: label.clone(), bin, file }));
                        }
                    }
                    out.sort_by(|a, b| b.file.at.cmp(&a.file.at).then_with(|| a.file.rel.cmp(&b.file.rel)));
                    let _ = ev.send(Ev::BinFiles(pool, out, more));
                    repaint(&ctx);
                });
            }
            Cmd::EmptyBin { pool, member, bin } => {
                if let Err(e) = self.idle_pool(pool) {
                    self.log(Level::Error, format!("Could not empty the {bin}: {e:#}"));
                    self.bin_usage(pool, None);
                    return;
                }
                self.bin_usage(pool, Some((member, bin)));
            }
            #[cfg(feature = "pro")]
            Cmd::ListVersions { pool } => self.send_versions(pool),
            #[cfg(feature = "pro")]
            Cmd::Restore { pool, version } => {
                if !bsr::edition::is_pro() {
                    self.log(Level::Error, "Version history needs BitScanRepair Pro");
                    return;
                }
                let title = format!("Restore \"{}\"", version.rel);
                self.submit(Job::op(pool, title, move |p, r| bsr::pro::history::restore(p, &version, r)));
            }
            Cmd::Shutdown => {}
        }
    }

    #[cfg(feature = "pro")]
    fn send_versions(&mut self, pool: Uuid) {
        let list = match self.idle_pool(pool) {
            Ok(p) if bsr::edition::is_pro() => bsr::pro::history::list(p),
            Ok(_) => Vec::new(),
            Err(e) => {
                self.log(Level::Warn, format!("Version history: {e:#}"));
                Vec::new()
            }
        };
        self.send(Ev::Versions(pool, list));
    }

    /// Measure the bins of every connected drive in the background, after
    /// first emptying one of them if `empty` says so. Never blocks the worker.
    fn bin_usage(&self, pool: Uuid, empty: Option<(Uuid, &'static str)>) {
        let roots = self.rts.get(&pool).map(|rt| rt.roots.clone()).unwrap_or_default();
        let ev = self.ev.clone();
        let ctx = self.ctx.clone();
        let _ = std::thread::Builder::new().name("bsr-bins".into()).spawn(move || {
            let send = |e: Ev| {
                let _ = ev.send(e);
                repaint(&ctx);
            };
            let mut out = Vec::new();
            for root in roots {
                let Ok(pf) = read_pool_file(&root) else { continue };
                if let Some((_, bin)) = empty.filter(|(m, _)| *m == pf.member_id) {
                    match bsr::fsutil::empty_bin(&root, bin) {
                        Ok((n, b)) => send(Ev::Log(Level::Ok, format!("Emptied the {bin} on \"{}\": {n} files, {} deleted permanently", pf.label, super::app::fmt_size(b)))),
                        Err(e) => send(Ev::Log(Level::Error, format!("Could not empty the {bin} on \"{}\": {e}", pf.label))),
                    }
                }
                out.push(BinInfo {
                    member: pf.member_id,
                    trash: bsr::fsutil::bin_usage(&root, "trash"),
                    quarantine: bsr::fsutil::bin_usage(&root, "quarantine"),
                    label: pf.label,
                    root,
                });
            }
            send(Ev::Bins(pool, out));
        });
    }

    // ---- snapshots for the UI ----------------------------------------------

    fn build_snap(&self, rp: &bsr::registry::RegPool, pool: Option<&Pool>) -> PoolSnap {
        let mut members: Vec<MemberSnap> = rp
            .members
            .iter()
            .map(|m| {
                let live = pool.and_then(|p| p.members.iter().find(|x| x.id == m.id));
                let refresh = pool.and_then(|p| p.members.iter().position(|x| x.id == m.id).map(|i| p.refresh_age(i, "")));
                MemberSnap {
                    refresh,
                    space: live.and_then(|x| bsr::fsutil::free_space(&x.root)),
                    disk: live.and_then(|x| bsr::fsutil::mount_point(&x.root)),
                    id: m.id,
                    label: live.map(|x| x.label.clone()).unwrap_or_else(|| m.label.clone()),
                    root: live.map(|x| x.root.clone()).or_else(|| (!m.last_root.as_os_str().is_empty()).then(|| m.last_root.clone())),
                    connected: live.is_some(),
                    issues: live.map(|x| x.issues.clone()).unwrap_or_default(),
                }
            })
            .collect();
        if let Some(p) = pool {
            for k in &p.known {
                if !members.iter().any(|m| m.id == k.id) {
                    members.push(MemberSnap { id: k.id, label: k.label.clone(), root: None, connected: false, issues: vec![], refresh: None, space: None, disk: None });
                }
            }
        }
        // Each snapshot drive's place among the pool's connected ones.
        let slot: Vec<Option<usize>> = members.iter().map(|m| pool.and_then(|p| p.members.iter().position(|x| x.id == m.id))).collect();
        let no_ages = || vec![0i64; slot.len()].into_boxed_slice();
        let mut entries: Vec<EntrySnap> = match pool {
            Some(p) => p
                .canon
                .values()
                .filter(|e| e.live())
                .map(|e| EntrySnap {
                    protected: true,
                    path: e.p.clone(),
                    name: name_of(&e.p).to_string(),
                    parent: parent_rel(&e.p).to_string(),
                    is_dir: e.k == Kind::Dir,
                    size: if e.k == Kind::Dir { 0 } else { e.sz },
                    files: 0,
                    ages: if e.k == Kind::Dir { no_ages() } else { slot.iter().map(|i| i.map(|i| p.member_age(i, &e.p)).unwrap_or(0)).collect() },
                    mtime: e.mt,
                    copies: p.copies(&e.p),
                    problem: p.problems.get(&e.p).cloned(),
                })
                .collect(),
            None => Vec::new(),
        };
        let layout = pool.map(|p| p.layout.clone()).unwrap_or_default();
        // Other pools' folders inside this one: found by a scan, or known to this app.
        let mut nested: Vec<NestedSnap> = Vec::new();
        if let Some(p) = pool {
            for (rel, n) in &p.nested {
                if !p.layout.joined.contains_key(&n.pool_id) {
                    nested.push(NestedSnap { rel: rel.clone(), name: n.name.clone(), drives: n.drives.join(", ") });
                }
            }
            for other in self.reg.pools.iter().filter(|o| o.id != p.id && !p.layout.joined.contains_key(&o.id)) {
                for om in &other.members {
                    for m in &p.members {
                        let Some(rel) = bsr::fsutil::abs_to_rel(&m.root, &om.last_root).filter(|r| !r.is_empty()) else { continue };
                        if nested.iter().any(|n| n.rel == rel) || p.layout.excluded.iter().any(|x| bsr::fsutil::is_under(&rel, x)) || probe(&om.last_root).map(|pf| pf.pool_id != other.id).unwrap_or(true) {
                            continue;
                        }
                        nested.push(NestedSnap { rel, name: other.name.clone(), drives: m.label.clone() });
                    }
                }
            }
        }
        // Folders the explorer needs to reach protected ones, left-out
        // folders and other pools' folders, though they are not records.
        if pool.is_some() {
            let have: std::collections::HashSet<String> = entries.iter().map(|e| e.path.clone()).collect();
            let mut extra: BTreeSet<String> = BTreeSet::new();
            for k in layout.nodes().into_iter().chain(nested.iter().map(|n| n.rel.clone())) {
                let mut d = k;
                while !d.is_empty() {
                    if !have.contains(&d) {
                        extra.insert(d.clone());
                    }
                    d = parent_rel(&d).to_string();
                }
            }
            for d in extra {
                entries.push(EntrySnap {
                    protected: false,
                    name: name_of(&d).to_string(),
                    parent: parent_rel(&d).to_string(),
                    path: d,
                    is_dir: true,
                    size: 0,
                    files: 0,
                    ages: no_ages(),
                    mtime: 0,
                    copies: 0,
                    problem: None,
                });
            }
            folder_totals(&mut entries);
        }
        let index = sorted_index(&entries);
        PoolSnap {
            id: rp.id,
            name: rp.name.clone(),
            members,
            entries: Arc::new(entries),
            index: Arc::new(index),
            paused: None,
            warnings: pool.map(|p| p.warnings.clone()).unwrap_or_default(),
            problems: pool.map(|p| p.problems.len()).unwrap_or(0),
            busy: false,
            layout: Arc::new(layout),
            nested,
        }
    }

    /// Take the pool's and drives' names into the registry.
    fn sync_names(&mut self, pid: Uuid, (name, labels): (String, Vec<(Uuid, String)>)) {
        let Some(rp) = self.reg.pool_mut(pid) else { return };
        let mut changed = rp.name != name;
        rp.name = name;
        for (id, l) in labels {
            if let Some(m) = rp.members.iter_mut().find(|m| m.id == id).filter(|m| m.label != l) {
                m.label = l;
                changed = true;
            }
        }
        if changed {
            self.reg.save();
        }
    }

    /// Build and keep the snapshot of an open pool that has none yet.
    fn ensure_snap(&mut self, pid: Uuid) {
        let Some(rt) = self.rts.get(&pid) else { return };
        if rt.snap.is_some() || rt.pool.is_none() {
            return;
        }
        let Some(rp) = self.reg.pools.iter().find(|p| p.id == pid).cloned() else { return };
        let s = self.build_snap(&rp, rt.pool.as_ref());
        self.rts.get_mut(&pid).unwrap().snap = Some(s);
    }

    fn publish(&mut self) {
        let mut out = Vec::new();
        for i in 0..self.reg.pools.len() {
            let rp = self.reg.pools[i].clone();
            let cached = self.rts.get(&rp.id).and_then(|rt| rt.snap.clone());
            let mut snap = match cached {
                Some(s) => s,
                None => {
                    let pool = self.rts.get(&rp.id).and_then(|rt| rt.pool.as_ref());
                    let s = self.build_snap(&rp, pool);
                    // Cache only a snapshot of the real pool (not the empty one while a job has it).
                    if let Some(rt) = self.rts.get_mut(&rp.id) {
                        if rt.pool.is_some() {
                            rt.snap = Some(s.clone());
                        }
                    }
                    s
                }
            };
            let rt = self.rts.get(&rp.id);
            // No picture of the pool while a job has it: its drives are still there.
            if let Some(rt) = rt.filter(|rt| rt.busy.is_some() && rt.snap.is_none()) {
                for m in snap.members.iter_mut() {
                    if m.root.as_ref().map(|r| rt.roots.contains(r)).unwrap_or(false) {
                        m.connected = true;
                    }
                }
            }
            snap.paused = rt.and_then(|rt| rt.paused.clone());
            snap.busy = rt.map(|rt| rt.busy.is_some()).unwrap_or(false);
            snap.name = rp.name.clone();
            out.push(snap);
        }
        self.send(Ev::Pools(out));
        let jobs: Vec<JobSnap> = self
            .jobs
            .iter()
            .map(|j| JobSnap {
                id: j.id,
                pool_name: self.pool_name(j.pool),
                title: j.title.clone(),
                state: j.state,
                live: j.live.clone(),
                summary: j.summary.clone(),
                log: j.log.clone(),
                resumable: j.kind.is_some(),
                connected: self.rts.get(&j.pool).map(|rt| rt.pool.is_some() || rt.busy.is_some()).unwrap_or(false),
            })
            .collect();
        self.send(Ev::Jobs(jobs));
    }
}

/// Each folder's size and file count: the protected files in it, in all its
/// subfolders (from the pool's records, so the drives are not read).
fn folder_totals(entries: &mut [EntrySnap]) {
    // Size, files, oldest write time on each drive (0: none known).
    let mut totals: HashMap<String, (u64, u64, Box<[i64]>)> = HashMap::new();
    for e in entries.iter().filter(|e| !e.is_dir) {
        let mut d = e.parent.as_str();
        while !d.is_empty() {
            let t = match totals.get_mut(d) {
                Some(t) => t,
                None => totals.entry(d.to_string()).or_insert_with(|| (0, 0, vec![0; e.ages.len()].into_boxed_slice())),
            };
            t.0 += e.size;
            t.1 += 1;
            for (o, &a) in t.2.iter_mut().zip(e.ages.iter()) {
                if a > 0 && (*o == 0 || a < *o) {
                    *o = a;
                }
            }
            d = parent_rel(d);
        }
    }
    for e in entries.iter_mut().filter(|e| e.is_dir) {
        if let Some((size, files, ages)) = totals.remove(&e.path) {
            e.size = size;
            e.files = files;
            e.ages = ages;
        }
    }
}

/// The deepest folder that holds all of `paths` ("" = the top).
fn common_folder(paths: &[String]) -> String {
    let mut at = parent_rel(&paths[0]).to_string();
    while !at.is_empty() && !paths.iter().all(|p| bsr::fsutil::is_under(parent_rel(p), &at)) {
        at = parent_rel(&at).to_string();
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, is_dir: bool, size: u64) -> EntrySnap {
        EntrySnap { protected: true, path: path.into(), name: name_of(path).into(), parent: parent_rel(path).into(), is_dir, size, files: 0, ages: vec![0, 0].into_boxed_slice(), mtime: 0, copies: 1, problem: None }
    }

    #[test]
    fn folders_add_up_the_files_in_all_their_subfolders() {
        let mut v = vec![entry("a", true, 0), entry("a/b", true, 0), entry("a/x", false, 10), entry("a/b/y", false, 5), entry("a/b/z", false, 1), entry("c", true, 0), entry("top", false, 7)];
        folder_totals(&mut v);
        let get = |p: &str| v.iter().find(|e| e.path == p).map(|e| (e.size, e.files)).unwrap();
        assert_eq!(get("a"), (16, 3));
        assert_eq!(get("a/b"), (6, 2));
        assert_eq!(get("c"), (0, 0));
        assert_eq!(get("top"), (7, 0));
    }

    #[test]
    fn folders_show_their_oldest_file() {
        let mut v = vec![entry("a", true, 0), entry("a/b", true, 0), entry("a/x", false, 1), entry("a/b/y", false, 1), entry("a/b/z", false, 1), entry("c", true, 0)];
        // Drive 0 and drive 1 have their own times.
        for (p, t0, t1) in [("a/x", 300, 100), ("a/b/y", 200, 400), ("a/b/z", 0, 500)] {
            v.iter_mut().find(|e| e.path == p).unwrap().ages = vec![t0, t1].into_boxed_slice();
        }
        folder_totals(&mut v);
        let age = |p: &str| v.iter().find(|e| e.path == p).unwrap().ages.to_vec();
        assert_eq!(age("a"), [200, 100]);
        assert_eq!(age("a/b"), [200, 400]);
        assert_eq!(age("c"), [0, 0]);
    }

    #[test]
    fn the_folder_holding_all_chosen_items() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(common_folder(&v(&["a/b/x", "a/b/y"])), "a/b");
        assert_eq!(common_folder(&v(&["a/b/x", "a/c"])), "a");
        assert_eq!(common_folder(&v(&["a/b"])), "a");
        assert_eq!(common_folder(&v(&["x", "a/b"])), "");
        assert_eq!(common_folder(&v(&["ab/x", "a/y"])), "");
    }
}
