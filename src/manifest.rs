//! The manifest ("records"): one per pool member, stored in
//! `.bitscanrepair/manifest.jsonl`, with a checksum on every line and a
//! hash of the whole body in the header ("record of the record").
//!
//! File layout:
//! ```text
//! BSR1 <crc32 of header json> <header json>
//! <crc32 of entry json> <entry json>
//! ...
//! ```
//! The previous version is kept as `manifest.prev.jsonl`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::fsutil::{fsync_dir, now_ns};

pub const MANIFEST_FILE: &str = "manifest.jsonl";
pub const MANIFEST_PREV: &str = "manifest.prev.jsonl";
const MAGIC: &str = "BSR1";
/// Tombstones (records of deletions) are kept this long so that offline
/// drives learn about deletions when they come back.
pub const TOMBSTONE_DAYS: i64 = 180;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    #[serde(rename = "f")]
    File,
    #[serde(rename = "d")]
    Dir,
}

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// One record. Field names are short to keep big manifests small.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative path with '/' separators.
    pub p: String,
    pub k: Kind,
    /// Deleted (tombstone).
    #[serde(default, skip_serializing_if = "is_false")]
    pub del: bool,
    #[serde(default)]
    pub sz: u64,
    /// Modification time (ns) as observed on *this* member.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub mt: i64,
    /// BLAKE3 of the content (hex).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub h: String,
    /// Per-block BLAKE3 hashes (only for files larger than one block).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub b: Vec<String>,
    /// When this version entered the pool (ns). Newest wins when merging.
    pub c: i64,
    /// Last successful hash check on this member (unix seconds).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub v: i64,
    /// Last bit refresh on this member (unix seconds); also set when the app
    /// writes the file to this member (a fresh copy is as good as a refresh).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub r: i64,
    /// When the file was written onto this member, as the file system tells
    /// it (creation time; unix seconds). Read during scans; the starting
    /// point of the bit refresh age of files the app never wrote.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub w: i64,
}

impl Entry {
    pub fn tombstone(p: &str, kind: Kind, c: i64) -> Entry {
        Entry { p: p.to_string(), k: kind, del: true, sz: 0, mt: 0, h: String::new(), b: Vec::new(), c, v: 0, r: 0, w: 0 }
    }
    pub fn dir(p: &str, c: i64) -> Entry {
        Entry { p: p.to_string(), k: Kind::Dir, del: false, sz: 0, mt: 0, h: String::new(), b: Vec::new(), c, v: 0, r: 0, w: 0 }
    }
    pub fn live(&self) -> bool {
        !self.del
    }
    /// Same content (ignores timestamps).
    pub fn same_content(&self, o: &Entry) -> bool {
        self.del == o.del && (self.del || (self.k == o.k && (self.k == Kind::Dir || (self.h == o.h && self.sz == o.sz))))
    }
}

/// Order used when merging records from several members: newest change wins,
/// ties broken deterministically (live before deleted, then by hash).
pub fn newer(a: &Entry, b: &Entry) -> bool {
    (a.c, !a.del, &a.h) > (b.c, !b.del, &b.h)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Header {
    pub pool: Uuid,
    pub member: Uuid,
    pub version: u64,
    pub saved_at: i64,
    pub count: usize,
    /// BLAKE3 of all entry lines joined with '\n'.
    pub body: String,
}

#[derive(Default, Debug)]
pub struct Loaded {
    pub header: Option<Header>,
    pub entries: BTreeMap<String, Entry>,
    /// Human-readable problems found while loading (damaged lines, fallbacks).
    pub issues: Vec<String>,
}

fn crc(s: &str) -> String {
    format!("{:08x}", crc32fast::hash(s.as_bytes()))
}

fn parse(path: &Path) -> std::io::Result<Loaded> {
    let bytes = fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.split('\n');
    let mut out = Loaded::default();

    let first = lines.next().unwrap_or("");
    let header = (|| {
        let rest = first.strip_prefix(MAGIC)?.strip_prefix(' ')?;
        let (c, json) = rest.split_once(' ')?;
        if c != crc(json) {
            return None;
        }
        serde_json::from_str::<Header>(json).ok()
    })();
    if header.is_none() {
        out.issues.push("manifest header is damaged".into());
    }

    let mut body = blake3::Hasher::new();
    let mut first_body = true;
    let mut bad = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if !first_body {
            body.update(b"\n");
        }
        first_body = false;
        body.update(line.as_bytes());
        let parsed = line.split_once(' ').and_then(|(c, json)| {
            if c != crc(json) {
                return None;
            }
            serde_json::from_str::<Entry>(json).ok()
        });
        match parsed {
            Some(e) => {
                out.entries.insert(e.p.clone(), e);
            }
            None => bad += 1,
        }
    }
    if bad > 0 {
        out.issues.push(format!("{bad} damaged record(s) in manifest"));
    }
    if let Some(h) = &header {
        if h.body != body.finalize().to_hex().to_string() && bad == 0 {
            out.issues.push("manifest body hash mismatch".into());
        }
        if h.count != out.entries.len() + bad {
            out.issues.push(format!("manifest has {} records, header says {}", out.entries.len() + bad, h.count));
        }
    }
    out.header = header;
    Ok(out)
}

/// Load a member's manifest, falling back to the previous version if the
/// current one is unreadable. A missing manifest yields an empty one.
pub fn load(meta_dir: &Path) -> Loaded {
    let main = meta_dir.join(MANIFEST_FILE);
    let prev = meta_dir.join(MANIFEST_PREV);
    match parse(&main) {
        Ok(l) if l.header.is_some() => l,
        Ok(mut l) => {
            // Header damaged: prefer the previous version if it is intact.
            if let Ok(mut p) = parse(&prev) {
                if p.header.is_some() {
                    p.issues.push("current manifest damaged; using previous version".into());
                    return p;
                }
            }
            l.issues.push("no intact manifest header; using readable records".into());
            l
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match parse(&prev) {
            Ok(mut p) => {
                p.issues.push("manifest missing; using previous version".into());
                p
            }
            Err(_) => Loaded::default(),
        },
        Err(e) => {
            let mut l = parse(&prev).unwrap_or_default();
            l.issues.push(format!("cannot read manifest ({e}); using previous version"));
            l
        }
    }
}

/// Atomically write a manifest (temp file, fsync, rotate, rename, fsync dir).
pub fn save(meta_dir: &Path, pool: Uuid, member: Uuid, version: u64, entries: &BTreeMap<String, Entry>) -> std::io::Result<()> {
    let cutoff = now_ns() - TOMBSTONE_DAYS * 86_400 * 1_000_000_000;
    let mut body = String::new();
    let mut count = 0;
    for e in entries.values() {
        if e.del && e.c < cutoff {
            continue;
        }
        let json = serde_json::to_string(e).expect("serialize entry");
        if count > 0 {
            body.push('\n');
        }
        body.push_str(&crc(&json));
        body.push(' ');
        body.push_str(&json);
        count += 1;
    }
    let header = Header {
        pool,
        member,
        version,
        saved_at: now_ns(),
        count,
        body: blake3::hash(body.as_bytes()).to_hex().to_string(),
    };
    let hjson = serde_json::to_string(&header).expect("serialize header");

    fs::create_dir_all(meta_dir)?;
    let main = meta_dir.join(MANIFEST_FILE);
    let prev = meta_dir.join(MANIFEST_PREV);
    let tmp = meta_dir.join("manifest.jsonl.tmp");
    {
        let mut f = File::create(&tmp)?;
        writeln!(f, "{MAGIC} {} {hjson}", crc(&hjson))?;
        f.write_all(body.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    if main.exists() {
        fs::rename(&main, &prev)?;
    }
    fs::rename(&tmp, &main)?;
    fsync_dir(meta_dir);
    Ok(())
}
