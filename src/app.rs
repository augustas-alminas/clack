//! Application shell: window classes, message loop, hotkeys, tray, settings window, config
//! hot-reload and the glue between overlay / screen capture → export worker → clipboard →
//! toast, and overlay (record mode) → recorder → recording bar.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, ABOVE_NORMAL_PRIORITY_CLASS, INFINITE};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_SHIFT, VK_SNAPSHOT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::annot::{Annot, TOOLS};
use crate::capture::{self, Capture, Duplicator};
use crate::clipboard::{self, Payload};
use crate::config::{self, Config, UiState};
use crate::editor::{self, Editor, EditorAction};
use crate::export::{self, Outcome, WM_EXPORT_DONE, WM_EXPORT_PROGRESS};
use crate::gfx::Gfx;
use crate::hotkey::{self, Hotkey};
use crate::imageio::{self, ImageBuf};
use crate::imgedit::{self, Format as ImgFormat, ImageEditor, ImgEditorAction};
use crate::ocr;
use crate::overlay::{self, Action, Overlay};
use crate::recbar::{self, RecAction, RecUi};
use crate::recfile::{Codec, Recording};
use crate::record::{Recorder, Spec};
use crate::settings::{self, Edit, Field, Folder, Model, SettingsWindow, Slot, ALL_SLOTS};
use crate::toast::{Kind, Toast};
use crate::tray::{self, Tray, WM_TRAY};
use crate::updater::{self, Available, News as UpdateNews, UpdateState, WM_UPDATE_NEWS};
use crate::util::{human_bytes, loword, wide, Rect};

pub const MAIN_CLASS: PCWSTR = w!("clack.main");
const OVERLAY_CLASS: PCWSTR = w!("clack.overlay");
const TOAST_CLASS: PCWSTR = w!("clack.toast");
const SETTINGS_CLASS: PCWSTR = w!("clack.settings");
const RECBAR_CLASS: PCWSTR = w!("clack.recbar");
const RECBORDER_CLASS: PCWSTR = w!("clack.recborder");
const EDITOR_CLASS: PCWSTR = w!("clack.editor");
const IMGEDIT_CLASS: PCWSTR = w!("clack.imgedit");

/// Posted by a second instance: wParam = Command.
pub const WM_COMMAND_FROM_CLI: u32 = WM_APP + 2;
const WM_SHOW_ERRORS: u32 = WM_APP + 3;
pub const CMD_SNIP: usize = 1;
pub const CMD_QUIT: usize = 2;
pub const CMD_SETTINGS: usize = 3;
pub const CMD_SCREEN: usize = 4;
pub const CMD_RECORD: usize = 5;
pub const CMD_RECORD_START: usize = 6;
pub const CMD_RECORD_PICKER: usize = 7;
pub const CMD_TEXT: usize = 8;

const TIMER_CONFIG: usize = 10;
const TIMER_CLIPBOARD: usize = 11;
/// Refreshes the recording bar (time, size) and notices a recorder that stopped by itself.
const TIMER_REC_TICK: usize = 12;
const TIMER_UPDATE_CHECK: usize = 13;
const CLIPBOARD_RETRY_MS: u32 = 50;
const CLIPBOARD_MAX_TRIES: u32 = 120; // ~6 s

static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static ERRORS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Queues an error to be shown as a tray notification. Safe to call from anywhere on the
/// UI thread (does not touch the App borrow).
pub fn report_error(msg: &str) {
    ERRORS.with(|e| e.borrow_mut().push(msg.to_string()));
    let h = MAIN_HWND.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_SHOW_ERRORS, WPARAM(0), LPARAM(0));
        }
    }
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn slot_index(slot: Slot) -> usize {
    slot.index()
}

/// RegisterHotKey id of a (global) slot.
fn slot_id(slot: Slot) -> i32 {
    slot_index(slot) as i32 + 1
}

const SLOTS: [Slot; 5] = settings::SLOTS;

/// Screen rectangle as integer RECT.
fn rect_i(r: Rect) -> RECT {
    RECT { left: r.x0.round() as i32, top: r.y0.round() as i32, right: r.x1.round() as i32, bottom: r.y1.round() as i32 }
}

/// Drops a recorder off the UI thread: dropping joins its thread, which may still be busy
/// creating its graphics device.
fn drop_recorder(r: Recorder) {
    std::thread::spawn(move || drop(r));
}

/// A recording in progress (its bar is showing).
struct RecSession {
    region: Rect,
    monitor: Rect,
    work: Rect,
    scale: f32,
}

fn taken_message(hk: Hotkey) -> String {
    if hk.vk == VK_SNAPSHOT.0 as u32 && hk.mods.0 & 0xF == 0 {
        return "Windows uses PrintScreen for its own Snipping Tool. Turn off \u{201C}Use the Print screen key to open \
                screen capture\u{201D} in Windows Settings › Accessibility › Keyboard, or pick another key."
            .into();
    }
    format!("{} is already used by another app. Pick another shortcut.", hk.text())
}

struct PendingClip {
    payload: Payload,
    tries: u32,
    job: u64,
    /// The saved file (snips); `None` for copied text.
    path: Option<PathBuf>,
    detail: String,
    /// Toast title once the clipboard took it, and when it stayed busy.
    done: String,
    busy: String,
}

pub struct App {
    main: HWND,
    hinst: HINSTANCE,
    toast_hwnd: HWND,
    gfx: Gfx,
    overlay: Option<Overlay>,
    toast: Option<Toast>,
    settings: Option<SettingsWindow>,
    cfg: Config,
    /// Shortcuts in effect (registered, for the global ones) and the last error, per slot
    /// (`slot_index`).
    hotkeys: [Option<Hotkey>; ALL_SLOTS.len()],
    hotkey_errors: [Option<String>; ALL_SLOTS.len()],
    job_seq: u64,
    pending_clip: Option<PendingClip>,
    /// The OCR language, once probed (`Some(None)`: none installed).
    ocr_language: Option<Option<String>>,
    tray: Tray,
    dup: Duplicator,
    /// Recorder prepared (or running) for a screen recording, and the monitor it is armed on.
    recorder: Option<Recorder>,
    armed_on: Option<Rect>,
    recording: Option<RecSession>,
    recui: Option<RecUi>,
    /// Editors of finished recordings (each recording gets its own, so a new recording never
    /// replaces one that hasn't been saved).
    editors: Vec<Editor>,
    /// Export jobs writing a recording, and the editor each came from.
    rec_exports: Vec<(u64, HWND)>,
    /// Open image editors (each snip / opened image gets its own window).
    img_editors: Vec<ImageEditor>,
    /// Export jobs writing an edited image, and the editor each came from.
    img_exports: Vec<(u64, HWND)>,
    updater: updater::Channel,
    update_state: UpdateState,
    available_update: Option<Available>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum Start {
    /// Started by the user: show a "running" notice.
    Normal,
    /// Autostart: silent.
    Background,
    /// Started via --snip: snip right away.
    Snip,
    /// Started via --screen: capture the monitor under the cursor right away.
    Screen,
    /// Started via --text: select an area and copy its text right away.
    Text,
    /// Started via --settings: open the settings window.
    Settings,
    /// Started via --record: pick an area to record right away.
    Record,
    /// Started via --record-start: (no instance was running, so nothing to start or stop).
    RecordStart,
    /// Started by an `ms-screenclip:` link that asks for a recording: show the area picker,
    /// but only when nothing else is going on.
    RecordPicker,
}

pub fn run(start: Start) -> i32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let _ = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
        let hinst: HINSTANCE = GetModuleHandleW(None).map(|m| m.into()).unwrap_or_default();

        let arrow = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let classes: [(PCWSTR, WNDPROC, WNDCLASS_STYLES); 8] = [
            (MAIN_CLASS, Some(main_proc), CS_HREDRAW),
            (OVERLAY_CLASS, Some(overlay_proc), CS_DBLCLKS),
            (TOAST_CLASS, Some(toast_proc), CS_HREDRAW),
            (SETTINGS_CLASS, Some(settings_proc), CS_DBLCLKS),
            (RECBAR_CLASS, Some(recbar_proc), WNDCLASS_STYLES(0)),
            (RECBORDER_CLASS, Some(recbar::border_proc), WNDCLASS_STYLES(0)),
            (EDITOR_CLASS, Some(editor_proc), CS_DBLCLKS),
            (IMGEDIT_CLASS, Some(imgedit_proc), CS_DBLCLKS),
        ];
        for (class, proc_, style) in classes {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style,
                lpfnWndProc: proc_,
                hInstance: hinst,
                hCursor: arrow,
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }

        let main = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            MAIN_CLASS,
            w!("Clack"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("create main window");
        MAIN_HWND.store(main.0 as isize, Ordering::Relaxed);
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);

        let toast_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            TOAST_CLASS,
            w!("Clack status"),
            WS_POPUP,
            0,
            0,
            8,
            8,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("create toast window");

        let gfx = match Gfx::new() {
            Ok(g) => g,
            Err(e) => {
                fatal(&format!("Couldn't initialize graphics (Direct2D/Direct3D): {e}"));
                return 1;
            }
        };
        let ui = UiState::load();
        let overlay = Overlay::new(&gfx, OVERLAY_CLASS, hinst, &ui).ok();
        let toast = Toast::new(&gfx, toast_hwnd).ok();
        if overlay.is_none() || toast.is_none() {
            fatal("Couldn't create the overlay surfaces (DirectComposition).");
            return 1;
        }

        let (cfg, cfg_err) = Config::load();
        let mut app = App {
            main,
            hinst,
            toast_hwnd,
            gfx,
            overlay,
            toast,
            settings: None,
            cfg,
            hotkeys: [None; ALL_SLOTS.len()],
            hotkey_errors: Default::default(),
            job_seq: 0,
            pending_clip: None,
            ocr_language: None,
            tray: Tray::new(main),
            dup: Duplicator::default(),
            recorder: None,
            armed_on: None,
            recording: None,
            recui: None,
            editors: Vec::new(),
            rec_exports: Vec::new(),
            img_editors: Vec::new(),
            img_exports: Vec::new(),
            updater: updater::Channel::new(),
            update_state: UpdateState::Idle,
            available_update: None,
        };
        app.dup.warm(&app.gfx);
        app.tray.add("Clack");
        let hk_err = ALL_SLOTS.iter().filter_map(|s| app.register_slot(*s)).next();
        // Off the UI thread: whether the registered exe still exists can take long on a
        // network path.
        let _ = std::thread::Builder::new().name("clack registrations".into()).spawn(|| {
            tray::refresh_autostart_path();
            tray::refresh_screenclip_path();
        });
        if app.cfg.check_updates
            && updater::unix_now().saturating_sub(ui.last_update_check) >= updater::AUTO_CHECK_INTERVAL_SECS
        {
            SetTimer(Some(app.main), TIMER_UPDATE_CHECK, 10_000, None);
        }

        if let Some(e) = cfg_err.or(hk_err) {
            app.tray.balloon("Clack settings problem", &format!("{e} Click to open Settings."), true);
        } else if start == Start::Normal {
            // No "Press ... to snip" when the Snip shortcut is turned off.
            let hotkey = app.cfg.hotkey.trim();
            let text = if hotkey.is_empty() {
                "Click here for Settings.".to_string()
            } else {
                format!("Press {hotkey} to snip. Click here for Settings.")
            };
            app.tray.balloon("Clack is running", &text, false);
        }
        APP.with(|a| *a.borrow_mut() = Some(app));

        let cmd = match start {
            Start::Snip => Some(CMD_SNIP),
            Start::Screen => Some(CMD_SCREEN),
            Start::Text => Some(CMD_TEXT),
            Start::Settings => Some(CMD_SETTINGS),
            Start::Record => Some(CMD_RECORD),
            Start::RecordStart => Some(CMD_RECORD_START),
            Start::RecordPicker => Some(CMD_RECORD_PICKER),
            _ => None,
        };
        if let Some(cmd) = cmd {
            let _ = PostMessageW(Some(main), WM_COMMAND_FROM_CLI, WPARAM(cmd), LPARAM(0));
        }

        message_loop()
    }
}

fn fatal(msg: &str) {
    let m = wide(msg);
    unsafe {
        MessageBoxW(None, PCWSTR(m.as_ptr()), w!("Clack"), MB_ICONERROR | MB_OK);
    }
}

/// Message pump that also wakes up when the config folder changes (no polling).
fn message_loop() -> i32 {
    unsafe {
        let dir = wide(&config::app_dir().display().to_string());
        let change = FindFirstChangeNotificationW(
            PCWSTR(dir.as_ptr()),
            false,
            FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_FILE_NAME,
        )
        .ok()
        .filter(|h| !h.is_invalid());
        let mut msg = MSG::default();
        loop {
            let handles: Vec<HANDLE> = change.into_iter().collect();
            let r = MsgWaitForMultipleObjectsEx(
                Some(&handles),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            if !handles.is_empty() && r == WAIT_OBJECT_0 {
                // Debounce: editors often write a file in several steps.
                let main = HWND(MAIN_HWND.load(Ordering::Relaxed) as *mut _);
                SetTimer(Some(main), TIMER_CONFIG, 180, None);
                let _ = FindNextChangeNotification(handles[0]);
            }
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    if let Some(h) = change {
                        let _ = FindCloseChangeNotification(h);
                    }
                    return msg.wParam.0 as i32;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl App {
    /// (Re-)applies a slot from the config: registers a global shortcut, checks an overlay
    /// key. Returns an error message if that failed.
    fn register_slot(&mut self, slot: Slot) -> Option<String> {
        let i = slot_index(slot);
        if self.hotkeys[i].take().is_some() && slot.is_global() {
            unsafe {
                let _ = UnregisterHotKey(Some(self.main), slot_id(slot));
            }
        }
        let text = slot.config_value(&self.cfg).trim().to_string();
        let err = if text.is_empty() {
            None
        } else {
            match hotkey::parse(&text) {
                Err(e) => Some(format!("{}: {e}.", slot.label())),
                Ok(hk) if !slot.is_global() => match hk.check_overlay() {
                    Ok(()) => {
                        self.hotkeys[i] = Some(hk);
                        None
                    }
                    Err(e) => Some(format!("{}: {e}", slot.label())),
                },
                Ok(hk) => unsafe {
                    if RegisterHotKey(Some(self.main), slot_id(slot), hk.mods, hk.vk).is_ok() {
                        self.hotkeys[i] = Some(hk);
                        None
                    } else {
                        Some(taken_message(hk))
                    }
                },
            }
        };
        self.hotkey_errors[i] = err.clone();
        err
    }

    /// Why `h` can't be `slot`'s shortcut because another slot uses it, if it can't. Shift +
    /// the mode key goes back through the modes, so that counts as taken too.
    fn hotkey_conflict(&self, slot: Slot, h: Hotkey) -> Option<String> {
        let back = |k: Hotkey| (!k.has(MOD_SHIFT)).then(|| k.with_shift_toggled());
        // The editor's key is hidden and inactive while the editor is off, so it blocks nothing.
        let active = |o: &Slot| *o != Slot::Edit || self.cfg.image_editor;
        for other in ALL_SLOTS.into_iter().filter(|o| *o != slot && active(o)) {
            let Some(o) = self.hotkeys[slot_index(other)] else { continue };
            if o == h {
                return Some(format!("{} is already the {} shortcut.", h.text(), other.label()));
            }
            if other == Slot::ModeNext && back(o) == Some(h) {
                return Some(format!("{} already goes back through the capture modes.", h.text()));
            }
            if slot == Slot::ModeNext && back(h) == Some(o) {
                return Some(format!(
                    "Shift+{0} would go back through the capture modes, but {1} is the {2} shortcut.",
                    h.text(),
                    o.text(),
                    other.label()
                ));
            }
        }
        None
    }

    /// Changes a slot's shortcut from the settings window. The old one stays if the new one
    /// can't be used.
    fn set_hotkey(&mut self, slot: Slot, hk: Option<Hotkey>) -> Result<(), String> {
        let i = slot_index(slot);
        if let Some(h) = hk {
            slot.check(&h)?;
            if let Some(e) = self.hotkey_conflict(slot, h) {
                return Err(e);
            }
        }
        let old = self.hotkeys[i];
        if slot.is_global() && (hk != old || self.hotkey_errors[i].is_some()) {
            unsafe {
                if old.is_some() {
                    let _ = UnregisterHotKey(Some(self.main), slot_id(slot));
                }
                if let Some(h) = hk {
                    if RegisterHotKey(Some(self.main), slot_id(slot), h.mods, h.vk).is_err() {
                        if let Some(o) = old {
                            let _ = RegisterHotKey(Some(self.main), slot_id(slot), o.mods, o.vk);
                        }
                        return Err(taken_message(h));
                    }
                }
            }
        }
        self.hotkeys[i] = hk;
        self.hotkey_errors[i] = None;
        let text = hk.map(|h| h.text()).unwrap_or_default();
        *slot.config_value_mut(&mut self.cfg) = text.clone();
        save_value(slot.config_key(), &config::toml_string(&text));
        self.sync_overlay_keys();
        Ok(())
    }

    /// Puts every overlay key back to its default. A default that can't be used leaves the
    /// old key in place and reports why.
    fn reset_overlay_keys(&mut self) -> Vec<(Slot, Result<(), String>)> {
        let change: Vec<Slot> = ALL_SLOTS
            .into_iter()
            .filter(|s| !s.is_global())
            .filter(|s| s.hotkey_in(&self.cfg) != s.default_hotkey() || self.hotkey_errors[slot_index(*s)].is_some())
            .collect();
        let old: Vec<Option<Hotkey>> = change.iter().map(|s| self.hotkeys[slot_index(*s)]).collect();
        // Clear first, so defaults that swap keys between slots don't clash with each other.
        for s in &change {
            let _ = self.set_hotkey(*s, None);
        }
        let mut out = Vec::new();
        for (s, old) in change.into_iter().zip(old) {
            let r = self.set_hotkey(s, s.default_hotkey());
            if r.is_err() && old.is_some() {
                let _ = self.set_hotkey(s, old);
            }
            out.push((s, r));
        }
        out
    }

    /// The overlay's keys as currently in effect.
    fn overlay_keys(&self) -> overlay::Keys {
        overlay::Keys {
            mode_next: self.hotkeys[slot_index(Slot::ModeNext)],
            snip_record: self.hotkeys[slot_index(Slot::SnipRecord)],
            edit: self.hotkeys[slot_index(Slot::Edit)].filter(|_| self.cfg.image_editor),
            copy_text: self.hotkeys[slot_index(Slot::CopyText)],
            tools: TOOLS.map(|t| self.hotkeys[slot_index(Slot::Tool(t))]),
        }
    }

    fn sync_overlay_keys(&mut self) {
        let keys = self.overlay_keys();
        if let Some(o) = &mut self.overlay {
            o.set_keys(keys);
        }
    }

    fn reload_config(&mut self) {
        let (cfg, err) = Config::load();
        if let Some(e) = err {
            self.tray.balloon("Clack settings problem", &e, true);
            return;
        }
        let changed: Vec<Slot> = ALL_SLOTS.into_iter().filter(|s| s.config_value(&cfg) != s.config_value(&self.cfg)).collect();
        self.cfg = cfg;
        for slot in changed {
            let text = slot.config_value(&self.cfg).trim().to_string();
            if let Some(e) = self.register_slot(slot) {
                self.tray.balloon("Clack shortcut", &e, true);
            } else if !text.is_empty() && slot.is_global() {
                self.tray.balloon("Clack", &format!("{} is now {text}.", slot.label()), false);
            }
        }
        self.sync_overlay_keys();
        self.sync_settings();
    }

    /// Rebuilds all GPU objects after a device loss (driver update, GPU reset...).
    fn recover_gfx(&mut self) -> bool {
        let ui = self.overlay.as_ref().map(|o| o.ui_state()).unwrap_or_else(UiState::load);
        let windows = self.overlay.take().map(|o| o.into_windows()).unwrap_or_default();
        self.toast = None;
        match Gfx::new() {
            Ok(g) => self.gfx = g,
            Err(e) => {
                self.tray.balloon("Clack", &format!("Graphics device unavailable: {e}"), true);
                return false;
            }
        }
        self.overlay = Overlay::new(&self.gfx, OVERLAY_CLASS, self.hinst, &ui).ok();
        if let Some(o) = &mut self.overlay {
            o.adopt_windows(&self.gfx, windows);
        }
        self.toast = Toast::new(&self.gfx, self.toast_hwnd).ok();
        if let Some(s) = &mut self.settings {
            s.reset_device(&self.gfx);
        }
        for e in &mut self.editors {
            e.reset_device(&self.gfx);
        }
        for e in &mut self.img_editors {
            e.reset_device(&self.gfx);
        }
        // The recording bar's surface belongs to the old device: rebuild it (and show it again
        // if a recording is running; the recorder has its own device).
        self.recui = None;
        if let Some(r) = &self.recording {
            let (region, monitor, work, scale) = (r.region, r.monitor, r.work, r.scale);
            if let Ok(mut ui) = RecUi::new(&self.gfx, RECBAR_CLASS, RECBORDER_CLASS, self.hinst) {
                ui.show(&self.gfx, region, monitor, work, scale);
                self.recui = Some(ui);
            }
        }
        self.overlay.is_some() && self.toast.is_some()
    }

    /// Our own status toast must not end up in the next screenshot.
    fn hide_toast_for_capture(&mut self) {
        if let Some(t) = &mut self.toast {
            if t.is_visible() {
                t.hide(&self.gfx);
                unsafe {
                    let _ = DwmFlush();
                }
            }
        }
    }

    fn start_snip(&mut self) {
        self.open_snip(false);
    }

    fn start_text(&mut self) {
        self.open_snip(true);
    }

    /// The Snip key (`text` false) or the Copy text key: opens the overlay in that mode. The
    /// same key again closes it; the other one switches mode (with an area selected, Copy
    /// text copies its text).
    fn open_snip(&mut self, text: bool) {
        if self.recording.is_some() {
            return; // the snip overlay would end up in the recording
        }
        if let Some(o) = &mut self.overlay {
            if o.visible {
                if o.is_record() {
                    self.switch_overlay(false, text); // the record picker is open: snip instead
                } else if o.is_text() != text {
                    let a = o.set_text_mode(&self.gfx, text);
                    self.apply(a);
                } else {
                    o.hide(&self.gfx); // hotkey again = cancel
                    self.disarm();
                }
                return;
            }
        }
        if (self.gfx.is_lost() || self.overlay.is_none()) && !self.recover_gfx() {
            return;
        }
        self.sync_overlay_keys();
        self.hide_toast_for_capture();
        let cap = match Capture::grab(&self.gfx, &mut self.dup, true) {
            Ok(c) => c,
            Err(e) => {
                self.tray.balloon("Clack", &format!("Screen capture failed: {e}"), true);
                return;
            }
        };
        let Some(overlay) = &mut self.overlay else { return };
        let shown = if text { overlay.begin_text(&self.gfx, cap, &self.cfg) } else { overlay.begin(&self.gfx, cap, &self.cfg) };
        if let Err(e) = shown {
            overlay.hide(&self.gfx);
            if self.gfx.is_lost() && self.recover_gfx() {
                report_error("The graphics device was reset. Please try again.");
            } else {
                report_error(&format!("Couldn't show the snipping overlay: {e}"));
            }
        }
    }

    // ------------------------------------------------------------------ screen recording

    /// "Start / stop recording" key: starts recording the area being picked (else what the
    /// cursor points at), or stops a running recording and keeps it. Does nothing otherwise.
    /// Same as the picker's Record button and the bar's Stop button.
    fn record_start_stop(&mut self) {
        if self.recording.is_some() {
            self.finish_recording();
            return;
        }
        if let Some(o) = &mut self.overlay {
            if o.visible && o.is_record() {
                let a = o.record_now();
                self.apply(a);
            }
        }
    }

    /// "Record" key: shows or hides the area picker; while recording, stops and discards.
    fn start_record(&mut self) {
        if self.recording.is_some() {
            self.discard_recording();
            return;
        }
        if let Some(o) = &mut self.overlay {
            if o.visible {
                if o.is_record() {
                    o.hide(&self.gfx); // picker open: the key closes it
                    self.disarm();
                } else {
                    self.switch_overlay(true, false); // a snip is open: record instead
                }
                return;
            }
        }
        if (self.gfx.is_lost() || self.overlay.is_none()) && !self.recover_gfx() {
            return;
        }
        self.sync_overlay_keys();
        self.hide_toast_for_capture();
        let cap = match Capture::layout(&self.gfx) {
            Ok(c) => c,
            Err(e) => {
                self.tray.balloon("Clack", &format!("Couldn't start recording: {e}"), true);
                return;
            }
        };
        let Some(overlay) = &mut self.overlay else { return };
        if let Err(e) = overlay.begin_record(&self.gfx, cap, &self.cfg) {
            overlay.hide(&self.gfx);
            report_error(&format!("Couldn't show the recording overlay: {e}"));
            return;
        }
        self.sync_arm();
    }

    /// Switches the open overlay to recording (`record`) or to snipping (`text`: Text mode),
    /// keeping the selected area: from its toggle, its key, or the other kind's global shortcut.
    fn switch_overlay(&mut self, record: bool, text: bool) {
        if self.recording.is_some() {
            return;
        }
        let Some(o) = &self.overlay else { return };
        if !o.visible || o.is_record() == record {
            return;
        }
        let cap = if record {
            Capture::layout(&self.gfx)
        } else {
            // Free the armed recorder's duplication first. The picker is excluded from
            // capture, so the screenshot shows the desktop under it.
            self.disarm();
            self.hide_toast_for_capture();
            Capture::grab(&self.gfx, &mut self.dup, true)
        };
        let cap = match cap {
            Ok(c) => c,
            Err(e) => {
                self.tray.balloon("Clack", &format!("Screen capture failed: {e}"), true);
                return;
            }
        };
        let Some(o) = &mut self.overlay else { return };
        let action = match o.switch_kind(&self.gfx, cap, record, text) {
            Ok(a) => a,
            Err(e) => {
                o.hide(&self.gfx);
                self.disarm();
                report_error(&format!("Couldn't switch the overlay: {e}"));
                return;
            }
        };
        if record {
            self.sync_arm();
        }
        self.apply(action);
    }

    /// A recording asked for from outside (an `ms-screenclip:` link): shows the area picker when
    /// nothing is going on. Unlike the Record key it never discards a recording or closes an
    /// overlay, because the request may not come from the user.
    fn open_record_picker(&mut self) {
        if self.recording.is_some() || self.overlay.as_ref().is_some_and(|o| o.visible) {
            return;
        }
        self.start_record();
    }

    /// While the area is being picked, keeps a recorder armed on the monitor it will be on,
    /// so pressing Record starts capturing at once (device creation takes 100–300 ms).
    fn sync_arm(&mut self) {
        if self.recording.is_some() {
            return;
        }
        let Some(target) = self.overlay.as_ref().and_then(|o| o.record_target()) else { return };
        if self.armed_on == Some(target) && self.recorder.is_some() {
            return;
        }
        self.disarm();
        self.recorder = Some(Recorder::arm(rect_i(target)));
        self.armed_on = Some(target);
    }

    fn disarm(&mut self) {
        if self.recording.is_some() {
            return;
        }
        self.armed_on = None;
        if let Some(r) = self.recorder.take() {
            drop_recorder(r);
        }
    }

    fn begin_recording(&mut self, region: Rect, monitor: Rect, work: Rect, scale: f32, fps: u32) {
        if let Some(o) = &mut self.overlay {
            o.store_ui_state();
            o.hide(&self.gfx);
        }
        self.hide_toast_for_capture();
        unsafe {
            let _ = DwmFlush(); // the overlay is gone from the screen before capturing starts
        }
        if self.armed_on != Some(monitor) || self.recorder.is_none() {
            self.disarm();
            self.recorder = Some(Recorder::arm(rect_i(monitor)));
        }
        self.armed_on = None;
        let Some(rec) = &self.recorder else { return };
        rec.start(Spec { region: rect_i(region), max_fps: fps, codec: Codec::Auto, scale, verify: false });
        if self.recui.is_none() {
            match RecUi::new(&self.gfx, RECBAR_CLASS, RECBORDER_CLASS, self.hinst) {
                Ok(ui) => self.recui = Some(ui),
                Err(e) => report_error(&format!("Couldn't show the recording controls: {e}")),
            }
        }
        if let Some(ui) = &mut self.recui {
            ui.show(&self.gfx, region, monitor, work, scale);
        }
        self.recording = Some(RecSession { region, monitor, work, scale });
        unsafe {
            SetTimer(Some(self.main), TIMER_REC_TICK, 100, None);
        }
    }

    fn rec_tick(&mut self) {
        let Some(rec) = &self.recorder else {
            unsafe {
                let _ = KillTimer(Some(self.main), TIMER_REC_TICK);
            }
            return;
        };
        if rec.finished() {
            self.finish_recording(); // ended by itself (display change, error)
            return;
        }
        let live = rec.live();
        if let Some(ui) = &mut self.recui {
            ui.update(&self.gfx, live.elapsed_ms, live.bytes);
        }
    }

    fn end_session(&mut self) -> Option<RecSession> {
        unsafe {
            let _ = KillTimer(Some(self.main), TIMER_REC_TICK);
        }
        if let Some(ui) = &mut self.recui {
            ui.hide(&self.gfx);
        }
        self.recording.take()
    }

    fn finish_recording(&mut self) {
        let Some(session) = self.end_session() else { return };
        let Some(rec) = self.recorder.take() else { return };
        self.job_seq += 1;
        let id = self.job_seq;
        let s = session.scale;
        let y = session.work.y1 - 110.0 * s;
        let anchor = Rect::new(session.region.cx(), y, session.region.cx(), y);
        if let Some(t) = &mut self.toast {
            t.show_working(&self.gfx, id, "Finishing recording…", "Writing final frames…", anchor, s);
        }
        match rec.stop() {
            Ok(out) => {
                match &out.warning {
                    Some(w) => self.toast_finish(id, Kind::Error, "Recording stopped early", w, None, 6.0),
                    None => {
                        if let Some(t) = &mut self.toast {
                            t.hide(&self.gfx); // the editor takes over
                        }
                    }
                }
                self.open_editor(Arc::new(out.rec), session.work, session.scale);
            }
            Err(e) => self.toast_finish(id, Kind::Error, "Recording failed", &e, None, 6.0),
        }
    }

    fn open_editor(&mut self, rec: Arc<Recording>, work: Rect, scale: f32) {
        if self.gfx.is_lost() && !self.recover_gfx() {
            return;
        }
        let ui = UiState::load();
        match editor::create_window(EDITOR_CLASS, self.hinst).and_then(|h| Editor::open(&self.gfx, h, rec, work, scale, &ui)) {
            Ok(e) => self.editors.push(e),
            Err(e) => report_error(&format!("Couldn't open the recording editor: {e}")),
        }
    }

    fn close_editor(&mut self, hwnd: HWND) {
        if let Some(i) = self.editors.iter().position(|e| e.hwnd() == hwnd) {
            let mut e = self.editors.remove(i);
            e.destroy();
        }
    }

    // ------------------------------------------------------------------ image editor

    fn cursor_work_rect() -> Rect {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
        unsafe {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                let r = mi.rcWork;
                return Rect::new(r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
            }
        }
        Rect::xywh(0.0, 0.0, 1920.0, 1040.0)
    }

    fn begin_image_edit(&mut self, bgra: Vec<u8>, w: u32, h: u32, annots: Vec<Annot>, work: Rect) {
        if let Some(o) = &mut self.overlay {
            o.store_ui_state();
            o.hide(&self.gfx);
        }
        let img = ImageBuf::from_pbgra(w, h, bgra);
        self.open_image_editor(img, annots, work, true, None);
    }

    fn open_image_editor(&mut self, img: ImageBuf, annots: Vec<Annot>, work: Rect, unsaved_snip: bool, title: Option<&str>) {
        if self.gfx.is_lost() && !self.recover_gfx() {
            return;
        }
        let ui = UiState::load();
        match imgedit::create_window(IMGEDIT_CLASS, self.hinst)
            .and_then(|h| ImageEditor::open(&self.gfx, h, img, annots, work, &ui, unsaved_snip, title))
        {
            Ok(ed) => self.img_editors.push(ed),
            Err(e) => report_error(&format!("Couldn't open the image editor: {e}")),
        }
    }

    fn open_clipboard_image(&mut self) {
        match clipboard::get_image(self.main) {
            Ok(Some(img)) => {
                let work = Self::cursor_work_rect();
                self.open_image_editor(img, Vec::new(), work, false, Some("Clipboard"));
            }
            Ok(None) => self.tray.balloon("Clack", "There is no image on the clipboard.", false),
            Err(e) => self.tray.balloon("Clack", &format!("Couldn't read clipboard image: {e}"), true),
        }
    }

    fn open_image_file(&mut self, path: &std::path::Path) {
        match imageio::decode_file(path) {
            Ok(img) => {
                let work = Self::cursor_work_rect();
                let name = path.file_name().and_then(|s| s.to_str());
                self.open_image_editor(img, Vec::new(), work, false, name);
            }
            Err(e) => self.tray.balloon("Clack", &e, true),
        }
    }

    fn close_img_editor(&mut self, hwnd: HWND) {
        if let Some(i) = self.img_editors.iter().position(|e| e.hwnd() == hwnd) {
            let mut e = self.img_editors.remove(i);
            e.destroy();
            // A large image leaves hundreds of MB of driver upload memory behind otherwise.
            self.gfx.trim_memory();
        }
    }

    fn on_img_editor_action(&mut self, hwnd: HWND, a: ImgEditorAction) {
        match a {
            ImgEditorAction::None => {}
            ImgEditorAction::Discard => self.close_img_editor(hwnd),
            ImgEditorAction::OpenFile(path) => self.open_image_file(&path),
            ImgEditorAction::Export { pbgra, w, h, format, copy, anchor, scale } => {
                self.job_seq += 1;
                let id = self.job_seq;
                // Save and Copy both work like a snip (and like the recording editor): the editor
                // hides at once, closes once the file is written, and comes back if that fails.
                if let Some(e) = self.img_editors.iter().find(|e| e.hwnd() == hwnd) {
                    UiState::update(|s| e.store_prefs(s));
                    e.hide();
                }
                self.img_exports.push((id, hwnd));
                let detail = match format {
                    ImgFormat::Png => "Encoding PNG…",
                    ImgFormat::Jpg => "Encoding JPG…",
                };
                if let Some(t) = &mut self.toast {
                    t.show_working(&self.gfx, id, if copy { "Saving & copying…" } else { "Saving…" }, detail, anchor, scale);
                }
                let content = match format {
                    ImgFormat::Png => export::Content::Image(pbgra),
                    ImgFormat::Jpg => export::Content::ImageJpg(pbgra),
                };
                export::spawn(
                    export::Job {
                        id,
                        content,
                        w,
                        h,
                        dir: self.cfg.save_dir(),
                        pattern: self.cfg.file_name.clone(),
                        copy,
                        copy_image: self.cfg.copy_image_data,
                    },
                    self.main,
                );
            }
        }
    }

    fn on_editor_action(&mut self, hwnd: HWND, a: EditorAction) {
        match a {
            EditorAction::None => {}
            EditorAction::Discard => self.close_editor(hwnd),
            EditorAction::Waiting { copy, what } => {
                self.begin_rec_export(hwnd, copy, &format!("Exporting {what}…"));
            }
            EditorAction::Progress(p) => {
                if let (Some(id), Some(t)) = (self.rec_job(hwnd), &mut self.toast) {
                    t.set_progress(id, 0.9 * p);
                }
            }
            EditorAction::Export(x) => self.save_recording(hwnd, x),
            EditorAction::Failed { what, error } => {
                let Some(i) = self.rec_exports.iter().position(|(_, h)| *h == hwnd) else { return };
                let (id, _) = self.rec_exports.remove(i);
                if let Some(ed) = self.editors.iter_mut().find(|e| e.hwnd() == hwnd) {
                    ed.show_again();
                }
                self.toast_finish(id, Kind::Error, &format!("Couldn't export {what}"), &error, None, 6.0);
            }
        }
    }

    fn rec_job(&self, hwnd: HWND) -> Option<u64> {
        self.rec_exports.iter().find(|(_, h)| *h == hwnd).map(|(id, _)| *id)
    }

    /// Save / Copy in an editor: like a snip, the editor goes out of sight at once and a toast
    /// takes its place, with progress, then the result. Returns the toast's job id.
    fn begin_rec_export(&mut self, hwnd: HWND, copy: bool, detail: &str) -> u64 {
        if let Some(id) = self.rec_job(hwnd) {
            return id;
        }
        self.job_seq += 1;
        let id = self.job_seq;
        self.rec_exports.push((id, hwnd));
        let Some(e) = self.editors.iter_mut().find(|e| e.hwnd() == hwnd) else { return id };
        UiState::update(|s| e.store_prefs(s)); // the choices used last open the next recording
        let (anchor, scale) = e.toast_anchor();
        e.hide();
        if let Some(t) = &mut self.toast {
            t.show_working(&self.gfx, id, if copy { "Saving & copying…" } else { "Saving…" }, detail, anchor, scale);
        }
        id
    }

    /// Writes an exported recording to the recordings folder (and the clipboard), like a snip.
    /// The editor closes once it is written (and comes back if that fails).
    fn save_recording(&mut self, hwnd: HWND, x: editor::Export) {
        let id = self.begin_rec_export(hwnd, x.copy, "Writing file…");
        export::spawn(
            export::Job {
                id,
                content: export::Content::Encoded { bytes: x.bytes, ext: x.ext },
                w: x.w,
                h: x.h,
                dir: self.cfg.recordings_dir(),
                pattern: "Recording {date} {time}".into(),
                copy: x.copy,
                copy_image: false,
            },
            self.main,
        );
    }

    fn discard_recording(&mut self) {
        if self.end_session().is_none() {
            return;
        }
        if let Some(r) = self.recorder.take() {
            drop_recorder(r);
        }
    }

    fn on_rec_action(&mut self, a: RecAction) {
        match a {
            RecAction::None => {}
            RecAction::Stop => self.finish_recording(),
            RecAction::Discard => self.discard_recording(),
            RecAction::Pause | RecAction::Resume => {
                let pause = matches!(a, RecAction::Pause);
                if let Some(r) = &self.recorder {
                    if pause {
                        r.pause();
                    } else {
                        r.resume();
                    }
                }
                if let Some(ui) = &mut self.recui {
                    ui.set_paused(&self.gfx, pause);
                }
            }
        }
    }

    /// "Capture screen": the monitor under the cursor goes straight to file + clipboard.
    fn capture_screen(&mut self) {
        if self.overlay.as_ref().is_some_and(|o| o.visible) {
            return;
        }
        if self.gfx.is_lost() && !self.recover_gfx() {
            return;
        }
        self.hide_toast_for_capture();
        let mut pt = POINT::default();
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt);
        }
        let shot = match capture::grab_monitor(&self.gfx, &mut self.dup, pt) {
            Ok(s) => s,
            Err(e) => {
                self.tray.balloon("Clack", &format!("Screen capture failed: {e}"), true);
                return;
            }
        };
        self.job_seq += 1;
        let id = self.job_seq;
        let s = shot.scale;
        let y = shot.work.y1 - 110.0 * s;
        let anchor = Rect::new(shot.work.cx(), y, shot.work.cx(), y);
        if let Some(t) = &mut self.toast {
            t.show_working(&self.gfx, id, "Saving & copying…", "Encoding PNG…", anchor, s);
        }
        export::spawn(
            export::Job {
                id,
                content: export::Content::Image(shot.bgra),
                w: shot.w,
                h: shot.h,
                dir: self.cfg.save_dir(),
                pattern: self.cfg.file_name.clone(),
                copy: true,
                copy_image: self.cfg.copy_image_data,
            },
            self.main,
        );
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::Closed => {
                if let Some(o) = &self.overlay {
                    o.store_ui_state();
                }
                self.disarm();
            }
            Action::Record { region, monitor, work, scale, fps } => self.begin_recording(region, monitor, work, scale, fps),
            Action::Edit { bgra, w, h, annots, work } => self.begin_image_edit(bgra, w, h, annots, work),
            Action::Switch { record, text } => self.switch_overlay(record, text),
            Action::Recognize { id, bgra, w, h, scale } => ocr::spawn(ocr::Job { id, bgra, w, h, scale }, self.main),
            Action::CopyText { text, rows, anchor, scale } => self.copy_text(text, rows, anchor, scale),
            Action::Export { bgra, w, h, copy, anchor, scale } => {
                self.job_seq += 1;
                let id = self.job_seq;
                if let Some(t) = &mut self.toast {
                    t.show_working(&self.gfx, id, if copy { "Saving & copying…" } else { "Saving…" }, "Encoding PNG…", anchor, scale);
                }
                export::spawn(
                    export::Job {
                        id,
                        content: export::Content::Image(bgra),
                        w,
                        h,
                        dir: self.cfg.save_dir(),
                        pattern: self.cfg.file_name.clone(),
                        copy,
                        copy_image: self.cfg.copy_image_data,
                    },
                    self.main,
                );
            }
        }
    }

    fn on_export_done(&mut self, out: Outcome) {
        let hold = self.cfg.toast_seconds;
        let recording = self.rec_exports.iter().position(|(id, _)| *id == out.id).map(|i| self.rec_exports.remove(i).1);
        if let Some(hwnd) = recording {
            if out.result.is_ok() {
                self.close_editor(hwnd); // done with this recording
            } else if let Some(e) = self.editors.iter_mut().find(|e| e.hwnd() == hwnd) {
                e.show_again(); // nothing lost: try again or pick another folder
            }
        }
        let img_ed = self.img_exports.iter().position(|(id, _)| *id == out.id).map(|i| self.img_exports.remove(i));
        if let Some((_, hwnd)) = img_ed {
            if out.result.is_ok() {
                self.close_img_editor(hwnd);
            } else if let Some(e) = self.img_editors.iter().find(|e| e.hwnd() == hwnd) {
                e.show_again(); // nothing lost: try again or pick another folder
            }
        }
        match out.result {
            Ok(path) => {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let detail = format!("{name}  ·  {}×{}  ·  {}", out.w, out.h, human_bytes(out.bytes));
                if !out.copy {
                    self.toast_finish(out.id, Kind::Success, "Saved", &detail, Some(path), hold);
                    return;
                }
                let Some(mut payload) = out.payload else { return };
                if payload.publish(self.main) {
                    self.pending_clip = None;
                    self.toast_finish(out.id, Kind::Success, "Copied to clipboard", &detail, Some(path), hold);
                } else {
                    self.toast_finish(out.id, Kind::Waiting, "Saved · waiting for the clipboard…", &detail, Some(path.clone()), hold);
                    self.wait_for_clipboard(PendingClip {
                        payload,
                        tries: 0,
                        job: out.id,
                        path: Some(path),
                        detail,
                        done: "Copied to clipboard".into(),
                        busy: "Saved, but the clipboard is busy".into(),
                    });
                }
            }
            Err(msg) => {
                let title = if recording.is_some() { "Couldn't save recording" } else { "Couldn't save snip" };
                self.toast_finish(out.id, Kind::Error, title, &msg, None, 6.0);
            }
        }
    }

    fn retry_clipboard(&mut self) {
        let hold = self.cfg.toast_seconds;
        let Some(p) = &mut self.pending_clip else {
            unsafe {
                let _ = KillTimer(Some(self.main), TIMER_CLIPBOARD);
            }
            return;
        };
        p.tries += 1;
        let ok = p.payload.publish(self.main);
        if ok || p.tries >= CLIPBOARD_MAX_TRIES {
            unsafe {
                let _ = KillTimer(Some(self.main), TIMER_CLIPBOARD);
            }
            let p = self.pending_clip.take().unwrap();
            if ok {
                self.toast_finish(p.job, Kind::Success, &p.done, &p.detail, p.path, hold);
            } else {
                self.toast_finish(p.job, Kind::Error, &p.busy, "Another app is holding the clipboard", p.path, 7.0);
            }
        }
    }

    fn wait_for_clipboard(&mut self, p: PendingClip) {
        self.pending_clip = Some(p);
        unsafe {
            SetTimer(Some(self.main), TIMER_CLIPBOARD, CLIPBOARD_RETRY_MS, None);
        }
    }

    // ------------------------------------------------------------------ text recognition

    /// Text mode's Copy: the chosen text to the clipboard (retried while another app holds it).
    fn copy_text(&mut self, text: String, rows: usize, anchor: Rect, scale: f32) {
        let hold = self.cfg.toast_seconds;
        self.job_seq += 1;
        let id = self.job_seq;
        let title = if rows == 1 { "Copied 1 line of text".to_string() } else { format!("Copied {rows} lines of text") };
        // The first line as a preview (the toast is at most 560 px wide).
        let first = text.lines().next().unwrap_or_default().replace('\t', "  ");
        let detail = if first.chars().count() > 60 { format!("{}…", first.chars().take(59).collect::<String>()) } else { first };
        if let Some(t) = &mut self.toast {
            t.show_working(&self.gfx, id, "Copying text…", "", anchor, scale);
        }
        let Some(mut payload) = clipboard::text_payload(&text) else {
            self.toast_finish(id, Kind::Error, "Couldn't copy the text", "Out of memory", None, 6.0);
            return;
        };
        if payload.publish(self.main) {
            self.pending_clip = None;
            self.toast_finish(id, Kind::Success, &title, &detail, None, hold);
        } else {
            self.toast_finish(id, Kind::Waiting, "Waiting for the clipboard…", &detail, None, hold);
            self.wait_for_clipboard(PendingClip {
                payload,
                tries: 0,
                job: id,
                path: None,
                detail,
                done: title,
                busy: "Couldn't copy the text: the clipboard is busy".into(),
            });
        }
    }

    fn toast_finish(&mut self, job: u64, kind: Kind, title: &str, detail: &str, path: Option<PathBuf>, hold: f32) {
        let hover = if path.is_some() { "Click to show in folder" } else { "" };
        if let Some(t) = &mut self.toast {
            t.finish(&self.gfx, job, kind, title, detail, hover, path, hold);
        }
    }

    // ------------------------------------------------------------------ settings window

    fn model(&self) -> Model {
        let screenclip = tray::screenclip_supported().then(tray::screenclip_default);
        Model::from_config(&self.cfg, tray::autostart_enabled(), screenclip, self.update_state.clone(), self.ocr_language.clone())
    }

    fn open_settings(&mut self) {
        if self.gfx.is_lost() && !self.recover_gfx() {
            return;
        }
        // Languages can be added while Clack runs: look again each time.
        ocr::probe_language(self.main);
        let model = self.model();
        if self.settings.is_none() {
            let created = settings::create_window(SETTINGS_CLASS, self.hinst)
                .and_then(|h| SettingsWindow::new(&self.gfx, h, model.clone()));
            match created {
                Ok(s) => self.settings = Some(s),
                Err(e) => {
                    self.tray.balloon("Clack", &format!("Couldn't open Settings: {e}"), true);
                    return;
                }
            }
        }
        let errors = self.hotkey_errors.clone();
        if let Some(s) = &mut self.settings {
            for slot in ALL_SLOTS {
                s.hotkey_result(slot, errors[slot_index(slot)].clone().map_or(Ok(()), Err));
            }
            s.show(&self.gfx, model);
        }
    }

    fn sync_settings(&mut self) {
        let model = self.model();
        if let Some(s) = &mut self.settings {
            s.sync(model);
        }
    }

    /// Applies one edit from the settings window (everything except the modal ones).
    fn apply_edit(&mut self, e: Edit) {
        match e {
            Edit::Hotkey(slot, hk) => {
                let r = self.set_hotkey(slot, hk);
                if let Some(s) = &mut self.settings {
                    s.hotkey_result(slot, r);
                }
            }
            Edit::ResetOverlayKeys => {
                let results = self.reset_overlay_keys();
                if let Some(s) = &mut self.settings {
                    for (slot, r) in results {
                        s.hotkey_result(slot, r);
                    }
                }
            }
            Edit::Toggle(f, v) => {
                let b = if v { "true" } else { "false" };
                match f {
                    Field::CopyImage => {
                        self.cfg.copy_image_data = v;
                        save_value("copy_image_data", b);
                    }
                    Field::Magnifier => {
                        self.cfg.magnifier = v;
                        save_value("magnifier", b);
                    }
                    Field::ImageEditor => {
                        self.cfg.image_editor = v;
                        save_value("image_editor", b);
                        // While the editor was off, its key may have gone to another overlay
                        // key; turning it on never takes it back (as with keys added later).
                        if let Some(h) = self.hotkeys[slot_index(Slot::Edit)].filter(|_| v) {
                            if self.hotkey_conflict(Slot::Edit, h).is_some() {
                                let _ = self.set_hotkey(Slot::Edit, None);
                                self.sync_settings();
                            }
                        }
                        self.sync_overlay_keys();
                    }

                    Field::Autostart => {
                        if !tray::set_autostart(v) {
                            report_error("Couldn't update the startup setting.");
                        }
                    }
                    Field::CheckUpdates => {
                        self.cfg.check_updates = v;
                        save_value("check_updates", b);
                    }
                }
            }
            Edit::Dim(v) => {
                self.cfg.dim = v;
                save_value("dim", &format!("{v:.2}"));
            }
            Edit::ToastSeconds(v) => {
                self.cfg.toast_seconds = v;
                save_value("toast_seconds", &format!("{v:.1}"));
            }
            Edit::FileName(name) => {
                self.cfg.file_name = name.clone();
                save_value("file_name", &config::toml_string(&name));
            }
            Edit::CheckUpdates => self.check_updates(false),
            Edit::InstallUpdate => self.install_update(),
            Edit::PickFolder(_) | Edit::OpenFolder(_) | Edit::OpenConfigFile | Edit::OpenReleases | Edit::SetUpScreenclip => {}
        }
        self.sync_settings();
    }

    fn check_updates(&mut self, silent: bool) {
        if matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Downloading { .. } | UpdateState::Verifying { .. }
        ) {
            return;
        }
        UiState::update(|s| s.last_update_check = updater::unix_now());
        if !silent {
            self.update_state = UpdateState::Checking;
            self.sync_settings();
        }
        self.updater.spawn_check(self.main, silent);
    }

    fn install_update(&mut self) {
        let Some(avail) = self.available_update.clone() else { return };
        if matches!(self.update_state, UpdateState::Downloading { .. } | UpdateState::Verifying { .. }) {
            return;
        }
        self.update_state = UpdateState::Downloading { version: avail.version.clone(), percent: 0 };
        self.sync_settings();
        self.updater.spawn_install(self.main, avail);
    }

    fn on_update_news(&mut self) {
        let mut should_quit = false;
        for news in self.updater.poll() {
            match news {
                UpdateNews::CheckDone { silent, result } => match result {
                    Ok(Some(avail)) => {
                        let version = avail.version.clone();
                        self.available_update = Some(avail);
                        self.update_state = UpdateState::Available {
                            version: version.clone(),
                            can_install: updater::signing_configured(),
                        };
                        if silent {
                            self.tray.balloon(
                                &format!("Clack {version} is available"),
                                "Click to open Settings and update.",
                                false,
                            );
                        }
                    }
                    Ok(None) => {
                        self.available_update = None;
                        if !silent {
                            self.update_state = UpdateState::UpToDate;
                        }
                    }
                    Err(e) => {
                        if !silent {
                            self.update_state = UpdateState::Error(e);
                        }
                    }
                },
                UpdateNews::Progress { version, percent } => {
                    self.update_state = UpdateState::Downloading { version, percent };
                }
                UpdateNews::Verifying { version } => {
                    self.update_state = UpdateState::Verifying { version };
                }
                UpdateNews::ReadyToInstall { version, installer } => match updater::launch_installer(&installer) {
                    Ok(()) => {
                        should_quit = true;
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&installer);
                        self.update_state = UpdateState::Error(format!("Clack {version}: {e}"));
                    }
                },
                UpdateNews::InstallError(e) => {
                    self.update_state = UpdateState::Error(e);
                }
            }
        }
        self.sync_settings();
        if should_quit {
            self.quit();
        }
    }

    fn set_folder(&mut self, which: Folder, folder: PathBuf) {
        let s = folder.display().to_string();
        let key = match which {
            Folder::Screenshots => {
                self.cfg.save_folder = s.clone();
                "save_folder"
            }
            Folder::Recordings => {
                self.cfg.recordings_folder = s.clone();
                "recordings_folder"
            }
        };
        save_value(key, &config::toml_string(&s));
        self.sync_settings();
    }

    fn folder(&self, which: Folder) -> PathBuf {
        match which {
            Folder::Screenshots => self.cfg.save_dir(),
            Folder::Recordings => self.cfg.recordings_dir(),
        }
    }

    fn menu_command(&mut self, cmd: usize) {
        match cmd {
            tray::ID_SNIP => self.start_snip(),
            tray::ID_SCREEN => self.capture_screen(),
            tray::ID_TEXT => self.start_text(),
            tray::ID_RECORD if self.recording.is_some() => self.finish_recording(),
            tray::ID_RECORD => self.start_record(),
            tray::ID_EDIT_CLIPBOARD => self.open_clipboard_image(),
            tray::ID_OPEN_FOLDER => tray::open_folder(&self.cfg.save_dir()),
            tray::ID_OPEN_RECORDINGS => tray::open_folder(&self.cfg.recordings_dir()),
            tray::ID_UPDATE | tray::ID_SETTINGS => self.open_settings(),
            tray::ID_QUIT => self.quit(),
            _ => {}
        }
    }

    fn quit(&mut self) {
        self.discard_recording();
        for mut e in self.editors.drain(..) {
            e.destroy();
        }
        for mut e in self.img_editors.drain(..) {
            e.destroy();
        }
        if let Some(r) = self.recorder.take() {
            drop(r); // joins: the temp file is deleted before we exit
        }
        if let Some(o) = &mut self.overlay {
            o.store_ui_state();
            o.hide(&self.gfx);
        }
        if let Some(s) = &mut self.settings {
            s.hide(&self.gfx);
        }
        self.settings = None;
        self.tray.remove();
        unsafe {
            for slot in SLOTS {
                let _ = UnregisterHotKey(Some(self.main), slot_id(slot));
            }
            PostQuitMessage(0);
        }
    }

    fn on_main(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_HOTKEY => match wp.0 as i32 {
                id if id == slot_id(Slot::Snip) => self.start_snip(),
                id if id == slot_id(Slot::Screen) => self.capture_screen(),
                id if id == slot_id(Slot::Text) => self.start_text(),
                id if id == slot_id(Slot::Record) => self.start_record(),
                id if id == slot_id(Slot::RecordStart) => self.record_start_stop(),
                _ => {}
            },
            WM_COMMAND_FROM_CLI => match wp.0 {
                CMD_SNIP => self.start_snip(),
                CMD_SCREEN => self.capture_screen(),
                CMD_TEXT => self.start_text(),
                CMD_RECORD => self.start_record(),
                CMD_RECORD_START => self.record_start_stop(),
                CMD_RECORD_PICKER => self.open_record_picker(),
                CMD_SETTINGS => self.open_settings(),
                CMD_QUIT => self.quit(),
                _ => {}
            },
            WM_TRAY => {
                let ev = loword(lp.0) as u32;
                // NOTIFYICON_VERSION_4: NIN_SELECT (=WM_USER) on left click.
                const NIN_SELECT: u32 = WM_USER;
                const NIN_KEYSELECT: u32 = WM_USER + 1;
                const NIN_BALLOONUSERCLICK: u32 = WM_USER + 5;
                if ev == NIN_SELECT || ev == NIN_KEYSELECT || ev == NIN_BALLOONUSERCLICK {
                    self.open_settings();
                }
            }
            WM_TIMER => match wp.0 {
                TIMER_CONFIG => {
                    unsafe {
                        let _ = KillTimer(Some(self.main), TIMER_CONFIG);
                    }
                    self.reload_config();
                }
                TIMER_CLIPBOARD => self.retry_clipboard(),
                TIMER_REC_TICK => self.rec_tick(),
                TIMER_UPDATE_CHECK => {
                    unsafe {
                        let _ = KillTimer(Some(self.main), TIMER_UPDATE_CHECK);
                    }
                    self.check_updates(true);
                }
                _ => {}
            },
            WM_UPDATE_NEWS => self.on_update_news(),
            WM_EXPORT_PROGRESS => {
                if let Some(t) = &mut self.toast {
                    t.set_progress(wp.0 as u64, lp.0 as f32 / 1000.0);
                }
            }
            WM_EXPORT_DONE => {
                let out = unsafe { Box::from_raw(lp.0 as *mut Outcome) };
                self.on_export_done(*out);
            }
            ocr::WM_OCR_DONE => {
                // The open overlay's Text mode asked for it (an old one is dropped there).
                let out = unsafe { Box::from_raw(lp.0 as *mut ocr::Outcome) };
                if let Some(o) = &mut self.overlay {
                    o.text_ready(&self.gfx, *out);
                }
            }
            ocr::WM_OCR_LANGUAGE => {
                let lang = unsafe { Box::from_raw(lp.0 as *mut Option<String>) };
                self.ocr_language = Some(*lang);
                self.sync_settings();
            }
            WM_SHOW_ERRORS => {
                let errs: Vec<String> = ERRORS.with(|e| std::mem::take(&mut *e.borrow_mut()));
                if let Some(last) = errs.last() {
                    self.tray.balloon("Clack", last, true);
                }
            }
            WM_DISPLAYCHANGE => {
                if let Some(o) = &mut self.overlay {
                    o.hide(&self.gfx);
                }
                self.disarm();
            }
            WM_ENDSESSION => self.tray.remove(),
            WM_CLOSE => {} // the hidden main window lives as long as the app
            m if m == TASKBAR_CREATED.load(Ordering::Relaxed) && m != 0 => {
                self.tray.readd("Clack");
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

/// Writes one config value; the in-memory config is already updated by the caller, so the
/// file-watcher reload that follows changes nothing.
fn save_value(key: &str, toml_value: &str) {
    if let Err(e) = config::set_config_value(key, toml_value) {
        report_error(&format!("Couldn't save the settings: {e}"));
    }
}

/// Menus and dialogs run their own modal loops, so they must run without holding the
/// App borrow (otherwise every message during the menu would be dropped).
fn tray_menu(hwnd: HWND, wp: WPARAM) {
    let info = with_app(|app| tray::MenuInfo {
        hotkey: app.cfg.hotkey.clone(),
        screen_hotkey: app.cfg.screen_hotkey.clone(),
        text_hotkey: app.cfg.text_hotkey.clone(),
        record_hotkey: app.cfg.record_hotkey.clone(),
        record_start_hotkey: app.cfg.record_start_hotkey.clone(),
        recording: app.recording.is_some(),
        image_editor: app.cfg.image_editor,
        update_version: app.available_update.as_ref().map(|a| a.version.clone()),
    });
    let Some(info) = info else { return };
    let at = POINT { x: loword(wp.0 as isize), y: crate::util::hiword(wp.0 as isize) };
    let cmd = tray::show_menu(hwnd, at, &info);
    if cmd == tray::ID_OPEN_IMAGE {
        let dir = with_app(|app| app.cfg.save_dir()).unwrap_or_default();
        if let Some(path) = tray::pick_image(hwnd, &dir) {
            with_app(|app| app.open_image_file(&path));
        }
    } else if cmd != 0 {
        with_app(|app| app.menu_command(cmd));
    }
}

/// Settings edits that open dialogs or other apps run outside the App borrow.
fn apply_settings_edit(hwnd: HWND, e: Edit) {
    match e {
        Edit::PickFolder(which) => {
            let current = with_app(|app| app.folder(which)).unwrap_or_default();
            let title = match which {
                Folder::Screenshots => "Choose where Clack saves screenshots",
                Folder::Recordings => "Choose where Clack saves recordings",
            };
            if let Some(folder) = tray::pick_folder(hwnd, &current, title) {
                with_app(|app| app.set_folder(which, folder));
            }
        }
        Edit::OpenFolder(which) => {
            if let Some(dir) = with_app(|app| app.folder(which)) {
                tray::open_folder(&dir);
            }
        }
        Edit::OpenConfigFile => tray::open_file(&config::config_path()),
        Edit::OpenReleases => tray::open_url(updater::RELEASES_URL),
        Edit::SetUpScreenclip => {
            if tray::register_screenclip() {
                tray::open_default_apps();
            } else {
                report_error("Couldn't register Clack for Win+Shift+S.");
            }
        }
        e => {
            with_app(|app| app.apply_edit(e));
        }
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TRAY && loword(lp.0) as u32 == WM_CONTEXTMENU {
        tray_menu(hwnd, wp);
        return LRESULT(0);
    }
    if let Some(Some(r)) = with_app(|app| app.on_main(msg, wp, lp)) {
        return r;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = with_app(|app| {
        let overlay = app.overlay.as_mut()?;
        let (res, action) = overlay.handle(&app.gfx, hwnd, msg, wp, lp);
        app.apply(action);
        if app.overlay.as_ref().is_some_and(|o| o.visible && o.is_record()) {
            app.sync_arm();
        }
        res
    });
    match r {
        Some(Some(r)) => r,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn editor_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = with_app(|app| {
        let ed = app.editors.iter_mut().find(|e| e.hwnd() == hwnd)?;
        let (res, action) = ed.handle(&app.gfx, msg, wp, lp);
        app.on_editor_action(hwnd, action);
        res
    });
    match r {
        Some(Some(r)) => r,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn imgedit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = with_app(|app| {
        let ed = app.img_editors.iter_mut().find(|e| e.hwnd() == hwnd)?;
        let (res, action) = ed.handle(&app.gfx, msg, wp, lp);
        app.on_img_editor_action(hwnd, action);
        res
    });
    match r {
        Some(Some(r)) => r,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn recbar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = with_app(|app| {
        let ui = app.recui.as_mut()?;
        let (res, action) = ui.handle(&app.gfx, msg, wp, lp);
        app.on_rec_action(action);
        res
    });
    match r {
        Some(Some(r)) => r,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn toast_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = with_app(|app| app.toast.as_mut().and_then(|t| t.handle(&app.gfx, msg, wp, lp)));
    match r {
        Some(Some(r)) => r,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn settings_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = with_app(|app| {
        // Back from another app (maybe Windows Settings): what the window shows about the
        // system, like the Win+Shift+S default app, may have changed.
        if msg == WM_ACTIVATE && loword(wp.0 as isize) as u32 != WA_INACTIVE {
            app.sync_settings();
        }
        let s = app.settings.as_mut()?;
        Some(s.handle(&app.gfx, msg, wp, lp))
    });
    match r {
        Some(Some((res, edits))) => {
            for e in edits {
                apply_settings_edit(hwnd, e);
            }
            match res {
                Some(r) => r,
                None => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
