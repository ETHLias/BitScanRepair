//! Hash cache: hashes computed by a scan that has not finished yet.
//!
//! A scan only writes the manifest at its very end. Hashing a big drive can
//! take hours, so every hash is also appended to
//! `.bitscanrepair/hashcache.jsonl` on the drive as soon as it is known. When
//! a scan is paused, stopped, crashes or the drive is unplugged, the next scan
//! reuses these hashes for files whose size and modification time did not
//! change, and continues where the previous one stopped.
//!
//! Each line is `<crc32 of json> <json>`; damaged lines are ignored.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const CACHE_FILE: &str = "hashcache.jsonl";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cached {
    pub p: String,
    pub sz: u64,
    pub mt: i64,
    pub h: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub b: Vec<String>,
}

fn crc(s: &str) -> String {
    format!("{:08x}", crc32fast::hash(s.as_bytes()))
}

fn line(c: &Cached) -> String {
    let json = serde_json::to_string(c).expect("serialize cache entry");
    format!("{} {json}\n", crc(&json))
}

pub fn load(meta_dir: &Path) -> HashMap<String, Cached> {
    let mut out = HashMap::new();
    let Ok(bytes) = fs::read(meta_dir.join(CACHE_FILE)) else { return out };
    for l in String::from_utf8_lossy(&bytes).lines() {
        let Some((c, json)) = l.split_once(' ') else { continue };
        if c != crc(json) {
            continue;
        }
        if let Ok(e) = serde_json::from_str::<Cached>(json) {
            out.insert(e.p.clone(), e);
        }
    }
    out
}

/// Append entries and flush them to the disk.
pub fn append(meta_dir: &Path, items: &[Cached]) -> io::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(meta_dir)?;
    let mut f = OpenOptions::new().create(true).append(true).open(meta_dir.join(CACHE_FILE))?;
    let mut s = String::new();
    for c in items {
        s.push_str(&line(c));
    }
    f.write_all(s.as_bytes())?;
    f.sync_data()
}

/// Replace the cache file with `items` (removes it when empty).
pub fn rewrite<'a>(meta_dir: &Path, items: impl Iterator<Item = &'a Cached>) -> io::Result<()> {
    let path = meta_dir.join(CACHE_FILE);
    let mut s = String::new();
    for c in items {
        s.push_str(&line(c));
    }
    if s.is_empty() {
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let tmp = meta_dir.join("hashcache.jsonl.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(s.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(tmp, path)
}
