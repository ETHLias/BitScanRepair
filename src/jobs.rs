//! Job records and job logs, stored on the pool's drives in
//! `.bitscanrepair/jobs/<job id>.json` and `<job id>.log`.
//!
//! A record says what a job was doing and how far it got, so a job that was
//! paused, or interrupted by an unplugged drive or a crash, can be resumed
//! the next time the drive is connected (only when the user asks for it).

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::fsutil::{now_secs, META_DIR};
use crate::pool::Level;

pub const JOBS_DIR: &str = "jobs";
/// Finished job records and logs are kept this long.
pub const KEEP_DAYS: i64 = 60;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    /// First scan of a new pool (hashes every file).
    Create,
    /// Link a new drive (hash, compare, copy).
    Link { member: Uuid, root: PathBuf, label: String },
    /// Scan all drives and mirror changes.
    Sync { force: bool },
    /// Hash check & repair.
    Verify,
    /// Bit refresh of one drive; `paths`: only these files and folders
    /// (none: the job's folder).
    Refresh {
        member: Uuid,
        days: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
    },
}

impl JobKind {
    /// Jobs that scan the whole pool; any of them completes another.
    pub fn is_scan(&self) -> bool {
        matches!(self, JobKind::Create | JobKind::Link { .. } | JobKind::Sync { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Queued,
    Running,
    /// Stopped by the user with Pause: can be resumed.
    Paused,
    /// Stopped by a crash, an unplugged drive or app exit: can be resumed.
    Interrupted,
    Done,
    Failed,
    /// Stopped by the user with Stop.
    Stopped,
}

impl JobState {
    pub fn resumable(self) -> bool {
        matches!(self, JobState::Paused | JobState::Interrupted)
    }
    pub fn finished(self) -> bool {
        matches!(self, JobState::Done | JobState::Failed | JobState::Stopped)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: Uuid,
    pub pool: Uuid,
    pub kind: JobKind,
    pub title: String,
    pub state: JobState,
    /// When the job was created (unix seconds).
    pub created: i64,
    /// Start of the current run of work (unix seconds). A resumed hash check
    /// skips files verified since then; a restart sets it to now.
    pub since: i64,
    pub updated: i64,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub done: u64,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub summary: String,
    /// The folder (sub-pool) the job is focused on; "" = the whole pool.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub at: String,
}

fn dir(root: &Path) -> PathBuf {
    root.join(META_DIR).join(JOBS_DIR)
}

pub fn log_path(root: &Path, id: Uuid) -> PathBuf {
    dir(root).join(format!("{id}.log"))
}

pub fn save_record(root: &Path, rec: &JobRecord) -> std::io::Result<()> {
    let d = dir(root);
    fs::create_dir_all(&d)?;
    let tmp = d.join(format!("{}.json.tmp", rec.id));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(serde_json::to_string_pretty(rec).unwrap_or_default().as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(tmp, d.join(format!("{}.json", rec.id)))
}

pub fn remove_record(root: &Path, id: Uuid) {
    let _ = fs::remove_file(dir(root).join(format!("{id}.json")));
}

/// All job records on a drive; old finished ones (and their logs) are deleted.
pub fn load_records(root: &Path) -> Vec<JobRecord> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir(root)) else { return out };
    let cutoff = now_secs() - KEEP_DAYS * 86_400;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(rec) = fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str::<JobRecord>(&s).ok()) else { continue };
        if rec.updated < cutoff && !rec.state.resumable() {
            let _ = fs::remove_file(&p);
            let _ = fs::remove_file(log_path(root, rec.id));
            continue;
        }
        out.push(rec);
    }
    out
}

/// A job's log, written to every drive of the pool.
pub struct JobLog {
    files: Mutex<(Vec<BufWriter<File>>, Instant)>,
}

impl JobLog {
    pub fn open(roots: &[PathBuf], id: Uuid) -> JobLog {
        let files = roots
            .iter()
            .filter_map(|r| {
                fs::create_dir_all(dir(r)).ok()?;
                OpenOptions::new().create(true).append(true).open(log_path(r, id)).ok().map(BufWriter::new)
            })
            .collect();
        JobLog { files: Mutex::new((files, Instant::now())) }
    }

    pub fn line(&self, level: Option<Level>, msg: &str) {
        let tag = match level {
            None => "   ",
            Some(Level::Info) => "INF",
            Some(Level::Ok) => "OK ",
            Some(Level::Warn) => "WRN",
            Some(Level::Error) => "ERR",
        };
        let t = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let text = format!("{t} {tag} {msg}\n");
        let mut g = self.files.lock().unwrap();
        for f in g.0.iter_mut() {
            let _ = f.write_all(text.as_bytes());
        }
        // Flush at least every second so the log viewer and the drive stay current.
        if level.is_some() || g.1.elapsed() > Duration::from_secs(1) {
            for f in g.0.iter_mut() {
                let _ = f.flush();
            }
            g.1 = Instant::now();
        }
    }

    pub fn flush(&self) {
        let mut g = self.files.lock().unwrap();
        for f in g.0.iter_mut() {
            let _ = f.flush();
        }
    }
}

impl Drop for JobLog {
    fn drop(&mut self) {
        self.flush();
    }
}
