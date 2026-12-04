//! Hotkeys: parsing human readable strings ("Ctrl+Shift+S", "Win+PrintScreen", "F16") into
//! RegisterHotKey arguments, formatting them back, and the rules for recorded shortcuts.

use windows::Win32::UI::Input::KeyboardAndMouse::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub mods: HOT_KEY_MODIFIERS,
    pub vk: u32,
}

impl Hotkey {
    pub fn new(mods: HOT_KEY_MODIFIERS, vk: u32) -> Hotkey {
        Hotkey { mods: mods | MOD_NOREPEAT, vk }
    }

    pub fn has(&self, m: HOT_KEY_MODIFIERS) -> bool {
        self.mods.0 & m.0 != 0
    }

    /// The same key with Shift added or removed.
    pub fn with_shift_toggled(&self) -> Hotkey {
        Hotkey { mods: HOT_KEY_MODIFIERS(self.mods.0 ^ MOD_SHIFT.0), vk: self.vk }
    }

    /// Whether a key press inside one of our windows is this shortcut (Win is not looked at:
    /// overlay shortcuts never use it).
    pub fn matches(&self, vk: u32, ctrl: bool, shift: bool, alt: bool) -> bool {
        self.vk == vk && self.has(MOD_CONTROL) == ctrl && self.has(MOD_SHIFT) == shift && self.has(MOD_ALT) == alt
    }

    /// Checks a shortcut for use inside the snipping overlay, where the overlay's own keys
    /// (tools, colors, editing) must keep working.
    pub fn check_overlay(&self) -> Result<(), String> {
        if self.has(MOD_WIN) {
            return Err("Win shortcuts can't be used in the overlay. Use Ctrl, Alt or Shift.".into());
        }
        if let Some(what) = overlay_reserved(self) {
            return Err(format!("{} already {what} in the overlay.", self.text()));
        }
        Ok(())
    }

    /// Display parts in Windows order: Win, Ctrl, Alt, Shift, key.
    pub fn parts(&self) -> Vec<String> {
        let mut v = Vec::new();
        if self.has(MOD_WIN) {
            v.push("Win".to_string());
        }
        if self.has(MOD_CONTROL) {
            v.push("Ctrl".to_string());
        }
        if self.has(MOD_ALT) {
            v.push("Alt".to_string());
        }
        if self.has(MOD_SHIFT) {
            v.push("Shift".to_string());
        }
        v.push(key_name(self.vk));
        v
    }

    /// Canonical text, readable by `parse` ("Win+Shift+A").
    pub fn text(&self) -> String {
        self.parts().join("+")
    }

    /// Checks a freshly recorded shortcut. A bare (or Shift-only) typing key would swallow
    /// that key system-wide, so it needs Ctrl, Alt or Win.
    pub fn check_recorded(&self) -> Result<(), String> {
        let strong = self.has(MOD_CONTROL) || self.has(MOD_ALT) || self.has(MOD_WIN);
        if strong || standalone_ok(self.vk) {
            return Ok(());
        }
        let key = key_name(self.vk);
        if self.has(MOD_SHIFT) {
            Err(format!("Shift+{key} would block typing. Add Ctrl, Alt or Win."))
        } else {
            Err(format!("{key} alone would block typing. Add Ctrl, Alt or Win."))
        }
    }
}

/// What a fixed overlay key does, if `hk` is one (see `overlay.rs`, `on_key`).
fn overlay_reserved(hk: &Hotkey) -> Option<&'static str> {
    let ctrl = hk.has(MOD_CONTROL);
    let alt = hk.has(MOD_ALT);
    let k = VIRTUAL_KEY(hk.vk as u16);
    let plain = !ctrl && !alt; // Shift doesn't matter for these
    let colors = b'1' as u32..b'1' as u32 + crate::theme::PALETTE.len() as u32;
    match k {
        VK_ESCAPE => Some("closes"),
        VK_RETURN => Some("saves and copies"),
        VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN => Some("moves the selection"),
        VK_F4 if alt => Some("closes"),
        _ if plain && crate::annot::TOOLS.iter().any(|t| t.key() as u32 == hk.vk) => Some("picks a tool"),
        _ if plain && colors.contains(&hk.vk) => Some("picks a color"),
        _ if plain && (k == VK_OEM_4 || k == VK_OEM_6) => Some("changes the size"),
        VK_C if ctrl && !alt => Some("saves and copies"),
        VK_S if ctrl && !alt => Some("saves"),
        VK_Z | VK_Y if ctrl && !alt => Some("undoes or redoes"),
        VK_A if ctrl && !alt => Some("selects the screen"),
        _ => None,
    }
}

/// Keys that may be a hotkey without modifiers: they have no typing role.
pub fn standalone_ok(vk: u32) -> bool {
    let k = VIRTUAL_KEY(vk as u16);
    (VK_F1.0..=VK_F24.0).contains(&k.0)
        || matches!(
            k,
            VK_SNAPSHOT
                | VK_PAUSE
                | VK_SCROLL
                | VK_APPS
                | VK_BROWSER_BACK
                | VK_BROWSER_FORWARD
                | VK_BROWSER_REFRESH
                | VK_BROWSER_STOP
                | VK_BROWSER_SEARCH
                | VK_BROWSER_FAVORITES
                | VK_BROWSER_HOME
                | VK_LAUNCH_MAIL
                | VK_LAUNCH_MEDIA_SELECT
                | VK_LAUNCH_APP1
                | VK_LAUNCH_APP2
                | VK_MEDIA_PLAY_PAUSE
                | VK_MEDIA_NEXT_TRACK
                | VK_MEDIA_PREV_TRACK
                | VK_MEDIA_STOP
                | VK_VOLUME_MUTE
                | VK_VOLUME_DOWN
                | VK_VOLUME_UP
        )
}


pub fn parse(s: &str) -> Result<Hotkey, String> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut vk: Option<u32> = None;
    let parts: Vec<&str> = s.split('+').map(|p| p.trim()).collect();
    for (i, raw) in parts.iter().enumerate() {
        // Allow "+" itself as the final key: "Ctrl++" splits into ["Ctrl", "", ""].
        if raw.is_empty() {
            if i == parts.len() - 1 && vk.is_none() && parts.len() >= 2 {
                vk = Some(VK_OEM_PLUS.0 as u32);
                continue;
            }
            continue;
        }
        let p = raw.to_ascii_lowercase();
        match p.as_str() {
            "ctrl" | "control" | "ctl" => mods |= MOD_CONTROL,
            "alt" | "menu" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "windows" | "super" | "meta" | "cmd" => mods |= MOD_WIN,
            _ => {
                if vk.is_some() {
                    return Err(format!("hotkey \"{s}\" has more than one non-modifier key"));
                }
                vk = Some(key_code(&p).ok_or_else(|| format!("unknown key \"{raw}\" in hotkey \"{s}\""))?);
            }
        }
    }
    let vk = vk.ok_or_else(|| format!("hotkey \"{s}\" has no key"))?;
    Ok(Hotkey { mods: mods | MOD_NOREPEAT, vk })
}

/// Named keys: (canonical name, key). The first name for a key is the one `key_name` writes.
const NAMED: &[(&str, VIRTUAL_KEY)] = &[
    ("PrintScreen", VK_SNAPSHOT),
    ("Space", VK_SPACE),
    ("Tab", VK_TAB),
    ("Enter", VK_RETURN),
    ("Esc", VK_ESCAPE),
    ("Backspace", VK_BACK),
    ("Insert", VK_INSERT),
    ("Delete", VK_DELETE),
    ("Home", VK_HOME),
    ("End", VK_END),
    ("PageUp", VK_PRIOR),
    ("PageDown", VK_NEXT),
    ("Up", VK_UP),
    ("Down", VK_DOWN),
    ("Left", VK_LEFT),
    ("Right", VK_RIGHT),
    ("Pause", VK_PAUSE),
    ("ScrollLock", VK_SCROLL),
    ("CapsLock", VK_CAPITAL),
    ("NumLock", VK_NUMLOCK),
    ("Multiply", VK_MULTIPLY),
    ("Add", VK_ADD),
    ("Subtract", VK_SUBTRACT),
    ("Divide", VK_DIVIDE),
    ("Decimal", VK_DECIMAL),
    ("Apps", VK_APPS),
    ("BrowserBack", VK_BROWSER_BACK),
    ("BrowserForward", VK_BROWSER_FORWARD),
    ("BrowserRefresh", VK_BROWSER_REFRESH),
    ("BrowserStop", VK_BROWSER_STOP),
    ("BrowserSearch", VK_BROWSER_SEARCH),
    ("BrowserFavorites", VK_BROWSER_FAVORITES),
    ("BrowserHome", VK_BROWSER_HOME),
    ("LaunchMail", VK_LAUNCH_MAIL),
    ("LaunchMedia", VK_LAUNCH_MEDIA_SELECT),
    ("LaunchApp1", VK_LAUNCH_APP1),
    ("LaunchApp2", VK_LAUNCH_APP2),
    ("PlayPause", VK_MEDIA_PLAY_PAUSE),
    ("NextTrack", VK_MEDIA_NEXT_TRACK),
    ("PrevTrack", VK_MEDIA_PREV_TRACK),
    ("MediaStop", VK_MEDIA_STOP),
    ("VolumeMute", VK_VOLUME_MUTE),
    ("VolumeDown", VK_VOLUME_DOWN),
    ("VolumeUp", VK_VOLUME_UP),
];

/// Punctuation keys by their US-layout character.
const PUNCT: &[(char, VIRTUAL_KEY)] = &[
    ('`', VK_OEM_3),
    ('-', VK_OEM_MINUS),
    ('=', VK_OEM_PLUS),
    ('[', VK_OEM_4),
    (']', VK_OEM_6),
    ('\\', VK_OEM_5),
    (';', VK_OEM_1),
    ('\'', VK_OEM_7),
    (',', VK_OEM_COMMA),
    ('.', VK_OEM_PERIOD),
    ('/', VK_OEM_2),
];

/// Name of a key as `parse` reads it.
pub fn key_name(vk: u32) -> String {
    let k = VIRTUAL_KEY(vk as u16);
    if (b'A' as u32..=b'Z' as u32).contains(&vk) || (b'0' as u32..=b'9' as u32).contains(&vk) {
        return (vk as u8 as char).to_string();
    }
    if (VK_F1.0..=VK_F24.0).contains(&k.0) {
        return format!("F{}", k.0 - VK_F1.0 + 1);
    }
    if (VK_NUMPAD0.0..=VK_NUMPAD9.0).contains(&k.0) {
        return format!("Num{}", k.0 - VK_NUMPAD0.0);
    }
    if let Some((c, _)) = PUNCT.iter().find(|(_, v)| *v == k) {
        return c.to_string();
    }
    if let Some((n, _)) = NAMED.iter().find(|(_, v)| *v == k) {
        return (*n).to_string();
    }
    format!("VK{vk:02X}")
}

fn key_code(p: &str) -> Option<u32> {
    let b = p.as_bytes();
    if b.len() == 1 {
        let c = b[0];
        if c.is_ascii_alphabetic() {
            return Some(c.to_ascii_uppercase() as u32);
        }
        if c.is_ascii_digit() {
            return Some(c as u32);
        }
        let shifted = match c {
            b'~' => b'`',
            b'_' => b'-',
            b'{' => b'[',
            b'}' => b']',
            b'|' => b'\\',
            b':' => b';',
            b'"' => b'\'',
            b'<' => b',',
            b'>' => b'.',
            b'?' => b'/',
            c => c,
        } as char;
        return PUNCT.iter().find(|(ch, _)| *ch == shifted).map(|(_, v)| v.0 as u32);
    }
    if let Some(n) = p.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(VK_F1.0 as u32 + n - 1);
        }
    }
    if let Some(n) = p
        .strip_prefix("numpad")
        .or_else(|| p.strip_prefix("num"))
        .and_then(|n| n.parse::<u32>().ok())
    {
        if n <= 9 {
            return Some(VK_NUMPAD0.0 as u32 + n);
        }
    }
    if let Some(hex) = p.strip_prefix("vk") {
        if let Ok(v) = u32::from_str_radix(hex, 16) {
            if (1..=0xFE).contains(&v) {
                return Some(v);
            }
        }
    }
    if let Some((_, v)) = NAMED.iter().find(|(n, _)| n.eq_ignore_ascii_case(p)) {
        return Some(v.0 as u32);
    }
    let vk = match p {
        "prtsc" | "prtscn" | "print" | "snapshot" | "prtscr" => VK_SNAPSHOT,
        "spacebar" => VK_SPACE,
        "return" => VK_RETURN,
        "escape" => VK_ESCAPE,
        "ins" => VK_INSERT,
        "del" => VK_DELETE,
        "pgup" => VK_PRIOR,
        "pgdn" => VK_NEXT,
        "break" => VK_PAUSE,
        "plus" => VK_OEM_PLUS,
        "minus" => VK_OEM_MINUS,
        "menu key" | "context" => VK_APPS,
        "mediaplay" => VK_MEDIA_PLAY_PAUSE,
        _ => return None,
    };
    Some(vk.0 as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common() {
        let h = parse("Win+Shift+A").unwrap();
        assert_eq!(h.vk, 'A' as u32);
        assert_eq!(h.mods, MOD_WIN | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(parse("ctrl + alt + f5").unwrap().vk, VK_F5.0 as u32);
        assert_eq!(parse("PrintScreen").unwrap().vk, VK_SNAPSHOT.0 as u32);
        assert_eq!(parse("Ctrl++").unwrap().vk, VK_OEM_PLUS.0 as u32);
        assert!(parse("Ctrl+Shift").is_err());
        assert!(parse("Ctrl+Foo").is_err());
        assert!(parse("A+B").is_err());
    }

    #[test]
    fn special_keys() {
        let h = parse("F16").unwrap();
        assert_eq!(h.vk, VK_F16.0 as u32);
        assert_eq!(h.mods, MOD_NOREPEAT);
        assert_eq!(parse("vk7f").unwrap().vk, 0x7F);
        assert_eq!(parse("Ctrl+VKE2").unwrap().vk, 0xE2);
        assert_eq!(parse("playpause").unwrap().vk, VK_MEDIA_PLAY_PAUSE.0 as u32);
    }

    #[test]
    fn round_trips() {
        for s in [
            "Win+Shift+A",
            "F16",
            "Ctrl+Alt+F24",
            "Win+Ctrl+Alt+Shift+PrintScreen",
            "Ctrl+;",
            "Alt+=",
            "Ctrl+Num5",
            "Shift+F13",
            "Ctrl+VKE2",
            "VolumeUp",
            "Win+Space",
        ] {
            let h = parse(s).unwrap();
            assert_eq!(h.text(), s, "round trip of {s}");
            assert_eq!(parse(&h.text()).unwrap(), h);
        }
        // Shifted punctuation names map to the same key.
        assert_eq!(parse("Ctrl+:").unwrap().text(), "Ctrl+;");
        // Modifier order is normalized.
        assert_eq!(parse("shift+win+a").unwrap().text(), "Win+Shift+A");
    }

    #[test]
    fn recorded_rules() {
        assert!(parse("F16").unwrap().check_recorded().is_ok());
        assert!(parse("Shift+F16").unwrap().check_recorded().is_ok());
        assert!(parse("PrintScreen").unwrap().check_recorded().is_ok());
        assert!(parse("Win+A").unwrap().check_recorded().is_ok());
        assert!(parse("Ctrl+Space").unwrap().check_recorded().is_ok());
        assert!(parse("A").unwrap().check_recorded().is_err());
        assert!(parse("Shift+A").unwrap().check_recorded().is_err());
        assert!(parse("Space").unwrap().check_recorded().is_err());
        assert!(parse("Shift+Num5").unwrap().check_recorded().is_err());
    }

    #[test]
    fn overlay_rules() {
        for ok in ["Tab", "Ctrl+R", "Space", "M", "Shift+M", "Alt+A", "Ctrl+Shift+R", "F2", "9"] {
            assert!(parse(ok).unwrap().check_overlay().is_ok(), "{ok} should be allowed");
        }
        for bad in ["R", "Shift+R", "1", "8", "[", "Esc", "Enter", "Shift+Left", "Ctrl+C", "Ctrl+Shift+Z", "Ctrl+A", "Alt+F4", "Win+R"] {
            assert!(parse(bad).unwrap().check_overlay().is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn matching() {
        let tab = parse("Tab").unwrap();
        assert!(tab.matches(VK_TAB.0 as u32, false, false, false));
        assert!(!tab.matches(VK_TAB.0 as u32, false, true, false));
        assert!(tab.with_shift_toggled().matches(VK_TAB.0 as u32, false, true, false));
        let r = parse("Ctrl+R").unwrap();
        assert!(r.matches(b'R' as u32, true, false, false));
        assert!(!r.matches(b'R' as u32, true, false, true));
    }
}
