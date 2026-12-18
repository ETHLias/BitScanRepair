//! Adding files writes every drive at the same time; a sync copies to every
//! destination drive at the same time. Same safety as before: every copy is
//! read back and checked, and nothing is lost when one drive fails.

use std::fs;
use std::path::{Path, PathBuf};

use bsr::pool::{NullReporter, Opts, Pool, Scope};

struct Tmp(PathBuf);
impl Tmp {
    fn new(name: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("bsr-par-{name}-{}", uuid::Uuid::new_v4()));
        for d in ["A", "B", "src"] {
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
    fn src(&self) -> PathBuf {
        self.0.join("src")
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.0.join("B"), fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(p: &Path, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn big(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed)).collect()
}

fn two_drives(t: &Tmp) -> Pool {
    let (mut p, _) = Pool::create(&t.a(), "P", "A", &NullReporter).unwrap();
    p.link(&t.b(), "B", &NullReporter).unwrap();
    p
}

#[test]
fn added_folder_is_written_to_both_drives_at_once() {
    let t = Tmp::new("add");
    write(&t.src().join("album/one.jpg"), &big(3 << 20, 1));
    write(&t.src().join("album/sub/two.jpg"), &big(1000, 2));
    write(&t.src().join("album/empty/.keep"), b"");
    let mut p = two_drives(&t);
    let r = p.import(&[t.src().join("album")], "", &NullReporter).unwrap();
    // Both drives already have verified copies: the sync after it copies nothing.
    assert_eq!((r.copied, r.errors, r.conflicts), (0, 0, 0), "{}", r.summary());
    for root in [t.a(), t.b()] {
        assert_eq!(fs::read(root.join("album/one.jpg")).unwrap(), big(3 << 20, 1));
        assert_eq!(fs::read(root.join("album/sub/two.jpg")).unwrap(), big(1000, 2));
        assert!(root.join("album/empty").is_dir());
        assert!(!root.join(".bitscanrepair/trash").exists());
    }
    assert_eq!(p.copies("album/one.jpg"), 2);
    let r = p.verify(&NullReporter).unwrap();
    assert_eq!((r.verified, r.repaired), (3, 0), "{}", r.summary());
}

#[test]
fn with_one_drive_connected_files_are_added_there_and_copied_later() {
    let t = Tmp::new("one");
    write(&t.src().join("x.txt"), b"x");
    drop(two_drives(&t));
    let mut p = Pool::open(&[t.a()]).unwrap();
    p.import(&[t.src().join("x.txt")], "", &NullReporter).unwrap();
    assert_eq!(fs::read(t.a().join("x.txt")).unwrap(), b"x");
    assert!(!t.b().join("x.txt").exists());
    drop(p);
    let mut p = Pool::open(&[t.a(), t.b()]).unwrap();
    let r = p.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(r.copied, 1, "{}", r.summary());
    assert_eq!(fs::read(t.b().join("x.txt")).unwrap(), b"x");
}

#[cfg(unix)]
#[test]
fn a_drive_that_refuses_writes_does_not_stop_the_others() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc_geteuid() } == 0 {
        return; // root ignores permissions
    }
    let t = Tmp::new("refuse");
    write(&t.src().join("x.txt"), b"x");
    let mut p = two_drives(&t);
    fs::set_permissions(t.b(), fs::Permissions::from_mode(0o555)).unwrap();
    let r = p.import(&[t.src().join("x.txt")], "", &NullReporter).unwrap();
    assert!(r.errors >= 1, "the failed drive is reported: {}", r.summary());
    assert_eq!(fs::read(t.a().join("x.txt")).unwrap(), b"x", "the working drive got it");
    assert!(!t.b().join("x.txt").exists());
    assert!(fs::read_dir(t.a()).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".bsr-tmp")), "no temp files left");
    fs::set_permissions(t.b(), fs::Permissions::from_mode(0o755)).unwrap();
    let r = p.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.errors), (1, 0), "{}", r.summary());
    assert_eq!(fs::read(t.b().join("x.txt")).unwrap(), b"x");
}

#[cfg(unix)]
extern "C" {
    #[link_name = "geteuid"]
    fn libc_geteuid() -> u32;
}

#[test]
fn sync_copies_many_files_to_the_other_drive() {
    let t = Tmp::new("sync");
    let mut p = two_drives(&t);
    for i in 0..40 {
        write(&t.a().join(format!("d{}/f{i}.bin", i % 4)), &big(10_000 + i, i as u8));
    }
    for i in 0..10 {
        write(&t.b().join(format!("fromb/g{i}.bin")), &big(5000 + i, i as u8));
    }
    p.read_lanes = 4;
    let r = p.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!((r.copied, r.errors), (50, 0), "{}", r.summary());
    for i in 0..40 {
        assert_eq!(fs::read(t.b().join(format!("d{}/f{i}.bin", i % 4))).unwrap(), big(10_000 + i, i as u8));
    }
    for i in 0..10 {
        assert_eq!(fs::read(t.a().join(format!("fromb/g{i}.bin"))).unwrap(), big(5000 + i, i as u8));
    }
    let r = p.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(r.summary(), "nothing to do");
}

#[test]
fn trash_listing_shows_deleted_and_replaced_files() {
    let t = Tmp::new("binlist");
    write(&t.a().join("docs/a.txt"), b"a");
    write(&t.a().join("b.txt"), b"b");
    let mut p = two_drives(&t);
    p.delete(&["docs".into()], &NullReporter).unwrap();
    for root in [t.a(), t.b()] {
        let (files, more) = bsr::fsutil::list_bin(&root, "trash", 100);
        assert!(!more);
        assert_eq!(files.iter().map(|f| f.rel.as_str()).collect::<Vec<_>>(), vec!["docs/a.txt"]);
        assert!(files[0].at > 0 && files[0].size == 1 && files[0].abs.is_file());
        assert!(bsr::fsutil::list_bin(&root, "quarantine", 100).0.is_empty());
    }
    let (files, more) = bsr::fsutil::list_bin(&t.a(), "trash", 0);
    assert!(files.is_empty() && more, "the limit is respected");
    assert!(bsr::fsutil::list_bin(&t.a(), "../..", 100).0.is_empty(), "only the two bins can be listed");
}
