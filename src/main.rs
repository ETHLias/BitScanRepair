//! BitScanRepair desktop app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod gui;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use eframe::egui;
use gui::app::{App, Outcome, Window};
use gui::tray::{Shared, TrayMsg};

fn options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("BitScanRepair")
            .with_app_id("bitscanrepair")
            .with_icon(Arc::new(egui::IconData { rgba: bsr::icon::rgba(64), width: 64, height: 64 }))
            .with_inner_size([1150.0, 720.0])
            .with_min_inner_size([760.0, 420.0])
            .with_drag_and_drop(true),
        // Return from run_native when the window closes, so the app can live on in the tray.
        run_and_return: true,
        ..Default::default()
    }
}

/// What to do when another copy of the app already runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    None,
    Switch,
    Keep,
}

/// A small window: another version is running; close it and start this one?
fn ask_switch(running: &str) -> Choice {
    let choice = Rc::new(RefCell::new(Choice::None));
    let c = choice.clone();
    let running = running.to_string();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("BitScanRepair is already running")
            .with_app_id("bitscanrepair")
            .with_icon(Arc::new(egui::IconData { rgba: bsr::icon::rgba(64), width: 64, height: 64 }))
            .with_inner_size([470.0, 190.0])
            .with_resizable(false),
        run_and_return: true,
        ..Default::default()
    };
    let mut fonts_set = false;
    let _ = eframe::run_simple_native("BitScanRepair", opts, move |ctx, _| {
        if !std::mem::replace(&mut fonts_set, true) {
            gui::fonts::install(ctx);
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(6.0);
            ui.heading("BitScanRepair is already running");
            ui.add_space(6.0);
            ui.label(format!("{running} is running. Only one copy of the app can run at a time, because two would work on the same drives."));
            ui.add_space(4.0);
            ui.label(format!("Close it and start {} instead? A running job is paused and can be resumed.", bsr::VERSION));
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button(format!("Switch to {}", bsr::VERSION)).clicked() {
                    *c.borrow_mut() = Choice::Switch;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("Keep the running one").clicked() {
                    *c.borrow_mut() = Choice::Keep;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    });
    let v = *choice.borrow();
    v
}

/// A small window with one message.
fn tell(title: &str, msg: &str) {
    let msg = msg.to_string();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title(title).with_app_id("bitscanrepair").with_inner_size([440.0, 140.0]),
        run_and_return: true,
        ..Default::default()
    };
    let mut fonts_set = false;
    let _ = eframe::run_simple_native("BitScanRepair", opts, move |ctx, _| {
        if !std::mem::replace(&mut fonts_set, true) {
            gui::fonts::install(ctx);
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(6.0);
            ui.label(&msg);
            ui.add_space(12.0);
            if ui.button("OK").clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    });
}

fn main() -> eframe::Result<()> {
    // Started again with administrator rights only to read a drive's SMART data.
    if let Some(code) = bsr::smart::helper_main() {
        std::process::exit(code);
    }
    // One copy at a time: a second start shows the running window instead.
    let mut instance = match gui::instance::acquire() {
        Ok(i) => i,
        Err(other) => {
            let same = other.version() == Some(bsr::VERSION);
            if same && other.open() {
                return Ok(());
            }
            let running = match other.version() {
                Some(v) => format!("BitScanRepair {v}"),
                None => "Another copy of BitScanRepair".to_string(),
            };
            match ask_switch(&running) {
                Choice::Switch => {
                    other.quit();
                    match gui::instance::take_over(Duration::from_secs(90)) {
                        Some(i) => i,
                        None => {
                            tell("BitScanRepair", &format!("{running} did not close. Quit it from its window or its tray icon, then start this one again."));
                            return Ok(());
                        }
                    }
                }
                _ => {
                    other.open();
                    return Ok(());
                }
            }
        }
    };
    // Linux: the file dialogs talk to the desktop portal through D-Bus, which
    // needs a Tokio runtime on the thread that opens them (the window's).
    #[cfg(target_os = "linux")]
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("bsr-dbus").enable_all().build().ok();
    #[cfg(target_os = "linux")]
    let _in_runtime = runtime.as_ref().map(|r| r.enter());
    #[cfg(feature = "pro")]
    bsr::pro::license::init();
    let (tray_tx, tray_rx) = mpsc::channel::<TrayMsg>();
    let shared = Arc::new(Shared::new(tray_tx));
    instance.serve(shared.clone());
    let tray = gui::tray::start(shared.clone());
    let worker = gui::worker::spawn();
    let app = Rc::new(RefCell::new(App::new(worker, gui::settings::Settings::load(), shared.clone(), tray.is_some())));

    loop {
        let a = app.clone();
        let result = eframe::run_native(
            "BitScanRepair",
            options(),
            Box::new(move |cc| {
                a.borrow_mut().attach(cc);
                Ok(Box::new(Window(a)))
            }),
        );
        app.borrow_mut().detach();
        if let Err(e) = result {
            app.borrow_mut().shutdown();
            return Err(e);
        }
        let outcome = app.borrow().outcome;
        if outcome != Outcome::Tray || tray.is_none() || shared.exit_requested.load(Ordering::SeqCst) {
            break;
        }
        // In the tray: the worker keeps monitoring. Wait for "Open" or "Exit".
        while tray_rx.try_recv().is_ok() {}
        let reopen = loop {
            match tray_rx.recv_timeout(Duration::from_millis(500)) {
                Ok(TrayMsg::Open) => break true,
                Ok(TrayMsg::Exit) | Err(mpsc::RecvTimeoutError::Disconnected) => break false,
                Err(mpsc::RecvTimeoutError::Timeout) => app.borrow_mut().drain(),
            }
        };
        if !reopen {
            break;
        }
    }
    app.borrow_mut().shutdown();
    drop(tray);
    drop(instance);
    Ok(())
}
