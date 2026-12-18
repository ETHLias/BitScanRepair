//! Two behaviours of Windows drives that must not cost files:
//! names that differ only in capital letters, and files that cannot be opened.

use std::fs;
use std::path::{Path, PathBuf};

use bsr::pool::{NullReporter, Opts, Pool, Scope};

struct Tmp(PathBuf);
impl Tmp {
    fn new(base: &Path, name: &str) -> Tmp {
        let p = base.join(format!("bsr-test-{name}-{}", uuid::Uuid::new_v4()));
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

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).collect();
    v.sort();
    v
}

fn sync(pool: &mut Pool) {
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
}

/// Folder on a case-insensitive filesystem (exFAT, FAT, NTFS, or any folder on
/// Windows). On Linux set BSR_CASE_DIR to a folder on such a drive.
fn case_insensitive_base() -> Option<PathBuf> {
    let base = match std::env::var_os("BSR_CASE_DIR") {
        Some(d) => PathBuf::from(d),
        None if cfg!(windows) => std::env::temp_dir(),
        None => return None,
    };
    let name = format!("bsr-probe-{}", uuid::Uuid::new_v4());
    let probe = base.join(&name);
    fs::write(&probe, b"").ok()?;
    let upper = base.join(name.to_uppercase());
    let insensitive = upper.exists();
    let _ = fs::remove_file(&probe);
    insensitive.then_some(base)
}

#[test]
fn case_only_rename_keeps_the_file_on_both_drives() {
    let Some(base) = case_insensitive_base() else {
        eprintln!("skipped: no case-insensitive folder (set BSR_CASE_DIR)");
        return;
    };
    let t = Tmp::new(&base, "case");
    fs::write(t.a().join("IMG.jpg"), b"photo").unwrap();
    let (mut pool, _) = Pool::create(&t.a(), "Test", "A", &NullReporter).unwrap();
    pool.link(&t.b(), "B", &NullReporter).unwrap();
    assert_eq!(names(&t.b()), ["IMG.jpg"]);

    // Rename that only changes capitals. Two steps, because Linux's exFAT
    // driver ignores a direct case-only rename (Windows performs it).
    fs::rename(t.a().join("IMG.jpg"), t.a().join("step.tmp")).unwrap();
    fs::rename(t.a().join("step.tmp"), t.a().join("img.jpg")).unwrap();
    for _ in 0..3 {
        sync(&mut pool);
    }
    assert_eq!(names(&t.a()), ["img.jpg"], "file lost on A");
    assert_eq!(names(&t.b()), ["img.jpg"], "file lost or not renamed on B");
    assert_eq!(fs::read(t.a().join("img.jpg")).unwrap(), b"photo");
    assert_eq!(fs::read(t.b().join("img.jpg")).unwrap(), b"photo");
    assert_eq!(pool.copies("img.jpg"), 2);
    assert_eq!(pool.copies("IMG.jpg"), 0);
}

#[cfg(unix)]
fn lock(p: &Path, locked: bool) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(if locked { 0o000 } else { 0o644 })).unwrap();
}

/// A copy that cannot be opened (locked by another program, access denied) is
/// not damaged: it must not be rewritten, quarantined or reported as damaged.
#[cfg(unix)]
#[test]
fn unopenable_copy_is_not_called_damaged() {
    if fs::File::open("/etc/shadow").is_ok() {
        eprintln!("skipped: running as root, permissions are not enforced");
        return;
    }
    let t = Tmp::new(&std::env::temp_dir(), "locked");
    fs::write(t.a().join("f.jpg"), b"photo").unwrap();
    let (mut pool, _) = Pool::create(&t.a(), "Test", "A", &NullReporter).unwrap();
    pool.link(&t.b(), "B", &NullReporter).unwrap();

    // One copy unreadable.
    lock(&t.b().join("f.jpg"), true);
    let r = pool.verify(&NullReporter).unwrap();
    lock(&t.b().join("f.jpg"), false);
    assert_eq!(r.repaired, 0, "readable-later copy was rewritten: {r:?}");
    assert_eq!(r.unrecoverable, 0, "{r:?}");
    assert!(!t.b().join(".bitscanrepair/quarantine").exists(), "copy was moved to quarantine");
    assert!(!pool.problems.contains_key("f.jpg"), "{:?}", pool.problems);

    // Both copies unreadable.
    lock(&t.a().join("f.jpg"), true);
    lock(&t.b().join("f.jpg"), true);
    let r = pool.verify(&NullReporter).unwrap();
    lock(&t.a().join("f.jpg"), false);
    lock(&t.b().join("f.jpg"), false);
    assert_eq!(r.unrecoverable, 0, "reported as damaged in every copy: {r:?}");
    assert!(!pool.problems.contains_key("f.jpg"), "{:?}", pool.problems);

    // Readable again: checks clean.
    let r = pool.verify(&NullReporter).unwrap();
    assert_eq!(r.verified, 1, "{r:?}");
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/"))
        .collect();
    v.sort();
    v
}

#[test]
fn case_only_folder_rename_and_reverse_direction() {
    let Some(base) = case_insensitive_base() else {
        eprintln!("skipped: no case-insensitive folder (set BSR_CASE_DIR)");
        return;
    };
    let t = Tmp::new(&base, "casedir");
    fs::create_dir_all(t.a().join("Photos/2024")).unwrap();
    fs::write(t.a().join("Photos/2024/a.jpg"), b"a").unwrap();
    fs::write(t.a().join("Photos/b.jpg"), b"b").unwrap();
    fs::write(t.a().join("note.txt"), b"n").unwrap();
    let (mut pool, _) = Pool::create(&t.a(), "Test", "A", &NullReporter).unwrap();
    pool.link(&t.b(), "B", &NullReporter).unwrap();

    // Folder: Photos -> photos. File: note.txt -> NOTE.TXT (new name sorts first).
    fs::rename(t.a().join("Photos"), t.a().join("x")).unwrap();
    fs::rename(t.a().join("x"), t.a().join("photos")).unwrap();
    fs::rename(t.a().join("note.txt"), t.a().join("y")).unwrap();
    fs::rename(t.a().join("y"), t.a().join("NOTE.TXT")).unwrap();
    for _ in 0..3 {
        sync(&mut pool);
    }
    let want = ["NOTE.TXT", "photos/2024/a.jpg", "photos/b.jpg"];
    for root in [t.a(), t.b()] {
        let all: Vec<String> = files_in(&root).into_iter().filter(|f| !f.starts_with(".bitscanrepair/")).collect();
        assert_eq!(all, want, "on {}", root.display());
        assert!(!root.join(".bitscanrepair/trash").exists(), "something went to trash on {}", root.display());
    }
    assert_eq!(fs::read(t.b().join("photos/2024/a.jpg")).unwrap(), b"a");
    assert_eq!(pool.copies("photos/2024/a.jpg"), 2);
    assert_eq!(pool.copies("Photos/2024/a.jpg"), 0);
}

/// A drive that tells capitals apart may hold "a.txt" and "A.txt"; a drive
/// that does not cannot. Neither may overwrite the other there.
#[test]
fn names_differing_only_in_capitals_do_not_overwrite_each_other() {
    let Some(base) = case_insensitive_base() else {
        eprintln!("skipped: no case-insensitive folder (set BSR_CASE_DIR)");
        return;
    };
    let sensitive = Tmp::new(&std::env::temp_dir(), "cs");
    if case_insensitive_base_of(&sensitive.a()) {
        eprintln!("skipped: temp folder ignores capitals too");
        return;
    }
    let insensitive = Tmp::new(&base, "ci");
    fs::write(sensitive.a().join("a.txt"), b"lower").unwrap();
    fs::write(sensitive.a().join("A.txt"), b"UPPER").unwrap();
    let (mut pool, _) = Pool::create(&sensitive.a(), "Test", "A", &NullReporter).unwrap();
    pool.link(&insensitive.b(), "B", &NullReporter).unwrap();
    for _ in 0..2 {
        sync(&mut pool);
    }
    // Both still intact on the drive that can hold both.
    assert_eq!(fs::read(sensitive.a().join("a.txt")).unwrap(), b"lower");
    assert_eq!(fs::read(sensitive.a().join("A.txt")).unwrap(), b"UPPER");
    // One of them on the other drive, unchanged, and the clash reported.
    let on_b = names(&insensitive.b());
    assert_eq!(on_b.len(), 1, "{on_b:?}");
    let want: &[u8] = if on_b[0] == "a.txt" { b"lower" } else { b"UPPER" };
    assert_eq!(fs::read(insensitive.b().join(&on_b[0])).unwrap(), want);
    assert!(!pool.problems.is_empty());
    assert!(!sensitive.a().join(".bitscanrepair/trash").exists(), "a file was moved to trash");
    assert!(!insensitive.b().join(".bitscanrepair/trash").exists(), "a file was moved to trash");
}

fn case_insensitive_base_of(dir: &Path) -> bool {
    let probe = dir.join("probe");
    fs::write(&probe, b"").unwrap();
    let r = dir.join("PROBE").exists();
    fs::remove_file(probe).unwrap();
    r
}
