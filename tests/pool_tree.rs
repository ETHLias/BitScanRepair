//! The pool tree: protecting chosen folders, sub-pools, leaving folders out,
//! pools inside pools and joining them. Every test checks that no file is
//! lost, overwritten or deleted where it should not be.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bsr::fsutil::META_DIR;
use bsr::pool::{read_pool_file, write_pool_file, InsidePool, Level, NullReporter, Opts, Pool, Reporter, Scope};

struct Tmp(PathBuf);
impl Tmp {
    fn new(name: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("bsr-tree-{name}-{}", uuid::Uuid::new_v4()));
        for d in ["A", "B", "C"] {
            fs::create_dir_all(p.join(d)).unwrap();
        }
        Tmp(p.canonicalize().unwrap())
    }
    fn a(&self) -> PathBuf {
        self.0.join("A")
    }
    fn b(&self) -> PathBuf {
        self.0.join("B")
    }
    fn c(&self) -> PathBuf {
        self.0.join("C")
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Rec(Mutex<Vec<(Level, String)>>);
impl Reporter for Rec {
    fn log(&self, level: Level, msg: &str) {
        self.0.lock().unwrap().push((level, msg.to_string()));
    }
}
impl Rec {
    fn has(&self, level: Level, part: &str) -> bool {
        self.0.lock().unwrap().iter().any(|(l, m)| *l == level && m.contains(part))
    }
    fn dump(&self) -> String {
        self.0.lock().unwrap().iter().map(|(l, m)| format!("{l:?}: {m}")).collect::<Vec<_>>().join("\n")
    }
}

fn write(p: &Path, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn read(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// Every file below `dir`, as relative paths, without BitScanRepair's data.
fn files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_entry(|e| e.file_name() != META_DIR)
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/"))
        .collect();
    v.sort();
    v
}

/// Files in a drive's trash (any session).
fn trashed(root: &Path) -> Vec<String> {
    let t = root.join(META_DIR).join("trash");
    let mut v = Vec::new();
    for s in fs::read_dir(&t).into_iter().flatten().flatten() {
        v.extend(files(&s.path()));
    }
    v.sort();
    v
}

fn conflicts(dir: &Path) -> Vec<String> {
    files(dir).into_iter().filter(|f| f.contains("(conflict")).collect()
}

/// A pool that protects only the folders given, on drives A and B.
fn chosen_pool(t: &Tmp, folders: &[&str]) -> Pool {
    Pool::init(&t.a(), "Drive", "A", false).unwrap();
    let mut pool = Pool::open(&[t.a()]).unwrap();
    for f in folders {
        pool.protect(f, &NullReporter).unwrap();
    }
    pool.link(&t.b(), "B", &NullReporter).unwrap();
    pool
}

// ---------------------------------------------------------------------------

#[test]
fn only_protected_folders_are_scanned_and_mirrored() {
    let t = Tmp::new("chosen");
    write(&t.a().join("Photos/2023/a.jpg"), b"a");
    write(&t.a().join("Photos/2024/b.jpg"), b"b");
    write(&t.a().join("Photos/cover.jpg"), b"cover");
    write(&t.a().join("Music/song.mp3"), b"song");
    write(&t.a().join("top.txt"), b"top");
    let pool = chosen_pool(&t, &["Photos/2023", "Photos/2024"]);
    assert_eq!(files(&t.b()), vec!["Photos/2023/a.jpg", "Photos/2024/b.jpg"]);
    // Nothing outside the protected folders is in the records.
    assert!(pool.canon.keys().all(|k| k.starts_with("Photos/2023") || k.starts_with("Photos/2024")), "{:?}", pool.canon.keys().collect::<Vec<_>>());
    assert_eq!(pool.copies("Photos/2023/a.jpg"), 2);
    // The unprotected files are untouched on A.
    assert_eq!(read(&t.a().join("Music/song.mp3")), b"song");
    assert_eq!(read(&t.a().join("Photos/cover.jpg")), b"cover");
    assert!(trashed(&t.a()).is_empty() && trashed(&t.b()).is_empty());
}

#[test]
fn changes_outside_protected_folders_are_ignored() {
    let t = Tmp::new("outside");
    write(&t.a().join("Photos/2023/a.jpg"), b"a");
    write(&t.a().join("Music/song.mp3"), b"song");
    let mut pool = chosen_pool(&t, &["Photos/2023"]);
    // Deleting and changing unprotected things, and an auto-sync naming them.
    fs::remove_file(t.a().join("Music/song.mp3")).unwrap();
    write(&t.a().join("Music/new.mp3"), b"new");
    write(&t.b().join("Elsewhere/x.txt"), b"x");
    let r = pool.reconcile(&Scope::Paths(vec!["Music/new.mp3".into(), "Elsewhere/x.txt".into(), "Music".into()]), &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted, r.hashed), (0, 0, 0), "{}", r.summary());
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted), (0, 0), "{}", r.summary());
    assert!(!t.b().join("Music").exists());
    assert!(!t.a().join("Elsewhere").exists());
}

#[test]
fn whole_folder_and_folders_added_later_are_hashed_once() {
    let t = Tmp::new("later");
    write(&t.a().join("Photos/a.jpg"), b"a");
    write(&t.a().join("Music/song.mp3"), b"song");
    let mut pool = chosen_pool(&t, &["Photos"]);
    assert!(!t.b().join("Music").exists());
    let r = pool.protect("Music", &NullReporter).unwrap();
    assert_eq!(r.hashed, 1, "only the new folder is hashed: {}", r.summary());
    assert_eq!(read(&t.b().join("Music/song.mp3")), b"song");
    // Protecting a folder inside a protected one is refused (it already is).
    let e = pool.protect("Music", &NullReporter).unwrap_err();
    assert!(e.to_string().contains("already protected"), "{e}");
    // The whole folder: only what was not protected yet is hashed.
    write(&t.a().join("top.txt"), b"top");
    let r = pool.protect("", &NullReporter).unwrap();
    assert_eq!(r.hashed, 1, "{}", r.summary());
    assert_eq!(read(&t.b().join("top.txt")), b"top");
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(r.summary(), "nothing to do");
    assert_eq!(pool.layout.tops(), vec![String::new()], "inner folders are folded into the whole folder");
}

#[test]
fn stop_protecting_keeps_every_file_on_every_drive() {
    let t = Tmp::new("unprotect");
    write(&t.a().join("Photos/a.jpg"), b"a");
    write(&t.a().join("Docs/d.txt"), b"d");
    let mut pool = chosen_pool(&t, &["Photos", "Docs"]);
    pool.unprotect("Photos").unwrap();
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted), (0, 0), "{}", r.summary());
    assert_eq!(read(&t.a().join("Photos/a.jpg")), b"a");
    assert_eq!(read(&t.b().join("Photos/a.jpg")), b"a");
    assert!(!pool.canon.contains_key("Photos/a.jpg"));
    // While unprotected, it changes on A only; protecting it again keeps both versions.
    write(&t.a().join("Photos/a.jpg"), b"a2 changed on A");
    let r = pool.protect("Photos", &NullReporter).unwrap();
    assert_eq!(r.deleted, 0, "{}", r.summary());
    let mut all: Vec<Vec<u8>> = files(&t.b()).iter().filter(|f| f.starts_with("Photos/")).map(|f| read(&t.b().join(f))).collect();
    all.sort();
    assert_eq!(all, vec![b"a".to_vec(), b"a2 changed on A".to_vec()], "both versions are kept");
    // Only an added folder can be removed; a part of one is left out instead.
    let e = pool.unprotect("Docs/sub").unwrap_err();
    assert!(e.to_string().contains("not protected") || e.to_string().contains("part of"), "{e}");
}

#[test]
fn folder_added_while_a_drive_was_away_never_overwrites_it() {
    let t = Tmp::new("away");
    write(&t.a().join("Photos/a.jpg"), b"a");
    write(&t.a().join("Music/song.mp3"), b"song on A");
    let pool = chosen_pool(&t, &["Photos"]);
    drop(pool);
    // B has its own, different Music folder (it was never protected).
    write(&t.b().join("Music/song.mp3"), b"song on B, different");
    write(&t.b().join("Music/only_b.mp3"), b"b only");
    // Music is protected while B is not connected.
    let mut pool = Pool::open(&[t.a()]).unwrap();
    pool.protect("Music", &NullReporter).unwrap();
    drop(pool);
    // B comes back.
    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(r.deleted, 0, "{}", r.summary());
    assert_eq!(read(&t.a().join("Music/song.mp3")), b"song on A");
    assert_eq!(read(&t.b().join("Music/song.mp3")), b"song on A");
    assert_eq!(read(&t.a().join("Music/only_b.mp3")), b"b only");
    let c = conflicts(&t.b());
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(read(&t.b().join(&c[0])), b"song on B, different");
    assert!(trashed(&t.a()).is_empty() && trashed(&t.b()).is_empty());
    // Now B is synced on Music: normal mirroring from here on.
    write(&t.b().join("Music/only_b.mp3"), b"edited on B");
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(read(&t.a().join("Music/only_b.mp3")), b"edited on B");
}

#[test]
fn folder_removed_while_a_drive_was_away_is_not_deleted_there() {
    let t = Tmp::new("removed-away");
    write(&t.a().join("Photos/a.jpg"), b"a");
    write(&t.a().join("Docs/d.txt"), b"d");
    drop(chosen_pool(&t, &["Photos", "Docs"]));
    let mut pool = Pool::open(&[t.a()]).unwrap();
    pool.unprotect("Docs").unwrap();
    drop(pool);
    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    assert!(!pool.layout.added.contains_key("Docs"), "the newest layout wins");
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted), (0, 0), "{}", r.summary());
    assert_eq!(read(&t.b().join("Docs/d.txt")), b"d");
    assert_eq!(read_pool_file(&t.b()).unwrap().layout.unwrap(), pool.layout, "B got the new layout");
}

#[test]
fn leaving_a_folder_out_keeps_its_files() {
    let t = Tmp::new("leaveout");
    write(&t.a().join("Photos/keep/a.jpg"), b"a");
    write(&t.a().join("Photos/raw/r.dng"), b"r");
    let mut pool = chosen_pool(&t, &[""]);
    pool.leave_out("Photos/raw").unwrap();
    write(&t.a().join("Photos/raw/r2.dng"), b"r2");
    fs::remove_file(t.a().join("Photos/raw/r.dng")).unwrap();
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted), (0, 0), "{}", r.summary());
    assert_eq!(read(&t.b().join("Photos/raw/r.dng")), b"r", "left-out files on B are not deleted");
    assert!(!t.b().join("Photos/raw/r2.dng").exists());
    // New items cannot be put into a left-out folder from the app.
    assert!(pool.mkdir("Photos/raw", "x", &NullReporter).is_err());
    // Taking it back: both drives' versions are kept, nothing replaced.
    let r = pool.include_again("Photos/raw", &NullReporter).unwrap();
    assert_eq!(r.deleted, 0, "{}", r.summary());
    assert_eq!(read(&t.a().join("Photos/raw/r.dng")), b"r");
    assert_eq!(read(&t.b().join("Photos/raw/r2.dng")), b"r2");
}

#[test]
fn explorer_cannot_put_files_where_they_would_not_be_protected() {
    let t = Tmp::new("explorer");
    write(&t.a().join("Photos/a.jpg"), b"a");
    write(&t.a().join("Music/song.mp3"), b"s");
    let ext = t.c().join("ext.txt");
    write(&ext, b"ext");
    let mut pool = chosen_pool(&t, &["Photos"]);
    assert!(pool.mkdir("", "New", &NullReporter).is_err());
    assert!(pool.import(std::slice::from_ref(&ext), "", &NullReporter).is_err());
    assert!(pool.delete(&["Music".into()], &NullReporter).is_err());
    assert!(pool.move_paths(&[("Photos/a.jpg".into(), "a.jpg".into())], &NullReporter).is_err());
    assert!(pool.move_paths(&[("Music".into(), "Photos/Music".into())], &NullReporter).is_err());
    assert_eq!(read(&t.a().join("Music/song.mp3")), b"s");
    assert_eq!(read(&t.a().join("Photos/a.jpg")), b"a");
    // Inside the protected folder everything works.
    pool.import(std::slice::from_ref(&ext), "Photos", &NullReporter).unwrap();
    assert_eq!(read(&t.b().join("Photos/ext.txt")), b"ext");
}

#[test]
fn renaming_a_protected_folder_in_the_app_carries_its_protection() {
    let t = Tmp::new("rename");
    write(&t.a().join("Photos/2023/a.jpg"), b"a");
    let mut pool = chosen_pool(&t, &["Photos/2023"]);
    pool.make_subpool("Photos/2023", "Year 2023").unwrap();
    pool.move_paths(&[("Photos/2023".into(), "Photos/2023 Trip".into())], &NullReporter).unwrap();
    assert!(pool.layout.added.contains_key("Photos/2023 Trip"));
    assert_eq!(pool.layout.subpools.get("Photos/2023 Trip").map(String::as_str), Some("Year 2023"));
    assert_eq!(files(&t.b()), vec!["Photos/2023 Trip/a.jpg"]);
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(r.summary(), "nothing to do");
}

#[test]
fn protected_folder_renamed_outside_the_app_is_not_deleted_elsewhere() {
    let t = Tmp::new("renamed-outside");
    write(&t.a().join("Photos/2023/a.jpg"), b"a");
    let mut pool = chosen_pool(&t, &["Photos/2023"]);
    fs::rename(t.a().join("Photos/2023"), t.a().join("Photos/2023x")).unwrap();
    let rec = Rec::default();
    let r = pool.reconcile(&Scope::All, &Opts::default(), &rec).unwrap();
    assert_eq!(r.deleted, 0, "{}", r.summary());
    assert_eq!(read(&t.b().join("Photos/2023/a.jpg")), b"a", "B keeps it");
    assert_eq!(read(&t.a().join("Photos/2023/a.jpg")), b"a", "A gets it back");
    assert!(rec.has(Level::Warn, "missing on"), "{}", rec.dump());
    // On every drive at once (single drive, or all renamed): nothing happens.
    fs::rename(t.a().join("Photos/2023"), t.a().join("Photos/2023y")).unwrap();
    fs::rename(t.b().join("Photos/2023"), t.b().join("Photos/2023y")).unwrap();
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted, r.errors), (0, 0, 0), "{}", r.summary());
    assert!(trashed(&t.a()).is_empty() && trashed(&t.b()).is_empty());
}

#[test]
fn deleting_a_protected_folder_in_the_app_removes_it_from_the_pool() {
    let t = Tmp::new("delete-top");
    write(&t.a().join("Photos/a.jpg"), b"a");
    write(&t.a().join("Docs/d.txt"), b"d");
    let mut pool = chosen_pool(&t, &["Photos", "Docs"]);
    pool.delete(&["Photos".into()], &NullReporter).unwrap();
    assert!(!t.a().join("Photos").exists() && !t.b().join("Photos").exists());
    assert!(!pool.layout.added.contains_key("Photos"));
    assert_eq!(trashed(&t.a()), vec!["Photos/a.jpg"]);
    let r = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted, r.errors), (0, 0, 0), "{}", r.summary());
}

#[test]
fn subpool_jobs_cover_only_their_folder() {
    let t = Tmp::new("subpool");
    write(&t.a().join("Photos/2023/a.jpg"), b"a");
    write(&t.a().join("Photos/2024/b.jpg"), b"b");
    write(&t.a().join("Docs/d.txt"), b"d");
    let mut pool = chosen_pool(&t, &["Photos/2023", "Photos/2024", "Docs"]);
    pool.make_subpool("Photos", "Photos").unwrap();
    assert_eq!(pool.layout.owner("Photos/2023/a.jpg"), Some("Photos"));
    assert_eq!(pool.layout.owner("Docs/d.txt"), None);
    write(&t.a().join("Photos/2023/new.jpg"), b"n");
    write(&t.a().join("Docs/new.txt"), b"n");
    // "Photos" is not protected itself, but a job on it covers 2023 and 2024.
    let r = pool.reconcile(&Pool::scope_at("Photos"), &Opts::default(), &NullReporter).unwrap();
    assert_eq!(r.copied, 1, "{}", r.summary());
    assert!(t.b().join("Photos/2023/new.jpg").exists());
    assert!(!t.b().join("Docs/new.txt").exists(), "outside the sub-pool");
    let r = pool.verify_at(0, "Photos", &NullReporter).unwrap();
    assert_eq!(r.verified, 3, "{}", r.summary());
    // Removing the sub-pool keeps its files protected.
    pool.remove_subpool("Photos").unwrap();
    assert!(pool.layout.covered("Photos/2023/a.jpg"));
}

// ---------------------------------------------------------------------------
// Pools inside pools
// ---------------------------------------------------------------------------

#[test]
fn creating_a_pool_inside_a_pool_is_refused() {
    let t = Tmp::new("inside");
    write(&t.a().join("Photos/a.jpg"), b"a");
    Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    let e = Pool::init(&t.a().join("Photos"), "Photos", "A", true).unwrap_err();
    assert!(e.downcast_ref::<InsidePool>().is_some(), "{e}");
    assert!(!t.a().join("Photos").join(META_DIR).exists());
    // Linking a drive folder inside a pool is refused as well.
    let mut other = Pool::create(&t.c(), "Other", "C", &NullReporter).unwrap().0;
    assert!(other.link(&t.a().join("Photos"), "x", &NullReporter).is_err());
    // A pool's own data folder can never be a pool.
    assert!(Pool::init(&t.a().join(META_DIR), "x", "x", true).is_err());
}

/// A pool on `A/Photos` mirrored to `mirror` (made before the big pool).
fn inner_pool(t: &Tmp, mirror: &Path) -> Pool {
    write(&t.a().join("Photos/2023/a.jpg"), b"a");
    write(&t.a().join("Photos/2024/b.jpg"), b"b");
    let (mut p, _) = Pool::create(&t.a().join("Photos"), "Photos", "A", &NullReporter).unwrap();
    fs::create_dir_all(mirror).unwrap();
    p.link(mirror, "M", &NullReporter).unwrap();
    // Something in its trash, to see that it moves along.
    p.delete(&["2024/b.jpg".into()], &NullReporter).unwrap();
    write(&t.a().join("Photos/2024/b.jpg"), b"b");
    p.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    p
}

#[test]
fn other_pool_inside_is_never_read_written_or_copied() {
    let t = Tmp::new("nested");
    drop(inner_pool(&t, &t.c().join("Pics")));
    write(&t.a().join("top.txt"), b"top");
    let rec = Rec::default();
    let (mut big, _) = Pool::create(&t.a(), "Drive", "A", &rec).unwrap();
    big.link(&t.b(), "B", &rec).unwrap();
    assert_eq!(files(&t.b()), vec!["top.txt"], "nothing of the inner pool is copied");
    assert!(!t.b().join("Photos").join(META_DIR).exists());
    assert!(big.nested.contains_key("Photos"), "{:?}", big.nested);
    assert!(rec.has(Level::Warn, "folder of another pool"), "{}", rec.dump());
    // The inner pool still works on its own.
    let mut inner = Pool::open(&[t.a().join("Photos"), t.c().join("Pics")]).unwrap();
    write(&t.a().join("Photos/2023/c.jpg"), b"c");
    inner.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(read(&t.c().join("Pics/2023/c.jpg")), b"c");
    let r = big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted, r.hashed), (0, 0, 0), "{}", r.summary());
    // Not even an auto-sync naming a path inside it touches it.
    let r = big.reconcile(&Scope::Paths(vec!["Photos/2023/c.jpg".into()]), &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted, r.hashed), (0, 0, 0), "{}", r.summary());
    // Protecting a folder inside it is refused.
    assert!(big.protect("Photos/2023", &NullReporter).is_err());
}

#[test]
fn bitscanrepair_data_inside_a_pool_is_never_mirrored() {
    let t = Tmp::new("meta");
    write(&t.a().join("Backup/.bitscanrepair/trash/x/old.txt"), b"old");
    write(&t.a().join("Backup/file.txt"), b"f");
    let (mut p, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    p.link(&t.b(), "B", &NullReporter).unwrap();
    assert_eq!(files(&t.b()), vec!["Backup/file.txt"]);
    assert!(!t.b().join("Backup").join(META_DIR).exists());
}

#[test]
fn join_takes_over_hashes_trash_and_makes_a_subpool() {
    let t = Tmp::new("join");
    drop(inner_pool(&t, &t.b().join("Photos")));
    write(&t.a().join("top.txt"), b"top");
    let (mut big, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    big.link(&t.b(), "B", &NullReporter).unwrap();
    assert!(big.nested.contains_key("Photos"));
    let rec = Rec::default();
    let r = big.join("Photos", &rec).unwrap();
    assert_eq!(r.hashed, 0, "nothing hashed again: {}\n{}", r.summary(), rec.dump());
    assert_eq!((r.copied, r.deleted, r.conflicts), (0, 0, 0), "{}", r.summary());
    assert_eq!(big.layout.subpools.get("Photos").map(String::as_str), Some("Photos"));
    assert!(big.nested.is_empty());
    for root in [t.a(), t.b()] {
        assert!(!root.join("Photos").join(META_DIR).exists(), "no longer a pool");
        assert!(root.join(META_DIR).join("joined").is_dir());
        assert_eq!(trashed(&root), vec!["Photos/2024/b.jpg"], "its trash is now this pool's trash");
    }
    assert_eq!(big.copies("Photos/2023/a.jpg"), 2);
    assert_eq!(big.copies("Photos/2024/b.jpg"), 2);
    // From now on it is mirrored as part of the big pool.
    write(&t.a().join("Photos/2025/c.jpg"), b"c");
    big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(read(&t.b().join("Photos/2025/c.jpg")), b"c");
    assert_eq!(big.layout.owner("Photos/2025/c.jpg"), Some("Photos"));
    // A hash check finds everything intact.
    let r = big.verify(&NullReporter).unwrap();
    assert_eq!((r.verified, r.repaired, r.unrecoverable), (4, 0, 0), "{}", r.summary());
}

#[test]
fn join_with_its_mirror_offline_finishes_when_the_drive_returns() {
    let t = Tmp::new("join-later");
    drop(inner_pool(&t, &t.b().join("Photos")));
    let (mut big, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    big.link(&t.b(), "B", &NullReporter).unwrap();
    drop(big);
    // Only A is connected while joining.
    let mut big = Pool::open(&[t.a()]).unwrap();
    big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    let rec = Rec::default();
    big.join("Photos", &rec).unwrap();
    assert!(rec.has(Level::Warn, "is not connected"), "{}", rec.dump());
    assert!(t.b().join("Photos").join(META_DIR).join("pool.json").is_file());
    drop(big);
    // B comes back: its folder is joined too, without hashing or copying.
    let mut big = Pool::open(&[t.a(), t.b()]).unwrap();
    let r = big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.hashed, r.copied, r.deleted, r.conflicts), (0, 0, 0, 0), "{}", r.summary());
    assert!(!t.b().join("Photos").join(META_DIR).exists());
    assert_eq!(big.copies("Photos/2023/a.jpg"), 2);
}

#[test]
fn join_when_its_mirror_is_somewhere_else() {
    let t = Tmp::new("join-elsewhere");
    drop(inner_pool(&t, &t.c().join("Pics")));
    write(&t.b().join("Photos/2023/a.jpg"), b"an older a on B");
    let (mut big, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    big.link(&t.b(), "B", &NullReporter).unwrap();
    let rec = Rec::default();
    let r = big.join("Photos", &rec).unwrap();
    assert!(rec.has(Level::Warn, "\"M\""), "{}", rec.dump());
    assert_eq!(r.deleted, 0, "{}", r.summary());
    // B gets the joined files; B's own differing file is kept as a conflict copy.
    assert_eq!(read(&t.b().join("Photos/2023/a.jpg")), b"a");
    assert_eq!(read(&t.b().join("Photos/2024/b.jpg")), b"b");
    let c = conflicts(&t.b());
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(read(&t.b().join(&c[0])), b"an older a on B");
    // The old mirror is left alone (still a pool of its own).
    assert!(t.c().join("Pics").join(META_DIR).join("pool.json").is_file());
    assert_eq!(read(&t.c().join("Pics/2023/a.jpg")), b"a");
}

#[test]
fn join_a_pool_that_protected_only_some_folders() {
    let t = Tmp::new("join-chosen");
    write(&t.a().join("Photos/2023/a.jpg"), b"a");
    write(&t.a().join("Photos/2024/b.jpg"), b"b");
    write(&t.a().join("Photos/raw/r.dng"), b"r");
    Pool::init(&t.a().join("Photos"), "Photos", "A", false).unwrap();
    let mut inner = Pool::open(&[t.a().join("Photos")]).unwrap();
    inner.protect("2023", &NullReporter).unwrap();
    inner.protect("2024", &NullReporter).unwrap();
    fs::create_dir_all(t.b().join("Photos")).unwrap();
    inner.link(&t.b().join("Photos"), "B", &NullReporter).unwrap();
    drop(inner);
    // The big pool protects only "Music" so far; then the user adds Photos/2025.
    write(&t.a().join("Music/s.mp3"), b"s");
    let mut big = chosen_pool(&t, &["Music"]);
    let r = big.protect("Photos", &NullReporter).unwrap();
    assert_eq!(r.hashed, 0, "protecting a pool's folder joins it: {}", r.summary());
    assert!(big.layout.covered("Photos/2023/a.jpg") && big.layout.covered("Photos/2024/b.jpg"));
    assert!(!big.layout.covered("Photos/raw/r.dng"), "what it did not protect stays unprotected");
    assert!(!t.b().join("Photos/raw").exists());
    write(&t.a().join("Photos/2025/c.jpg"), b"c");
    big.protect("Photos/2025", &NullReporter).unwrap();
    assert_eq!(big.layout.owner("Photos/2025"), Some("Photos"), "it belongs to the Photos sub-pool");
    assert_eq!(read(&t.b().join("Photos/2025/c.jpg")), b"c");
}

#[test]
fn leaving_out_another_pool_keeps_it_working_and_untouched() {
    let t = Tmp::new("leave-nested");
    drop(inner_pool(&t, &t.c().join("Pics")));
    // B happens to have a plain Photos folder.
    write(&t.b().join("Photos/2023/a.jpg"), b"other");
    let (mut big, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    big.link(&t.b(), "B", &NullReporter).unwrap();
    // Before deciding, A's pool folder is never written to.
    assert_eq!(files(&t.a().join("Photos")), vec!["2023/a.jpg", "2024/b.jpg"]);
    big.leave_out("Photos").unwrap();
    let r = big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted), (0, 0), "{}", r.summary());
    assert_eq!(read(&t.b().join("Photos/2023/a.jpg")), b"other");
    assert_eq!(read(&t.a().join("Photos/2023/a.jpg")), b"a");
    assert!(t.a().join("Photos").join(META_DIR).join("pool.json").is_file());
}

#[test]
fn old_nested_pools_from_the_previous_version_are_cleaned_up_safely() {
    // What the previous version did: a big pool A<->B synced "sub", then a
    // pool was created on A/sub and its data copied to B/sub as plain files.
    let t = Tmp::new("legacy");
    write(&t.a().join("sub/f.txt"), b"f");
    let (mut big, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    big.link(&t.b(), "B", &NullReporter).unwrap();
    drop(big);
    let inner = t.a().join("sub");
    let mut pf = read_pool_file(&t.a()).unwrap();
    pf.pool_id = uuid::Uuid::new_v4();
    pf.member_id = uuid::Uuid::new_v4();
    pf.pool_name = "Sub".into();
    pf.layout = None;
    write_pool_file(&inner, &pf).unwrap();
    fs::create_dir_all(t.b().join("sub").join(META_DIR)).unwrap();
    fs::copy(inner.join(META_DIR).join("pool.json"), t.b().join("sub").join(META_DIR).join("pool.json")).unwrap();
    let mut big = Pool::open(&[t.a(), t.b()]).unwrap();
    let r = big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted), (0, 0), "{}", r.summary());
    assert_eq!(read(&t.b().join("sub/f.txt")), b"f");
    assert!(big.nested.contains_key("sub"));
    // Joining it brings everything back under the big pool.
    let r = big.join("sub", &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted, r.conflicts), (0, 0, 0), "{}", r.summary());
    assert_eq!(big.copies("sub/f.txt"), 2);
}

#[test]
fn pools_from_before_layouts_still_protect_everything() {
    let t = Tmp::new("legacy-layout");
    write(&t.a().join("a.txt"), b"a");
    let (mut p, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    p.link(&t.b(), "B", &NullReporter).unwrap();
    drop(p);
    for r in [t.a(), t.b()] {
        let mut pf = read_pool_file(&r).unwrap();
        pf.layout = None;
        write_pool_file(&r, &pf).unwrap();
    }
    let mut p = Pool::open(&[t.a(), t.b()]).unwrap();
    assert_eq!(p.layout.tops(), vec![String::new()]);
    write(&t.a().join("new.txt"), b"n");
    let r = p.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(r.copied, 1, "{}", r.summary());
    assert!(read_pool_file(&t.a()).unwrap().layout.is_none(), "an old drive is not rewritten for nothing");
}

#[test]
fn folder_names_are_stored_as_spelled_on_the_drive() {
    let t = Tmp::new("spelling");
    write(&t.a().join("Photos/a.jpg"), b"a");
    let mut pool = chosen_pool(&t, &[]);
    pool.protect("photos", &NullReporter).unwrap();
    assert!(pool.layout.added.contains_key("Photos"), "{:?}", pool.layout.added.keys().collect::<Vec<_>>());
    assert_eq!(read(&t.b().join("Photos/a.jpg")), b"a");
    pool.make_subpool("PHOTOS", "Pics").unwrap();
    assert!(pool.layout.subpools.contains_key("Photos"));
}

#[test]
fn one_pool_cannot_be_joined_at_two_places() {
    let t = Tmp::new("join-twice");
    drop(inner_pool(&t, &t.b().join("Elsewhere")));
    let (mut big, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    drop(big);
    big = Pool::open(&[t.a()]).unwrap();
    big.join("Photos", &NullReporter).unwrap();
    big.link(&t.b(), "B", &NullReporter).unwrap();
    // Its mirror on B is at another place: reported, never joined there.
    assert!(big.nested.contains_key("Elsewhere"), "{:?}", big.nested);
    let e = big.join("Elsewhere", &NullReporter).unwrap_err();
    assert!(e.to_string().contains("already joined at \"Photos\""), "{e}");
    assert!(t.b().join("Elsewhere").join(META_DIR).join("pool.json").is_file());
    // B still gets the joined files at the right place.
    assert_eq!(read(&t.b().join("Photos/2023/a.jpg")), b"a");
}

#[test]
fn deleting_a_folder_in_the_app_drops_its_subpools() {
    let t = Tmp::new("delete-sub");
    write(&t.a().join("Photos/2023/a.jpg"), b"a");
    let mut pool = chosen_pool(&t, &[""]);
    pool.make_subpool("Photos/2023", "2023").unwrap();
    pool.delete(&["Photos".into()], &NullReporter).unwrap();
    assert!(pool.layout.subpools.is_empty());
    assert!(pool.layout.covered("Photos"), "the whole folder stays protected");
}

#[test]
fn unfinished_scan_of_a_joined_pool_is_continued_not_restarted() {
    let t = Tmp::new("join-cache");
    write(&t.a().join("Photos/a.jpg"), b"a");
    write(&t.a().join("Photos/b.jpg"), b"b");
    Pool::init(&t.a().join("Photos"), "Photos", "A", true).unwrap();
    // Its first scan was paused after hashing a.jpg: the hash is only in its cache.
    let md = fs::metadata(t.a().join("Photos/a.jpg")).unwrap();
    let fh = bsr::hashing::hash_file(&t.a().join("Photos/a.jpg")).unwrap();
    let c = bsr::hashcache::Cached { p: "a.jpg".into(), sz: md.len(), mt: bsr::fsutil::mtime_ns(&md), h: fh.hash, b: fh.blocks };
    bsr::hashcache::append(&t.a().join("Photos").join(META_DIR), &[c]).unwrap();
    let (mut big, _) = Pool::create(&t.a(), "Drive", "A", &NullReporter).unwrap();
    let r = big.join("Photos", &NullReporter).unwrap();
    assert_eq!(r.hashed, 1, "only b.jpg still needs hashing: {}", r.summary());
    assert!(big.canon.contains_key("Photos/a.jpg") && big.canon.contains_key("Photos/b.jpg"));
}

#[test]
fn a_drive_that_could_not_sync_a_folder_is_not_marked_as_synced() {
    let t = Tmp::new("not-seen");
    // B holds an unrelated pool where the big pool's "Photos" would go.
    write(&t.b().join("Photos/x.txt"), b"x of another pool");
    Pool::create(&t.b().join("Photos"), "Other", "B", &NullReporter).unwrap();
    write(&t.a().join("Photos/a.jpg"), b"a");
    let mut big = chosen_pool(&t, &["Photos"]);
    let b_id = big.members[1].id;
    assert!(!big.layout.seen("Photos/a.jpg", b_id), "B could not sync Photos");
    assert!(!t.b().join("Photos/a.jpg").exists(), "nothing written into the other pool");
    // Once the other pool is gone (left aside), B's own file is kept, not replaced.
    fs::rename(t.b().join("Photos").join(META_DIR), t.c().join("old-meta")).unwrap();
    write(&t.b().join("Photos/a.jpg"), b"B's own different a");
    big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(read(&t.b().join("Photos/a.jpg")), b"a");
    assert_eq!(read(&t.a().join("Photos/a.jpg")), b"a");
    let c = conflicts(&t.b());
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(read(&t.b().join(&c[0])), b"B's own different a");
}
