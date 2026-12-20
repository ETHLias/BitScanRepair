//! The window: pools on the left, a file explorer of the selected pool in the
//! middle, jobs (with progress) and the activity log at the bottom.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bsr::fsutil::{join_rel, name_of, parent_rel, rel_to_abs};
use bsr::jobs::JobState;
use bsr::pool::Level;
use eframe::egui::{self, Color32, RichText};
use egui_extras::{Column, TableBuilder};
use uuid::Uuid;

use super::fonts;
use super::settings::{CloseAction, Settings};
use super::tray::Shared;
use super::worker::{BinEntry, BinInfo, Cmd, EntrySnap, Ev, Handle, JobSnap, MemberSnap, PoolSnap};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;

const GREEN: Color32 = Color32::from_rgb(46, 160, 67);
const AMBER: Color32 = Color32::from_rgb(210, 150, 20);
const RED: Color32 = Color32::from_rgb(215, 58, 73);
/// Up to this many connected drives, the explorer has one "Bit age" column
/// per drive; with more, one column that opens into them on a click.
const AGE_COLS_MAX: usize = 3;

enum Dialog {
    None,
    /// `whole`: protect everything in the folder; `inside`: the pool it is
    /// inside of (it becomes a sub-pool there).
    NewPool { root: PathBuf, name: String, label: String, whole: bool, inside: Option<String> },
    /// Stop protecting a folder; `typed` must equal its name.
    /// `more`: other selected folders it applies to as well.
    Unprotect { rel: String, typed: String, more: Vec<String> },
    LeaveOut { rel: String, more: Vec<String> },
    RenamePool { name: String },
    RenameDrive { member: Uuid, label: String, old: String },
    /// Make (or rename) a sub-pool.
    Subpool { rel: String, name: String },
    RemoveSubpool { rel: String, name: String },
    Join { rel: String, name: String },
    Link { root: PathBuf, label: String },
    NewFolder { name: String },
    Rename { from: String, name: String },
    ConfirmDelete { rels: Vec<String> },
    /// Bit refresh of one drive (`disk`: its mount point): of one pool on it
    /// (`pool`; None = all pools on that disk), its folder `node` ("" = the
    /// whole pool, else a sub-pool) or, with `use_items`, the files and
    /// folders chosen in pool `items_pool`.
    Refresh { disk: Option<PathBuf>, pool: Option<Uuid>, node: String, items: Vec<String>, items_pool: Uuid, use_items: bool, all: bool, days: u64 },
    /// Remove the selected pool from the app; `typed` must equal its name.
    Forget { typed: String },
    /// Remove a drive from the pool; `typed` must equal its label.
    RemoveDrive { member: Uuid, label: String, typed: String },
    DiscardJob { id: Uuid, title: String },
    #[cfg(feature = "pro")]
    RemoveLicense,
    #[cfg(feature = "pro")]
    License { key: String, error: Option<String> },
}

/// Pro: the version history window.
#[cfg(feature = "pro")]
struct History {
    pool: Uuid,
    items: Vec<bsr::pro::history::Version>,
    filter: String,
    loading: bool,
}

/// The trash & quarantine window of one pool.
struct Bins {
    pool: Uuid,
    /// None while measuring.
    items: Option<Vec<BinInfo>>,
    /// Waiting for "delete permanently?": (member, bin, drive label).
    confirm: Option<(Uuid, &'static str, String)>,
    /// The file list: which bin is shown ("trash", "quarantine" or "" for both).
    show: Option<&'static str>,
    /// Listed files (None while listing), and whether there were more.
    files: Option<(Vec<BinEntry>, bool)>,
    filter: String,
}

impl Bins {
    fn new(pool: Uuid, show: Option<&'static str>) -> Bins {
        Bins { pool, items: None, confirm: None, show, files: None, filter: String::new() }
    }
}

/// The job log window: the tail of the log file on the drive.
struct LogView {
    id: Uuid,
    title: String,
    path: PathBuf,
    lines: Vec<String>,
    loaded: Option<Instant>,
    filter: String,
}

/// How the current window session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Open,
    Tray,
    Exit,
}

/// A SMART report window (the check runs in the background).
struct SmartWin {
    label: String,
    root: PathBuf,
    result: Arc<std::sync::Mutex<Option<Result<bsr::smart::SmartReport, String>>>>,
    /// Read with administrator rights.
    admin: bool,
}

/// The folders on the first connected drive in the current explorer folder
/// (to show folders that are not protected yet).
struct DiskList {
    pool: Uuid,
    dir: String,
    at: Instant,
    dirs: Vec<String>,
}

pub struct App {
    h: Handle,
    pools: Vec<PoolSnap>,
    sel: Option<Uuid>,
    /// The selected place in the pool tree: "" = the pool, else a sub-pool's folder.
    node: String,
    disk: Option<DiskList>,
    /// Cached rows of the current folder: (key, entries, row indices).
    #[allow(clippy::type_complexity)]
    view: Option<((usize, String, Vec<String>), Arc<Vec<EntrySnap>>, Arc<Vec<usize>>)>,
    cwd: String,
    selected: BTreeSet<String>,
    anchor: Option<usize>,
    clip: Option<(Uuid, Vec<String>, bool)>,
    logs: VecDeque<(Level, String, String)>,
    jobs: Vec<JobSnap>,
    log_view: Option<LogView>,
    bins: Option<Bins>,
    dialog: Dialog,
    index_of: usize,
    show_log: bool,
    show_license: bool,
    smart: Vec<SmartWin>,
    /// A panel divider being dragged: the height to save on release.
    drag_jobs: Option<f32>,
    drag_log: Option<f32>,
    settings: Settings,
    shared: Arc<Shared>,
    tray_ok: bool,
    pub outcome: Outcome,
    close_dialog: bool,
    remember: bool,
    #[cfg(feature = "pro")]
    history: Option<History>,
}

/// The eframe app is a thin wrapper so the state survives closing the window
/// to the tray and opening it again.
pub struct Window(pub Rc<RefCell<App>>);

impl eframe::App for Window {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.0.borrow_mut().frame(ctx, frame);
    }
}

pub(super) fn fmt_size(n: u64) -> String {
    bsr::fsutil::fmt_size(n)
}

fn fmt_time(ns: i64) -> String {
    if ns == 0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp(ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000) as u32)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn open_path(p: &std::path::Path) {
    #[cfg(windows)]
    let r = std::process::Command::new("explorer").arg(p).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(p).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(p).spawn();
    let _ = r;
}

/// Decode a pasted file list (file:// URIs or absolute paths, one per line).
fn pasted_paths(text: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && *l != "copy" && *l != "cut") {
        let p = if let Some(rest) = line.strip_prefix("file://") {
            let bytes = rest.as_bytes();
            let mut v = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' && i + 2 < bytes.len() {
                    if let Ok(b) = u8::from_str_radix(&rest[i + 1..i + 3], 16) {
                        v.push(b);
                        i += 3;
                        continue;
                    }
                }
                v.push(bytes[i]);
                i += 1;
            }
            PathBuf::from(String::from_utf8_lossy(&v).into_owned())
        } else {
            PathBuf::from(line)
        };
        if !p.is_absolute() || !p.exists() {
            return Vec::new();
        }
        out.push(p);
    }
    out
}

impl App {
    pub fn new(h: Handle, settings: Settings, shared: Arc<Shared>, tray_ok: bool) -> Self {
        h.send(Cmd::SetLanes(settings.read_threads));
        App {
            h,
            pools: Vec::new(),
            sel: None,
            node: String::new(),
            disk: None,
            view: None,
            cwd: String::new(),
            selected: BTreeSet::new(),
            anchor: None,
            clip: None,
            logs: VecDeque::new(),
            jobs: Vec::new(),
            log_view: None,
            bins: None,
            dialog: Dialog::None,
            index_of: 0,
            show_log: true,
            show_license: false,
            smart: Vec::new(),
            drag_jobs: None,
            drag_log: None,
            settings,
            shared,
            tray_ok,
            outcome: Outcome::Open,
            close_dialog: false,
            remember: false,
            #[cfg(feature = "pro")]
            history: None,
        }
    }

    /// Called when a (new) window is created.
    pub fn attach(&mut self, cc: &eframe::CreationContext<'_>) {
        cc.egui_ctx.style_mut(|s| {
            s.interaction.selectable_labels = false;
            s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        });
        fonts::install(&cc.egui_ctx);
        fonts::apply_text_scale(&cc.egui_ctx, self.settings.text_scale);
        // Ctrl +/- are handled in `sizes_keys`, so the size is kept in the settings.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        cc.egui_ctx.set_zoom_factor(self.settings.ui_scale);
        self.h.set_ctx(Some(cc.egui_ctx.clone()));
        *self.shared.ctx.lock().unwrap() = Some(cc.egui_ctx.clone());
        self.outcome = Outcome::Open;
        self.close_dialog = false;
        self.index_of = 0;
    }

    /// Called when the window is gone (closed to tray or exiting).
    pub fn detach(&mut self) {
        self.h.set_ctx(None);
        *self.shared.ctx.lock().unwrap() = None;
    }

    pub fn shutdown(&mut self) {
        self.h.shutdown();
    }

    /// Keep consuming worker events while no window is open.
    pub fn drain(&mut self) {
        self.poll();
    }

    fn pool(&self) -> Option<&PoolSnap> {
        self.sel.and_then(|id| self.pools.iter().find(|p| p.id == id))
    }

    fn log(&mut self, level: Level, msg: String) {
        let t = chrono::Local::now().format("%H:%M:%S").to_string();
        self.logs.push_back((level, t, msg));
        while self.logs.len() > 500 {
            self.logs.pop_front();
        }
    }

    pub fn poll(&mut self) {
        let mut changed = false;
        while let Ok(ev) = self.h.rx.try_recv() {
            changed = true;
            match ev {
                Ev::Pools(p) => {
                    self.pools = p;
                    if self.sel.map(|id| !self.pools.iter().any(|p| p.id == id)).unwrap_or(true) {
                        self.sel = self.pools.first().map(|p| p.id);
                        self.cwd.clear();
                        self.node.clear();
                        self.selected.clear();
                    }
                    if let Some(p) = self.pool() {
                        if !self.node.is_empty() && !p.layout.subpools.contains_key(&self.node) {
                            self.node.clear();
                        }
                    }
                }
                Ev::Log(l, m) => self.log(l, m),
                Ev::Jobs(j) => self.jobs = j,
                Ev::Bins(id, items) => {
                    if let Some(b) = self.bins.as_mut().filter(|b| b.pool == id) {
                        b.items = Some(items);
                    }
                }
                Ev::BinFiles(id, files, more) => {
                    if let Some(b) = self.bins.as_mut().filter(|b| b.pool == id) {
                        b.files = Some((files, more));
                    }
                }
                #[cfg(feature = "pro")]
                Ev::Versions(id, items) => {
                    if let Some(h) = self.history.as_mut().filter(|h| h.pool == id) {
                        h.items = items;
                        h.loading = false;
                    }
                }
            }
        }
        if changed {
            self.update_tray();
        }
        // The worker sends the listing already indexed and sorted; only check
        // that the current folder and the selection still exist.
        if let Some((entries, index, conn, root)) = self.pool().map(|p| (p.entries.clone(), p.index.clone(), p.connected(), p.first_root())) {
            let ptr = Arc::as_ptr(&entries) as usize;
            if ptr != self.index_of {
                self.index_of = ptr;
                if !entries.is_empty() || conn == 0 {
                    let on_disk = root.map(|r| rel_to_abs(&r, &self.cwd).is_dir()).unwrap_or(false);
                    if !self.cwd.is_empty() && !on_disk && !index.contains_key(&self.cwd) && !entries.iter().any(|e| e.is_dir && e.path == self.cwd) {
                        self.cwd.clear();
                    }
                    if !self.selected.is_empty() {
                        let live: BTreeSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
                        self.selected.retain(|s| live.contains(s.as_str()));
                    }
                }
            }
        }
    }

    /// Tell the tray icon what runs and what needs attention.
    fn update_tray(&self) {
        let job = self.jobs.iter().find(|j| j.state == JobState::Running).map(|j| {
            let t = if j.pool_name.is_empty() { j.title.clone() } else { format!("{} ({})", j.title, j.pool_name) };
            (t, j.live.clone())
        });
        let queued = self.jobs.iter().filter(|j| j.state == JobState::Queued).count();
        let mut alerts = Vec::new();
        for p in &self.pools {
            if p.paused.is_some() {
                alerts.push(format!("mirroring of “{}” is paused for safety", p.name));
            } else if p.problems > 0 {
                alerts.push(format!("“{}” has {} damaged file(s)", p.name, p.problems));
            }
        }
        let alert = (!alerts.is_empty()).then(|| alerts.join("; "));
        *self.shared.status.lock().unwrap() = super::tray::TrayStatus { job, queued, alert };
    }

    // ---- left: pools -------------------------------------------------------

    /// Left side: the selected pool's actions on top, the list of pools
    /// below, settings at the bottom.
    fn pools_panel(&mut self, ui: &mut egui::Ui) {
        egui::TopBottomPanel::bottom("settings").show_separator_line(true).show_inside(ui, |ui| {
            ui.add_space(4.0);
            self.settings_panel(ui);
        });
        // One scroll area for the actions and the pools: with large sizes or a
        // small window they do not fit, and must not run under the settings.
        egui::ScrollArea::vertical().id_salt("pools-side").auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(4.0);
            if self.pool().is_some() {
                self.pool_actions(ui);
                ui.separator();
            }
            self.pool_list(ui);
        });
    }

    fn pool_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Pools").strong());
            if ui.button("➕ New pool…").on_hover_text("Choose a folder to protect").clicked() {
                if let Some(root) = rfd::FileDialog::new().set_title("Folder to protect").pick_folder() {
                    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "My files".into());
                    let inside = bsr::pool::enclosing_pool(&root).and_then(|o| bsr::pool::read_pool_file(&o).ok()).map(|pf| pf.pool_name);
                    self.dialog = Dialog::NewPool { root, name, label: "Drive A".into(), whole: true, inside };
                }
            }
            if ui.button("📂 Open…").on_hover_text("Open pool folders that this app has not seen yet (several at once: Ctrl/Shift)").clicked() {
                for root in rfd::FileDialog::new().set_title("Pool folders on drives (Ctrl/Shift to select several)").pick_folders().unwrap_or_default() {
                    self.h.send(Cmd::Attach { root });
                }
            }
        });
        ui.separator();
        if self.pools.is_empty() {
            ui.label(RichText::new("No pools yet.").weak());
        }
        let mut pick: Option<(Uuid, String)> = None;
        let mut remove: Option<(Uuid, String)> = None;
        let mut smart: Option<(String, PathBuf)> = None;
        let mut rename_drive: Option<(Uuid, String)> = None;
        let mut refresh: Option<(Uuid, Option<PathBuf>)> = None;
        // Scrolls with the pool actions above it (see `pools_panel`).
        ui.scope(|ui| {
            for p in &self.pools {
                let total = p.members.len();
                let conn = p.connected();
                let selected = self.sel == Some(p.id);
                let color = if conn == 0 {
                    Color32::GRAY
                } else if conn < total || total < 2 || p.problems > 0 || p.paused.is_some() || !p.nested.is_empty() {
                    AMBER
                } else {
                    GREEN
                };
                let here = selected && self.node.is_empty();
                let r = ui.selectable_label(here, RichText::new(format!("{}   {conn}/{total} drives", p.name)).strong().color(if here { ui.visuals().strong_text_color() } else { color }));
                if r.clicked() {
                    pick = Some((p.id, String::new()));
                }
                // Sub-pools, as a tree.
                for (rel, name) in p.layout.subpools.iter() {
                    let depth = p.layout.subpools.keys().filter(|o| *o != rel && bsr::fsutil::is_under(rel, o)).count() + 1;
                    let on = selected && self.node == *rel;
                    ui.horizontal(|ui| {
                        ui.add_space(14.0 * depth as f32);
                        let r = ui.selectable_label(on, format!("📂 {name}")).on_hover_text(format!("Sub-pool: folder “{rel}”"));
                        if r.clicked() {
                            pick = Some((p.id, rel.clone()));
                        }
                    });
                }
                if selected {
                    ui.indent(p.id, |ui| {
                        for m in &p.members {
                            ui.horizontal(|ui| {
                                let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                                if m.connected {
                                    ui.painter().circle_filled(r.center(), 4.5, GREEN);
                                } else {
                                    ui.painter().circle_stroke(r.center(), 4.0, egui::Stroke::new(1.5_f32, Color32::GRAY));
                                }
                                let r = ui.label(&m.label);
                                if let Some(root) = &m.root {
                                    r.on_hover_text(root.display().to_string());
                                }
                                if ui.small_button("✏").on_hover_text("Rename this drive (in this pool)").clicked() {
                                    rename_drive = Some((m.id, m.label.clone()));
                                }
                                if let Some(root) = m.root.clone().filter(|_| m.connected) {
                                    if ui.small_button("⚕ SMART").on_hover_text("Check the drive's own health report (SMART): read only, nothing is written").clicked() {
                                        smart = Some((m.label.clone(), root));
                                    }
                                    let two = p.connected() >= 2;
                                    if ui
                                        .add_enabled(two, egui::Button::new("♻ Refresh…").small())
                                        .on_hover_text("Bit refresh this drive: rewrite its files with verification to renew the stored bits.\nYou choose the pool and the folder; the other drives are not touched.")
                                        .on_disabled_hover_text("Bit refresh needs a second drive of this pool connected: a file found rotten\nis written back from the good copy on the other drive.")
                                        .clicked()
                                    {
                                        refresh = Some((p.id, m.disk.clone()));
                                    }
                                }
                            });
                            if !m.connected {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("not connected").small().color(AMBER));
                                    if ui.small_button("Remove from pool…").on_hover_text("For a failed or retired drive: forget it so a replacement can be linked").clicked() {
                                        remove = Some((m.id, m.label.clone()));
                                    }
                                });
                            }
                            for i in &m.issues {
                                ui.label(RichText::new(format!("⚠ {i}")).small().color(AMBER));
                            }
                        }
                        if total < 2 {
                            ui.label(RichText::new("Only 1 copy: link a second drive so damaged files can be repaired.").small().color(AMBER));
                        }
                    });
                }
                ui.add_space(4.0);
            }
        });
        if let Some((member, label)) = remove {
            self.dialog = Dialog::RemoveDrive { member, label, typed: String::new() };
        }
        if let Some((label, root)) = smart {
            self.check_smart(label, root, false);
        }
        if let Some((member, old)) = rename_drive {
            self.dialog = Dialog::RenameDrive { member, label: old.clone(), old };
        }
        if let Some((pool, disk)) = refresh {
            let node = if self.sel == Some(pool) { self.node.clone() } else { String::new() };
            self.dialog = Dialog::Refresh { disk, pool: Some(pool), node, items: vec![], items_pool: pool, use_items: false, all: false, days: 365 };
        }
        if let Some((id, node)) = pick {
            if self.sel != Some(id) || self.node != node {
                self.sel = Some(id);
                self.cwd = node.clone();
                self.node = node;
                self.selected.clear();
                self.index_of = 0;
            }
        }
    }

    /// What can be done with the selected pool or sub-pool.
    fn pool_actions(&mut self, ui: &mut egui::Ui) {
        let Some(p) = self.pool().cloned() else { return };
        let conn = p.connected() > 0;
        let node = self.node.clone();
        let node_name = if node.is_empty() { p.name.clone() } else { p.layout.subpools.get(&node).cloned().unwrap_or_else(|| node.clone()) };
        ui.horizontal(|ui| {
            ui.label(RichText::new(if node.is_empty() { format!("Pool “{node_name}”") } else { format!("Sub-pool “{node_name}”  ({node})") }).strong());
            if node.is_empty() {
                if ui.add_enabled(conn, egui::Button::new("✏").small()).on_hover_text("Rename this pool").on_disabled_hover_text("Connect a drive of this pool first").clicked() {
                    self.dialog = Dialog::RenamePool { name: p.name.clone() };
                }
            } else if ui.small_button("✏").on_hover_text("Rename this sub-pool").clicked() {
                self.dialog = Dialog::Subpool { rel: node.clone(), name: node_name.clone() };
            }
        });
        ui.vertical(|ui| {
            if node.is_empty() {
                let connected = p.members.iter().filter(|m| m.connected).count();
                let can_link = connected < bsr::edition::max_copies();
                let hint = if can_link {
                    "Add a folder on another drive as a mirror of this pool".to_string()
                } else {
                    let more = if cfg!(feature = "pro") { "\nBitScanRepair Pro keeps 3 or more live at the same time." } else { "" };
                    format!(
                        "BitScanRepair keeps up to {} copies live at the same time.{more}\nUnplug one of this pool's drives to link another one: the pool keeps\nall its drives and brings each up to date when it is connected.",
                        bsr::edition::FREE_MAX_COPIES
                    )
                };
                let label = if can_link { "🔗 Link a drive…".to_string() } else { format!("🔗 Link a drive… ({} connected)", connected) };
                if ui.add_enabled(can_link, egui::Button::new(label)).on_hover_text(&hint).on_disabled_hover_text(&hint).clicked() {
                    if let Some(root) = rfd::FileDialog::new().set_title("Folder on another drive").pick_folder() {
                        let letter = (b'A' + p.members.len().min(25) as u8) as char;
                        self.dialog = Dialog::Link { root, label: format!("Drive {letter}") };
                    }
                }
            }
            ui.add_enabled_ui(conn, |ui| {
                let scope = if node.is_empty() { "the whole pool".to_string() } else { format!("only “{node_name}”") };
                if ui.button("🔍 Hash check & repair").on_hover_text(format!("Read every copy of {scope}, compare with the records, repair damage.\nRuns as a job: you can pause it and resume it later.")).clicked() {
                    self.h.send(Cmd::Verify { pool: p.id, at: node.clone() });
                }
                if ui.button("⟳ Scan & sync now").on_hover_text(format!("Look for changed files in {scope} on every drive, hash them and mirror the changes")).clicked() {
                    self.h.send(Cmd::Sync { pool: p.id, force: false, at: node.clone() });
                }
                if ui.button("🗑 Trash & quarantine…").on_hover_text("See the replaced, deleted and damaged files kept on each drive, and empty them").clicked() {
                    self.open_bins(p.id, None);
                }
                #[cfg(feature = "pro")]
                if node.is_empty() {
                    self.pro_buttons(ui, &p);
                }
                ui.add_space(4.0);
                self.protection_panel(ui, &p, &node, &node_name);
            });
            if node.is_empty() {
                if ui.small_button("Remove pool from app…").clicked() {
                    self.dialog = Dialog::Forget { typed: String::new() };
                }
            } else {
                ui.horizontal(|ui| {
                    if ui.small_button("Rename sub-pool…").clicked() {
                        self.dialog = Dialog::Subpool { rel: node.clone(), name: node_name.clone() };
                    }
                    if ui.small_button("Remove sub-pool…").on_hover_text("Its folders stay protected by the pool above it").clicked() {
                        self.dialog = Dialog::RemoveSubpool { rel: node.clone(), name: node_name.clone() };
                    }
                });
            }
        });
    }

    /// What the selected pool / sub-pool protects, and buttons to change it.
    fn protection_panel(&mut self, ui: &mut egui::Ui, p: &PoolSnap, node: &str, node_name: &str) {
        let l = &p.layout;
        ui.label(RichText::new("Protection").strong());
        let tops = l.tops();
        let whole_key = tops.iter().any(|a| a == node);
        let by_parent = tops.iter().find(|a| *a != node && bsr::fsutil::is_under(node, a)).cloned();
        let mut whole = whole_key || by_parent.is_some();
        let what = if node.is_empty() { "Everything in the pool folder".to_string() } else { format!("Everything in “{node_name}”") };
        let r = ui.add_enabled(by_parent.is_none(), egui::Checkbox::new(&mut whole, what));
        let r = match &by_parent {
            Some(a) => r.on_disabled_hover_text(format!("Protected as part of “{}”", if a.is_empty() { "the whole pool folder" } else { a })),
            None => r.on_hover_text("On: every file and folder in it, also ones added later.\nOff: only the folders you add."),
        };
        if r.changed() {
            if whole {
                self.h.send(Cmd::Protect { pool: p.id, rel: node.to_string() });
            } else {
                self.dialog = Dialog::Unprotect { rel: node.to_string(), typed: String::new(), more: vec![] };
            }
        }
        // The folders themselves are shown, and changed, in the file browser.
        let inner = tops.iter().filter(|a| *a != node && bsr::fsutil::is_under(a, node)).count();
        let left_out = l.excluded.iter().filter(|x| bsr::fsutil::is_under(x, node)).count();
        if !whole && inner == 0 {
            ui.label(RichText::new("Nothing here is protected yet.").small().color(AMBER));
        } else {
            let mut parts = Vec::new();
            if !whole {
                parts.push(if inner == 1 { "1 folder protected".to_string() } else { format!("{inner} folders protected") });
            }
            if left_out > 0 {
                parts.push(format!("{left_out} left out"));
            }
            if !parts.is_empty() {
                ui.label(RichText::new(parts.join(", ")).small().weak());
            }
        }
        ui.label(RichText::new("Select folders in the browser to protect them, stop protecting them or leave them out (or right-click).").small().weak());
        ui.horizontal(|ui| {
            if ui.button("➕ Protect folders…").on_hover_text("Choose one or more folders inside the pool folder (Ctrl/Shift to select several):\nthey are hashed and mirrored. Each belongs to the nearest sub-pool above it.").clicked() {
                for rel in self.pick_in_pool(p, node, "Folders to protect", true) {
                    self.h.send(Cmd::Protect { pool: p.id, rel });
                }
            }
            if ui.button("➕ Sub-pool…").on_hover_text("Name a folder as a sub-pool, so jobs can focus on it").clicked() {
                if let Some(rel) = self.pick_in_pool(p, node, "Folder for the sub-pool", false).into_iter().next() {
                    self.subpool_dialog(p, rel);
                }
            }
        });
    }

    /// Let the user pick a folder inside the pool (starting at `start`) and
    /// return it as a pool path.
    fn pick_in_pool(&mut self, p: &PoolSnap, start: &str, title: &str, many: bool) -> Vec<String> {
        let roots: Vec<PathBuf> = p.members.iter().filter(|m| m.connected).filter_map(|m| m.root.clone()).collect();
        let Some(first) = roots.first().cloned() else { return vec![] };
        let dlg = rfd::FileDialog::new().set_title(title).set_directory(rel_to_abs(&first, start));
        let dirs = if many { dlg.pick_folders().unwrap_or_default() } else { dlg.pick_folder().into_iter().collect() };
        let mut out = Vec::new();
        for dir in dirs {
            let dir = dir.canonicalize().unwrap_or(dir);
            match roots.iter().find_map(|r| bsr::fsutil::abs_to_rel(r, &dir)) {
                Some(rel) => out.push(rel),
                None => self.log(Level::Error, format!("{} is not inside the pool folder ({})", dir.display(), first.display())),
            }
        }
        out
    }

    /// Name a folder as a sub-pool. A folder that already is another pool's
    /// folder has to be joined first: offer that, and say how.
    fn subpool_dialog(&mut self, p: &PoolSnap, rel: String) {
        if let Some(n) = p.nested.iter().find(|n| n.rel == rel) {
            self.log(
                Level::Warn,
                format!("“{rel}” already is the folder of pool “{}”, so it cannot simply be named a sub-pool: join that pool into this one first (the Join window is open now). {}", n.name, bsr::pool::join_how(&rel, &n.name)),
            );
            self.dialog = Dialog::Join { rel, name: n.name.clone() };
            return;
        }
        let name = p.layout.subpools.get(&rel).cloned().unwrap_or_else(|| name_of(&rel).to_string());
        self.dialog = Dialog::Subpool { rel, name };
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        self.edition_panel(ui);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Files read at once per drive").small().weak());
            let r = ui.add(egui::DragValue::new(&mut self.settings.read_threads).range(1..=16)).on_hover_text(
                "All drives are always read at the same time.\nPer drive: 1–2 for hard disks (more makes them seek), 4–8 for SSDs.\nApplies to the next job.",
            );
            if r.changed() {
                self.settings.save();
                self.h.send(Cmd::SetLanes(self.settings.read_threads));
            }
        });
        self.sizes_settings(ui);
        if !self.tray_ok {
            return;
        }
        ui.separator();
        ui.label(RichText::new("When closing the window").small().weak());
        let before = self.settings.close_action;
        egui::ComboBox::from_id_salt("close_action")
            .selected_text(match self.settings.close_action {
                CloseAction::Ask => "Ask me",
                CloseAction::Tray => "Keep running in tray",
                CloseAction::Exit => "Exit",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.settings.close_action, CloseAction::Ask, "Ask me");
                ui.selectable_value(&mut self.settings.close_action, CloseAction::Tray, "Keep running in tray");
                ui.selectable_value(&mut self.settings.close_action, CloseAction::Exit, "Exit");
            });
        if self.settings.close_action != before {
            self.settings.save();
        }
    }

    /// Interface and text size, kept in the settings.
    fn sizes_settings(&mut self, ui: &mut egui::Ui) {
        let pct = |v: f64| format!("{:.0} %", v * 100.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("UI size").small().weak());
            let r = ui
                .add(egui::DragValue::new(&mut self.settings.ui_scale).range(fonts::UI_SCALE).speed(0.01).custom_formatter(|v, _| pct(v)).custom_parser(|t| t.trim_end_matches([' ', '%']).parse::<f64>().ok().map(|v| v / 100.0)))
                .on_hover_text("Size of the whole window: text, buttons and spacing.\nCtrl + / Ctrl − / Ctrl 0 work too.");
            // Applied when the drag ends, so the value does not jump under the mouse.
            if r.drag_stopped() || (r.changed() && !r.dragged()) {
                self.set_ui_scale(ui.ctx(), self.settings.ui_scale);
            }
            ui.label(RichText::new("Text").small().weak());
            let r = ui
                .add(egui::DragValue::new(&mut self.settings.text_scale).range(fonts::TEXT_SCALE).speed(0.01).custom_formatter(|v, _| pct(v)).custom_parser(|t| t.trim_end_matches([' ', '%']).parse::<f64>().ok().map(|v| v / 100.0)))
                .on_hover_text("Size of the text only.");
            if r.changed() {
                fonts::apply_text_scale(ui.ctx(), self.settings.text_scale);
            }
            if r.drag_stopped() || (r.changed() && !r.dragged()) {
                self.settings.save();
            }
            let normal = self.settings.ui_scale == 1.0 && self.settings.text_scale == 1.0;
            if ui.add_enabled(!normal, egui::Button::new("↺").small()).on_hover_text("Normal sizes").clicked() {
                self.settings.text_scale = 1.0;
                fonts::apply_text_scale(ui.ctx(), 1.0);
                self.set_ui_scale(ui.ctx(), 1.0);
            }
        });
    }

    fn set_ui_scale(&mut self, ctx: &egui::Context, v: f32) {
        let v = (v * 20.0).round() / 20.0;
        self.settings.ui_scale = v.clamp(*fonts::UI_SCALE.start(), *fonts::UI_SCALE.end());
        ctx.set_zoom_factor(self.settings.ui_scale);
        self.settings.save();
    }

    /// Ctrl + / Ctrl − / Ctrl 0: the interface size.
    fn sizes_keys(&mut self, ctx: &egui::Context) {
        use egui::gui_zoom::kb_shortcuts::{ZOOM_IN, ZOOM_IN_SECONDARY, ZOOM_OUT, ZOOM_RESET};
        let (reset, up, down) = ctx.input_mut(|i| {
            (i.consume_shortcut(&ZOOM_RESET), i.consume_shortcut(&ZOOM_IN) || i.consume_shortcut(&ZOOM_IN_SECONDARY), i.consume_shortcut(&ZOOM_OUT))
        });
        if reset {
            self.set_ui_scale(ctx, 1.0);
        } else if up {
            self.set_ui_scale(ctx, self.settings.ui_scale + 0.1);
        } else if down {
            self.set_ui_scale(ctx, self.settings.ui_scale - 0.1);
        }
    }

    #[cfg(not(feature = "pro"))]
    fn edition_panel(&mut self, _ui: &mut egui::Ui) {
        // Version and license are in the footer.
    }

    #[cfg(feature = "pro")]
    fn edition_panel(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        match bsr::pro::license::current() {
            Some(l) => {
                ui.label(RichText::new(format!("BitScanRepair Pro · licensed to {}", l.name)).small().color(GREEN));
                if ui.small_button("Remove license from this PC…").clicked() {
                    self.dialog = Dialog::RemoveLicense;
                }
            }
            None => {
                ui.label(RichText::new("Free edition · up to 2 drives connected per pool").small().weak());
                if ui.small_button("Enter Pro license key…").on_hover_text("Pro: 3 or more copies live at the same time, integrity reports, version history").clicked() {
                    self.dialog = Dialog::License { key: String::new(), error: None };
                }
            }
        }
    }

    /// Pro: report and history buttons. Without a license they open the key dialog.
    #[cfg(feature = "pro")]
    fn pro_buttons(&mut self, ui: &mut egui::Ui, p: &PoolSnap) {
        let pro = bsr::edition::is_pro();
        let tag = if pro { "" } else { " (Pro)" };
        if ui.button(format!("📄 Integrity report…{tag}")).on_hover_text("Save an HTML report: drives, copies, last hash check, damaged and overdue files").clicked() {
            if !pro {
                self.dialog = Dialog::License { key: String::new(), error: None };
            } else {
                let name = format!("{} integrity report {}.html", p.name, chrono::Local::now().format("%Y-%m-%d"));
                if let Some(path) = rfd::FileDialog::new().set_title("Save integrity report").set_file_name(name).add_filter("HTML", &["html"]).save_file() {
                    self.h.send(Cmd::Report { pool: p.id, path });
                }
            }
        }
        if ui.button(format!("🕘 Version history…{tag}")).on_hover_text("Earlier versions of replaced or deleted files (kept until you empty the trash): restore any of them").clicked() {
            if !pro {
                self.dialog = Dialog::License { key: String::new(), error: None };
            } else {
                let filter = match self.selected.iter().next() {
                    Some(s) if self.selected.len() == 1 => s.clone(),
                    _ => String::new(),
                };
                self.history = Some(History { pool: p.id, items: Vec::new(), filter, loading: true });
                self.h.send(Cmd::ListVersions { pool: p.id });
            }
        }
    }

    #[cfg(feature = "pro")]
    fn history_window(&mut self, ctx: &egui::Context) {
        let Some(h) = self.history.as_mut() else { return };
        let mut open = true;
        let mut restore = None;
        let mut reload = false;
        let busy = false;
        egui::Window::new("Version history").open(&mut open).default_size([760.0, 440.0]).show(ctx, |ui| {
            ui.label(RichText::new("Earlier versions of files that were replaced or deleted, kept in the trash on each drive until you empty it. Restoring puts the version back on every drive; the version it replaces goes to the trash, so a restore can be undone too.").small().weak());
            ui.horizontal(|ui| {
                ui.label("Filter:");
                ui.text_edit_singleline(&mut h.filter);
                if ui.button("⟳ Reload").clicked() {
                    reload = true;
                }
            });
            ui.separator();
            if h.loading {
                ui.spinner();
                return;
            }
            let f = h.filter.to_lowercase();
            let items: Vec<&bsr::pro::history::Version> = h.items.iter().filter(|v| f.is_empty() || v.rel.to_lowercase().contains(&f)).collect();
            if items.is_empty() {
                ui.label(RichText::new("No earlier versions found.").weak());
                return;
            }
            let (hh, rh) = (fonts::row_height(ui, 20.0), fonts::row_height(ui, 22.0));
            TableBuilder::new(ui)
                .striped(true)
                .column(Column::remainder().at_least(240.0).clip(true))
                .column(Column::auto().at_least(120.0))
                .column(Column::auto().at_least(70.0))
                .column(Column::auto().at_least(90.0))
                .column(Column::auto())
                .header(hh, |mut r| {
                    r.col(|ui| { ui.strong("File"); });
                    r.col(|ui| { ui.strong("Replaced / deleted"); });
                    r.col(|ui| { ui.strong("Size"); });
                    r.col(|ui| { ui.strong("Drives"); });
                    r.col(|_| {});
                })
                .body(|body| {
                    body.rows(rh, items.len(), |mut row| {
                        let v = items[row.index()];
                        row.col(|ui| {
                            ui.label(&v.rel).on_hover_text(&v.rel);
                        });
                        row.col(|ui| {
                            ui.label(fmt_time(v.at * 1_000_000_000));
                        });
                        row.col(|ui| {
                            ui.label(fmt_size(v.size));
                        });
                        row.col(|ui| {
                            ui.label(v.drives.join(", "));
                        });
                        row.col(|ui| {
                            let what = if v.current { "Restore (replace current)" } else { "Restore" };
                            if ui.add_enabled(!busy, egui::Button::new(what).small()).clicked() {
                                restore = Some(v.clone());
                            }
                        });
                    });
                });
        });
        let pool = h.pool;
        if let Some(version) = restore {
            h.loading = true;
            self.h.send(Cmd::Restore { pool, version });
        } else if reload {
            h.loading = true;
            self.h.send(Cmd::ListVersions { pool });
        }
        if !open {
            self.history = None;
        }
    }

    /// Decide what a close request means: tray, exit, or ask.
    fn handle_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if self.outcome != Outcome::Open {
            return; // already decided; let it close
        }
        let decided = if self.shared.exit_requested.load(Ordering::SeqCst) || !self.tray_ok {
            Some(Outcome::Exit)
        } else {
            match self.settings.close_action {
                CloseAction::Tray => Some(Outcome::Tray),
                CloseAction::Exit => Some(Outcome::Exit),
                CloseAction::Ask => None,
            }
        };
        match decided {
            Some(o) => {
                self.outcome = o;
                self.detach();
                // Hide first: on Windows the closed window is only destroyed the
                // next time the event loop runs, which is not until the window is
                // reopened from the tray, or never when exiting. Left visible, it
                // looks frozen.
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
            None => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_dialog = true;
                self.remember = false;
            }
        }
    }

    fn close_dialog(&mut self, ctx: &egui::Context) {
        if !self.close_dialog {
            return;
        }
        let mut choice: Option<Outcome> = None;
        let mut cancel = false;
        egui::Window::new("Close BitScanRepair")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("Keep BitScanRepair running in the system tray?");
                ui.label(RichText::new("In the tray it keeps monitoring your pools and mirroring changes.\nClick the tray icon to open the window again; right-click it to exit.").small().weak());
                let running: Vec<&str> = self.jobs.iter().filter(|j| j.state == JobState::Running).map(|j| j.title.as_str()).collect();
                if !running.is_empty() {
                    ui.label(RichText::new(format!("Running now: {}. Exiting pauses it safely; resume it next time from the Jobs list.", running.join(", "))).small().color(AMBER));
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("Minimize to tray").clicked() {
                        choice = Some(Outcome::Tray);
                    }
                    if ui.button("Exit").clicked() {
                        choice = Some(Outcome::Exit);
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
                ui.checkbox(&mut self.remember, "Remember my choice (change it later in the left panel)");
            });
        if cancel {
            self.close_dialog = false;
        }
        if let Some(o) = choice {
            if self.remember {
                self.settings.close_action = if o == Outcome::Tray { CloseAction::Tray } else { CloseAction::Exit };
                self.settings.save();
            }
            self.close_dialog = false;
            self.outcome = o;
            self.detach();
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    // ---- bottom: jobs & log ------------------------------------------------

    /// The job queue (a panel the user can make taller or shorter).
    fn jobs_panel(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        let finished = self.jobs.iter().any(|j| j.state.finished());
        ui.horizontal(|ui| {
            ui.strong("Jobs");
            let running = self.jobs.iter().filter(|j| j.state == JobState::Running).count();
            let queued = self.jobs.iter().filter(|j| j.state == JobState::Queued).count();
            let txt = match (running, queued) {
                (0, 0) => "idle — monitoring pools for changes".to_string(),
                (r, 0) => format!("{r} running"),
                (r, q) => format!("{r} running, {q} waiting"),
            };
            ui.label(RichText::new(txt).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.toggle_value(&mut self.show_log, "Activity log");
                if finished && ui.small_button("Clear finished jobs").clicked() {
                    self.h.send(Cmd::ClearFinished);
                }
            });
        });
        // Running first, then waiting, then unfinished, then finished.
        let rank = |s: JobState| match s {
            JobState::Running => 0,
            JobState::Queued => 1,
            JobState::Paused | JobState::Interrupted => 2,
            _ => 3,
        };
        let mut jobs = self.jobs.clone();
        jobs.sort_by_key(|j| rank(j.state));
        let mut cmd: Option<Cmd> = None;
        let mut discard: Option<(Uuid, String)> = None;
        let mut open_log: Option<(Uuid, String, PathBuf)> = None;
        let mut title_w = self.settings.job_title_width;
        let mut divider_done = false;
        if !jobs.is_empty() {
            egui::ScrollArea::vertical().id_salt("jobs").auto_shrink([false, false]).show(ui, |ui| {
                for j in &jobs {
                    ui.horizontal(|ui| {
                        let (icon, color) = match j.state {
                            JobState::Running => ("▶", ui.visuals().text_color()),
                            JobState::Queued => ("⏳", Color32::GRAY),
                            JobState::Paused => ("⏸", AMBER),
                            JobState::Interrupted => ("⚠", AMBER),
                            JobState::Done => ("✔", GREEN),
                            JobState::Failed => ("✖", RED),
                            JobState::Stopped => ("⏹", Color32::GRAY),
                        };
                        ui.label(RichText::new(icon).color(color));
                        let max_w = (ui.available_width() - 200.0).max(80.0);
                        let w = title_w.clamp(80.0, max_w);
                        ui.allocate_ui_with_layout(egui::vec2(w, 18.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.set_min_width(w);
                            ui.add(egui::Label::new(RichText::new(&j.title).strong()).truncate()).on_hover_text(format!("{} (pool \"{}\")", j.title, j.pool_name));
                        });
                        // The divider between the names and the progress: drag it.
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(8.0, 18.0), egui::Sense::click_and_drag());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::ResizeHorizontal).on_hover_text("Drag to make the job names wider or narrower (double-click: default)");
                        let active = resp.hovered() || resp.dragged();
                        let stroke = if active { ui.visuals().widgets.active.fg_stroke } else { ui.visuals().widgets.noninteractive.bg_stroke };
                        ui.painter().vline(rect.center().x, rect.y_range(), stroke);
                        if resp.dragged() {
                            title_w = (title_w.clamp(80.0, max_w) + resp.drag_delta().x).clamp(80.0, max_w);
                        }
                        if resp.drag_stopped() {
                            divider_done = true;
                        }
                        if resp.double_clicked() {
                            title_w = super::settings::default_job_title_width();
                            divider_done = true;
                        }
                        match j.state {
                            JobState::Running => {
                                // Buttons at the right edge, the bar takes all the width left.
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if let Some(path) = &j.log {
                                        if ui.small_button("📜 Log").on_hover_text(format!("Job log (saved on the drive):\n{}", path.display())).clicked() {
                                            open_log = Some((j.id, j.title.clone(), path.clone()));
                                        }
                                    }
                                    if j.live.stopping() {
                                        ui.label(RichText::new("stopping at a safe point…").small().weak());
                                        ui.spinner();
                                    } else {
                                        if ui.button("⏹ Stop").on_hover_text("Stop safely. Work done so far is kept.").clicked() {
                                            cmd = Some(Cmd::StopJob(j.id));
                                        }
                                        if j.resumable && ui.button("⏸ Pause").on_hover_text("Stop safely and keep the progress (also when you unplug the drive afterwards). Resume it later from here.").clicked() {
                                            cmd = Some(Cmd::PauseJob(j.id));
                                        }
                                    }
                                    job_progress(ui, j, ui.available_width());
                                });
                            }
                            JobState::Queued => {
                                ui.label(RichText::new("waiting for the job before it on this pool").weak());
                                if ui.small_button("Cancel").clicked() {
                                    cmd = Some(Cmd::StopJob(j.id));
                                }
                            }
                            JobState::Paused | JobState::Interrupted => {
                                if ui.add_enabled(j.connected, egui::Button::new("▶ Resume")).on_hover_text("Continue where it stopped").on_disabled_hover_text("Connect a drive of this pool first").clicked() {
                                    cmd = Some(Cmd::ResumeJob(j.id));
                                }
                                if ui.add_enabled(j.connected, egui::Button::new("⟲ Restart")).on_hover_text("Start again from the beginning").on_disabled_hover_text("Connect a drive of this pool first").clicked() {
                                    cmd = Some(Cmd::RestartJob(j.id));
                                }
                                if ui.small_button("Discard…").on_hover_text("Forget this job (nothing on the drives changes; a later scan still reuses the hashes already computed)").clicked() {
                                    discard = Some((j.id, j.title.clone()));
                                }
                                ui.label(RichText::new(&j.summary).small().color(AMBER));
                            }
                            JobState::Done => {
                                ui.label(RichText::new(&j.summary).small().color(GREEN));
                            }
                            JobState::Failed => {
                                ui.label(RichText::new(&j.summary).small().color(RED));
                            }
                            JobState::Stopped => {
                                ui.label(RichText::new(&j.summary).small().weak());
                            }
                        }
                        if let Some(path) = j.log.as_ref().filter(|_| j.state != JobState::Running) {
                            if ui.small_button("📜 Log").on_hover_text(format!("Job log (saved on the drive):\n{}", path.display())).clicked() {
                                open_log = Some((j.id, j.title.clone(), path.clone()));
                            }
                        }
                    });
                }
            });
        }
        if title_w != self.settings.job_title_width {
            self.settings.job_title_width = title_w;
        }
        if divider_done {
            self.settings.save();
        }
        if let Some(c) = cmd {
            self.h.send(c);
        }
        if let Some((id, title)) = discard {
            self.dialog = Dialog::DiscardJob { id, title };
        }
        if let Some((id, title, path)) = open_log {
            self.log_view = Some(LogView { id, title, path, lines: Vec::new(), loaded: None, filter: String::new() });
        }
    }

    /// The activity log (a panel the user can make taller or shorter).
    fn activity_panel(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.strong("Activity log");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Clear activity log").clicked() {
                    self.logs.clear();
                }
            });
        });
        {
            egui::ScrollArea::vertical().id_salt("activity").stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                for (l, t, m) in &self.logs {
                    let c = match l {
                        Level::Info => ui.visuals().text_color(),
                        Level::Ok => GREEN,
                        Level::Warn => AMBER,
                        Level::Error => RED,
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(t).weak().monospace());
                        ui.label(RichText::new(m).color(c));
                    });
                }
            });
        }
    }

    /// Version and license, at the very bottom of the window.
    fn footer(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(concat!("BitScanRepair ", env!("BSR_VERSION"))).small());
            ui.label(RichText::new("·").small().weak());
            let (edition, license) = edition_text();
            ui.label(RichText::new(edition).small().weak());
            ui.label(RichText::new("·").small().weak());
            if ui.add(egui::Label::new(RichText::new(license).small().weak().underline()).sense(egui::Sense::click())).on_hover_text("Show the license").clicked() {
                self.show_license = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new("No warranty: keep more than one copy of what matters.").small().weak());
            });
        });
    }

    /// Read the SMART report of a drive in the background.
    fn check_smart(&mut self, label: String, root: PathBuf, admin: bool) {
        if self.smart.iter().any(|w| w.root == root && w.result.lock().unwrap().is_none()) {
            return;
        }
        self.smart.retain(|w| w.root != root);
        let result = Arc::new(std::sync::Mutex::new(None));
        let (out, r) = (result.clone(), root.clone());
        let ctx = self.shared.ctx.lock().unwrap().clone();
        let _ = std::thread::Builder::new().name("bsr-smart".into()).spawn(move || {
            let res = if admin { bsr::smart::check_elevated(&r) } else { bsr::smart::check(&r) }.map_err(|e| format!("{e:#}"));
            *out.lock().unwrap() = Some(res);
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
        self.smart.push(SmartWin { label, root, result, admin });
    }

    fn smart_windows(&mut self, ctx: &egui::Context) {
        let mut close = Vec::new();
        let mut again = None;
        for (i, w) in self.smart.iter().enumerate() {
            let mut open = true;
            egui::Window::new(format!("SMART · {}", w.label)).id(egui::Id::new(("smart", &w.root))).open(&mut open).default_width(460.0).show(ctx, |ui| {
                ui.label(RichText::new(w.root.display().to_string()).small().weak());
                match &*w.result.lock().unwrap() {
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(if w.admin { "Waiting for administrator rights, then reading the drive's SMART data…" } else { "Reading the drive's SMART data…" });
                        });
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(format!("Could not read SMART: {e}")).color(AMBER));
                        ui.horizontal(|ui| {
                            if ui.small_button("⟳ Check again").clicked() {
                                again = Some((w.label.clone(), w.root.clone(), false));
                            }
                            if w.admin && ui.small_button("🔑 Try again as administrator").clicked() {
                                again = Some((w.label.clone(), w.root.clone(), true));
                            }
                        });
                    }
                    Some(Ok(r)) => {
                        use bsr::smart::Health;
                        let color = match r.health {
                            Health::Good => GREEN,
                            Health::Warning => AMBER,
                            Health::Failing => RED,
                            Health::Unknown => Color32::GRAY,
                        };
                        ui.label(RichText::new(format!("Health: {}", r.health.word())).heading().color(color));
                        ui.label(&r.verdict);
                        ui.add_space(4.0);
                        let what = [r.model.as_str(), r.serial.as_str()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" · serial ");
                        ui.label(RichText::new(format!("{}  {what}", r.device)).strong());
                        egui::Grid::new(("smartgrid", &w.root)).num_columns(2).striped(true).show(ui, |ui| {
                            for (k, v) in &r.facts {
                                ui.label(k);
                                ui.label(v);
                                ui.end_row();
                            }
                        });
                        for x in &r.warnings {
                            ui.label(RichText::new(format!("⚠ {x}")).color(AMBER));
                        }
                        if !r.attrs.is_empty() {
                            egui::CollapsingHeader::new(format!("All SMART values ({})", r.attrs.len())).id_salt(("smartattrs", &w.root)).show(ui, |ui| {
                                ui.label(RichText::new("Value, Worst and Limit are the maker's 0–255 scale (higher is better); a value at or below its limit means that part is failing. Raw is the counter itself.").small().weak());
                                egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                                    egui::Grid::new(("smartattrgrid", &w.root)).num_columns(6).striped(true).show(ui, |ui| {
                                        for h in ["ID", "Attribute", "Value", "Worst", "Limit", "Raw"] {
                                            ui.strong(h);
                                        }
                                        ui.end_row();
                                        let n = |x: Option<u8>| x.map(|x| x.to_string()).unwrap_or_else(|| "–".into());
                                        for a in &r.attrs {
                                            let c = if a.failing_now() { RED } else { ui.visuals().text_color() };
                                            ui.label(RichText::new(a.id.to_string()).color(c));
                                            ui.label(RichText::new(&a.name).color(c));
                                            ui.label(RichText::new(n(a.value)).color(c));
                                            ui.label(n(a.worst));
                                            ui.label(n(a.thresh));
                                            ui.label(a.raw_shown());
                                            ui.end_row();
                                        }
                                    });
                                });
                            });
                        }
                        if let Some(h) = &r.hint {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(h).small());
                                if ui.small_button("Copy").on_hover_text("Copy this to the clipboard").clicked() {
                                    ui.ctx().copy_text(h.clone());
                                }
                            });
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("From: {}. SMART is the drive's own opinion: a drive can fail without warning, which is why the pool keeps verified copies.", r.source)).small().weak());
                        });
                        ui.horizontal(|ui| {
                            if r.elevate
                                && ui
                                    .button("🔑 Read all values")
                                    .on_hover_text(if cfg!(windows) {
                                        "Windows asks for administrator rights once, then the drive's own SMART data is read\n(running hours, unsafe shutdowns, errors). Nothing is written to the drive."
                                    } else {
                                        "Asks for your password once (pkexec), then the drive's own SMART data is read\n(running hours, unsafe shutdowns, errors). Nothing is written to the drive."
                                    })
                                    .clicked()
                            {
                                again = Some((w.label.clone(), w.root.clone(), true));
                            }
                            if ui.small_button("⟳ Check again").clicked() {
                                again = Some((w.label.clone(), w.root.clone(), w.admin));
                            }
                        });
                    }
                }
            });
            if !open {
                close.push(i);
            }
        }
        for i in close.into_iter().rev() {
            self.smart.remove(i);
        }
        if let Some((l, r, admin)) = again {
            self.smart.retain(|w| w.root != r);
            self.check_smart(l, r, admin);
        }
    }

    fn license_window(&mut self, ctx: &egui::Context) {
        if !self.show_license {
            return;
        }
        let mut open = true;
        egui::Window::new("License").open(&mut open).default_size([640.0, 480.0]).show(ctx, |ui| {
            let (edition, license) = edition_text();
            ui.label(RichText::new(format!("BitScanRepair {} · {edition}", bsr::VERSION)).strong());
            ui.label(license);
            #[cfg(feature = "pro")]
            ui.label(RichText::new("The Pro features (src/pro) are licensed under the BitScanRepair Pro license (LICENSE-PRO.txt); the core is free software under the GNU GPL v3.").small());
            ui.separator();
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.label(RichText::new(include_str!("../../LICENSE")).monospace().small());
            });
        });
        self.show_license = open;
    }

    /// The job log window: what each job did, file by file.
    /// Open the trash & quarantine window; with `show`, list those files right away.
    fn open_bins(&mut self, pool: Uuid, show: Option<&'static str>) {
        self.bins = Some(Bins::new(pool, show));
        self.h.send(Cmd::BinUsage { pool });
        if show.is_some() {
            self.h.send(Cmd::BinFiles { pool });
        }
    }

    fn bins_window(&mut self, ctx: &egui::Context) {
        let Some(b) = self.bins.as_mut() else { return };
        let busy = self.pools.iter().any(|p| p.id == b.pool && p.busy);
        let mut open = true;
        let mut send = None;
        egui::Window::new("Trash & quarantine").id(egui::Id::new("bins")).open(&mut open).resizable(true).default_width(760.0).show(ctx, |ui| {
            ui.label(RichText::new("Replaced and deleted files go to the trash, damaged copies to the quarantine, on each drive. They stay there until you empty them: nothing is removed automatically.").small().weak());
            ui.add_space(4.0);
            let Some(items) = &b.items else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Measuring…");
                });
                return;
            };
            if items.is_empty() {
                ui.label(RichText::new("No drive of this pool is connected.").weak());
                return;
            }
            if busy {
                ui.label(RichText::new("A job is running on this pool: wait until it is done (or pause it) to empty a folder.").small().color(AMBER));
            }
            egui::Grid::new("bins_grid").striped(true).spacing([16.0, 6.0]).show(ui, |ui| {
                ui.strong("Drive");
                ui.strong("Folder");
                ui.strong("Content");
                ui.label("");
                ui.end_row();
                for it in items {
                    for (bin, (n, bytes)) in [("trash", it.trash), ("quarantine", it.quarantine)] {
                        ui.label(&it.label).on_hover_text(it.root.display().to_string());
                        ui.label(if bin == "trash" { "Trash (replaced, deleted)" } else { "Quarantine (damaged)" });
                        ui.label(if n == 0 { "empty".to_string() } else { format!("{n} files · {}", fmt_size(bytes)) });
                        ui.horizontal(|ui| {
                            let dir = it.root.join(bsr::fsutil::META_DIR).join(bin);
                            if ui.add_enabled(dir.exists(), egui::Button::new("Open folder").small()).clicked() {
                                open_path(&dir);
                            }
                            if ui.add_enabled(n > 0 && !busy, egui::Button::new(RichText::new("Empty…").color(RED)).small()).clicked() {
                                b.confirm = Some((it.member, bin, it.label.clone()));
                            }
                        });
                        ui.end_row();
                    }
                }
            });
            ui.add_space(6.0);
            if let Some((member, bin, label)) = b.confirm.clone() {
                egui::Frame::new().fill(RED.gamma_multiply(0.12)).inner_margin(8.0).corner_radius(4.0).show(ui, |ui| {
                    ui.label(RichText::new(format!("Delete everything in the {bin} on \"{label}\" permanently?")).strong());
                    ui.label(RichText::new("This cannot be undone. The other drives are not touched.").small());
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("Delete permanently").color(RED)).clicked() {
                            send = Some(Cmd::EmptyBin { pool: b.pool, member, bin });
                            b.confirm = None;
                            b.items = None;
                        }
                        if ui.button("Cancel").clicked() {
                            b.confirm = None;
                        }
                    });
                });
            } else if ui.small_button("⟳ Measure again").clicked() {
                b.items = None;
                b.files = None;
                send = Some(Cmd::BinUsage { pool: b.pool });
            }

            // ---- The files themselves ----
            ui.separator();
            ui.horizontal(|ui| {
                ui.strong("Files:");
                for (key, label) in [("trash", "🗑 Trash"), ("quarantine", "☣ Quarantine"), ("", "Both")] {
                    if ui.selectable_label(b.show == Some(key), label).clicked() {
                        if b.files.is_none() || b.show.is_none() {
                            b.files = None;
                            send = Some(Cmd::BinFiles { pool: b.pool });
                        }
                        b.show = Some(key);
                    }
                }
                if b.show.is_some() && ui.small_button("⟳").on_hover_text("List again").clicked() {
                    b.files = None;
                    send = Some(Cmd::BinFiles { pool: b.pool });
                }
            });
            let Some(show) = b.show else {
                ui.label(RichText::new("Choose Trash or Quarantine to see the files.").small().weak());
                return;
            };
            let Some((files, more)) = &b.files else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Listing…");
                });
                return;
            };
            ui.horizontal(|ui| {
                ui.label("Find:");
                ui.add(egui::TextEdit::singleline(&mut b.filter).hint_text("part of a name or folder").desired_width(240.0));
            });
            let f = b.filter.to_lowercase();
            let rows: Vec<&BinEntry> = files.iter().filter(|e| show.is_empty() || e.bin == show).filter(|e| f.is_empty() || e.file.rel.to_lowercase().contains(&f)).collect();
            let total: u64 = rows.iter().map(|e| e.file.size).sum();
            ui.label(RichText::new(format!("{} file(s), {}{}", rows.len(), fmt_size(total), if *more { " (only the newest 20 000 per drive are listed)" } else { "" })).small().weak());
            if rows.is_empty() {
                ui.label(RichText::new("Nothing here.").weak());
                return;
            }
            let mut reveal: Option<PathBuf> = None;
            let (hh, rh) = (fonts::row_height(ui, 20.0), fonts::row_height(ui, 22.0));
            TableBuilder::new(ui)
                .id_salt("binfiles")
                .striped(true)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::exact(130.0))
                .column(Column::exact(90.0))
                .column(Column::exact(80.0))
                .column(Column::remainder().at_least(200.0).clip(true))
                .column(Column::exact(80.0))
                .column(Column::exact(40.0))
                .max_scroll_height(320.0)
                .header(hh, |mut h| {
                    for t in ["Put there", "Drive", "Folder", "Was at", "Size", ""] {
                        h.col(|ui| {
                            ui.strong(t);
                        });
                    }
                })
                .body(|body| {
                    body.rows(rh, rows.len(), |mut row| {
                        let e = rows[row.index()];
                        row.col(|ui| {
                            ui.label(if e.file.at > 0 { fmt_time(e.file.at * 1_000_000_000) } else { "?".into() });
                        });
                        row.col(|ui| {
                            ui.label(&e.label);
                        });
                        row.col(|ui| {
                            if e.bin == "trash" {
                                ui.label("trash");
                            } else {
                                ui.label(RichText::new("quarantine").color(AMBER)).on_hover_text("A damaged copy, replaced by a repaired one");
                            }
                        });
                        row.col(|ui| {
                            ui.add(egui::Label::new(&e.file.rel).truncate()).on_hover_text(e.file.abs.display().to_string());
                        });
                        row.col(|ui| {
                            ui.label(fmt_size(e.file.size));
                        });
                        row.col(|ui| {
                            if ui.small_button("📂").on_hover_text("Show in the file manager").clicked() {
                                reveal = e.file.abs.parent().map(|p| p.to_path_buf());
                            }
                        });
                    });
                });
            if let Some(dir) = reveal {
                open_path(&dir);
            }
            if cfg!(feature = "pro") {
                ui.label(RichText::new("To put an earlier version back into the pool, use 🕘 Version history.").small().weak());
            } else {
                ui.label(RichText::new("To put a file back, copy it from its folder (📂) into the pool.").small().weak());
            }
        });
        if let Some(c) = send {
            self.h.send(c);
        }
        if !open {
            self.bins = None;
        }
    }

    fn log_window(&mut self, ctx: &egui::Context) {
        let Some(v) = self.log_view.as_mut() else { return };
        let running = self.jobs.iter().any(|j| j.id == v.id && j.state == JobState::Running);
        let stale = match v.loaded {
            None => true,
            Some(t) => running && t.elapsed() > Duration::from_secs(1),
        };
        if stale {
            v.lines = read_tail(&v.path, 2 << 20);
            v.loaded = Some(Instant::now());
        }
        let mut open = true;
        let screen = ctx.screen_rect();
        egui::Window::new(format!("Job log — {}", v.title))
            .id(egui::Id::new("joblog"))
            .open(&mut open)
            .movable(true)
            .resizable([true, true])
            .collapsible(true)
            .constrain(true)
            .min_size([360.0, 180.0])
            .max_size(screen.size())
            .default_size([(screen.width() * 0.7).min(900.0), (screen.height() * 0.6).min(520.0)])
            .default_pos(screen.center() - egui::vec2((screen.width() * 0.35).min(450.0), (screen.height() * 0.3).min(260.0)))
            .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.small_button("Open file").clicked() {
                    open_path(&v.path);
                }
                if ui.small_button("⟳").clicked() {
                    v.loaded = None;
                }
                ui.add(egui::Label::new(RichText::new(v.path.display().to_string()).small().weak()).truncate()).on_hover_text(v.path.display().to_string());
            });
            ui.horizontal(|ui| {
                ui.label("Filter:");
                ui.add(egui::TextEdit::singleline(&mut v.filter).desired_width(220.0));
            });
            ui.separator();
            let f = v.filter.to_lowercase();
            let lines: Vec<&String> = if f.is_empty() { v.lines.iter().collect() } else { v.lines.iter().filter(|l| l.to_lowercase().contains(&f)).collect() };
            let h = ui.text_style_height(&egui::TextStyle::Monospace);
            egui::ScrollArea::both().stick_to_bottom(true).auto_shrink([false, false]).show_rows(ui, h, lines.len(), |ui, range| {
                for l in &lines[range] {
                    let c = if l.contains(" ERR ") {
                        RED
                    } else if l.contains(" WRN ") {
                        AMBER
                    } else if l.contains(" OK ") {
                        GREEN
                    } else {
                        ui.visuals().text_color()
                    };
                    ui.label(RichText::new(l.as_str()).monospace().color(c));
                }
            });
        });
        if !open {
            self.log_view = None;
        }
    }

    // ---- center: explorer -----------------------------------------------------

    fn explorer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(p) = self.pool().cloned() else {
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                ui.heading("BitScanRepair");
                ui.label("Protect folders against bit rot by keeping verified mirrors on two drives.");
                ui.add_space(12.0);
                ui.label("1. Click “New pool…” and choose the folder you want to protect.");
                ui.label("2. Click “Link a drive…” and choose a folder on your second drive.");
                ui.label("3. Use this window to add, copy and organise files: every change is mirrored and hash-checked.");
            });
            return;
        };

        if let Some(msg) = &p.paused {
            egui::Frame::new().fill(RED.gamma_multiply(0.15)).inner_margin(8.0).corner_radius(4.0).show(ui, |ui| {
                ui.label(RichText::new("⏸ Mirroring paused for safety").strong().color(RED));
                ui.label(msg);
                ui.horizontal(|ui| {
                    if ui.button("Apply the changes to all drives").clicked() {
                        self.h.send(Cmd::Sync { pool: p.id, force: true, at: String::new() });
                    }
                    ui.label(RichText::new("Replaced and deleted files go to the trash folder on each drive.").small().weak());
                });
            });
            ui.add_space(4.0);
        }
        for w in &p.warnings {
            ui.label(RichText::new(format!("⚠ {w}")).color(AMBER));
        }
        // Other pools found inside this one: nothing is done with them until the user decides.
        let mut nest_action: Option<Dialog> = None;
        for n in &p.nested {
            egui::Frame::new().fill(AMBER.gamma_multiply(0.15)).inner_margin(8.0).corner_radius(4.0).show(ui, |ui| {
                ui.label(RichText::new(format!("“{}” is the folder of another pool, “{}” (on {})", n.rel, n.name, n.drives)).strong());
                ui.label("It is not read, copied or changed by this pool until you decide:");
                ui.horizontal(|ui| {
                    if ui.button("Join it into this pool…").on_hover_text("It becomes a sub-pool; its hashes are reused, nothing is hashed again").clicked() {
                        nest_action = Some(Dialog::Join { rel: n.rel.clone(), name: n.name.clone() });
                    }
                    if ui.button("Leave it out").on_hover_text("Both pools stay separate; this pool never touches that folder").clicked() {
                        nest_action = Some(Dialog::LeaveOut { rel: n.rel.clone(), more: vec![] });
                    }
                });
            });
            ui.add_space(4.0);
        }
        if nest_action.is_some() {
            self.dialog = nest_action.unwrap();
        }
        if p.connected() > 0 && p.layout.added.is_empty() {
            egui::Frame::new().fill(AMBER.gamma_multiply(0.12)).inner_margin(8.0).corner_radius(4.0).show(ui, |ui| {
                ui.label(RichText::new("Nothing in this pool is protected yet.").strong());
                ui.label("Select folders below and click “🛡 Protect” above the list, or right-click a folder and choose “Protect this folder”.");
            });
            ui.add_space(4.0);
        }
        if p.connected() == 0 {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.heading("No drive of this pool is connected");
                ui.label("Plug in one of its drives; it is detected automatically.");
            });
            return;
        }

        // Toolbar
        let mut open_bins = false;
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.cwd.is_empty(), egui::Button::new("⬆")).on_hover_text("Up (Backspace)").clicked() {
                self.cwd = parent_rel(&self.cwd).to_string();
                self.selected.clear();
            }
            if ui.selectable_label(false, RichText::new(format!("🏠 {}", p.name)).strong()).clicked() {
                self.cwd.clear();
                self.selected.clear();
            }
            let parts: Vec<String> = if self.cwd.is_empty() { vec![] } else { self.cwd.split('/').map(String::from).collect() };
            for i in 0..parts.len() {
                ui.label("›");
                if ui.selectable_label(i + 1 == parts.len(), &parts[i]).clicked() {
                    self.cwd = parts[..=i].join("/");
                    self.selected.clear();
                }
            }
        });
        // Wraps onto a second line when the window is narrow or the UI large.
        ui.horizontal_wrapped(|ui| {
            {
                if ui.button("📁 New folder").clicked() {
                    self.dialog = Dialog::NewFolder { name: "New folder".into() };
                }
                if ui.button("📥 Add files…").clicked() {
                    if let Some(files) = rfd::FileDialog::new().set_title("Add files to the pool").pick_files() {
                        self.h.send(Cmd::Import { pool: p.id, srcs: files, dest: self.cwd.clone() });
                    }
                }
                if ui.button("📥 Add folders…").on_hover_text("Copy one or more folders into this folder of the pool (Ctrl/Shift to select several)").clicked() {
                    if let Some(dirs) = rfd::FileDialog::new().set_title("Add folders to the pool (Ctrl/Shift to select several)").pick_folders() {
                        self.h.send(Cmd::Import { pool: p.id, srcs: dirs, dest: self.cwd.clone() });
                    }
                }
                let can_paste = self.clip.as_ref().map(|c| c.0 == p.id).unwrap_or(false);
                if ui.add_enabled(can_paste, egui::Button::new("📋 Paste")).clicked() {
                    self.paste_internal(&p);
                }
                if ui.add_enabled(!self.selected.is_empty(), egui::Button::new("🗑 Delete")).clicked() {
                    self.dialog = Dialog::ConfirmDelete { rels: self.selected.iter().cloned().collect() };
                }
                ui.separator();
                if ui.button("♻ Trash & quarantine").on_hover_text("See deleted, replaced and damaged files kept on each drive").clicked() {
                    open_bins = true;
                }
            }
            ui.separator();
            ui.label(RichText::new("Drop files here to add them").small().weak());
        });
        self.selection_bar(ui, &p);
        ui.separator();

        if open_bins {
            self.open_bins(p.id, Some("trash"));
        }

        // Listing: the pool's items, then folders on the drive that are not protected.
        let (entries, rows_v) = self.folder_view(&p);
        let rows: &Vec<usize> = &rows_v;
        let total = p.members.len().max(1);
        let layout = p.layout.clone();
        let nested: Vec<String> = p.nested.iter().map(|n| n.rel.clone()).collect();
        let mut open_dir: Option<String> = None;
        let mut action: Option<(&'static str, String)> = None;
        let mods = ctx.input(|i| i.modifiers);
        let now = bsr::fsutil::now_secs();
        // One "Bit age" column per connected drive.
        let age_cols: Vec<(usize, String)> = p.members.iter().enumerate().filter(|(_, m)| m.connected).map(|(i, m)| (i, m.label.clone())).collect();

        if rows.is_empty() {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| ui.label(RichText::new("This folder is empty. Drop files here or use “Add files…”.").weak()));
        }
        // Many drives: one "Bit age" column (the oldest age), opened into one per drive on a click.
        let many_drives = age_cols.len() > AGE_COLS_MAX;
        let ages_open = !many_drives || self.settings.ages_open;
        let n_age = if ages_open { age_cols.len() } else { 1 };
        let mut toggle_ages = false;
        let (hh, rh) = (fonts::row_height(ui, 22.0), fonts::row_height(ui, 24.0));
        let avail = ui.available_height();
        // Start from the widths kept in the settings (dragged in an earlier session).
        let age_w = if ages_open { 105.0 } else { 150.0 };
        let defaults: Vec<f32> = [340.0, 90.0, 130.0].into_iter().chain(std::iter::repeat(age_w).take(n_age)).collect();
        let init = self.settings.explorer_cols.get(&n_age).filter(|w| w.len() == defaults.len()).cloned().unwrap_or_else(|| defaults.clone());
        let mins: Vec<f32> = [120.0, 50.0, 60.0].into_iter().chain(std::iter::repeat(50.0).take(n_age)).collect();
        // The widths drawn this frame, read from the header cells.
        let mut widths: Vec<f32> = Vec::new();
        let mut sizing = false;
        // Wider than the window (wide columns, many drives): scroll sideways.
        egui::ScrollArea::horizontal().id_salt("explorer-h").auto_shrink([false, false]).show(ui, |ui| {
            let mut note = |ui: &egui::Ui| {
                widths.push(ui.max_rect().width());
                sizing |= ui.is_sizing_pass();
            };
            let mut table = TableBuilder::new(ui)
                // Column widths are kept per number of columns (drives come and go).
                .id_salt(("explorer", n_age))
                .striped(true)
                .resizable(true)
                .sense(egui::Sense::click())
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
            for (w, min) in init.iter().zip(&mins) {
                table = table.column(Column::initial(w.max(*min)).at_least(*min).clip(true));
            }
            table
                .column(Column::remainder().at_least(150.0).clip(true))
                .min_scrolled_height(0.0)
                .max_scroll_height(avail)
                .header(hh, |mut h| {
                    h.col(|ui| {
                        note(ui);
                        ui.strong("Name");
                    });
                    h.col(|ui| {
                        note(ui);
                        ui.strong("Size");
                    });
                    h.col(|ui| {
                        note(ui);
                        ui.strong("Modified");
                    });
                    if !ages_open {
                        h.col(|ui| {
                            note(ui);
                            let r = ui.add(egui::Button::new(RichText::new(format!("▶ Bit age · {} drives", age_cols.len())).strong()).frame(false).truncate());
                            if r.on_hover_text("The oldest bit age of each item over all its drives.\nClick to show one column per drive.").clicked() {
                                toggle_ages = true;
                            }
                        });
                    }
                    for (k, (_, label)) in age_cols.iter().enumerate() {
                        if !ages_open {
                            break;
                        }
                        h.col(|ui| {
                            note(ui);
                            if many_drives && k == 0 {
                                if ui.add(egui::Button::new(RichText::new("◀").strong()).frame(false)).on_hover_text("Show one “Bit age” column for all drives").clicked() {
                                    toggle_ages = true;
                                }
                            }
                            ui.add(egui::Label::new(RichText::new(format!("Age · {label}")).strong()).truncate()).on_hover_text(format!(
                                "Bit age on drive “{label}”: how long ago each file was last written\nor bit refreshed there. For a folder: its oldest file there.\nHard disks: refresh every 1–3 years (♻ Refresh… next to the drive)."
                            ));
                        });
                    }
                    h.col(|ui| {
                        ui.strong("Protection");
                    });
                })
                .body(|body| {
                    body.rows(rh, rows.len(), |mut row| {
                        let ri = row.index();
                        let e: &EntrySnap = &entries[rows[ri]];
                        row.set_selected(self.selected.contains(&e.path));
                        let sub = layout.subpools.get(&e.path);
                        row.col(|ui| {
                            let icon = if !e.is_dir { "📄" } else if sub.is_some() { "📂" } else { "📁" };
                            let text = match sub {
                                Some(n) if n != &e.name => format!("{icon} {}   (sub-pool “{n}”)", e.name),
                                Some(_) => format!("{icon} {}   (sub-pool)", e.name),
                                None => format!("{icon} {}", e.name),
                            };
                            let t = if e.protected { RichText::new(text) } else { RichText::new(text).weak() };
                            ui.add(egui::Label::new(t).truncate().selectable(false));
                        });
                        row.col(|ui| {
                            if !e.is_dir {
                                ui.label(fmt_size(e.size));
                            } else if e.files > 0 {
                                let n = if e.files == 1 { "1 file".to_string() } else { format!("{} files", e.files) };
                                if e.protected {
                                    ui.label(fmt_size(e.size)).on_hover_text(format!("{n} in this folder and its subfolders"));
                                } else {
                                    ui.label(RichText::new(fmt_size(e.size)).weak()).on_hover_text(format!("Only the protected files inside: {n}"));
                                }
                            } else if e.protected {
                                ui.label(RichText::new("empty").weak()).on_hover_text("No files in this folder");
                            }
                        });
                        row.col(|ui| {
                            ui.label(fmt_time(e.mtime));
                        });
                        if ages_open {
                            for (i, label) in &age_cols {
                                row.col(|ui| {
                                    bit_age_cell(ui, e, now, *i, label);
                                });
                            }
                        } else {
                            row.col(|ui| {
                                bit_age_oldest_cell(ui, e, now, &age_cols);
                            });
                        }
                        row.col(|ui| {
                            if !e.protected {
                                if nested.iter().any(|n| n == &e.path) {
                                    ui.label(RichText::new("🔒 Other pool").color(AMBER)).on_hover_text("The folder of another pool: join it or leave it out (see above)");
                                } else if layout.excluded.contains(&e.path) {
                                    ui.label(RichText::new("🚫 Left out").weak()).on_hover_text("Left out of the pool: right-click to include it again");
                                } else if layout.added.keys().chain(layout.subpools.keys()).any(|a| bsr::fsutil::is_under(a, &e.path)) {
                                    ui.label(RichText::new("◔ Partly protected").weak()).on_hover_text("Not protected itself, but folders inside it are");
                                } else {
                                    ui.label(RichText::new("Not protected").weak()).on_hover_text("Select it and click 🛡 Protect, or right-click › Protect this folder");
                                }
                            } else if let Some(pr) = &e.problem {
                                ui.label(RichText::new("⚠ Damaged").color(RED)).on_hover_text(pr);
                            } else if e.copies >= total && total >= 2 {
                                ui.label(RichText::new(format!("✔ Secured ×{}", e.copies)).color(GREEN)).on_hover_text("Identical, hash-verified copies on every drive");
                            } else if e.copies >= 1 {
                                ui.label(RichText::new(format!("◑ {} of {total} copies", e.copies)).color(AMBER))
                                    .on_hover_text("Not on every drive yet (a drive is not connected, or there is only one drive)");
                            } else {
                                ui.label(RichText::new("⏳ Pending").color(AMBER));
                            }
                        });
                        let resp = row.response();
                        if resp.clicked() {
                            if mods.command {
                                if !self.selected.remove(&e.path) {
                                    self.selected.insert(e.path.clone());
                                }
                                self.anchor = Some(ri);
                            } else if mods.shift && self.anchor.is_some() {
                                let a = self.anchor.unwrap();
                                let (lo, hi) = if a < ri { (a, ri) } else { (ri, a) };
                                self.selected = (lo..=hi).map(|k| entries[rows[k]].path.clone()).collect();
                            } else {
                                self.selected = [e.path.clone()].into();
                                self.anchor = Some(ri);
                            }
                        }
                        if resp.double_clicked() {
                            if e.is_dir {
                                open_dir = Some(e.path.clone());
                            } else {
                                action = Some(("open", e.path.clone()));
                            }
                        }
                        resp.context_menu(|ui| {
                            if !self.selected.contains(&e.path) {
                                self.selected = [e.path.clone()].into();
                            }
                            if ui.button("Open").clicked() {
                                action = Some(if e.is_dir { ("enter", e.path.clone()) } else { ("open", e.path.clone()) });
                                ui.close_menu();
                            }
                            if ui.button("Show in file manager").clicked() {
                                action = Some(("reveal", e.path.clone()));
                                ui.close_menu();
                            }
                            if e.is_dir {
                                ui.separator();
                                // With several folders selected, the action is for all that fit.
                                let many = self.selected.len() > 1 && self.selected.contains(&e.path);
                                let n = |what: &str| if many { self.also_selected(&p, &e.path, what).len() } else { 1 };
                                let label = |what: &str, one: &str, several: &str| {
                                    let k = n(what);
                                    if k > 1 { several.replace("{n}", &k.to_string()) } else { one.to_string() }
                                };
                                let is_nested = nested.iter().any(|n| n == &e.path);
                                let is_top = layout.added.contains_key(&e.path) && layout.tops().contains(&e.path);
                                if is_nested {
                                    if ui.button("Join this pool into this one…").clicked() {
                                        action = Some(("join", e.path.clone()));
                                        ui.close_menu();
                                    }
                                    if ui.button(label("leaveout", "Leave it out…", "Leave {n} folders out…")).clicked() {
                                        action = Some(("leaveout", e.path.clone()));
                                        ui.close_menu();
                                    }
                                } else if layout.excluded.contains(&e.path) {
                                    if ui.button(label("include", "Include it again", "Include {n} folders again")).clicked() {
                                        action = Some(("include", e.path.clone()));
                                        ui.close_menu();
                                    }
                                } else if !e.protected {
                                    if ui.button(label("protect", "🛡 Protect this folder", "🛡 Protect {n} folders")).on_hover_text("Hash it and mirror it to every drive").clicked() {
                                        action = Some(("protect", e.path.clone()));
                                        ui.close_menu();
                                    }
                                } else if is_top {
                                    if ui.button(label("unprotect", "Stop protecting…", "Stop protecting {n} folders…")).on_hover_text("Its files stay; they are no longer checked or mirrored").clicked() {
                                        action = Some(("unprotect", e.path.clone()));
                                        ui.close_menu();
                                    }
                                } else if ui.button(label("leaveout", "Leave out of the pool…", "Leave {n} folders out of the pool…")).on_hover_text("Its files stay; they are no longer checked or mirrored").clicked() {
                                    action = Some(("leaveout", e.path.clone()));
                                    ui.close_menu();
                                }
                                if !is_nested && !layout.excluded.contains(&e.path) {
                                    if layout.subpools.contains_key(&e.path) {
                                        if ui.button("Rename sub-pool…").clicked() {
                                            action = Some(("subpool", e.path.clone()));
                                            ui.close_menu();
                                        }
                                        if ui.button("Remove sub-pool…").clicked() {
                                            action = Some(("nosubpool", e.path.clone()));
                                            ui.close_menu();
                                        }
                                    } else if ui.button("📂 Make sub-pool…").on_hover_text("A named place in the pool that jobs can focus on").clicked() {
                                        action = Some(("subpool", e.path.clone()));
                                        ui.close_menu();
                                    }
                                }
                            }
                            if !e.protected && e.files == 0 {
                                return;
                            }
                            ui.separator();
                            let k = self.refreshable(&entries).len();
                            let what = if k > 1 { format!("♻ Bit refresh {k} items…") } else { "♻ Bit refresh…".to_string() };
                            if ui.button(what).on_hover_text("Rewrite these files on one drive, one file at a time, to renew the stored bits").clicked() {
                                action = Some(("refresh", e.path.clone()));
                                ui.close_menu();
                            }
                            if !e.protected {
                                return;
                            }
                            ui.separator();
                            if ui.button("Copy   Ctrl+C").clicked() {
                                action = Some(("copy", String::new()));
                                ui.close_menu();
                            }
                            if ui.button("Cut    Ctrl+X").clicked() {
                                action = Some(("cut", String::new()));
                                ui.close_menu();
                            }
                            if ui.button("Rename   F2").clicked() {
                                action = Some(("rename", e.path.clone()));
                                ui.close_menu();
                            }
                            if ui.button("Delete   Del").clicked() {
                                action = Some(("delete", String::new()));
                                ui.close_menu();
                            }
                        });
                    });
                });
        });

        if toggle_ages {
            self.settings.ages_open = !self.settings.ages_open;
            self.settings.save();
        }
        self.keep_col_widths(ctx, n_age, widths, sizing, &init);
        if let Some(d) = open_dir {
            self.cwd = d;
            self.selected.clear();
        }
        if let Some((what, path)) = action {
            self.do_action(&p, what, path);
        }
        self.keyboard(ctx, &p);
    }

    /// The folders a protection action applies to: the clicked one, and the
    /// other selected folders the same action fits (when it is selected too).
    fn also_selected(&self, p: &PoolSnap, path: &str, what: &str) -> Vec<String> {
        let mut out = vec![path.to_string()];
        if !self.selected.contains(path) || self.selected.len() < 2 {
            return out;
        }
        out.extend(self.selected_fitting(p, what).into_iter().filter(|r| r != path));
        out
    }

    /// The selected folders a protection action fits.
    fn selected_fitting(&self, p: &PoolSnap, what: &str) -> Vec<String> {
        let l = &p.layout;
        let nested = |r: &str| p.nested.iter().any(|n| n.rel == r);
        let is_dir = |r: &str| self.view.as_ref().map(|(_, e, _)| e.iter().any(|x| x.path == r && x.is_dir)).unwrap_or(false);
        let top = |r: &str| l.added.contains_key(r) && l.tops().iter().any(|t| t == r);
        self.selected
            .iter()
            .filter(|r| is_dir(r))
            .filter(|r| match what {
                "protect" => !nested(r) && !l.covered(r) && !l.excluded.contains(r.as_str()),
                "include" => l.excluded.contains(r.as_str()),
                "unprotect" => top(r),
                "leaveout" => nested(r) || (l.covered(r) && !top(r)),
                "join" => nested(r),
                "subpool" => !nested(r) && !l.excluded.contains(r.as_str()),
                _ => false,
            })
            .cloned()
            .collect()
    }

    /// Toolbar row: protection actions for the selected folders.
    fn selection_bar(&mut self, ui: &mut egui::Ui, p: &PoolSnap) {
        let mut act: Option<(&'static str, String)> = None;
        ui.horizontal_wrapped(|ui| {
            let n = self.selected.len();
            if n == 0 {
                ui.label(RichText::new("Select files or folders (Ctrl/Shift for several, Ctrl+A for all) to protect them, bit refresh them, stop protecting them or leave them out.").small().weak());
                return;
            }
            ui.label(RichText::new(if n == 1 { "1 selected:".to_string() } else { format!("{n} selected:") }).small());
            let count = |k: usize| if k > 1 { format!(" ({k})") } else { String::new() };
            let mut button = |ui: &mut egui::Ui, what: &'static str, label: &str, tip: &str| {
                let fit = self.selected_fitting(p, what);
                if let Some(first) = fit.first() {
                    if ui.button(format!("{label}{}", count(fit.len()))).on_hover_text(tip).clicked() {
                        act = Some((what, first.clone()));
                    }
                }
            };
            button(ui, "protect", "🛡 Protect", "Hash these folders and mirror them to every drive");
            button(ui, "include", "Include again", "Take these folders into the pool again");
            button(ui, "unprotect", "Stop protecting…", "Their files stay; they are no longer checked or mirrored");
            button(ui, "leaveout", "Leave out…", "Their files stay; they are no longer checked or mirrored");
            if n == 1 {
                button(ui, "join", "Join this pool into this one…", "It becomes a sub-pool; its hashes are reused");
                let one = self.selected.iter().next().cloned().unwrap_or_default();
                if p.layout.subpools.contains_key(&one) {
                    button(ui, "subpool", "Rename sub-pool…", "Change the sub-pool's name");
                    if ui.button("Remove sub-pool…").clicked() {
                        act = Some(("nosubpool", one));
                    }
                } else {
                    button(ui, "subpool", "📂 Make sub-pool…", "A named place in the pool that jobs can focus on");
                }
            }
            if let Some(e) = self.view.as_ref().map(|(_, e, _)| e.clone()) {
                let k = self.refreshable(&e).len();
                if k > 0 && ui.button(format!("♻ Bit refresh…{}", count(k))).on_hover_text("Rewrite these files on one drive, one file at a time, to renew the stored bits").clicked() {
                    act = Some(("refresh", String::new()));
                }
            }
        });
        if let Some((what, path)) = act {
            self.do_action(p, what, path);
        }
    }

    /// The selected items a bit refresh can take: secured files (a good copy
    /// on two connected drives), and folders that hold protected files (their
    /// files that are not secured are left out by the refresh itself).
    fn refreshable(&self, view: &[EntrySnap]) -> Vec<String> {
        if self.pool().map(|p| p.connected() < 2).unwrap_or(true) {
            return Vec::new();
        }
        view.iter().filter(|e| self.selected.contains(&e.path) && ((!e.is_dir && e.protected && e.copies >= 2 && e.problem.is_none()) || (e.is_dir && e.files > 0))).map(|e| e.path.clone()).collect()
    }

    fn do_action(&mut self, p: &PoolSnap, what: &str, path: String) {
        let root = p.first_root();
        match what {
            "open" => {
                if let Some(r) = root {
                    open_path(&rel_to_abs(&r, &path));
                }
            }
            "enter" => {
                self.cwd = path;
                self.selected.clear();
            }
            "reveal" => {
                if let Some(r) = root {
                    open_path(&rel_to_abs(&r, parent_rel(&path)));
                }
            }
            "copy" | "cut" => {
                self.clip = Some((p.id, self.selected.iter().cloned().collect(), what == "cut"));
            }
            "rename" => {
                self.dialog = Dialog::Rename { name: name_of(&path).to_string(), from: path };
            }
            "delete" => {
                self.dialog = Dialog::ConfirmDelete { rels: self.selected.iter().cloned().collect() };
            }
            "protect" => {
                for rel in self.also_selected(p, &path, what) {
                    self.h.send(Cmd::Protect { pool: p.id, rel });
                }
            }
            "unprotect" => {
                let more = self.also_selected(p, &path, what).into_iter().filter(|r| *r != path).collect();
                self.dialog = Dialog::Unprotect { rel: path, typed: String::new(), more };
            }
            "leaveout" => {
                let more = self.also_selected(p, &path, what).into_iter().filter(|r| *r != path).collect();
                self.dialog = Dialog::LeaveOut { rel: path, more };
            }
            "include" => {
                for rel in self.also_selected(p, &path, what) {
                    self.h.send(Cmd::IncludeAgain { pool: p.id, rel });
                }
            }
            "join" => {
                let name = p.nested.iter().find(|n| n.rel == path).map(|n| n.name.clone()).unwrap_or_else(|| name_of(&path).to_string());
                self.dialog = Dialog::Join { rel: path, name };
            }
            "subpool" => self.subpool_dialog(&p, path),
            "refresh" => {
                let paths = self.view.as_ref().map(|(_, e, _)| self.refreshable(e)).unwrap_or_default();
                let items = if paths.is_empty() && !path.is_empty() { vec![path] } else { paths };
                let disk = p.members.iter().find(|m| m.connected).and_then(|m| m.disk.clone());
                // Chosen by hand: refresh them all, however recently.
                self.dialog = Dialog::Refresh { disk, pool: Some(p.id), node: self.node.clone(), items, items_pool: p.id, use_items: true, all: true, days: 365 };
            }
            "nosubpool" => {
                let name = p.layout.subpools.get(&path).cloned().unwrap_or_default();
                self.dialog = Dialog::RemoveSubpool { rel: path, name };
            }
            _ => {}
        }
    }

    /// The rows of the current folder: the pool's items, then folders on the
    /// drive that are not protected. Rebuilt only when something changed.
    fn folder_view(&mut self, p: &PoolSnap) -> (Arc<Vec<EntrySnap>>, Arc<Vec<usize>>) {
        let disk = self.disk_dirs(p);
        let key = (Arc::as_ptr(&p.entries) as usize, self.cwd.clone(), disk.clone());
        if let Some((k, e, r)) = &self.view {
            if *k == key {
                return (e.clone(), r.clone());
            }
        }
        let mut view: Vec<EntrySnap> = p.index.get(&self.cwd).map(|v| v.iter().map(|&i| p.entries[i].clone()).collect()).unwrap_or_default();
        for d in disk {
            let path = join_rel(&self.cwd, &d);
            if !view.iter().any(|e| e.path == path) {
                view.push(EntrySnap { protected: false, name: d, parent: self.cwd.clone(), path, is_dir: true, size: 0, files: 0, ages: Box::default(), mtime: 0, copies: 0, problem: None });
            }
        }
        view.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
        let rows: Vec<usize> = (0..view.len()).collect();
        let out = (Arc::new(view), Arc::new(rows));
        self.view = Some((key, out.0.clone(), out.1.clone()));
        out
    }

    /// Folders on the first connected drive in the current folder (refreshed
    /// every few seconds), to offer the ones not protected yet.
    fn disk_dirs(&mut self, p: &PoolSnap) -> Vec<String> {
        let fresh = self.disk.as_ref().map(|d| d.pool == p.id && d.dir == self.cwd && d.at.elapsed() < Duration::from_secs(5)).unwrap_or(false);
        if !fresh {
            let mut dirs = Vec::new();
            if let Some(root) = p.first_root() {
                if let Ok(rd) = std::fs::read_dir(rel_to_abs(&root, &self.cwd)) {
                    for e in rd.flatten().take(5000) {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let rel = join_rel(&self.cwd, &name);
                        if name.starts_with('.') || name.starts_with('$') || bsr::fsutil::is_ignored(&rel) || !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                            continue;
                        }
                        dirs.push(name);
                    }
                }
            }
            self.disk = Some(DiskList { pool: p.id, dir: self.cwd.clone(), at: Instant::now(), dirs });
        }
        self.disk.as_ref().map(|d| d.dirs.clone()).unwrap_or_default()
    }

    fn paste_internal(&mut self, p: &PoolSnap) {
        let Some((pid, rels, cut)) = self.clip.clone() else { return };
        if pid != p.id {
            return;
        }
        if cut {
            let pairs: Vec<(String, String)> = rels
                .iter()
                .filter(|r| parent_rel(r) != self.cwd)
                .map(|r| (r.clone(), join_rel(&self.cwd, name_of(r))))
                .collect();
            self.h.send(Cmd::Move { pool: p.id, pairs });
            self.clip = None;
        } else {
            self.h.send(Cmd::Copy { pool: p.id, rels, dest: self.cwd.clone() });
        }
    }

    fn keyboard(&mut self, ctx: &egui::Context, p: &PoolSnap) {
        if !matches!(self.dialog, Dialog::None) || ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::A)) {
            if let Some((_, e, r)) = &self.view {
                self.selected = r.iter().map(|&k| e[k].path.clone()).collect();
            }
        }
        let (copy, cut, paste_text, paste_key, del, f2, back) = ctx.input(|i| {
            let mut paste_text = None;
            let mut copy = false;
            let mut cut = false;
            for e in &i.events {
                match e {
                    egui::Event::Copy => copy = true,
                    egui::Event::Cut => cut = true,
                    egui::Event::Paste(t) => paste_text = Some(t.clone()),
                    _ => {}
                }
            }
            (
                copy,
                cut,
                paste_text,
                i.modifiers.command && i.key_pressed(egui::Key::V),
                i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::F2),
                i.key_pressed(egui::Key::Backspace),
            )
        });
        if (copy || cut) && !self.selected.is_empty() {
            self.clip = Some((p.id, self.selected.iter().cloned().collect(), cut));
            self.log(Level::Info, format!("{} {} item(s) — paste with Ctrl+V", if cut { "Cut" } else { "Copied" }, self.selected.len()));
        }
        if let Some(t) = paste_text.as_deref() {
            let files = pasted_paths(t);
            if !files.is_empty() {
                self.h.send(Cmd::Import { pool: p.id, srcs: files, dest: self.cwd.clone() });
                return;
            }
        }
        if paste_text.is_some() || paste_key {
            self.paste_internal(p);
        }
        if del && !self.selected.is_empty() {
            self.dialog = Dialog::ConfirmDelete { rels: self.selected.iter().cloned().collect() };
        }
        if f2 && self.selected.len() == 1 {
            let from = self.selected.iter().next().unwrap().clone();
            self.dialog = Dialog::Rename { name: name_of(&from).to_string(), from };
        }
        if back && !self.cwd.is_empty() {
            self.cwd = parent_rel(&self.cwd).to_string();
            self.selected.clear();
        }
    }

    // ---- dialogs ---------------------------------------------------------------

    fn dialogs(&mut self, ctx: &egui::Context) {
        let pool = self.pool().cloned();
        let mut close = false;
        let mut send: Option<Cmd> = None;
        let mut extra: Vec<Cmd> = Vec::new();
        let win = |title: &str| egui::Window::new(title.to_string()).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]);
        match &mut self.dialog {
            Dialog::None => {}
            Dialog::NewPool { root, name, label, whole, inside } => {
                win("New pool").show(ctx, |ui| {
                    ui.label(format!("Folder: {}", root.display()));
                    if let Some(outer) = inside {
                        ui.label(RichText::new(format!("This folder is inside pool “{outer}”.")).strong().color(AMBER));
                        ui.label("It becomes a sub-pool there: one pool keeps the files, so nothing is\nsynced or checked twice, and jobs can still focus on this folder.");
                    }
                    egui::Grid::new("np").num_columns(2).show(ui, |ui| {
                        ui.label(if inside.is_some() { "Sub-pool name" } else { "Pool name" });
                        ui.text_edit_singleline(name);
                        ui.end_row();
                        if inside.is_none() {
                            ui.label("Name of this drive");
                            ui.text_edit_singleline(label);
                            ui.end_row();
                        }
                    });
                    ui.add_space(4.0);
                    ui.radio_value(whole, true, "Protect everything in this folder");
                    ui.radio_value(whole, false, "Only folders I choose (add them one by one later)");
                    ui.label(
                        RichText::new(if *whole {
                            "Every file is hashed and marked as secured. Nothing is moved or changed."
                        } else {
                            "Nothing is hashed yet: select folders in the file browser and click “🛡 Protect” when you like."
                        })
                        .small()
                        .weak(),
                    );
                    ui.label(RichText::new("Pools already inside this folder are left alone until you join them into it.").small().weak());
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        let what = if inside.is_some() { "Create sub-pool" } else { "Create pool" };
                        if ui.button(what).clicked() && !name.trim().is_empty() {
                            send = Some(Cmd::CreatePool { root: root.clone(), name: name.trim().into(), label: label.trim().into(), whole: *whole });
                            close = true;
                        }
                    });
                });
            }
            Dialog::Unprotect { rel, typed, more } => {
                let shown = if !more.is_empty() {
                    format!("{} folders", more.len() + 1)
                } else if rel.is_empty() {
                    pool.as_ref().map(|p| p.name.clone()).unwrap_or_default()
                } else {
                    name_of(rel).to_string()
                };
                win("Stop protecting").show(ctx, |ui| {
                    let what = if !more.is_empty() {
                        let all: Vec<String> = std::iter::once(rel.clone()).chain(more.iter().cloned()).map(|r| format!("“{r}”")).collect();
                        format!("these {} folders: {}", all.len(), all.join(", "))
                    } else if rel.is_empty() {
                        "everything in the pool folder".to_string()
                    } else {
                        format!("“{rel}”")
                    };
                    ui.label(RichText::new(format!("Stop protecting {what}?")).strong());
                    ui.label("Its files stay on every drive, untouched, but they are no longer\nhash-checked, repaired or mirrored. Protecting it again later\nhashes it again and keeps both versions of anything that differs.");
                    ui.add_space(6.0);
                    let ok = typed_confirm(ui, typed, &shown);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.add_enabled(ok, egui::Button::new(RichText::new("Stop protecting").color(RED))).clicked() {
                            if let Some(p) = &pool {
                                for r in more.iter() {
                                    extra.push(Cmd::Unprotect { pool: p.id, rel: r.clone() });
                                }
                                send = Some(Cmd::Unprotect { pool: p.id, rel: rel.clone() });
                            }
                            close = true;
                        }
                    });
                });
            }
            Dialog::RenamePool { name } => {
                win("Rename pool").show(ctx, |ui| {
                    ui.label("The new name is written to every connected drive; a drive that is\nnot connected now gets it when it is next connected with one that has it.");
                    let r = ui.text_edit_singleline(name);
                    let ok = !name.trim().is_empty() && pool.as_ref().map(|p| p.name != name.trim()).unwrap_or(false);
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.add_enabled(ok, egui::Button::new("Rename")).clicked() || (ok && enter) {
                            if let Some(p) = &pool {
                                send = Some(Cmd::RenamePool { pool: p.id, name: name.trim().to_string() });
                            }
                            close = true;
                        }
                    });
                });
            }
            Dialog::RenameDrive { member, label, old } => {
                win("Rename drive").show(ctx, |ui| {
                    ui.label(format!("New name for drive “{old}” in this pool:"));
                    let r = ui.text_edit_singleline(label);
                    let taken = pool.as_ref().map(|p| p.members.iter().any(|m| m.id != *member && m.label.to_lowercase() == label.trim().to_lowercase())).unwrap_or(false);
                    if taken {
                        ui.label(RichText::new("Another drive of this pool already has this name.").color(AMBER));
                    }
                    ui.label(RichText::new("Names are per pool: the same disk can have another name in another pool.").small().weak());
                    let ok = !label.trim().is_empty() && label.trim() != old.as_str() && !taken;
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.add_enabled(ok, egui::Button::new("Rename")).clicked() || (ok && enter) {
                            if let Some(p) = &pool {
                                send = Some(Cmd::RenameDrive { pool: p.id, member: *member, label: label.trim().to_string() });
                            }
                            close = true;
                        }
                    });
                });
            }
            Dialog::LeaveOut { rel, more } => {
                win("Leave out").show(ctx, |ui| {
                    let what = if more.is_empty() {
                        format!("“{rel}”")
                    } else {
                        std::iter::once(rel.clone()).chain(more.iter().cloned()).map(|r| format!("“{r}”")).collect::<Vec<_>>().join(", ")
                    };
                    ui.label(RichText::new(format!("Leave {what} out of the pool?")).strong());
                    ui.label("Its files stay on every drive, untouched, but they are no longer\nhash-checked, repaired or mirrored. You can include it again later.");
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.button(RichText::new("Leave out").color(RED)).clicked() {
                            if let Some(p) = &pool {
                                for r in more.iter() {
                                    extra.push(Cmd::LeaveOut { pool: p.id, rel: r.clone() });
                                }
                                send = Some(Cmd::LeaveOut { pool: p.id, rel: rel.clone() });
                            }
                            close = true;
                        }
                    });
                });
            }
            Dialog::Subpool { rel, name } => {
                win("Sub-pool").show(ctx, |ui| {
                    ui.label(format!("Folder: {rel}"));
                    ui.label("A sub-pool is a place in the pool that jobs can focus on.\nIts files are still kept by this pool (nothing is synced twice).");
                    ui.horizontal(|ui| {
                        ui.label("Name");
                        ui.text_edit_singleline(name);
                    });
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.button("Save").clicked() && !name.trim().is_empty() {
                            if let Some(p) = &pool {
                                send = Some(Cmd::Subpool { pool: p.id, rel: rel.clone(), name: Some(name.trim().into()) });
                            }
                            close = true;
                        }
                    });
                });
            }
            Dialog::RemoveSubpool { rel, name } => {
                win("Remove sub-pool").show(ctx, |ui| {
                    ui.label(RichText::new(format!("Remove the sub-pool “{name}”?")).strong());
                    ui.label(format!("The folder “{rel}” stays as it is, and what it protects stays\nprotected by the pool above it. Only the name in the tree goes."));
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.button("Remove sub-pool").clicked() {
                            if let Some(p) = &pool {
                                send = Some(Cmd::Subpool { pool: p.id, rel: rel.clone(), name: None });
                            }
                            close = true;
                        }
                    });
                });
            }
            Dialog::Join { rel, name } => {
                win("Join pool").show(ctx, |ui| {
                    ui.label(RichText::new(format!("Join pool “{name}” into this pool?")).strong());
                    ui.label(format!(
                        "“{rel}” becomes a sub-pool. Its records and hashes are taken over\n(nothing is hashed again), its trash and quarantine move into this\npool's. Its copy on another drive of this pool is joined too, also\nlater when that drive is connected. A copy anywhere else is no longer\nkept in sync. No file is changed or deleted."
                    ));
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.button("Join").clicked() {
                            if let Some(p) = &pool {
                                send = Some(Cmd::Join { pool: p.id, rel: rel.clone() });
                            }
                            close = true;
                        }
                    });
                });
            }
            Dialog::Link { root, label } => {
                win("Link a drive").show(ctx, |ui| {
                    ui.label(format!("Folder: {}", root.display()));
                    ui.label("It becomes a mirror of this pool. Files already there are kept:\nidentical ones are adopted, different ones are kept as “conflict” copies,\nmissing ones are copied and verified.");
                    ui.horizontal(|ui| {
                        ui.label("Name of this drive");
                        ui.text_edit_singleline(label);
                    });
                    ui.horizontal(|ui| {
                        if ui.button("Link drive").clicked() {
                            if let Some(p) = &pool {
                                send = Some(Cmd::Link { pool: p.id, root: root.clone(), label: label.trim().into() });
                            }
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            }
            Dialog::NewFolder { name } => {
                win("New folder").show(ctx, |ui| {
                    let r = ui.text_edit_singleline(name);
                    r.request_focus();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        if (ui.button("Create").clicked() || enter) && !name.trim().is_empty() {
                            if let Some(p) = &pool {
                                send = Some(Cmd::Mkdir { pool: p.id, dir: self.cwd.clone(), name: name.trim().into() });
                            }
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            }
            Dialog::Rename { from, name } => {
                win("Rename").show(ctx, |ui| {
                    let r = ui.text_edit_singleline(name);
                    r.request_focus();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        if (ui.button("Rename").clicked() || enter) && !name.trim().is_empty() {
                            if let Some(p) = &pool {
                                let to = join_rel(parent_rel(from), name.trim());
                                send = Some(Cmd::Move { pool: p.id, pairs: vec![(from.clone(), to)] });
                            }
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            }
            Dialog::ConfirmDelete { rels } => {
                win("Delete").show(ctx, |ui| {
                    let what = if rels.len() == 1 { format!("“{}”", name_of(&rels[0])) } else { format!("{} items", rels.len()) };
                    ui.label(format!("Delete {what} from every drive of the pool?"));
                    ui.label(RichText::new("They are kept in .bitscanrepair/trash on each drive until you empty the trash.").small().weak());
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("Delete").color(RED)).clicked() {
                            if let Some(p) = &pool {
                                send = Some(Cmd::Delete { pool: p.id, rels: rels.clone() });
                            }
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            }
            Dialog::Refresh { disk, pool: which, node, items, items_pool, use_items, all, days } => {
                let pools = &self.pools;
                // The disks that hold a connected drive of a pool: (mount point, drive names, space).
                let mut disks: Vec<(PathBuf, Vec<String>, Option<(u64, u64)>)> = Vec::new();
                for m in pools.iter().flat_map(|p| p.members.iter()).filter(|m| m.connected) {
                    let Some(d) = &m.disk else { continue };
                    match disks.iter_mut().find(|x| &x.0 == d) {
                        Some(x) if !x.1.contains(&m.label) => x.1.push(m.label.clone()),
                        Some(_) => {}
                        None => disks.push((d.clone(), vec![m.label.clone()], m.space)),
                    }
                }
                if disk.as_ref().map(|d| !disks.iter().any(|x| &x.0 == d)).unwrap_or(true) {
                    *disk = disks.first().map(|x| x.0.clone());
                }
                // The pools' drives on that disk.
                let here: Vec<(&PoolSnap, &MemberSnap)> = pools.iter().flat_map(|p| p.members.iter().filter(|m| m.connected && m.disk.is_some() && m.disk == *disk).map(move |m| (p, m))).collect();
                let mut pids: Vec<Uuid> = Vec::new();
                for (p, _) in &here {
                    if !pids.contains(&p.id) {
                        pids.push(p.id);
                    }
                }
                if pids.len() == 1 || which.map(|w| !pids.contains(&w)).unwrap_or(false) {
                    *which = pids.first().copied();
                }
                let chosen = which.and_then(|id| pools.iter().find(|p| p.id == id));
                let items_ok = *use_items && !items.is_empty() && chosen.map(|p| p.id == *items_pool).unwrap_or(false);
                let pool_name = |id: Uuid| pools.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_default();
                let disk_name = |d: &(PathBuf, Vec<String>, Option<(u64, u64)>)| format!("{}   ({})", d.1.join(" / "), d.0.display());
                let all_pools = format!("All {} pools on this drive", pids.len());
                let items_name = match items.as_slice() {
                    [one] => format!("“{}”", name_of(one)),
                    many => format!("The {} selected items", many.len()),
                };
                win("Bit refresh").show(ctx, |ui| {
                    ui.set_max_width(480.0);
                    ui.label("Rewrites the files of ONE drive so the bits are stored fresh. The other drives stay untouched as the reference. Only secured files are rewritten: hashed, with a good copy on another connected drive. Each file is checked against its hash first; a rotten one is written back from the good copy instead. After writing, it is read back from the disk and checked again.");
                    ui.label(RichText::new("Recommended for hard disks every 1–3 years. For SSDs a hash check is usually enough.").small().weak());
                    ui.add_space(4.0);
                    egui::Grid::new("refresh-what").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                        ui.label("Drive:");
                        let cur = disks.iter().find(|x| Some(&x.0) == disk.as_ref()).map(disk_name).unwrap_or_else(|| "no drive connected".to_string());
                        egui::ComboBox::from_id_salt("refresh-disk").selected_text(cur).width(330.0).show_ui(ui, |ui| {
                            for d in &disks {
                                let r = ui.selectable_label(Some(&d.0) == disk.as_ref(), disk_name(d));
                                let r = match d.2 {
                                    Some((free, total)) => r.on_hover_text(format!("{} free of {}", fmt_size(free), fmt_size(total))),
                                    None => r,
                                };
                                if r.clicked() {
                                    *disk = Some(d.0.clone());
                                }
                            }
                        });
                        ui.end_row();
                        ui.label("Pool:");
                        let cur = match which {
                            Some(id) => pool_name(*id),
                            None => all_pools.clone(),
                        };
                        egui::ComboBox::from_id_salt("refresh-pool").selected_text(cur).width(330.0).show_ui(ui, |ui| {
                            if pids.len() > 1 && ui.selectable_label(which.is_none(), &all_pools).clicked() {
                                *which = None;
                            }
                            for id in &pids {
                                if ui.selectable_label(*which == Some(*id), pool_name(*id)).clicked() {
                                    *which = Some(*id);
                                }
                            }
                        });
                        ui.end_row();
                        if let Some(p) = chosen {
                            ui.label("Folder:");
                            let sub = |rel: &str| p.layout.subpools.get(rel).map(|n| format!("📂 {n}   ({rel})")).unwrap_or_else(|| rel.to_string());
                            let cur = if items_ok {
                                items_name.clone()
                            } else if node.is_empty() {
                                "The whole pool".to_string()
                            } else {
                                sub(node)
                            };
                            let r = egui::ComboBox::from_id_salt("refresh-folder").selected_text(cur).width(330.0).show_ui(ui, |ui| {
                                if !items.is_empty() && p.id == *items_pool && ui.selectable_label(items_ok, &items_name).clicked() {
                                    *use_items = true;
                                }
                                if ui.selectable_label(!items_ok && node.is_empty(), "The whole pool").clicked() {
                                    (*use_items, *node) = (false, String::new());
                                }
                                for rel in p.layout.subpools.keys() {
                                    if ui.selectable_label(!items_ok && node == rel, sub(rel)).clicked() {
                                        (*use_items, *node) = (false, rel.clone());
                                    }
                                }
                            });
                            if items_ok && items.len() > 1 {
                                r.response.on_hover_text(items.join("\n"));
                            }
                            ui.end_row();
                        }
                    });
                    if let Some((free, total)) = disks.iter().find(|x| Some(&x.0) == disk.as_ref()).and_then(|x| x.2) {
                        let keep = bsr::fsutil::refresh_reserve(total);
                        let low = free < keep.saturating_mul(2);
                        let text = format!(
                            "One file at a time: each is written once more next to itself, checked, then swapped in, so only that file's size is needed. {} always stays free; files too big for the space left are skipped and listed in the log. Free now: {} of {}.",
                            fmt_size(keep),
                            fmt_size(free),
                            fmt_size(total)
                        );
                        ui.label(if low { RichText::new(text).small().color(AMBER) } else { RichText::new(text).small().weak() });
                    }
                    for (p, m) in here.iter().filter(|(p, _)| which.map(|w| w == p.id).unwrap_or(true)) {
                        if p.connected() < 2 {
                            ui.label(
                                RichText::new(format!("{} › {}: only this drive of the pool is connected. Connect a second one: a file found rotten is written back from its good copy there.", p.name, m.label))
                                    .small()
                                    .color(AMBER),
                            );
                        } else if let Some(a) = &m.refresh {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("{} › {}:", p.name, m.label)).small());
                                refresh_age_line(ui, a);
                            });
                        }
                    }
                    ui.radio_value(all, false, "Only files not refreshed recently");
                    ui.add_enabled_ui(!*all, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("   older than");
                            ui.add(egui::DragValue::new(days).range(1..=3650));
                            ui.label("days");
                        });
                    });
                    ui.radio_value(all, true, "All files");
                    ui.horizontal(|ui| {
                        // Only pools with a second drive connected to repair from.
                        let targets: Vec<(Uuid, Uuid)> = here.iter().filter(|(p, _)| which.map(|w| w == p.id).unwrap_or(true) && p.connected() >= 2).map(|(p, m)| (p.id, m.id)).collect();
                        if ui.add_enabled(!targets.is_empty(), egui::Button::new("Start refresh")).clicked() {
                            for (pool, member) in targets {
                                let (at, paths) = match (which.is_some(), items_ok) {
                                    (true, true) => (String::new(), items.clone()),
                                    (true, false) => (node.clone(), vec![]),
                                    // All pools on the disk: each whole pool.
                                    (false, _) => (String::new(), vec![]),
                                };
                                extra.push(Cmd::Refresh { pool, member, days: if *all { 0 } else { *days }, at, paths });
                            }
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            }
            Dialog::RemoveDrive { member, label, typed } => {
                win("Remove drive from pool").show(ctx, |ui| {
                    ui.label(RichText::new(format!("Remove drive “{label}” from this pool?")).strong());
                    ui.label("Use this only for a drive that failed or that you retired, so you can\nlink a replacement. Nothing on that drive is deleted, but the pool\nstops keeping a copy there: it has one copy fewer until you link\nanother drive.");
                    ui.add_space(6.0);
                    let ok = typed_confirm(ui, typed, label);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.add_enabled(ok, egui::Button::new(RichText::new("Remove drive").color(RED))).clicked() {
                            if let Some(p) = &pool {
                                send = Some(Cmd::RemoveMember { pool: p.id, member: *member });
                            }
                            close = true;
                        }
                    });
                });
            }
            Dialog::DiscardJob { id, title } => {
                win("Discard job").show(ctx, |ui| {
                    ui.label(RichText::new(format!("Discard “{title}”?")).strong());
                    ui.label("Its progress is forgotten and it cannot be resumed. Nothing on the\ndrives changes; a later scan still reuses the hashes already computed.");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Keep job").clicked() {
                            close = true;
                        }
                        if ui.button(RichText::new("Discard").color(RED)).clicked() {
                            send = Some(Cmd::DiscardJob(*id));
                            close = true;
                        }
                    });
                });
            }
            #[cfg(feature = "pro")]
            Dialog::RemoveLicense => {
                let mut removed = None;
                win("Remove license").show(ctx, |ui| {
                    ui.label(RichText::new("Remove the Pro license from this PC?").strong());
                    ui.label("The app then runs as the free edition. To use Pro again you need\nyour license key, so make sure you still have it.");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.button(RichText::new("Remove license").color(RED)).clicked() {
                            removed = Some(bsr::pro::license::deactivate());
                            close = true;
                        }
                    });
                });
                match removed {
                    Some(Ok(())) => {
                        self.logs.push_back((Level::Info, chrono::Local::now().format("%H:%M:%S").to_string(), "License removed: the app now runs as the free edition".into()));
                        send = Some(Cmd::ReopenAll);
                    }
                    Some(Err(e)) => self.logs.push_back((Level::Error, chrono::Local::now().format("%H:%M:%S").to_string(), format!("Could not remove the license: {e:#}"))),
                    None => {}
                }
            }
            #[cfg(feature = "pro")]
            Dialog::License { key, error } => {
                let mut activated = None;
                win("BitScanRepair Pro").show(ctx, |ui| {
                    ui.label("Pro adds: 3 or more copies live at the same time, integrity reports and version history.");
                    ui.label("Paste your license key:");
                    ui.add(egui::TextEdit::multiline(key).desired_rows(3).desired_width(420.0));
                    if let Some(e) = error {
                        ui.label(RichText::new(e.as_str()).color(RED));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Activate").clicked() {
                            match bsr::pro::license::activate(key) {
                                Ok(l) => {
                                    activated = Some(l.name);
                                    close = true;
                                }
                                Err(e) => *error = Some(format!("{e:#}")),
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
                if let Some(name) = activated {
                    self.logs.push_back((Level::Ok, chrono::Local::now().format("%H:%M:%S").to_string(), format!("BitScanRepair Pro activated (licensed to {name}).")));
                    send = Some(Cmd::ReopenAll);
                }
            }
            Dialog::Forget { typed } => {
                let name = pool.as_ref().map(|p| p.name.clone()).unwrap_or_default();
                win("Remove pool from app").show(ctx, |ui| {
                    ui.label(RichText::new(format!("Remove pool “{name}” from the app?")).strong());
                    ui.label("The app stops showing, syncing and checking this pool: changes are no\nlonger mirrored and damage is no longer found or repaired. Nothing on\nthe drives is changed; you can open the pool again later.");
                    ui.add_space(6.0);
                    let ok = typed_confirm(ui, typed, &name);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        if ui.add_enabled(ok && pool.is_some(), egui::Button::new(RichText::new("Remove pool").color(RED))).clicked() {
                            if let Some(p) = &pool {
                                send = Some(Cmd::Forget { pool: p.id });
                            }
                            close = true;
                        }
                    });
                });
            }
        }
        if let Some(c) = send {
            self.h.send(c);
        }
        for c in extra {
            self.h.send(c);
        }
        if close {
            self.dialog = Dialog::None;
        }
    }

    fn drops(&mut self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        let target = self.pool().filter(|p| p.connected() > 0).map(|p| p.id);
        if hovering {
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drop")));
            let rect = ctx.screen_rect();
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(150));
            let msg = match (target, self.pool()) {
                (Some(_), _) => format!("Drop to add to “{}”", if self.cwd.is_empty() { self.pool().map(|p| p.name.clone()).unwrap_or_default() } else { self.cwd.clone() }),
                (None, Some(_)) => "Connect a drive of this pool first".into(),
                _ => "Create a pool first".into(),
            };
            painter.text(rect.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::proportional(24.0), Color32::WHITE);
        }
        if !dropped.is_empty() {
            match target {
                Some(id) => self.h.send(Cmd::Import { pool: id, srcs: dropped, dest: self.cwd.clone() }),
                None => self.log(Level::Warn, "Files can only be added to a connected pool".into()),
            }
        }
    }
}

impl App {
    /// Remember a panel height the user dragged (saved once the mouse is released).
    /// Only a height changed while the mouse is held (a drag of the divider)
    /// counts: not one forced by a small window, or while it opens.
    fn keep_height(&mut self, ctx: &egui::Context, h: f32, jobs: bool) {
        let down = ctx.input(|i| i.pointer.any_down());
        let saved = if jobs { self.settings.jobs_height } else { self.settings.log_height };
        let pending = if jobs { &mut self.drag_jobs } else { &mut self.drag_log };
        if down {
            if (saved - h).abs() > 2.0 {
                *pending = Some(h);
            }
            return;
        }
        if pending.take().is_some() {
            if jobs {
                self.settings.jobs_height = h;
            } else {
                self.settings.log_height = h;
            }
            self.settings.save();
        }
    }

    /// Keep the explorer's column widths once a divider is let go (`init`:
    /// the widths it started from; `sizing`: egui's first measuring pass).
    fn keep_col_widths(&mut self, ctx: &egui::Context, n_age: usize, widths: Vec<f32>, sizing: bool, init: &[f32]) {
        if sizing || widths.len() != init.len() || ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        let widths: Vec<f32> = widths.iter().map(|w| w.round()).collect();
        let saved = self.settings.explorer_cols.get(&n_age).map(Vec::as_slice).unwrap_or(init);
        if saved.len() == widths.len() && saved.iter().zip(&widths).all(|(a, b)| (a - b).abs() < 1.0) {
            return;
        }
        self.settings.explorer_cols.insert(n_age, widths);
        self.settings.save();
    }

    fn frame(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_close(ctx);
        self.sizes_keys(ctx);
        self.poll();
        // Progress is read straight from the running jobs: redraw 10× a second while any runs.
        let running = self.jobs.iter().any(|j| j.state == JobState::Running);
        ctx.request_repaint_after(Duration::from_millis(if running { 100 } else { 1000 }));
        egui::TopBottomPanel::bottom("footer").show(ctx, |ui| self.footer(ui));
        // Activity log and job queue: drag the line above each to resize; the sizes are kept.
        if self.show_log {
            let r = egui::TopBottomPanel::bottom("activity")
                .resizable(true)
                .min_height(60.0)
                .max_height((ctx.screen_rect().height() * 0.6).max(240.0))
                .default_height(self.settings.log_height)
                .show(ctx, |ui| self.activity_panel(ui));
            self.keep_height(ctx, r.response.rect.height(), false);
        }
        let r = egui::TopBottomPanel::bottom("jobs")
            .resizable(true)
            .min_height(60.0)
            .max_height((ctx.screen_rect().height() * 0.6).max(240.0))
            .default_height(self.settings.jobs_height)
            .show(ctx, |ui| self.jobs_panel(ui));
        self.keep_height(ctx, r.response.rect.height(), true);
        egui::SidePanel::left("pools").resizable(true).default_width(270.0).show(ctx, |ui| self.pools_panel(ui));
        egui::CentralPanel::default().show(ctx, |ui| self.explorer(ui, ctx));
        self.dialogs(ctx);
        #[cfg(feature = "pro")]
        self.history_window(ctx);
        self.log_window(ctx);
        self.bins_window(ctx);
        self.license_window(ctx);
        self.smart_windows(ctx);
        self.close_dialog(ctx);
        self.drops(ctx);
    }
}

/// The last `max` bytes of a text file, as lines.
fn read_tail(path: &std::path::Path, max: u64) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return vec!["(log not available: is the drive connected?)".into()] };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    if start > 0 && !lines.is_empty() {
        lines[0] = "… (older lines: open the file)".into();
    }
    lines
}

fn fmt_dur(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", s.div_ceil(60)),
        s => format!("{} h {:02} min", s / 3600, (s % 3600) / 60),
    }
}

/// (edition, license) for the footer.
#[cfg(not(feature = "pro"))]
fn edition_text() -> (String, String) {
    (format!("Free edition (up to {} drives connected per pool)", bsr::edition::FREE_MAX_COPIES), "Open source: GNU GPL v3".into())
}

#[cfg(feature = "pro")]
fn edition_text() -> (String, String) {
    match bsr::pro::license::current() {
        Some(l) => (format!("Pro edition, licensed to {} (license {})", l.name, l.id), "Pro license + GNU GPL v3 core".into()),
        None => (format!("Free edition (up to {} drives connected per pool)", bsr::edition::FREE_MAX_COPIES), "GNU GPL v3 core + Pro license".into()),
    }
}

/// One stable progress line: the phase name only changes when the phase
/// changes, file names are in the job log.
fn job_progress(ui: &mut egui::Ui, j: &JobSnap, width: f32) {
    use std::sync::atomic::Ordering;
    let l = &j.live;
    let phase = l.phase.lock().unwrap().clone();
    let done = l.done.load(Ordering::Relaxed);
    let total = l.total.load(Ordering::Relaxed);
    let bytes = l.bytes.load(Ordering::Relaxed);
    let secs = l.phase_start.lock().unwrap().elapsed().as_secs_f64();
    let phase = if phase.is_empty() { "Starting".to_string() } else { phase };
    let (frac, text) = if total == 0 {
        let what = if bytes { fmt_size(done) } else { format!("{done} items") };
        (None, format!("{phase} · {what}"))
    } else {
        let f = (done as f64 / total as f64).clamp(0.0, 1.0);
        let rate = if secs > 2.0 { done as f64 / secs } else { 0.0 };
        let eta = if rate > 0.0 && done < total { format!(" · {} left", fmt_dur(((total - done) as f64 / rate) as u64)) } else { String::new() };
        let amount = if bytes {
            let r = if rate > 0.0 { format!(" · {}/s", fmt_size(rate as u64)) } else { String::new() };
            format!("{} of {}{r}", fmt_size(done), fmt_size(total))
        } else {
            format!("{done} of {total}")
        };
        (Some(f as f32), format!("{phase} {:.0}% · {amount}{eta}", f * 100.0))
    };
    let bar = match frac {
        Some(f) => egui::ProgressBar::new(f),
        None => egui::ProgressBar::new(0.0).animate(true),
    };
    ui.add(bar.desired_width(width.max(160.0)).text(text));
}

/// "♻ Oldest data: 3 months old", with the details on hover. Only
/// shows the time: bit refresh is always started by hand.
/// The "Bit age" column: time since the data was last written or refreshed.
/// The bit age of `e` on drive `slot` (an index into the pool's drives,
/// named `drive`).
fn bit_age_cell(ui: &mut egui::Ui, e: &EntrySnap, now: i64, slot: usize, drive: &str) {
    use bsr::fsutil::{fmt_age, fmt_date};
    let age = e.ages.get(slot).copied().unwrap_or(0);
    let on = format!(" on “{drive}”");
    if age == 0 {
        if (!e.is_dir && e.protected) || e.files > 0 {
            ui.label(RichText::new("–").weak()).on_hover_text(format!("Not known{on} yet: read at the next scan (or not copied there yet)"));
        }
        return;
    }
    let secs = (now - age).max(0);
    let text = short_age(secs);
    // Past the 1–3 years recommended for hard disks.
    let t = if secs > 3 * 31_536_000 { RichText::new(text).color(AMBER) } else { RichText::new(text) };
    let tip = if e.is_dir {
        format!("Its oldest file{on} was written or bit refreshed {} ago, on {}.\nSelect it and use ♻ Bit refresh… to renew its files.", fmt_age(secs), fmt_date(age))
    } else {
        format!("Written{on} or bit refreshed {} ago, on {}.", fmt_age(secs), fmt_date(age))
    };
    ui.label(t).on_hover_text(tip);
}

/// The oldest bit age of `e` over the drives `cols` (slot, name): one column
/// standing for all of them when there are many.
fn bit_age_oldest_cell(ui: &mut egui::Ui, e: &EntrySnap, now: i64, cols: &[(usize, String)]) {
    use bsr::fsutil::fmt_age;
    let known: Vec<(i64, &str)> = cols.iter().filter_map(|(i, l)| e.ages.get(*i).copied().filter(|a| *a > 0).map(|a| (a, l.as_str()))).collect();
    let Some(&(oldest, drive)) = known.iter().min_by_key(|(a, _)| *a) else {
        if (!e.is_dir && e.protected) || e.files > 0 {
            ui.label(RichText::new("–").weak()).on_hover_text("Not known yet: read at the next scan (or not copied yet)");
        }
        return;
    };
    let mut tip = String::from("Bit age on each drive:");
    for (i, l) in cols {
        let a = e.ages.get(*i).copied().unwrap_or(0);
        let v = if a > 0 { fmt_age((now - a).max(0)) } else { "not known yet".into() };
        tip.push_str(&format!("\n  {l}: {v}"));
    }
    let secs = (now - oldest).max(0);
    let text = format!("{} · {drive}", short_age(secs));
    let t = if secs > 3 * 31_536_000 { RichText::new(text).color(AMBER) } else { RichText::new(text) };
    ui.add(egui::Label::new(t).truncate()).on_hover_text(tip);
}

/// An age in a few characters: "< 1 min", "5 min", "3 h", then days or more.
fn short_age(secs: i64) -> String {
    match secs {
        0..=59 => "< 1 min".to_string(),
        60..=3_599 => format!("{} min", secs / 60),
        3_600..=86_399 => format!("{} h", secs / 3_600),
        _ => bsr::fsutil::fmt_age(secs),
    }
}

fn refresh_age_line(ui: &mut egui::Ui, a: &bsr::pool::RefreshAge) {
    use bsr::fsutil::{fmt_age, fmt_date};
    let now = bsr::fsutil::now_secs();
    if a.files == 0 {
        return;
    }
    let text = match (a.oldest, &a.last) {
        (0, _) => "♻ Bit refresh age: read at the next scan".to_string(),
        (t, Some(_)) => format!("♻ Oldest data: {} old", fmt_age(now - t)),
        (t, None) => format!("♻ Oldest data: {} old (no bit refresh yet)", fmt_age(now - t)),
    };
    let mut tip = Vec::new();
    match &a.last {
        Some(l) => {
            let what = if l.scope.is_empty() { "whole pool".to_string() } else { format!("only “{}”", l.scope) };
            let which = if l.min_age_days > 0 { format!(", files older than {} days", l.min_age_days) } else { String::new() };
            tip.push(format!("Last bit refresh: {} ({} ago), {what}{which}: {} file(s) rewritten.", fmt_date(l.at), fmt_age(now - l.at), l.files));
        }
        None => tip.push("No bit refresh on this drive yet: the time counts from when each file was written onto it.".to_string()),
    }
    if a.oldest > 0 {
        tip.push(format!("Oldest data on this drive: “{}”, written or refreshed on {}.", a.oldest_path, fmt_date(a.oldest)));
    }
    if a.unknown > 0 {
        tip.push(format!("The write date of {} file(s) is read at the next scan.", a.unknown));
    }
    tip.push("Files the app copies or repairs onto this drive count as freshly written.\nBit refresh is never started automatically: use “♻ Refresh…” next to the drive when you choose.".to_string());
    ui.label(RichText::new(text).small()).on_hover_text(tip.join("\n"));
}

/// "Type the name to confirm" field for removals. True once `typed` matches.
fn typed_confirm(ui: &mut egui::Ui, typed: &mut String, name: &str) -> bool {
    ui.label(format!("To confirm, type the name “{name}”:"));
    let r = ui.add(egui::TextEdit::singleline(typed).desired_width(260.0).hint_text(name));
    if !r.has_focus() && typed.is_empty() {
        r.request_focus();
    }
    typed.trim() == name.trim()
}
