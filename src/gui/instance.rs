//! Only one copy of the app runs at a time.
//!
//! The first copy holds a lock on `instance.lock` in the config folder for as
//! long as it runs (the system drops the lock when the process ends, also after
//! a crash) and listens on a local port, written with a random key and its
//! version to `instance.json`. A second copy can then ask it to show its window
//! ("open") or to quit ("quit"), so a newer version can take its place.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bsr::registry::config_dir;
use serde::{Deserialize, Serialize};

use super::tray::Shared;

#[derive(Serialize, Deserialize)]
struct Info {
    port: u16,
    key: String,
    version: String,
    pid: u32,
}

/// Held by the running copy: the lock is released when it is dropped.
pub struct Instance {
    _lock: File,
    listener: Option<TcpListener>,
    key: String,
}

/// The copy that already runs.
pub struct Other {
    info: Option<Info>,
}

impl Other {
    /// Its version, if it said.
    pub fn version(&self) -> Option<&str> {
        self.info.as_ref().map(|i| i.version.as_str())
    }

    /// Ask it to show its window. False if it did not answer.
    pub fn open(&self) -> bool {
        self.send("open")
    }

    /// Ask it to quit. False if it did not answer.
    pub fn quit(&self) -> bool {
        self.send("quit")
    }

    fn send(&self, cmd: &str) -> bool {
        let Some(i) = &self.info else { return false };
        let Ok(mut s) = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, i.port).into(), Duration::from_secs(2)) else { return false };
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        if writeln!(s, "{} {cmd}", i.key).is_err() {
            return false;
        }
        let mut answer = String::new();
        BufReader::new(s).read_line(&mut answer).is_ok() && answer.trim() == "ok"
    }
}

fn lock_path() -> PathBuf {
    config_dir().join("instance.lock")
}

fn info_path() -> PathBuf {
    config_dir().join("instance.json")
}

fn try_lock() -> Option<File> {
    let dir = config_dir();
    let _ = fs::create_dir_all(&dir);
    let f = OpenOptions::new().create(true).truncate(false).write(true).open(lock_path()).ok()?;
    match f.try_lock() {
        Ok(()) => Some(f),
        Err(_) => None,
    }
}

fn read_info() -> Option<Info> {
    fs::read_to_string(info_path()).ok().and_then(|s| serde_json::from_str(&s).ok())
}

/// Become the running copy, or find the one that runs.
pub fn acquire() -> Result<Instance, Other> {
    match try_lock() {
        Some(lock) => Ok(start(lock)),
        None => {
            // It may still be starting: give it a moment to write its address.
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                let info = read_info();
                if info.is_some() || Instant::now() > until {
                    return Err(Other { info });
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Wait until the running copy has quit, then become the running copy.
pub fn take_over(timeout: Duration) -> Option<Instance> {
    let until = Instant::now() + timeout;
    loop {
        if let Some(lock) = try_lock() {
            return Some(start(lock));
        }
        if Instant::now() > until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn start(lock: File) -> Instance {
    let key = uuid::Uuid::new_v4().simple().to_string();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok();
    if let Some(port) = listener.as_ref().and_then(|l| l.local_addr().ok()).map(|a| a.port()) {
        let info = Info { port, key: key.clone(), version: bsr::VERSION.to_string(), pid: std::process::id() };
        let tmp = config_dir().join("instance.json.tmp");
        if fs::write(&tmp, serde_json::to_string(&info).unwrap_or_default()).is_ok() {
            let _ = fs::rename(tmp, info_path());
        }
    }
    Instance { _lock: lock, listener, key }
}

impl Instance {
    /// Answer other copies: "open" shows the window, "quit" ends the app.
    pub fn serve(&mut self, shared: Arc<Shared>) {
        let Some(listener) = self.listener.take() else { return };
        let key = self.key.clone();
        let _ = std::thread::Builder::new().name("bsr-instance".into()).spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut line = String::new();
                if BufReader::new(&s).read_line(&mut line).is_err() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                if parts.next() != Some(key.as_str()) {
                    continue;
                }
                let cmd = parts.next().unwrap_or("");
                let ok = matches!(cmd, "open" | "quit");
                let _ = writeln!(s, "{}", if ok { "ok" } else { "?" });
                match cmd {
                    "open" => shared.open(),
                    "quit" => shared.exit(),
                    _ => {}
                }
            }
        });
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // Only the running copy writes this file, so it is ours to remove.
        let _ = fs::remove_file(info_path());
    }
}
