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
    /// Overlay key: cycle Area → Window → Screen (with Shift: backwards).
    ModeNext,
    /// Overlay key: switch between snipping and recording.
    SnipRecord,
}

/// Shortcuts registered system-wide (the others are keys inside the overlay).
pub const SLOTS: [Slot; 4] = [Slot::Snip, Slot::Screen, Slot::Record, Slot::RecordStart];
pub const ALL_SLOTS: [Slot; 6] = [Slot::Snip, Slot::Screen, Slot::Record, Slot::RecordStart, Slot::ModeNext, Slot::SnipRecord];

impl Slot {
    pub fn label(self) -> &'static str {
        match self {
            Slot::Snip => "Snip",
            Slot::Screen => "Capture screen",
            Slot::Record => "Record",
            Slot::RecordStart => "Start / stop recording",
            Slot::ModeNext => "Switch capture mode",
            Slot::SnipRecord => "Switch snip / record",
        }
    }

    /// Registered with Windows (works everywhere), as opposed to an overlay key.
    pub fn is_global(self) -> bool {
        SLOTS.contains(&self)
    }

    /// The `config.toml` key that stores the shortcut.
    pub fn config_key(self) -> &'static str {
        match self {
            Slot::Snip => "hotkey",
            Slot::Screen => "screen_hotkey",
            Slot::Record => "record_hotkey",
            Slot::RecordStart => "record_start_hotkey",
            Slot::ModeNext => "mode_key",
            Slot::SnipRecord => "snip_record_key",
        }
    }

    /// The shortcut text stored in `cfg` ("" = off).
    pub fn config_value(self, cfg: &Config) -> &str {
        match self {
            Slot::Snip => &cfg.hotkey,
            Slot::Screen => &cfg.screen_hotkey,
            Slot::Record => &cfg.record_hotkey,
            Slot::RecordStart => &cfg.record_start_hotkey,
            Slot::ModeNext => &cfg.mode_key,
            Slot::SnipRecord => &cfg.snip_record_key,
        }
    }

    pub fn config_value_mut(self, cfg: &mut Config) -> &mut String {
        match self {
            Slot::Snip => &mut cfg.hotkey,
            Slot::Screen => &mut cfg.screen_hotkey,
            Slot::Record => &mut cfg.record_hotkey,
            Slot::RecordStart => &mut cfg.record_start_hotkey,
            Slot::ModeNext => &mut cfg.mode_key,
            Slot::SnipRecord => &mut cfg.snip_record_key,
        }
    }

    /// The shortcut in `cfg`; `None` when off or unreadable.
    pub fn hotkey_in(self, cfg: &Config) -> Option<Hotkey> {
        let s = self.config_value(cfg).trim();
        if s.is_empty() {
            None
        } else {
            hotkey::parse(s).ok()
        }
    }

    /// The shortcut a fresh install has.
    pub fn default_hotkey(self) -> Option<Hotkey> {
        self.hotkey_in(&Config::default())
    }

    /// Checks a freshly recorded shortcut for this slot.
    pub fn check(self, hk: &Hotkey) -> Result<(), String> {
        if self.is_global() {
            hk.check_recorded()
        } else {
            hk.check_overlay()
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
    /// Every shortcut back to its default.
    ResetShortcuts,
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
    pub mode_next: Option<Hotkey>,
    pub snip_record: Option<Hotkey>,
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
        Model {
            snip: Slot::Snip.hotkey_in(cfg),
            screen: Slot::Screen.hotkey_in(cfg),
            record: Slot::Record.hotkey_in(cfg),
            record_start: Slot::RecordStart.hotkey_in(cfg),
            mode_next: Slot::ModeNext.hotkey_in(cfg),
            snip_record: Slot::SnipRecord.hotkey_in(cfg),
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
            Slot::ModeNext => self.mode_next,
            Slot::SnipRecord => self.snip_record,
        }
    }

    /// Whether the slot's shortcut differs from what a fresh install has.
    pub fn is_custom(&self, slot: Slot) -> bool {
        self.hotkey(slot) != slot.default_hotkey()
    }

    /// Whether any shortcut differs from its default.
    pub fn any_custom(&self) -> bool {
        ALL_SLOTS.into_iter().any(|s| self.is_custom(s))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_map_to_config() {
        let mut cfg = Config::default();
        for slot in ALL_SLOTS {
            *slot.config_value_mut(&mut cfg) = "Ctrl+F9".into();
            assert_eq!(slot.config_value(&cfg), "Ctrl+F9");
            assert_eq!(slot.hotkey_in(&cfg), hotkey::parse("Ctrl+F9").ok());
        }
        let keys: std::collections::HashSet<_> = ALL_SLOTS.into_iter().map(Slot::config_key).collect();
        assert_eq!(keys.len(), ALL_SLOTS.len());
    }

    #[test]
    fn defaults() {
        assert_eq!(Slot::Snip.default_hotkey(), hotkey::parse("Win+Shift+A").ok());
        assert_eq!(Slot::Screen.default_hotkey(), None);
        assert_eq!(Slot::ModeNext.default_hotkey(), hotkey::parse("Tab").ok());
        assert_eq!(Slot::SnipRecord.default_hotkey(), hotkey::parse("Ctrl+R").ok());
        assert_eq!(ALL_SLOTS.iter().filter(|s| !s.is_global()).collect::<Vec<_>>(), [&Slot::ModeNext, &Slot::SnipRecord]);
        let mut cfg = Config::default();
        let m = Model::from_config(&cfg, false, None, UpdateState::Idle);
        assert!(!m.any_custom());
        cfg.mode_key = String::new();
        let m = Model::from_config(&cfg, false, None, UpdateState::Idle);
        assert!(m.is_custom(Slot::ModeNext) && !m.is_custom(Slot::Snip) && m.any_custom());
    }

    #[test]
    fn slot_rules() {
        let tab = hotkey::parse("Tab").unwrap();
        assert!(Slot::ModeNext.check(&tab).is_ok());
        assert!(Slot::Snip.check(&tab).is_err());
    }
}
