//! What the settings window shows and the edits it can ask for. Independent of how the
//! window is drawn: the app applies `Edit`s (validating and persisting them) and hands a
//! fresh `Model` back.

use crate::annot::{Tool, TOOLS};
use crate::config::Config;
use crate::hotkey::{self, Hotkey};
use crate::updater::UpdateState;

/// The `Config` field of a slot, borrowed with `$r` (`&` or `&mut`).
macro_rules! slot_field {
    ($slot:expr, $cfg:ident, $($r:tt)+) => {
        match $slot {
            Slot::Snip => $($r)+ $cfg.hotkey,
            Slot::Screen => $($r)+ $cfg.screen_hotkey,
            Slot::Text => $($r)+ $cfg.text_hotkey,
            Slot::Record => $($r)+ $cfg.record_hotkey,
            Slot::RecordStart => $($r)+ $cfg.record_start_hotkey,
            Slot::ModeNext => $($r)+ $cfg.mode_key,
            Slot::SnipRecord => $($r)+ $cfg.snip_record_key,
            Slot::Edit => $($r)+ $cfg.edit_key,
            Slot::CopyText => $($r)+ $cfg.copy_text_key,
            Slot::Tool(t) => match t {
                Tool::Crop => $($r)+ $cfg.move_key,
                Tool::Select => $($r)+ $cfg.select_key,
                Tool::Pen => $($r)+ $cfg.pen_key,
                Tool::Highlighter => $($r)+ $cfg.highlighter_key,
                Tool::Arrow => $($r)+ $cfg.arrow_key,
                Tool::Line => $($r)+ $cfg.line_key,
                Tool::Rect => $($r)+ $cfg.rectangle_key,
                Tool::Ellipse => $($r)+ $cfg.ellipse_key,
                Tool::Text => $($r)+ $cfg.text_key,
                Tool::Counter => $($r)+ $cfg.step_key,
                Tool::Pixelate => $($r)+ $cfg.pixelate_key,
            },
        }
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Slot {
    /// Start the snipping overlay.
    Snip,
    /// Save and copy the monitor under the cursor, no overlay.
    Screen,
    /// Open the overlay in Text mode: copy the text in an area.
    Text,
    /// Show / hide the recording area picker; while recording: stop and discard.
    Record,
    /// Start recording the picked area; while recording: stop and keep it.
    RecordStart,
    /// Overlay key: cycle Area → Window → Screen (with Shift: backwards).
    ModeNext,
    /// Overlay key: switch between snipping and recording.
    SnipRecord,
    /// Overlay key: open selection in the image editor.
    Edit,
    /// Overlay key: switch to Text mode; with an area selected, copy its text.
    CopyText,
    /// Overlay key: pick a tool.
    Tool(Tool),
}

/// Shortcuts registered system-wide (the others are keys inside the overlay).
pub const SLOTS: [Slot; 5] = [Slot::Snip, Slot::Screen, Slot::Text, Slot::Record, Slot::RecordStart];
/// Every shortcut, global ones first (`Slot::index` is the position here).
pub const ALL_SLOTS: [Slot; 20] = [
    Slot::Snip,
    Slot::Screen,
    Slot::Text,
    Slot::Record,
    Slot::RecordStart,
    Slot::ModeNext,
    Slot::SnipRecord,
    Slot::Edit,
    Slot::CopyText,
    Slot::Tool(TOOLS[0]),
    Slot::Tool(TOOLS[1]),
    Slot::Tool(TOOLS[2]),
    Slot::Tool(TOOLS[3]),
    Slot::Tool(TOOLS[4]),
    Slot::Tool(TOOLS[5]),
    Slot::Tool(TOOLS[6]),
    Slot::Tool(TOOLS[7]),
    Slot::Tool(TOOLS[8]),
    Slot::Tool(TOOLS[9]),
    Slot::Tool(TOOLS[10]),
];

impl Slot {
    pub fn label(self) -> &'static str {
        match self {
            Slot::Snip => "Snip",
            Slot::Screen => "Capture screen",
            Slot::Text => "Copy text",
            Slot::Record => "Record",
            Slot::RecordStart => "Start / stop recording",
            Slot::ModeNext => "Switch capture mode",
            Slot::SnipRecord => "Switch snip / record",
            Slot::Edit => "Open in image editor",
            Slot::CopyText => "Switch to text / copy text",
            Slot::Tool(t) => t.label(),
        }
    }

    /// Position in `ALL_SLOTS`.
    pub fn index(self) -> usize {
        match self {
            Slot::Snip => 0,
            Slot::Screen => 1,
            Slot::Text => 2,
            Slot::Record => 3,
            Slot::RecordStart => 4,
            Slot::ModeNext => 5,
            Slot::SnipRecord => 6,
            Slot::Edit => 7,
            Slot::CopyText => 8,
            Slot::Tool(t) => 9 + TOOLS.iter().position(|x| *x == t).unwrap_or(0),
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
            Slot::Text => "text_hotkey",
            Slot::Record => "record_hotkey",
            Slot::RecordStart => "record_start_hotkey",
            Slot::ModeNext => "mode_key",
            Slot::SnipRecord => "snip_record_key",
            Slot::Edit => "edit_key",
            Slot::CopyText => "copy_text_key",
            Slot::Tool(t) => match t {
                Tool::Crop => "move_key",
                Tool::Select => "select_key",
                Tool::Pen => "pen_key",
                Tool::Highlighter => "highlighter_key",
                Tool::Arrow => "arrow_key",
                Tool::Line => "line_key",
                Tool::Rect => "rectangle_key",
                Tool::Ellipse => "ellipse_key",
                Tool::Text => "text_key",
                Tool::Counter => "step_key",
                Tool::Pixelate => "pixelate_key",
            },
        }
    }

    /// The shortcut text stored in `cfg` ("" = off).
    pub fn config_value(self, cfg: &Config) -> &str {
        slot_field!(self, cfg, &)
    }

    pub fn config_value_mut(self, cfg: &mut Config) -> &mut String {
        slot_field!(self, cfg, &mut)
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
    ImageEditor,
    Autostart,
    CheckUpdates,
}

/// A change requested from the settings UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// New shortcut for a slot; `None` turns it off.
    Hotkey(Slot, Option<Hotkey>),
    /// Every overlay key back to its default.
    ResetOverlayKeys,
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
    /// Every shortcut, by `Slot::index` (`None` = off).
    pub keys: [Option<Hotkey>; ALL_SLOTS.len()],
    /// Resolved folders, for display.
    pub folder: String,
    pub recordings_folder: String,
    pub file_name: String,
    pub copy_image: bool,
    pub magnifier: bool,
    pub image_editor: bool,
    /// The language Windows' text recognition reads (`Some(None)`: none installed), once
    /// known (it is probed off the UI thread when the window opens).
    pub ocr_language: Option<Option<String>>,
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
    pub fn from_config(cfg: &Config, autostart: bool, screenclip: Option<bool>, update: UpdateState, ocr_language: Option<Option<String>>) -> Model {
        Model {
            keys: ALL_SLOTS.map(|s| s.hotkey_in(cfg)),
            folder: cfg.save_dir().display().to_string(),
            recordings_folder: cfg.recordings_dir().display().to_string(),
            file_name: cfg.file_name.clone(),
            copy_image: cfg.copy_image_data,
            magnifier: cfg.magnifier,
            image_editor: cfg.image_editor,
            ocr_language,
            autostart,
            screenclip,
            check_updates: cfg.check_updates,
            update,
            dim: cfg.dim,
            toast_seconds: cfg.toast_seconds,
        }
    }

    pub fn hotkey(&self, slot: Slot) -> Option<Hotkey> {
        self.keys[slot.index()]
    }

    /// Whether the slot's shortcut differs from what a fresh install has.
    pub fn is_custom(&self, slot: Slot) -> bool {
        self.hotkey(slot) != slot.default_hotkey()
    }

    /// Whether any overlay key differs from its default.
    pub fn any_overlay_custom(&self) -> bool {
        ALL_SLOTS.into_iter().filter(|s| !s.is_global()).any(|s| self.is_custom(s))
    }

    pub fn toggle(&self, f: Field) -> bool {
        match f {
            Field::CopyImage => self.copy_image,
            Field::Magnifier => self.magnifier,
            Field::ImageEditor => self.image_editor,
            Field::Autostart => self.autostart,
            Field::CheckUpdates => self.check_updates,
        }
    }

    pub fn set_toggle(&mut self, f: Field, v: bool) {
        match f {
            Field::CopyImage => self.copy_image = v,
            Field::Magnifier => self.magnifier = v,
            Field::ImageEditor => self.image_editor = v,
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
        assert_eq!(ALL_SLOTS.iter().filter(|s| s.is_global()).count(), SLOTS.len());
        for (i, slot) in ALL_SLOTS.into_iter().enumerate() {
            assert_eq!(slot.index(), i);
        }
        assert_eq!(Slot::Tool(Tool::Pen).default_hotkey(), hotkey::parse("P").ok());
        assert!(TOOLS.iter().all(|t| Slot::Tool(*t).default_hotkey().is_some()));
        let mut cfg = Config::default();
        let m = Model::from_config(&cfg, false, None, UpdateState::Idle, None);
        assert!(!m.any_overlay_custom());
        cfg.mode_key = String::new();
        cfg.hotkey = "F16".into();
        let m = Model::from_config(&cfg, false, None, UpdateState::Idle, None);
        assert!(m.is_custom(Slot::ModeNext) && m.is_custom(Slot::Snip) && !m.is_custom(Slot::Tool(Tool::Pen)));
        assert!(m.any_overlay_custom());
        cfg.mode_key = "Tab".into();
        let m = Model::from_config(&cfg, false, None, UpdateState::Idle, None);
        assert!(!m.any_overlay_custom(), "a changed global shortcut is not an overlay key");
    }

    #[test]
    fn slot_rules() {
        let tab = hotkey::parse("Tab").unwrap();
        assert!(Slot::ModeNext.check(&tab).is_ok());
        assert!(Slot::Snip.check(&tab).is_err());
    }
}
