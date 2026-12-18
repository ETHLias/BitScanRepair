//! System tray icon with "Open" and "Exit". Its badge shows a running job's
//! progress, or a "!" when a pool needs attention; its tooltip says what.
//!
//! Linux: StatusNotifierItem over D-Bus (KDE, and GNOME with the AppIndicator
//! extension) via `ksni`, no GTK needed. Windows: `tray-icon` on its own thread
//! with a message loop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use bsr::icon::Badge;
use eframe::egui;

use super::worker::JobLive;

/// What the tray shows: set by the app (also while the window is closed).
#[derive(Clone, Default)]
pub struct TrayStatus {
    /// The running job: its title and live progress.
    pub job: Option<(String, Arc<JobLive>)>,
    /// Jobs waiting to run.
    pub queued: usize,
    /// What needs attention, if anything.
    pub alert: Option<String>,
}

impl TrayStatus {
    /// The badge and tooltip for now; `frame` turns the busy arc.
    pub fn view(&self, frame: u8) -> (Badge, String) {
        let more = if self.queued > 0 { format!(" (+{} waiting)", self.queued) } else { String::new() };
        match (&self.job, &self.alert) {
            (Some((title, live)), _) => {
                let done = live.done.load(Ordering::Relaxed);
                let total = live.total.load(Ordering::Relaxed);
                if total > 0 {
                    let f = (done as f64 / total as f64).clamp(0.0, 1.0);
                    // In 1/16 steps, so the icon changes only now and then.
                    (Badge::Progress((f * 16.0).floor() as f32 / 16.0), format!("BitScanRepair: {title}, {:.0}%{more}", f * 100.0))
                } else {
                    (Badge::Busy(frame % 8), format!("BitScanRepair: {title}{more}"))
                }
            }
            (None, Some(a)) => (Badge::Alert, format!("BitScanRepair: {a}")),
            (None, None) => (Badge::None, "BitScanRepair: nothing running".to_string()),
        }
    }
}

/// Requests from the tray to the main loop while no window is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMsg {
    Open,
    Exit,
}

/// State shared between the tray thread and the UI.
pub struct Shared {
    /// The open window's context (None while the app sits in the tray).
    pub ctx: Mutex<Option<egui::Context>>,
    /// "Exit" was chosen in the tray menu.
    pub exit_requested: AtomicBool,
    /// What the tray icon shows.
    pub status: Mutex<TrayStatus>,
    tx: Mutex<Sender<TrayMsg>>,
}

impl Shared {
    pub fn new(tx: Sender<TrayMsg>) -> Shared {
        Shared { ctx: Mutex::new(None), exit_requested: AtomicBool::new(false), status: Mutex::new(TrayStatus::default()), tx: Mutex::new(tx) }
    }

    /// Show the window: focus it if open, otherwise ask the main loop to open it.
    pub fn open(&self) {
        let ctx = self.ctx.lock().unwrap().clone();
        match ctx {
            Some(ctx) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
            }
            None => {
                let _ = self.tx.lock().unwrap().send(TrayMsg::Open);
            }
        }
    }

    /// Quit the app (the window closes without asking).
    pub fn exit(&self) {
        self.exit_requested.store(true, Ordering::SeqCst);
        let ctx = self.ctx.lock().unwrap().clone();
        if let Some(ctx) = ctx {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            ctx.request_repaint();
        }
        let _ = self.tx.lock().unwrap().send(TrayMsg::Exit);
    }

    /// The tray's badge and tooltip now.
    pub fn tray_view(&self, frame: u8) -> (Badge, String) {
        self.status.lock().unwrap().view(frame)
    }
}

/// How often the tray icon is brought up to date.
const TICK: std::time::Duration = std::time::Duration::from_millis(500);

/// Keeps the tray icon alive.
pub struct TrayGuard {
    #[cfg(target_os = "linux")]
    _h: ksni::blocking::Handle<LinuxTray>,
}

/// Start the tray icon. `None` if the desktop has no tray.
pub fn start(shared: Arc<Shared>) -> Option<TrayGuard> {
    imp::start(shared)
}

#[cfg(target_os = "linux")]
pub use imp::LinuxTray;

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use ksni::blocking::TrayMethods;
    use ksni::menu::StandardItem;

    pub struct LinuxTray {
        shared: Arc<Shared>,
        badge: Badge,
        tip: String,
    }

    impl ksni::Tray for LinuxTray {
        fn id(&self) -> String {
            "bitscanrepair".into()
        }
        fn title(&self) -> String {
            "BitScanRepair".into()
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            [22u32, 32, 64]
                .iter()
                .map(|&s| {
                    // RGBA -> ARGB (network byte order)
                    let rgba = bsr::icon::with_badge(s, self.badge);
                    let data = rgba.chunks(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
                    ksni::Icon { width: s as i32, height: s as i32, data }
                })
                .collect()
        }
        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: "BitScanRepair".into(),
                description: self.tip.trim_start_matches("BitScanRepair: ").to_string(),
                ..Default::default()
            }
        }
        fn activate(&mut self, _x: i32, _y: i32) {
            self.shared.open();
        }
        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            vec![
                StandardItem { label: "Open BitScanRepair".into(), icon_name: "window-new".into(), activate: Box::new(|t: &mut Self| t.shared.open()), ..Default::default() }.into(),
                ksni::MenuItem::Separator,
                StandardItem { label: "Exit".into(), icon_name: "application-exit".into(), activate: Box::new(|t: &mut Self| t.shared.exit()), ..Default::default() }.into(),
            ]
        }
    }

    pub fn start(shared: Arc<Shared>) -> Option<TrayGuard> {
        let (badge, tip) = shared.tray_view(0);
        match (LinuxTray { shared: shared.clone(), badge, tip }).spawn() {
            Ok(h) => {
                // Keep the badge and tooltip up to date (only sent when they change).
                let h2 = h.clone();
                let _ = std::thread::Builder::new().name("bsr-tray-status".into()).spawn(move || {
                    let mut frame = 0u8;
                    while !shared.exit_requested.load(Ordering::SeqCst) {
                        std::thread::sleep(TICK);
                        frame = frame.wrapping_add(1);
                        let (badge, tip) = shared.tray_view(frame);
                        let changed = h2.update(|t| {
                            if t.badge != badge || t.tip != tip {
                                t.badge = badge;
                                t.tip = tip;
                            }
                        });
                        if changed.is_none() {
                            break;
                        }
                    }
                });
                Some(TrayGuard { _h: h })
            }
            Err(e) => {
                eprintln!("BitScanRepair: no system tray available ({e}); closing the window will exit");
                None
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::sync::mpsc;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, SetTimer, TranslateMessage, MSG, WM_TIMER};

    pub fn start(shared: Arc<Shared>) -> Option<TrayGuard> {
        let (ok_tx, ok_rx) = mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("bsr-tray".into())
            .spawn(move || {
                let menu = Menu::new();
                let open = MenuItem::new("Open BitScanRepair", true, None);
                let exit = MenuItem::new("Exit", true, None);
                let _ = menu.append(&open);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&exit);
                let icon = match Icon::from_rgba(bsr::icon::rgba(32), 32, 32) {
                    Ok(i) => i,
                    Err(_) => {
                        let _ = ok_tx.send(false);
                        return;
                    }
                };
                let tray = TrayIconBuilder::new().with_tooltip("BitScanRepair").with_icon(icon).with_menu(Box::new(menu)).build();
                let _tray = match tray {
                    Ok(t) => t,
                    Err(_) => {
                        let _ = ok_tx.send(false);
                        return;
                    }
                };
                let (open_id, exit_id) = (open.id().clone(), exit.id().clone());
                let s1 = shared.clone();
                MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
                    if e.id == open_id {
                        s1.open();
                    } else if e.id == exit_id {
                        s1.exit();
                    }
                }));
                let s2 = shared.clone();
                TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                        s2.open();
                    }
                }));
                let _ = ok_tx.send(true);
                let (mut badge, mut tip) = (bsr::icon::Badge::None, String::new());
                let mut frame = 0u8;
                // SAFETY: standard Win32 message loop on this thread; the timer
                // (no window, no callback) posts WM_TIMER to this thread's queue.
                unsafe {
                    SetTimer(std::ptr::null_mut(), 0, TICK.as_millis() as u32, None);
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        if msg.message == WM_TIMER && msg.hwnd.is_null() {
                            frame = frame.wrapping_add(1);
                            let (b, t) = shared.tray_view(frame);
                            if b != badge {
                                if let Ok(i) = Icon::from_rgba(bsr::icon::with_badge(32, b), 32, 32) {
                                    let _ = _tray.set_icon(Some(i));
                                }
                                badge = b;
                            }
                            if t != tip {
                                let _ = _tray.set_tooltip(Some(&t));
                                tip = t;
                            }
                            continue;
                        }
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            })
            .ok()?;
        ok_rx.recv().unwrap_or(false).then_some(TrayGuard {})
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use super::*;
    pub fn start(_shared: Arc<Shared>) -> Option<TrayGuard> {
        None
    }
}
