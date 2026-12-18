//! Live monitoring of pool folders, with debouncing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::fsutil::{abs_to_rel, is_ignored};

pub struct FsWatch {
    _w: RecommendedWatcher,
}

/// Watch the given folders recursively; `on_path` is called for every changed path.
pub fn watch(roots: &[PathBuf], on_path: impl Fn(PathBuf) + Send + 'static) -> notify::Result<FsWatch> {
    let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            if matches!(ev.kind, EventKind::Access(_)) {
                return;
            }
            for p in ev.paths {
                on_path(p);
            }
        }
    })?;
    for r in roots {
        w.watch(r, RecursiveMode::Recursive)?;
    }
    Ok(FsWatch { _w: w })
}

/// Map an absolute path to a pool path, if it lies in one of the roots and is tracked.
pub fn rel_in(roots: &[PathBuf], abs: &Path) -> Option<String> {
    for r in roots {
        if let Some(rel) = abs_to_rel(r, abs) {
            if rel.is_empty() || is_ignored(&rel) {
                return None;
            }
            return Some(rel);
        }
    }
    None
}

/// Collects changed paths and releases them once things have been quiet.
#[derive(Default)]
pub struct Dirty {
    paths: BTreeSet<String>,
    last: Option<Instant>,
}

impl Dirty {
    pub fn add(&mut self, rel: String) {
        self.paths.insert(rel);
        self.last = Some(Instant::now());
    }
    pub fn add_later(&mut self, rels: impl IntoIterator<Item = String>) {
        for r in rels {
            self.add(r);
        }
    }
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
    pub fn len(&self) -> usize {
        self.paths.len()
    }
    /// The collected paths, if nothing changed for `quiet`.
    pub fn take_if_quiet(&mut self, quiet: Duration) -> Option<Vec<String>> {
        match self.last {
            Some(t) if t.elapsed() >= quiet && !self.paths.is_empty() => {
                self.last = None;
                Some(std::mem::take(&mut self.paths).into_iter().collect())
            }
            _ => None,
        }
    }
}
