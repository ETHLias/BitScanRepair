//! User preferences, stored as `settings.json` in the app's config folder
//! (Linux: ~/.config/bitscanrepair, Windows: %APPDATA%\bitscanrepair).

use std::collections::BTreeMap;
use std::fs;

use bsr::registry::config_dir;
use serde::{Deserialize, Serialize};

/// What closing the window does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloseAction {
    /// Ask every time.
    #[default]
    Ask,
    /// Keep running in the tray (monitoring continues).
    Tray,
    /// Quit the app.
    Exit,
}

fn default_threads() -> usize {
    2
}

fn default_jobs_height() -> f32 {
    150.0
}

fn default_log_height() -> f32 {
    140.0
}

pub fn default_job_title_width() -> f32 {
    260.0
}

fn one() -> f32 {
    1.0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub close_action: CloseAction,
    /// Files read at the same time on each drive (scan & hash check).
    #[serde(default = "default_threads")]
    pub read_threads: usize,
    /// Height of the job queue and of the activity log (dragged by the user).
    #[serde(default = "default_jobs_height")]
    pub jobs_height: f32,
    #[serde(default = "default_log_height")]
    pub log_height: f32,
    /// Width of the job names in the job queue (the divider before the
    /// progress bars is dragged by the user).
    #[serde(default = "default_job_title_width")]
    pub job_title_width: f32,
    /// Size of the whole interface (1.0 = normal; Ctrl +/- / Ctrl 0 too).
    #[serde(default = "one")]
    pub ui_scale: f32,
    /// Size of the text, on top of `ui_scale` (1.0 = normal).
    #[serde(default = "one")]
    pub text_scale: f32,
    /// With many drives, the explorer shows one "Bit age" column; when open,
    /// one per drive.
    #[serde(default)]
    pub ages_open: bool,
    /// Widths of the explorer's columns, dragged by the user (all but the
    /// last, which fills the rest), by the number of "Bit age" columns shown.
    #[serde(default)]
    pub explorer_cols: BTreeMap<usize, Vec<f32>>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { close_action: CloseAction::default(), read_threads: default_threads(), jobs_height: default_jobs_height(), log_height: default_log_height(), job_title_width: default_job_title_width(), ui_scale: 1.0, text_scale: 1.0, ages_open: false, explorer_cols: BTreeMap::new() }
    }
}

impl Settings {
    pub fn load() -> Settings {
        fs::read_to_string(config_dir().join("settings.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = config_dir();
        let _ = fs::create_dir_all(&dir);
        let tmp = dir.join("settings.json.tmp");
        if fs::write(&tmp, serde_json::to_string_pretty(self).unwrap_or_default()).is_ok() {
            let _ = fs::rename(tmp, dir.join("settings.json"));
        }
    }
}
