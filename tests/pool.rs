//! End-to-end tests of pools on two folders ("drives").

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use bsr::fsutil::{mtime_ns, set_mtime};
use bsr::pool::{NullReporter, Opts, Pool, Scope, SyncPaused};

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

/// Flip one bit without changing size or mtime (simulated bit rot).
fn rot(p: &Path, offset: u64) {
    let mt = mtime_ns(&fs::metadata(p).unwrap());
    let mut f = fs::OpenOptions::new().read(true).write(true).open(p).unwrap();
    let mut b = [0u8];
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.write_all(&[b[0] ^ 0x04]).unwrap();
    drop(f);
    set_mtime(p, mt).unwrap();
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 9) as u8).collect()
}

fn two_drive_pool(t: &Tmp) -> Pool {
    let (mut pool, _) = Pool::create(&t.a(), "Test", "A", &NullReporter).unwrap();
    pool.link(&t.b(), "B", &NullReporter).unwrap();
    pool
}

#[test]
fn link_mirrors_and_keeps_conflicts() {
    let t = Tmp::new("link");
    write(&t.a().join("docs/a.txt"), b"from A");
    write(&t.a().join("same.txt"), b"same");
    write(&t.b().join("same.txt"), b"same");
    write(&t.b().join("same2.txt"), b"x");
    write(&t.b().join("diff.txt"), b"B version");
    write(&t.a().join("diff.txt"), b"A version");
    let pool = two_drive_pool(&t);
    assert_eq!(fs::read(t.b().join("docs/a.txt")).unwrap(), b"from A");
    assert_eq!(fs::read(t.a().join("same2.txt")).unwrap(), b"x");
    // The pool's version wins, the new drive's differing version is kept as a conflict copy on both.
    assert_eq!(fs::read(t.b().join("diff.txt")).unwrap(), b"A version");
    let conflicts: Vec<_> = fs::read_dir(t.a()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("conflict")).collect();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(fs::read(conflicts[0].path()).unwrap(), b"B version");
    assert_eq!(pool.copies("docs/a.txt"), 2);
}

#[test]
fn repairs_rot_in_different_blocks_of_both_copies() {
    let t = Tmp::new("rot");
    let big = data(3_300_000, 7);
    write(&t.a().join("big.bin"), &big);
    write(&t.a().join("small.txt"), b"hello world");
    let mut pool = two_drive_pool(&t);
    rot(&t.a().join("big.bin"), 10); // block 0 on A
    rot(&t.b().join("big.bin"), 2_200_000); // block 2 on B
    rot(&t.b().join("small.txt"), 3);
    let r = pool.verify(&NullReporter).unwrap();
    assert_eq!(r.repaired, 3, "{r:?}");
    assert_eq!(r.unrecoverable, 0);
    assert_eq!(fs::read(t.a().join("big.bin")).unwrap(), big);
    assert_eq!(fs::read(t.b().join("big.bin")).unwrap(), big);
    assert_eq!(fs::read(t.b().join("small.txt")).unwrap(), b"hello world");
    let r = pool.verify(&NullReporter).unwrap();
    assert_eq!(r.verified, 2);
}

#[test]
fn same_block_damaged_everywhere_is_reported_not_guessed() {
    let t = Tmp::new("unrec");
    write(&t.a().join("f.bin"), &data(100_000, 1));
    let mut pool = two_drive_pool(&t);
    rot(&t.a().join("f.bin"), 50);
    rot(&t.b().join("f.bin"), 60);
    let r = pool.verify(&NullReporter).unwrap();
    assert_eq!(r.unrecoverable, 1);
    assert!(pool.problems.contains_key("f.bin"));
}

#[test]
fn damaged_record_is_repaired_from_the_data() {
    let t = Tmp::new("record");
    write(&t.a().join("f.txt"), b"content");
    let mut pool = two_drive_pool(&t);
    for m in pool.members.iter_mut() {
        m.own.get_mut("f.txt").unwrap().h = "0".repeat(64);
    }
    pool.save().unwrap();
    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    let r = pool.verify(&NullReporter).unwrap();
    assert_eq!(r.records_repaired, 1, "{r:?}");
    assert_eq!(fs::read(t.a().join("f.txt")).unwrap(), b"content");
}

#[test]
fn offline_changes_propagate_on_reconnect() {
    let t = Tmp::new("offline");
    write(&t.a().join("keep.txt"), b"1");
    write(&t.a().join("gone.txt"), b"2");
    let pool = two_drive_pool(&t);
    drop(pool);
    // Only A connected: edit, delete, add.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(&t.a().join("keep.txt"), b"edited");
    fs::remove_file(t.a().join("gone.txt")).unwrap();
    write(&t.a().join("new.txt"), b"3");
    let mut a_only = Pool::open(&[t.a()]).unwrap();
    a_only.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    drop(a_only);
    // B comes back.
    let mut both = Pool::open(&[t.a(), t.b()]).unwrap();
    both.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(fs::read(t.b().join("keep.txt")).unwrap(), b"edited");
    assert!(!t.b().join("gone.txt").exists());
    assert_eq!(fs::read(t.b().join("new.txt")).unwrap(), b"3");
    // The old versions are in B's trash, not lost.
    let trash = t.b().join(".bitscanrepair/trash");
    let n = walkdir::WalkDir::new(&trash).into_iter().flatten().filter(|e| e.file_type().is_file()).count();
    assert_eq!(n, 2);
}

#[test]
fn mass_deletion_pauses_sync() {
    let t = Tmp::new("breaker");
    for i in 0..80 {
        write(&t.a().join(format!("f{i}.txt")), format!("{i}").as_bytes());
    }
    let mut pool = two_drive_pool(&t);
    for i in 0..80 {
        fs::remove_file(t.a().join(format!("f{i}.txt"))).unwrap();
    }
    let err = pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap_err();
    assert!(err.downcast_ref::<SyncPaused>().is_some());
    assert_eq!(fs::read_dir(t.b()).unwrap().count(), 81, "B must be untouched");
    pool.reconcile(&Scope::All, &Opts { force: true, linking: None }, &NullReporter).unwrap();
    assert_eq!(fs::read_dir(t.b()).unwrap().count(), 1);
}

#[test]
fn refresh_rewrites_and_repairs_damaged_source() {
    let t = Tmp::new("refresh");
    let d = data(2_500_000, 3);
    write(&t.a().join("x.bin"), &d);
    write(&t.a().join("y.txt"), b"y");
    let mut pool = two_drive_pool(&t);
    rot(&t.b().join("y.txt"), 0);
    let bid = pool.members[1].id;
    let r = pool.refresh(bid, 0, &NullReporter).unwrap();
    assert_eq!(r.refreshed, 1, "{r:?}");
    assert_eq!(r.repaired, 1, "{r:?}");
    assert_eq!(fs::read(t.b().join("x.bin")).unwrap(), d);
    assert_eq!(fs::read(t.b().join("y.txt")).unwrap(), b"y");
    // Nothing is due again within the interval.
    let r = pool.refresh(bid, 30, &NullReporter).unwrap();
    assert_eq!(r.refreshed, 0);
}

#[test]
fn explorer_operations_apply_to_all_drives() {
    let t = Tmp::new("explorer");
    let ext = t.0.join("outside");
    write(&ext.join("trip/1.jpg"), b"one");
    write(&ext.join("2.jpg"), b"two");
    let mut pool = two_drive_pool(&t);
    pool.mkdir("", "Photos", &NullReporter).unwrap();
    pool.import(&[ext.join("trip"), ext.join("2.jpg")], "Photos", &NullReporter).unwrap();
    pool.move_paths(&[("Photos/2.jpg".into(), "Photos/trip/2.jpg".into())], &NullReporter).unwrap();
    pool.copy_within(&["Photos/trip".into()], "", &NullReporter).unwrap();
    pool.delete(&["Photos/trip/1.jpg".into()], &NullReporter).unwrap();
    for root in [t.a(), t.b()] {
        assert!(!root.join("Photos/trip/1.jpg").exists());
        assert_eq!(fs::read(root.join("Photos/trip/2.jpg")).unwrap(), b"two");
        assert_eq!(fs::read(root.join("trip/1.jpg")).unwrap(), b"one");
        assert_eq!(fs::read(root.join("trip/2.jpg")).unwrap(), b"two");
    }
    assert_eq!(pool.copies("trip/2.jpg"), 2);
}

#[test]
fn system_trash_is_never_mirrored_and_restore_works() {
    // Pool = whole drive: the OS puts its trash and system folders inside it.
    let t = Tmp::new("ostrash");
    write(&t.a().join("photo.jpg"), b"picture");
    write(&t.a().join(".Trash-1000/files/old.txt"), b"old");
    write(&t.a().join("$RECYCLE.BIN/S-1-5-21/$R1.txt"), b"win");
    write(&t.a().join("System Volume Information/x"), b"sys");
    fs::create_dir_all(t.a().join("lost+found")).unwrap();
    let mut pool = two_drive_pool(&t);
    for n in [".Trash-1000", "$RECYCLE.BIN", "System Volume Information", "lost+found"] {
        assert!(!t.b().join(n).exists(), "{n} must not be mirrored");
        assert!(!pool.canon.contains_key(n), "{n} must not be in the records");
    }
    assert_eq!(fs::read(t.b().join("photo.jpg")).unwrap(), b"picture");

    // Delete in a file manager = move into the OS trash on the same drive.
    let in_trash = t.a().join(".Trash-1000/files/photo.jpg");
    fs::rename(t.a().join("photo.jpg"), &in_trash).unwrap();
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert!(!t.b().join("photo.jpg").exists(), "deletion is mirrored");
    assert!(!t.b().join(".Trash-1000").exists(), "the OS trash is not copied to B");
    let app_trash = walkdir::WalkDir::new(t.b().join(".bitscanrepair/trash")).into_iter().flatten().filter(|e| e.file_name() == "photo.jpg").count();
    assert_eq!(app_trash, 1, "B's copy is kept in the app trash");

    // Restore from the OS trash: the file comes back on both drives.
    fs::rename(&in_trash, t.a().join("photo.jpg")).unwrap();
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(fs::read(t.b().join("photo.jpg")).unwrap(), b"picture");
    assert_eq!(pool.copies("photo.jpg"), 2);

    // The explorer refuses to create such names.
    assert!(pool.mkdir("", "$Recycle.Bin", &NullReporter).is_err());
}

#[test]
fn free_edition_keeps_at_most_two_drives_live() {
    let t = Tmp::new("free2");
    let c = t.0.join("C");
    fs::create_dir_all(&c).unwrap();
    write(&t.a().join("f.txt"), b"hello");
    // Both drives connected: a third one has to wait until one is unplugged.
    let mut pool = two_drive_pool(&t);
    let err = pool.link(&c, "C", &NullReporter).unwrap_err().to_string();
    assert!(err.contains("up to 2"), "{err}");
    assert!(!c.join(".bitscanrepair").exists(), "a refused drive must not be touched");
    assert_eq!(pool.known.len(), 2);
}

#[test]
fn free_edition_uses_more_drives_in_turn() {
    let t = Tmp::new("rotate");
    let c = t.0.join("C");
    fs::create_dir_all(&c).unwrap();
    write(&t.a().join("f.txt"), b"v1");
    write(&t.a().join("keep.txt"), b"same everywhere");
    drop(two_drive_pool(&t));

    // B is unplugged, C is linked: the pool now has three drives, two live.
    let mut pool = Pool::open(&[t.a()]).unwrap();
    pool.link(&c, "C", &NullReporter).unwrap();
    assert_eq!(pool.known.len(), 3);
    assert_eq!(fs::read(c.join("f.txt")).unwrap(), b"v1");
    // A change while B is away.
    write(&t.a().join("f.txt"), b"v2 from A");
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(fs::read(c.join("f.txt")).unwrap(), b"v2 from A");
    drop(pool);

    // Meanwhile B was edited elsewhere, then comes back while C is away.
    write(&t.b().join("f.txt"), b"v1 edited on B");
    let mut pool = Pool::open(&[t.a(), t.b()]).unwrap();
    assert_eq!(pool.members.len(), 2);
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    // The newest change wins on both live drives; A's version is kept in A's trash.
    assert_eq!(fs::read(t.a().join("f.txt")).unwrap(), b"v1 edited on B");
    assert_eq!(fs::read(t.b().join("f.txt")).unwrap(), b"v1 edited on B");
    let in_trash = walkdir::WalkDir::new(t.a().join(".bitscanrepair").join("trash")).into_iter().flatten().any(|e| e.file_type().is_file() && fs::read(e.path()).unwrap() == b"v2 from A");
    assert!(in_trash, "the replaced version must be kept in the trash");
    assert_eq!(fs::read(t.b().join("keep.txt")).unwrap(), b"same everywhere");
    drop(pool);

    // A third drive cannot join the two live ones, but C can take B's place.
    let pool = Pool::open(&[t.a(), t.b(), c.clone()]).unwrap();
    assert_eq!(pool.members.len(), 2);
    assert!(pool.warnings.iter().any(|w| w.contains("up to 2 drives")), "{:?}", pool.warnings);
    drop(pool);
    let mut pool = Pool::open(&[t.a(), c.clone()]).unwrap();
    pool.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    assert_eq!(fs::read(c.join("f.txt")).unwrap(), b"v1 edited on B", "C is brought up to date");
}

#[test]
fn failed_drive_can_be_removed_and_replaced() {
    let t = Tmp::new("replace");
    let c = t.0.join("C");
    fs::create_dir_all(&c).unwrap();
    write(&t.a().join("f.txt"), b"hello");
    drop(two_drive_pool(&t));
    // Drive B "fails": only A is connected.
    let mut pool = Pool::open(&[t.a()]).unwrap();
    let b_id = pool.known.iter().find(|k| k.label == "B").unwrap().id;
    let a_id = pool.members[0].id;
    assert!(pool.remove_member(a_id).is_err(), "a connected drive cannot be removed");
    pool.remove_member(b_id).unwrap();
    pool.link(&c, "C", &NullReporter).unwrap();
    assert_eq!(fs::read(c.join("f.txt")).unwrap(), b"hello");
    assert_eq!(pool.known.len(), 2);
}

#[test]
fn free_edition_opens_only_two_drives_of_a_bigger_pool() {
    let t = Tmp::new("open2");
    let c = t.0.join("C");
    fs::create_dir_all(&c).unwrap();
    write(&t.a().join("f.txt"), b"hello");
    drop(two_drive_pool(&t));
    // Old drive B comes back after being replaced by C.
    let mut pool = Pool::open(&[t.a()]).unwrap();
    let b_id = pool.known.iter().find(|k| k.label == "B").unwrap().id;
    pool.remove_member(b_id).unwrap();
    pool.link(&c, "C", &NullReporter).unwrap();
    drop(pool);
    let pool = Pool::open(&[t.a(), c.clone(), t.b()]).unwrap();
    assert_eq!(pool.members.len(), 2);
    assert!(pool.warnings.iter().any(|w| w.contains("up to 2 drives")), "{:?}", pool.warnings);
}

/// Pauses after `limit` hashed files (counts "hashed" details from the scan).
struct PauseAfter {
    limit: usize,
    seen: std::sync::atomic::AtomicUsize,
}
impl bsr::pool::Reporter for PauseAfter {
    fn log(&self, _: bsr::pool::Level, _: &str) {}
    fn detail(&self, msg: &str) {
        if msg.starts_with("hashed") || msg.starts_with("read") {
            self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn cancelled(&self) -> bool {
        self.seen.load(std::sync::atomic::Ordering::SeqCst) >= self.limit
    }
}

/// Counts files hashed / read.
#[derive(Default)]
struct Count(std::sync::atomic::AtomicUsize);
impl bsr::pool::Reporter for Count {
    fn log(&self, _: bsr::pool::Level, _: &str) {}
    fn detail(&self, msg: &str) {
        if msg.starts_with("hashed") || msg.starts_with("read") {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[test]
fn paused_scan_continues_from_hash_cache() {
    let t = Tmp::new("resume-scan");
    for i in 0..40 {
        write(&t.a().join(format!("f{i}.bin")), &data(3000 + i, i as u8));
    }
    // First scan of a new pool, paused part-way (one lane: deterministic count).
    let root = Pool::init(&t.a(), "P", "A", true).unwrap();
    let mut pool = Pool::open(&[root.clone()]).unwrap();
    pool.read_lanes = 1;
    let stop = PauseAfter { limit: 15, seen: Default::default() };
    let err = pool.reconcile(&Scope::All, &Opts { force: true, linking: None }, &stop).unwrap_err();
    assert!(err.downcast_ref::<bsr::pool::Cancelled>().is_some());
    drop(pool);

    // "Unplug", reopen: the hashes are on the drive; only the rest is hashed.
    let mut pool = Pool::open(&[root]).unwrap();
    assert!(pool.members[0].cache.len() >= 15);
    let count = Count::default();
    let r = pool.reconcile(&Scope::All, &Opts { force: true, linking: None }, &count).unwrap();
    let hashed_now = count.0.load(std::sync::atomic::Ordering::SeqCst);
    assert!(hashed_now <= 25, "re-hashed {hashed_now} files");
    assert_eq!(pool.live_files(), 40);
    assert!(r.errors == 0);
    // Finished: the cache is gone.
    assert!(pool.members[0].cache.is_empty());
    assert!(!t.a().join(".bitscanrepair").join(bsr::hashcache::CACHE_FILE).exists());
}

#[test]
fn paused_hash_check_resumes() {
    let t = Tmp::new("resume-verify");
    for i in 0..30 {
        write(&t.a().join(format!("f{i}.bin")), &data(2000 + i, i as u8));
    }
    let mut pool = two_drive_pool(&t);
    pool.read_lanes = 1;
    let since = bsr::fsutil::now_secs() + 1;
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let stop = PauseAfter { limit: 20, seen: Default::default() };
    assert!(pool.verify_since(since, &stop).is_err());
    let count = Count::default();
    let r = pool.verify_since(since, &count).unwrap();
    let read = count.0.load(std::sync::atomic::Ordering::SeqCst);
    // 30 files × 2 drives = 60 reads in total; the first run did at least ~20.
    assert!(read < 60 && read > 0, "read {read}");
    assert_eq!(r.unrecoverable, 0);
}

#[test]
fn vanished_drive_stops_the_scan() {
    let t = Tmp::new("vanish");
    write(&t.a().join("x.txt"), b"hello");
    let mut pool = two_drive_pool(&t);
    // Drive B disappears (its folder is gone).
    fs::rename(t.b(), t.0.join("B-gone")).unwrap();
    let err = pool.reconcile(&Scope::All, &Opts { force: true, linking: None }, &NullReporter).unwrap_err();
    assert!(err.downcast_ref::<bsr::pool::Disconnected>().is_some(), "{err:#}");
    // Nothing was deleted on A.
    assert!(t.a().join("x.txt").exists());
}

#[test]
fn trash_is_kept_until_emptied_by_hand() {
    use bsr::fsutil::{bin_usage, empty_bin, META_DIR};
    let t = Tmp::new("bins");
    write(&t.a().join("x.txt"), b"x");
    let pool = two_drive_pool(&t);
    drop(pool);
    // A trash session from long ago, on drive A.
    let old = t.a().join(META_DIR).join("trash").join("20200101-000000");
    write(&old.join("old.txt"), b"12345");
    let pool = Pool::open(&[t.a(), t.b()]).unwrap();
    drop(pool);
    assert!(old.join("old.txt").exists(), "nothing may be removed automatically");
    assert_eq!(bin_usage(&t.a(), "trash"), (1, 5));
    assert_eq!(empty_bin(&t.a(), "trash").unwrap(), (1, 5));
    assert_eq!(bin_usage(&t.a(), "trash"), (0, 0));
    assert!(empty_bin(&t.a(), "../x").is_err());
    assert!(t.a().join("x.txt").exists() && t.b().join("x.txt").exists());
}

#[test]
fn paused_protect_resumes_with_a_scan_of_that_folder() {
    let t = Tmp::new("resume-protect");
    for i in 0..30 {
        write(&t.a().join(format!("photos/p{i}.jpg")), &data(2500 + i, i as u8));
    }
    write(&t.a().join("other/x.txt"), b"not protected");
    // A pool that protects only the folders chosen; protecting "photos" is paused part-way.
    let root = Pool::init(&t.a(), "P", "A", false).unwrap();
    let mut pool = Pool::open(&[root.clone()]).unwrap();
    pool.read_lanes = 1;
    let stop = PauseAfter { limit: 10, seen: Default::default() };
    let err = pool.protect("photos", &stop).unwrap_err();
    assert!(err.downcast_ref::<bsr::pool::Cancelled>().is_some());
    drop(pool);

    // Resume as the app does: a scan of that folder. Only the rest is hashed.
    let mut pool = Pool::open(&[root]).unwrap();
    assert!(pool.layout.covered("photos"));
    let count = Count::default();
    let r = pool.reconcile(&Pool::scope_at("photos"), &Opts { force: true, linking: None }, &count).unwrap();
    let hashed_now = count.0.load(std::sync::atomic::Ordering::SeqCst);
    assert!(hashed_now <= 20, "re-hashed {hashed_now} files");
    assert_eq!(r.errors, 0);
    assert_eq!(pool.live_files(), 30);
    assert!(!pool.layout.covered("other"));
}
