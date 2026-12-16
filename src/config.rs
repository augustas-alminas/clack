//! User configuration (`%APPDATA%\clack\config.toml`) and small persisted UI state
//! (`state.toml`, last used tool/color/size).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use windows::Win32::UI::Shell::{FOLDERID_Pictures, FOLDERID_RoamingAppData, FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

use crate::annot::Tool;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Global hotkey, e.g. "Win+Shift+A", "Ctrl+Alt+S", "PrintScreen". Empty = off.
    pub hotkey: String,
    /// Global hotkey that saves and copies the monitor under the cursor, no overlay.
    /// Empty = off.
    pub screen_hotkey: String,
    /// Global hotkey that opens the overlay in Text mode (copy the text in an area).
    /// Empty = off.
    pub text_hotkey: String,
    /// Global hotkey that shows / hides the recording area picker (while recording: stop and
    /// discard). Empty = off.
    pub record_hotkey: String,
    /// Global hotkey that starts recording the picked area (while recording: stop and keep).
    /// Empty = off.
    pub record_start_hotkey: String,
    /// Key inside the overlay that cycles Area → Window → Screen (with Shift: backwards).
    /// Empty = off.
    pub mode_key: String,
    /// Key inside the overlay that switches between snipping and recording. Empty = off.
    pub snip_record_key: String,
    /// Key inside the overlay that opens the selection in the image editor. Empty = off.
    pub edit_key: String,
    /// Key inside the overlay that switches to Text mode, or copies the selected area's text.
    /// Empty = off.
    pub copy_text_key: String,
    /// Tool keys inside the overlay. Empty = off.
    pub move_key: String,
    pub select_key: String,
    pub pen_key: String,
    pub highlighter_key: String,
    pub arrow_key: String,
    pub line_key: String,
    pub rectangle_key: String,
    pub ellipse_key: String,
    pub text_key: String,
    pub step_key: String,
    pub pixelate_key: String,
    /// Folder screenshots are written to. Empty = Pictures\Clack.
    pub save_folder: String,
    /// Folder recordings (GIF, MP4) are written to. Empty = Videos\Clack.
    pub recordings_folder: String,
    /// File name pattern. Tokens: {date} {time} {w} {h}.
    pub file_name: String,
    /// Also place image pixels on the clipboard (PNG + DIB) next to the file.
    pub copy_image_data: bool,
    /// Show the pixel magnifier while selecting.
    pub magnifier: bool,
    /// Offer the image editor: the Edit button and key in the snip overlay, and "Edit clipboard
    /// image" / "Open image…" in the tray. Off by default; configs from before it stay off.
    pub image_editor: bool,
    /// Darkness of the area outside the selection (0..1).
    pub dim: f32,
    /// How long the "Copied" toast stays up, in seconds.
    pub toast_seconds: f32,
    /// Quietly check GitHub Releases for newer versions on startup (at most once per day).
    pub check_updates: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "Win+Shift+A".into(),
            screen_hotkey: String::new(),
            text_hotkey: String::new(),
            record_hotkey: String::new(),
            record_start_hotkey: String::new(),
            mode_key: "Tab".into(),
            snip_record_key: "Ctrl+R".into(),
            edit_key: "Ctrl+E".into(),
            copy_text_key: "Ctrl+T".into(),
            move_key: Tool::Crop.key().to_string(),
            select_key: Tool::Select.key().to_string(),
            pen_key: Tool::Pen.key().to_string(),
            highlighter_key: Tool::Highlighter.key().to_string(),
            arrow_key: Tool::Arrow.key().to_string(),
            line_key: Tool::Line.key().to_string(),
            rectangle_key: Tool::Rect.key().to_string(),
            ellipse_key: Tool::Ellipse.key().to_string(),
            text_key: Tool::Text.key().to_string(),
            step_key: Tool::Counter.key().to_string(),
            pixelate_key: Tool::Pixelate.key().to_string(),
            save_folder: String::new(),
            recordings_folder: String::new(),
            file_name: "Snip {date} {time}".into(),
            copy_image_data: true,
            magnifier: true,
            image_editor: false,
            dim: 0.5,
            toast_seconds: 1.0,
            check_updates: true,
        }
    }
}

const TEMPLATE: &str = r#"# Clack settings. Most options are easier to change in the Settings window (tray icon →
# Settings). Changes here are picked up automatically when this file is saved.

# Global shortcut that starts a snip. Modifiers: Ctrl, Alt, Shift, Win.
# Keys: A-Z, 0-9, F1-F24, PrintScreen, Space, Insert, Home, End, PageUp, PageDown, Pause, ...
# You can also trigger a snip from any tool with:  clack.exe --snip
# Leave empty to turn off.
hotkey = "Win+Shift+A"

# Global shortcut that saves and copies the monitor under the cursor, without the overlay.
# Leave empty to turn off.
screen_hotkey = ""

# Global shortcut that opens the overlay to copy the text in an area (text recognition by
# Windows, in the languages installed for it). Leave empty to turn off.
text_hotkey = ""

# Screen recording shortcuts. The first shows or hides the area picker (while recording, stops
# and discards); the second starts recording the selected area (while recording, stops and keeps).
# Leave empty to turn off.
record_hotkey = ""
record_start_hotkey = ""

# Keys inside the overlay. The first cycles Area, Window and Screen (add Shift to go back);
# the second switches between snipping and recording; the third opens the image editor; the
# fourth switches to copying text (with an area selected: copies its text).
# Leave empty to turn off.
mode_key = "Tab"
snip_record_key = "Ctrl+R"
edit_key = "Ctrl+E"
copy_text_key = "Ctrl+T"

# Tool keys inside the overlay. Leave empty to turn one off.
move_key = "V"
select_key = "S"
pen_key = "P"
highlighter_key = "H"
arrow_key = "A"
line_key = "L"
rectangle_key = "R"
ellipse_key = "E"
text_key = "T"
step_key = "N"
pixelate_key = "B"

# Where screenshots are saved. Leave empty for "Pictures\Clack".
save_folder = ""

# Where recordings (GIF, MP4) are saved. Leave empty for "Videos\Clack".
recordings_folder = ""

# Screenshot file name pattern (without extension). Tokens: {date} {time} {w} {h}
file_name = "Snip {date} {time}"

# Also copy raw image pixels alongside the PNG file so pasting works in browsers, chat apps,
# and Office.
copy_image_data = true

# Show the pixel magnifier next to the cursor while selecting.
magnifier = true

# Offer the image editor: an Edit button (and edit_key) in the snip toolbar, and
# "Edit clipboard image" / "Open image..." in the tray menu.
image_editor = false

# Darkness of the screen outside the selection (0.0 - 1.0).
dim = 0.5

# How long the "Copied" confirmation stays visible (seconds).
toast_seconds = 1.0

# Quietly check GitHub Releases for newer versions on startup (at most once a day).
check_updates = true
"#;

pub fn app_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| known_folder(&FOLDERID_RoamingAppData))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("clack")
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.toml")
}

fn state_path() -> PathBuf {
    app_dir().join("state.toml")
}

pub fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

impl Config {
    /// Loads the config, creating the commented template on first run.
    /// Returns the config and an error message if the file could not be parsed.
    pub fn load() -> (Config, Option<String>) {
        let path = config_path();
        if !path.exists() {
            let _ = std::fs::create_dir_all(app_dir());
            let _ = std::fs::write(&path, TEMPLATE);
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => match Config::parse(&text) {
                Ok(c) => (c, None),
                Err(e) => (Config::default(), Some(format!("config.toml: {e}"))),
            },
            Err(e) => (Config::default(), Some(format!("config.toml: {e}"))),
        }
    }

    /// Reads `config.toml` text, keeping values in range.
    fn parse(text: &str) -> Result<Config, String> {
        let mut c = toml::from_str::<Config>(text).map_err(|e| e.message().to_string())?;
        c.dim = c.dim.clamp(0.0, 0.95);
        c.toast_seconds = c.toast_seconds.clamp(0.4, 30.0);
        // Keys added in later versions keep any existing user binding intact if there's a clash.
        let table = toml::from_str::<toml::Table>(text).ok();
        let has_select = table.as_ref().is_some_and(|t| t.contains_key("select_key"));
        if !has_select && c.overlay_keys_except("select_key").any(|k| k.trim().eq_ignore_ascii_case(c.select_key.trim())) {
            c.select_key.clear();
        }
        let has_edit = table.as_ref().is_some_and(|t| t.contains_key("edit_key"));
        if !has_edit && c.overlay_keys_except("edit_key").any(|k| k.trim().eq_ignore_ascii_case(c.edit_key.trim())) {
            c.edit_key.clear();
        }
        let has_copy_text = table.as_ref().is_some_and(|t| t.contains_key("copy_text_key"));
        if !has_copy_text && c.overlay_keys_except("copy_text_key").any(|k| k.trim().eq_ignore_ascii_case(c.copy_text_key.trim())) {
            c.copy_text_key.clear();
        }
        Ok(c)
    }

    /// All overlay keys except `skip`.
    fn overlay_keys_except<'a>(&'a self, skip: &'a str) -> impl Iterator<Item = &'a String> {
        [
            ("mode_key", &self.mode_key),
            ("snip_record_key", &self.snip_record_key),
            ("edit_key", &self.edit_key),
            ("copy_text_key", &self.copy_text_key),
            ("move_key", &self.move_key),
            ("select_key", &self.select_key),
            ("pen_key", &self.pen_key),
            ("highlighter_key", &self.highlighter_key),
            ("arrow_key", &self.arrow_key),
            ("line_key", &self.line_key),
            ("rectangle_key", &self.rectangle_key),
            ("ellipse_key", &self.ellipse_key),
            ("text_key", &self.text_key),
            ("step_key", &self.step_key),
            ("pixelate_key", &self.pixelate_key),
        ]
        .into_iter()
        .filter(move |(name, _)| *name != skip)
        .map(|(_, v)| v)
    }

    pub fn save_dir(&self) -> PathBuf {
        let s = self.save_folder.trim();
        if !s.is_empty() {
            return PathBuf::from(expand_env(s));
        }
        known_folder(&FOLDERID_Pictures)
            .unwrap_or_else(|| PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Pictures"))
            .join("Clack")
    }

    pub fn recordings_dir(&self) -> PathBuf {
        let s = self.recordings_folder.trim();
        if !s.is_empty() {
            return PathBuf::from(expand_env(s));
        }
        known_folder(&FOLDERID_Videos)
            .unwrap_or_else(|| PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Videos"))
            .join("Clack")
    }
}

/// Expands %VAR% references.
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(j) = after.find('%') {
            let name = &after[..j];
            match std::env::var(name) {
                Ok(v) if !name.is_empty() => out.push_str(&v),
                _ => {
                    out.push('%');
                    out.push_str(name);
                    out.push('%');
                }
            }
            rest = &after[j + 1..];
        } else {
            out.push('%');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Rewrites (or appends) a single top-level `key = value` line, preserving comments and layout.
pub fn set_config_value(key: &str, toml_value: &str) -> std::io::Result<()> {
    let path = config_path();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| TEMPLATE.to_string());
    let mut found = false;
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        let is_key = !found
            && t.starts_with(key)
            && t[key.len()..].trim_start().starts_with('=');
        if is_key {
            lines.push(format!("{key} = {toml_value}"));
            found = true;
        } else {
            lines.push(line.to_string());
        }
    }
    if !found {
        lines.push(format!("{key} = {toml_value}"));
    }
    let mut out = lines.join("\r\n");
    out.push_str("\r\n");
    write_atomic(&path, out.as_bytes())
}

/// TOML basic-string literal for a path or other free text.
pub fn toml_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp~");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    pub tool: String,
    pub color: usize,
    pub size: usize,
    /// Capture mode chosen in the overlay's mode bar: "area", "window" or "screen".
    pub mode: String,
    /// Frame rate chosen in the record bar.
    pub rec_fps: u32,
    /// Last export choices in the recording editor: "gif" or "mp4", frame rate per format,
    /// size ("auto", "100", "75", "50").
    pub export_format: String,
    pub gif_fps: u32,
    pub mp4_fps: u32,
    pub export_size: String,
    /// Last export format in the image editor: "png" or "jpg".
    pub img_format: String,
    /// Unix timestamp (seconds) of the last automatic update check.
    pub last_update_check: u64,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            tool: "arrow".into(),
            color: 0,
            size: 1,
            mode: "area".into(),
            rec_fps: 30,
            export_format: "gif".into(),
            gif_fps: 20,
            mp4_fps: 30,
            export_size: "auto".into(),
            img_format: "png".into(),
            last_update_check: 0,
        }
    }
}

impl UiState {
    pub fn load() -> UiState {
        std::fs::read_to_string(state_path())
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(t) = toml::to_string(self) {
            let _ = std::fs::create_dir_all(app_dir());
            let _ = write_atomic(&state_path(), t.as_bytes());
        }
    }

    /// Changes some fields of the stored state and saves it, leaving the others as stored
    /// (the overlay and the editor each keep their own part).
    pub fn update(f: impl FnOnce(&mut UiState)) {
        let mut s = UiState::load();
        f(&mut s);
        s.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_matches_defaults() {
        let t: Config = toml::from_str(TEMPLATE).unwrap();
        assert_eq!(t, Config::default());
        assert_eq!(Config::parse(TEMPLATE).unwrap(), Config::default());
    }

    #[test]
    fn select_key_never_takes_s_from_an_older_config() {
        // Written before the Select tool, with S on the pen: the pen keeps it.
        let c = Config::parse(r#"pen_key = "S""#).unwrap();
        assert_eq!((c.pen_key.as_str(), c.select_key.as_str()), ("S", ""));
        // S free: Select gets its default.
        assert_eq!(Config::parse(r#"pen_key = "Q""#).unwrap().select_key, "S");
        // Set on purpose (even to a clash, which the settings window reports): kept.
        let both = ["pen_key = \"S\"", "select_key = \"S\""].join("\n");
        assert_eq!(Config::parse(&both).unwrap().select_key, "S");
    }

    #[test]
    fn edit_key_never_takes_ctrl_e_from_an_older_config() {
        let c = Config::parse(r#"snip_record_key = "Ctrl+E""#).unwrap();
        assert_eq!((c.snip_record_key.as_str(), c.edit_key.as_str()), ("Ctrl+E", ""));
        assert_eq!(Config::parse(r#"pen_key = "Q""#).unwrap().edit_key, "Ctrl+E");
        let both = ["snip_record_key = \"Ctrl+E\"", "edit_key = \"Ctrl+E\""].join("\n");
        assert_eq!(Config::parse(&both).unwrap().edit_key, "Ctrl+E");
    }

    #[test]
    fn copy_text_key_never_takes_ctrl_t_from_an_older_config() {
        let c = Config::parse(r#"pen_key = "Ctrl+T""#).unwrap();
        assert_eq!((c.pen_key.as_str(), c.copy_text_key.as_str()), ("Ctrl+T", ""));
        assert_eq!(Config::parse(r#"pen_key = "Q""#).unwrap().copy_text_key, "Ctrl+T");
        // The global Copy text shortcut starts off.
        assert_eq!(Config::default().text_hotkey, "");
    }

    #[test]
    fn image_editor_is_off_unless_turned_on() {
        assert!(!Config::default().image_editor);
        // A config from before the setting existed stays off.
        assert!(!Config::parse(r#"magnifier = true"#).unwrap().image_editor);
        assert!(Config::parse("image_editor = true").unwrap().image_editor);
    }
}
