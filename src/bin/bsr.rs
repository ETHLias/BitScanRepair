//! `bsr` — command-line interface to BitScanRepair (headless use and testing).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use anyhow::{bail, Result};
use bsr::pool::{Level, Opts, Pool, Reporter, Scope, SyncPaused};
use bsr::watch::{rel_in, watch, Dirty};

const HELP: &str = "\
bsr — BitScanRepair command line

USAGE:
  bsr create  --name NAME [--label L] [--chosen] FOLDER
                                                   Make FOLDER a new pool and hash it
                                                   (--chosen: protect nothing yet; add folders with `protect`)
  bsr link    [--label L] MEMBER NEW_FOLDER        Add NEW_FOLDER as a mirror of MEMBER's pool
  bsr sync    [--force] [--at REL] MEMBER...       Mirror changes between connected members
  bsr verify  [--at REL] MEMBER...                 Hash check every copy, repair damage
  bsr refresh [--days N] [--at REL] MEMBER [OTHER...]
                                                   Bit refresh MEMBER (first folder); others = reference
                                                   (--at: only that file or folder / sub-pool; repeat
                                                   --at for several. Leaves free space on the drive:
                                                   files that do not fit are skipped)
  bsr status  MEMBER...                            Show pool state
  bsr watch   MEMBER...                            Monitor and mirror changes live (Ctrl+C to stop)
  bsr mkdir   --path REL MEMBER...                 Create a folder in the pool
  bsr import  [--dest REL] --src PATH... MEMBER... Copy outside files into the pool
  bsr rm      --path REL MEMBER...                 Delete from the pool (to trash)
  bsr mv      --path REL --to REL MEMBER...        Rename/move inside the pool
  bsr unlink  --label L MEMBER...                  Remove a disconnected (failed) drive from the pool
  bsr rename  --name N MEMBER...                   Rename the pool
  bsr rename-drive --label OLD --name NEW MEMBER...
                                                   Rename a drive of the pool (connected or not)
  bsr smart   [--admin] FOLDER...                  SMART health of the drive(s) holding FOLDER (read only;
                                                   --admin asks for administrator rights to read all values)
  bsr version                                      Show the version

POOL TREE (protected folders, sub-pools, pools inside pools):
  bsr tree      MEMBER...                          Show what the pool protects
  bsr protect   --path REL MEMBER...               Protect a folder (\"\" = the whole pool folder) and hash it
  bsr unprotect --path REL MEMBER...               Stop protecting a folder (its files are not touched)
  bsr leave-out --path REL MEMBER...               Leave a folder inside a protected one out
  bsr include   --path REL MEMBER...               Take a left-out folder back in
  bsr subpool   --path REL --name N MEMBER...      Make a folder a sub-pool (--remove: undo)
  bsr join      --path REL MEMBER...               Join the pool whose folder is REL into this pool

A pool keeps up to 2 copies live at the same time (2 drives connected). It may
have more drives, used in turn: unplug one, connect another.
";

#[cfg(feature = "pro")]
const PRO_HELP: &str = "
PRO EDITION:
  bsr license KEY | --remove                       Activate or remove a Pro license key
  bsr report  --out FILE.html [--verify] MEMBER... Write an integrity report (--verify: hash check first)
  bsr history MEMBER...                            List earlier versions of replaced/deleted files
  bsr restore --version N MEMBER...                Restore version N from `bsr history`
Pro keeps 3 or more copies live at the same time.
";
#[cfg(not(feature = "pro"))]
const PRO_HELP: &str = "";

struct Cli {
    cancel: Arc<AtomicBool>,
}

impl Reporter for Cli {
    fn log(&self, level: Level, msg: &str) {
        let tag = match level {
            Level::Info => "  ",
            Level::Ok => "✔ ",
            Level::Warn => "! ",
            Level::Error => "✘ ",
        };
        eprintln!("{tag}{msg}");
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
struct Args {
    cmd: String,
    name: Option<String>,
    label: Option<String>,
    days: u64,
    force: bool,
    dest: String,
    path: Option<String>,
    to: Option<String>,
    srcs: Vec<PathBuf>,
    folders: Vec<PathBuf>,
    out: Option<PathBuf>,
    verify: bool,
    remove: bool,
    version: Option<usize>,
    chosen: bool,
    at: String,
    /// Every --at given (refresh takes several).
    ats: Vec<String>,
    admin: bool,
}

fn parse() -> Result<Args> {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    a.cmd = it.next().unwrap_or_default();
    while let Some(x) = it.next() {
        let mut val = |n: &str| it.next().ok_or_else(|| anyhow::anyhow!("{n} needs a value"));
        match x.as_str() {
            "--name" => a.name = Some(val("--name")?),
            "--label" => a.label = Some(val("--label")?),
            "--days" => a.days = val("--days")?.parse()?,
            "--force" => a.force = true,
            "--admin" => a.admin = true,
            "--dest" => a.dest = val("--dest")?,
            "--path" => a.path = Some(val("--path")?),
            "--to" => a.to = Some(val("--to")?),
            "--src" => a.srcs.push(PathBuf::from(val("--src")?)),
            "--out" => a.out = Some(PathBuf::from(val("--out")?)),
            "--verify" => a.verify = true,
            "--remove" => a.remove = true,
            "--chosen" => a.chosen = true,
            "--at" => {
                a.at = val("--at")?;
                a.ats.push(a.at.clone());
            }
            "--version" => a.version = Some(val("--version")?.parse()?),
            "-h" | "--help" => a.cmd = "help".into(),
            _ if x.starts_with("--") => bail!("unknown option {x}"),
            _ => a.folders.push(PathBuf::from(x)),
        }
    }
    Ok(a)
}

fn default_label(p: &std::path::Path) -> String {
    p.canonicalize()
        .ok()
        .and_then(|c| c.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "Drive".into())
}

fn print_tree(pool: &Pool) {
    let l = &pool.layout;
    println!("Pool \"{}\"", pool.name);
    let mut rows: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for a in l.tops() {
        rows.entry(a).or_default().push("protected".into());
    }
    for (k, n) in &l.subpools {
        rows.entry(k.clone()).or_default().insert(0, format!("sub-pool \"{n}\""));
    }
    for k in &l.excluded {
        rows.entry(k.clone()).or_default().push("left out".into());
    }
    for (k, n) in &pool.nested {
        rows.entry(k.clone()).or_default().push(format!("folder of pool \"{}\" on {} (not touched: join or leave out)", n.name, n.drives.join(", ")));
    }
    if rows.is_empty() {
        println!("  nothing protected yet: use `bsr protect --path REL ...`");
    }
    for (k, what) in rows {
        let depth = if k.is_empty() { 0 } else { k.matches('/').count() + 1 };
        let name = if k.is_empty() { "(whole pool folder)".to_string() } else { format!("{}/", bsr::fsutil::name_of(&k)) };
        let files = pool.canon.values().filter(|e| e.live() && e.k == bsr::manifest::Kind::File && bsr::fsutil::is_under(&e.p, &k)).count();
        println!("  {}{name}  [{}]  {files} file(s)  ({})", "  ".repeat(depth), what.join(", "), if k.is_empty() { "/".into() } else { k.clone() });
    }
}

fn print_status(pool: &Pool) {
    println!("Pool \"{}\" ({})", pool.name, pool.id);
    for k in &pool.known {
        match pool.members.iter().find(|m| m.id == k.id) {
            Some(m) => println!("  ● {:<16} {}", k.label, m.root.display()),
            None => println!("  ○ {:<16} (not connected)", k.label),
        }
    }
    let files = pool.live_files();
    let dirs = pool.canon.values().filter(|e| e.live() && e.k == bsr::manifest::Kind::Dir).count();
    let bytes: u64 = pool.canon.values().filter(|e| e.live()).map(|e| e.sz).sum();
    let full = pool.canon.values().filter(|e| e.live() && e.k == bsr::manifest::Kind::File && pool.copies(&e.p) == pool.known.len()).count();
    println!("  {files} files, {dirs} folders, {:.1} MB; {full}/{files} files have all {} copies", bytes as f64 / 1e6, pool.known.len());
    let now = bsr::fsutil::now_secs();
    for (i, m) in pool.members.iter().enumerate() {
        let a = pool.refresh_age(i, "");
        if a.files == 0 {
            continue;
        }
        let last = match &a.last {
            Some(l) => format!("last bit refresh {} ({} ago, {} file(s))", bsr::fsutil::fmt_date(l.at), bsr::fsutil::fmt_age(now - l.at), l.files),
            None => "no bit refresh yet".to_string(),
        };
        let oldest = if a.oldest > 0 {
            format!("oldest data written or refreshed {} ago ({}, \"{}\")", bsr::fsutil::fmt_age(now - a.oldest), bsr::fsutil::fmt_date(a.oldest), a.oldest_path)
        } else {
            "write dates not read yet (run sync)".to_string()
        };
        println!("  ♻ {}: {last}; {oldest}", m.label);
    }
    for m in &pool.members {
        for i in &m.issues {
            println!("  ! {}: {i}", m.label);
        }
    }
    for w in &pool.warnings {
        println!("  ! {w}");
    }
    for (p, why) in &pool.problems {
        println!("  ✘ {p}: {why}");
    }
}

#[cfg(feature = "pro")]
fn pro_cmd(a: &Args, rep: &Cli, need: &dyn Fn(usize) -> Result<()>) -> Result<()> {
    use bsr::pro::{history, license, report};
    if a.cmd == "license" {
        if a.remove {
            license::deactivate()?;
            println!("License removed; this PC now runs the free edition.");
        } else {
            need(1)?;
            let key: String = a.folders.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let l = license::activate(&key)?;
            println!("BitScanRepair Pro activated, licensed to {} (license {}, issued {}).", l.name, l.id, l.issued);
        }
        return Ok(());
    }
    if !bsr::edition::is_pro() {
        bail!("`bsr {}` needs BitScanRepair Pro: activate a key with `bsr license KEY`", a.cmd);
    }
    need(1)?;
    let mut pool = Pool::open(&a.folders)?;
    match a.cmd.as_str() {
        "report" => {
            let out = a.out.clone().ok_or_else(|| anyhow::anyhow!("--out FILE.html is required"))?;
            let check = if a.verify {
                let started = bsr::fsutil::now_secs();
                let t0 = std::time::Instant::now();
                let r = pool.verify(rep)?;
                println!("{}", r.summary());
                Some(report::CheckRun { started, secs: t0.elapsed().as_secs(), report: r })
            } else {
                None
            };
            let who = license::current().map(|l| l.name).unwrap_or_default();
            report::write_html(&pool, check.as_ref(), &who, &out)?;
            println!("report written to {}", out.display());
        }
        "history" => {
            let list = history::list(&pool);
            if list.is_empty() {
                println!("no earlier versions on the connected drives");
            }
            for (i, v) in list.iter().enumerate() {
                let when = chrono::DateTime::from_timestamp(v.at, 0).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
                println!("{:>4}  {when}  {:>12} B  {}  [{}]{}", i + 1, v.size, v.rel, v.drives.join(", "), if v.current { "" } else { "  (deleted)" });
            }
        }
        _ => {
            let n = a.version.ok_or_else(|| anyhow::anyhow!("--version N is required (see `bsr history`)"))?;
            let list = history::list(&pool);
            let v = n.checked_sub(1).and_then(|i| list.get(i)).ok_or_else(|| anyhow::anyhow!("no version {n}; run `bsr history` first"))?;
            let r = history::restore(&mut pool, v, rep)?;
            println!("{}", r.summary());
        }
    }
    Ok(())
}

fn run() -> Result<()> {
    #[cfg(feature = "pro")]
    bsr::pro::license::init();
    let a = parse()?;
    let cancel = Arc::new(AtomicBool::new(false));
    let rep = Cli { cancel: cancel.clone() };
    let need = |n: usize| -> Result<()> {
        if a.folders.len() < n {
            bail!("not enough folders given\n\n{HELP}");
        }
        Ok(())
    };
    match a.cmd.as_str() {
        "create" => {
            need(1)?;
            let name = a.name.clone().unwrap_or_else(|| default_label(&a.folders[0]));
            let label = a.label.clone().unwrap_or_else(|| default_label(&a.folders[0]));
            let (pool, r) = if a.chosen {
                let root = Pool::init(&a.folders[0], &name, &label, false)?;
                (Pool::open(&[root])?, bsr::pool::Report::default())
            } else {
                Pool::create(&a.folders[0], &name, &label, &rep)?
            };
            println!("{}", r.summary());
            print_status(&pool);
            print_tree(&pool);
        }
        "link" => {
            need(2)?;
            let mut pool = Pool::open(&a.folders[..1])?;
            let label = a.label.clone().unwrap_or_else(|| default_label(&a.folders[1]));
            let r = pool.link(&a.folders[1], &label, &rep)?;
            println!("{}", r.summary());
            print_status(&pool);
        }
        "sync" => {
            need(1)?;
            let mut pool = Pool::open(&a.folders)?;
            let r = pool.reconcile(&Pool::scope_at(&a.at), &Opts { force: a.force, linking: None }, &rep)?;
            println!("{}", r.summary());
        }
        "verify" => {
            need(1)?;
            let mut pool = Pool::open(&a.folders)?;
            let r = pool.verify_at(0, &a.at, &rep)?;
            println!("{}", r.summary());
            print_status(&pool);
        }
        "refresh" => {
            need(1)?;
            let mut pool = Pool::open(&a.folders)?;
            let target = bsr::pool::read_pool_file(&a.folders[0].canonicalize()?)?.member_id;
            let r = pool.refresh_paths(target, a.days, 0, &a.ats, &rep)?;
            println!("{}", r.summary());
        }
        "status" => {
            need(1)?;
            print_status(&Pool::open(&a.folders)?);
        }
        "tree" => {
            need(1)?;
            let mut pool = Pool::open(&a.folders)?;
            // A quick scan finds pools inside this one.
            pool.reconcile(&Scope::All, &Opts::default(), &rep)?;
            print_tree(&pool);
        }
        "protect" | "unprotect" | "leave-out" | "include" | "subpool" | "join" => {
            need(1)?;
            let mut pool = Pool::open(&a.folders)?;
            let path = a.path.clone().ok_or_else(|| anyhow::anyhow!("--path REL is required (\"\" = the whole pool folder)"))?;
            let path = path.trim_matches('/').replace('\\', "/");
            match a.cmd.as_str() {
                "protect" => println!("{}", pool.protect(&path, &rep)?.summary()),
                "unprotect" => pool.unprotect(&path)?,
                "leave-out" => {
                    pool.reconcile(&Scope::All, &Opts::default(), &rep)?;
                    pool.leave_out(&path)?
                }
                "include" => println!("{}", pool.include_again(&path, &rep)?.summary()),
                "subpool" if a.remove => pool.remove_subpool(&path)?,
                "subpool" => {
                    let name = a.name.clone().unwrap_or_else(|| bsr::fsutil::name_of(&path).to_string());
                    pool.make_subpool(&path, &name)?
                }
                _ => println!("{}", pool.join(&path, &rep)?.summary()),
            }
            print_tree(&pool);
        }
        "mkdir" | "rm" | "mv" | "import" => {
            need(1)?;
            let mut pool = Pool::open(&a.folders)?;
            let path = a.path.clone().unwrap_or_default();
            let r = match a.cmd.as_str() {
                "mkdir" => pool.mkdir(bsr::fsutil::parent_rel(&path), bsr::fsutil::name_of(&path), &rep)?,
                "rm" => pool.delete(&[path], &rep)?,
                "mv" => pool.move_paths(&[(path, a.to.clone().unwrap_or_default())], &rep)?,
                _ => pool.import(&a.srcs, &a.dest, &rep)?,
            };
            println!("{}", r.summary());
        }
        "rename" => {
            need(1)?;
            let name = a.name.clone().ok_or_else(|| anyhow::anyhow!("--name is required"))?;
            let mut pool = Pool::open(&a.folders)?;
            pool.rename_pool(&name)?;
            print_status(&pool);
        }
        "rename-drive" => {
            need(1)?;
            let old = a.label.clone().ok_or_else(|| anyhow::anyhow!("--label (the drive's current name) is required"))?;
            let name = a.name.clone().ok_or_else(|| anyhow::anyhow!("--name (the new name) is required"))?;
            let mut pool = Pool::open(&a.folders)?;
            let id = pool.known.iter().find(|k| k.label == old).map(|k| k.id).ok_or_else(|| anyhow::anyhow!("no drive \"{old}\" in this pool"))?;
            pool.rename_drive(id, &name)?;
            print_status(&pool);
        }
        "unlink" => {
            need(1)?;
            let label = a.label.clone().ok_or_else(|| anyhow::anyhow!("--label of the drive to remove is required"))?;
            let mut pool = Pool::open(&a.folders)?;
            let id = pool.known.iter().find(|k| k.label == label).map(|k| k.id).ok_or_else(|| anyhow::anyhow!("no drive \"{label}\" in this pool"))?;
            pool.remove_member(id)?;
            println!("drive \"{label}\" removed from the pool (its files were not touched)");
            print_status(&pool);
        }
        "smart" => {
            need(1)?;
            for f in &a.folders {
                println!("== {}", f.display());
                match if a.admin { bsr::smart::check_elevated(f) } else { bsr::smart::check(f) } {
                    Ok(r) => r.lines().iter().for_each(|l| println!("{l}")),
                    Err(e) => println!("SMART: {e:#}"),
                }
            }
        }
        "version" | "edition" | "--version" => {
            #[cfg(feature = "pro")]
            if let Some(l) = bsr::pro::license::current() {
                println!("BitScanRepair {} Pro, licensed to {} (license {})", env!("BSR_VERSION"), l.name, l.id);
                return Ok(());
            }
            println!("BitScanRepair {}: up to {} copies live at the same time (drives connected per pool)", env!("BSR_VERSION"), bsr::edition::FREE_MAX_COPIES);
        }
        #[cfg(feature = "pro")]
        "license" | "report" | "history" | "restore" => pro_cmd(&a, &rep, &need)?,
        "watch" => {
            need(1)?;
            let mut pool = Pool::open(&a.folders)?;
            let r = pool.reconcile(&Scope::All, &Opts::default(), &rep)?;
            println!("initial sync: {}", r.summary());
            let roots: Vec<PathBuf> = pool.members.iter().map(|m| m.root.clone()).collect();
            let (tx, rx) = mpsc::channel::<PathBuf>();
            let _w = watch(&roots, move |p| {
                let _ = tx.send(p);
            })?;
            println!("watching {} folder(s); Ctrl+C to stop", roots.len());
            let mut dirty = Dirty::default();
            loop {
                match rx.recv_timeout(Duration::from_millis(300)) {
                    Ok(p) => {
                        if let Some(rel) = rel_in(&roots, &p) {
                            dirty.add(rel);
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(_) => break,
                }
                if let Some(paths) = dirty.take_if_quiet(Duration::from_millis(1500)) {
                    match pool.reconcile(&Scope::Paths(paths), &Opts::default(), &rep) {
                        Ok(r) => {
                            if r.copied + r.deleted + r.conflicts + r.errors > 0 {
                                println!("{}", r.summary());
                            }
                            dirty.add_later(r.retry);
                        }
                        Err(e) if e.downcast_ref::<SyncPaused>().is_some() => {
                            eprintln!("! {e}\n  Run `bsr sync --force ...` after checking the drives.");
                        }
                        Err(e) => eprintln!("✘ {e:#}"),
                    }
                }
            }
        }
        _ => {
            print!("{HELP}{PRO_HELP}");
        }
    }
    Ok(())
}

fn main() {
    // Started again with administrator rights only to read a drive's SMART data.
    if let Some(code) = bsr::smart::helper_main() {
        std::process::exit(code);
    }
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
