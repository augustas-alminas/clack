//! The settings window: a normal top-level window with the Windows 11 look (Mica backdrop,
//! light/dark and accent color from the system), drawn with Direct2D on the shared device
//! like the rest of the app, so it opens instantly from the resident process.
//!
//! Split: `model` holds what is shown and the `Edit`s the UI can request (the app applies
//! and persists them), `fluent` the theme and control drawing, `textbox` the text editing
//! logic, `recorder` the shortcut capture. This file is the window: layout, input, paint.

pub(crate) mod fluent;
pub mod model;
mod recorder;
pub(crate) mod textbox;

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Instant;

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::annot::TOOLS;
use crate::gfx::{layout_size, Gfx, Surface, W_REGULAR, W_SEMIBOLD};
use crate::hotkey::Hotkey;
use crate::icons::Icon;
use crate::updater::UpdateState;
use crate::util::{ease_out_cubic, hiword, loword, utf16, Color, Pt, Rect};
use fluent::{State, Theme};
pub use model::{Edit, Field, Folder, Model, Slot, ALL_SLOTS, SLOTS};
use textbox::TextBox;

pub use recorder::WM_REC;

const TIMER_CARET: usize = 1;
const TIMER_COMMIT: usize = 2;
const TIMER_REC: usize = 3;
const TIMER_RESET: usize = 4;
const REC_TIMEOUT_MS: u32 = 15_000;
/// How long "Reset all" waits for the confirming second click.
const RESET_CONFIRM_MS: u32 = 4_000;

/// Client size the window opens with (96-DPI pixels) and its minimum.
const OPEN_W: f32 = 700.0;
const MIN_W: f32 = 560.0;
const MIN_H: f32 = 360.0;
const PAD: f32 = 24.0;
const MAX_CONTENT_W: f32 = 1000.0;
const TOGGLE_ANIM: f32 = 0.16;

const WINDOW_STYLE: WINDOW_STYLE = WS_OVERLAPPEDWINDOW;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum Id {
    Hotkey(Slot),
    Clear(Slot),
    /// Back to the slot's default.
    Reset(Slot),
    ResetAll,
    /// A card that opens another page, and the breadcrumb back to the main one.
    Open(View),
    Back,
    OpenFolder(Folder),
    ChangeFolder(Folder),
    FileName,
    Toggle(Field),
    Dim,
    Toast,
    UpdateAction,
    Screenclip,
    ConfigLink,
}


/// The page the window shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum View {
    Main,
    OverlayKeys,
}

impl View {
    fn title(self) -> &'static str {
        match self {
            View::Main => "Settings",
            View::OverlayKeys => "Overlay keys",
        }
    }
}

/// Page change animation (drill in / back), seconds.
const NAV_ANIM: f32 = 0.2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Line {
    /// Secondary text, wraps.
    Normal,
    /// Primary text, one line, ellipsis at the end.
    Strong,
    /// Secondary text, one line, path ellipsis keeping the tail.
    Path,
    Error,
    Accent,
}

struct CardItem {
    r: Rect,
    /// The whole card is this control (it opens a page).
    link: Option<Id>,
    icon: Icon,
    title: String,
    title_at: Pt,
    title_w: f32,
    lines: Vec<(String, Line, Pt, f32)>,
}

struct Ctl {
    id: Id,
    /// Hit and draw rectangle (content coordinates).
    r: Rect,
    /// Secondary rect: toggle switch / slider track / text area.
    part: Rect,
}

#[derive(Default)]
struct Page {
    height: f32,
    title_at: Pt,
    /// Sub-pages: breadcrumb chevron centre and where the page's own title goes (the
    /// "Settings" part is the `Back` control).
    crumb: Option<(Pt, Pt)>,
    sections: Vec<(String, Pt)>,
    cards: Vec<CardItem>,
    ctls: Vec<Ctl>,
    version_r: Rect,
}

enum Drag {
    None,
    Slider(Id),
    Text,
    Scrollbar { grab: f32 },
}

/// Cached DirectWrite layouts (keyed by text, size, weight, width and mode).
#[derive(Default)]
struct Texts {
    map: HashMap<(String, u32, i32, u32, u8), IDWriteTextLayout>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Line = 0,
    Wrap = 1,
    Ellipsis = 2,
    Path = 3,
}

impl Texts {
    #[allow(clippy::too_many_arguments)]
    fn get(&mut self, g: &Gfx, s: &str, size: f32, weight: DWRITE_FONT_WEIGHT, display: bool, max_w: f32, mode: Mode) -> IDWriteTextLayout {
        let key = (s.to_string(), (size * 8.0).round() as u32 | ((display as u32) << 31), weight.0, max_w.round().max(0.0) as u32, mode as u8);
        if let Some(l) = self.map.get(&key) {
            return l.clone();
        }
        if self.map.len() > 600 {
            self.map.clear();
        }
        let fmt = g.format(size, weight, display);
        let width = if mode == Mode::Line { 100_000.0 } else { max_w.max(1.0) };
        let l = unsafe { g.dwrite.CreateTextLayout(&utf16(s), &fmt, width, 100_000.0).expect("CreateTextLayout") };
        unsafe {
            match mode {
                Mode::Line => {}
                Mode::Wrap => {
                    let _ = l.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
                }
                Mode::Ellipsis | Mode::Path => {
                    let trimming = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: if mode == Mode::Path { '\\' as u32 } else { 0 },
                        delimiterCount: if mode == Mode::Path { 2 } else { 0 },
                    };
                    if let Ok(sign) = g.dwrite.CreateEllipsisTrimmingSign(&fmt) {
                        let _ = l.SetTrimming(&trimming, &sign);
                    }
                }
            }
        }
        self.map.insert(key, l.clone());
        l
    }
}

pub struct SettingsWindow {
    pub hwnd: HWND,
    surface: Option<Surface>,
    pub visible: bool,
    placed: bool,
    dpi: u32,
    theme: Theme,
    mica: bool,
    model: Model,
    errors: HashMap<Slot, String>,
    page: Page,
    dirty: bool,
    size: (u32, u32),
    scroll: f32,
    scroll_target: f32,
    last_frame: Instant,
    mouse: Pt,
    tracking: bool,
    hover: Option<Id>,
    hover_scrollbar: bool,
    pressed: Option<Id>,
    focus: Option<Id>,
    focus_visible: bool,
    has_focus: bool,
    toggle_anim: Vec<(Field, f32, Instant)>,
    text: TextBox,
    text_scroll: f32,
    caret_on: bool,
    recording: Option<Slot>,
    rec_mods: HOT_KEY_MODIFIERS,
    /// "Reset all" was clicked once and waits for the confirming click.
    reset_armed: bool,
    view: View,
    /// Main page scroll position while a sub-page is open.
    main_scroll: f32,
    /// Page change animation start and direction (1 = drilling in, -1 = back).
    nav: Option<(Instant, f32)>,
    drag: Drag,
    texts: RefCell<Texts>,
    out: Vec<Edit>,
    icons: Option<(HICON, HICON)>,
}

fn now() -> Instant {
    Instant::now()
}

impl SettingsWindow {
    pub fn new(g: &Gfx, hwnd: HWND, model: Model) -> Result<SettingsWindow> {
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let text = TextBox::new(&model.file_name, 120, Some(model::allowed_in_file_name));
        let mut w = SettingsWindow {
            hwnd,
            surface: Some(Surface::new(g, hwnd, 8, 8)?),
            visible: false,
            placed: false,
            dpi,
            theme: Theme::system(),
            mica: false,
            model,
            errors: HashMap::new(),
            page: Page::default(),
            dirty: true,
            size: (8, 8),
            scroll: 0.0,
            scroll_target: 0.0,
            last_frame: now(),
            mouse: Pt::new(-1.0, -1.0),
            tracking: false,
            hover: None,
            hover_scrollbar: false,
            pressed: None,
            focus: None,
            focus_visible: false,
            has_focus: false,
            toggle_anim: Vec::new(),
            text,
            text_scroll: 0.0,
            caret_on: true,
            recording: None,
            rec_mods: HOT_KEY_MODIFIERS(0),
            reset_armed: false,
            view: View::Main,
            main_scroll: 0.0,
            nav: None,
            drag: Drag::None,
            texts: RefCell::new(Texts::default()),
            out: Vec::new(),
            icons: None,
        };
        w.apply_window_theme();
        w.set_icons();
        Ok(w)
    }

    fn s(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    // ------------------------------------------------------------------ app interface

    /// Shows (or re-activates) the window with fresh values.
    pub fn show(&mut self, g: &Gfx, model: Model) {
        self.sync(model);
        if !self.placed {
            self.place(g);
            self.placed = true;
        }
        unsafe {
            self.dpi = GetDpiForWindow(self.hwnd).max(96);
            if IsIconic(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_RESTORE);
            }
        }
        self.on_size(g);
        self.render(g);
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            crate::overlay::force_foreground(self.hwnd);
        }
        self.visible = true;
        self.has_focus = unsafe { GetFocus() } == self.hwnd;
    }

    pub fn hide(&mut self, g: &Gfx) {
        self.commit_text();
        self.stop_recording();
        self.disarm_reset();
        if self.view != View::Main {
            // Open on the main page next time.
            self.view = View::Main;
            self.scroll = self.main_scroll;
            self.scroll_target = self.main_scroll;
            self.nav = None;
            self.focus = None;
            self.dirty = true;
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_CARET);
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
        self.drag = Drag::None;
        self.pressed = None;
        if let Some(sf) = &mut self.surface {
            sf.trim(g);
            self.size = (8, 8);
        }
    }

    /// New values from the app (after an edit, or the config file changed).
    pub fn sync(&mut self, model: Model) {
        let editing = self.focus == Some(Id::FileName) && self.has_focus;
        if !editing && self.text.text() != model.file_name {
            self.text.set_text(&model.file_name);
        }
        let mut model = model;
        // Values still being edited here win over the stored ones.
        if editing {
            model.file_name = self.model.file_name.clone();
        }
        match self.drag {
            Drag::Slider(Id::Dim) => model.dim = self.model.dim,
            Drag::Slider(Id::Toast) => model.toast_seconds = self.model.toast_seconds,
            _ => {}
        }
        self.model = model;
        self.relayout();
    }

    /// The GPU device was recreated: rebuild the swap chain.
    pub fn reset_device(&mut self, g: &Gfx) {
        self.surface = Surface::new(g, self.hwnd, 8, 8).ok();
        self.size = (8, 8);
        if self.visible {
            self.on_size(g);
        }
    }

    /// Result of a hotkey edit: `Err` keeps the old shortcut and shows why.
    pub fn hotkey_result(&mut self, slot: Slot, r: std::result::Result<(), String>) {
        match r {
            Ok(()) => {
                self.errors.remove(&slot);
            }
            Err(e) => {
                self.errors.insert(slot, e);
            }
        }
        self.relayout();
    }

    // ------------------------------------------------------------------ window setup

    fn apply_window_theme(&mut self) {
        unsafe {
            let dark: windows::core::BOOL = self.theme.dark.into();
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const _,
                std::mem::size_of::<windows::core::BOOL>() as u32,
            );
            let backdrop = DWMSBT_MAINWINDOW;
            self.mica = std::env::var_os("CLACK_NO_MICA").is_none()
                && DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    &backdrop as *const _ as *const _,
                    std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
                )
                .is_ok();
            if self.mica {
                let m = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
                let _ = DwmExtendFrameIntoClientArea(self.hwnd, &m);
            }
        }
    }

    fn set_icons(&mut self) {
        let s = self.s();
        let small = crate::tray::make_icon((16.0 * s).round() as u32);
        let big = crate::tray::make_icon((32.0 * s).round() as u32);
        unsafe {
            SendMessageW(self.hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(small.0 as isize)));
            SendMessageW(self.hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(big.0 as isize)));
            if let Some((a, b)) = self.icons.replace((small, big)) {
                let _ = DestroyIcon(a);
                let _ = DestroyIcon(b);
            }
        }
    }

    /// First open: centered on the monitor under the cursor, tall enough for the page
    /// (but not taller than most of the work area).
    fn place(&mut self, g: &Gfx) {
        unsafe {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(mon, &mut mi).as_bool() {
                return;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            self.dpi = dx.max(96);
            let s = self.s();
            let work = mi.rcWork;
            let cw = (OPEN_W * s).round();
            self.size = (cw as u32, 600);
            self.texts.borrow_mut().map.clear();
            let page_h = self.build(g, cw).height;
            let max_h = ((work.bottom - work.top) as f32 * 0.86).round();
            let ch = page_h.min(max_h).max(MIN_H * s);
            let mut rc = RECT { left: 0, top: 0, right: cw as i32, bottom: ch as i32 };
            let _ = AdjustWindowRectExForDpi(&mut rc, WINDOW_STYLE, false, WINDOW_EX_STYLE(0), self.dpi);
            let (ww, wh) = (rc.right - rc.left, rc.bottom - rc.top);
            let x = work.left + ((work.right - work.left) - ww) / 2;
            let y = work.top + ((work.bottom - work.top) - wh) / 2;
            let _ = SetWindowPos(self.hwnd, None, x, y.max(work.top), ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
            self.dpi = GetDpiForWindow(self.hwnd).max(96);
        }
        self.set_icons();
    }

    fn on_size(&mut self, g: &Gfx) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let (w, h) = ((rc.right - rc.left).max(1) as u32, (rc.bottom - rc.top).max(1) as u32);
        self.size = (w, h);
        if let Some(sf) = &mut self.surface {
            let _ = sf.resize(g, w, h);
        }
        self.relayout();
    }

    /// Marks the layout stale; it is rebuilt before the next paint or input.
    fn relayout(&mut self) {
        self.dirty = true;
        self.invalidate();
    }

    fn ensure_layout(&mut self, g: &Gfx) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        self.page = self.build(g, self.size.0 as f32);
        self.scroll_target = self.scroll_target.clamp(0.0, self.max_scroll());
        self.scroll = self.scroll.clamp(0.0, self.max_scroll());
    }

    fn max_scroll(&self) -> f32 {
        (self.page.height - self.size.1 as f32).max(0.0)
    }

    fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    // ------------------------------------------------------------------ text helpers

    fn layout(&self, g: &Gfx, s: &str, size: f32, weight: DWRITE_FONT_WEIGHT, max_w: f32, mode: Mode) -> IDWriteTextLayout {
        self.texts.borrow_mut().get(g, s, size, weight, false, max_w, mode)
    }

    fn text_w(&self, g: &Gfx, s: &str, size: f32, weight: DWRITE_FONT_WEIGHT) -> f32 {
        layout_size(&self.layout(g, s, size, weight, 0.0, Mode::Line)).0
    }

    // ------------------------------------------------------------------ layout


    /// A shortcut row's text: its error, the recording hint, or `normal` (none if empty).
    fn hk_desc(&self, slot: Slot, normal: &str) -> Vec<(String, Line)> {
        if let Some(e) = self.errors.get(&slot) {
            vec![(e.clone(), Line::Error)]
        } else if self.recording == Some(slot) {
            vec![("Press the keys you want · Esc cancels · Backspace turns it off".into(), Line::Accent)]
        } else if normal.is_empty() {
            Vec::new()
        } else {
            vec![(normal.into(), Line::Normal)]
        }
    }

    fn rows(&self) -> Vec<(&'static str, Vec<Row>)> {
        if self.view == View::OverlayKeys {
            return self.overlay_rows();
        }
        let m = &self.model;
        let hk_desc = |slot: Slot, normal: &str| self.hk_desc(slot, normal);
        let preview = model::file_name_preview(&self.text.text());
        let mut shortcuts = vec![Row::new(Icon::Crop, "Snip", hk_desc(Slot::Snip, "Freeze the screen, select an area, and annotate it"), Kind::Hotkey(Slot::Snip))];
        // Windows keeps Win+Shift+S for itself, but starts the default `ms-screenclip:` app on it.
        if let Some(default) = m.screenclip {
            let line = if default {
                "Opens Clack instead of Snipping Tool"
            } else {
                "Set MS-SCREENCLIP to Clack in Windows default apps"
            };
            shortcuts.push(Row::new(Icon::WinLogo, "Win+Shift+S", vec![(line.into(), Line::Normal)], Kind::Screenclip));
        }
        // Copy text: which language Windows reads, or how to get one.
        let mut text_desc = hk_desc(Slot::Text, "Select an area and copy the text in it");
        if !self.errors.contains_key(&Slot::Text) && self.recording != Some(Slot::Text) {
            match &m.ocr_language {
                Some(Some(lang)) => text_desc.push((format!("Reads {lang} · more in Windows language settings"), Line::Normal)),
                Some(None) => text_desc.push((
                    "No text recognition language: add one in Windows language settings".into(),
                    Line::Error,
                )),
                None => {}
            }
        }
        shortcuts.extend([
            Row::new(
                Icon::Monitor,
                "Capture screen",
                hk_desc(Slot::Screen, "Save and copy the monitor under the cursor without the overlay"),
                Kind::Hotkey(Slot::Screen),
            ),
            Row::new(Icon::TextScan, "Copy text", text_desc, Kind::Hotkey(Slot::Text)),
            Row::new(
                Icon::Video,
                "Record",
                hk_desc(Slot::Record, "Show or hide the area picker; while recording, stop and discard"),
                Kind::Hotkey(Slot::Record),
            ),
            Row::new(
                Icon::Play,
                "Start / stop recording",
                hk_desc(Slot::RecordStart, "Start recording the selected area; while recording, stop and keep it"),
                Kind::Hotkey(Slot::RecordStart),
            ),
        ]);
        shortcuts.push(Row::new(
            Icon::Keyboard,
            "Overlay keys",
            vec![("Keys for the tools, capture modes and snip / text / record inside the overlay".into(), Line::Normal)],
            Kind::Link(View::OverlayKeys),
        ));
        vec![
            ("Shortcuts", shortcuts),
            (
                "Saving",
                vec![
                    Row::new(Icon::Folder, "Screenshots folder", vec![(m.folder.clone(), Line::Path)], Kind::Folder(Folder::Screenshots)),
                    Row::new(
                        Icon::File,
                        "Screenshot file name",
                        vec![("Tokens: {date}, {time}, {w}, {h}".into(), Line::Normal), (preview, Line::Strong)],
                        Kind::FileName,
                    ),
                    Row::new(Icon::Video, "Recordings folder", vec![(m.recordings_folder.clone(), Line::Path)], Kind::Folder(Folder::Recordings)),
                ],
            ),
            (
                "Clipboard",
                vec![Row::new(
                    Icon::Copy,
                    "Also copy as image",
                    vec![("For pasting into browsers, chat apps and Office. The PNG file is copied either way.".into(), Line::Normal)],
                    Kind::Toggle(Field::CopyImage),
                )],
            ),
            (
                "Snipping overlay",
                vec![
                    Row::new(Icon::Search, "Magnifier", vec![("Pixel loupe next to the cursor while selecting".into(), Line::Normal)], Kind::Toggle(Field::Magnifier)),
                    Row::new(
                        Icon::Edit,
                        "Image editor",
                        vec![("Edit button in the snip toolbar, and Open image in the tray".into(), Line::Normal)],
                        Kind::Toggle(Field::ImageEditor),
                    ),

                    Row::new(Icon::Contrast, "Dim outside the selection", vec![("How dark the screen gets around your selection".into(), Line::Normal)], Kind::Slider(Id::Dim)),
                ],
            ),
            (
                "General",
                vec![
                    Row::new(Icon::Power, "Start with Windows", vec![("Run quietly in the tray after signing in".into(), Line::Normal)], Kind::Toggle(Field::Autostart)),
                    Row::new(Icon::Clock, "Confirmation toast", vec![("How long the \u{201C}Copied\u{201D} confirmation stays on screen".into(), Line::Normal)], Kind::Slider(Id::Toast)),
                ],
            ),
            (
                "Updates",
                vec![
                    Row::new(
                        Icon::Download,
                        "App updates",
                        self.update_lines(),
                        Kind::UpdateAction,
                    ),
                    Row::new(
                        Icon::Clock,
                        "Check automatically",
                        vec![("Check GitHub Releases quietly in the background".into(), Line::Normal)],
                        Kind::Toggle(Field::CheckUpdates),
                    ),
                ],
            ),
        ]
    }

    /// The "Overlay keys" page.
    fn overlay_rows(&self) -> Vec<(&'static str, Vec<Row>)> {
        let hk_desc = |slot: Slot, normal: &str| self.hk_desc(slot, normal);
        let mut capture = vec![
            Row::new(
                Icon::Area,
                "Switch capture mode",
                hk_desc(Slot::ModeNext, "Cycle Area, Window and Screen; add Shift to go back"),
                Kind::Hotkey(Slot::ModeNext),
            ),
            Row::new(
                Icon::Camera,
                "Switch snip / record",
                hk_desc(Slot::SnipRecord, "Switch between snipping and recording, keeping the selected area"),
                Kind::Hotkey(Slot::SnipRecord),
            ),
            Row::new(
                Icon::TextScan,
                "Switch to text / copy text",
                hk_desc(Slot::CopyText, "Switch to copying text; with an area selected, copy the text in it"),
                Kind::Hotkey(Slot::CopyText),
            ),
        ];
        // Only while the image editor is turned on (Settings › Snipping overlay).
        if self.model.image_editor {
            capture.push(Row::new(
                Icon::Edit,
                "Open in image editor",
                hk_desc(Slot::Edit, "Open the selected area in the image editor window"),
                Kind::Hotkey(Slot::Edit),
            ));
        }
        let tools = TOOLS.into_iter().map(|t| Row::new(t.icon(), t.label(), hk_desc(Slot::Tool(t), ""), Kind::Hotkey(Slot::Tool(t)))).collect();
        let reset = vec![Row::new(
            Icon::Undo,
            "Reset all overlay keys",
            vec![if self.reset_armed {
                ("Click again to put every key on this page back to its default".into(), Line::Accent)
            } else {
                ("Put every key on this page back to its default".into(), Line::Normal)
            }],
            Kind::ResetAll,
        )];
        vec![("Capture", capture), ("Tools", tools), ("Defaults", reset)]
    }

    fn update_lines(&self) -> Vec<(String, Line)> {
        match &self.model.update {
            UpdateState::Idle => vec![(format!("Installed version {}", env!("CARGO_PKG_VERSION")), Line::Normal)],
            UpdateState::Checking => vec![("Checking GitHub Releases…".into(), Line::Normal)],
            UpdateState::UpToDate => vec![(format!("Clack {} is up to date", env!("CARGO_PKG_VERSION")), Line::Normal)],
            UpdateState::Available { version, can_install } => {
                let msg = if *can_install {
                    format!("Version {version} is available (signed Ed25519 update)")
                } else {
                    format!("Version {version} is available on GitHub Releases")
                };
                vec![(msg, Line::Accent)]
            }
            UpdateState::Downloading { version, percent } => {
                vec![(format!("Downloading Clack {version}… {percent}%"), Line::Accent)]
            }
            UpdateState::Verifying { version } => {
                vec![(format!("Verifying signature for Clack {version}…"), Line::Accent)]
            }
            UpdateState::Error(e) => vec![(e.clone(), Line::Error)],
        }
    }

    fn update_button(&self) -> (&'static str, bool, bool) {
        // (label, enabled, accent)
        match &self.model.update {
            UpdateState::Idle | UpdateState::UpToDate => ("Check for updates", true, false),
            UpdateState::Checking => ("Checking…", false, false),
            UpdateState::Available { can_install: true, .. } => ("Install update", true, true),
            UpdateState::Available { can_install: false, .. } => ("Download…", true, true),
            UpdateState::Downloading { .. } => ("Downloading…", false, false),
            UpdateState::Verifying { .. } => ("Verifying…", false, false),
            UpdateState::Error(_) => ("Retry", true, false),
        }
    }

    fn build(&self, g: &Gfx, w: f32) -> Page {
        let s = self.s();
        let mut p = Page::default();
        let x0 = (PAD * s).round();
        let x1 = (w - PAD * s).min(x0 + MAX_CONTENT_W * s).round().max(x0 + 100.0);
        let mut y = (14.0 * s).round();
        p.title_at = Pt::new(x0, y);
        let (tw, th) = layout_size(&self.texts.borrow_mut().get(g, "Settings", 28.0 * s, W_SEMIBOLD, true, 0.0, Mode::Line));
        if self.view != View::Main {
            let back = Rect::xywh(x0, y, tw.ceil(), th);
            p.ctls.push(Ctl { id: Id::Back, r: back, part: back });
            let chevron = Pt::new((back.x1 + 18.0 * s).round(), back.cy() + 2.0 * s);
            p.crumb = Some((chevron, Pt::new((chevron.x + 18.0 * s).round(), y)));
        }
        y += th;
        for (si, (name, rows)) in self.rows().into_iter().enumerate() {
            y += if si == 0 { 14.0 * s } else { 26.0 * s };
            p.sections.push((name.to_string(), Pt::new(x0 + s, y.round())));
            y += 20.0 * s + 8.0 * s;
            for row in rows {
                let h = self.build_card(g, &mut p, row, x0, x1, y.round());
                y += h + 4.0 * s;
            }
            y -= 4.0 * s;
        }
        y += 24.0 * s;
        if self.view == View::Main {
            let link = "Open config.toml";
            let lw = self.text_w(g, link, 14.0 * s, W_REGULAR);
            let lr = Rect::xywh(x0, y.round(), lw, 20.0 * s);
            p.ctls.push(Ctl { id: Id::ConfigLink, r: lr, part: lr });
            p.version_r = Rect::new(x0, y.round(), x1, y.round() + 20.0 * s);
            y += 20.0 * s + 24.0 * s;
        }
        p.height = y.round();
        p
    }

    /// Lays out one settings card and its control. Returns its height.
    fn build_card(&self, g: &Gfx, p: &mut Page, row: Row, x0: f32, x1: f32, y: f32) -> f32 {
        let s = self.s();
        let pad = 16.0 * s;
        let ch = 32.0 * s;
        // Control size first: the text gets the rest.
        let cw = match row.kind {
            Kind::Hotkey(slot) => self.hotkey_box_w(g, slot) + self.hotkey_extras(slot).len() as f32 * 36.0 * s,
            Kind::Folder(_) => self.button_w(g, "Open") + 8.0 * s + self.button_w(g, "Change…"),
            Kind::FileName => 240.0 * s,
            Kind::Toggle(_) => self.text_w(g, "Off", 14.0 * s, W_REGULAR).max(self.text_w(g, "On", 14.0 * s, W_REGULAR)) + 12.0 * s + 40.0 * s,
            Kind::Slider(_) => 200.0 * s + 12.0 * s + 48.0 * s,
            Kind::UpdateAction => self.button_w(g, self.update_button().0),
            Kind::Screenclip => self.button_w(g, self.screenclip_button()),
            Kind::ResetAll => self.button_w(g, "Reset all").max(self.button_w(g, "Confirm reset")),
            Kind::Link(_) => {
                let note = if self.model.any_overlay_custom() { self.text_w(g, "Customized", 14.0 * s, W_REGULAR) + 16.0 * s } else { 0.0 };
                note + 16.0 * s
            }
        };
        let cx1 = x1 - pad;
        let cx0 = cx1 - cw;
        let tx = x0 + pad + 20.0 * s + 16.0 * s;
        let col = (cx0 - 16.0 * s - tx).max(60.0 * s);

        let title_l = self.layout(g, row.title, 14.0 * s, W_REGULAR, col, Mode::Ellipsis);
        let (title_w, th) = layout_size(&title_l);
        let mut lines = Vec::new();
        let mut content_h = th;
        for (text, kind) in &row.lines {
            let mode = match kind {
                Line::Normal | Line::Error | Line::Accent => Mode::Wrap,
                Line::Strong => Mode::Ellipsis,
                Line::Path => Mode::Path,
            };
            let l = self.layout(g, text, 12.0 * s, W_REGULAR, col, mode);
            let mut m = DWRITE_TEXT_METRICS::default();
            unsafe {
                let _ = l.GetMetrics(&mut m);
            }
            content_h += 2.0 * s;
            lines.push((text.clone(), *kind, content_h, m.height));
            content_h += m.height;
        }
        let min_h = if row.lines.is_empty() { 52.0 } else { 68.0 };
        let h = (min_h * s).max(content_h + 2.0 * 13.0 * s).round();
        let ty = y + ((h - content_h) * 0.5).round();
        let card_r = Rect::new(x0, y, x1, y + h);
        let lines = lines.into_iter().map(|(t, k, dy, _)| (t, k, Pt::new(tx, (ty + dy).round()), col)).collect();
        let link = match row.kind {
            Kind::Link(v) => Some(Id::Open(v)),
            _ => None,
        };
        p.cards.push(CardItem {
            r: card_r,
            link,
            icon: row.icon,
            title: row.title.to_string(),
            title_at: Pt::new(tx, ty),
            title_w: col.min(title_w),
            lines,
        });

        let cy = y + h * 0.5;
        let crect = |x: f32, w: f32| Rect::new(x, (cy - ch * 0.5).round(), x + w, (cy + ch * 0.5).round());
        match row.kind {
            Kind::Hotkey(slot) => {
                let bw = self.hotkey_box_w(g, slot);
                let box_r = crect(cx1 - bw, bw);
                let extras = self.hotkey_extras(slot);
                let n = extras.len() as f32;
                for (i, id) in extras.into_iter().enumerate() {
                    let r = crect(box_r.x0 - 36.0 * s * (n - i as f32), 32.0 * s);
                    p.ctls.push(Ctl { id, r, part: r });
                }
                p.ctls.push(Ctl { id: Id::Hotkey(slot), r: box_r, part: box_r });
            }
            Kind::Folder(f) => {
                let cw2 = self.button_w(g, "Change…");
                let ow = self.button_w(g, "Open");
                let change = crect(cx1 - cw2, cw2);
                let open = crect(change.x0 - 8.0 * s - ow, ow);
                p.ctls.push(Ctl { id: Id::OpenFolder(f), r: open, part: open });
                p.ctls.push(Ctl { id: Id::ChangeFolder(f), r: change, part: change });
            }
            Kind::FileName => {
                let r = crect(cx0, cw);
                p.ctls.push(Ctl { id: Id::FileName, r, part: r });
            }
            Kind::Toggle(f) => {
                let sw = Rect::new(cx1 - 40.0 * s, (cy - 10.0 * s).round(), cx1, (cy + 10.0 * s).round());
                let hit = Rect::new(cx0 - 4.0 * s, sw.y0 - 6.0 * s, cx1 + 2.0 * s, sw.y1 + 6.0 * s);
                p.ctls.push(Ctl { id: Id::Toggle(f), r: hit, part: sw });
            }
            Kind::Slider(id) => {
                let track = Rect::new(cx0 + 10.0 * s, cy - 10.0 * s, cx0 + 200.0 * s - 10.0 * s, cy + 10.0 * s);
                let hit = Rect::new(cx0, cy - 16.0 * s, cx0 + 200.0 * s, cy + 16.0 * s);
                p.ctls.push(Ctl { id, r: hit, part: track });
            }
            Kind::UpdateAction => {
                let r = crect(cx1 - cw, cw);
                p.ctls.push(Ctl { id: Id::UpdateAction, r, part: r });
            }
            Kind::Screenclip => {
                let r = crect(cx1 - cw, cw);
                p.ctls.push(Ctl { id: Id::Screenclip, r, part: r });
            }
            Kind::ResetAll => {
                let r = crect(cx1 - cw, cw);
                p.ctls.push(Ctl { id: Id::ResetAll, r, part: r });
            }
            Kind::Link(v) => {
                p.ctls.push(Ctl { id: Id::Open(v), r: card_r, part: Rect::new(cx0, card_r.y0, cx1, card_r.y1) });
            }
        }
        h
    }

    /// Small buttons left of a shortcut box, left to right: back to the default (when it
    /// differs and isn't simply "off", which Clear does), and Clear.
    fn hotkey_extras(&self, slot: Slot) -> Vec<Id> {
        let mut v = Vec::new();
        if self.recording == Some(slot) {
            return v;
        }
        if slot.default_hotkey().is_some() && self.model.is_custom(slot) {
            v.push(Id::Reset(slot));
        }
        if self.model.hotkey(slot).is_some() {
            v.push(Id::Clear(slot));
        }
        v
    }

    fn screenclip_button(&self) -> &'static str {
        if self.model.screenclip == Some(true) {
            "Change…"
        } else {
            "Set up…"
        }
    }

    fn button_w(&self, g: &Gfx, label: &str) -> f32 {
        let s = self.s();
        (self.text_w(g, label, 14.0 * s, W_REGULAR) + 24.0 * s).max(72.0 * s).round()
    }

    fn keycaps(&self, slot: Slot) -> Vec<String> {
        if self.recording == Some(slot) {
            let hk = Hotkey { mods: self.rec_mods, vk: 0 };
            let mut parts = hk.parts();
            parts.pop(); // the placeholder key
            return parts;
        }
        self.model.hotkey(slot).map(|h| h.parts()).unwrap_or_default()
    }

    fn keycap_w(&self, g: &Gfx, k: &str) -> f32 {
        let s = self.s();
        if k == "Win" {
            return (28.0 * s).round();
        }
        (self.text_w(g, k, 12.0 * s, W_SEMIBOLD) + 14.0 * s).max(26.0 * s).round()
    }

    fn hotkey_box_w(&self, g: &Gfx, slot: Slot) -> f32 {
        let s = self.s();
        let caps = self.keycaps(slot);
        let inner = if caps.is_empty() {
            let t = if self.recording == Some(slot) { "Press keys…" } else { "Not set" };
            self.text_w(g, t, 14.0 * s, W_REGULAR) + 6.0 * s
        } else {
            caps.iter().map(|k| self.keycap_w(g, k)).sum::<f32>() + 4.0 * s * (caps.len() as f32 - 1.0)
        };
        (5.0 * s + inner + 10.0 * s + 14.0 * s + 11.0 * s).max(170.0 * s).round()
    }

    // ------------------------------------------------------------------ painting

    fn render(&mut self, g: &Gfx) {
        self.ensure_layout(g);
        let dt = self.last_frame.elapsed().as_secs_f32().min(0.05);
        self.last_frame = now();
        // Smooth scrolling toward the target.
        let d = self.scroll_target - self.scroll;
        if d.abs() > 0.5 {
            self.scroll += d * (1.0 - (-dt * 20.0).exp());
        } else {
            self.scroll = self.scroll_target;
        }
        self.toggle_anim.retain(|(_, _, t)| t.elapsed().as_secs_f32() < TOGGLE_ANIM);
        if self.nav.is_some_and(|(t, _)| t.elapsed().as_secs_f32() >= NAV_ANIM) {
            self.nav = None;
        }
        let Some(mut sf) = self.surface.take() else { return };
        if sf.begin(g).is_ok() {
            self.draw(g);
            let _ = sf.end(g);
        }
        self.surface = Some(sf);
        if self.animating() {
            self.invalidate();
        }
    }

    fn animating(&self) -> bool {
        (self.scroll_target - self.scroll).abs() > 0.5 || !self.toggle_anim.is_empty() || self.nav.is_some()
    }

    fn state(&self, id: Id) -> State {
        if matches!(self.drag, Drag::Slider(d) if d == id) {
            return State { hover: true, pressed: true };
        }
        let hover = self.hover == Some(id) && (self.pressed.is_none() || self.pressed == Some(id));
        State { hover, pressed: hover && self.pressed == Some(id) }
    }

    fn toggle_pos(&self, f: Field) -> f32 {
        let target = if self.model.toggle(f) { 1.0 } else { 0.0 };
        if let Some((_, from, t)) = self.toggle_anim.iter().find(|(ff, _, _)| *ff == f) {
            let k = ease_out_cubic(t.elapsed().as_secs_f32() / TOGGLE_ANIM);
            return from + (target - from) * k;
        }
        target
    }

    fn slider_value(&self, id: Id) -> (f32, String) {
        match id {
            Id::Dim => {
                let (a, b) = model::DIM_RANGE;
                ((self.model.dim - a) / (b - a), format!("{:.0}%", self.model.dim * 100.0))
            }
            _ => {
                let (a, b) = model::TOAST_RANGE;
                ((self.model.toast_seconds - a) / (b - a), format!("{:.1} s", self.model.toast_seconds))
            }
        }
    }

    fn draw(&self, g: &Gfx) {
        let t = &self.theme;
        let s = self.s();
        g.clear(if self.mica { Color::hexa(0, 0.0) } else { t.bg });
        // A new page slides in a little and fades in (Windows 11 drill-in).
        let nav = self.nav.map(|(at, dir)| (ease_out_cubic(at.elapsed().as_secs_f32() / NAV_ANIM), dir));
        let dx = nav.map_or(0.0, |(k, dir)| ((1.0 - k) * 28.0 * s * dir).round());
        g.set_transform(Matrix3x2::translation(dx, -self.scroll.round()));
        if let Some((k, _)) = nav {
            g.push_opacity(k);
        }
        let view = Rect::new(0.0, self.scroll, self.size.0 as f32, self.scroll + self.size.1 as f32);

        match self.page.crumb {
            None => {
                let tl = self.texts.borrow_mut().get(g, "Settings", 28.0 * s, W_SEMIBOLD, true, 0.0, Mode::Line);
                g.draw_layout(&tl, self.page.title_at, t.text);
            }
            Some((chevron, at)) => {
                g.icon(Icon::ChevronRight, chevron, 20.0 * s, t.text2);
                let tl = self.texts.borrow_mut().get(g, self.view.title(), 28.0 * s, W_SEMIBOLD, true, 0.0, Mode::Line);
                g.draw_layout(&tl, at, t.text);
            }
        }
        for (name, at) in &self.page.sections {
            let l = self.layout(g, name, 14.0 * s, W_SEMIBOLD, 0.0, Mode::Line);
            g.draw_layout(&l, *at, t.text);
        }
        for c in &self.page.cards {
            if c.r.intersect(&view).is_none() {
                continue;
            }
            match c.link {
                Some(id) => fluent::link_card(g, t, c.r, self.state(id), s),
                None => fluent::card(g, t, c.r, s),
            }
            g.icon(c.icon, Pt::new(c.r.x0 + 16.0 * s + 10.0 * s, c.r.cy()), 20.0 * s, t.text);
            let l = self.layout(g, &c.title, 14.0 * s, W_REGULAR, c.title_w.max(1.0) + 1.0, Mode::Ellipsis);
            g.draw_layout(&l, c.title_at, t.text);
            for (text, kind, at, w) in &c.lines {
                let (mode, color) = match kind {
                    Line::Normal => (Mode::Wrap, t.text2),
                    Line::Strong => (Mode::Ellipsis, t.text),
                    Line::Path => (Mode::Path, t.text2),
                    Line::Error => (Mode::Wrap, t.critical),
                    Line::Accent => (Mode::Wrap, t.accent_text),
                };
                let l = self.layout(g, text, 12.0 * s, W_REGULAR, *w, mode);
                g.draw_layout(&l, *at, color);
            }
        }
        for c in &self.page.ctls {
            if c.r.intersect(&view).is_none() {
                continue;
            }
            self.draw_ctl(g, c);
        }
        if self.focus_visible && self.has_focus && self.recording.is_none() {
            if let Some(c) = self.focus.and_then(|f| self.page.ctls.iter().find(|c| c.id == f)) {
                let (r, rad) = match c.id {
                    Id::Toggle(_) => (c.part, c.part.h() * 0.5),
                    Id::Dim | Id::Toast => (c.r, fluent::RADIUS * s),
                    Id::ConfigLink | Id::Back => (c.r.inflate(2.0 * s), 2.0 * s),
                    _ => (c.r, fluent::RADIUS * s),
                };
                fluent::focus_ring(g, t, r, rad, s);
            }
        }
        if self.view == View::Main {
            // Footer version.
            let v = format!("Clack {}", env!("CARGO_PKG_VERSION"));
            let vl = self.layout(g, &v, 12.0 * s, W_REGULAR, 0.0, Mode::Line);
            let (vw, vh) = layout_size(&vl);
            let vr = self.page.version_r;
            g.draw_layout(&vl, Pt::new(vr.x1 - vw, (vr.cy() - vh * 0.5).round()), t.text3);
        }
        if nav.is_some() {
            g.pop_layer();
        }

        g.set_transform(Matrix3x2::identity());
        self.draw_scrollbar(g);
    }

    fn draw_ctl(&self, g: &Gfx, c: &Ctl) {
        let t = &self.theme;
        let s = self.s();
        let st = self.state(c.id);
        match c.id {
            Id::Hotkey(slot) => self.draw_hotkey(g, c.r, slot, st),
            Id::Clear(_) => fluent::subtle_icon_button(g, t, c.r, Icon::Close, st, s),
            Id::OpenFolder(_) => fluent::button(g, t, c.r, "Open", st, s),
            Id::ChangeFolder(_) => fluent::button(g, t, c.r, "Change…", st, s),
            Id::FileName => self.draw_textbox(g, c.r, st),
            Id::Toggle(f) => {
                let on = self.model.toggle(f);
                let label = if on { "On" } else { "Off" };
                let l = self.layout(g, label, 14.0 * s, W_REGULAR, 0.0, Mode::Line);
                let (lw, lh) = layout_size(&l);
                g.draw_layout(&l, Pt::new((c.part.x0 - 12.0 * s - lw).round(), (c.part.cy() - lh * 0.5).round()), t.text);
                fluent::toggle(g, t, c.part, self.toggle_pos(f), st, s);
            }
            Id::Dim | Id::Toast => {
                let (v, label) = self.slider_value(c.id);
                fluent::slider(g, t, c.part, v, st, s);
                let l = self.layout(g, &label, 14.0 * s, W_REGULAR, 0.0, Mode::Line);
                let (lw, lh) = layout_size(&l);
                g.draw_layout(&l, Pt::new((c.r.x1 + 12.0 * s + 48.0 * s - lw).round(), (c.r.cy() - lh * 0.5).round()), t.text);
            }
            Id::UpdateAction => {
                let (label, enabled, accent) = self.update_button();
                self.draw_action_button(g, c.r, label, st, enabled, accent);
            }
            Id::Reset(_) => fluent::subtle_icon_button(g, t, c.r, Icon::Undo, st, s),
            Id::ResetAll => {
                let label = if self.reset_armed { "Confirm reset" } else { "Reset all" };
                self.draw_action_button(g, c.r, label, st, self.model.any_overlay_custom(), self.reset_armed);
            }
            Id::Open(_) => {
                // The card itself is drawn with the other cards; here: note and chevron.
                g.icon(Icon::ChevronRight, Pt::new(c.part.x1 - 8.0 * s, c.r.cy()), 16.0 * s, t.text2);
                if self.model.any_overlay_custom() {
                    let l = self.layout(g, "Customized", 14.0 * s, W_REGULAR, 0.0, Mode::Line);
                    let (lw, lh) = layout_size(&l);
                    g.draw_layout(&l, Pt::new((c.part.x1 - 16.0 * s - 16.0 * s - lw).round(), (c.r.cy() - lh * 0.5).round()), t.text2);
                }
            }
            Id::Back => {
                let l = self.texts.borrow_mut().get(g, "Settings", 28.0 * s, W_SEMIBOLD, true, 0.0, Mode::Line);
                let color = if st.pressed { t.text3 } else if st.hover { t.text } else { t.text2 };
                g.draw_layout(&l, Pt::new(c.r.x0, c.r.y0), color);
            }
            Id::Screenclip => fluent::button(g, t, c.r, self.screenclip_button(), st, s),
            Id::ConfigLink => {
                let l = self.layout(g, "Open config.toml", 14.0 * s, W_REGULAR, 0.0, Mode::Line);
                let (_, lh) = layout_size(&l);
                let color = if st.pressed { t.accent_text.alpha(0.6) } else if st.hover { t.accent_text.alpha(0.8) } else { t.accent_text };
                let at = Pt::new(c.r.x0, (c.r.cy() - lh * 0.5).round());
                g.draw_layout(&l, at, color);
                if st.hover {
                    let y = (at.y + lh - 2.0 * s).round() + 0.5;
                    g.line(Pt::new(c.r.x0, y), Pt::new(c.r.x1, y), 1.0, color);
                }
            }
        }
    }

    /// A push button that can be the accent (primary) one or disabled.
    fn draw_action_button(&self, g: &Gfx, r: Rect, label: &str, st: State, enabled: bool, accent: bool) {
        let t = &self.theme;
        let s = self.s();
        if accent && enabled {
            let fill = if st.pressed {
                t.accent_pressed
            } else if st.hover {
                t.accent_hover
            } else {
                t.accent
            };
            g.fill_rrect(r, fluent::RADIUS * s, fill);
            let l = self.layout(g, label, 14.0 * s, W_SEMIBOLD, 0.0, Mode::Line);
            let (lw, lh) = layout_size(&l);
            g.draw_layout(&l, Pt::new((r.cx() - lw * 0.5).round(), (r.cy() - lh * 0.5).round()), t.on_accent);
        } else if enabled {
            fluent::button(g, t, r, label, st, s);
        } else {
            g.fill_rrect(r, fluent::RADIUS * s, t.control.alpha(0.55));
            g.stroke_rrect(r.inflate(-0.5), fluent::RADIUS * s, 1.0, t.stroke_top);
            let l = self.layout(g, label, 14.0 * s, W_REGULAR, 0.0, Mode::Line);
            let (lw, lh) = layout_size(&l);
            g.draw_layout(&l, Pt::new((r.cx() - lw * 0.5).round(), (r.cy() - lh * 0.5).round()), t.disabled);
        }
    }

    fn draw_hotkey(&self, g: &Gfx, r: Rect, slot: Slot, st: State) {
        let t = &self.theme;
        let s = self.s();
        let rec = self.recording == Some(slot);
        if rec {
            let rad = fluent::RADIUS * s;
            g.fill_rrect(r, rad, t.input_active);
            g.stroke_rrect(r.inflate(-0.5), rad - 0.5, 1.0, t.stroke_top);
            g.push_clip(Rect::new(r.x0, r.y1 - 2.0 * s, r.x1, r.y1));
            g.fill_rrect(r, rad, t.accent);
            g.pop_clip();
        } else {
            fluent::control_frame(g, t, r, st, s);
        }
        let caps = self.keycaps(slot);
        let mut x = r.x0 + 5.0 * s;
        let kh = 22.0 * s;
        let ky = (r.cy() - kh * 0.5).round();
        if caps.is_empty() {
            let text = if rec { "Press keys…" } else { "Not set" };
            let l = self.layout(g, text, 14.0 * s, W_REGULAR, 0.0, Mode::Line);
            let (_, lh) = layout_size(&l);
            g.draw_layout(&l, Pt::new(x + 6.0 * s, (r.cy() - lh * 0.5).round()), t.text3);
        }
        for k in &caps {
            let kw = self.keycap_w(g, k);
            let kr = Rect::xywh(x, ky, kw, kh);
            let (fill, fg) = if rec { (t.control_hover, t.text) } else { (t.accent, t.on_accent) };
            g.fill_rrect(kr, 3.0 * s, fill);
            if rec {
                g.stroke_rrect(kr.inflate(-0.5), 3.0 * s, 1.0, t.stroke_bottom);
            }
            if k == "Win" {
                g.icon(Icon::WinLogo, kr.center(), 13.0 * s, fg);
            } else {
                let l = self.layout(g, k, 12.0 * s, W_SEMIBOLD, 0.0, Mode::Line);
                let (lw, lh) = layout_size(&l);
                g.draw_layout(&l, Pt::new((kr.cx() - lw * 0.5).round(), (kr.cy() - lh * 0.5).round()), fg);
            }
            x += kw + 4.0 * s;
        }
        if !rec {
            g.icon(Icon::Pen, Pt::new(r.x1 - 11.0 * s - 7.0 * s, r.cy()), 14.0 * s, t.text2);
        }
    }

    fn text_rect(r: Rect, s: f32) -> Rect {
        Rect::new(r.x0 + 10.0 * s, r.y0, r.x1 - 8.0 * s, r.y1)
    }

    fn draw_textbox(&self, g: &Gfx, r: Rect, st: State) {
        let t = &self.theme;
        let s = self.s();
        let rad = fluent::RADIUS * s;
        let focused = self.focus == Some(Id::FileName) && self.has_focus;
        let fill = if focused {
            t.input_active
        } else if st.hover {
            t.control_hover
        } else {
            t.control
        };
        g.fill_rrect(r, rad, fill);
        g.stroke_rrect(r.inflate(-0.5), rad - 0.5, 1.0, t.stroke_top);
        g.push_clip(Rect::new(r.x0, r.y1 - if focused { 2.0 * s } else { 1.0 * s }, r.x1, r.y1));
        g.fill_rrect(r, rad, if focused { t.accent } else { t.strong });
        g.pop_clip();

        let inner = Self::text_rect(r, s);
        let size = 14.0 * s;
        let text = self.text.text();
        let l = self.layout(g, &text, size, W_REGULAR, 0.0, Mode::Line);
        let (_, lh) = layout_size(&self.layout(g, "Ag", size, W_REGULAR, 0.0, Mode::Line));
        let origin = Pt::new((inner.x0 - self.text_scroll).round(), (r.cy() - lh * 0.5).round());
        g.push_clip(inner);
        if text.is_empty() && !focused {
            let ph = self.layout(g, "Snip {date} {time}", size, W_REGULAR, 0.0, Mode::Line);
            g.draw_layout(&ph, origin, t.text3);
        }
        let (a, b) = self.text.selection();
        let sel_rects = if focused && a != b { self.range_rects(&l, origin, a, b) } else { Vec::new() };
        for sr in &sel_rects {
            g.fill_rect(*sr, t.accent);
        }
        g.draw_layout(&l, origin, t.text);
        for sr in &sel_rects {
            g.push_clip(*sr);
            g.draw_layout(&l, origin, t.on_accent);
            g.pop_clip();
        }
        if focused && self.caret_on && a == b {
            let x = self.caret_x(&l, self.text.caret) + origin.x;
            let x = x.round();
            g.fill_rect(Rect::new(x, origin.y, x + s.round().max(1.0), origin.y + lh), t.text);
        }
        g.pop_clip();
    }

    fn caret_x(&self, l: &IDWriteTextLayout, pos: usize) -> f32 {
        let (mut x, mut y) = (0.0f32, 0.0f32);
        let mut m = DWRITE_HIT_TEST_METRICS::default();
        unsafe {
            let _ = l.HitTestTextPosition(self.text.utf16_at(pos), false, &mut x, &mut y, &mut m);
        }
        x
    }

    fn range_rects(&self, l: &IDWriteTextLayout, origin: Pt, a: usize, b: usize) -> Vec<Rect> {
        let (ua, ub) = (self.text.utf16_at(a), self.text.utf16_at(b));
        let mut buf = [DWRITE_HIT_TEST_METRICS::default(); 8];
        let mut n = 0u32;
        unsafe {
            if l.HitTestTextRange(ua, ub - ua, origin.x, origin.y, Some(&mut buf), &mut n).is_err() {
                return Vec::new();
            }
        }
        buf[..(n as usize).min(8)]
            .iter()
            .map(|m| Rect::xywh(m.left.round(), m.top, m.width.round(), m.height))
            .collect()
    }

    fn draw_scrollbar(&self, g: &Gfx) {
        let Some((track, thumb)) = self.scrollbar_rects() else { return };
        let s = self.s();
        let wide = self.hover_scrollbar || matches!(self.drag, Drag::Scrollbar { .. });
        let w = if wide { 6.0 * s } else { 2.0 * s };
        let r = Rect::new(track.x1 - 3.0 * s - w, thumb.y0, track.x1 - 3.0 * s, thumb.y1);
        let c = self.theme.scroll_thumb.alpha(if wide { 1.0 } else { 0.8 });
        g.fill_rrect(r, w * 0.5, c);
    }

    /// (track, thumb) in client coordinates, if the page scrolls.
    fn scrollbar_rects(&self) -> Option<(Rect, Rect)> {
        let s = self.s();
        let vh = self.size.1 as f32;
        if self.page.height <= vh + 0.5 {
            return None;
        }
        let w = self.size.0 as f32;
        let track = Rect::new(w - 14.0 * s, 4.0 * s, w, vh - 4.0 * s);
        let len = (vh / self.page.height * track.h()).max(32.0 * s);
        let k = self.scroll / self.max_scroll().max(1.0);
        let y0 = track.y0 + (track.h() - len) * k;
        Some((track, Rect::new(track.x0, y0, track.x1, y0 + len)))
    }

    // ------------------------------------------------------------------ input

    fn content_pt(&self, p: Pt) -> Pt {
        Pt::new(p.x, p.y + self.scroll)
    }

    fn hit(&self, p: Pt) -> Option<Id> {
        let c = self.content_pt(p);
        self.page.ctls.iter().rev().find(|ct| ct.r.contains(c)).map(|ct| ct.id)
    }

    fn ctl(&self, id: Id) -> Option<&Ctl> {
        self.page.ctls.iter().find(|c| c.id == id)
    }

    fn focus_order(&self) -> Vec<Id> {
        self.page.ctls.iter().map(|c| c.id).collect()
    }

    fn set_focus(&mut self, id: Option<Id>) {
        if self.focus == Some(Id::FileName) && id != Some(Id::FileName) {
            self.commit_text();
        }
        if self.focus != id {
            self.focus = id;
            if id == Some(Id::FileName) {
                self.caret_on = true;
                self.start_caret();
            }
        }
        self.invalidate();
    }

    fn start_caret(&self) {
        unsafe {
            let ms = GetCaretBlinkTime();
            if ms != 0 && ms != u32::MAX {
                SetTimer(Some(self.hwnd), TIMER_CARET, ms, None);
            }
        }
    }

    fn scroll_into_view(&mut self, id: Id) {
        let Some(c) = self.ctl(id) else { return };
        // Bring the whole card into view when possible.
        let r = self.page.cards.iter().find(|k| k.r.contains(c.r.center())).map(|k| k.r).unwrap_or(c.r);
        let s = self.s();
        let vh = self.size.1 as f32;
        let margin = 12.0 * s;
        let mut t = self.scroll_target;
        if r.y0 - margin < t {
            t = r.y0 - margin;
        } else if r.y1 + margin > t + vh {
            t = r.y1 + margin - vh;
        }
        self.scroll_target = t.clamp(0.0, self.max_scroll());
        self.invalidate();
    }

    fn scroll_by(&mut self, dy: f32, smooth: bool) {
        self.scroll_target = (self.scroll_target + dy).clamp(0.0, self.max_scroll());
        if !smooth {
            self.scroll = self.scroll_target;
        }
        self.invalidate();
    }

    fn update_hover(&mut self, p: Pt) {
        let s = self.s();
        let sb = self.scrollbar_rects().is_some_and(|(t, _)| p.x >= t.x0 - 4.0 * s && p.y >= 0.0 && p.y < self.size.1 as f32);
        let h = if sb { None } else { self.hit(p) };
        if h != self.hover || sb != self.hover_scrollbar {
            self.hover = h;
            self.hover_scrollbar = sb;
            self.invalidate();
        }
    }

    fn activate(&mut self, id: Id, by_key: Option<u32>) {
        if id != Id::ResetAll {
            self.disarm_reset();
        }
        match id {
            Id::Hotkey(slot) => self.start_recording(slot, by_key),
            Id::Clear(slot) => {
                self.errors.remove(&slot);
                self.out.push(Edit::Hotkey(slot, None));
            }
            Id::Reset(slot) => {
                self.errors.remove(&slot);
                self.out.push(Edit::Hotkey(slot, slot.default_hotkey()));
            }
            Id::ResetAll => {
                if self.reset_armed {
                    self.disarm_reset();
                    self.out.push(Edit::ResetOverlayKeys);
                } else if self.model.any_overlay_custom() {
                    self.reset_armed = true;
                    unsafe {
                        SetTimer(Some(self.hwnd), TIMER_RESET, RESET_CONFIRM_MS, None);
                    }
                    self.relayout();
                }
            }
            Id::OpenFolder(f) => self.out.push(Edit::OpenFolder(f)),
            Id::ChangeFolder(f) => self.out.push(Edit::PickFolder(f)),
            Id::Toggle(f) => {
                let v = !self.model.toggle(f);
                let from = self.toggle_pos(f);
                self.toggle_anim.retain(|(ff, _, _)| *ff != f);
                self.toggle_anim.push((f, from, now()));
                self.model.set_toggle(f, v);
                self.out.push(Edit::Toggle(f, v));
                self.relayout();
            }
            Id::UpdateAction => match &self.model.update {
                UpdateState::Idle | UpdateState::UpToDate | UpdateState::Error(_) => {
                    self.out.push(Edit::CheckUpdates);
                }
                UpdateState::Available { can_install: true, .. } => {
                    self.out.push(Edit::InstallUpdate);
                }
                UpdateState::Available { can_install: false, .. } => {
                    self.out.push(Edit::OpenReleases);
                }
                UpdateState::Checking | UpdateState::Downloading { .. } | UpdateState::Verifying { .. } => {}
            },
            Id::Screenclip => self.out.push(Edit::SetUpScreenclip),
            Id::ConfigLink => self.out.push(Edit::OpenConfigFile),
            Id::Open(v) => self.navigate(v, by_key.is_some()),
            Id::Back => self.navigate(View::Main, by_key.is_some()),
            Id::FileName | Id::Dim | Id::Toast => {}
        }
        self.invalidate();
    }

    /// Shows another page. `by_key`: keep keyboard focus visible on the new page (on the
    /// card that leads back down, or the breadcrumb).
    fn navigate(&mut self, to: View, by_key: bool) {
        if self.view == to {
            return;
        }
        let from = self.view;
        self.stop_recording();
        self.disarm_reset();
        self.drag = Drag::None;
        self.pressed = None;
        self.hover = None;
        if from == View::Main {
            self.main_scroll = self.scroll_target;
        }
        let y = if to == View::Main { self.main_scroll } else { 0.0 };
        self.scroll = y;
        self.scroll_target = y;
        self.view = to;
        self.nav = Some((now(), if to == View::Main { -1.0 } else { 1.0 }));
        let focus = match (by_key, to) {
            (false, _) => None,
            (true, View::Main) => Some(Id::Open(from)),
            (true, _) => Some(Id::Back),
        };
        self.focus_visible = by_key;
        self.set_focus(focus);
        self.relayout();
    }

    /// Back to the main page, if a sub-page is open.
    fn go_back(&mut self, by_key: bool) -> bool {
        if self.view == View::Main {
            return false;
        }
        self.navigate(View::Main, by_key);
        true
    }

    /// Drops a pending "Reset all" confirmation.
    fn disarm_reset(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_RESET);
        }
        if self.reset_armed {
            self.reset_armed = false;
            self.relayout();
        }
    }

    fn set_slider(&mut self, id: Id, frac: f32, commit: bool) {
        let frac = frac.clamp(0.0, 1.0);
        match id {
            Id::Dim => {
                let (a, b) = model::DIM_RANGE;
                let v = ((a + (b - a) * frac) * 100.0).round() / 100.0;
                self.model.dim = v;
                if commit {
                    self.out.push(Edit::Dim(v));
                }
            }
            Id::Toast => {
                let (a, b) = model::TOAST_RANGE;
                let v = ((a + (b - a) * frac) * 10.0).round() / 10.0;
                self.model.toast_seconds = v;
                if commit {
                    self.out.push(Edit::ToastSeconds(v));
                }
            }
            _ => {}
        }
        self.invalidate();
    }

    fn slider_step(&mut self, id: Id, steps: f32) {
        let (v, _) = self.slider_value(id);
        let step = match id {
            Id::Dim => 0.05 / (model::DIM_RANGE.1 - model::DIM_RANGE.0),
            _ => 0.1 / (model::TOAST_RANGE.1 - model::TOAST_RANGE.0),
        };
        self.set_slider(id, v + step * steps, true);
    }

    fn slider_from_x(&mut self, id: Id, x: f32, commit: bool) {
        let Some(c) = self.ctl(id) else { return };
        let frac = (x - c.part.x0) / c.part.w().max(1.0);
        self.set_slider(id, frac, commit);
    }

    // ---- text box

    fn text_layout(&self, g: &Gfx) -> IDWriteTextLayout {
        self.layout(g, &self.text.text(), 14.0 * self.s(), W_REGULAR, 0.0, Mode::Line)
    }

    fn text_pos_at(&self, g: &Gfx, x: f32) -> usize {
        let Some(c) = self.ctl(Id::FileName) else { return 0 };
        let inner = Self::text_rect(c.r, self.s());
        let l = self.text_layout(g);
        let (mut trailing, mut inside) = (windows::core::BOOL(0), windows::core::BOOL(0));
        let mut m = DWRITE_HIT_TEST_METRICS::default();
        unsafe {
            let _ = l.HitTestPoint(x - inner.x0 + self.text_scroll, 1.0, &mut trailing, &mut inside, &mut m);
        }
        let pos = self.text.char_at_utf16(m.textPosition);
        if trailing.as_bool() {
            (pos + 1).min(self.text.len())
        } else {
            pos
        }
    }

    /// Keeps the caret inside the visible part of the text box.
    fn text_changed(&mut self, g: &Gfx, edited: bool) {
        self.caret_on = true;
        self.start_caret();
        if let Some(c) = self.ctl(Id::FileName) {
            let s = self.s();
            let inner = Self::text_rect(c.r, s);
            let l = self.text_layout(g);
            let x = self.caret_x(&l, self.text.caret);
            let full = layout_size(&l).0;
            let vw = inner.w() - 2.0 * s;
            if x - self.text_scroll > vw {
                self.text_scroll = x - vw;
            } else if x < self.text_scroll {
                self.text_scroll = x;
            }
            self.text_scroll = self.text_scroll.clamp(0.0, (full - vw).max(0.0));
        }
        if edited {
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_COMMIT, 700, None);
            }
            self.relayout(); // preview line
        }
        self.invalidate();
    }

    fn commit_text(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_COMMIT);
        }
        let t = self.text.text();
        if t != self.model.file_name {
            self.model.file_name = t.clone();
            self.out.push(Edit::FileName(t));
        }
    }

    fn text_key(&mut self, g: &Gfx, vk: VIRTUAL_KEY) -> bool {
        let ctrl = key_down(VK_CONTROL);
        let shift = key_down(VK_SHIFT);
        let edited = match vk {
            VK_LEFT => {
                self.text.left(ctrl, shift);
                false
            }
            VK_RIGHT => {
                self.text.right(ctrl, shift);
                false
            }
            VK_HOME => {
                self.text.move_to(0, shift);
                false
            }
            VK_END => {
                let n = self.text.len();
                self.text.move_to(n, shift);
                false
            }
            VK_BACK => {
                self.text.backspace(ctrl);
                true
            }
            VK_DELETE => {
                self.text.delete(ctrl);
                true
            }
            VK_RETURN => {
                self.commit_text();
                return true;
            }
            _ if ctrl && vk == VK_A => {
                self.text.select_all();
                false
            }
            _ if ctrl && (vk == VK_C || vk == VK_X) => {
                if !self.text.has_selection() {
                    return true;
                }
                let sel = self.text.selected_text();
                crate::clipboard::set_text(self.hwnd, &sel);
                if vk == VK_C {
                    return true;
                }
                self.text.backspace(false);
                true
            }
            _ if ctrl && vk == VK_V => {
                if let Some(t) = crate::clipboard::get_text(self.hwnd) {
                    self.text.insert(&t);
                }
                true
            }
            _ if ctrl && vk == VK_Z => self.text.undo(),
            _ if ctrl && vk == VK_Y => self.text.redo(),
            _ => return false,
        };
        self.text_changed(g, edited);
        true
    }

    // ---- recording

    fn start_recording(&mut self, slot: Slot, by_key: Option<u32>) {
        if self.recording == Some(slot) {
            return;
        }
        self.stop_recording();
        self.errors.remove(&slot);
        if !recorder::start(self.hwnd, by_key) {
            self.errors.insert(slot, "Couldn't listen to the keyboard.".into());
            self.relayout();
            return;
        }
        self.recording = Some(slot);
        self.rec_mods = recorder::snapshot().map(|s| s.mods).unwrap_or_default();
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_REC, REC_TIMEOUT_MS, None);
        }
        self.relayout();
    }

    /// Ends the recording UI; the hook stays until every key is released.
    fn end_recording(&mut self) {
        self.recording = None;
        self.rec_mods = HOT_KEY_MODIFIERS(0);
        unsafe {
            // Short safety net for the drain phase.
            SetTimer(Some(self.hwnd), TIMER_REC, 2_000, None);
        }
        self.relayout();
    }

    fn stop_recording(&mut self) {
        recorder::stop();
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_REC);
        }
        if self.recording.take().is_some() {
            self.rec_mods = HOT_KEY_MODIFIERS(0);
            self.relayout();
        }
    }

    fn on_rec(&mut self) {
        let Some(snap) = recorder::snapshot() else {
            self.recording = None;
            return;
        };
        if let Some(slot) = self.recording {
            if snap.mods != self.rec_mods {
                self.rec_mods = snap.mods;
                self.relayout();
            }
            match snap.outcome {
                recorder::Outcome::Pending => {}
                recorder::Outcome::Cancelled => self.end_recording(),
                recorder::Outcome::Combo(hk) => {
                    let bare = hk.mods.0 & !MOD_NOREPEAT.0 == 0;
                    let clear_key = bare && (hk.vk == VK_BACK.0 as u32 || hk.vk == VK_DELETE.0 as u32);
                    if clear_key {
                        self.end_recording();
                        self.out.push(Edit::Hotkey(slot, None));
                    } else if let Err(e) = slot.check(&hk) {
                        // Keep listening; show why this one doesn't work.
                        self.errors.insert(slot, e);
                        recorder::rearm();
                        self.relayout();
                    } else {
                        self.end_recording();
                        self.out.push(Edit::Hotkey(slot, Some(hk)));
                    }
                }
            }
        }
        if snap.done && self.recording.is_none() {
            recorder::stop();
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_REC);
            }
        }
        self.invalidate();
    }

    // ------------------------------------------------------------------ message handling

    pub fn handle(&mut self, g: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> (Option<LRESULT>, Vec<Edit>) {
        let r = self.on_msg(g, msg, wp, lp);
        (r, std::mem::take(&mut self.out))
    }

    fn on_msg(&mut self, g: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        if msg != WM_PAINT {
            self.ensure_layout(g);
        }
        let pt = || Pt::new(loword(lp.0) as f32, hiword(lp.0) as f32);
        match msg {
            WM_PAINT => {
                // Validate first: `render` invalidates again while animating.
                unsafe {
                    let _ = ValidateRect(Some(self.hwnd), None);
                }
                self.render(g);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_SIZE => {
                if wp.0 as u32 != SIZE_MINIMIZED {
                    self.on_size(g);
                    if self.visible {
                        self.render(g);
                    }
                }
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                self.dpi = (loword(wp.0 as isize) as u32).max(96);
                self.texts.borrow_mut().map.clear();
                let r = unsafe { &*(lp.0 as *const RECT) };
                unsafe {
                    let _ = SetWindowPos(self.hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                }
                self.set_icons();
                self.on_size(g);
                Some(LRESULT(0))
            }
            WM_GETMINMAXINFO => {
                let s = self.s();
                let mut rc = RECT { left: 0, top: 0, right: (MIN_W * s) as i32, bottom: (MIN_H * s) as i32 };
                unsafe {
                    let _ = AdjustWindowRectExForDpi(&mut rc, WINDOW_STYLE, false, WINDOW_EX_STYLE(0), self.dpi);
                    let mmi = &mut *(lp.0 as *mut MINMAXINFO);
                    mmi.ptMinTrackSize = POINT { x: rc.right - rc.left, y: rc.bottom - rc.top };
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                self.hide(g);
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                if loword(wp.0 as isize) as u32 == WA_INACTIVE {
                    // Never keep the keyboard hook when the user moves elsewhere.
                    self.stop_recording();
                    self.disarm_reset();
                    if let Drag::Text | Drag::Slider(_) = self.drag {
                        self.drag = Drag::None;
                    }
                }
                None
            }
            WM_SETFOCUS => {
                self.has_focus = true;
                if self.focus == Some(Id::FileName) {
                    self.start_caret();
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_KILLFOCUS => {
                self.has_focus = false;
                self.commit_text();
                self.stop_recording();
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_CARET);
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE | WM_DWMCOLORIZATIONCOLORCHANGED => {
                let relevant = msg != WM_SETTINGCHANGE || lp.0 == 0 || unsafe { PCWSTR(lp.0 as *const u16).to_string() }.is_ok_and(|s| s == "ImmersiveColorSet");
                if relevant {
                    let t = Theme::system();
                    if t != self.theme {
                        self.theme = t;
                        self.apply_window_theme();
                        self.invalidate();
                    }
                }
                None
            }
            WM_TIMER => {
                match wp.0 {
                    TIMER_CARET => {
                        self.caret_on = !self.caret_on;
                        if self.focus != Some(Id::FileName) || !self.has_focus {
                            unsafe {
                                let _ = KillTimer(Some(self.hwnd), TIMER_CARET);
                            }
                        }
                        self.invalidate();
                    }
                    TIMER_COMMIT => self.commit_text(),
                    TIMER_REC => self.stop_recording(),
                    TIMER_RESET => self.disarm_reset(),
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_REC => {
                self.on_rec();
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                let p = pt();
                self.mouse = p;
                if !self.tracking {
                    self.tracking = true;
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                match self.drag {
                    Drag::Slider(id) => self.slider_from_x(id, p.x, false),
                    Drag::Text => {
                        let pos = self.text_pos_at(g, p.x);
                        self.text.move_to(pos, true);
                        self.text_changed(g, false);
                    }
                    Drag::Scrollbar { grab } => {
                        if let Some((track, thumb)) = self.scrollbar_rects() {
                            let free = (track.h() - thumb.h()).max(1.0);
                            let k = ((p.y - grab) - track.y0) / free;
                            self.scroll_target = (k * self.max_scroll()).clamp(0.0, self.max_scroll());
                            self.scroll = self.scroll_target;
                            self.invalidate();
                        }
                    }
                    Drag::None => {}
                }
                self.update_hover(p);
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                if matches!(self.drag, Drag::None) {
                    self.hover = None;
                    self.hover_scrollbar = false;
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let p = pt();
                self.mouse = p;
                self.update_hover(p);
                self.focus_visible = false;
                unsafe {
                    let _ = SetFocus(Some(self.hwnd));
                    SetCapture(self.hwnd);
                }
                self.has_focus = true;
                if self.hover_scrollbar {
                    if let Some((_, thumb)) = self.scrollbar_rects() {
                        if thumb.contains(p) || (p.y >= thumb.y0 && p.y < thumb.y1) {
                            self.drag = Drag::Scrollbar { grab: p.y - thumb.y0 };
                        } else {
                            let page = self.size.1 as f32 * 0.9;
                            self.scroll_by(if p.y < thumb.y0 { -page } else { page }, true);
                        }
                    }
                    return Some(LRESULT(0));
                }
                let hit = self.hit(p);
                if self.recording.is_some() && hit != self.recording.map(Id::Hotkey) {
                    self.stop_recording();
                }
                self.set_focus(hit);
                self.pressed = hit;
                match hit {
                    Some(Id::FileName) => {
                        let pos = self.text_pos_at(g, p.x);
                        if msg == WM_LBUTTONDBLCLK {
                            self.text.select_word_at(pos);
                        } else {
                            self.text.move_to(pos, key_down(VK_SHIFT));
                            self.drag = Drag::Text;
                        }
                        self.text_changed(g, false);
                    }
                    Some(id @ (Id::Dim | Id::Toast)) => {
                        self.drag = Drag::Slider(id);
                        self.slider_from_x(id, p.x, false);
                    }
                    _ => {}
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let p = pt();
                unsafe {
                    let _ = ReleaseCapture();
                }
                match std::mem::replace(&mut self.drag, Drag::None) {
                    Drag::Slider(id) => self.slider_from_x(id, p.x, true),
                    Drag::Text | Drag::Scrollbar { .. } => {}
                    Drag::None => {
                        if let Some(id) = self.pressed {
                            if self.hit(p) == Some(id) {
                                self.activate(id, None);
                            }
                        }
                    }
                }
                self.pressed = None;
                self.update_hover(p);
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = hiword(wp.0 as isize) as f32;
                let s = self.s();
                // Detented wheels scroll smoothly; touchpads send small deltas: follow 1:1.
                let smooth = delta.abs() >= 120.0;
                self.scroll_by(-delta / 120.0 * 64.0 * s, smooth);
                Some(LRESULT(0))
            }
            WM_SETCURSOR => {
                if loword(lp.0) as u32 == HTCLIENT {
                    let c = self.mouse;
                    let cursor = match self.hit(c) {
                        Some(Id::FileName) if !self.hover_scrollbar => IDC_IBEAM,
                        Some(Id::ConfigLink) => IDC_HAND,
                        _ => IDC_ARROW,
                    };
                    unsafe {
                        if let Ok(h) = LoadCursorW(None, cursor) {
                            SetCursor(Some(h));
                        }
                    }
                    return Some(LRESULT(1));
                }
                None
            }
            // Alt+Left and the mouse's back button: back to the main page.
            WM_SYSKEYDOWN if wp.0 as u16 == VK_LEFT.0 && self.go_back(true) => Some(LRESULT(0)),
            WM_XBUTTONUP if hiword(wp.0 as isize) as u16 == XBUTTON1 => {
                self.go_back(false);
                Some(LRESULT(1))
            }
            WM_KEYDOWN => {
                let vk = VIRTUAL_KEY(wp.0 as u16);
                if self.on_key(g, vk) {
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_CHAR => {
                let ch = wp.0 as u32;
                if self.focus == Some(Id::FileName) && ch >= 0x20 && ch != 0x7F {
                    if let Some(c) = char::from_u32(ch) {
                        let mut b = [0u8; 4];
                        if self.text.insert(c.encode_utf8(&mut b)) {
                            self.text_changed(g, true);
                        }
                    }
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn on_key(&mut self, g: &Gfx, vk: VIRTUAL_KEY) -> bool {
        let s = self.s();
        if vk == VK_TAB {
            let order = self.focus_order();
            if order.is_empty() {
                return true;
            }
            let back = key_down(VK_SHIFT);
            let i = self.focus.and_then(|f| order.iter().position(|o| *o == f));
            let next = match (i, back) {
                (None, false) => 0,
                (None, true) => order.len() - 1,
                (Some(i), false) => (i + 1) % order.len(),
                (Some(i), true) => (i + order.len() - 1) % order.len(),
            };
            self.focus_visible = true;
            self.set_focus(Some(order[next]));
            if order[next] == Id::FileName {
                self.text.select_all();
                self.text_changed(g, false);
            }
            self.scroll_into_view(order[next]);
            return true;
        }
        if vk == VK_ESCAPE {
            self.hide(g);
            return true;
        }
        if vk == VK_BACK && self.go_back(true) {
            return true;
        }
        if self.focus == Some(Id::FileName) && self.text_key(g, vk) {
            return true;
        }
        if let Some(id @ (Id::Dim | Id::Toast)) = self.focus {
            let step = match vk {
                VK_LEFT | VK_DOWN => Some(-1.0),
                VK_RIGHT | VK_UP => Some(1.0),
                VK_PRIOR => Some(5.0),
                VK_NEXT => Some(-5.0),
                VK_HOME => Some(-1000.0),
                VK_END => Some(1000.0),
                _ => None,
            };
            if let Some(st) = step {
                self.focus_visible = true;
                self.slider_step(id, st);
                return true;
            }
        }
        match vk {
            VK_SPACE | VK_RETURN => {
                if let Some(id) = self.focus {
                    if id != Id::FileName {
                        self.focus_visible = true;
                        self.activate(id, Some(vk.0 as u32));
                    }
                }
                true
            }
            VK_UP => {
                self.scroll_by(-48.0 * s, true);
                true
            }
            VK_DOWN => {
                self.scroll_by(48.0 * s, true);
                true
            }
            VK_PRIOR => {
                self.scroll_by(-(self.size.1 as f32) * 0.9, true);
                true
            }
            VK_NEXT => {
                self.scroll_by(self.size.1 as f32 * 0.9, true);
                true
            }
            VK_HOME => {
                self.scroll_by(-1e7, true);
                true
            }
            VK_END => {
                self.scroll_by(1e7, true);
                true
            }
            _ if key_down(VK_CONTROL) && vk == VK_W => {
                self.hide(g);
                true
            }
            _ => false,
        }
    }
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        recorder::stop();
        if let Some((a, b)) = self.icons.take() {
            unsafe {
                let _ = DestroyIcon(a);
                let _ = DestroyIcon(b);
            }
        }
    }
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

#[derive(Clone, Copy)]
enum Kind {
    Hotkey(Slot),
    Folder(Folder),
    FileName,
    Toggle(Field),
    Slider(Id),
    UpdateAction,
    Screenclip,
    ResetAll,
    /// The whole card opens a page.
    Link(View),
}

struct Row {
    icon: Icon,
    title: &'static str,
    lines: Vec<(String, Line)>,
    kind: Kind,
}

impl Row {
    fn new(icon: Icon, title: &'static str, lines: Vec<(String, Line)>, kind: Kind) -> Row {
        Row { icon, title, lines, kind }
    }
}

/// Creates the (hidden) settings window for a registered class.
pub fn create_window(class: PCWSTR, hinst: windows::Win32::Foundation::HINSTANCE) -> Result<HWND> {
    unsafe {
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            class,
            w!("Clack Settings"),
            WINDOW_STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            OPEN_W as i32,
            600,
            None,
            None,
            Some(hinst),
            None,
        )
    }
}

#[cfg(feature = "devtools")]
impl SettingsWindow {
    /// Renders the window content offscreen at a given size, scale and theme. The
    /// backdrop is filled with the theme's solid color (Mica can't be rendered offscreen).
    pub fn dev_render(&mut self, g: &Gfx, w: u32, h: u32, dpi: u32, dark: bool) -> Result<Vec<u8>> {
        self.dev_setup(g, w, h, dpi, dark);
        self.toggle_anim.clear();
        self.nav = None;
        self.scroll = self.scroll.clamp(0.0, self.max_scroll());
        self.scroll_target = self.scroll;
        g.render_offscreen(w, h, || self.draw(g))
    }

    /// Sets size, DPI and theme (as if the window were shown) and lays out.
    pub fn dev_setup(&mut self, g: &Gfx, w: u32, h: u32, dpi: u32, dark: bool) {
        if self.dpi != dpi {
            self.texts.borrow_mut().map.clear();
        }
        self.dpi = dpi;
        self.theme = Theme::new(dark, None);
        self.mica = false;
        self.size = (w, h);
        self.visible = true;
        self.dirty = true;
        self.ensure_layout(g);
        self.scroll = self.scroll_target;
    }

    pub fn dev_page_height(&self) -> f32 {
        self.page.height
    }

    pub fn dev_scroll_to(&mut self, y: f32) {
        self.scroll_target = y;
        self.scroll = y;
    }

    pub fn dev_msg(&mut self, g: &Gfx, msg: u32, wp: usize, x: f32, y: f32) -> Vec<Edit> {
        let lp = ((y as i32 as u32 as isize) << 16) | (x as i32 as u32 as isize & 0xFFFF);
        self.has_focus = true;
        self.handle(g, msg, WPARAM(wp), LPARAM(lp)).1
    }

    fn dev_id(name: &str) -> Option<Id> {
        Some(match name {
            "snip" => Id::Hotkey(Slot::Snip),
            "screen" => Id::Hotkey(Slot::Screen),
            "text" => Id::Hotkey(Slot::Text),
            "copy-text-key" => Id::Hotkey(Slot::CopyText),
            "record" => Id::Hotkey(Slot::Record),
            "record-start" => Id::Hotkey(Slot::RecordStart),
            "clear" => Id::Clear(Slot::Screen),
            "mode-key" => Id::Hotkey(Slot::ModeNext),
            "snip-record-key" => Id::Hotkey(Slot::SnipRecord),
            "reset-mode-key" => Id::Reset(Slot::ModeNext),
            "reset-all" => Id::ResetAll,
            "overlay-keys" => Id::Open(View::OverlayKeys),
            "back" => Id::Back,
            "open" => Id::OpenFolder(Folder::Screenshots),
            "change" => Id::ChangeFolder(Folder::Screenshots),
            "rec-open" => Id::OpenFolder(Folder::Recordings),
            "rec-change" => Id::ChangeFolder(Folder::Recordings),
            "filename" => Id::FileName,
            "copyimage" => Id::Toggle(Field::CopyImage),
            "magnifier" => Id::Toggle(Field::Magnifier),
            "image-editor" => Id::Toggle(Field::ImageEditor),

            "autostart" => Id::Toggle(Field::Autostart),
            "check-updates" => Id::Toggle(Field::CheckUpdates),
            "update" => Id::UpdateAction,
            "screenclip" => Id::Screenclip,
            "dim" => Id::Dim,
            "toast" => Id::Toast,
            "link" => Id::ConfigLink,
            _ => return None,
        })
    }

    /// Rectangle of a control in client coordinates, by a short name.
    pub fn dev_ctl(&self, name: &str) -> Option<Rect> {
        let id = Self::dev_id(name)?;
        self.ctl(id).map(|c| c.r.offset(0.0, -self.scroll))
    }

    pub fn dev_set(&mut self, focus: Option<&str>, focus_visible: bool, recording: Option<Slot>, rec_mods: HOT_KEY_MODIFIERS) {
        self.focus = focus.and_then(Self::dev_id);
        self.focus_visible = focus_visible;
        self.has_focus = true;
        self.caret_on = true;
        self.recording = recording;
        self.rec_mods = rec_mods;
        self.dirty = true;
    }

    pub fn dev_errors(&mut self, slot: Slot, e: Option<&str>) {
        match e {
            Some(e) => {
                self.errors.insert(slot, e.to_string());
            }
            None => {
                self.errors.remove(&slot);
            }
        }
        self.dirty = true;
    }

    pub fn dev_text(&self) -> String {
        self.text.text()
    }

    pub fn dev_model(&self) -> &Model {
        &self.model
    }
}
