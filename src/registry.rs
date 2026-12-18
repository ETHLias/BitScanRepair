//! The app's list of known pools (in the user's config folder) and the
//! detection of pool folders on connected drives.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::fsutil::META_DIR;
use crate::pool::{read_pool_file, PoolFile, POOL_FILE};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegMember {
    pub id: Uuid,
    pub label: String,
    pub last_root: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegPool {
    pub id: Uuid,
    pub name: String,
    pub members: Vec<RegMember>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Registry {
    pub pools: Vec<RegPool>,
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("bitscanrepair")
}

impl Registry {
    pub fn load() -> Registry {
        fs::read_to_string(config_dir().join("registry.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = config_dir();
        let _ = fs::create_dir_all(&dir);
        let tmp = dir.join("registry.json.tmp");
        if fs::write(&tmp, serde_json::to_string_pretty(self).unwrap_or_default()).is_ok() {
            let _ = fs::rename(tmp, dir.join("registry.json"));
        }
    }

    pub fn pool_mut(&mut self, id: Uuid) -> Option<&mut RegPool> {
        self.pools.iter_mut().find(|p| p.id == id)
    }

    /// Record a member folder (found or created). Returns true if anything changed.
    pub fn note_member(&mut self, root: &Path, pf: &PoolFile) -> bool {
        let mut changed = false;
        if self.pool_mut(pf.pool_id).is_none() {
            self.pools.push(RegPool { id: pf.pool_id, name: pf.pool_name.clone(), members: Vec::new() });
            changed = true;
        }
        let p = self.pool_mut(pf.pool_id).unwrap();
        // A renamed pool: the folders found carry its newest name.
        if p.name != pf.pool_name && pf.layout.as_ref().and_then(|l| l.pool_name.as_ref()) == Some(&pf.pool_name) {
            p.name = pf.pool_name.clone();
            changed = true;
        }
        for mr in &pf.members {
            if !p.members.iter().any(|m| m.id == mr.id) {
                p.members.push(RegMember { id: mr.id, label: mr.label.clone(), last_root: PathBuf::new() });
                changed = true;
            }
        }
        match p.members.iter_mut().find(|m| m.id == pf.member_id) {
            Some(m) => {
                if m.last_root != root || m.label != pf.label {
                    m.last_root = root.to_path_buf();
                    m.label = pf.label.clone();
                    changed = true;
                }
            }
            None => {
                p.members.push(RegMember { id: pf.member_id, label: pf.label.clone(), last_root: root.to_path_buf() });
                changed = true;
            }
        }
        changed
    }
}

/// Is `root` a member folder, and of which pool/member?
pub fn probe(root: &Path) -> Option<PoolFile> {
    if !root.join(META_DIR).join(POOL_FILE).is_file() {
        return None;
    }
    read_pool_file(root).ok()
}

/// Places where removable and extra drives usually appear.
fn mount_bases() -> Vec<PathBuf> {
    let mut v = Vec::new();
    #[cfg(windows)]
    {
        for l in b'A'..=b'Z' {
            v.push(PathBuf::from(format!("{}:\\", l as char)));
        }
    }
    #[cfg(not(windows))]
    {
        let user = std::env::var("USER").unwrap_or_default();
        for b in ["/media", "/mnt", "/run/media", "/Volumes"] {
            v.push(PathBuf::from(b));
        }
        if !user.is_empty() {
            v.push(PathBuf::from(format!("/media/{user}")));
            v.push(PathBuf::from(format!("/run/media/{user}")));
        }
    }
    v
}

/// A cheap fingerprint of the mounted drives: changes when a drive is plugged
/// in or removed. The (slower) [`discover`] only needs to run when it changes.
pub fn volume_signature() -> Vec<PathBuf> {
    let mut v = Vec::new();
    for b in mount_bases() {
        #[cfg(windows)]
        {
            if fs::metadata(&b).is_ok() {
                v.push(b);
            }
        }
        #[cfg(not(windows))]
        {
            if let Ok(rd) = fs::read_dir(&b) {
                v.extend(rd.flatten().map(|e| e.path()));
            }
        }
    }
    v.sort();
    v
}

/// Look for pool member folders up to three levels below the mount points.
pub fn discover() -> Vec<(PathBuf, PoolFile)> {
    let mut found = Vec::new();
    fn walk(dir: &Path, depth: usize, found: &mut Vec<(PathBuf, PoolFile)>) {
        if let Some(pf) = probe(dir) {
            found.push((dir.to_path_buf(), pf));
            return;
        }
        if depth == 0 {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten().take(500) {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name.starts_with('$') || name == "System Volume Information" {
                continue;
            }
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                walk(&e.path(), depth - 1, found);
            }
        }
    }
    for b in mount_bases() {
        if b.is_dir() {
            walk(&b, 3, &mut found);
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup_by(|a, b| a.0 == b.0);
    found
}
