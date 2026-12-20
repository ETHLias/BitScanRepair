//! SMART health of the drive that holds a folder. Read only: nothing is
//! written to the drive and no self-test is started.
//!
//! Linux: UDisks (the desktop's disk service, no admin rights needed); when
//! it has nothing for the drive (USB drives), the drive's own SMART data
//! through ATA pass-through (root only), then `smartctl` if it is installed.
//! Windows: the Windows storage service for the overview, then the drive's
//! own SMART data: the NVMe health log, ATA SMART for SATA drives and ATA
//! pass-through for USB drives. Most of these need administrator rights;
//! [`check_elevated`] asks for them once and reads everything.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Health {
    Good,
    Warning,
    Failing,
    Unknown,
}

impl Health {
    fn worst(self, o: Health) -> Health {
        let rank = |h: Health| match h {
            Health::Good => 0,
            Health::Unknown => 1,
            Health::Warning => 2,
            Health::Failing => 3,
        };
        if rank(o) > rank(self) {
            o
        } else {
            self
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Health::Good => "Good",
            Health::Warning => "Warning",
            Health::Failing => "FAILING",
            Health::Unknown => "Unknown",
        }
    }
}

/// One ATA SMART attribute, as in the drive's table.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SmartAttr {
    pub id: u8,
    pub name: String,
    /// Normalized value (higher is better), its worst so far, and the maker's limit.
    pub value: Option<u8>,
    pub worst: Option<u8>,
    pub thresh: Option<u8>,
    /// The raw counter (its meaning depends on the attribute and the maker).
    pub raw: u64,
    /// The raw value as text, when the source gives a better one.
    pub raw_text: String,
}

impl SmartAttr {
    /// Past the maker's limit now.
    pub fn failing_now(&self) -> bool {
        matches!((self.value, self.thresh), (Some(v), Some(t)) if t > 0 && v <= t)
    }

    pub fn raw_shown(&self) -> String {
        if self.raw_text.is_empty() {
            self.raw.to_string()
        } else {
            self.raw_text.clone()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SmartReport {
    /// The disk ("/dev/sdb", "Disk 2").
    pub device: String,
    pub model: String,
    pub serial: String,
    pub health: Health,
    /// One line: what the health means.
    pub verdict: String,
    /// Values worth showing (name, value).
    pub facts: Vec<(String, String)>,
    /// What is wrong or worth watching.
    pub warnings: Vec<String>,
    /// Where the data came from.
    pub source: String,
    /// What the user can do to see more (e.g. a command needing admin rights).
    pub hint: Option<String>,
    /// The full ATA attribute table (empty for NVMe drives: their values are in `facts`).
    #[serde(default)]
    pub attrs: Vec<SmartAttr>,
    /// More can be read with administrator rights ([`check_elevated`]).
    #[serde(default)]
    pub elevate: bool,
}

impl SmartReport {
    fn new(device: &str, source: &str) -> SmartReport {
        SmartReport {
            device: device.to_string(),
            model: String::new(),
            serial: String::new(),
            health: Health::Unknown,
            verdict: String::new(),
            facts: Vec::new(),
            warnings: Vec::new(),
            source: source.to_string(),
            hint: None,
            attrs: Vec::new(),
            elevate: false,
        }
    }

    /// Set a fact (replacing an earlier value of the same name).
    fn fact(&mut self, k: &str, v: impl Into<String>) {
        let v = v.into();
        if v.is_empty() {
            return;
        }
        match self.facts.iter_mut().find(|(n, _)| n == k) {
            Some(f) => f.1 = v,
            None => self.facts.push((k.to_string(), v)),
        }
    }

    fn warn(&mut self, h: Health, w: String) {
        self.health = self.health.worst(h);
        if !self.warnings.contains(&w) {
            self.warnings.push(w);
        }
    }

    fn finish(mut self) -> SmartReport {
        if self.verdict.is_empty() {
            self.verdict = match self.health {
                Health::Good => "The drive reports no problems.".into(),
                Health::Warning => "The drive works, but reports signs of wear or errors: watch it, and keep your copies on other drives up to date.".into(),
                Health::Failing => "The drive reports that it is failing: copy what matters to another drive and replace it soon.".into(),
                Health::Unknown => "The drive's SMART data could not be read.".into(),
            };
        }
        self
    }

    /// The report as text lines (for the command line and logs).
    pub fn lines(&self) -> Vec<String> {
        let mut v = vec![format!("SMART health: {} ({})", self.health.word(), self.verdict)];
        let what = [self.model.as_str(), self.serial.as_str()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(", serial ");
        v.push(format!("Drive: {} {}", self.device, if what.is_empty() { String::new() } else { format!("({what})") }));
        for (k, val) in &self.facts {
            v.push(format!("  {k}: {val}"));
        }
        for w in &self.warnings {
            v.push(format!("  ! {w}"));
        }
        if !self.attrs.is_empty() {
            v.push("  ID  Attribute                              Value Worst Limit  Raw".into());
            for a in &self.attrs {
                let n = |x: Option<u8>| x.map(|x| x.to_string()).unwrap_or_else(|| "-".into());
                v.push(format!("  {:>3} {:<38} {:>5} {:>5} {:>5}  {}", a.id, a.name, n(a.value), n(a.worst), n(a.thresh), a.raw_shown()));
            }
        }
        if let Some(h) = &self.hint {
            v.push(format!("Hint: {h}"));
        }
        v.push(format!("Source: {}", self.source));
        v
    }
}

/// Check the drive that holds `path`, with the rights the app has.
pub fn check(path: &Path) -> Result<SmartReport> {
    let path = path.canonicalize().with_context(|| format!("{} is not reachable", path.display()))?;
    imp::check(&path).map(SmartReport::finish)
}

/// Check again with administrator rights: this program runs once more to
/// read the drive, after Windows (UAC) or Linux (pkexec) asked the user.
/// Fails if the user says no.
pub fn check_elevated(path: &Path) -> Result<SmartReport> {
    let path = path.canonicalize().with_context(|| format!("{} is not reachable", path.display()))?;
    imp::check_elevated(&path).map(SmartReport::finish)
}

/// The argument that makes the program read SMART and write the result as
/// JSON (the elevated helper of [`check_elevated`]).
pub const HELPER_ARG: &str = "--smart-json";

/// Run as the elevated helper if the command line asks for it: `--smart-json
/// FOLDER OUT.json` (`-` for standard output). Returns the exit code to end with.
pub fn helper_main() -> Option<i32> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.len() != 4 || args[1] != HELPER_ARG {
        return None;
    }
    let res: std::result::Result<SmartReport, String> = check(Path::new(&args[2])).map_err(|e| format!("{e:#}"));
    let json = serde_json::to_vec(&res).unwrap_or_default();
    let ok = if args[3] == "-" {
        use std::io::Write;
        let mut o = std::io::stdout().lock();
        o.write_all(&json).and_then(|_| o.write_all(b"\n")).and_then(|_| o.flush()).is_ok()
    } else {
        std::fs::write(&args[3], json).is_ok()
    };
    Some(if ok { 0 } else { 1 })
}

#[cfg(not(windows))]
fn kelvin(k: f64) -> String {
    format!("{:.0} °C", k - 273.15)
}

fn hours(h: u64) -> String {
    if h >= 24 * 365 {
        format!("{h} h ({:.1} years)", h as f64 / (24.0 * 365.0))
    } else {
        format!("{h} h")
    }
}

fn tb(bytes: u64) -> String {
    format!("{:.2} TB", bytes as f64 / 1e12)
}

/// Common names of ATA SMART attributes.
pub fn attr_name(id: u8) -> &'static str {
    match id {
        1 => "Read error rate",
        2 => "Throughput performance",
        3 => "Spin-up time",
        4 => "Start/stop count",
        5 => "Reallocated sectors",
        7 => "Seek error rate",
        8 => "Seek time performance",
        9 => "Power-on hours",
        10 => "Spin retry count",
        11 => "Calibration retry count",
        12 => "Power cycles",
        13 => "Soft read error rate",
        170 => "Available reserved space",
        171 => "Program fail count",
        172 => "Erase fail count",
        173 => "Wear leveling count",
        174 => "Unexpected power loss",
        175 => "Program fail count (chip)",
        176 => "Erase fail count (chip)",
        177 => "Wear leveling count",
        178 => "Used reserved blocks (chip)",
        179 => "Used reserved blocks",
        180 => "Unused reserved blocks",
        181 => "Program fail count",
        182 => "Erase fail count",
        183 => "Runtime bad blocks",
        184 => "End-to-end errors",
        187 => "Reported uncorrectable errors",
        188 => "Command timeouts",
        189 => "High fly writes",
        190 => "Airflow temperature",
        191 => "G-sense errors",
        192 => "Power-off retracts (unsafe shutdowns)",
        193 => "Load/unload cycles",
        194 => "Temperature",
        195 => "Hardware ECC recovered",
        196 => "Reallocation events",
        197 => "Sectors waiting to be reallocated",
        198 => "Uncorrectable sectors",
        199 => "Cable/interface (CRC) errors",
        200 => "Write error rate",
        202 => "Data address mark errors / life used",
        220 => "Disk shift",
        222 => "Loaded hours",
        223 => "Load retry count",
        224 => "Load friction",
        225 => "Load cycles",
        226 => "Load-in time",
        230 => "Head amplitude / life curve",
        231 => "Life left",
        232 => "Endurance remaining",
        233 => "Media wearout indicator",
        234 => "Average/max erase count",
        235 => "Good block count",
        240 => "Head flying hours",
        241 => "Total LBAs written",
        242 => "Total LBAs read",
        250 => "Read error retry rate",
        254 => "Free fall events",
        _ => "Vendor specific",
    }
}

/// Facts and warnings from an ATA attribute table; the table is kept.
fn ata_values(r: &mut SmartReport, attrs: Vec<SmartAttr>) {
    if r.health == Health::Unknown {
        r.health = Health::Good;
    }
    let get = |id: u8| attrs.iter().find(|a| a.id == id);
    if let Some(t) = get(194).or(get(190)).map(|a| a.raw & 0xFF).filter(|t| *t > 0 && *t < 120) {
        r.fact("Temperature", format!("{t} °C"));
    }
    if let Some(a) = get(9) {
        r.fact("Powered on", hours(a.raw & 0xFFFF_FFFF));
    }
    if let Some(a) = get(12) {
        r.fact("Power cycles", (a.raw & 0xFFFF_FFFF).to_string());
    }
    if let Some(a) = get(192) {
        r.fact("Unsafe shutdowns", format!("{} (power-off retracts)", a.raw & 0xFFFF_FFFF));
    } else if let Some(a) = get(174) {
        r.fact("Unsafe shutdowns", format!("{} (unexpected power loss)", a.raw & 0xFFFF_FFFF));
    }
    if let Some(a) = get(193) {
        r.fact("Head load cycles", (a.raw & 0xFFFF_FFFF).to_string());
    }
    if let Some((id, v)) = get(231).or(get(233)).or(get(177)).and_then(|a| a.value.map(|v| (a.id, v))) {
        r.fact("Life left (drive's estimate)", format!("{v} %"));
        if v <= 10 {
            r.warn(Health::Warning, format!("Only {v} % of the rated life is left ({})", attr_name(id)));
        }
    }
    for (id, name, warn) in [
        (5, "Reallocated sectors", true),
        (197, "Sectors waiting to be reallocated", true),
        (198, "Uncorrectable sectors", true),
        (187, "Reported uncorrectable errors", true),
        (10, "Spin retries", true),
        (184, "End-to-end errors", true),
        (199, "Cable/interface (CRC) errors", false),
    ] {
        if let Some(a) = get(id) {
            let raw = a.raw & 0xFFFF_FFFF;
            r.fact(name, raw.to_string());
            if raw > 0 && warn {
                r.warn(Health::Warning, format!("{name}: {raw}"));
            }
            if raw > 0 && !warn {
                r.warnings.push(format!("{name}: {raw} (often a loose or bad cable, not the drive)"));
            }
        }
    }
    for a in &attrs {
        if a.failing_now() {
            r.warn(Health::Failing, format!("{} is past the maker's limit (value {}, limit {})", a.name, a.value.unwrap_or(0), a.thresh.unwrap_or(0)));
        }
    }
    r.attrs = attrs;
}

/// The values of the NVMe SMART / health log.
#[derive(Default)]
struct NvmeLog {
    critical: u64,
    temp_kelvin: Option<u64>,
    spare: Option<u64>,
    spare_thresh: Option<u64>,
    used: Option<u64>,
    bytes_read: Option<u64>,
    bytes_written: Option<u64>,
    power_cycles: Option<u64>,
    hours: Option<u64>,
    unsafe_shutdowns: Option<u64>,
    media_errors: Option<u64>,
    error_log: Option<u64>,
    warn_temp_minutes: Option<u64>,
    crit_temp_minutes: Option<u64>,
}

fn nvme_values(r: &mut SmartReport, n: &NvmeLog) {
    if r.health == Health::Unknown {
        r.health = Health::Good;
    }
    if let Some(k) = n.temp_kelvin.filter(|k| *k > 200) {
        r.fact("Temperature", format!("{} °C", k as i64 - 273));
    }
    if let Some(h) = n.hours {
        r.fact("Powered on", hours(h));
    }
    if let Some(c) = n.power_cycles {
        r.fact("Power cycles", c.to_string());
    }
    if let Some(u) = n.unsafe_shutdowns {
        r.fact("Unsafe shutdowns", u.to_string());
    }
    if let Some(u) = n.used {
        r.fact("Wear (life used)", format!("{u} %"));
        if u >= 90 {
            r.warn(Health::Warning, format!("{u} % of the rated life is used"));
        }
    }
    if let Some(s) = n.spare {
        r.fact("Spare blocks left", format!("{s} %"));
        if n.spare_thresh.map(|m| s <= m).unwrap_or(false) {
            r.warn(Health::Failing, "The spare blocks are used up".into());
        }
    }
    if let Some(w) = n.bytes_written {
        r.fact("Data written", tb(w));
    }
    if let Some(w) = n.bytes_read {
        r.fact("Data read", tb(w));
    }
    if let Some(m) = n.media_errors {
        r.fact("Media errors", m.to_string());
        if m > 0 {
            r.warn(Health::Warning, format!("{m} media (data integrity) errors"));
        }
    }
    if let Some(e) = n.error_log {
        r.fact("Error log entries", format!("{e} (usually harmless: commands the drive refused)"));
    }
    if let Some(m) = n.warn_temp_minutes.filter(|m| *m > 0) {
        r.fact("Time above warning temperature", format!("{m} min"));
    }
    if let Some(m) = n.crit_temp_minutes.filter(|m| *m > 0) {
        r.fact("Time above critical temperature", format!("{m} min"));
    }
    if n.critical != 0 {
        let mut what = Vec::new();
        for (bit, name) in [(1, "spare space low"), (2, "temperature"), (4, "reliability degraded"), (8, "read-only"), (16, "backup memory failed")] {
            if n.critical & bit != 0 {
                what.push(name);
            }
        }
        let h = if n.critical == 2 { Health::Warning } else { Health::Failing };
        r.warn(h, format!("Critical warning: {}", what.join(", ")));
    }
}

/// Parse the 512-byte NVMe SMART / health log page.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn parse_nvme_log(d: &[u8]) -> NvmeLog {
    let u = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
    let u32_at = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap()) as u64;
    NvmeLog {
        critical: d[0] as u64,
        temp_kelvin: Some(u16::from_le_bytes([d[1], d[2]]) as u64),
        spare: Some(d[3] as u64),
        spare_thresh: Some(d[4] as u64),
        used: Some(d[5] as u64),
        bytes_read: Some(u(32).saturating_mul(512_000)),
        bytes_written: Some(u(48).saturating_mul(512_000)),
        power_cycles: Some(u(112)),
        hours: Some(u(128)),
        unsafe_shutdowns: Some(u(144)),
        media_errors: Some(u(160)),
        error_log: Some(u(176)),
        warn_temp_minutes: Some(u32_at(192)),
        crit_temp_minutes: Some(u32_at(196)),
    }
}

/// Parse ATA SMART READ DATA (and READ THRESHOLDS, if read) into the table.
#[cfg_attr(not(any(windows, target_os = "linux", test)), allow(dead_code))]
fn parse_ata(data: &[u8], thresh: Option<&[u8]>) -> Vec<SmartAttr> {
    let mut out = Vec::new();
    for i in 0..30 {
        let e = &data[2 + i * 12..2 + i * 12 + 12];
        let id = e[0];
        if id == 0 {
            continue;
        }
        let raw = e[5..11].iter().rev().fold(0u64, |acc, b| (acc << 8) | *b as u64);
        let t = thresh.and_then(|t| (0..30).map(|k| &t[2 + k * 12..2 + k * 12 + 12]).find(|x| x[0] == id).map(|x| x[1]));
        out.push(SmartAttr { id, name: attr_name(id).to_string(), value: Some(e[3]), worst: Some(e[4]), thresh: t, raw, raw_text: String::new() });
    }
    out
}

/// A SMART data block is valid when its bytes add up to 0 (mod 256).
#[cfg_attr(not(any(windows, target_os = "linux", test)), allow(dead_code))]
fn checksum_ok(d: &[u8]) -> bool {
    d.len() >= 512 && d[..512].iter().fold(0u8, |a, b| a.wrapping_add(*b)) == 0 && d[..512].iter().any(|b| *b != 0)
}

/// Where the smartctl program is, if installed.
fn smartctl_path() -> Option<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    #[cfg(not(windows))]
    dirs.extend(["/usr/sbin", "/sbin", "/usr/local/sbin"].iter().map(std::path::PathBuf::from));
    #[cfg(windows)]
    dirs.push(std::path::PathBuf::from(r"C:\Program Files\smartmontools\bin"));
    let exe = if cfg!(windows) { "smartctl.exe" } else { "smartctl" };
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

fn run(cmd: &mut Command) -> Result<std::process::Output> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // no console window
    }
    cmd.output().with_context(|| format!("could not run {:?}", cmd.get_program()))
}

/// SMART through smartctl's JSON output, run directly or (`elevated`) through
/// pkexec. `Ok(None)` when smartctl is not installed.
fn smartctl(device: &str, elevated: bool) -> Result<Option<SmartReport>> {
    let Some(exe) = smartctl_path() else { return Ok(None) };
    let mut last_msg = String::new();
    for extra in [&[][..], &["-d", "sat"][..]] {
        let mut cmd = if elevated {
            let mut c = Command::new("pkexec");
            c.arg(&exe);
            c
        } else {
            Command::new(&exe)
        };
        let out = run(cmd.args(["-j", "-H", "-A", "-i"]).args(extra).arg(device))?;
        if elevated && matches!(out.status.code(), Some(126) | Some(127)) && out.stdout.is_empty() {
            anyhow::bail!("Administrator rights were not given");
        }
        let j: Value = serde_json::from_slice(&out.stdout).context("smartctl gave no JSON")?;
        let status = j["smartctl"]["exit_status"].as_u64().unwrap_or(0);
        let msgs: Vec<String> = j["smartctl"]["messages"].as_array().map(|a| a.iter().filter_map(|m| m["string"].as_str().map(String::from)).collect()).unwrap_or_default();
        last_msg = msgs.join("; ");
        if status & 0b11 != 0 {
            // Could not open the drive, or it did not understand the command.
            if last_msg.contains("Permission denied") || last_msg.to_lowercase().contains("access is denied") {
                let mut r = SmartReport::new(device, "smartctl");
                r.verdict = "Reading SMART from this drive needs administrator rights.".into();
                r.elevate = true;
                r.hint = Some(if cfg!(windows) {
                    format!("Click “Read all values”, or open a terminal as administrator and run: smartctl -a {device}")
                } else {
                    format!("Click “Read all values”, or run in a terminal: sudo smartctl -a {device}")
                });
                return Ok(Some(r));
            }
            if last_msg.contains("Unknown USB bridge") || last_msg.contains("-d ") {
                continue;
            }
            break;
        }
        let mut r = SmartReport::new(device, if elevated { "smartctl (administrator)" } else { "smartctl" });
        r.model = j["model_name"].as_str().unwrap_or("").to_string();
        r.serial = j["serial_number"].as_str().unwrap_or("").to_string();
        r.health = match j["smart_status"]["passed"].as_bool() {
            Some(true) => Health::Good,
            Some(false) => Health::Failing,
            None => Health::Unknown,
        };
        if status & 0b1000 != 0 {
            r.health = Health::Failing;
        }
        if status & 0b11_0000 != 0 {
            r.warn(Health::Warning, "Some SMART values are, or were, past the maker's limit".into());
        }
        let attrs: Vec<SmartAttr> = j["ata_smart_attributes"]["table"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| {
                let id = a["id"].as_u64()? as u8;
                let byte = |k: &str| a[k].as_u64().map(|v| v as u8);
                Some(SmartAttr {
                    id,
                    name: attr_name(id).to_string(),
                    value: byte("value"),
                    worst: byte("worst"),
                    thresh: byte("thresh"),
                    raw: a["raw"]["value"].as_u64().unwrap_or(0),
                    raw_text: a["raw"]["string"].as_str().unwrap_or("").to_string(),
                })
            })
            .collect();
        if !attrs.is_empty() {
            ata_values(&mut r, attrs);
        }
        if let Some(t) = j["temperature"]["current"].as_u64() {
            r.fact("Temperature", format!("{t} °C"));
        }
        if let Some(h) = j["power_on_time"]["hours"].as_u64() {
            r.fact("Powered on", hours(h));
        }
        if let Some(n) = j["power_cycle_count"].as_u64() {
            r.fact("Power cycles", n.to_string());
        }
        let n = &j["nvme_smart_health_information_log"];
        if n.is_object() {
            let g = |k: &str| n[k].as_u64();
            nvme_values(
                &mut r,
                &NvmeLog {
                    critical: g("critical_warning").unwrap_or(0),
                    temp_kelvin: g("temperature").map(|c| c + 273),
                    spare: g("available_spare"),
                    spare_thresh: g("available_spare_threshold"),
                    used: g("percentage_used"),
                    bytes_read: g("data_units_read").map(|u| u.saturating_mul(512_000)),
                    bytes_written: g("data_units_written").map(|u| u.saturating_mul(512_000)),
                    power_cycles: g("power_cycles"),
                    hours: g("power_on_hours"),
                    unsafe_shutdowns: g("unsafe_shutdowns"),
                    media_errors: g("media_errors"),
                    error_log: g("num_err_log_entries"),
                    warn_temp_minutes: g("warning_temp_time"),
                    crit_temp_minutes: g("critical_comp_time"),
                },
            );
        }
        return Ok(Some(r));
    }
    let mut r = SmartReport::new(device, "smartctl");
    r.verdict = "This drive does not give its SMART data (common for USB enclosures and memory sticks).".into();
    if !last_msg.is_empty() {
        r.warnings.push(format!("smartctl: {last_msg}"));
    }
    Ok(Some(r))
}

#[cfg(target_os = "linux")]
mod sg {
    //! The drive's own SMART data through the kernel's SCSI generic interface
    //! (SG_IO): ATA PASS-THROUGH, which SATA drives (libata) and most USB
    //! enclosures (SCSI-ATA translation bridges) understand. Only root may
    //! send these commands. Read only: SMART READ DATA / THRESHOLDS, SMART
    //! RETURN STATUS and IDENTIFY DEVICE.
    use std::ffi::c_void;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    const SG_IO: u32 = 0x2285;
    const SG_DXFER_NONE: i32 = -1;
    const SG_DXFER_FROM_DEV: i32 = -3;
    const DRIVER_SENSE: u16 = 0x08;
    const SENSE_LEN: usize = 32;

    /// `struct sg_io_hdr` from <scsi/sg.h>.
    #[repr(C)]
    struct SgIoHdr {
        interface_id: i32,
        dxfer_direction: i32,
        cmd_len: u8,
        mx_sb_len: u8,
        iovec_count: u16,
        dxfer_len: u32,
        dxferp: *mut c_void,
        cmdp: *const u8,
        sbp: *mut u8,
        timeout: u32,
        flags: u32,
        pack_id: i32,
        usr_ptr: *mut c_void,
        status: u8,
        masked_status: u8,
        msg_status: u8,
        sb_len_wr: u8,
        host_status: u16,
        driver_status: u16,
        resid: i32,
        duration: u32,
        info: u32,
    }

    pub enum Err {
        /// Needs root.
        Denied,
        Other,
    }

    fn err(e: &std::io::Error) -> Err {
        match e.raw_os_error() {
            Some(libc::EACCES) | Some(libc::EPERM) => Err::Denied,
            _ => Err::Other,
        }
    }

    pub struct Dev(std::fs::File);

    /// Open a whole disk ("/dev/sdb") for SG_IO.
    pub fn open(path: &str) -> Result<Dev, Err> {
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).map(Dev).map_err(|e| err(&e))
    }

    /// Send one command. Returns the SCSI status and the sense data.
    fn send(d: &Dev, cdb: &[u8], data: Option<&mut [u8]>) -> Result<(u8, [u8; SENSE_LEN]), Err> {
        let mut sense = [0u8; SENSE_LEN];
        let (dir, ptr, len) = match data {
            Some(b) => (SG_DXFER_FROM_DEV, b.as_mut_ptr() as *mut c_void, b.len() as u32),
            None => (SG_DXFER_NONE, std::ptr::null_mut(), 0),
        };
        let mut h = SgIoHdr {
            interface_id: b'S' as i32,
            dxfer_direction: dir,
            cmd_len: cdb.len() as u8,
            mx_sb_len: SENSE_LEN as u8,
            iovec_count: 0,
            dxfer_len: len,
            dxferp: ptr,
            cmdp: cdb.as_ptr(),
            sbp: sense.as_mut_ptr(),
            timeout: 10_000,
            flags: 0,
            pack_id: 0,
            usr_ptr: std::ptr::null_mut(),
            status: 0,
            masked_status: 0,
            msg_status: 0,
            sb_len_wr: 0,
            host_status: 0,
            driver_status: 0,
            resid: 0,
            duration: 0,
            info: 0,
        };
        // SAFETY: the header and the buffers it points to (cdb, data, sense)
        // live and keep their lengths for the whole (synchronous) call.
        let rc = unsafe { libc::ioctl(d.0.as_raw_fd(), SG_IO as _, &mut h as *mut SgIoHdr) };
        if rc != 0 {
            return Err(err(&std::io::Error::last_os_error()));
        }
        if h.host_status != 0 || (h.driver_status & 0x0F) & !DRIVER_SENSE != 0 {
            return Err(Err::Other);
        }
        Ok((h.status, sense))
    }

    /// An ATA command that reads one 512-byte sector (PIO data-in):
    /// ATA PASS-THROUGH (16), then (12) for bridges that know only that one.
    fn pio_in(d: &Dev, command: u8, feature: u8, lba_mid: u8, lba_high: u8) -> Result<Vec<u8>, Err> {
        let mut last = Err::Other;
        for cdb in [
            // protocol 4 (PIO data-in); T_DIR in, BYT_BLOK, T_LENGTH in the sector count
            vec![0x85, 0x08, 0x0E, 0, feature, 0, 1, 0, 0, 0, lba_mid, 0, lba_high, 0, command, 0],
            vec![0xA1, 0x08, 0x0E, feature, 1, 0, lba_mid, lba_high, 0, command, 0, 0],
        ] {
            let mut b = vec![0u8; 512];
            match send(d, &cdb, Some(&mut b)) {
                Ok((0, _)) if b.iter().any(|x| *x != 0) => return Ok(b),
                Ok(_) => {}
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// SMART READ DATA (feature 0xD0) or READ THRESHOLDS (0xD1).
    pub fn smart_read(d: &Dev, feature: u8) -> Result<Vec<u8>, Err> {
        let b = pio_in(d, 0xB0, feature, 0x4F, 0xC2)?;
        if super::checksum_ok(&b) {
            Ok(b)
        } else {
            Err(Err::Other)
        }
    }

    /// IDENTIFY DEVICE: the model and serial number of the drive itself
    /// (behind a USB enclosure, the system sees only the enclosure's).
    pub fn identify(d: &Dev) -> Option<(String, String)> {
        let b = pio_in(d, 0xEC, 0, 0, 0).ok()?;
        // ATA strings: words with their two bytes swapped.
        let text = |from: usize, to: usize| {
            let s: Vec<u8> = b[from * 2..to * 2].chunks(2).flat_map(|w| [w[1], w[0]]).collect();
            String::from_utf8_lossy(&s).trim().to_string()
        };
        let (serial, model) = (text(10, 20), text(27, 47));
        (!model.is_empty() && model.chars().all(|c| c.is_ascii_graphic() || c == ' ')).then_some((model, serial))
    }

    /// SMART RETURN STATUS: Some(true) when the drive says it is fine. The
    /// answer is in the registers, which come back in the sense data.
    pub fn smart_status(d: &Dev) -> Option<bool> {
        // protocol 3 (non-data), CK_COND: return the registers.
        let cdb = [0x85, 0x06, 0x20, 0, 0xDA, 0, 0, 0, 0, 0, 0x4F, 0, 0xC2, 0, 0xB0, 0];
        let (_, s) = send(d, &cdb, None).ok()?;
        let (mid, high) = match s[0] & 0x7F {
            // Descriptor format: the ATA Status Return descriptor (code 9).
            0x72 => {
                let mut at = 8;
                let end = (8 + s[7] as usize).min(SENSE_LEN);
                loop {
                    if at + 12 > end {
                        return None;
                    }
                    if s[at] == 0x09 {
                        break (s[at + 9], s[at + 11]);
                    }
                    at += 2 + s[at + 1] as usize;
                }
            }
            // Fixed format: LBA (15:8) and (23:16) in the command-specific bytes.
            0x70 if s[12] == 0x00 && s[13] == 0x1D => (s[10], s[11]),
            _ => return None,
        };
        match (mid, high) {
            (0x4F, 0xC2) => Some(true),
            (0xF4, 0x2C) => Some(false),
            _ => None,
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    use anyhow::bail;

    /// The disk (not the partition) that holds `path`: "/dev/sdb".
    pub(super) fn disk_of(path: &Path) -> Result<String> {
        let out = run(Command::new("findmnt").args(["-n", "-o", "SOURCE", "--target"]).arg(path))?;
        let src = String::from_utf8_lossy(&out.stdout).trim().to_string();
        // btrfs: "/dev/sda2[/@home]"
        let src = src.split('[').next().unwrap_or("").to_string();
        if !src.starts_with("/dev/") {
            bail!("{} is not on a local disk ({})", path.display(), if src.is_empty() { "unknown" } else { &src });
        }
        let out = run(Command::new("lsblk").args(["-rno", "PATH,TYPE", "-s"]).arg(&src))?;
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                Some((it.next()?, it.next()?))
            })
            .find(|(_, t)| *t == "disk")
            .map(|(p, _)| p.to_string())
            .ok_or_else(|| anyhow::anyhow!("no disk found for {src}"))
    }

    fn bus(args: &[&str]) -> Result<Value> {
        let out = run(Command::new("busctl").args(["--system", "--json=short"]).args(args))?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    const UD: &str = "org.freedesktop.UDisks2";

    fn props(obj: &str, iface: &str) -> Option<serde_json::Map<String, Value>> {
        let v = bus(&["call", UD, obj, "org.freedesktop.DBus.Properties", "GetAll", "s", iface]).ok()?;
        let m = v["data"][0].as_object()?;
        Some(m.iter().map(|(k, v)| (k.clone(), v["data"].clone())).collect())
    }

    /// The ATA attribute table from UDisks: (id, name, flags, value, worst,
    /// threshold, pretty, pretty unit, …); pretty is in ms, mK or a count.
    fn udisks_ata_attrs(drive: &str) -> Vec<SmartAttr> {
        let Ok(v) = bus(&["call", UD, drive, "org.freedesktop.UDisks2.Drive.Ata", "SmartGetAttributes", "a{sv}", "0"]) else { return vec![] };
        v["data"][0]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| {
                let id = a[0].as_u64()? as u8;
                let byte = |i: usize| a[i].as_i64().filter(|x| (0..=255).contains(x)).map(|x| x as u8);
                let pretty = a[6].as_i64().unwrap_or(0).max(0) as u64;
                let (raw, text) = match a[7].as_u64().unwrap_or(0) {
                    2 => (pretty / 3_600_000, format!("{} h", pretty / 3_600_000)),
                    4 => {
                        let c = (pretty as f64 / 1000.0 - 273.15).round().max(0.0) as u64;
                        (c, format!("{c} °C"))
                    }
                    _ => (pretty, String::new()),
                };
                Some(SmartAttr { id, name: attr_name(id).to_string(), value: byte(3), worst: byte(4), thresh: byte(5), raw, raw_text: text })
            })
            .collect()
    }

    fn udisks(disk: &str) -> Result<Option<SmartReport>> {
        let v = bus(&["call", UD, "/org/freedesktop/UDisks2/Manager", "org.freedesktop.UDisks2.Manager", "ResolveDevice", "a{sv}a{sv}", "1", "path", "s", disk, "0"])?;
        let Some(block) = v["data"][0][0].as_str().map(String::from) else { return Ok(None) };
        let drive = bus(&["get-property", UD, &block, "org.freedesktop.UDisks2.Block", "Drive"])?;
        let Some(drive) = drive["data"].as_str().filter(|d| *d != "/").map(String::from) else { return Ok(None) };
        let mut r = SmartReport::new(disk, "UDisks");
        if let Some(d) = props(&drive, "org.freedesktop.UDisks2.Drive") {
            let vendor = d.get("Vendor").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let model = d.get("Model").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            r.model = [vendor, model].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ");
            r.serial = d.get("Serial").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if let Some(s) = d.get("Size").and_then(|v| v.as_u64()).filter(|s| *s > 0) {
                r.fact("Size", tb(s));
            }
            if let Some(b) = d.get("ConnectionBus").and_then(|v| v.as_str()).filter(|b| !b.is_empty()) {
                r.fact("Connected by", b.to_uppercase());
            }
        }
        if let Some(a) = props(&drive, "org.freedesktop.UDisks2.Drive.Ata").filter(|a| a.get("SmartSupported").and_then(|v| v.as_bool()).unwrap_or(false)) {
            let u = |k: &str| a.get(k).and_then(|v| v.as_u64());
            let i = |k: &str| a.get(k).and_then(|v| v.as_i64());
            if !a.get("SmartEnabled").and_then(|v| v.as_bool()).unwrap_or(false) {
                r.verdict = "SMART is switched off on this drive.".into();
                return Ok(Some(r));
            }
            if u("SmartUpdated").unwrap_or(0) == 0 {
                r.verdict = "The drive's SMART data has not been read yet by the system.".into();
                r.hint = Some(format!("Open the Disks app (Drive menu › SMART Data & Self-Tests), or run: sudo smartctl -a {disk}"));
                return Ok(Some(r));
            }
            r.health = if a.get("SmartFailing").and_then(|v| v.as_bool()).unwrap_or(false) { Health::Failing } else { Health::Good };
            if let Some(t) = a.get("SmartTemperature").and_then(|v| v.as_f64()).filter(|t| *t > 0.0) {
                r.fact("Temperature", kelvin(t));
            }
            if let Some(s) = u("SmartPowerOnSeconds").filter(|s| *s > 0) {
                r.fact("Powered on", hours(s / 3600));
            }
            let attrs = udisks_ata_attrs(&drive);
            if !attrs.is_empty() {
                ata_values(&mut r, attrs);
            } else if let Some(b) = i("SmartNumBadSectors") {
                r.fact("Bad sectors", b.to_string());
                if b > 0 {
                    r.warn(Health::Warning, format!("{b} bad sectors"));
                }
            }
            if let Some(n) = i("SmartNumAttributesFailing").filter(|n| *n > 0) {
                r.warn(Health::Warning, format!("{n} SMART values are past the maker's limit now"));
            }
            if let Some(n) = i("SmartNumAttributesFailedInThePast").filter(|n| *n > 0) {
                r.warn(Health::Warning, format!("{n} SMART values were past the maker's limit in the past"));
            }
            if let Some(s) = a.get("SmartSelftestStatus").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                r.fact("Last self-test", s.replace('_', " "));
            }
            return Ok(Some(r));
        }
        if let Some(n) = props(&drive, "org.freedesktop.UDisks2.NVMe.Controller").filter(|n| n.contains_key("SmartUpdated")) {
            if n.get("SmartUpdated").and_then(|v| v.as_u64()).unwrap_or(0) == 0 {
                r.verdict = "The drive's SMART data has not been read yet by the system.".into();
                return Ok(Some(r));
            }
            if let Some(t) = n.get("SmartTemperature").and_then(|v| v.as_f64()).filter(|t| *t > 0.0) {
                r.fact("Temperature", kelvin(t));
            }
            if let Some(h) = n.get("SmartPowerOnHours").and_then(|v| v.as_u64()) {
                r.fact("Powered on", hours(h));
            }
            let crit: Vec<String> = n.get("SmartCriticalWarning").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            let mut critical = 0;
            for c in &crit {
                critical |= match c.as_str() {
                    "spare" => 1,
                    "temperature" => 2,
                    "degraded" => 4,
                    "readonly" => 8,
                    _ => 16,
                };
            }
            let attrs = bus(&["call", UD, &drive, "org.freedesktop.UDisks2.NVMe.Controller", "SmartGetAttributes", "a{sv}", "0"]).ok();
            let at = |k: &str| attrs.as_ref().and_then(|a| a["data"][0][k]["data"].as_u64());
            nvme_values(
                &mut r,
                &NvmeLog {
                    critical,
                    temp_kelvin: None,
                    spare: at("avail_spare"),
                    spare_thresh: at("spare_thresh"),
                    used: at("percent_used"),
                    bytes_read: at("total_data_read"),
                    bytes_written: at("total_data_written"),
                    power_cycles: at("power_cycles"),
                    hours: None,
                    unsafe_shutdowns: at("unsafe_shutdowns"),
                    media_errors: at("media_errors"),
                    error_log: at("num_err_log_entries"),
                    warn_temp_minutes: at("warning_temp_time"),
                    crit_temp_minutes: at("critical_temp_time"),
                },
            );
            if let Some(s) = n.get("SmartSelftestStatus").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                r.fact("Last self-test", s.replace('_', " "));
            }
            return Ok(Some(r));
        }
        // Known drive, but no SMART values from UDisks (USB drives): keep its
        // name and size for the report.
        Ok(Some(r))
    }

    /// Read the drive's own SMART data into `r` (ATA pass-through). True if
    /// anything was read; sets `r.elevate` when root would be allowed to.
    #[cfg(target_os = "linux")]
    fn native(r: &mut SmartReport, disk: &str) -> bool {
        // SAFETY: plain libc call.
        let root = unsafe { libc::geteuid() } == 0;
        if disk.starts_with("/dev/nvme") {
            return false;
        }
        let d = match sg::open(disk) {
            Ok(d) => d,
            Err(sg::Err::Denied) => {
                r.elevate = !root;
                return false;
            }
            Err(sg::Err::Other) => return false,
        };
        let data = match sg::smart_read(&d, 0xD0) {
            Ok(b) => b,
            Err(sg::Err::Denied) => {
                r.elevate = !root;
                return false;
            }
            Err(sg::Err::Other) => return false,
        };
        let thresh = sg::smart_read(&d, 0xD1).ok();
        if let Some((model, serial)) = sg::identify(&d) {
            if !r.model.is_empty() && r.model != model {
                let enclosure = std::mem::take(&mut r.model);
                r.fact("Enclosure", enclosure);
            }
            r.model = model;
            if !serial.is_empty() {
                r.serial = serial;
            }
        }
        ata_values(r, parse_ata(&data, thresh.as_deref()));
        if sg::smart_status(&d) == Some(false) {
            r.warn(Health::Failing, "The drive's own health check says it is failing".into());
        }
        r.elevate = false;
        true
    }

    #[cfg(not(target_os = "linux"))]
    fn native(_: &mut SmartReport, _: &str) -> bool {
        false
    }

    pub(super) fn check(path: &Path) -> Result<SmartReport> {
        let disk = disk_of(path)?;
        let ud = udisks(&disk).ok().flatten();
        if let Some(r) = ud.as_ref().filter(|r| r.health != Health::Unknown) {
            return Ok(r.clone());
        }
        // UDisks has no SMART values for this drive (USB drives), or is not
        // there: read the drive itself.
        let had_udisks = ud.is_some();
        let mut r = ud.unwrap_or_else(|| SmartReport::new(&disk, "none"));
        if native(&mut r, &disk) {
            r.verdict.clear();
            r.hint = None;
            r.source = if had_udisks { "UDisks and the drive's own SMART data" } else { "the drive's own SMART data" }.into();
            return Ok(r);
        }
        // smartctl, if installed, knows more USB bridges.
        let s = smartctl(&disk, false).ok().flatten();
        let have_smartctl = s.is_some();
        if let Some(s) = s {
            if s.health != Health::Unknown {
                return Ok(s);
            }
            if !had_udisks {
                r.source = s.source.clone();
            }
            if r.verdict.is_empty() && !s.elevate {
                r.verdict = s.verdict;
            }
            r.warnings.extend(s.warnings);
            r.elevate |= s.elevate;
        }
        if r.elevate {
            if r.verdict.is_empty() {
                r.verdict = "Reading this drive's SMART data needs administrator rights.".into();
            }
            r.hint = Some(format!(
                "Linux lets programs read the drive's counters (running hours, unsafe shutdowns, errors) only with administrator rights: click “Read all values” to allow it once. In a terminal: bsr smart --admin {}",
                path.display()
            ));
        } else if r.hint.is_none() {
            r.hint = Some(if have_smartctl {
                "The drive (or its USB enclosure) gives no SMART values.".into()
            } else {
                format!("The drive (or its USB enclosure) gave no SMART values. smartctl (package smartmontools) knows more USB enclosures: install it, then click “Check again”. In a terminal: sudo smartctl -a {disk}")
            });
        }
        if !had_udisks && r.verdict.is_empty() && !have_smartctl && !r.elevate {
            r.verdict = "The system's disk service gives no SMART data for this drive, and the drive gave none either.".into();
        }
        Ok(r)
    }

    /// The program file to start again as root. In an AppImage the running
    /// file is inside a mount that root cannot open: use the AppImage itself.
    fn own_exe() -> Result<std::path::PathBuf> {
        if let Some(a) = std::env::var_os("APPIMAGE").map(std::path::PathBuf::from).filter(|p| p.is_file()) {
            return Ok(a);
        }
        std::env::current_exe().context("cannot find this program")
    }

    /// Run this program again as root through pkexec (the user is asked for
    /// a password); it reads the drive and writes the result as JSON.
    pub(super) fn check_elevated(path: &Path) -> Result<SmartReport> {
        let exe = own_exe()?;
        let out = run(Command::new("pkexec").arg(&exe).arg(HELPER_ARG).arg(path).arg("-"))?;
        if matches!(out.status.code(), Some(126) | Some(127)) && out.stdout.is_empty() {
            bail!("Administrator rights were not given");
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let Some(line) = text.lines().rev().find(|l| l.starts_with('{')) else {
            bail!("the administrator check gave no result ({})", String::from_utf8_lossy(&out.stderr).trim());
        };
        let res: std::result::Result<SmartReport, String> = serde_json::from_str(line).context("the administrator check gave an unreadable result")?;
        let mut r = res.map_err(|e| anyhow::anyhow!(e))?;
        r.source = format!("{} (administrator)", r.source);
        r.elevate = false;
        Ok(r)
    }
}

#[cfg(windows)]
mod win {
    //! The drive's own SMART data through Windows' storage drivers.
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    const SMART_SEND_DRIVE_COMMAND: u32 = 0x0007_C084;
    const SMART_RCV_DRIVE_DATA: u32 = 0x0007_C088;
    const IOCTL_SCSI_PASS_THROUGH: u32 = 0x0004_D004;

    pub const BUS_ATA: u32 = 0x03;
    pub const BUS_RAID: u32 = 0x08;
    pub const BUS_SATA: u32 = 0x0B;
    pub const BUS_NVME: u32 = 0x11;

    pub enum Err {
        /// Needs administrator rights.
        Denied,
        Other,
    }

    pub struct Dev(HANDLE);

    impl Drop for Dev {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateFileW and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn last() -> u32 {
        // SAFETY: plain Win32 call.
        unsafe { GetLastError() }
    }

    /// Open a device; `rw` asks for read/write access (administrator only).
    pub fn open(path: &str, rw: bool) -> Result<Dev, Err> {
        let p = wide(path);
        let access = if rw { GENERIC_READ | GENERIC_WRITE } else { 0 };
        // SAFETY: p is NUL-terminated; the other arguments are plain values.
        let h = unsafe { CreateFileW(p.as_ptr(), access, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return Err(if last() == ERROR_ACCESS_DENIED { Err::Denied } else { Err::Other });
        }
        Ok(Dev(h))
    }

    fn ioctl(d: &Dev, code: u32, input: &[u8], out: &mut [u8]) -> Result<usize, Err> {
        let mut got = 0u32;
        // SAFETY: the buffers are valid for the given lengths for the whole (synchronous) call.
        let ok = unsafe {
            DeviceIoControl(d.0, code, input.as_ptr() as *const c_void, input.len() as u32, out.as_mut_ptr() as *mut c_void, out.len() as u32, &mut got, std::ptr::null_mut())
        };
        if ok == 0 {
            return Err(if last() == ERROR_ACCESS_DENIED { Err::Denied } else { Err::Other });
        }
        Ok(got as usize)
    }

    fn put(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn get(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    /// The disk number ("PhysicalDriveN") of a drive letter.
    pub fn disk_number(letter: char) -> Option<u32> {
        let d = open(&format!(r"\\.\{letter}:"), false).ok()?;
        let mut out = [0u8; 12];
        ioctl(&d, IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], &mut out).ok()?;
        Some(get(&out, 4))
    }

    /// The bus the disk is on (STORAGE_BUS_TYPE).
    pub fn bus_type(d: &Dev) -> Option<u32> {
        let q = [0u8; 12]; // StorageDeviceProperty, PropertyStandardQuery
        let mut out = vec![0u8; 1024];
        let n = ioctl(d, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut out).ok()?;
        (n >= 32).then(|| get(&out, 28))
    }

    /// The NVMe SMART / health log page (512 bytes).
    pub fn nvme_health(d: &Dev) -> Result<Vec<u8>, Err> {
        let mut last_err = Err::Other;
        // StorageDeviceProtocolSpecificProperty, then StorageAdapterProtocolSpecificProperty.
        for prop in [50u32, 49] {
            let mut b = vec![0u8; 8 + 40 + 512];
            put(&mut b, 0, prop);
            put(&mut b, 4, 0); // PropertyStandardQuery
            put(&mut b, 8, 3); // ProtocolTypeNvme
            put(&mut b, 12, 2); // NVMeDataTypeLogPage
            put(&mut b, 16, 2); // log page 2: SMART / health information
            put(&mut b, 20, 0);
            put(&mut b, 24, 40); // data right after this header
            put(&mut b, 28, 512);
            let input = b.clone();
            match ioctl(d, IOCTL_STORAGE_QUERY_PROPERTY, &input, &mut b) {
                Ok(_) => {
                    let (off, len) = (get(&b, 24) as usize, get(&b, 28) as usize);
                    if off >= 40 && len >= 200 && 8 + off + 512 <= b.len() {
                        return Ok(b[8 + off..8 + off + 512].to_vec());
                    }
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// SMART READ DATA (feature 0xD0) or READ THRESHOLDS (0xD1) through the
    /// ATA SMART driver interface (SATA drives).
    pub fn ata_read(d: &Dev, feature: u8) -> Result<Vec<u8>, Err> {
        let mut inp = [0u8; 33];
        put(&mut inp, 0, 512);
        inp[4..12].copy_from_slice(&[feature, 1, 1, 0x4F, 0xC2, 0xA0, 0xB0, 0]);
        let mut out = vec![0u8; 16 + 512];
        ioctl(d, SMART_RCV_DRIVE_DATA, &inp, &mut out)?;
        let data = out[16..].to_vec();
        if super::checksum_ok(&data) {
            Ok(data)
        } else {
            Err(Err::Other)
        }
    }

    /// SMART RETURN STATUS: Some(true) when the drive says it is fine.
    pub fn ata_status(d: &Dev) -> Option<bool> {
        let mut inp = [0u8; 33];
        inp[4..12].copy_from_slice(&[0xDA, 0, 0, 0x4F, 0xC2, 0xA0, 0xB0, 0]);
        let mut out = vec![0u8; 16 + 8];
        ioctl(d, SMART_SEND_DRIVE_COMMAND, &inp, &mut out).ok()?;
        match (out[19], out[20]) {
            (0x4F, 0xC2) => Some(true),
            (0xF4, 0x2C) => Some(false),
            _ => None,
        }
    }

    /// SMART READ DATA / THRESHOLDS through SCSI-ATA translation (USB drives):
    /// ATA PASS-THROUGH (16), then (12).
    pub fn sat_read(d: &Dev, feature: u8) -> Result<Vec<u8>, Err> {
        // SCSI_PASS_THROUGH (64-bit layout, 56 bytes), sense at 56, data at 96.
        const SPT: usize = 56;
        const SENSE: usize = 56;
        const DATA: usize = 96;
        let mut last_err = Err::Other;
        for cdb16 in [true, false] {
            let mut b = vec![0u8; DATA + 512];
            b[0..2].copy_from_slice(&(SPT as u16).to_le_bytes()); // Length
            b[6] = if cdb16 { 16 } else { 12 }; // CdbLength
            b[7] = 32; // SenseInfoLength
            b[8] = 1; // DataIn: SCSI_IOCTL_DATA_IN
            put(&mut b, 12, 512); // DataTransferLength
            put(&mut b, 16, 10); // TimeOutValue (s)
            b[24..32].copy_from_slice(&(DATA as u64).to_le_bytes()); // DataBufferOffset
            put(&mut b, 32, SENSE as u32); // SenseInfoOffset
            let cdb: Vec<u8> = if cdb16 {
                // protocol 4 (PIO data-in); T_DIR in, BYT_BLOK, T_LENGTH in sector count
                vec![0x85, 0x08, 0x0E, 0, feature, 0, 1, 0, 0, 0, 0x4F, 0, 0xC2, 0, 0xB0, 0]
            } else {
                vec![0xA1, 0x08, 0x0E, feature, 1, 0, 0x4F, 0xC2, 0, 0xB0, 0, 0]
            };
            b[36..36 + cdb.len()].copy_from_slice(&cdb);
            let input = b.clone();
            match ioctl(d, IOCTL_SCSI_PASS_THROUGH, &input, &mut b) {
                Ok(_) if b[2] == 0 && super::checksum_ok(&b[DATA..]) => return Ok(b[DATA..DATA + 512].to_vec()),
                Ok(_) => {}
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// Run this program again with administrator rights (the user is asked)
    /// and wait for it. `Ok(false)` if the user said no.
    pub fn run_elevated(exe: &std::path::Path, params: &str) -> Result<bool, String> {
        use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
        let (verb, file, par) = (wide("runas"), wide(&exe.to_string_lossy()), wide(params));
        // SAFETY: the strings live until the call returns; the struct is zeroed
        // (a valid state for every field) and then filled in.
        unsafe {
            CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
            let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
            info.lpVerb = verb.as_ptr();
            info.lpFile = file.as_ptr();
            info.lpParameters = par.as_ptr();
            info.nShow = SW_HIDE;
            if ShellExecuteExW(&mut info) == 0 {
                let e = last();
                // ERROR_CANCELLED: the user said no.
                return if e == 1223 { Ok(false) } else { Err(format!("could not start the administrator check (error {e})")) };
            }
            if info.hProcess.is_null() {
                return Err("the administrator check did not start".into());
            }
            WaitForSingleObject(info.hProcess, 120_000);
            CloseHandle(info.hProcess);
            Ok(true)
        }
    }

    /// Quote one argument for the Windows command line.
    pub fn quote(arg: &str) -> String {
        let mut out = String::from("\"");
        let mut slashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => {
                    slashes += 1;
                    continue;
                }
                '"' => out.extend(std::iter::repeat('\\').take(slashes * 2 + 1)),
                _ => out.extend(std::iter::repeat('\\').take(slashes)),
            }
            slashes = 0;
            out.push(c);
        }
        out.extend(std::iter::repeat('\\').take(slashes * 2));
        out.push('"');
        out
    }
}

#[cfg(windows)]
mod imp {
    use super::win::{self, Err};
    use super::*;

    fn letter_of(path: &Path) -> Result<char> {
        Ok(path
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .chars()
            .next()
            .filter(|c| c.is_ascii_alphabetic())
            .ok_or_else(|| anyhow::anyhow!("{} is not on a drive with a letter", path.display()))?
            .to_ascii_uppercase())
    }

    /// The overview from the Windows storage service (no admin rights needed).
    fn storage_service(letter: char) -> Result<(SmartReport, Option<u32>)> {
        let script = format!(
            "$ErrorActionPreference='Stop'; $d = Get-Partition -DriveLetter {letter} | Get-Disk; \
             $p = Get-PhysicalDisk | Where-Object {{ $_.DeviceId -eq [string]$d.Number }} | Select-Object -First 1; \
             $r = $null; try {{ $r = $p | Get-StorageReliabilityCounter }} catch {{}}; \
             [pscustomobject]@{{ Number=$d.Number; Model=[string]$d.FriendlyName; Serial=[string]$d.SerialNumber; Bus=[string]$d.BusType; Size=$d.Size; \
               Health=[string]$p.HealthStatus; Op=[string]($p.OperationalStatus -join ', '); Media=[string]$p.MediaType; \
               Temp=$r.Temperature; Wear=$r.Wear; Hours=$r.PowerOnHours; ReadUnc=$r.ReadErrorsUncorrected; WriteUnc=$r.WriteErrorsUncorrected; \
               Cycles=$r.StartStopCycleCount }} | ConvertTo-Json -Compress"
        );
        let out = run(Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script]))?;
        let j: Value = serde_json::from_slice(&out.stdout).with_context(|| format!("Windows gave no disk information for {letter}: ({})", String::from_utf8_lossy(&out.stderr).trim()))?;
        let num = j["Number"].as_u64().map(|n| n as u32);
        let n = num.map(|n| n.to_string()).unwrap_or_default();
        let mut r = SmartReport::new(&format!("Disk {n} ({letter}:)"), "Windows storage service");
        r.model = j["Model"].as_str().unwrap_or("").trim().to_string();
        r.serial = j["Serial"].as_str().unwrap_or("").trim().to_string();
        r.health = match j["Health"].as_str().unwrap_or("") {
            "Healthy" | "0" => Health::Good,
            "Warning" | "1" => Health::Warning,
            "Unhealthy" | "2" => Health::Failing,
            _ => Health::Unknown,
        };
        if let Some(s) = j["Size"].as_u64() {
            r.fact("Size", tb(s));
        }
        r.fact("Connected by", j["Bus"].as_str().unwrap_or(""));
        r.fact("Type", j["Media"].as_str().unwrap_or(""));
        r.fact("Status", j["Op"].as_str().unwrap_or(""));
        if let Some(t) = j["Temp"].as_u64().filter(|t| *t > 0) {
            r.fact("Temperature", format!("{t} °C"));
        }
        if let Some(h) = j["Hours"].as_u64() {
            r.fact("Powered on", hours(h));
        }
        if let Some(w) = j["Wear"].as_u64() {
            r.fact("Wear (life used)", format!("{w} %"));
            if w >= 90 {
                r.warn(Health::Warning, format!("{w} % of the rated life is used"));
            }
        }
        for (k, name) in [("ReadUnc", "Uncorrected read errors"), ("WriteUnc", "Uncorrected write errors")] {
            if let Some(v) = j[k].as_u64() {
                r.fact(name, v.to_string());
                if v > 0 {
                    r.warn(Health::Warning, format!("{name}: {v}"));
                }
            }
        }
        Ok((r, num))
    }

    /// Read the drive's own SMART data into `r`. True if anything was read;
    /// sets `r.elevate` when administrator rights would allow more.
    fn native(r: &mut SmartReport, disk: u32) -> bool {
        let path = format!(r"\\.\PhysicalDrive{disk}");
        let Ok(plain) = win::open(&path, false) else { return false };
        let bus = win::bus_type(&plain).unwrap_or(0);
        let rw = win::open(&path, true);
        if matches!(rw, Err(Err::Denied)) {
            r.elevate = true;
        }
        if bus == win::BUS_NVME || bus == 0 {
            let log = match win::nvme_health(&plain) {
                Ok(d) => Ok(d),
                Err(e) => match &rw {
                    Ok(d) => win::nvme_health(d),
                    Err(_) => Err(e),
                },
            };
            match log {
                Ok(d) => {
                    nvme_values(r, &parse_nvme_log(&d));
                    r.elevate = false;
                    return true;
                }
                Err(Err::Denied) => r.elevate = true,
                Err(Err::Other) => {}
            }
            if bus == win::BUS_NVME {
                return false;
            }
        }
        let Ok(d) = rw else { return false };
        let ata_first = matches!(bus, win::BUS_ATA | win::BUS_SATA | win::BUS_RAID);
        let read = |f: u8| {
            if ata_first {
                win::ata_read(&d, f).or_else(|_| win::sat_read(&d, f))
            } else {
                win::sat_read(&d, f).or_else(|_| win::ata_read(&d, f))
            }
        };
        let Ok(data) = read(0xD0) else { return false };
        let thresh = read(0xD1).ok();
        ata_values(r, parse_ata(&data, thresh.as_deref()));
        if win::ata_status(&d) == Some(false) {
            r.warn(Health::Failing, "The drive's own health check says it is failing".into());
        }
        true
    }

    pub(super) fn check(path: &Path) -> Result<SmartReport> {
        let letter = letter_of(path)?;
        let (mut r, disk) = match storage_service(letter) {
            Ok((r, n)) => (r, n.or_else(|| win::disk_number(letter))),
            Err(e) => match win::disk_number(letter) {
                Some(n) => (SmartReport::new(&format!("Disk {n} ({letter}:)"), "the drive"), Some(n)),
                None => return Err(e),
            },
        };
        if let Some(n) = disk {
            if native(&mut r, n) {
                r.source = if r.source == "the drive" { "the drive's own SMART data".into() } else { format!("{} and the drive's own SMART data", r.source) };
                return Ok(r);
            }
        }
        // smartctl, if installed, may know more (needs administrator rights).
        if let Ok(Some(s)) = smartctl(&format!("{}:", letter.to_ascii_lowercase()), false) {
            if s.health != Health::Unknown {
                return Ok(SmartReport { device: r.device.clone(), ..s });
            }
        }
        if r.elevate {
            r.hint = Some("Windows lets programs read the drive's counters (running hours, unsafe shutdowns, errors) only with administrator rights: click “Read all values” to allow it once.".into());
        } else if r.facts.iter().all(|(k, _)| k != "Powered on") {
            r.hint = Some("The drive (or its USB enclosure) gives no more SMART values to Windows.".into());
        }
        Ok(r)
    }

    pub(super) fn check_elevated(path: &Path) -> Result<SmartReport> {
        let exe = std::env::current_exe().context("cannot find this program")?;
        let out = std::env::temp_dir().join(format!("bsr-smart-{}.json", uuid::Uuid::new_v4()));
        let params = format!("{} {} {}", HELPER_ARG, win::quote(&path.to_string_lossy()), win::quote(&out.to_string_lossy()));
        match win::run_elevated(&exe, &params) {
            Ok(true) => {}
            Ok(false) => anyhow::bail!("Administrator rights were not given"),
            Err(e) => anyhow::bail!(e),
        }
        let data = std::fs::read(&out).context("the administrator check gave no result")?;
        let _ = std::fs::remove_file(&out);
        let res: std::result::Result<SmartReport, String> = serde_json::from_slice(&data).context("the administrator check gave an unreadable result")?;
        let mut r = res.map_err(|e| anyhow::anyhow!(e))?;
        r.source = format!("{} (administrator)", r.source);
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn disk_of_root_is_a_disk() {
        // Only where the system tools are present (not in minimal containers).
        if let Ok(d) = imp::disk_of(Path::new("/")) {
            assert!(d.starts_with("/dev/"), "{d}");
        }
    }

    #[test]
    fn health_order() {
        assert_eq!(Health::Good.worst(Health::Warning), Health::Warning);
        assert_eq!(Health::Failing.worst(Health::Warning), Health::Failing);
        assert_eq!(Health::Unknown.worst(Health::Good), Health::Unknown);
    }

    /// A SMART READ DATA block with the given (id, value, worst, raw) rows.
    fn ata_block(rows: &[(u8, u8, u8, u64)]) -> Vec<u8> {
        let mut d = vec![0u8; 512];
        d[0] = 0x10;
        for (i, (id, v, w, raw)) in rows.iter().enumerate() {
            let e = &mut d[2 + i * 12..2 + i * 12 + 12];
            e[0] = *id;
            e[3] = *v;
            e[4] = *w;
            e[5..11].copy_from_slice(&raw.to_le_bytes()[..6]);
        }
        let sum = d[..511].iter().fold(0u8, |a, b| a.wrapping_add(*b));
        d[511] = 0u8.wrapping_sub(sum);
        d
    }

    fn thresholds(rows: &[(u8, u8)]) -> Vec<u8> {
        let mut t = vec![0u8; 512];
        for (i, (id, th)) in rows.iter().enumerate() {
            t[2 + i * 12] = *id;
            t[3 + i * 12] = *th;
        }
        t
    }

    fn fact(r: &SmartReport, k: &str) -> String {
        r.facts.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap_or_default()
    }

    #[test]
    fn ata_table_gives_hours_and_unsafe_shutdowns() {
        let data = ata_block(&[(9, 90, 90, 12_345), (12, 99, 99, 321), (192, 100, 100, 17), (194, 70, 50, 0x0032_0012_001F), (5, 100, 100, 0), (197, 100, 100, 2)]);
        assert!(checksum_ok(&data));
        let attrs = parse_ata(&data, Some(&thresholds(&[(5, 10)])));
        assert_eq!(attrs.len(), 6);
        assert_eq!(attrs.iter().find(|a| a.id == 5).unwrap().thresh, Some(10));
        let mut r = SmartReport::new("test", "test");
        ata_values(&mut r, attrs);
        assert_eq!(fact(&r, "Powered on"), "12345 h (1.4 years)");
        assert_eq!(fact(&r, "Power cycles"), "321");
        assert!(fact(&r, "Unsafe shutdowns").starts_with("17 "));
        assert_eq!(fact(&r, "Temperature"), "31 °C");
        assert_eq!(r.health, Health::Warning, "pending sectors are a warning");
        assert!(r.lines().iter().any(|l| l.contains("Power-off retracts")));
    }

    #[test]
    fn failing_attribute_and_nvme_log() {
        let attrs = parse_ata(&ata_block(&[(5, 9, 9, 800)]), Some(&thresholds(&[(5, 10)])));
        let mut r = SmartReport::new("t", "t");
        ata_values(&mut r, attrs);
        assert_eq!(r.health, Health::Failing);

        let mut d = vec![0u8; 512];
        d[1..3].copy_from_slice(&316u16.to_le_bytes());
        d[3] = 100;
        d[4] = 10;
        d[48] = 4; // 4 data units written
        d[112] = 176;
        d[128..130].copy_from_slice(&814u16.to_le_bytes());
        d[144] = 14;
        let mut r = SmartReport::new("t", "t");
        nvme_values(&mut r, &parse_nvme_log(&d));
        assert_eq!(fact(&r, "Temperature"), "43 °C");
        assert_eq!(fact(&r, "Powered on"), "814 h");
        assert_eq!(fact(&r, "Unsafe shutdowns"), "14");
        assert_eq!(fact(&r, "Power cycles"), "176");
        assert_eq!(r.health, Health::Good);
    }

    #[test]
    fn report_round_trips_as_json() {
        let mut r = SmartReport::new("Disk 1 (E:)", "x");
        r.attrs.push(SmartAttr { id: 9, name: "Power-on hours".into(), value: Some(99), worst: Some(99), thresh: Some(0), raw: 5, raw_text: String::new() });
        let ok: std::result::Result<SmartReport, String> = Ok(r);
        let back: std::result::Result<SmartReport, String> = serde_json::from_slice(&serde_json::to_vec(&ok).unwrap()).unwrap();
        assert_eq!(back.unwrap().attrs[0].raw, 5);
    }
}
