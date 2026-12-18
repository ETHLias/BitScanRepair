//! Renaming pools and drives (also while a drive is offline), joining pools
//! whose drives have other names, and copying a joined folder out to sync it
//! with a drive that is laid out differently.

use std::fs;
use std::path::{Path, PathBuf};

use bsr::fsutil::META_DIR;
use bsr::pool::{read_pool_file, NullReporter, Opts, Pool, Scope};

struct Tmp(PathBuf);
impl Tmp {
    fn new(name: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("bsr-rename-{name}-{}", uuid::Uuid::new_v4()));
        for d in ["A", "B", "C", "D"] {
            fs::create_dir_all(p.join(d)).unwrap();
        }
        Tmp(p.canonicalize().unwrap())
    }
    fn d(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(p: &Path, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn read(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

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

fn two_drive_pool(t: &Tmp) -> Pool {
    write(&t.d("A").join("doc.txt"), b"doc");
    let (mut p, _) = Pool::create(&t.d("A"), "Work", "Drive 1", &NullReporter).unwrap();
    p.link(&t.d("B"), "Drive 2", &NullReporter).unwrap();
    p
}

#[test]
fn renaming_reaches_every_drive_also_one_that_was_offline() {
    let t = Tmp::new("names");
    drop(two_drive_pool(&t));
    // Only drive 1 is connected: rename the pool and both drives.
    let mut p = Pool::open(&[t.d("A")]).unwrap();
    p.rename_pool("Work archive").unwrap();
    let d1 = p.members[0].id;
    let d2 = p.known.iter().find(|k| k.id != d1).unwrap().id;
    p.rename_drive(d1, "Blue disk").unwrap();
    p.rename_drive(d2, "Red disk").unwrap();
    let a = read_pool_file(&t.d("A")).unwrap();
    assert_eq!((a.pool_name.as_str(), a.label.as_str()), ("Work archive", "Blue disk"));
    assert!(a.members.iter().any(|m| m.id == d2 && m.label == "Red disk"), "{:?}", a.members);
    // Drive 2 still has the old names on disk.
    assert_eq!(read_pool_file(&t.d("B")).unwrap().pool_name, "Work");
    drop(p);
    // Drive 2 comes back: it gets the new names, nothing else changes.
    let mut p = Pool::open(&[t.d("A"), t.d("B")]).unwrap();
    assert_eq!(p.name, "Work archive");
    let b = read_pool_file(&t.d("B")).unwrap();
    assert_eq!((b.pool_name.as_str(), b.label.as_str()), ("Work archive", "Red disk"));
    assert!(b.members.iter().any(|m| m.id == d1 && m.label == "Blue disk"), "{:?}", b.members);
    let r = p.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted, r.conflicts, r.hashed), (0, 0, 0, 0), "{}", r.summary());
    drop(p);
    // Opened from drive 2 alone, it has the new names too.
    let p = Pool::open(&[t.d("B")]).unwrap();
    assert_eq!((p.name.as_str(), p.members[0].label.as_str()), ("Work archive", "Red disk"));
}

#[test]
fn a_rename_made_on_the_offline_drive_later_does_not_lose_the_newer_one() {
    let t = Tmp::new("names-newest");
    drop(two_drive_pool(&t));
    let mut p = Pool::open(&[t.d("B")]).unwrap();
    p.rename_pool("Old idea").unwrap();
    drop(p);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let mut p = Pool::open(&[t.d("A")]).unwrap();
    p.rename_pool("Final name").unwrap();
    drop(p);
    let p = Pool::open(&[t.d("B"), t.d("A")]).unwrap();
    assert_eq!(p.name, "Final name", "the newest rename wins");
    assert_eq!(read_pool_file(&t.d("B")).unwrap().pool_name, "Final name");
}

#[test]
fn drive_names_must_differ_and_not_be_empty() {
    let t = Tmp::new("names-dup");
    let mut p = two_drive_pool(&t);
    let d1 = p.members[0].id;
    assert!(p.rename_drive(d1, "drive 2").is_err(), "same name as the other drive (case ignored)");
    assert!(p.rename_drive(d1, "  ").is_err());
    assert!(p.rename_pool("").is_err());
    p.rename_drive(d1, "Drive 1 (office)").unwrap();
    assert_eq!(p.members[0].label, "Drive 1 (office)");
}

/// The same disks are called the other way round in the pool inside: joining
/// keeps the outer pool's names and matches drives by identity, not by name.
#[test]
fn joining_a_pool_whose_drives_have_other_names() {
    let t = Tmp::new("join-names");
    write(&t.d("A").join("Photos/2023/a.jpg"), b"a");
    write(&t.d("A").join("Photos/2024/b.jpg"), b"b");
    let (mut inner, _) = Pool::create(&t.d("A").join("Photos"), "Photos", "Drive 2", &NullReporter).unwrap();
    fs::create_dir_all(t.d("B").join("Photos")).unwrap();
    inner.link(&t.d("B").join("Photos"), "Drive 1", &NullReporter).unwrap();
    // A sub-pool inside the inner pool, and a folder left out.
    write(&t.d("A").join("Photos/2023/Trip/c.jpg"), b"c");
    write(&t.d("A").join("Photos/raw/huge.raw"), b"raw");
    inner.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    inner.make_subpool("2023/Trip", "Vacation").unwrap();
    inner.leave_out("raw").unwrap();
    drop(inner);

    write(&t.d("A").join("doc.txt"), b"doc");
    let (mut big, _) = Pool::create(&t.d("A"), "Everything", "Drive 1", &NullReporter).unwrap();
    big.link(&t.d("B"), "Drive 2", &NullReporter).unwrap();
    let r = big.join("Photos", &NullReporter).unwrap();
    assert_eq!((r.hashed, r.copied, r.deleted, r.conflicts), (0, 0, 0, 0), "{}", r.summary());
    // The outer pool's drive names stay.
    let labels: Vec<&str> = big.members.iter().map(|m| m.label.as_str()).collect();
    assert_eq!(labels, vec!["Drive 1", "Drive 2"]);
    assert_eq!(read_pool_file(&t.d("A")).unwrap().label, "Drive 1");
    // The inner pool's tree is kept, under its folder.
    assert_eq!(big.layout.subpools.get("Photos").map(String::as_str), Some("Photos"));
    assert_eq!(big.layout.subpools.get("Photos/2023/Trip").map(String::as_str), Some("Vacation"));
    assert!(big.layout.excluded.contains("Photos/raw"), "{:?}", big.layout.excluded);
    assert!(!big.layout.covered("Photos/raw/huge.raw"));
    assert_eq!(big.copies("Photos/2023/Trip/c.jpg"), 2);
    // The left-out folder (mirrored before it was left out) stays on both
    // drives, untouched and without records.
    assert!(!big.canon.contains_key("Photos/raw/huge.raw"));
    assert_eq!(read(&t.d("A").join("Photos/raw/huge.raw")), b"raw");
    assert_eq!(read(&t.d("B").join("Photos/raw/huge.raw")), b"raw");
    write(&t.d("A").join("Photos/raw/new.raw"), b"new");
    let r = big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted), (0, 0), "{}", r.summary());
    assert!(!t.d("B").join("Photos/raw/new.raw").exists(), "a left-out folder is still not mirrored after the join");
}

/// A joined folder copied out of the pool is a plain folder. Made a pool of its
/// own and linked to a drive laid out differently, the result is both trees
/// on both drives: nothing is deleted, files that differ at the same path are
/// kept side by side as conflict copies, and the first pool is not affected.
#[test]
fn copied_out_folder_synced_with_a_differently_laid_out_drive() {
    let t = Tmp::new("copy-out");
    write(&t.d("A").join("Photos/2023/a.jpg"), b"a");
    write(&t.d("A").join("Photos/2023/same.jpg"), b"same");
    let (inner, _) = Pool::create(&t.d("A").join("Photos"), "Photos", "A", &NullReporter).unwrap();
    drop(inner);
    let (mut big, _) = Pool::create(&t.d("A"), "Everything", "A", &NullReporter).unwrap();
    big.link(&t.d("B"), "B", &NullReporter).unwrap();
    big.join("Photos", &NullReporter).unwrap();

    // Copy the folder out (as a user would, with a file manager).
    let copy = t.d("C").join("PhotosCopy");
    for f in files(&t.d("A").join("Photos")) {
        write(&copy.join(&f), &read(&t.d("A").join("Photos").join(&f)));
    }
    assert!(!copy.join(META_DIR).exists(), "the copy carries no pool identity");
    // Another drive, laid out completely differently, one path in common.
    write(&t.d("D").join("Camera/img1.jpg"), b"img1");
    write(&t.d("D").join("2023/a.jpg"), b"a different a");
    write(&t.d("D").join("2023/same.jpg"), b"same");

    let (mut other, _) = Pool::create(&copy, "Copy", "C", &NullReporter).unwrap();
    assert_ne!(other.id, big.id, "a new, separate pool");
    let r = other.link(&t.d("D"), "D", &NullReporter).unwrap();
    assert_eq!(r.deleted, 0, "{}", r.summary());
    for root in [copy.clone(), t.d("D")] {
        let f = files(&root);
        assert!(f.contains(&"Camera/img1.jpg".to_string()), "{root:?}: {f:?}");
        assert!(f.contains(&"2023/same.jpg".to_string()), "{root:?}: {f:?}");
        assert!(f.contains(&"2023/a.jpg".to_string()), "{root:?}: {f:?}");
        assert_eq!(f.iter().filter(|x| x.contains("(conflict")).count(), 1, "{root:?}: {f:?}");
    }
    // Both versions of the differing file survive.
    let all: Vec<Vec<u8>> = files(&t.d("D")).iter().filter(|f| f.starts_with("2023/a")).map(|f| read(&t.d("D").join(f))).collect();
    assert!(all.contains(&b"a".to_vec()) && all.contains(&b"a different a".to_vec()), "{all:?}");
    // The first pool did not change.
    let r = big.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.deleted, r.conflicts), (0, 0, 0), "{}", r.summary());
    assert_eq!(files(&t.d("B")), vec!["Photos/2023/a.jpg", "Photos/2023/same.jpg"]);
}
