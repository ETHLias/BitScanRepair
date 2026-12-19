//! A power loss, crash or unplugged drive can stop a copy, repair or bit
//! refresh at any point. These tests leave a drive in each state such a cut
//! leaves behind (a `.bsr-tmp` file, the old version already in the trash)
//! and check that the next scan finishes or clears it without losing or
//! deleting anything.

use std::fs;
use std::path::{Path, PathBuf};

use bsr::fsutil::{mtime_ns, set_mtime, TMP_SUFFIX};
use bsr::pool::{NullReporter, Opts, Pool, Scope};

struct Tmp(PathBuf);
impl Tmp {
    fn new(name: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("bsr-test-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(p.join("A")).unwrap();
        fs::create_dir_all(p.join("B")).unwrap();
        Tmp(p)
    }
    fn a(&self) -> PathBuf {
        self.0.join("A")
    }
    fn b(&self) -> PathBuf {
        self.0.join("B")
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

fn two_drive_pool(t: &Tmp) -> Pool {
    let (mut pool, _) = Pool::create(&t.a(), "Test", "A", &NullReporter).unwrap();
    pool.link(&t.b(), "B", &NullReporter).unwrap();
    pool
}

fn tmp_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(TMP_SUFFIX);
    PathBuf::from(s)
}

/// Files under `dir` (recursively) whose name ends with `suffix`.
fn files_ending(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir).into_iter().flatten().filter(|e| e.file_type().is_file() && e.file_name().to_string_lossy().ends_with(suffix)).map(|e| e.into_path()).collect()
}

fn trash_files(root: &Path) -> Vec<PathBuf> {
    files_ending(&root.join(".bitscanrepair/trash"), "")
}

/// What a replace (sync) or repair leaves when cut off between moving the
/// old file away and renaming the verified copy in: the file is missing,
/// its old version is in `bin`, and `name.bsr-tmp` holds the new version.
fn cut_between_bin_and_rename(root: &Path, rel: &str, bin: &str, new: &[u8], mtime: i64) {
    let abs = root.join(rel);
    let tmp = tmp_of(&abs);
    fs::write(&tmp, new).unwrap();
    set_mtime(&tmp, mtime).unwrap();
    let dst = root.join(".bitscanrepair").join(bin).join("20261219-000000").join(rel);
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    fs::rename(&abs, &dst).unwrap();
}

#[test]
fn repair_cut_off_before_the_rename_is_finished_not_mirrored_as_deleted() {
    let t = Tmp::new("pl-repair");
    write(&t.a().join("docs/f.txt"), b"good content");
    write(&t.a().join("other.txt"), b"other");
    let pool = two_drive_pool(&t);
    drop(pool);
    // A repair of B's copy: damaged copy already in quarantine, verified copy not renamed in yet.
    let mt = mtime_ns(&fs::metadata(t.b().join("docs/f.txt")).unwrap());
    cut_between_bin_and_rename(&t.b(), "docs/f.txt", "quarantine", b"good content", mt);

    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(fs::read(t.a().join("docs/f.txt")).unwrap(), b"good content", "A's copy must not be deleted");
    assert_eq!(fs::read(t.b().join("docs/f.txt")).unwrap(), b"good content");
    assert!(files_ending(&t.b(), TMP_SUFFIX).is_empty());
    assert!(trash_files(&t.a()).is_empty(), "nothing may be moved to A's trash: {:?}", trash_files(&t.a()));
    assert_eq!(pool.copies("docs/f.txt"), 2);
}

#[test]
fn replace_cut_off_with_a_version_only_just_hashed_is_finished() {
    let t = Tmp::new("pl-replace");
    write(&t.a().join("f.txt"), b"old version");
    let pool = two_drive_pool(&t);
    drop(pool);
    // Edited on A; the sync copying it to B was cut off between moving B's
    // old version to the trash and renaming the new one in. No record has
    // the new version yet: it is only known from hashing A's file again.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(&t.a().join("f.txt"), b"new version!");
    let mt = mtime_ns(&fs::metadata(t.a().join("f.txt")).unwrap());
    cut_between_bin_and_rename(&t.b(), "f.txt", "trash", b"new version!", mt);

    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(fs::read(t.a().join("f.txt")).unwrap(), b"new version!", "A's copy must not be deleted");
    assert_eq!(fs::read(t.b().join("f.txt")).unwrap(), b"new version!");
    assert!(files_ending(&t.b(), TMP_SUFFIX).is_empty());
    assert!(trash_files(&t.a()).is_empty(), "nothing may be moved to A's trash: {:?}", trash_files(&t.a()));
    // The verified copy was put in place, not set aside and copied again:
    // B's trash holds only the old version.
    let b_trash = trash_files(&t.b());
    assert_eq!(b_trash.len(), 1, "{b_trash:?}");
    assert_eq!(fs::read(&b_trash[0]).unwrap(), b"old version");
    assert_eq!(pool.copies("f.txt"), 2);
}

#[test]
fn leftover_copy_next_to_an_intact_file_is_removed() {
    let t = Tmp::new("pl-stale");
    write(&t.a().join("big.bin"), &[7u8; 50_000]);
    let pool = two_drive_pool(&t);
    drop(pool);
    // A bit refresh of B cut off halfway through writing its copy.
    fs::write(tmp_of(&t.b().join("big.bin")), [7u8; 20_000]).unwrap();

    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert!(files_ending(&t.b(), TMP_SUFFIX).is_empty());
    assert_eq!(fs::read(t.b().join("big.bin")).unwrap(), vec![7u8; 50_000]);
    assert!(trash_files(&t.a()).is_empty() && trash_files(&t.b()).is_empty());
}

#[test]
fn unknown_cut_off_copy_goes_to_the_trash_not_deleted() {
    let t = Tmp::new("pl-unknown");
    write(&t.a().join("keep.txt"), b"keep");
    let pool = two_drive_pool(&t);
    drop(pool);
    // A new file on A, its first copy to B cut off halfway.
    write(&t.a().join("new.txt"), b"brand new file");
    fs::write(tmp_of(&t.b().join("new.txt")), b"brand").unwrap();

    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(fs::read(t.b().join("new.txt")).unwrap(), b"brand new file");
    assert!(files_ending(&t.b(), TMP_SUFFIX).iter().all(|p| p.starts_with(t.b().join(".bitscanrepair"))), "the cut-off copy may only remain in the trash");
    let kept = trash_files(&t.b());
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(fs::read(&kept[0]).unwrap(), b"brand");
}

#[test]
fn scan_of_a_single_file_also_finishes_its_cut_off_copy() {
    let t = Tmp::new("pl-single");
    write(&t.a().join("docs/f.txt"), b"good content");
    let pool = two_drive_pool(&t);
    drop(pool);
    let mt = mtime_ns(&fs::metadata(t.b().join("docs/f.txt")).unwrap());
    cut_between_bin_and_rename(&t.b(), "docs/f.txt", "quarantine", b"good content", mt);

    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    pool.reconcile(&Scope::Paths(vec!["docs/f.txt".into()]), &Opts::default(), &NullReporter).unwrap();
    assert_eq!(fs::read(t.a().join("docs/f.txt")).unwrap(), b"good content");
    assert_eq!(fs::read(t.b().join("docs/f.txt")).unwrap(), b"good content");
    assert!(files_ending(&t.b(), TMP_SUFFIX).is_empty());
    assert!(trash_files(&t.a()).is_empty());
}
