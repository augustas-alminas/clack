//! The recording editor: opens when a recording stops. A normal top-level window with the
//! Windows 11 look of the settings window (Mica, system light/dark and accent), drawn with
//! Direct2D. It shows the recording (cursor drawn in, at most 1:1), plays it, and lets the user
//! trim it on a filmstrip timeline and choose the export (GIF or MP4, frame rate, size).
//! The GIF or MP4 is made in the background as soon as the choices settle (`recexport`), so its
//! size shows and Save / Copy are usually instant; the app writes the file and the clipboard.
//!
//! Split like the settings window: `model` holds the state and what can be done to it,
//! `preview` keeps the GPU image in step with the player, `thumbs` builds the filmstrip on a
//! worker thread. This file is the window: layout, input, paint.

pub mod model;
pub mod preview;
pub mod thumbs;

use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Instant;

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{InvalidateRect, MonitorFromPoint, ValidateRect, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::UiState;
use crate::gfx::{Align, Gfx, Surface, W_REGULAR, W_SEMIBOLD};
use crate::icons::Icon;
use crate::recexport::{self, Msg, Spec};
use crate::recfile::Recording;
use crate::settings::fluent::{self, State, Theme};
use crate::util::{hiword, human_bytes, loword, Color, Pt, Rect};
use model::{fmt_us, Format, Model, Size, GIF_FPS, MP4_FPS, SIZES};

/// Posted by the thumbnail worker after each thumbnail.
pub const WM_THUMB: u32 = WM_APP + 50;
/// Posted by the export job when it has progress or is done.
pub const WM_EXPORT_NEWS: u32 = WM_APP + 51;
const TIMER_DISCARD: usize = 1;
const TIMER_ENCODE: usize = 2;
/// The GIF is made in the background once the choices have been left alone this long.
const ENCODE_DELAY_MS: u32 = 400;
const THUMBS: usize = 32;
const WINDOW_STYLE: WINDOW_STYLE = WS_OVERLAPPEDWINDOW;
const MIN_W: f32 = 720.0;
const MIN_H: f32 = 520.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum Id {
    Prev,
    Play,
    Next,
    Cursor,
    Clicks,
    Strip,
    TrimIn,
    TrimOut,
    Gif,
    Mp4,
    Fps,
    Size,
    Discard,
    Save,
    Copy,
    Item(usize),
    DlgDiscard,
    DlgKeep,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Drag {
    None,
    Seek,
    TrimIn,
    TrimOut,
}

#[derive(Clone, Copy)]
enum Choice {
    Fps(u32),
    Size(Size),
}

struct Menu {
    anchor: Id,
    rect: Rect,
    items: Vec<(String, Choice, bool, Rect)>,
}

/// What the app should do after an editor event.
pub enum EditorAction {
    None,
    /// The user discarded the recording (or closed without exporting and confirmed).
    Discard,
    /// Save / Copy was asked for and the file is still being made: the app hides the editor
    /// and shows progress in a toast.
    Waiting { copy: bool, what: &'static str },
    /// Progress of that file (share done).
    Progress(f32),
    /// Save this file to the recordings folder (and put it on the clipboard when `copy`).
    Export(Export),
    /// Making the file for a waiting Save / Copy failed.
    Failed { what: &'static str, error: String },
}

fn ext(spec: &Spec) -> &'static str {
    if spec.mp4 {
        "mp4"
    } else {
        "gif"
    }
}

pub struct Export {
    pub bytes: Arc<Vec<u8>>,
    pub ext: &'static str,
    pub w: u32,
    pub h: u32,
    pub copy: bool,
}

struct Layout {
    well: Rect,
    image: Rect,
    prev: Rect,
    play: Rect,
    next: Rect,
    time_at: Pt,
    cursor_label: Rect,
    cursor: Rect,
    clicks_label: Rect,
    clicks: Rect,
    track: Rect,
    sep_y: f32,
    gif: Rect,
    mp4: Rect,
    seg: Rect,
    fps: Rect,
    size: Rect,
    estimate: Rect,
    discard: Rect,
    save: Rect,
    copy: Rect,
}

pub struct Editor {
    hwnd: HWND,
    surface: Option<Surface>,
    theme: Theme,
    mica: bool,
    dpi: u32,
    size: (u32, u32),
    model: Model,
    preview: preview::Preview,
    thumbs_rx: Option<Receiver<thumbs::Thumb>>,
    thumbs: Vec<Option<ID2D1Bitmap1>>,
    pending_thumbs: Vec<thumbs::Thumb>,
    hover: Option<Id>,
    pressed: Option<Id>,
    drag: Drag,
    tracking: bool,
    menu: Option<Menu>,
    discard_armed: bool,
    confirm: bool,
    pub exported: bool,
    rec: Arc<Recording>,
    /// The export being made (in the background, or for a waiting Save / Copy) and its
    /// progress (share done, bytes so far).
    job: Option<recexport::Job>,
    progress: (f32, u64),
    /// The last finished file and the choices it was made with.
    made: Option<(Spec, Arc<Vec<u8>>)>,
    export_error: Option<String>,
    /// Choices waiting for `TIMER_ENCODE` before encoding starts.
    scheduled: Option<Spec>,
    /// Save (false) or Copy (true) was asked for and waits for the file.
    pending: Option<bool>,
    clock: Instant,
    icons: Option<(HICON, HICON)>,
    /// Harness: force the preview's scaling mode.
    interp: Option<D2D1_INTERPOLATION_MODE>,
    /// Content key of the last presented frame: nothing is drawn or presented while it holds.
    drawn: Option<u64>,
    /// Last `render`: (presented, work ms, present ms), for the harness.
    pub timing: (bool, f64, f64),
    /// Harness: present every pass (the old behaviour), to compare.
    pub dev_always_present: bool,
}

/// Creates the (hidden) editor window.
pub fn create_window(class: PCWSTR, hinst: HINSTANCE) -> Result<HWND> {
    unsafe { CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP, class, w!("Clack Recording"), WINDOW_STYLE, CW_USEDEFAULT, CW_USEDEFAULT, 900, 700, None, None, Some(hinst), None) }
}

impl Editor {
    /// Opens `rec` in `hwnd` (from `create_window`), centered on `work` (the work area of
    /// the monitor it was recorded on, screen coordinates). `scale`: that monitor's DPI scale.
    /// `ui`: the export choices used last.
    pub fn open(g: &Gfx, hwnd: HWND, rec: Arc<Recording>, work: Rect, scale: f32, ui: &UiState) -> Result<Editor> {
        let mut e = Editor::new(g, hwnd, rec.clone(), scale)?;
        e.model.load_prefs(ui);
        e.sync_export();
        e.apply_window_theme();
        e.place(&rec, work);
        e.set_icons();
        e.set_title(&rec);
        e.start_thumbs(rec);
        e.on_size(g);
        e.render(g);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            crate::overlay::force_foreground(hwnd);
        }
        Ok(e)
    }

    fn start_thumbs(&mut self, rec: Arc<Recording>) {
        let th = (56.0 * self.s()).round() as u32;
        self.thumbs_rx = Some(thumbs::spawn(rec, THUMBS, th, self.hwnd, WM_THUMB));
    }

    fn new(g: &Gfx, hwnd: HWND, rec: Arc<Recording>, scale: f32) -> Result<Editor> {
        let times: Vec<u64> = rec.frames.iter().map(|f| f.t_us).collect();
        let model = Model::new(times, rec.end_us, rec.w as u32, rec.h as u32, scale);
        Ok(Editor {
            hwnd,
            surface: Some(Surface::new(g, hwnd, 8, 8)?),
            theme: Theme::system(),
            mica: false,
            dpi: unsafe { GetDpiForWindow(hwnd) }.max(96),
            size: (8, 8),
            model,
            preview: preview::Preview::new(rec.clone()),
            thumbs_rx: None,
            thumbs: (0..THUMBS).map(|_| None).collect(),
            pending_thumbs: Vec::new(),
            hover: None,
            pressed: None,
            drag: Drag::None,
            tracking: false,
            menu: None,
            discard_armed: false,
            confirm: false,
            exported: false,
            rec,
            job: None,
            progress: (0.0, 0),
            made: None,
            export_error: None,
            scheduled: None,
            pending: None,
            clock: Instant::now(),
            icons: None,
            interp: None,
            drawn: None,
            timing: (false, 0.0, 0.0),
            dev_always_present: false,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Stores the current export choices (remembered for the next recording).
    pub fn store_prefs(&self, ui: &mut UiState) {
        self.model.store_prefs(ui);
    }

    fn s(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn now(&self) -> u64 {
        self.clock.elapsed().as_micros() as u64
    }

    /// The GPU device was recreated: rebuild the swap chain and bitmaps.
    pub fn reset_device(&mut self, g: &Gfx) {
        self.surface = Surface::new(g, self.hwnd, 8, 8).ok();
        self.size = (8, 8);
        self.preview.reset_device();
        self.thumbs.iter_mut().for_each(|t| *t = None);
        self.on_size(g);
    }

    /// Closes the window (the app drops the editor afterwards).
    pub fn destroy(&mut self) {
        self.surface = None;
        self.job = None; // cancels
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_DISCARD);
            let _ = KillTimer(Some(self.hwnd), TIMER_ENCODE);
            let _ = DestroyWindow(self.hwnd);
            if let Some((a, b)) = self.icons.take() {
                let _ = DestroyIcon(a);
                let _ = DestroyIcon(b);
            }
        }
    }

    // ------------------------------------------------------------------ window setup

    fn apply_window_theme(&mut self) {
        unsafe {
            let dark: windows::core::BOOL = self.theme.dark.into();
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, std::mem::size_of::<windows::core::BOOL>() as u32);
            let backdrop = DWMSBT_MAINWINDOW;
            self.mica = std::env::var_os("CLACK_NO_MICA").is_none()
                && DwmSetWindowAttribute(self.hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &backdrop as *const _ as *const _, std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32).is_ok();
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

    fn set_title(&self, rec: &Recording) {
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let title = format!("Recording {:02}:{:02} · {}", t.wHour, t.wMinute, fmt_us(rec.end_us));
        let wide = crate::util::wide(&title);
        unsafe {
            let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_ptr()));
        }
    }

    /// Sized for the recording at 1:1 where it fits (else most of the work area), centered.
    fn place(&mut self, rec: &Recording, work: Rect) {
        unsafe {
            let mon = MonitorFromPoint(POINT { x: work.cx() as i32, y: work.cy() as i32 }, MONITOR_DEFAULTTONEAREST);
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = windows::Win32::UI::HiDpi::GetDpiForMonitor(mon, windows::Win32::UI::HiDpi::MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            self.dpi = dx.max(96);
        }
        let s = self.s();
        let chrome_w = 2.0 * 26.0 * s;
        let chrome_h = (12.0 + 20.0 + 8.0 + 44.0 + 10.0 + 56.0 + 34.0 + 72.0) * s;
        let cw = (rec.w as f32 + chrome_w).clamp(MIN_W * s, work.w() * 0.86).round();
        let ch = (rec.h as f32 + chrome_h).clamp(MIN_H * s, work.h() * 0.88).round();
        let mut rc = RECT { left: 0, top: 0, right: cw as i32, bottom: ch as i32 };
        unsafe {
            let _ = AdjustWindowRectExForDpi(&mut rc, WINDOW_STYLE, false, WINDOW_EX_STYLE(0), self.dpi);
            let (ww, wh) = (rc.right - rc.left, rc.bottom - rc.top);
            let x = work.x0 as i32 + (work.w() as i32 - ww) / 2;
            let y = work.y0 as i32 + (work.h() as i32 - wh) / 2;
            let _ = SetWindowPos(self.hwnd, None, x, y.max(work.y0 as i32), ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
            self.dpi = GetDpiForWindow(self.hwnd).max(96);
        }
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
        self.menu = None;
        self.drawn = None;
    }

    fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    // ------------------------------------------------------------------ layout

    fn size_label(&self, size: Size) -> String {
        let mut m = self.model.clone();
        m.size = size;
        let (w, h) = m.out_size();
        let name = match (size, self.model.format) {
            (Size::Auto, Format::Gif) => "Auto",
            (Size::Auto, Format::Mp4) => "Original",
            (Size::Full, _) => "100%",
            (Size::ThreeQuarters, _) => "75%",
            (Size::Half, _) => "50%",
        };
        format!("{name} · {w} × {h}")
    }

    fn fps_label(&self) -> String {
        format!("{} fps", self.model.fps())
    }

    fn layout(&self, g: &Gfx) -> Layout {
        let s = self.s();
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let pad = 16.0 * s;
        let bottom_h = 72.0 * s;
        let sep_y = (h - bottom_h).round();
        let labels_h = 22.0 * s;
        let track = Rect::new(pad, sep_y - 12.0 * s - labels_h - 56.0 * s, w - pad, sep_y - 12.0 * s - labels_h).round();
        let transport_h = 44.0 * s;
        let ty0 = track.y0 - 14.0 * s - transport_h;
        let well = Rect::new(pad, 12.0 * s, w - pad, ty0 - 6.0 * s).round();
        let inner = well.inflate(-10.0 * s);
        let (rw, rh) = (self.model.w as f32, self.model.h as f32);
        let k = (inner.w() / rw).min(inner.h() / rh).clamp(0.0, 1.0);
        let (iw, ih) = ((rw * k).round().max(1.0), (rh * k).round().max(1.0));
        let image = Rect::xywh((inner.cx() - iw * 0.5).round(), (inner.cy() - ih * 0.5).round(), iw, ih);

        let cy = ty0 + transport_h * 0.5;
        let prev = Rect::xywh(pad, cy - 18.0 * s, 36.0 * s, 36.0 * s).round();
        let play = Rect::xywh(prev.x1 + 6.0 * s, cy - 20.0 * s, 40.0 * s, 40.0 * s).round();
        let next = Rect::xywh(play.x1 + 6.0 * s, cy - 18.0 * s, 36.0 * s, 36.0 * s).round();
        let cursor = Rect::xywh(w - pad - 40.0 * s, cy - 10.0 * s, 40.0 * s, 20.0 * s).round();
        let lw = g.measure("Cursor", 14.0 * s, W_REGULAR).0;
        let cursor_label = Rect::new(cursor.x0 - 12.0 * s - lw, cy - 12.0 * s, cursor.x1, cy + 12.0 * s);
        let clicks = Rect::xywh(cursor_label.x0 - 24.0 * s - 40.0 * s, cy - 10.0 * s, 40.0 * s, 20.0 * s).round();
        let lw = g.measure("Clicks", 14.0 * s, W_REGULAR).0;
        let clicks_label = Rect::new(clicks.x0 - 12.0 * s - lw, cy - 12.0 * s, clicks.x1, cy + 12.0 * s);

        let by = sep_y + bottom_h * 0.5;
        let ch = 32.0 * s;
        let seg = Rect::xywh(pad, by - ch * 0.5, 132.0 * s, ch).round();
        let gif = Rect::new(seg.x0 + 2.0 * s, seg.y0 + 2.0 * s, seg.cx() - 1.0 * s, seg.y1 - 2.0 * s);
        let mp4 = Rect::new(seg.cx() + 1.0 * s, seg.y0 + 2.0 * s, seg.x1 - 2.0 * s, seg.y1 - 2.0 * s);
        let dd = |text: &str| (g.measure(text, 14.0 * s, W_REGULAR).0 + 12.0 * s + 8.0 * s + 12.0 * s + 10.0 * s).round();
        let fps = Rect::xywh(seg.x1 + 12.0 * s, seg.y0, dd("30 fps"), ch);
        let size = Rect::xywh(fps.x1 + 8.0 * s, seg.y0, dd(&self.size_label(self.model.size)), ch);
        let bw = |text: &str| (g.measure(text, 14.0 * s, W_SEMIBOLD).0 + 40.0 * s).round();
        let copy = Rect::xywh(w - pad - bw("Copy"), seg.y0, bw("Copy"), ch);
        let save = Rect::xywh(copy.x0 - 8.0 * s - bw("Save"), seg.y0, bw("Save"), ch);
        let dw = bw("Discard?");
        let discard = Rect::xywh(save.x0 - 8.0 * s - dw, seg.y0, dw, ch);
        let estimate = Rect::new(size.x1 + 16.0 * s, seg.y0, (discard.x0 - 12.0 * s).max(size.x1 + 16.0 * s), seg.y1);
        Layout {
            well,
            image,
            prev,
            play,
            next,
            time_at: Pt::new(next.x1 + 14.0 * s, cy),
            cursor_label,
            cursor,
            clicks_label,
            clicks,
            track,
            sep_y,
            gif,
            mp4,
            seg,
            fps,
            size,
            estimate,
            discard,
            save,
            copy,
        }
    }

    fn x_at(&self, l: &Layout, t: u64) -> f32 {
        l.track.x0 + (t as f64 / self.model.duration.max(1) as f64) as f32 * l.track.w()
    }

    fn t_at(&self, l: &Layout, x: f32) -> u64 {
        (((x - l.track.x0) / l.track.w()).clamp(0.0, 1.0) as f64 * self.model.duration as f64) as u64
    }

    fn handles(&self, l: &Layout) -> (Rect, Rect) {
        let s = self.s();
        let hw = 12.0 * s;
        let (xi, xo) = (self.x_at(l, self.model.trim.0), self.x_at(l, self.model.trim.1));
        let (y0, y1) = (l.track.y0 - 2.0 * s, l.track.y1 + 2.0 * s);
        (Rect::new(xi, y0, xi + hw, y1), Rect::new(xo - hw, y0, xo, y1))
    }

    fn dialog(&self) -> (Rect, Rect, Rect) {
        let s = self.s();
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        let d = Rect::xywh(((w - 440.0 * s) * 0.5).round(), ((h - 188.0 * s) * 0.5).round(), (440.0 * s).round(), (188.0 * s).round());
        let by = d.y1 - 24.0 * s - 32.0 * s;
        let bw = (d.w() - 48.0 * s - 8.0 * s) * 0.5;
        let discard = Rect::xywh(d.x0 + 24.0 * s, by, bw, 32.0 * s).round();
        let keep = Rect::xywh(discard.x1 + 8.0 * s, by, bw, 32.0 * s).round();
        (d, discard, keep)
    }

    fn open_menu(&mut self, g: &Gfx, anchor: Id) {
        let l = self.layout(g);
        let s = self.s();
        let a = if anchor == Id::Fps { l.fps } else { l.size };
        let choices: Vec<(String, Choice, bool)> = if anchor == Id::Fps {
            let list: &[u32] = if self.model.format == Format::Gif { &GIF_FPS } else { &MP4_FPS };
            list.iter().map(|f| (format!("{f} fps"), Choice::Fps(*f), *f == self.model.fps())).collect()
        } else {
            SIZES.iter().map(|z| (self.size_label(*z), Choice::Size(*z), *z == self.model.size)).collect()
        };
        let item_h = 32.0 * s;
        let wmax = choices.iter().map(|(t, _, _)| g.measure(t, 14.0 * s, W_REGULAR).0).fold(0.0f32, f32::max);
        let w = (wmax + 40.0 * s).max(a.w()).round();
        let h = (choices.len() as f32 * item_h + 8.0 * s).round();
        let rect = Rect::xywh(a.x0, (a.y0 - 6.0 * s - h).round(), w, h);
        let items = choices
            .into_iter()
            .enumerate()
            .map(|(i, (t, c, on))| (t, c, on, Rect::xywh(rect.x0 + 4.0 * s, rect.y0 + 4.0 * s + i as f32 * item_h, w - 8.0 * s, item_h)))
            .collect();
        self.menu = Some(Menu { anchor, rect, items });
    }

    fn hit(&self, g: &Gfx, p: Pt) -> Option<Id> {
        if self.confirm {
            let (_, d, k) = self.dialog();
            return if d.contains(p) {
                Some(Id::DlgDiscard)
            } else if k.contains(p) {
                Some(Id::DlgKeep)
            } else {
                None
            };
        }
        if let Some(m) = &self.menu {
            return m.items.iter().position(|(_, _, _, r)| r.contains(p)).map(Id::Item);
        }
        let l = self.layout(g);
        let s = self.s();
        let (hi, ho) = self.handles(&l);
        // Trim handles first (a little wider than drawn); the nearer one wins when they touch.
        let grab = 4.0 * s;
        let in_hit = hi.inflate(grab).contains(p);
        let out_hit = ho.inflate(grab).contains(p);
        if in_hit && out_hit {
            return Some(if (p.x - hi.cx()).abs() <= (p.x - ho.cx()).abs() { Id::TrimIn } else { Id::TrimOut });
        }
        if in_hit {
            return Some(Id::TrimIn);
        }
        if out_hit {
            return Some(Id::TrimOut);
        }
        if l.track.inflate(6.0 * s).contains(p) {
            return Some(Id::Strip);
        }
        let mut buttons = vec![
            (Id::Prev, l.prev),
            (Id::Play, l.play),
            (Id::Next, l.next),
            (Id::Cursor, l.cursor_label),
            (Id::Clicks, l.clicks_label),
            (Id::Gif, l.gif),
            (Id::Mp4, l.mp4),
            (Id::Fps, l.fps),
            (Id::Size, l.size),
            (Id::Discard, l.discard),
        ];
        if self.can_export() {
            buttons.push((Id::Save, l.save));
            buttons.push((Id::Copy, l.copy));
        }
        buttons.into_iter().find(|(_, r)| r.contains(p)).map(|(id, _)| id)
    }

    fn state(&self, id: Id) -> State {
        let hover = self.hover == Some(id) && (self.pressed.is_none() || self.pressed == Some(id));
        State { hover, pressed: hover && self.pressed == Some(id) }
    }

    // ------------------------------------------------------------------ paint

    /// Everything visible, hashed: a frame is drawn and presented only when this changes.
    fn content_key(&self, g: &Gfx) -> u64 {
        use std::hash::{Hash, Hasher};
        let l = self.layout(g);
        let px = |t: u64| self.x_at(&l, t).round() as i32;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.model.frame_index(), self.pointer(), px(self.model.playhead), self.model.playhead / 100_000, self.model.is_playing()).hash(&mut h);
        crate::cursor::anim_key(self.preview.recording(), self.model.playhead, self.pointer()).hash(&mut h);
        (px(self.model.trim.0), px(self.model.trim.1), self.model.format == Format::Gif, self.model.fps(), self.model.size as u8).hash(&mut h);
        (self.hover, self.pressed, self.drag as u8, self.menu.as_ref().map(|m| m.anchor), self.confirm, self.discard_armed).hash(&mut h);
        (self.thumbs.iter().filter(|t| t.is_some()).count(), self.theme.dark, self.size, self.dpi, self.preview.bitmap().is_some()).hash(&mut h);
        (self.export_status().0, self.pending, (self.progress.0 * 100.0) as u32).hash(&mut h);
        h.finish()
    }

    fn render(&mut self, g: &Gfx) {
        let t0 = Instant::now();
        let now = self.now();
        let playing = self.model.update(now);
        self.take_thumbs(g);
        let idx = self.model.frame_index();
        if let Err(e) = self.preview.show(g, idx, self.model.playhead, self.pointer()) {
            crate::app::report_error(&format!("Couldn't show the recording: {e}"));
        }
        let key = self.content_key(g);
        if self.drawn == Some(key) && !self.dev_always_present {
            self.timing = (false, t0.elapsed().as_secs_f64() * 1000.0, 0.0);
            if playing {
                // Nothing new on screen yet (the next frame isn't due): wait for the next
                // display refresh without presenting, then look again.
                unsafe {
                    let _ = DwmFlush();
                }
                self.invalidate();
            }
            return;
        }
        let Some(mut sf) = self.surface.take() else { return };
        let mut present = 0.0;
        if sf.begin(g).is_ok() {
            self.draw(g);
            let t1 = Instant::now();
            if sf.end(g).is_ok() {
                self.drawn = Some(key);
            }
            present = t1.elapsed().as_secs_f64() * 1000.0;
        }
        self.surface = Some(sf);
        self.timing = (true, t0.elapsed().as_secs_f64() * 1000.0 - present, present);
        if playing {
            self.invalidate();
        }
    }

    fn take_thumbs(&mut self, g: &Gfx) {
        if let Some(rx) = &self.thumbs_rx {
            self.pending_thumbs.extend(rx.try_iter());
        }
        for t in self.pending_thumbs.drain(..) {
            if let Ok(b) = g.bitmap_bgrx(t.w, t.h, &t.bgra, t.w * 4) {
                if let Some(slot) = self.thumbs.get_mut(t.index) {
                    *slot = Some(b);
                }
            }
        }
    }

    fn draw(&self, g: &Gfx) {
        let t = &self.theme;
        let s = self.s();
        let l = self.layout(g);
        g.clear(if self.mica { Color::hexa(0, 0.0) } else { t.bg });

        // Preview.
        g.fill_rrect(l.well, 8.0 * s, Color::hexa(0x000000, if t.dark { 0.30 } else { 0.07 }));
        if let Some(bmp) = self.preview.bitmap() {
            let one_to_one = l.image.w() as u32 == self.model.w && l.image.h() as u32 == self.model.h;
            let mode = if one_to_one { D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR } else { D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC };
            let mode = self.interp.unwrap_or(mode);
            unsafe {
                g.ctx.DrawBitmap(bmp, Some(&l.image.d2d()), 1.0, mode, None, None);
            }
        }

        // Transport.
        fluent::subtle_icon_button(g, t, l.prev, Icon::SkipBack, self.state(Id::Prev), s);
        fluent::subtle_icon_button(g, t, l.next, Icon::SkipFwd, self.state(Id::Next), s);
        let st = self.state(Id::Play);
        let fill = if st.pressed {
            t.accent_pressed
        } else if st.hover {
            t.accent_hover
        } else {
            t.accent
        };
        g.fill_circle(l.play.center(), l.play.w() * 0.5, fill);
        let icon = if self.model.is_playing() { Icon::Pause } else { Icon::Play };
        g.icon(icon, l.play.center(), 18.0 * s, t.on_accent);
        let cur = fmt_us(self.model.playhead);
        let cw = g.measure(&cur, 14.0 * s, W_SEMIBOLD).0;
        let tr = |x: f32, w: f32| Rect::new(x, l.time_at.y - 12.0 * s, x + w + 4.0, l.time_at.y + 12.0 * s);
        g.text(&cur, tr(l.time_at.x, cw), 14.0 * s, W_SEMIBOLD, t.text, Align::Left);
        let tot = format!(" / {}", fmt_us(self.model.duration));
        let tw = g.measure(&tot, 14.0 * s, W_REGULAR).0;
        g.text(&tot, tr(l.time_at.x + cw, tw), 14.0 * s, W_REGULAR, t.text3, Align::Left);
        g.text("Cursor", Rect::new(l.cursor_label.x0, l.cursor_label.y0, l.cursor.x0 - 12.0 * s, l.cursor_label.y1), 14.0 * s, W_REGULAR, t.text2, Align::Left);
        fluent::toggle(g, t, l.cursor, if self.model.cursor { 1.0 } else { 0.0 }, self.state(Id::Cursor), s);
        g.text("Clicks", Rect::new(l.clicks_label.x0, l.clicks_label.y0, l.clicks.x0 - 12.0 * s, l.clicks_label.y1), 14.0 * s, W_REGULAR, t.text2, Align::Left);
        fluent::toggle(g, t, l.clicks, if self.model.clicks { 1.0 } else { 0.0 }, self.state(Id::Clicks), s);

        self.draw_timeline(g, &l);

        // Bottom bar.
        g.fill_rect(Rect::new(0.0, l.sep_y, self.size.0 as f32, l.sep_y + 1.0), t.card_stroke.alpha(if t.dark { 3.0 } else { 1.5 }));
        fluent::control_frame(g, t, l.seg, State { hover: false, pressed: false }, s);
        for (id, r, label, f) in [(Id::Gif, l.gif, "GIF", Format::Gif), (Id::Mp4, l.mp4, "MP4", Format::Mp4)] {
            let on = self.model.format == f;
            if on {
                g.fill_rrect(r, 3.0 * s, t.accent);
            } else if self.state(id).hover {
                g.fill_rrect(r, 3.0 * s, t.subtle_hover);
            }
            g.text(label, r, 14.0 * s, if on { W_SEMIBOLD } else { W_REGULAR }, if on { t.on_accent } else { t.text }, Align::Center);
        }
        for (id, r, label) in [(Id::Fps, l.fps, self.fps_label()), (Id::Size, l.size, self.size_label(self.model.size))] {
            let open = self.menu.as_ref().is_some_and(|m| m.anchor == id);
            let st = self.state(id);
            fluent::control_frame(g, t, r, State { hover: st.hover || open, pressed: st.pressed }, s);
            g.text(&label, Rect::new(r.x0 + 12.0 * s, r.y0, r.x1, r.y1), 14.0 * s, W_REGULAR, t.text, Align::Left);
            g.icon(Icon::Chevron, Pt::new(r.x1 - 10.0 * s - 6.0 * s, r.cy()), 14.0 * s, t.text2);
        }
        let (status, color) = self.export_status();
        g.push_clip(l.estimate);
        g.text(&status, l.estimate, 14.0 * s, W_REGULAR, color, Align::Left);
        g.pop_clip();
        // Discard: subtle; armed (first click) it turns red and asks.
        let st = self.state(Id::Discard);
        if self.discard_armed {
            g.fill_rrect(l.discard, fluent::RADIUS * s, t.critical.alpha(if st.hover { 0.9 } else { 1.0 }));
            g.text("Discard?", l.discard, 14.0 * s, W_SEMIBOLD, Color::hex(0x000000), Align::Center);
        } else {
            if st.pressed {
                g.fill_rrect(l.discard, fluent::RADIUS * s, t.subtle_pressed);
            } else if st.hover {
                g.fill_rrect(l.discard, fluent::RADIUS * s, t.subtle_hover);
            }
            g.text("Discard", l.discard, 14.0 * s, W_REGULAR, t.text2, Align::Center);
        }
        if self.can_export() {
            fluent::button(g, t, l.save, "Save", self.state(Id::Save), s);
            let st = self.state(Id::Copy);
            g.fill_rrect(l.copy, fluent::RADIUS * s, if st.pressed { t.accent_pressed } else if st.hover { t.accent_hover } else { t.accent });
            g.text("Copy", l.copy, 14.0 * s, W_SEMIBOLD, t.on_accent, Align::Center);
            // Waiting for the file: the button fills up as it is made.
            if let Some(copy) = self.pending {
                let (r, c) = if copy { (l.copy, t.on_accent) } else { (l.save, t.accent) };
                let p = self.progress.0.clamp(0.04, 1.0);
                g.push_clip(Rect::new(r.x0, r.y0, r.x0 + (r.w() * p).round(), r.y1));
                g.fill_rrect(r, fluent::RADIUS * s, c.alpha(0.28));
                g.pop_clip();
            }
        } else {
            g.fill_rrect(l.save, fluent::RADIUS * s, t.control.alpha(0.5));
            g.text("Save", l.save, 14.0 * s, W_REGULAR, t.disabled, Align::Center);
            g.fill_rrect(l.copy, fluent::RADIUS * s, t.disabled.alpha(0.6));
            g.text("Copy", l.copy, 14.0 * s, W_SEMIBOLD, t.bg, Align::Center);
        }

        if let Some(m) = &self.menu {
            g.shadow(m.rect, 8.0 * s, 16.0 * s, 0.35, 4.0 * s);
            g.fill_rrect(m.rect, 8.0 * s, if t.dark { Color::hex(0x2C2C2C) } else { Color::hex(0xF9F9F9) });
            g.stroke_rrect(m.rect.inflate(-0.5), 8.0 * s, 1.0, t.stroke_top);
            for (i, (label, _, on, r)) in m.items.iter().enumerate() {
                if self.hover == Some(Id::Item(i)) {
                    g.fill_rrect(*r, fluent::RADIUS * s, t.subtle_hover);
                }
                if *on {
                    g.fill_rrect(Rect::xywh(r.x0, r.cy() - 8.0 * s, 3.0 * s, 16.0 * s), 1.5 * s, t.accent);
                }
                g.text(label, Rect::new(r.x0 + 14.0 * s, r.y0, r.x1, r.y1), 14.0 * s, W_REGULAR, t.text, Align::Left);
            }
        }

        if self.confirm {
            let (w, h) = (self.size.0 as f32, self.size.1 as f32);
            g.fill_rect(Rect::new(0.0, 0.0, w, h), Color::hexa(0x000000, 0.40));
            let (d, discard, keep) = self.dialog();
            g.shadow(d, 8.0 * s, 24.0 * s, 0.45, 6.0 * s);
            g.fill_rrect(d, 8.0 * s, if t.dark { Color::hex(0x2B2B2B) } else { Color::hex(0xFFFFFF) });
            g.stroke_rrect(d.inflate(-0.5), 8.0 * s, 1.0, t.stroke_top);
            g.text("Discard this recording?", Rect::new(d.x0 + 24.0 * s, d.y0 + 20.0 * s, d.x1 - 24.0 * s, d.y0 + 52.0 * s), 20.0 * s, W_SEMIBOLD, t.text, Align::Left);
            g.text(
                "It hasn't been saved or copied.",
                Rect::new(d.x0 + 24.0 * s, d.y0 + 60.0 * s, d.x1 - 24.0 * s, d.y0 + 84.0 * s),
                14.0 * s,
                W_REGULAR,
                t.text2,
                Align::Left,
            );
            let st = self.state(Id::DlgDiscard);
            g.fill_rrect(discard, fluent::RADIUS * s, if st.pressed { t.accent_pressed } else if st.hover { t.accent_hover } else { t.accent });
            g.text("Discard", discard, 14.0 * s, W_SEMIBOLD, t.on_accent, Align::Center);
            fluent::button(g, t, keep, "Keep editing", self.state(Id::DlgKeep), s);
        }
    }

    fn draw_timeline(&self, g: &Gfx, l: &Layout) {
        let t = &self.theme;
        let s = self.s();
        let tr = l.track;
        g.fill_rrect(tr, 6.0 * s, Color::hexa(0x000000, if t.dark { 0.30 } else { 0.10 }));
        // Filmstrip: tiles at the recording's aspect, each showing the thumbnail nearest its
        // middle time.
        let tile_w = (tr.h() * self.model.w as f32 / self.model.h.max(1) as f32).max(24.0 * s);
        let n = (tr.w() / tile_w).ceil().max(1.0) as usize;
        g.push_clip(tr);
        for k in 0..n {
            let x = tr.x0 + k as f32 * tile_w;
            let mid = ((x + tile_w * 0.5 - tr.x0) / tr.w()).clamp(0.0, 0.999);
            let i = ((mid * THUMBS as f32) as usize).min(THUMBS - 1);
            let r = Rect::new(x, tr.y0, x + tile_w, tr.y1);
            match &self.thumbs[i] {
                Some(b) => unsafe {
                    g.ctx.DrawBitmap(b, Some(&r.d2d()), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
                },
                None => g.fill_rect(r.inflate(-1.0), t.control),
            }
            g.fill_rect(Rect::new(r.x1 - 1.0, tr.y0, r.x1, tr.y1), Color::hexa(0x000000, 0.35));
        }
        g.pop_clip();

        let (xi, xo) = (self.x_at(l, self.model.trim.0), self.x_at(l, self.model.trim.1));
        let shade = Color::hexa(0x000000, 0.60);
        if xi > tr.x0 {
            g.fill_rect(Rect::new(tr.x0, tr.y0, xi, tr.y1), shade);
        }
        if xo < tr.x1 {
            g.fill_rect(Rect::new(xo, tr.y0, tr.x1, tr.y1), shade);
        }
        let (hi, ho) = self.handles(l);
        let edge = 2.0 * s;
        g.fill_rect(Rect::new(hi.x1, hi.y0, ho.x0, hi.y0 + edge), t.accent);
        g.fill_rect(Rect::new(hi.x1, hi.y1 - edge, ho.x0, hi.y1), t.accent);
        for (id, r) in [(Id::TrimIn, hi), (Id::TrimOut, ho)] {
            let active = self.drag == if id == Id::TrimIn { Drag::TrimIn } else { Drag::TrimOut };
            let c = if active || self.state(id).hover { t.accent_text } else { t.accent };
            g.fill_rrect(r, 4.0 * s, c);
            g.fill_rect(Rect::xywh(r.cx() - 1.0 * s, r.cy() - 8.0 * s, 2.0 * s, 16.0 * s), t.on_accent.alpha(0.55));
        }

        // Playhead.
        let xp = self.x_at(l, self.model.playhead).round();
        let knob = Pt::new(xp, tr.y0 - 6.0 * s);
        g.fill_rect(Rect::new(xp - 1.0 * s, tr.y0 - 6.0 * s, xp + 1.0 * s, tr.y1 + 6.0 * s), t.text);
        g.fill_circle(knob, 7.0 * s + 1.0, Color::hexa(0x000000, 0.35));
        g.fill_circle(knob, 7.0 * s, t.text);

        // Labels: trim start and end under their handles, kept length in the middle.
        let ly = Rect::new(0.0, tr.y1 + 6.0 * s, 0.0, tr.y1 + 6.0 * s + 18.0 * s);
        let fs = 12.0 * s;
        let a = fmt_us(self.model.trim.0);
        let b = fmt_us(self.model.trim.1);
        let bw = g.measure(&b, fs, W_REGULAR).0;
        g.text(&a, Rect::new(hi.x0, ly.y0, hi.x0 + 100.0 * s, ly.y1), fs, W_REGULAR, t.text2, Align::Left);
        g.text(&b, Rect::new(ho.x1 - bw - 2.0, ly.y0, ho.x1 + 2.0, ly.y1), fs, W_REGULAR, t.text2, Align::Left);
        let kept = format!("{:.1} s of {:.1} s", (self.model.trim.1 - self.model.trim.0) as f64 / 1e6, self.model.duration as f64 / 1e6);
        g.text(&kept, Rect::new(tr.x0, ly.y0, tr.x1, ly.y1), fs, W_REGULAR, t.text3, Align::Center);
    }

    // ------------------------------------------------------------------ input

    pub fn handle(&mut self, g: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM) -> (Option<LRESULT>, EditorAction) {
        let p = Pt::new(loword(lp.0) as f32, hiword(lp.0) as f32);
        let mut action = EditorAction::None;
        let res = match msg {
            WM_PAINT => {
                // Validate first: `render` invalidates again to keep playback going, and that
                // request must survive this paint.
                unsafe {
                    let _ = ValidateRect(Some(self.hwnd), None);
                }
                if !self.model.is_playing() {
                    self.drawn = None; // a real paint request (exposed, restored): draw for sure
                }
                self.render(g);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_SIZE => {
                if wp.0 as u32 != SIZE_MINIMIZED {
                    self.on_size(g);
                    self.render(g);
                }
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                self.dpi = (loword(wp.0 as isize) as u32).max(96);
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
                action = self.request_close();
                Some(LRESULT(0))
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DWMCOLORIZATIONCOLORCHANGED => {
                let th = Theme::system();
                if th != self.theme {
                    self.theme = th;
                    self.apply_window_theme();
                    self.drawn = None;
                    self.invalidate();
                }
                None
            }
            WM_THUMB => {
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_EXPORT_NEWS => {
                action = self.on_export_news();
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == TIMER_ENCODE => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_ENCODE);
                }
                self.scheduled = None;
                let spec = self.spec();
                let ready = self.made.as_ref().is_some_and(|(m, _)| *m == spec);
                if self.can_export() && !ready && !self.job.as_ref().is_some_and(|j| j.spec == spec) {
                    self.start_job(self.pending.is_some());
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == TIMER_DISCARD => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_DISCARD);
                }
                self.discard_armed = false;
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                if !self.tracking {
                    self.tracking = true;
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                self.on_drag(g, p);
                let h = self.hit(g, p);
                if h != self.hover {
                    self.hover = h;
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                if self.hover.is_some() && self.drag == Drag::None {
                    self.hover = None;
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_SETCURSOR => {
                if loword(lp.0) as u32 == HTCLIENT {
                    let id = match (self.drag, self.hover) {
                        (Drag::TrimIn | Drag::TrimOut, _) | (_, Some(Id::TrimIn | Id::TrimOut)) => IDC_SIZEWE,
                        (Drag::Seek, _) | (_, Some(Id::Strip)) => IDC_ARROW,
                        (_, Some(_)) => IDC_HAND,
                        _ => IDC_ARROW,
                    };
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, id) {
                            SetCursor(Some(c));
                        }
                    }
                    Some(LRESULT(1))
                } else {
                    None
                }
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                action = self.on_down(g, p);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                action = self.on_up(g, p);
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                action = self.on_key(g, VIRTUAL_KEY(wp.0 as u16));
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if self.drag != Drag::None && unsafe { GetCapture() } != self.hwnd {
                    self.drag = Drag::None;
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            _ => None,
        };
        if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP | WM_MOUSEMOVE | WM_KEYDOWN) {
            self.sync_export();
        }
        (res, action)
    }

    // ------------------------------------------------------------------ export

    fn can_export(&self) -> bool {
        true
    }

    /// "GIF" or "MP4".
    fn what(&self) -> &'static str {
        match self.model.format {
            Format::Gif => "GIF",
            Format::Mp4 => "MP4",
        }
    }

    fn spec(&self) -> Spec {
        let (w, h) = self.model.out_size();
        Spec {
            t0: self.model.trim.0,
            t1: self.model.trim.1,
            fps: self.model.fps(),
            w,
            h,
            cursor: self.model.cursor,
            clicks: self.model.clicks,
            mp4: self.model.format == Format::Mp4,
        }
    }

    fn pointer(&self) -> crate::cursor::Pointer {
        crate::cursor::Pointer { cursor: self.model.cursor, clicks: self.model.clicks }
    }

    /// After anything that may change the export choices: when they differ from what is made
    /// or being made, drop that work and start again once they settle.
    fn sync_export(&mut self) {
        if !self.can_export() {
            self.job = None;
            self.pending = None;
            self.scheduled = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_ENCODE);
            }
            return;
        }
        let spec = self.spec();
        let ready = self.made.as_ref().is_some_and(|(m, _)| *m == spec);
        let running = self.job.as_ref().is_some_and(|j| j.spec == spec);
        if ready || running || self.scheduled == Some(spec) {
            return;
        }
        self.job = None;
        self.pending = None;
        self.export_error = None;
        self.progress = (0.0, 0);
        self.scheduled = Some(spec);
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_ENCODE, ENCODE_DELAY_MS, None);
        }
    }

    fn start_job(&mut self, urgent: bool) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_ENCODE);
        }
        self.scheduled = None;
        self.export_error = None;
        self.progress = (0.0, 0);
        self.job = Some(recexport::Job::spawn(self.rec.clone(), self.spec(), urgent, self.hwnd, WM_EXPORT_NEWS));
        self.invalidate();
    }

    /// Save (`copy` false) or Copy: at once when the file is made, else when it is.
    fn request_export(&mut self, copy: bool) -> EditorAction {
        if !self.can_export() {
            return EditorAction::None;
        }
        let spec = self.spec();
        if let Some((m, bytes)) = &self.made {
            if *m == spec {
                return EditorAction::Export(Export { bytes: bytes.clone(), ext: ext(&spec), w: spec.w, h: spec.h, copy });
            }
        }
        self.pending = Some(self.pending.unwrap_or(false) || copy);
        match &self.job {
            Some(j) if j.spec == spec => j.set_urgent(),
            _ => self.start_job(true),
        }
        self.invalidate();
        EditorAction::Waiting { copy: self.pending == Some(true), what: self.what() }
    }

    fn on_export_news(&mut self) -> EditorAction {
        let Some(job) = &self.job else { return EditorAction::None };
        let spec = job.spec;
        let mut done = None;
        for m in job.poll() {
            match m {
                Msg::Progress(p, b) => self.progress = (p, b),
                Msg::Done(r) => done = Some(r),
            }
        }
        self.invalidate();
        let Some(r) = done else {
            return if self.pending.is_some() { EditorAction::Progress(self.progress.0) } else { EditorAction::None };
        };
        self.job = None;
        match r {
            Ok(enc) => {
                let bytes = Arc::new(enc.bytes);
                self.made = Some((spec, bytes.clone()));
                if let Some(copy) = self.pending.take() {
                    return EditorAction::Export(Export { bytes, ext: ext(&spec), w: spec.w, h: spec.h, copy });
                }
            }
            Err(e) => {
                self.export_error = Some(e.clone());
                if self.pending.take().is_some() {
                    return EditorAction::Failed { what: if spec.mp4 { "MP4" } else { "GIF" }, error: e };
                }
            }
        }
        EditorAction::None
    }

    /// Out of sight while its file is made and written (the app shows a toast instead).
    pub fn hide(&mut self) {
        let now = self.now();
        self.model.pause(now);
        self.menu = None;
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// Back after a failed save.
    pub fn show_again(&mut self) {
        self.pending = None;
        self.drawn = None;
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            crate::overlay::force_foreground(self.hwnd);
        }
        self.invalidate();
    }

    /// Where a toast replacing the window goes: over its bottom bar (screen coordinates); and
    /// the scale.
    pub fn toast_anchor(&self) -> (Rect, f32) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut rc);
        }
        let s = self.s();
        let (cx, y) = ((rc.left + rc.right) as f32 * 0.5, rc.bottom as f32 - 76.0 * s);
        (Rect::new(cx, y, cx, y), s)
    }

    /// The line next to the export choices: size, progress or a problem.
    fn export_status(&self) -> (String, Color) {
        let t = &self.theme;
        if let Some(e) = &self.export_error {
            return (format!("Couldn't export {}: {e}", self.what()), t.critical);
        }
        if let Some((m, b)) = &self.made {
            if *m == self.spec() {
                return (human_bytes(b.len() as u64), t.text2);
            }
        }
        let (p, bytes) = self.progress;
        if let Some(copy) = self.pending {
            return (format!("{}… {:.0}%", if copy { "Copying" } else { "Saving" }, p * 100.0), t.text2);
        }
        if p >= 0.15 && bytes > 0 {
            return (format!("≈ {}", human_bytes((bytes as f64 / p as f64) as u64)), t.text3);
        }
        if p >= 0.01 {
            return (format!("Estimating size… {:.0}%", p * 100.0), t.text3);
        }
        ("Estimating size…".into(), t.text3)
    }

    fn on_down(&mut self, g: &Gfx, p: Pt) -> EditorAction {
        let now = self.now();
        let hit = self.hit(g, p);
        if self.menu.is_some() && hit.is_none() {
            self.menu = None; // click outside closes the menu
            self.invalidate();
            return EditorAction::None;
        }
        let l = self.layout(g);
        match hit {
            Some(Id::Strip) => {
                self.drag = Drag::Seek;
                self.model.seek(self.t_at(&l, p.x), now);
            }
            Some(Id::TrimIn) => {
                self.model.pause(now);
                self.drag = Drag::TrimIn;
            }
            Some(Id::TrimOut) => {
                self.model.pause(now);
                self.drag = Drag::TrimOut;
            }
            Some(id) => {
                self.pressed = Some(id);
            }
            None => {}
        }
        if hit.is_some() {
            unsafe {
                SetCapture(self.hwnd);
            }
        }
        self.invalidate();
        EditorAction::None
    }

    fn on_drag(&mut self, g: &Gfx, p: Pt) {
        if self.drag == Drag::None {
            return;
        }
        let now = self.now();
        let l = self.layout(g);
        let t = self.t_at(&l, p.x);
        match self.drag {
            Drag::Seek => self.model.seek(t, now),
            // The preview follows the handle being dragged.
            Drag::TrimIn => {
                self.model.set_trim_in(t, now);
                self.model.playhead = self.model.trim.0;
            }
            Drag::TrimOut => {
                self.model.set_trim_out(t, now);
                self.model.playhead = self.model.trim.1.saturating_sub(1);
            }
            Drag::None => {}
        }
        self.invalidate();
    }

    fn on_up(&mut self, g: &Gfx, p: Pt) -> EditorAction {
        let pressed = self.pressed.take();
        self.drag = Drag::None;
        unsafe {
            let _ = ReleaseCapture();
        }
        self.invalidate();
        match pressed {
            Some(id) if self.hit(g, p) == Some(id) => self.activate(g, id),
            _ => EditorAction::None,
        }
    }

    fn activate(&mut self, g: &Gfx, id: Id) -> EditorAction {
        let now = self.now();
        match id {
            Id::Prev => self.model.step(-1, now),
            Id::Next => self.model.step(1, now),
            Id::Play => self.model.toggle_play(now),
            Id::Cursor => self.model.cursor = !self.model.cursor,
            Id::Clicks => self.model.clicks = !self.model.clicks,
            Id::Gif => self.model.format = Format::Gif,
            Id::Mp4 => self.model.format = Format::Mp4,
            Id::Fps | Id::Size => {
                if self.menu.as_ref().is_some_and(|m| m.anchor == id) {
                    self.menu = None;
                } else {
                    self.open_menu(g, id);
                }
            }
            Id::Item(i) => {
                if let Some(m) = self.menu.take() {
                    match m.items.get(i).map(|it| it.1) {
                        Some(Choice::Fps(f)) => match self.model.format {
                            Format::Gif => self.model.gif_fps = f,
                            Format::Mp4 => self.model.mp4_fps = f,
                        },
                        Some(Choice::Size(z)) => self.model.size = z,
                        None => {}
                    }
                }
            }
            Id::Discard => {
                if self.discard_armed {
                    return EditorAction::Discard;
                }
                self.discard_armed = true;
                unsafe {
                    SetTimer(Some(self.hwnd), TIMER_DISCARD, 3000, None);
                }
            }
            Id::Save => return self.request_export(false),
            Id::Copy => return self.request_export(true),
            Id::DlgDiscard => return EditorAction::Discard,
            Id::DlgKeep => self.confirm = false,
            Id::Strip | Id::TrimIn | Id::TrimOut => {}
        }
        self.invalidate();
        EditorAction::None
    }

    /// Window close: straight away once exported, else ask first.
    fn request_close(&mut self) -> EditorAction {
        if self.exported {
            return EditorAction::Discard;
        }
        self.confirm = true;
        self.menu = None;
        self.invalidate();
        EditorAction::None
    }

    fn on_key(&mut self, g: &Gfx, vk: VIRTUAL_KEY) -> EditorAction {
        let now = self.now();
        let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
        if self.confirm {
            match vk {
                VK_ESCAPE => self.confirm = false,
                VK_RETURN => return EditorAction::Discard,
                _ => {}
            }
            self.invalidate();
            return EditorAction::None;
        }
        if self.menu.is_some() && vk == VK_ESCAPE {
            self.menu = None;
            self.invalidate();
            return EditorAction::None;
        }
        match vk {
            VK_SPACE => self.model.toggle_play(now),
            VK_LEFT => self.model.step(-1, now),
            VK_RIGHT => self.model.step(1, now),
            VK_HOME => self.model.seek(self.model.trim.0, now),
            VK_END => self.model.seek(self.model.trim.1.saturating_sub(1), now),
            VK_I => self.model.trim_in_here(now),
            VK_O => self.model.trim_out_here(now),
            VK_ESCAPE => return self.request_close(),
            VK_S if ctrl => return self.request_export(false),
            VK_C if ctrl => return self.request_export(true),
            _ => return EditorAction::None,
        }
        let _ = g;
        self.invalidate();
        EditorAction::None
    }

    // ------------------------------------------------------------------ harness

    /// An editor on a never-shown window, for rendering its states offscreen.
    #[cfg(feature = "devtools")]
    pub fn dev_new(g: &Gfx, hwnd: HWND, rec: Arc<Recording>, scale: f32, dpi: u32) -> Result<Editor> {
        let mut e = Editor::new(g, hwnd, rec.clone(), scale)?;
        e.dpi = dpi;
        e.start_thumbs(rec);
        Ok(e)
    }

    /// Renders the window content offscreen at a given client size and scale (solid backdrop).
    #[cfg(feature = "devtools")]
    pub fn dev_render(&mut self, g: &Gfx, w: u32, h: u32, dpi: u32, dark: bool) -> Result<Vec<u8>> {
        self.dpi = dpi;
        self.theme = Theme::new(dark, None);
        self.mica = false;
        self.size = (w, h);
        // Wait for the filmstrip so the picture is complete.
        if let Some(rx) = &self.thumbs_rx {
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while self.thumbs.iter().filter(|t| t.is_some()).count() + self.pending_thumbs.len() < THUMBS && Instant::now() < deadline {
                if let Ok(t) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                    self.pending_thumbs.push(t);
                }
            }
        }
        self.take_thumbs(g);
        let idx = self.model.frame_index();
        let _ = self.preview.show(g, idx, self.model.playhead, self.pointer());
        g.render_offscreen(w, h, || self.draw(g))
    }

    /// One playback frame as `render` does it, into `target` instead of the swap chain, timed:
    /// (decode, upload, draw on the CPU, GPU until done) in ms. `interp` forces the preview's
    /// scaling mode.
    #[cfg(feature = "devtools")]
    pub fn dev_frame_timed(&mut self, g: &Gfx, target: &ID2D1Bitmap1, w: u32, h: u32, interp: Option<D2D1_INTERPOLATION_MODE>) -> Result<(f64, f64, f64, f64)> {
        use windows::Win32::Graphics::Direct3D11::{D3D11_QUERY_DESC, D3D11_QUERY_EVENT};
        self.size = (w, h);
        self.interp = interp;
        let idx = self.model.frame_index();
        self.preview.show(g, idx, self.model.playhead, self.pointer())?;
        let (dec, up) = (self.preview.decode_us as f64 / 1000.0, self.preview.upload_us as f64 / 1000.0);
        let t = Instant::now();
        unsafe {
            g.ctx.SetTarget(target);
            g.ctx.BeginDraw();
            g.ctx.SetTransform(&windows_numerics::Matrix3x2::identity());
            self.draw(g);
            let r = g.ctx.EndDraw(None, None);
            g.ctx.SetTarget(None::<&ID2D1Image>);
            r?;
        }
        let draw = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        unsafe {
            let mut q = None;
            g.d3d.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q))?;
            let q = q.unwrap();
            let ctx = g.d3d.GetImmediateContext()?;
            ctx.End(&q);
            ctx.Flush();
            loop {
                let mut done = windows::core::BOOL(0);
                let _ = ctx.GetData(&q, Some(&mut done as *mut _ as *mut _), std::mem::size_of::<windows::core::BOOL>() as u32, 0);
                if done.as_bool() {
                    break;
                }
                std::hint::spin_loop();
            }
        }
        let gpu = t.elapsed().as_secs_f64() * 1000.0;
        self.interp = None;
        Ok((dec, up, draw, gpu))
    }

    #[cfg(feature = "devtools")]
    pub fn dev_play(&mut self) {
        let now = self.now();
        self.model.play(now);
    }

    #[cfg(feature = "devtools")]
    pub fn dev_pause(&mut self) {
        let now = self.now();
        self.model.pause(now);
    }

    #[cfg(feature = "devtools")]
    pub fn dev_frame_index(&self) -> usize {
        self.model.frame_index()
    }

    /// Waits until the filmstrip is complete; returns how long that took from `since`.
    #[cfg(feature = "devtools")]
    pub fn dev_wait_thumbs(&mut self, g: &Gfx) -> usize {
        if let Some(rx) = &self.thumbs_rx {
            let deadline = Instant::now() + std::time::Duration::from_secs(60);
            while self.thumbs.iter().filter(|t| t.is_some()).count() + self.pending_thumbs.len() < THUMBS && Instant::now() < deadline {
                if let Ok(t) = rx.recv_timeout(std::time::Duration::from_millis(50)) {
                    self.pending_thumbs.push(t);
                }
            }
        }
        self.take_thumbs(g);
        self.thumbs.iter().filter(|t| t.is_some()).count()
    }

    #[cfg(feature = "devtools")]
    pub fn dev_model(&mut self) -> &mut Model {
        &mut self.model
    }

    /// Makes the export for the current choices on this thread; returns (bytes, frames).
    #[cfg(feature = "devtools")]
    pub fn dev_encode(&mut self) -> std::result::Result<(usize, usize), String> {
        let spec = self.spec();
        let enc = recexport::encode_blocking(&self.rec, spec, &mut |_, _| {})?;
        let r = (enc.bytes.len(), enc.frames);
        self.made = Some((spec, Arc::new(enc.bytes)));
        self.job = None;
        self.pending = None;
        Ok(r)
    }

    /// After a change of choices, as input does.
    #[cfg(feature = "devtools")]
    pub fn dev_sync(&mut self) {
        self.sync_export();
    }

    /// Save / Copy as the buttons do: Some((bytes, copy)) when the file is handed over at once.
    #[cfg(feature = "devtools")]
    pub fn dev_request(&mut self, copy: bool) -> Option<(usize, bool)> {
        match self.request_export(copy) {
            EditorAction::Export(x) => Some((x.bytes.len(), x.copy)),
            _ => None,
        }
    }

    #[cfg(feature = "devtools")]
    pub fn dev_status(&self) -> String {
        self.export_status().0
    }

    /// Shows the export as in progress: `pending` Save / Copy waiting, share done, bytes so far.
    #[cfg(feature = "devtools")]
    pub fn dev_export_progress(&mut self, pending: Option<bool>, p: f32, bytes: u64) {
        self.made = None;
        self.job = None;
        self.pending = pending;
        self.progress = (p, bytes);
    }

    #[cfg(feature = "devtools")]
    pub fn dev_state(&mut self, hover: Option<&str>, menu: Option<&str>, confirm: bool, g: &Gfx) {
        let id = |n: &str| match n {
            "fps" => Id::Fps,
            "size" => Id::Size,
            "trim-out" => Id::TrimOut,
            "play" => Id::Play,
            _ => Id::Discard,
        };
        self.hover = hover.map(id);
        self.menu = None;
        if let Some(m) = menu {
            self.open_menu(g, id(m));
        }
        self.confirm = confirm;
    }
}
