//! The bit refresh age of a drive: when its data was last written or
//! refreshed, and the record of the last bit refresh job.

use std::fs;
use std::path::{Path, PathBuf};

use bsr::fsutil::now_secs;
use bsr::pool::{read_pool_file, NullReporter, Opts, Pool, Scope};

struct Tmp(PathBuf);
impl Tmp {
    fn new(name: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("bsr-age-{name}-{}", uuid::Uuid::new_v4()));
        for d in ["A", "B"] {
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

fn member(p: &Pool, label: &str) -> usize {
    p.members.iter().position(|m| m.label == label).unwrap()
}

#[test]
fn age_counts_from_when_files_were_written_until_the_first_refresh() {
    let t = Tmp::new("written");
    write(&t.d("A").join("old/photo.jpg"), b"photo");
    write(&t.d("A").join("doc.txt"), b"doc");
    let (mut p, _) = Pool::create(&t.d("A"), "Home", "Drive A", &NullReporter).unwrap();
    p.link(&t.d("B"), "Drive B", &NullReporter).unwrap();
    let now = now_secs();

    // Drive A: the originals, never refreshed: counted from when they were written there.
    let a = p.refresh_age(member(&p, "Drive A"), "");
    assert_eq!((a.files, a.unknown), (2, 0));
    assert!(a.last.is_none());
    assert!(a.oldest > 0 && (now - a.oldest).abs() < 120, "written just now: {}", a.oldest);
    // Drive B: the app wrote the copies, so they count as fresh.
    let b = p.refresh_age(member(&p, "Drive B"), "");
    assert_eq!((b.files, b.unknown), (2, 0));
    assert!((now - b.oldest).abs() < 120);

    // A file written onto drive A long ago is the oldest data.
    let m = member(&p, "Drive A");
    let old = now - 400 * 86_400;
    p.members[m].own.get_mut("old/photo.jpg").unwrap().w = old;
    let a = p.refresh_age(m, "");
    assert_eq!((a.oldest, a.oldest_path.as_str()), (old, "old/photo.jpg"));
    // Only that folder.
    assert_eq!(p.refresh_age(m, "old").files, 1);
    assert_eq!(p.refresh_age(m, "nothing-here").files, 0);

    // "Older than 30 days" counts from when files were written onto the drive
    // (the scan before the refresh reads the real dates again): nothing is
    // that old here. "All files" rewrites both.
    let id = p.members[m].id;
    assert_eq!(p.refresh_at(id, 30, 0, "", &NullReporter).unwrap().refreshed, 0);
    let r = p.refresh_at(id, 0, 0, "", &NullReporter).unwrap();
    assert_eq!(r.refreshed, 2);
    let a = p.refresh_age(m, "");
    assert!((now_secs() - a.oldest).abs() < 120, "everything is fresh now");
    let last = a.last.clone().expect("the refresh is recorded");
    assert_eq!((last.files, last.min_age_days, last.scope.as_str()), (2, 0, ""));

    // The record is kept on the drive itself, and read again when the pool opens.
    assert_eq!(read_pool_file(&t.d("A")).unwrap().last_refresh, Some(last.clone()));
    assert!(read_pool_file(&t.d("B")).unwrap().last_refresh.is_none(), "drive B was not refreshed");
    drop(p);
    let p = Pool::open(&[t.d("A"), t.d("B")]).unwrap();
    assert_eq!(p.refresh_age(member(&p, "Drive A"), "").last, Some(last));
    assert!(p.refresh_age(member(&p, "Drive B"), "").last.is_none());
}

#[test]
fn unknown_write_dates_are_read_by_the_next_scan() {
    let t = Tmp::new("unknown");
    write(&t.d("A").join("a.txt"), b"a");
    let (mut p, _) = Pool::create(&t.d("A"), "Home", "Drive A", &NullReporter).unwrap();
    // As in a manifest saved before write dates were kept.
    for e in p.members[0].own.values_mut() {
        e.w = 0;
        e.r = 0;
    }
    p.save().unwrap();
    let mut p = Pool::open(&[t.d("A")]).unwrap();
    let a = p.refresh_age(0, "");
    assert_eq!((a.files, a.unknown, a.oldest), (1, 1, 0));
    p.reconcile(&Scope::All, &Opts::default(), &NullReporter).unwrap();
    let a = p.refresh_age(0, "");
    assert_eq!(a.unknown, 0);
    assert!((now_secs() - a.oldest).abs() < 120);
    // Kept in the manifest.
    let p = Pool::open(&[t.d("A")]).unwrap();
    assert_eq!(p.refresh_age(0, "").unknown, 0);
}

#[test]
fn each_file_shows_its_oldest_copy() {
    let t = Tmp::new("per-file");
    write(&t.d("A").join("x.txt"), b"x");
    let (mut p, _) = Pool::create(&t.d("A"), "Home", "Drive A", &NullReporter).unwrap();
    p.link(&t.d("B"), "Drive B", &NullReporter).unwrap();
    let old = now_secs() - 900 * 86_400;
    let b = member(&p, "Drive B");
    let e = p.members[b].own.get_mut("x.txt").unwrap();
    e.w = old;
    e.r = 0;
    assert_eq!(p.write_age("x.txt"), old, "the older copy counts");
    assert_eq!(p.write_age("missing.txt"), 0);
}

#[test]
fn refresh_only_the_chosen_files_and_folders() {
    let t = Tmp::new("chosen");
    for f in ["pick/a.txt", "pick/sub/b.txt", "leave/c.txt", "one.txt", "two.txt"] {
        write(&t.d("A").join(f), f.as_bytes());
    }
    let (mut p, _) = Pool::create(&t.d("A"), "Home", "Drive A", &NullReporter).unwrap();
    p.link(&t.d("B"), "Drive B", &NullReporter).unwrap();
    let m = member(&p, "Drive A");
    let id = p.members[m].id;
    let before: Vec<(String, i64)> = p.members[m].own.values().map(|e| (e.p.clone(), e.r)).collect();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let r = p.refresh_paths(id, 0, 0, &["pick".to_string(), "one.txt".to_string()], &NullReporter).unwrap();
    assert_eq!(r.refreshed, 3, "{r:?}");
    for (path, was) in before {
        let now = p.members[m].own[&path].r;
        let chosen = path.starts_with("pick/") || path == "one.txt";
        if p.members[m].own[&path].k == bsr::manifest::Kind::File {
            assert_eq!(now != was, chosen, "{path}");
        }
    }
    assert_eq!(p.refresh_age(m, "").last.unwrap().scope, "pick and 1 more");
    // The files are still intact on both drives.
    for f in ["pick/a.txt", "pick/sub/b.txt", "one.txt"] {
        assert_eq!(fs::read(t.d("A").join(f)).unwrap(), f.as_bytes());
    }
}

#[test]
fn refresh_needs_a_second_drive_to_repair_from() {
    let t = Tmp::new("alone");
    write(&t.d("A").join("x.txt"), b"x");
    let (mut p, _) = Pool::create(&t.d("A"), "Home", "Drive A", &NullReporter).unwrap();
    p.link(&t.d("B"), "Drive B", &NullReporter).unwrap();
    drop(p);
    // Only drive A connected: nothing to repair a rotten file from.
    let mut p = Pool::open(&[t.d("A")]).unwrap();
    let id = p.members[0].id;
    let err = p.refresh_paths(id, 0, 0, &[], &NullReporter).unwrap_err();
    assert!(format!("{err:#}").contains("second drive"), "{err:#}");
}

#[test]
fn only_secured_files_are_refreshed_and_rotten_ones_are_written_back() {
    let t = Tmp::new("secured");
    for f in ["good.txt", "rotten.txt", "damaged.txt"] {
        write(&t.d("A").join(f), format!("content of {f}").as_bytes());
    }
    let (mut p, _) = Pool::create(&t.d("A"), "Home", "Drive A", &NullReporter).unwrap();
    p.link(&t.d("B"), "Drive B", &NullReporter).unwrap();
    let m = member(&p, "Drive A");
    let id = p.members[m].id;
    // A file known to be damaged is not secured: left out.
    p.problems.insert("damaged.txt".into(), "damaged on \"Drive B\"".into());
    // Bit rot on drive A, same size and time, so a scan does not see it.
    let abs = t.d("A").join("rotten.txt");
    let md = fs::metadata(&abs).unwrap();
    let mut bytes = fs::read(&abs).unwrap();
    bytes[0] ^= 0x20;
    fs::write(&abs, &bytes).unwrap();
    fs::File::options().write(true).open(&abs).unwrap().set_modified(md.modified().unwrap()).unwrap();

    let r = p.refresh_paths(id, 0, 0, &[], &NullReporter).unwrap();
    assert_eq!(r.refreshed, 1, "only good.txt is rewritten: {r:?}");
    // The rotten copy was written back from drive B's good copy.
    assert_eq!(fs::read(&abs).unwrap(), b"content of rotten.txt");
    assert_eq!(fs::read(t.d("B").join("rotten.txt")).unwrap(), b"content of rotten.txt");
}
