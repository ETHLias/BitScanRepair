//! The layout of a pool: which folders it protects, its sub-pools, the
//! folders left out, and the pools joined into it.
//!
//! A pool's folder (on each drive) is the top of a tree. Folders are added to
//! the tree one by one ("protect"), or the whole folder at once (the folder
//! "" is added). A sub-pool is a named folder inside the pool: it is a place in
//! the tree that jobs can focus on, not a second owner. Every protected file
//! belongs to the nearest pool above it, and there is only ever one set of
//! records (at the top), so nothing is synced or repaired twice.
//!
//! The layout is stored in `pool.json` on every drive; the newest copy wins
//! when drives disagree (one was offline while the layout changed).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::fsutil::{is_ignored, is_under, now_ns, parent_rel};

/// A folder added to the pool.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Added {
    /// When it was added (ns).
    #[serde(default)]
    pub since: i64,
    /// Drives that have been synced on this folder since it was added. On a
    /// drive not listed here, files that differ from the pool's version are
    /// kept as conflict copies instead of replacing it (as when linking).
    #[serde(default)]
    pub seen: BTreeSet<Uuid>,
}

/// Another pool joined into this one: its drives' folders at `rel` are taken
/// over (records, hashes, trash) when they are connected.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Joined {
    pub rel: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Layout {
    /// Last change (ns); the newest layout wins.
    #[serde(default)]
    pub rev: i64,
    /// Protected folders ("" = the whole pool folder). An entry may lie inside
    /// another one only while some drive has not yet been synced on it.
    #[serde(default)]
    pub added: BTreeMap<String, Added>,
    /// Sub-pools: folder → name.
    #[serde(default)]
    pub subpools: BTreeMap<String, String>,
    /// Folders inside protected ones that are left out.
    #[serde(default)]
    pub excluded: BTreeSet<String>,
    /// Pools joined into this one, by their id.
    #[serde(default)]
    pub joined: BTreeMap<Uuid, Joined>,
    /// The pool's name, once renamed (carried to drives that were offline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_name: Option<String>,
    /// Drive names, once renamed: drive id → name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<Uuid, String>,
}

impl Layout {
    /// The layout of a pool from before layouts existed: the whole folder,
    /// synced on every drive.
    pub fn whole(members: impl IntoIterator<Item = Uuid>) -> Layout {
        let mut l = Layout::default();
        l.added.insert(String::new(), Added { since: 0, seen: members.into_iter().collect() });
        l
    }

    pub fn touch(&mut self) {
        self.rev = now_ns().max(self.rev + 1);
    }

    /// Is `p` protected by the pool?
    pub fn covered(&self, p: &str) -> bool {
        !is_ignored(p) && self.added.keys().any(|a| is_under(p, a)) && !self.excluded.iter().any(|x| is_under(p, x))
    }

    /// Is `p` a folder on the way to protected folders (or sub-pools), without
    /// being protected itself? Such folders are walked through, but neither
    /// their files nor the folders themselves are tracked.
    pub fn structural(&self, p: &str) -> bool {
        !self.covered(p) && !self.excluded.iter().any(|x| is_under(p, x)) && self.added.keys().chain(self.subpools.keys()).any(|a| is_under(a, p) && a != p)
    }

    /// The protected folders that are not inside another one.
    pub fn tops(&self) -> Vec<String> {
        let keys: Vec<&String> = self.added.keys().collect();
        keys.iter().filter(|a| !keys.iter().any(|b| *b != **a && is_under(a, b))).map(|a| a.to_string()).collect()
    }

    /// The added folder that decides whether drive `m` has seen path `p`:
    /// the deepest one covering it.
    fn deepest(&self, p: &str) -> Option<&Added> {
        self.added.iter().filter(|(a, _)| is_under(p, a)).max_by_key(|(a, _)| a.len()).map(|(_, v)| v)
    }

    /// Drive `m` has been synced on the folder protecting `p`.
    pub fn seen(&self, p: &str, m: Uuid) -> bool {
        self.deepest(p).map(|a| a.seen.contains(&m)).unwrap_or(true)
    }

    /// The folders to scan for the pool paths `p` (a job on part of the pool):
    /// `p` itself when protected, else the protected folders inside it.
    pub fn expand(&self, p: &str) -> Vec<String> {
        if self.covered(p) {
            return vec![p.to_string()];
        }
        if self.excluded.iter().any(|x| is_under(p, x)) {
            return Vec::new();
        }
        self.tops().into_iter().filter(|a| is_under(a, p) && self.covered(a)).collect()
    }

    /// The sub-pool (folder) a path belongs to: the nearest one above it, or
    /// None for the top pool.
    pub fn owner(&self, p: &str) -> Option<&str> {
        self.subpools.keys().filter(|s| is_under(p, s)).max_by_key(|s| s.len()).map(|s| s.as_str())
    }

    /// Mark drives as synced on every added folder inside one of `prefixes`
    /// (which were scanned completely). Each drive comes with the folders it
    /// could not sync (another pool's folder, or missing there): an added
    /// folder overlapping one of them is not marked for that drive.
    /// Returns true if anything changed.
    pub fn mark_seen(&mut self, prefixes: &[String], ms: &[(Uuid, Vec<String>)]) -> bool {
        let mut changed = false;
        for (a, v) in self.added.iter_mut() {
            if prefixes.iter().any(|pre| is_under(a, pre)) {
                for (m, bad) in ms {
                    if !bad.iter().any(|b| is_under(b, a) || is_under(a, b)) {
                        changed |= v.seen.insert(*m);
                    }
                }
            }
        }
        changed | self.prune()
    }

    /// Drop added folders inside another added folder once they make no
    /// difference any more (every drive that saw the outer one saw them too).
    fn prune(&mut self) -> bool {
        let keys: Vec<String> = self.added.keys().cloned().collect();
        let mut drop = Vec::new();
        for k in &keys {
            let mut d = parent_rel(k).to_string();
            let outer = loop {
                if let Some(o) = self.added.get(&d).filter(|_| d != *k) {
                    break Some(o);
                }
                if d.is_empty() {
                    break None;
                }
                d = parent_rel(&d).to_string();
            };
            if let Some(o) = outer {
                if self.added[k].seen.is_superset(&o.seen) {
                    drop.push(k.clone());
                }
            }
        }
        for k in &drop {
            self.added.remove(k);
        }
        !drop.is_empty()
    }

    /// Rename every layout path at or below `from` to lie below `to`.
    pub fn rename(&mut self, from: &str, to: &str) -> bool {
        let map = |p: &str| -> Option<String> { is_under(p, from).then(|| format!("{to}{}", &p[from.len()..])) };
        let mut changed = false;
        let added: Vec<(String, Added)> = std::mem::take(&mut self.added).into_iter().collect();
        for (k, v) in added {
            let nk = map(&k).unwrap_or(k.clone());
            changed |= nk != k;
            self.added.insert(nk, v);
        }
        let subs: Vec<(String, String)> = std::mem::take(&mut self.subpools).into_iter().collect();
        for (k, v) in subs {
            let nk = map(&k).unwrap_or(k.clone());
            changed |= nk != k;
            self.subpools.insert(nk, v);
        }
        let ex: Vec<String> = std::mem::take(&mut self.excluded).into_iter().collect();
        for k in ex {
            let nk = map(&k).unwrap_or(k.clone());
            changed |= nk != k;
            self.excluded.insert(nk);
        }
        for j in self.joined.values_mut() {
            if let Some(n) = map(&j.rel) {
                changed |= n != j.rel;
                j.rel = n;
            }
        }
        changed
    }

    /// Merge the copies found on several drives: the newest wins; for the
    /// folders it keeps, which drives were synced on them is combined.
    pub fn merge<'a>(copies: impl IntoIterator<Item = &'a Layout>) -> Option<Layout> {
        let copies: Vec<&Layout> = copies.into_iter().collect();
        let best = copies.iter().max_by_key(|l| l.rev)?;
        let mut out = (*best).clone();
        for c in &copies {
            for (k, v) in out.added.iter_mut() {
                if let Some(o) = c.added.get(k).filter(|o| o.since == v.since) {
                    v.seen.extend(o.seen.iter().copied());
                }
            }
        }
        Some(out)
    }

    /// Every folder named by the layout (protected, sub-pool or left out).
    pub fn nodes(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = BTreeSet::new();
        for k in self.added.keys().chain(self.subpools.keys()).chain(self.excluded.iter()) {
            out.insert(k.clone());
        }
        out
    }
}
