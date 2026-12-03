//! What the settings window shows and the edits it can ask for. Independent of how the
//! window is drawn: the app applies `Edit`s (validating and persisting them) and hands a
//! fresh `Model` back.

use crate::config::Config;
use crate::hotkey::{self, Hotkey};
use crate::updater::UpdateState;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Slot {
    /// Start the snipping overlay.
    Snip,
    /// Save and copy the monitor under the cursor, no overlay.
    Screen,
    /// Show / hide the recording area picker; while recording: stop and discard.
    Record,
    /// Start recording the picked area; while recording: stop and keep it.
    RecordStart,
}

pub const SLOTS: [Slot; 4] = [Slot::Snip, Slot::Screen, Slot::Record, Slot::RecordStart];

impl Slot {
    pub fn label(self) -> &'static str {
        match self {
            Slot::Snip => "Snip",
            Slot::Screen => "Capture screen",
            Slot::Record => "Record",
            Slot::RecordStart => "Start / stop recording",
        }
    }
}

/// The folders files are saved to.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Folder {
    Screenshots,
    Recordings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Field {
    CopyImage,
    Magnifier,
    Autostart,
    CheckUpdates,
}

/// A change requested from the settings UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// New shortcut for a slot; `None` turns it off.
    Hotkey(Slot, Option<Hotkey>),
    Toggle(Field, bool),
    Dim(f32),
    ToastSeconds(f32),
    FileName(String),
    /// Show the folder picker (modal; the app runs it).
    PickFolder(Folder),
    OpenFolder(Folder),
    OpenConfigFile,
    CheckUpdates,
    InstallUpdate,
    OpenReleases,
    /// Register Clack for `ms-screenclip:` and open Windows' default apps (the app runs it).
    SetUpScreenclip,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub snip: Option<Hotkey>,
    pub screen: Option<Hotkey>,
    pub record: Option<Hotkey>,
    pub record_start: Option<Hotkey>,
    /// Resolved folders, for display.
    pub folder: String,
    pub recordings_folder: String,
    pub file_name: String,
    pub copy_image: bool,
    pub magnifier: bool,
    pub autostart: bool,
    /// Whether Windows starts Clack for Win+Shift+S; `None` when this Windows has no default
    /// app for the shortcut.
    pub screenclip: Option<bool>,
    pub check_updates: bool,
    pub update: UpdateState,
    pub dim: f32,
    pub toast_seconds: f32,
}

pub const DIM_RANGE: (f32, f32) = (0.0, 0.9);
pub const TOAST_RANGE: (f32, f32) = (0.5, 10.0);

impl Model {
    pub fn from_config(cfg: &Config, autostart: bool, screenclip: Option<bool>, update: UpdateState) -> Model {
        let hk = |s: &str| if s.trim().is_empty() { None } else { hotkey::parse(s).ok() };
        Model {
            snip: hk(&cfg.hotkey),
            screen: hk(&cfg.screen_hotkey),
            record: hk(&cfg.record_hotkey),
            record_start: hk(&cfg.record_start_hotkey),
            folder: cfg.save_dir().display().to_string(),
            recordings_folder: cfg.recordings_dir().display().to_string(),
            file_name: cfg.file_name.clone(),
            copy_image: cfg.copy_image_data,
            magnifier: cfg.magnifier,
            autostart,
            screenclip,
            check_updates: cfg.check_updates,
            update,
            dim: cfg.dim,
            toast_seconds: cfg.toast_seconds,
        }
    }

    pub fn hotkey(&self, slot: Slot) -> Option<Hotkey> {
        match slot {
            Slot::Snip => self.snip,
            Slot::Screen => self.screen,
            Slot::Record => self.record,
            Slot::RecordStart => self.record_start,
        }
    }

    pub fn toggle(&self, f: Field) -> bool {
        match f {
            Field::CopyImage => self.copy_image,
            Field::Magnifier => self.magnifier,
            Field::Autostart => self.autostart,
            Field::CheckUpdates => self.check_updates,
        }
    }

    pub fn set_toggle(&mut self, f: Field, v: bool) {
        match f {
            Field::CopyImage => self.copy_image = v,
            Field::Magnifier => self.magnifier = v,
            Field::Autostart => self.autostart = v,
            Field::CheckUpdates => self.check_updates = v,
        }
    }
}

/// The file name the pattern produces right now (for the live preview).
pub fn file_name_preview(pattern: &str) -> String {
    format!("{}.png", crate::export::file_stem(pattern, 1920, 1080))
}

/// Characters Windows doesn't allow in file names.
pub fn allowed_in_file_name(c: char) -> bool {
    !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !c.is_control()
}
