//! The snipping overlay: one borderless topmost window per monitor, showing the frozen
//! capture. Handles area / window / screen selection (mode bar, pixel magnifier), live
//! annotation, the floating toolbar and the export of the final image.
//!
//! The same overlay picks the area of a screen recording (`begin_record`): then nothing is
//! frozen (the live screen shows through, dimmed outside the area), the area stays on one
//! monitor, there are no annotation tools, and the toolbar is the record bar (Record, frame
//! rate, close). The mode bar's snip / record toggle switches an open overlay between the two
//! (`switch_kind`; the app supplies the new capture).
//!
//! Text mode (`begin_text`, or the toggle's middle choice) looks like a snip but has no tools:
//! releasing an area asks the app to recognize its text (`Action::Recognize`); the words come
//! back with `text_ready`, show over the area and can be selected with the mouse, and Copy
//! hands the chosen text over (`Action::CopyText`) and closes.
//!
//! State lives in overlay coordinates (physical pixels relative to the virtual-desktop
//! origin); each window draws its own monitor's part. Every frame the scene is described as
//! a list of elements (bounds + content hash) and only screens whose visible elements
//! changed are redrawn and presented. Moving the mouse on one monitor therefore never
//! touches the others; on a hybrid-GPU machine that also avoids cross-adapter copies.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use windows::core::{Interface, PCWSTR, Result};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::Graphics::Gdi::{InvalidateRect, ValidateRect};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Matrix3x2;

use crate::annot::{grip_cursor, grips, handle_cursor, reshape, update_shape, Annot, Grip, Handle, Mosaic, Restyle, Shape, Tool, TOOLS};
use crate::capture::Capture;
use crate::config::{Config, UiState};
use crate::crosshair::Crosshair;
use crate::gfx::{layout_size, Align, Gfx, Surface, W_MEDIUM, W_SEMIBOLD};
use crate::hotkey::Hotkey;
use crate::icons::Icon;
use crate::ocr;
use crate::theme::{self, ACCENT};
use crate::util::{ease_out_cubic, hiword, loword, Color, Pt, Rect};

const TIMER_CARET: usize = 1;
const TIMER_TOOLTIP: usize = 2;
const TIMER_FRAME: usize = 3;
const TOOLBAR_IN: f32 = 0.16;
const CLOSE_FADE: f32 = 0.11;
const DIM_IN: f32 = 0.09;
/// From this dim up the dimmed area takes the light crosshair; below it the screen reads
/// like the plain desktop and the system cross works as well there as anywhere.
const DIM_LIGHT_CROSS: f32 = 0.25;
const TOOLTIP_DELAY: f32 = 0.45;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Btn {
    Tool(Tool),
    Style,
    Undo,
    Redo,
    Edit,
    Save,
    Copy,
    Close,
    Swatch(usize),
    Size(usize),
    Mode(Mode),
    /// Mode bar toggle: snip a picture / copy the text in an area / record the screen.
    Snip,
    TextMode,
    Record,
    /// Snip toolbar: copy the text in the selection (switches to Text mode).
    CopyText,
    /// Text mode toolbar: select every word / copy the selected (or all) text.
    TextAll,
    TextCopy,
    /// Record bar: start recording.
    RecStart,
    /// Record bar: frame-rate menu, and one of its choices.
    Fps,
    FpsOpt(u32),
}

/// Frame rates offered in the record bar.
pub const REC_FPS: [u32; 4] = [15, 24, 30, 60];

fn fps_label(fps: u32) -> &'static str {
    match fps {
        15 => "15 fps",
        24 => "24 fps",
        60 => "60 fps",
        _ => "30 fps",
    }
}

/// What a click selects before an area exists (the mode bar at the top).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Mode {
    /// Drag to select; no highlight.
    Area,
    /// Hover highlights the window under the cursor; click selects it.
    Window,
    /// Hover highlights the monitor; click selects it.
    Screen,
}

pub const MODES: [Mode; 3] = [Mode::Area, Mode::Window, Mode::Screen];

/// The overlay's rebindable keys (the app validates them; `None` = off).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Keys {
    /// Cycles Area → Window → Screen; with Shift added, backwards.
    pub mode_next: Option<Hotkey>,
    /// Switches between snipping and recording.
    pub snip_record: Option<Hotkey>,
    /// Opens the selected area in the image editor.
    pub edit: Option<Hotkey>,
    /// Switches to Text mode; with an area selected, copies its text.
    pub copy_text: Option<Hotkey>,
    /// Tool keys, in `TOOLS` order.
    pub tools: [Option<Hotkey>; TOOLS.len()],
}

impl Keys {
    fn tool(&self, t: Tool) -> Option<Hotkey> {
        TOOLS.iter().position(|x| *x == t).and_then(|i| self.tools[i])
    }
}

impl Mode {
    pub fn id(self) -> &'static str {
        match self {
            Mode::Area => "area",
            Mode::Window => "window",
            Mode::Screen => "screen",
        }
    }
    pub fn from_id(s: &str) -> Mode {
        MODES.into_iter().find(|m| m.id() == s).unwrap_or(Mode::Area)
    }
    fn label(self) -> &'static str {
        match self {
            Mode::Area => "Area",
            Mode::Window => "Window",
            Mode::Screen => "Screen",
        }
    }
    fn hint(self) -> &'static str {
        match self {
            Mode::Area => "Drag to select an area",
            Mode::Window => "Click a window",
            Mode::Screen => "Click a screen",
        }
    }
    fn icon(self) -> Icon {
        match self {
            Mode::Area => Icon::Area,
            Mode::Window => Icon::Window,
            Mode::Screen => Icon::Monitor,
        }
    }
    /// The next mode in bar order (`back`: the previous one), wrapping around.
    pub fn cycle(self, back: bool) -> Mode {
        let i = MODES.iter().position(|m| *m == self).unwrap_or(0);
        let n = MODES.len();
        MODES[if back { (i + n - 1) % n } else { (i + 1) % n }]
    }
}

/// One overlay window, covering exactly one monitor.
struct Screen {
    hwnd: HWND,
    surface: Option<Surface>,
    /// Monitor rectangle in overlay coordinates.
    rect: Rect,
    /// Content key of the last presented frame (None = must draw).
    key: Option<Vec<u64>>,
}

/// Reads single pixels of the capture without stalling: the texel is copied into one of a
/// few staging textures and mapped with DO_NOT_WAIT on a later frame.
struct ColorProbe {
    src: ID3D11Texture2D,
    ctx: ID3D11DeviceContext,
    ring: Vec<ID3D11Texture2D>,
    /// Ring slots with an outstanding copy, oldest first.
    queue: VecDeque<usize>,
    next: usize,
    last: Option<(i32, i32)>,
}

impl ColorProbe {
    fn new(g: &Gfx, shot: &ID2D1Bitmap1) -> Option<ColorProbe> {
        unsafe {
            let surface: IDXGISurface = shot.GetSurface().ok()?;
            let src: ID3D11Texture2D = surface.cast().ok()?;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 1,
                Height: 1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut ring = Vec::new();
            for _ in 0..4 {
                let mut t = None;
                g.d3d.CreateTexture2D(&desc, None, Some(&mut t)).ok()?;
                ring.push(t?);
            }
            Some(ColorProbe { src, ctx: g.d3d.GetImmediateContext().ok()?, ring, queue: VecDeque::new(), next: 0, last: None })
        }
    }

    fn request(&mut self, x: i32, y: i32) {
        if self.last == Some((x, y)) || x < 0 || y < 0 {
            return;
        }
        let slot = self.next;
        self.next = (self.next + 1) % self.ring.len();
        self.queue.retain(|s| *s != slot);
        let b = D3D11_BOX { left: x as u32, top: y as u32, front: 0, right: x as u32 + 1, bottom: y as u32 + 1, back: 1 };
        unsafe {
            self.ctx.CopySubresourceRegion(&self.ring[slot], 0, 0, 0, 0, &self.src, 0, Some(&b));
        }
        self.queue.push_back(slot);
        self.last = Some((x, y));
    }

    /// Newest finished value, if any arrived. `wait` blocks (developer harness only).
    fn poll(&mut self, wait: bool) -> Option<(u8, u8, u8)> {
        let mut got = None;
        while let Some(&slot) = self.queue.front() {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            let flags = if wait { 0 } else { D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32 };
            if unsafe { self.ctx.Map(&self.ring[slot], 0, D3D11_MAP_READ, flags, Some(&mut m)) }.is_err() {
                break; // still in flight; later copies are too
            }
            unsafe {
                let p = std::slice::from_raw_parts(m.pData as *const u8, 4);
                got = Some((p[2], p[1], p[0]));
                self.ctx.Unmap(&self.ring[slot], 0);
            }
            self.queue.pop_front();
        }
        got
    }

    fn pending(&self) -> bool {
        !self.queue.is_empty()
    }
}

fn hash<T: Hash>(t: T) -> u64 {
    let mut s = DefaultHasher::new();
    t.hash(&mut s);
    s.finish()
}

/// Rectangle as hashable integers (quarter-pixel precision).
fn rk(r: Rect) -> [i32; 4] {
    [(r.x0 * 4.0) as i32, (r.y0 * 4.0) as i32, (r.x1 * 4.0) as i32, (r.y1 * 4.0) as i32]
}

enum Drag {
    None,
    Select { start: Pt, moved: bool },
    Move { start: Pt, orig: Rect },
    Resize { handle: Handle, start: Pt, orig: Rect },
    Draw,
    Button(Btn),
    /// Dragging an annotation: `index` into `annots`, or None for the text being edited.
    /// `shift` is how far it has been moved so far; `before` is the state to return to on
    /// undo (committed annotations only).
    MoveAnnot { index: Option<usize>, start: Pt, shift: Pt, moved: bool, before: Vec<Annot> },
    /// Select tool: dragging a grip of annotation `index` (its shape was `orig`).
    Reshape { index: usize, grip: Grip, start: Pt, orig: Shape, moved: bool, before: Vec<Annot> },
    /// Text mode: selecting words from `anchor` (index in reading order).
    TextSelect { anchor: usize },
}

/// Text mode: what the area's text recognition has given.
enum Reading {
    None,
    /// Asked for under `id`; the words show once it is back.
    Busy { id: u64, area: Rect },
    /// Word bounds in overlay coordinates.
    Ready { area: Rect, text: ocr::Recognized },
    Failed,
}

struct TextEdit {
    annot: Annot,
    caret: usize, // byte index into the text
    /// When re-editing an existing text: the annotations as they were (with the original),
    /// and the original's fingerprint, so undo and "no change" restore it exactly.
    before: Option<(Vec<Annot>, u64)>,
}

impl TextEdit {
    fn text(&self) -> &str {
        match &self.annot.shape {
            Shape::Text { text, .. } => text,
            _ => "",
        }
    }
    fn text_mut(&mut self) -> &mut String {
        self.annot.invalidate();
        match &mut self.annot.shape {
            Shape::Text { text, .. } => text,
            _ => unreachable!(),
        }
    }
}

struct Toolbar {
    rect: Rect,
    items: Vec<(Btn, Rect)>,
    seps: Vec<f32>,
    below: bool,
}

struct ModeBar {
    rect: Rect,
    items: Vec<(Btn, Rect)>,
    seps: Vec<f32>,
    /// Track behind the snip / record toggle.
    kind: Rect,
}

/// What the app should do after the overlay handled an event.
pub enum Action {
    None,
    /// Overlay finished closing (window hidden).
    Closed,
    /// Image rendered; save it (and optionally copy it).
    Export { bgra: Vec<u8>, w: u32, h: u32, copy: bool, anchor: Rect, scale: f32 },
    /// Hand off the raw selected image and live annotations to the image editor window.
    Edit { bgra: Vec<u8>, w: u32, h: u32, annots: Vec<Annot>, work: Rect },
    /// Record mode: start recording `region`. All rectangles in screen coordinates; `monitor`
    /// and `work` are the monitor the area lies on, `scale` its DPI scale.
    Record { region: Rect, monitor: Rect, work: Rect, scale: f32, fps: u32 },
    /// Text mode: recognize the text in these pixels (the area, un-annotated) and hand the
    /// result back with `text_ready` under `id`. `scale`: DPI of the area's monitor.
    Recognize { id: u64, bgra: Vec<u8>, w: u32, h: u32, scale: f32 },
    /// Text mode: copy this text (`rows` rows); the overlay is closing. `anchor` and `scale`
    /// place the toast.
    CopyText { text: String, rows: usize, anchor: Rect, scale: f32 },
    /// Switch to recording (`record`) or to snipping (`text`: in Text mode); the app makes the
    /// capture the other kind needs and calls `switch_kind`.
    Switch { record: bool, text: bool },
}

pub struct Overlay {
    class: PCWSTR,
    hinst: HINSTANCE,
    screens: Vec<Screen>,
    /// Window the current message came from (mouse capture, coordinates).
    msg_hwnd: HWND,
    cap: Option<Capture>,
    shot: Option<ID2D1Bitmap1>,
    mosaic: Option<Mosaic>,
    pub visible: bool,
    sel: Option<Rect>,
    drag: Drag,
    mouse: Pt,
    snap: Option<Rect>,
    tool: Tool,
    color: usize,
    size: usize,
    annots: Vec<Annot>,
    /// Undo / redo: snapshots of `annots` (annotations are few and small).
    history: Vec<Vec<Annot>>,
    future: Vec<Vec<Annot>>,
    /// Annotation under the cursor that can be dragged (any with the Select tool, texts with
    /// the Text tool).
    hover_annot: Option<usize>,
    /// Annotation selected with the Select tool (index into `annots`).
    selected: Option<usize>,
    current: Option<Annot>,
    text: Option<TextEdit>,
    hover: Option<Btn>,
    hover_since: Instant,
    pressed: Option<Btn>,
    popover: bool,
    opened_at: Instant,
    toolbar_at: Option<Instant>,
    closing: Option<Instant>,
    size_flash: Option<Instant>,
    caret_on: bool,
    loupe_rgb: (u8, u8, u8),
    probe: Option<ColorProbe>,
    cfg_magnifier: bool,
    /// The image editor is turned on in settings: show the Edit button and honour its key.
    cfg_image_editor: bool,
    cfg_dim: f32,
    mode: Mode,
    /// Picking the area of a screen recording (see the module docs).
    record: bool,
    /// Text mode: an area's text goes to the clipboard (see the module docs).
    ocr: bool,
    reading: Reading,
    read_seq: u64,
    /// Selected words (anchor, focus; reading-order indices) and the word under the mouse.
    word_sel: Option<(usize, usize)>,
    hover_word: Option<usize>,
    rec_fps: u32,
    keys: Keys,
    /// Monitor the mode bar sits on (where the snip started).
    bar_mon: Rect,
    bar_scale: f32,
    /// Bumped on every annotation / text change (part of the frame keys).
    annot_version: u64,
    /// Text widths by (text, size), so layout code doesn't create DirectWrite layouts.
    widths: RefCell<HashMap<(&'static str, u32), f32>>,
    /// Base transform of the frame being drawn (screen offset).
    base: std::cell::Cell<Matrix3x2>,
    /// Light crosshair for the dimmed area, where the inverting `IDC_CROSS` can vanish.
    crosshair: Crosshair,
}

fn now() -> Instant {
    Instant::now()
}

fn secs(since: Instant) -> f32 {
    since.elapsed().as_secs_f32()
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

impl Overlay {
    /// `class`: a registered window class whose procedure forwards to `handle`. Windows are
    /// created on first use (one per monitor) and kept hidden between snips.
    pub fn new(_g: &Gfx, class: PCWSTR, hinst: HINSTANCE, ui: &UiState) -> Result<Overlay> {
        Ok(Overlay {
            class,
            hinst,
            screens: Vec::new(),
            msg_hwnd: HWND::default(),
            cap: None,
            shot: None,
            mosaic: None,
            visible: false,
            sel: None,
            drag: Drag::None,
            mouse: Pt::default(),
            snap: None,
            tool: Tool::from_id(&ui.tool),
            color: ui.color.min(theme::PALETTE.len() - 1),
            size: ui.size.min(2),
            annots: Vec::new(),
            history: Vec::new(),
            future: Vec::new(),
            hover_annot: None,
            selected: None,
            current: None,
            text: None,
            hover: None,
            hover_since: now(),
            pressed: None,
            popover: false,
            opened_at: now(),
            toolbar_at: None,
            closing: None,
            size_flash: None,
            caret_on: true,
            loupe_rgb: (0, 0, 0),
            probe: None,
            cfg_magnifier: true,
            cfg_image_editor: false,
            cfg_dim: 0.5,
            mode: Mode::from_id(&ui.mode),
            record: false,
            ocr: false,
            reading: Reading::None,
            read_seq: 0,
            word_sel: None,
            hover_word: None,
            rec_fps: if REC_FPS.contains(&ui.rec_fps) { ui.rec_fps } else { 30 },
            keys: Keys::default(),
            bar_mon: Rect::default(),
            bar_scale: 1.0,
            annot_version: 0,
            widths: RefCell::new(HashMap::new()),
            base: std::cell::Cell::new(Matrix3x2::identity()),
            crosshair: Crosshair::new(),
        })
    }

    pub fn ui_state(&self) -> UiState {
        UiState { tool: self.tool.id().into(), color: self.color, size: self.size, mode: self.mode.id().into(), rec_fps: self.rec_fps, ..UiState::load() }
    }

    /// Saves the overlay's part of the persisted UI state.
    pub fn store_ui_state(&self) {
        let o = self.ui_state();
        UiState::update(|s| {
            s.tool = o.tool;
            s.color = o.color;
            s.size = o.size;
            s.mode = o.mode;
            s.rec_fps = o.rec_fps;
        });
    }

    /// The overlay windows (to hand over to a new Overlay after a device loss).
    pub fn into_windows(mut self) -> Vec<HWND> {
        self.screens.drain(..).map(|mut s| {
            s.surface = None;
            s.hwnd
        }).collect()
    }

    /// Reuses windows from a previous Overlay (after a device loss).
    pub fn adopt_windows(&mut self, g: &Gfx, hwnds: Vec<HWND>) {
        for hwnd in hwnds {
            let surface = Surface::new(g, hwnd, 8, 8).ok();
            self.screens.push(Screen { hwnd, surface, rect: Rect::default(), key: None });
        }
    }

    /// Width of a fixed label, cached per size.
    fn text_w(&self, g: &Gfx, s: &'static str, size: f32) -> f32 {
        let key = (s, (size * 8.0).round() as u32);
        if let Some(w) = self.widths.borrow().get(&key) {
            return *w;
        }
        let w = g.measure(s, size, W_SEMIBOLD).0;
        self.widths.borrow_mut().insert(key, w);
        w
    }

    fn owns(&self, hwnd: HWND) -> bool {
        !hwnd.is_invalid() && self.screens.iter().any(|s| s.hwnd == hwnd)
    }

    /// Window used for timers.
    fn timer_hwnd(&self) -> Option<HWND> {
        self.screens.first().map(|s| s.hwnd)
    }

    /// One window per monitor, positioned and sized; extra windows are destroyed.
    fn ensure_screens(&mut self, g: &Gfx, cap: &Capture) -> Result<()> {
        let n = cap.monitors.len();
        while self.screens.len() > n {
            if let Some(mut s) = self.screens.pop() {
                s.surface = None;
                unsafe {
                    let _ = DestroyWindow(s.hwnd);
                }
            }
        }
        while self.screens.len() < n {
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                    self.class,
                    windows::core::w!("Clack overlay"),
                    WS_POPUP,
                    0,
                    0,
                    8,
                    8,
                    None,
                    None,
                    Some(self.hinst),
                    None,
                )?
            };
            let surface = Some(Surface::new(g, hwnd, 8, 8)?);
            self.screens.push(Screen { hwnd, surface, rect: Rect::default(), key: None });
        }
        for (s, m) in self.screens.iter_mut().zip(&cap.monitors) {
            s.rect = m.rect;
            s.key = None;
            let (w, h) = (m.rect.w() as i32, m.rect.h() as i32);
            unsafe {
                SetWindowPos(
                    s.hwnd,
                    Some(HWND_TOPMOST),
                    m.rect.x0 as i32 + cap.origin_x,
                    m.rect.y0 as i32 + cap.origin_y,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_NOREDRAW,
                )?;
            }
            if let Some(sf) = &mut s.surface {
                sf.resize(g, w as u32, h as u32)?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ lifecycle

    /// Shows the overlay for a fresh capture. Renders the first frame before the window
    /// becomes visible so it appears fully formed.
    pub fn begin(&mut self, g: &Gfx, cap: Capture, cfg: &Config) -> Result<()> {
        self.record = false;
        self.ocr = false;
        self.clear_reading();
        self.open(g, cap, cfg)
    }

    /// Shows the overlay in Text mode for a fresh capture.
    pub fn begin_text(&mut self, g: &Gfx, cap: Capture, cfg: &Config) -> Result<()> {
        self.record = false;
        self.ocr = true;
        self.clear_reading();
        self.open(g, cap, cfg)
    }

    /// Shows the overlay to pick the area of a screen recording. `cap` comes from
    /// `Capture::layout` (no image: the live screen shows through).
    pub fn begin_record(&mut self, g: &Gfx, cap: Capture, cfg: &Config) -> Result<()> {
        self.record = true;
        self.ocr = false;
        self.clear_reading();
        self.open(g, cap, cfg)
    }

    pub fn is_record(&self) -> bool {
        self.record
    }

    pub fn is_text(&self) -> bool {
        self.ocr
    }

    /// Switches an open snip between snipping and Text mode (same capture). With an area
    /// selected, Text mode copies its text right away.
    pub fn set_text_mode(&mut self, g: &Gfx, text: bool) -> Action {
        if !self.visible || self.closing.is_some() || self.record || self.ocr == text {
            return Action::None;
        }
        self.ocr = text;
        self.popover = false;
        self.clear_reading();
        if text && self.sel.is_some() {
            return self.read_area(g);
        }
        self.invalidate();
        Action::None
    }

    fn clear_reading(&mut self) {
        self.reading = Reading::None;
        self.word_sel = None;
        self.hover_word = None;
    }

    /// The result of `read_area`'s request (a stale one, for an area since changed, is dropped).
    pub fn text_ready(&mut self, g: &Gfx, out: ocr::Outcome) {
        let Reading::Busy { id, area } = self.reading else { return };
        if out.id != id || !self.visible || self.closing.is_some() {
            return;
        }
        self.reading = match out.result {
            Ok(mut text) => {
                for w in &mut text.words {
                    w.rect = w.rect.offset(area.x0, area.y0);
                }
                Reading::Ready { area, text }
            }
            Err(_) => Reading::Failed,
        };
        self.hover_word = self.word_at(self.mouse);
        self.set_cursor(g);
        self.invalidate();
    }

    /// The rebindable keys (set before showing; also updates the tooltips).
    pub fn set_keys(&mut self, keys: Keys) {
        self.keys = keys;
    }

    /// Switches the open overlay between snipping and recording, keeping the selected area
    /// (clipped to one monitor for a recording; annotations don't carry over). `cap` is what
    /// the new kind needs: a fresh capture for a snip, `Capture::layout` for a recording.
    /// Returns `Action::Text` when switching to Text mode with an area selected (its text is
    /// copied right away, as the Text key does on a snip).
    pub fn switch_kind(&mut self, g: &Gfx, cap: Capture, record: bool, text: bool) -> Result<Action> {
        if !self.visible || self.closing.is_some() || self.record == record {
            return Ok(Action::None);
        }
        self.ocr = text && !record;
        self.clear_reading();
        self.release_mouse();
        self.cancel_drag();
        self.commit_text();
        if record {
            self.annots.clear();
            self.history.clear();
            self.future.clear();
            self.current = None;
            self.text = None;
            self.hover_annot = None;
            self.selected = None;
            self.annot_version += 1;
            self.sel = self.sel.and_then(|r| r.intersect(&cap.monitor_at(r.center()).rect)).filter(|r| r.w() >= 2.0 && r.h() >= 2.0);
        }
        self.record = record;
        self.popover = false;
        self.mosaic = None;
        if record {
            self.probe = None;
            self.shot = None;
        } else {
            self.probe = ColorProbe::new(g, &cap.shot);
            self.shot = Some(cap.shot.clone());
        }
        self.cap = Some(cap);
        if self.sel.is_some() {
            self.toolbar_at = Some(now()); // the other toolbar slides in
        }
        let affinity = if record { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        for s in &mut self.screens {
            s.key = None;
            unsafe {
                let _ = SetWindowDisplayAffinity(s.hwnd, affinity);
            }
        }
        self.update_snap();
        self.update_loupe_color(g);
        self.invalidate();
        if self.ocr && self.sel.is_some() {
            return Ok(self.read_area(g));
        }
        Ok(Action::None)
    }

    /// Record mode: the monitor (screen coordinates) the recording will be on, as far as
    /// known now: the area's, else where the drag started, else where the overlay opened (not
    /// wherever the mouse happens to be, so the recorder isn't re-prepared on every monitor
    /// the cursor crosses). The app prepares the recorder there while the user is choosing.
    pub fn record_target(&self) -> Option<Rect> {
        if !self.record || !self.visible || self.closing.is_some() {
            return None;
        }
        let cap = self.cap.as_ref()?;
        let p = match (self.sel, &self.drag) {
            (Some(r), _) => r.center(),
            (None, Drag::Select { start, .. }) => *start,
            _ => self.bar_mon.center(),
        };
        Some(cap.monitor_at(p).rect.offset(cap.origin_x as f32, cap.origin_y as f32))
    }

    fn open(&mut self, g: &Gfx, cap: Capture, cfg: &Config) -> Result<()> {
        self.cfg_magnifier = cfg.magnifier;
        self.cfg_image_editor = cfg.image_editor;
        self.cfg_dim = cfg.dim;
        self.crosshair.refresh();
        self.sel = None;
        self.drag = Drag::None;
        self.annots.clear();
        self.history.clear();
        self.future.clear();
        self.hover_annot = None;
        self.selected = None;
        self.current = None;
        self.text = None;
        self.hover = None;
        self.pressed = None;
        self.popover = false;
        self.toolbar_at = None;
        self.closing = None;
        self.size_flash = None;
        self.mosaic = None;
        self.hover = None;
        self.annot_version += 1;

        self.ensure_screens(g, &cap)?;
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        self.mouse = Pt::new((pt.x - cap.origin_x) as f32, (pt.y - cap.origin_y) as f32);
        let mon = cap.monitor_at(self.mouse);
        self.bar_mon = mon.rect;
        self.bar_scale = mon.scale;
        if self.record {
            self.probe = None;
            self.shot = None;
        } else {
            self.probe = ColorProbe::new(g, &cap.shot);
            self.shot = Some(cap.shot.clone());
        }
        self.cap = Some(cap);
        // While picking a recording area the overlay sits over the live screen; keep it out
        // of any capture so it can never end up in the recording.
        let affinity = if self.record { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        for s in &self.screens {
            unsafe {
                let _ = SetWindowDisplayAffinity(s.hwnd, affinity);
            }
        }
        self.update_snap();
        self.update_loupe_color(g);
        self.opened_at = now();
        // First frame of every screen before any window shows, so they appear fully formed.
        self.visible = true;
        self.paint(g);
        let focus = self
            .screens
            .iter()
            .find(|s| s.rect.contains(self.mouse))
            .or(self.screens.first())
            .map(|s| s.hwnd);
        unsafe {
            for s in &self.screens {
                let _ = ShowWindow(s.hwnd, SW_SHOWNOACTIVATE);
            }
            if let Some(h) = focus {
                self.msg_hwnd = h;
                force_foreground(h);
                let _ = SetFocus(Some(h));
            }
            if let Some(c) = self.crosshair_cursor() {
                SetCursor(Some(c));
            }
        }
        self.invalidate();
        Ok(())
    }

    /// Immediately hides the overlay and releases capture memory.
    pub fn hide(&mut self, g: &Gfx) {
        if !self.visible {
            return;
        }
        unsafe {
            for s in &self.screens {
                let _ = ShowWindow(s.hwnd, SW_HIDE);
            }
            if let Some(h) = self.timer_hwnd() {
                for t in [TIMER_CARET, TIMER_TOOLTIP, TIMER_FRAME] {
                    let _ = KillTimer(Some(h), t);
                }
            }
            if self.owns(GetCapture()) {
                let _ = ReleaseCapture();
            }
        }
        self.visible = false;
        self.probe = None;
        self.closing = None;
        self.cap = None;
        self.shot = None;
        self.mosaic = None;
        self.annots.clear();
        self.history.clear();
        self.future.clear();
        self.hover_annot = None;
        self.selected = None;
        self.current = None;
        self.text = None;
        self.drag = Drag::None;
        for s in &mut self.screens {
            s.key = None;
            if let Some(sf) = &mut s.surface {
                sf.trim(g);
            }
        }
    }

    /// Asks for a paint pass; `paint` then redraws only the screens whose content changed.
    fn invalidate(&self) {
        if let Some(h) = self.timer_hwnd() {
            unsafe {
                let _ = InvalidateRect(Some(h), None, false);
            }
        }
    }

    fn start_close(&mut self) {
        if self.closing.is_none() {
            self.closing = Some(now());
            self.invalidate();
        }
    }

    // ------------------------------------------------------------------ geometry helpers

    fn bounds(&self) -> Rect {
        self.cap.as_ref().map(|c| c.bounds()).unwrap_or_default()
    }

    /// DPI scale of the monitor that hosts the UI right now.
    fn scale(&self) -> f32 {
        let Some(cap) = &self.cap else { return 1.0 };
        let p = self.sel.map(|r| Pt::new(r.cx(), r.y1.min(self.bounds().y1 - 1.0))).unwrap_or(self.mouse);
        cap.monitor_at(p).scale
    }

    fn active_rect(&self) -> Option<Rect> {
        match &self.drag {
            Drag::Select { start, moved: true } => Some(self.drag_rect(*start, self.mouse)),
            _ => self.sel,
        }
    }

    fn drag_rect(&self, a: Pt, b: Pt) -> Rect {
        let r = Rect::from_pts(Pt::new(a.x.floor(), a.y.floor()), Pt::new(b.x.floor(), b.y.floor()));
        r.intersect(&self.sel_limit(a)).unwrap_or(Rect::new(r.x0, r.y0, r.x0, r.y0))
    }

    /// Where a selection anchored at `p` may go: the whole desktop for a snip, the monitor
    /// under `p` for a recording (one monitor per recording).
    fn sel_limit(&self, p: Pt) -> Rect {
        match (&self.cap, self.record) {
            (Some(cap), true) => cap.monitor_at(p).rect,
            _ => self.bounds(),
        }
    }

    /// The window or monitor a click would select (Window / Screen mode, nothing selected).
    fn update_snap(&mut self) {
        let idle = matches!(self.drag, Drag::None | Drag::Select { moved: false, .. } | Drag::Button(_));
        self.snap = match (&self.cap, self.sel, idle) {
            (Some(cap), None, true) if !self.over_bar(self.mouse) => match self.mode {
                Mode::Area => None,
                Mode::Window => cap.snap_rect_at(self.mouse).intersect(&self.sel_limit(self.mouse)),
                Mode::Screen => Some(cap.monitor_at(self.mouse).rect),
            },
            _ => None,
        };
    }

    fn over_bar(&self, p: Pt) -> bool {
        self.mode_bar_rect().is_some_and(|r| r.contains(p))
    }

    fn handle_at(&self, p: Pt) -> Option<Handle> {
        let r = self.sel?;
        let s = self.scale();
        let grab = 10.0 * s;
        let inner = 4.0 * s;
        let corners = [
            (Pt::new(r.x0, r.y0), Handle::NW),
            (Pt::new(r.x1, r.y0), Handle::NE),
            (Pt::new(r.x0, r.y1), Handle::SW),
            (Pt::new(r.x1, r.y1), Handle::SE),
        ];
        for (c, h) in corners {
            if c.dist(p) <= grab {
                return Some(h);
            }
        }
        let in_x = p.x >= r.x0 && p.x <= r.x1;
        let in_y = p.y >= r.y0 && p.y <= r.y1;
        if in_x && p.y >= r.y0 - grab && p.y <= r.y0 + inner {
            return Some(Handle::N);
        }
        if in_x && p.y >= r.y1 - inner && p.y <= r.y1 + grab {
            return Some(Handle::S);
        }
        if in_y && p.x >= r.x0 - grab && p.x <= r.x0 + inner {
            return Some(Handle::W);
        }
        if in_y && p.x >= r.x1 - inner && p.x <= r.x1 + grab {
            return Some(Handle::E);
        }
        None
    }

    fn stroke_width(&self) -> f32 {
        (theme::STROKES[self.size] * self.scale()).round().max(1.0)
    }

    fn color(&self) -> Color {
        theme::palette(self.color)
    }

    fn next_counter(&self) -> u32 {
        self.annots
            .iter()
            .filter_map(|a| match a.shape {
                Shape::Counter { n, .. } => Some(n),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    // ------------------------------------------------------------------ toolbar layout

    fn toolbar(&self, g: &Gfx) -> Option<Toolbar> {
        let sel = self.sel?;
        if matches!(self.drag, Drag::Select { moved: true, .. }) {
            return None;
        }
        let cap = self.cap.as_ref()?;
        let s = self.scale();
        let btn = (34.0 * s).round();
        let gap = (2.0 * s).round();
        let pad = (6.0 * s).round();
        let sep = (13.0 * s).round();
        let copy_label_w = self.text_w(g, "Copy", 13.0 * s);
        let copy_w = (btn + copy_label_w + 10.0 * s).round();

        enum E {
            B(Btn, f32),
            Sep,
        }
        let mut seq: Vec<E> = Vec::new();
        if self.record {
            // Record bar: Record · frame rate | close.
            let rec_w = (btn + self.text_w(g, "Record", 13.0 * s) + 10.0 * s).round();
            let fps_w = (11.0 * s + self.text_w(g, "30 fps", 13.0 * s) + 6.0 * s + 16.0 * s + 6.0 * s).round();
            seq.push(E::B(Btn::RecStart, rec_w));
            seq.push(E::B(Btn::Fps, fps_w));
            seq.push(E::Sep);
            seq.push(E::B(Btn::Close, btn));
        } else if self.ocr {
            // Text mode: Select all | Copy · close.
            let all_w = (self.text_w(g, "Select all", 13.0 * s) + 24.0 * s).round();
            let widest = ["Copy all", "Copy", "Reading…", "No text found", "Can't read text"]
                .iter()
                .map(|l| self.text_w(g, l, 13.0 * s))
                .fold(0.0, f32::max);
            seq.push(E::B(Btn::TextAll, all_w));
            seq.push(E::Sep);
            seq.push(E::B(Btn::TextCopy, (btn + widest + 12.0 * s).round()));
            seq.push(E::B(Btn::Close, btn));
        } else {
            for t in TOOLS {
                seq.push(E::B(Btn::Tool(t), btn));
                // Move and Select arrange what is there; the tools after them draw.
                if t == Tool::Select {
                    seq.push(E::Sep);
                }
            }
            seq.push(E::Sep);
            seq.push(E::B(Btn::Style, btn));
            seq.push(E::Sep);
            seq.push(E::B(Btn::Undo, btn));
            seq.push(E::B(Btn::Redo, btn));
            seq.push(E::Sep);
            seq.push(E::B(Btn::CopyText, btn));
            if self.cfg_image_editor {
                seq.push(E::B(Btn::Edit, btn));
            }
            seq.push(E::B(Btn::Save, btn));
            seq.push(E::B(Btn::Copy, copy_w));
            seq.push(E::B(Btn::Close, btn));
        }

        let mut width = pad * 2.0;
        for (i, e) in seq.iter().enumerate() {
            width += match e {
                E::B(_, w) => *w,
                E::Sep => sep,
            };
            if i + 1 < seq.len() {
                width += gap;
            }
        }
        let height = btn + pad * 2.0;
        let margin = (10.0 * s).round();
        let mon = cap.monitor_at(Pt::new(sel.cx(), sel.cy()));
        let work = mon.work.inflate(-4.0 * s);
        let x = (sel.cx() - width * 0.5).round();
        let mut below = true;
        let mut y = sel.y1 + margin;
        if y + height > work.y1 {
            if sel.y0 - margin - height >= work.y0 {
                y = sel.y0 - margin - height;
                below = false;
            } else {
                y = (sel.y1 - margin - height).min(work.y1 - height);
            }
        }
        let rect = Rect::xywh(x, y.round(), width, height).clamp_into(&work);

        let mut items = Vec::new();
        let mut seps = Vec::new();
        let mut cx = rect.x0 + pad;
        let cy = rect.y0 + pad;
        for e in seq {
            match e {
                E::B(b, w) => {
                    items.push((b, Rect::xywh(cx, cy, w, btn)));
                    cx += w + gap;
                }
                E::Sep => {
                    seps.push((cx + sep * 0.5 - gap * 0.5).round() + 0.5);
                    cx += sep + gap;
                }
            }
        }
        Some(Toolbar { rect, items, seps, below })
    }

    fn popover(&self, tb: &Toolbar) -> Option<(Rect, Vec<(Btn, Rect)>)> {
        if !self.popover {
            return None;
        }
        if self.record {
            return self.fps_popover(tb);
        }
        let cap = self.cap.as_ref()?;
        let s = self.scale();
        let (_, anchor) = tb.items.iter().find(|(b, _)| *b == Btn::Style)?;
        let pad = (10.0 * s).round();
        let sw = (26.0 * s).round();
        let sgap = (6.0 * s).round();
        let n = theme::PALETTE.len() as f32;
        let w = pad * 2.0 + n * sw + (n - 1.0) * sgap;
        let size_h = (30.0 * s).round();
        let h = pad * 2.0 + sw + (10.0 * s).round() + size_h;
        let mon = cap.monitor_at(tb.rect.center());
        let work = mon.work.inflate(-4.0 * s);
        let gap = (8.0 * s).round();
        let mut y = if tb.below { tb.rect.y1 + gap } else { tb.rect.y0 - gap - h };
        if y + h > work.y1 {
            y = tb.rect.y0 - gap - h;
        }
        if y < work.y0 {
            y = tb.rect.y1 + gap;
        }
        let r = Rect::xywh((anchor.cx() - w * 0.5).round(), y.round(), w, h).clamp_into(&work);
        let mut items = Vec::new();
        for i in 0..theme::PALETTE.len() {
            items.push((Btn::Swatch(i), Rect::xywh(r.x0 + pad + i as f32 * (sw + sgap), r.y0 + pad, sw, sw)));
        }
        let size_w = (44.0 * s).round();
        let total = size_w * 3.0 + sgap * 2.0;
        let sx = r.cx() - total * 0.5;
        let sy = r.y1 - pad - size_h;
        for i in 0..3 {
            items.push((Btn::Size(i), Rect::xywh((sx + i as f32 * (size_w + sgap)).round(), sy, size_w, size_h)));
        }
        Some((r, items))
    }

    /// Record bar's frame-rate choices: one row of pills next to the toolbar, under the Fps button.
    fn fps_popover(&self, tb: &Toolbar) -> Option<(Rect, Vec<(Btn, Rect)>)> {
        let cap = self.cap.as_ref()?;
        let s = self.scale();
        let (_, anchor) = tb.items.iter().find(|(b, _)| *b == Btn::Fps)?;
        let pad = (6.0 * s).round();
        let gap = (2.0 * s).round();
        let pw = (62.0 * s).round();
        let ph = (34.0 * s).round();
        let n = REC_FPS.len() as f32;
        let w = pad * 2.0 + n * pw + (n - 1.0) * gap;
        let h = pad * 2.0 + ph;
        let mon = cap.monitor_at(tb.rect.center());
        let work = mon.work.inflate(-4.0 * s);
        let off = (8.0 * s).round();
        let mut y = if tb.below { tb.rect.y1 + off } else { tb.rect.y0 - off - h };
        if y + h > work.y1 {
            y = tb.rect.y0 - off - h;
        }
        if y < work.y0 {
            y = tb.rect.y1 + off;
        }
        let r = Rect::xywh((anchor.cx() - w * 0.5).round(), y.round(), w, h).clamp_into(&work);
        let items = REC_FPS
            .iter()
            .enumerate()
            .map(|(i, f)| (Btn::FpsOpt(*f), Rect::xywh(r.x0 + pad + i as f32 * (pw + gap), r.y0 + pad, pw, ph)))
            .collect();
        Some((r, items))
    }

    /// Mode bar: Snip / Record | Area · Window · Screen | Close, top centre of the monitor the
    /// overlay opened on. Shown until something is selected (and hidden while dragging a new
    /// area).
    fn mode_bar(&self, g: &Gfx) -> Option<ModeBar> {
        if self.sel.is_some() || self.closing.is_some() || self.cap.is_none() || matches!(self.drag, Drag::Select { moved: true, .. }) {
            return None;
        }
        let s = self.bar_scale;
        let btn = (34.0 * s).round();
        let gap = (2.0 * s).round();
        let pad = (6.0 * s).round();
        let sep = (13.0 * s).round();
        let seg = (38.0 * s).round();
        let inset = (2.0 * s).round();
        let mut widths = Vec::new();
        for m in MODES {
            widths.push((Btn::Mode(m), (12.0 * s + 18.0 * s + 8.0 * s + self.text_w(g, m.label(), 13.0 * s) + 14.0 * s).round()));
        }
        let modes_w: f32 = widths.iter().map(|(_, w)| *w).sum::<f32>() + gap * (MODES.len() as f32 - 1.0);
        let kind_w = seg * 3.0 + inset * 2.0;
        let width = pad * 2.0 + kind_w + gap + sep + gap + modes_w + gap + sep + gap + btn;
        let height = btn + pad * 2.0;
        let rect = Rect::xywh((self.bar_mon.cx() - width * 0.5).round(), (self.bar_mon.y0 + 14.0 * s).round(), width, height);
        let mut items = Vec::new();
        let mut seps = Vec::new();
        let mut x = rect.x0 + pad;
        let y = rect.y0 + pad;
        let kind = Rect::xywh(x, y, kind_w, btn);
        let inner = kind.inflate(-inset);
        items.push((Btn::Snip, Rect::xywh(inner.x0, inner.y0, seg, inner.h())));
        items.push((Btn::TextMode, Rect::xywh(inner.x0 + seg, inner.y0, seg, inner.h())));
        items.push((Btn::Record, Rect::xywh(inner.x0 + seg * 2.0, inner.y0, seg, inner.h())));
        x += kind_w + gap;
        seps.push((x + sep * 0.5 - gap * 0.5).round() + 0.5);
        x += sep + gap;
        for (b, w) in widths {
            items.push((b, Rect::xywh(x, y, w, btn)));
            x += w + gap;
        }
        seps.push((x + sep * 0.5 - gap * 0.5).round() + 0.5);
        x += sep + gap;
        items.push((Btn::Close, Rect::xywh(x, y, btn, btn)));
        Some(ModeBar { rect, items, seps, kind })
    }

    /// Bar bounds without measuring text (cheap, for hit tests in hot paths); at least as
    /// wide as the bar.
    fn mode_bar_rect(&self) -> Option<Rect> {
        if self.sel.is_some() || self.closing.is_some() || self.cap.is_none() {
            return None;
        }
        let s = self.bar_scale;
        let w = 560.0 * s;
        Some(Rect::xywh(self.bar_mon.cx() - w * 0.5, self.bar_mon.y0 + 14.0 * s, w, 46.0 * s))
    }

    fn button_at(&self, g: &Gfx, p: Pt) -> Option<Btn> {
        if let Some(bar) = self.mode_bar(g) {
            if bar.rect.contains(p) {
                return bar.items.iter().find(|(_, r)| r.contains(p)).map(|(b, _)| *b);
            }
        }
        let tb = self.toolbar(g)?;
        if let Some((pr, items)) = self.popover(&tb) {
            if pr.contains(p) {
                return items.iter().find(|(_, r)| r.contains(p)).map(|(b, _)| *b);
            }
        }
        if tb.rect.contains(p) {
            return tb.items.iter().find(|(_, r)| r.contains(p)).map(|(b, _)| *b);
        }
        None
    }

    fn over_ui(&self, g: &Gfx, p: Pt) -> bool {
        if self.mode_bar(g).is_some_and(|b| b.rect.contains(p)) {
            return true;
        }
        let Some(tb) = self.toolbar(g) else { return false };
        if tb.rect.contains(p) {
            return true;
        }
        self.popover(&tb).is_some_and(|(r, _)| r.contains(p))
    }

    // ------------------------------------------------------------------ input

    /// Message from one of the overlay windows.
    pub fn handle(&mut self, g: &Gfx, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> (Option<LRESULT>, Action) {
        if msg == WM_PAINT {
            // Paint passes cover every screen; validate whichever window asked.
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            if !self.visible {
                return (Some(LRESULT(0)), Action::None);
            }
            return (Some(LRESULT(0)), self.paint(g));
        }
        if !self.visible {
            return (None, Action::None);
        }
        let Some(origin) = self.screens.iter().find(|s| s.hwnd == hwnd).map(|s| (s.rect.x0, s.rect.y0)) else {
            return (None, Action::None);
        };
        self.msg_hwnd = hwnd;
        let p = Pt::new(loword(lp.0) as f32 + origin.0, hiword(lp.0) as f32 + origin.1);
        self.on_msg(g, msg, wp, lp, p)
    }

    /// `p`: the message's mouse position in overlay coordinates (if it has one).
    fn on_msg(&mut self, g: &Gfx, msg: u32, wp: WPARAM, lp: LPARAM, p: Pt) -> (Option<LRESULT>, Action) {
        let pt = || p;
        let mut action = Action::None;
        let res = match msg {
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_MOUSEMOVE => {
                self.on_move(g, pt());
                // WM_SETCURSOR comes before the move, with the previous position, and a captured
                // drag gets none: set it again from where the mouse is now (SetCursor with the
                // current cursor does nothing).
                self.set_cursor(g);
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                action = self.on_down(g, pt(), msg == WM_LBUTTONDBLCLK);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                action = self.on_up(g, pt());
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN => {
                self.on_right(g);
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = hiword(wp.0 as isize);
                self.on_wheel(delta);
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = VIRTUAL_KEY(wp.0 as u16);
                if msg == WM_SYSKEYDOWN && vk == VK_F4 {
                    self.start_close_now(); // Alt+F4 cancels instead of destroying the window
                } else {
                    let (_, a) = self.on_key(g, vk);
                    action = a;
                }
                Some(LRESULT(0))
            }
            // Swallow Alt so it doesn't enter (non-existent) menu mode or beep.
            WM_SYSKEYUP | WM_SYSCHAR => Some(LRESULT(0)),
            WM_CLOSE => {
                self.start_close_now();
                Some(LRESULT(0))
            }
            WM_CHAR => {
                self.on_char(wp.0 as u32);
                Some(LRESULT(0))
            }
            WM_SETCURSOR => {
                if loword(lp.0) as u32 == HTCLIENT {
                    self.set_cursor(g);
                    Some(LRESULT(1))
                } else {
                    None
                }
            }
            WM_TIMER => {
                let th = self.timer_hwnd();
                let kill = |id| unsafe {
                    if let Some(h) = th {
                        let _ = KillTimer(Some(h), id);
                    }
                };
                match wp.0 {
                    TIMER_CARET => {
                        self.caret_on = !self.caret_on;
                        if self.text.is_none() {
                            kill(TIMER_CARET);
                        }
                    }
                    TIMER_TOOLTIP | TIMER_FRAME => kill(wp.0),
                    _ => {}
                }
                self.invalidate();
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if !matches!(self.drag, Drag::None) && !self.owns(unsafe { GetCapture() }) {
                    self.cancel_drag();
                }
                Some(LRESULT(0))
            }
            WM_DPICHANGED => Some(LRESULT(0)), // we size the window ourselves
            _ => None,
        };
        (res, action)
    }

    fn set_cursor(&self, g: &Gfx) {
        let p = self.mouse;
        let id = match &self.drag {
            Drag::Move { .. } | Drag::MoveAnnot { .. } => IDC_SIZEALL,
            Drag::Reshape { grip, .. } => grip_cursor(*grip),
            Drag::Resize { handle, .. } => handle_cursor(*handle),
            Drag::Button(_) => IDC_HAND,
            Drag::Select { .. } => IDC_CROSS,
            Drag::Draw => IDC_CROSS,
            Drag::TextSelect { .. } => IDC_IBEAM,
            Drag::None => {
                if self.closing.is_some() {
                    IDC_ARROW
                } else if self.over_ui(g, p) {
                    if self.button_at(g, p).is_some() {
                        IDC_HAND
                    } else {
                        IDC_ARROW
                    }
                } else if let Some((_, grip)) = self.grip_at(p) {
                    grip_cursor(grip)
                } else if self.text.as_ref().is_some_and(|t| t.annot.bounds(g).inflate(4.0 * self.scale()).contains(p))
                    || (self.hover_annot.is_some() && self.text.is_none() && matches!(self.tool, Tool::Text | Tool::Select))
                {
                    IDC_SIZEALL
                } else if let Some(h) = self.handle_at(p) {
                    handle_cursor(h)
                } else if self.sel.is_some_and(|r| r.contains(p)) && self.ocr {
                    if self.word_at(p).is_some() {
                        IDC_IBEAM
                    } else {
                        IDC_ARROW
                    }
                } else if self.sel.is_some_and(|r| r.contains(p)) && self.record {
                    IDC_SIZEALL
                } else if self.sel.is_some_and(|r| r.contains(p)) {
                    match self.tool {
                        Tool::Crop => IDC_SIZEALL,
                        Tool::Text => IDC_IBEAM,
                        Tool::Select => IDC_ARROW,
                        _ => IDC_CROSS,
                    }
                } else {
                    IDC_CROSS
                }
            }
        };
        let c = if id == IDC_CROSS { self.crosshair_cursor() } else { unsafe { LoadCursorW(None, id) }.ok() };
        if let Some(c) = c {
            unsafe {
                SetCursor(Some(c));
            }
        }
    }

    /// The system cross over the clear area, the light one over the dim (as `draw_frame`
    /// dims it). A selection being dragged out has the cross on its corner, with arms over
    /// both: the light one, whose soft edge reads on both, takes that.
    fn crosshair_cursor(&self) -> Option<HCURSOR> {
        let clear = self.active_rect().or(self.snap);
        let dimmed = self.cfg_dim >= DIM_LIGHT_CROSS
            && (matches!(self.drag, Drag::Select { moved: true, .. }) || !clear.is_some_and(|r| r.contains(self.mouse)));
        let light = match &self.cap {
            Some(cap) if dimmed => self.crosshair.light(cap.monitor_at(self.mouse).scale),
            _ => None,
        };
        light.or_else(Crosshair::system)
    }

    /// Captures on the window that got the button press; moves then keep arriving there
    /// (in its client coordinates) even over other monitors.
    fn capture_mouse(&self) {
        if self.owns(self.msg_hwnd) {
            unsafe {
                SetCapture(self.msg_hwnd);
            }
        }
    }

    fn release_mouse(&self) {
        unsafe {
            if self.owns(GetCapture()) {
                let _ = ReleaseCapture();
            }
        }
    }

    fn cancel_drag(&mut self) {
        // A cancelled annotation drag puts the annotation back.
        let drag = std::mem::replace(&mut self.drag, Drag::None);
        if let Drag::Reshape { moved: true, before, .. } = drag {
            self.annots = before;
            self.annot_version += 1;
        } else if let Drag::MoveAnnot { index, shift, moved: true, before, .. } = drag {
            match index {
                Some(_) => self.annots = before,
                None => {
                    if let Some(t) = &mut self.text {
                        t.annot.translate(shift.scale(-1.0));
                    }
                }
            }
            self.annot_version += 1;
        }
        self.drag = Drag::None;
        self.current = None;
        self.pressed = None;
        self.update_snap();
        self.invalidate();
    }

    /// Starts reading the color under the cursor; the result arrives a frame later (see
    /// `ColorProbe`), so mouse moves never wait for the GPU.
    fn update_loupe_color(&mut self, _g: &Gfx) {
        let (x, y) = (self.mouse.x.floor() as i32, self.mouse.y.floor() as i32);
        let in_bounds = self.cap.as_ref().is_some_and(|c| x < c.width as i32 && y < c.height as i32);
        if let (Some(p), true) = (&mut self.probe, in_bounds) {
            p.request(x, y);
            if let Some(rgb) = p.poll(false) {
                self.loupe_rgb = rgb;
            }
        }
    }

    fn on_move(&mut self, g: &Gfx, p: Pt) {
        self.mouse = p;
        if self.cfg_magnifier && matches!(self.drag, Drag::None | Drag::Select { .. } | Drag::Resize { .. }) {
            self.update_loupe_color(g);
        }
        let shift = key_down(VK_SHIFT);
        let limit = match &self.drag {
            Drag::Move { orig, .. } | Drag::Resize { orig, .. } => self.sel_limit(orig.center()),
            _ => self.bounds(),
        };
        match &mut self.drag {
            Drag::Select { start, moved } => {
                if !*moved && start.dist(p) >= 3.0 {
                    *moved = true;
                    self.popover = false;
                }
            }
            Drag::Move { start, orig } => {
                let r = orig.offset((p.x - start.x).round(), (p.y - start.y).round());
                self.sel = Some(r.clamp_into(&limit));
            }
            Drag::Resize { handle, start, orig } => {
                let (dx, dy) = ((p.x - start.x).round(), (p.y - start.y).round());
                let mut r = *orig;
                match handle {
                    Handle::N => r.y0 += dy,
                    Handle::S => r.y1 += dy,
                    Handle::W => r.x0 += dx,
                    Handle::E => r.x1 += dx,
                    Handle::NW => {
                        r.x0 += dx;
                        r.y0 += dy
                    }
                    Handle::NE => {
                        r.x1 += dx;
                        r.y0 += dy
                    }
                    Handle::SW => {
                        r.x0 += dx;
                        r.y1 += dy
                    }
                    Handle::SE => {
                        r.x1 += dx;
                        r.y1 += dy
                    }
                }
                let r = Rect::from_pts(Pt::new(r.x0, r.y0), Pt::new(r.x1, r.y1));
                if let Some(r) = r.intersect(&limit) {
                    if r.w() >= 1.0 && r.h() >= 1.0 {
                        self.sel = Some(r);
                    }
                }
            }
            Drag::Draw => {
                if let Some(a) = &mut self.current {
                    update_shape(&mut a.shape, p, shift);
                    a.invalidate();
                }
            }
            Drag::Reshape { index, grip, start, orig, moved, .. } => {
                if !*moved && start.dist(p) >= 2.0 {
                    *moved = true;
                }
                if *moved {
                    let d = Pt::new((p.x - start.x).round(), (p.y - start.y).round());
                    let shape = reshape(orig, *grip, d, shift);
                    if let Some(a) = self.annots.get_mut(*index) {
                        a.shape = shape;
                        a.invalidate();
                    }
                    self.annot_version += 1;
                }
            }
            Drag::MoveAnnot { index, start, shift, moved, .. } => {
                if !*moved && start.dist(p) >= 3.0 {
                    *moved = true;
                }
                if *moved {
                    let want = Pt::new((p.x - start.x).round(), (p.y - start.y).round());
                    let (index, done) = (*index, *shift);
                    let done = self.move_annot(g, index, done, want);
                    if let Drag::MoveAnnot { shift, .. } = &mut self.drag {
                        *shift = done;
                    }
                }
            }
            Drag::TextSelect { anchor } => {
                let anchor = *anchor;
                if let Some(i) = self.nearest_word(p) {
                    self.word_sel = Some((anchor, i));
                }
            }
            Drag::Button(_) | Drag::None => {
                if self.ocr {
                    self.hover_word = self.word_at(p);
                }
                let ht = if matches!(self.drag, Drag::None) && self.text.is_none() && self.sel.is_some_and(|r| r.contains(p)) {
                    self.grab_at(g, p)
                } else {
                    None
                };
                if ht != self.hover_annot {
                    self.hover_annot = ht;
                    self.annot_version += 1;
                }
                let h = self.button_at(g, p);
                if h != self.hover {
                    self.hover = h;
                    self.hover_since = now();
                    if let (Some(_), Some(hw)) = (h, self.timer_hwnd()) {
                        unsafe {
                            SetTimer(Some(hw), TIMER_TOOLTIP, (TOOLTIP_DELAY * 1000.0) as u32 + 30, None);
                        }
                    }
                }
            }
        }
        self.update_snap();
        self.invalidate();
    }

    fn on_down(&mut self, g: &Gfx, p: Pt, dbl: bool) -> Action {
        self.mouse = p;
        if self.closing.is_some() {
            return Action::None;
        }
        if let Some(b) = self.button_at(g, p) {
            self.drag = Drag::Button(b);
            self.pressed = Some(b);
            self.capture_mouse();
            self.invalidate();
            return Action::None;
        }
        if self.popover {
            // Click outside the popover closes it and is otherwise ignored.
            self.popover = false;
            if self.over_ui(g, p) {
                self.invalidate();
                return Action::None;
            }
        }
        if self.over_ui(g, p) {
            return Action::None;
        }
        if self.text.is_some() {
            let s = self.scale();
            if self.text.as_ref().is_some_and(|t| t.annot.bounds(g).inflate(4.0 * s).contains(p)) {
                self.drag = Drag::MoveAnnot { index: None, start: p, shift: Pt::default(), moved: false, before: Vec::new() };
                self.capture_mouse();
                return Action::None;
            }
            self.commit_text();
        }
        let Some(sel) = self.sel else {
            self.drag = Drag::Select { start: p, moved: false };
            self.capture_mouse();
            self.invalidate();
            return Action::None;
        };
        // The selected annotation's grips come before the area's handles under them.
        if let Some((index, grip)) = self.grip_at(p) {
            let orig = self.annots[index].shape.clone();
            self.drag = Drag::Reshape { index, grip, start: p, orig, moved: false, before: self.annots.clone() };
            self.capture_mouse();
            self.invalidate();
            return Action::None;
        }
        if let Some(h) = self.handle_at(p) {
            self.drag = Drag::Resize { handle: h, start: p, orig: sel };
            self.capture_mouse();
            self.invalidate();
            return Action::None;
        }
        if !sel.contains(p) {
            self.selected = None;
            self.drag = Drag::Select { start: p, moved: false };
            self.capture_mouse();
            self.invalidate();
            return Action::None;
        }
        if self.ocr {
            // Text mode: a press on a word starts selecting words; elsewhere clears them.
            match self.word_at(p) {
                Some(i) => {
                    self.word_sel = Some((i, i));
                    self.drag = Drag::TextSelect { anchor: i };
                    self.capture_mouse();
                }
                None => self.word_sel = None,
            }
            self.invalidate();
            return Action::None;
        }
        if self.record {
            // No tools while picking a recording area: drag moves it, double-click records.
            if dbl {
                return self.record_action();
            }
            self.drag = Drag::Move { start: p, orig: sel };
            self.capture_mouse();
            self.invalidate();
            return Action::None;
        }
        if let Some(i) = self.grab_at(g, p) {
            if self.tool == Tool::Select {
                self.select(i);
                // A double-click on a text types in it again.
                if dbl && matches!(self.annots[i].shape, Shape::Text { .. }) {
                    self.edit_text(i);
                    self.invalidate();
                    return Action::None;
                }
            }
            self.drag = Drag::MoveAnnot { index: Some(i), start: p, shift: Pt::default(), moved: false, before: self.annots.clone() };
            self.capture_mouse();
            self.invalidate();
            return Action::None;
        }
        if self.tool == Tool::Select {
            // A click on nothing deselects.
            self.selected = None;
            self.invalidate();
            return Action::None;
        }
        let color = self.color();
        let w = self.stroke_width();
        let s = self.scale();
        match self.tool {
            Tool::Crop => {
                if dbl {
                    return self.export(g, true);
                }
                self.drag = Drag::Move { start: p, orig: sel };
            }
            Tool::Text => {
                self.start_text(g, p);
                return Action::None;
            }
            Tool::Counter => {
                let r = theme::COUNTER_R[self.size] * s;
                self.push_annot(Annot::new(Shape::Counter { center: p, n: self.next_counter(), r }, color, w));
                self.invalidate();
                return Action::None;
            }
            Tool::Pixelate => {
                self.ensure_mosaic(g);
                self.current = Some(Annot::new(Shape::Pixelate(p, p), color, w));
                self.drag = Drag::Draw;
            }
            tool => {
                let shape = match tool {
                    Tool::Pen => Shape::Pen(vec![p]),
                    Tool::Highlighter => Shape::Highlighter(vec![p]),
                    Tool::Line => Shape::Line(p, p),
                    Tool::Arrow => Shape::Arrow(p, p),
                    Tool::Rect => Shape::Rect(p, p),
                    _ => Shape::Ellipse(p, p),
                };
                let width = if tool == Tool::Highlighter { (w * 3.6).max(12.0 * s) } else { w };
                self.current = Some(Annot::new(shape, color, width));
                self.drag = Drag::Draw;
            }
        }
        self.capture_mouse();
        self.invalidate();
        Action::None
    }

    fn on_up(&mut self, g: &Gfx, p: Pt) -> Action {
        self.mouse = p;
        let drag = std::mem::replace(&mut self.drag, Drag::None);
        self.release_mouse();
        let mut action = Action::None;
        match drag {
            Drag::Select { start, moved } => {
                let r = if moved {
                    Some(self.drag_rect(start, p))
                } else if self.sel.is_none() {
                    // A click selects what the mode highlights (nothing in Area mode).
                    self.cap.as_ref().and_then(|c| match self.mode {
                        Mode::Area => None,
                        Mode::Window => c.snap_rect_at(p).intersect(&self.sel_limit(p)),
                        Mode::Screen => Some(c.monitor_at(p).rect),
                    })
                } else {
                    None
                };
                if let Some(r) = r.filter(|r| r.w() >= 2.0 && r.h() >= 2.0) {
                    let first = self.sel.is_none();
                    self.sel = Some(r);
                    if first {
                        self.toolbar_at = Some(now());
                    }
                    if self.ocr {
                        // Text mode: read the area; its words show when they are back.
                        self.update_snap();
                        return self.read_area(g);
                    }
                }
            }
            Drag::Draw => {
                if let Some(a) = self.current.take() {
                    if a.is_meaningful() {
                        self.push_annot(a);
                    }
                }
            }
            Drag::Resize { orig, .. } | Drag::Move { orig, .. } if self.ocr && self.sel != Some(orig) => {
                action = self.read_area(g);
            }
            Drag::Button(b) => {
                self.pressed = None;
                if self.button_at(g, p) == Some(b) {
                    action = self.activate(g, b);
                }
            }
            Drag::Reshape { index, moved: true, before, .. } => {
                // Squashed to nothing (an arrow with no length, a box with no width): put it
                // back as it was rather than keep an invisible annotation.
                if self.annots.get(index).is_some_and(|a| a.is_meaningful()) {
                    self.history.push(before);
                    self.future.clear();
                } else {
                    self.annots = before;
                }
                self.annot_version += 1;
            }
            Drag::MoveAnnot { index, moved, before, .. } => match (index, moved) {
                (Some(_), true) => {
                    self.history.push(before);
                    self.future.clear();
                    self.annot_version += 1;
                }
                // A click on a committed text with the Text tool re-opens it for editing.
                (Some(i), false) if self.tool == Tool::Text => self.edit_text(i),
                _ => {}
            },
            _ => {}
        }
        self.update_snap();
        self.invalidate();
        action
    }

    fn on_right(&mut self, _g: &Gfx) {
        if !matches!(self.drag, Drag::None) {
            self.release_mouse();
            self.cancel_drag();
            return;
        }
        if self.text.is_some() {
            self.commit_text();
            self.invalidate();
            return;
        }
        if self.sel.is_none() {
            self.start_close_now();
        } else if self.annots.is_empty() {
            self.sel = None;
            self.popover = false;
            self.update_snap();
            self.invalidate();
        }
    }

    fn start_close_now(&mut self) {
        // Cancel: no fade, get out of the way immediately.
        self.closing = Some(now() - Duration::from_secs(1));
        self.invalidate();
    }

    fn on_wheel(&mut self, delta: i32) {
        if self.sel.is_none() || self.tool == Tool::Crop || self.record {
            return;
        }
        let new = if delta > 0 { (self.size + 1).min(2) } else { self.size.saturating_sub(1) };
        if new != self.size {
            self.size = new;
            self.restyle_selected(Restyle::Size);
            if let Some(t) = &mut self.text {
                if let Shape::Text { size, .. } = &mut t.annot.shape {
                    *size = theme::TEXT_SIZES[new] * crate_scale(self.cap.as_ref(), self.sel);
                }
                t.annot.invalidate();
            }
        }
        self.size_flash = Some(now());
        self.invalidate();
    }

    fn activate(&mut self, g: &Gfx, b: Btn) -> Action {
        match b {
            Btn::Tool(t) => {
                self.commit_text();
                self.tool = t;
                self.selected = None;
                self.popover = false;
            }
            Btn::Style => self.popover = !self.popover,
            Btn::Swatch(i) => {
                self.color = i;
                if let Some(t) = &mut self.text {
                    t.annot.color = theme::palette(i);
                }
                self.restyle_selected(Restyle::Color);
            }
            Btn::Size(i) => {
                self.size = i;
                self.popover = false;
                self.restyle_selected(Restyle::Size);
            }
            Btn::Undo => self.undo(),
            Btn::Redo => self.redo(),
            Btn::Edit => return self.edit_action(g),
            Btn::Save => return self.export(g, false),
            Btn::Copy => return self.export(g, true),
            Btn::Close => self.start_close_now(),
            Btn::Mode(m) => {
                self.mode = m;
                self.update_snap();
            }
            Btn::Snip | Btn::TextMode | Btn::Record => {
                let (record, text) = (b == Btn::Record, b == Btn::TextMode);
                if record != self.record {
                    return Action::Switch { record, text };
                }
                return self.set_text_mode(g, text);
            }
            Btn::CopyText => return self.set_text_mode(g, true),
            Btn::TextAll => self.select_all_words(),
            Btn::TextCopy => return self.copy_text_action(g),
            Btn::RecStart => return self.record_action(),
            Btn::Fps => self.popover = !self.popover,
            Btn::FpsOpt(f) => {
                self.rec_fps = f;
                self.popover = false;
            }
        }
        self.invalidate();
        Action::None
    }

    fn on_key(&mut self, g: &Gfx, vk: VIRTUAL_KEY) -> (bool, Action) {
        if self.closing.is_some() {
            return (true, Action::None);
        }
        let ctrl = key_down(VK_CONTROL);
        let shift = key_down(VK_SHIFT);
        let alt = key_down(VK_MENU);

        if self.text.is_some() {
            return self.on_text_key(g, vk, ctrl, shift);
        }
        // While the mouse drags something, keys other than Esc wait: undo, Select all or a
        // restyle would change what the drag holds on to.
        if !matches!(self.drag, Drag::None) && vk != VK_ESCAPE {
            return (true, Action::None);
        }

        let key = vk.0 as u32;
        if self.keys.snip_record.is_some_and(|k| k.matches(key, ctrl, shift, alt)) {
            return (true, Action::Switch { record: !self.record, text: false });
        }
        if self.keys.copy_text.is_some_and(|k| k.matches(key, ctrl, shift, alt)) {
            // Toggles snip / Text mode, keeping the area (whose text is then read).
            if self.record {
                return (true, Action::Switch { record: false, text: true });
            }
            return (true, self.set_text_mode(g, !self.ocr));
        }
        if !self.record && self.keys.edit.is_some_and(|k| k.matches(key, ctrl, shift, alt)) {
            return (true, self.edit_action(g));
        }
        if let Some(k) = self.keys.mode_next {
            let back = !k.has(MOD_SHIFT) && k.with_shift_toggled().matches(key, ctrl, shift, alt);
            if back || k.matches(key, ctrl, shift, alt) {
                // Only while the mode bar is up: with an area selected the mode does nothing.
                if self.sel.is_none() && !matches!(self.drag, Drag::Select { moved: true, .. }) {
                    self.mode = self.mode.cycle(back);
                    self.update_snap();
                    self.invalidate();
                }
                return (true, Action::None);
            }
        }

        if self.ocr && self.sel.is_some() {
            match vk {
                VK_RETURN => return (true, self.copy_text_action(g)),
                _ if ctrl && vk == VK_C => return (true, self.copy_text_action(g)),
                _ if ctrl && vk == VK_A => {
                    self.select_all_words();
                    self.invalidate();
                    return (true, Action::None);
                }
                VK_ESCAPE if self.word_sel.is_some() => {
                    self.word_sel = None;
                    self.invalidate();
                    return (true, Action::None);
                }
                _ => {}
            }
        }
        let arrow = matches!(vk, VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN);
        if self.record && vk == VK_RETURN {
            return (true, self.record_action());
        }
        if self.record && !(vk == VK_ESCAPE || arrow || (ctrl && vk == VK_A)) {
            return (false, Action::None); // no tools, colors or export keys while picking a recording area
        }
        match vk {
            VK_ESCAPE => {
                if self.popover {
                    self.popover = false;
                } else if !matches!(self.drag, Drag::None) {
                    self.release_mouse();
                    self.cancel_drag();
                } else if self.selected.is_some() {
                    self.selected = None;
                } else {
                    self.start_close_now();
                }
            }
            VK_DELETE | VK_BACK if self.selected.is_some() && matches!(self.drag, Drag::None) => self.delete_selected(),
            VK_RETURN => return (true, self.export(g, true)),
            _ if ctrl && vk == VK_C => return (true, self.export(g, true)),
            _ if ctrl && vk == VK_S => return (true, self.export(g, false)),
            _ if ctrl && (vk == VK_Y || (shift && vk == VK_Z)) => self.redo(),
            _ if ctrl && vk == VK_Z => self.undo(),
            _ if ctrl && vk == VK_A => {
                if let Some(cap) = &self.cap {
                    let r = if shift && !self.record { cap.bounds() } else { cap.monitor_at(self.mouse).rect };
                    if self.sel.is_none() {
                        self.toolbar_at = Some(now());
                    }
                    self.sel = Some(r);
                    self.drag = Drag::None;
                    self.update_snap();
                    if self.ocr {
                        return (true, self.read_area(g));
                    }
                }
            }
            VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN if !alt => {
                let step = if shift { 10.0 } else { 1.0 };
                let (dx, dy) = match vk {
                    VK_LEFT => (-step, 0.0),
                    VK_RIGHT => (step, 0.0),
                    VK_UP => (0.0, -step),
                    _ => (0.0, step),
                };
                if let Some(r) = self.sel {
                    let b = self.sel_limit(r.center());
                    self.sel = Some(if ctrl {
                        // Ctrl+arrows resize from the bottom-right corner.
                        let n = Rect::new(r.x0, r.y0, (r.x1 + dx).max(r.x0 + 1.0), (r.y1 + dy).max(r.y0 + 1.0));
                        n.intersect(&b).unwrap_or(r)
                    } else {
                        r.offset(dx, dy).clamp_into(&b)
                    });
                    if self.ocr {
                        return (true, self.read_area(g));
                    }
                } else {
                    // Nudge the cursor for pixel-precise starts.
                    let mut pt = POINT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut pt);
                        let _ = SetCursorPos(pt.x + dx as i32, pt.y + dy as i32);
                    }
                }
            }
            VK_OEM_4 => {
                self.size = self.size.saturating_sub(1);
                self.restyle_selected(Restyle::Size);
            }
            VK_OEM_6 => {
                self.size = (self.size + 1).min(2);
                self.restyle_selected(Restyle::Size);
            }
            _ if !ctrl && !alt && (0x31..0x31 + theme::PALETTE.len() as u16).contains(&vk.0) => {
                self.color = (vk.0 - 0x31) as usize;
                self.restyle_selected(Restyle::Color);
            }
            _ => {
                let bound = TOOLS.iter().zip(self.keys.tools).find(|(_, k)| k.is_some_and(|k| k.matches(key, ctrl, shift, alt)));
                let Some((t, _)) = bound else { return (false, Action::None) };
                self.tool = *t;
                self.selected = None;
                self.popover = false;
            }
        }
        self.invalidate();
        (true, Action::None)
    }

    // ------------------------------------------------------------------ text tool

    /// Topmost text annotation under `p`.
    fn text_at(&self, g: &Gfx, p: Pt) -> Option<usize> {
        let pad = 3.0 * self.scale();
        self.annots.iter().rposition(|a| matches!(a.shape, Shape::Text { .. }) && a.bounds(g).inflate(pad).contains(p))
    }

    /// The annotation the current tool can drag at `p`, topmost first: any with the Select
    /// tool, only texts with the Text tool.
    fn grab_at(&self, g: &Gfx, p: Pt) -> Option<usize> {
        match self.tool {
            Tool::Text => self.text_at(g, p),
            Tool::Select => {
                let tol = 5.0 * self.scale();
                self.annots.iter().rposition(|a| a.hit(g, p, tol))
            }
            _ => None,
        }
    }

    /// The selected annotation's grip at `p` (Select tool only). Grips outside the area are
    /// not drawn, so they can't be grabbed either.
    fn grip_at(&self, p: Pt) -> Option<(usize, Grip)> {
        let i = self.selected.filter(|_| self.tool == Tool::Select && self.text.is_none())?;
        let area = self.sel?.inflate(1.0);
        let reach = 7.0 * self.scale();
        let a = self.annots.get(i)?;
        grips(a)
            .into_iter()
            .filter(|(_, q)| area.contains(*q) && q.dist(p) <= reach)
            .min_by(|x, y| x.1.dist(p).total_cmp(&y.1.dist(p)))
            .map(|(g, _)| (i, g))
    }

    /// Selects annotation `i`; the style button then shows (and edits) its colour and size.
    fn select(&mut self, i: usize) {
        let Some(a) = self.annots.get(i) else { return };
        self.selected = Some(i);
        if let Some(c) = (0..theme::PALETTE.len()).find(|&k| theme::palette(k) == a.color) {
            self.color = c;
        }
        let value = match &a.shape {
            Shape::Text { size, .. } => *size,
            Shape::Counter { r, .. } => *r,
            Shape::Pixelate(..) => return,
            _ => a.width,
        };
        self.size = (0..3).min_by(|&x, &y| (self.size_value(&a.shape, x) - value).abs().total_cmp(&(self.size_value(&a.shape, y) - value).abs())).unwrap_or(self.size);
    }

    /// What size `k` means for a shape: its text size, circle radius or line width.
    fn size_value(&self, shape: &Shape, k: usize) -> f32 {
        let s = self.scale();
        let w = (theme::STROKES[k] * s).round().max(1.0);
        match shape {
            Shape::Text { .. } => theme::TEXT_SIZES[k] * crate_scale(self.cap.as_ref(), self.sel),
            Shape::Counter { .. } => theme::COUNTER_R[k] * s,
            Shape::Highlighter(_) => (w * 3.6).max(12.0 * s),
            _ => w,
        }
    }

    /// Gives the selected annotation the current colour or size, whichever `part` says (one
    /// undo step, if that changes it). Not during a drag.
    fn restyle_selected(&mut self, part: Restyle) {
        let Some(i) = self.selected.filter(|_| matches!(self.drag, Drag::None)) else { return };
        let Some(a) = self.annots.get(i) else { return };
        let mut n = a.clone();
        match (part, &mut n.shape) {
            (_, Shape::Pixelate(..)) => return,
            (Restyle::Color, _) => n.color = self.color(),
            (Restyle::Size, Shape::Text { size, .. }) => *size = self.size_value(&a.shape, self.size),
            (Restyle::Size, Shape::Counter { r, .. }) => *r = self.size_value(&a.shape, self.size),
            (Restyle::Size, _) => n.width = self.size_value(&a.shape, self.size),
        }
        if n.summary() == a.summary() {
            return;
        }
        self.history.push(self.annots.clone());
        self.future.clear();
        self.annots[i] = n;
        self.annot_version += 1;
    }

    /// Removes the selected annotation (one undo step).
    fn delete_selected(&mut self) {
        let Some(i) = self.selected.take() else { return };
        if i < self.annots.len() {
            self.history.push(self.annots.clone());
            self.future.clear();
            self.annots.remove(i);
            self.hover_annot = None;
            self.annot_version += 1;
        }
    }

    /// Moves an annotation (`None` = the text being edited) that has been moved by `done`
    /// so far to `want` from where it started, keeping its centre inside the selection.
    /// Returns how far it has been moved now.
    fn move_annot(&mut self, g: &Gfx, index: Option<usize>, done: Pt, want: Pt) -> Pt {
        let sel = self.sel;
        let a = match index {
            Some(i) => self.annots.get_mut(i),
            None => self.text.as_mut().map(|t| &mut t.annot),
        };
        let Some(a) = a else { return done };
        let mut want = want;
        if let Some(r) = sel {
            let c0 = a.bounds(g).center().sub(done);
            let c = Pt::new((c0.x + want.x).clamp(r.x0, r.x1), (c0.y + want.y).clamp(r.y0, r.y1));
            want = Pt::new((c.x - c0.x).round(), (c.y - c0.y).round());
        }
        a.translate(want.sub(done));
        self.annot_version += 1;
        self.invalidate();
        want
    }

    fn start_text(&mut self, g: &Gfx, p: Pt) {
        // Clicking an existing text annotation re-opens it for editing.
        if let Some(i) = self.text_at(g, p) {
            self.edit_text(i);
            return;
        }
        let size = theme::TEXT_SIZES[self.size] * self.scale();
        let annot = Annot::new(
            Shape::Text { pos: Pt::new(p.x.round(), (p.y - size * 0.65).round()), text: String::new(), size },
            self.color(),
            self.stroke_width(),
        );
        self.open_text(annot, None);
    }

    /// Re-opens a committed text for editing.
    fn edit_text(&mut self, i: usize) {
        if i >= self.annots.len() {
            return;
        }
        let before = self.annots.clone();
        let annot = self.annots.remove(i);
        let orig = annot.summary();
        self.hover_annot = None;
        self.selected = None;
        self.open_text(annot, Some((before, orig)));
    }

    fn open_text(&mut self, annot: Annot, before: Option<(Vec<Annot>, u64)>) {
        let caret = match &annot.shape {
            Shape::Text { text, .. } => text.len(),
            _ => 0,
        };
        self.text = Some(TextEdit { annot, caret, before });
        self.annot_version += 1;
        self.caret_on = true;
        if let Some(h) = self.timer_hwnd() {
            unsafe {
                SetTimer(Some(h), TIMER_CARET, GetCaretBlinkTime().clamp(300, 1200), None);
            }
        }
        self.invalidate();
    }

    /// Ends text editing. A re-edited text that didn't change goes back exactly where it was
    /// (no undo step); otherwise one undo step restores the state before editing.
    fn commit_text(&mut self) {
        let Some(t) = self.text.take() else { return };
        self.annot_version += 1;
        let keep = t.annot.is_meaningful();
        match t.before {
            None => {
                if keep {
                    self.push_annot(t.annot);
                }
            }
            Some((before, orig)) => {
                if keep && t.annot.summary() == orig {
                    self.annots = before;
                    return;
                }
                if keep {
                    self.annots.push(t.annot);
                }
                self.history.push(before);
                self.future.clear();
            }
        }
    }

    /// Drops the edit in progress (Ctrl+Z while typing); a re-edited text comes back as it was.
    fn discard_text(&mut self) {
        if let Some(t) = self.text.take() {
            if let Some((before, _)) = t.before {
                self.annots = before;
            }
            self.annot_version += 1;
        }
    }

    fn on_text_key(&mut self, g: &Gfx, vk: VIRTUAL_KEY, ctrl: bool, _shift: bool) -> (bool, Action) {
        let Some(t) = &mut self.text else { return (false, Action::None) };
        match vk {
            VK_ESCAPE => self.commit_text(),
            VK_RETURN if ctrl => self.commit_text(),
            _ if ctrl && vk == VK_C => {
                self.commit_text();
                return (true, self.export(g, true));
            }
            _ if ctrl && vk == VK_S => {
                self.commit_text();
                return (true, self.export(g, false));
            }
            _ if ctrl && vk == VK_Z => self.discard_text(),
            VK_LEFT => {
                if let Some(c) = t.text()[..t.caret].chars().next_back() {
                    t.caret -= c.len_utf8();
                }
            }
            VK_RIGHT => {
                if let Some(c) = t.text()[t.caret..].chars().next() {
                    t.caret += c.len_utf8();
                }
            }
            VK_HOME => t.caret = t.text()[..t.caret].rfind('\n').map(|i| i + 1).unwrap_or(0),
            VK_END => {
                let c = t.caret;
                t.caret = t.text()[c..].find('\n').map(|i| c + i).unwrap_or(t.text().len());
            }
            VK_DELETE => {
                let c = t.caret;
                if let Some(ch) = t.text()[c..].chars().next() {
                    t.text_mut().replace_range(c..c + ch.len_utf8(), "");
                }
            }
            _ => return (false, Action::None), // characters arrive via WM_CHAR
        }
        self.caret_on = true;
        self.invalidate();
        (true, Action::None)
    }

    fn on_char(&mut self, ch: u32) {
        let Some(t) = &mut self.text else { return };
        match ch {
            0x08 => {
                let c = t.caret;
                if let Some(prev) = t.text()[..c].chars().next_back() {
                    let start = c - prev.len_utf8();
                    t.text_mut().replace_range(start..c, "");
                    t.caret = start;
                }
            }
            0x0D => {
                if !key_down(VK_CONTROL) {
                    let c = t.caret;
                    t.text_mut().insert(c, '\n');
                    t.caret += 1;
                }
            }
            c if c >= 0x20 && c != 0x7F => {
                if let Some(chr) = char::from_u32(c) {
                    let pos = t.caret;
                    t.text_mut().insert(pos, chr);
                    t.caret += chr.len_utf8();
                }
            }
            _ => return,
        }
        self.caret_on = true;
        self.invalidate();
    }

    // ------------------------------------------------------------------ history

    fn push_annot(&mut self, a: Annot) {
        self.history.push(self.annots.clone());
        self.future.clear();
        self.annots.push(a);
        self.annot_version += 1;
    }

    fn undo(&mut self) {
        if let Some(prev) = self.history.pop() {
            self.future.push(std::mem::replace(&mut self.annots, prev));
            self.hover_annot = None;
            self.selected = None;
        }
        self.annot_version += 1;
    }

    fn redo(&mut self) {
        if let Some(next) = self.future.pop() {
            self.history.push(std::mem::replace(&mut self.annots, next));
            self.hover_annot = None;
            self.selected = None;
        }
        self.annot_version += 1;
    }

    fn ensure_mosaic(&mut self, g: &Gfx) {
        if self.mosaic.is_some() {
            return;
        }
        let Some(cap) = &self.cap else { return };
        let block = (11.0 * self.scale()).round().max(6.0) as u32;
        if let Ok(bitmap) = cap.mosaic(g, block) {
            self.mosaic = Some(Mosaic { bitmap, block: block as f32 });
        }
    }

    // ------------------------------------------------------------------ export

    /// Record mode, the Start / stop key pressed while picking: starts recording what is
    /// picked (an area being dragged counts as picked).
    pub fn record_now(&mut self) -> Action {
        if !self.record || !self.visible || self.closing.is_some() {
            return Action::None;
        }
        if let Drag::Select { start, moved: true } = self.drag {
            let r = self.drag_rect(start, self.mouse);
            if r.w() >= 2.0 && r.h() >= 2.0 {
                self.sel = Some(r);
            }
            self.release_mouse();
        }
        self.record_action()
    }

    /// Record mode: hands the area (or what the mode highlights) over to the recorder.
    fn record_action(&mut self) -> Action {
        let Some(cap) = &self.cap else { return Action::None };
        if self.sel.is_none() {
            self.sel = Some(self.snap.unwrap_or_else(|| cap.monitor_at(self.mouse).rect));
        }
        let Some(sel) = self.sel else { return Action::None };
        let sel = sel.round();
        let mon = cap.monitor_at(sel.center());
        let (ox, oy) = (cap.origin_x as f32, cap.origin_y as f32);
        self.drag = Drag::None;
        self.popover = false;
        Action::Record {
            region: sel.offset(ox, oy),
            monitor: mon.rect.offset(ox, oy),
            work: mon.work.offset(ox, oy),
            scale: mon.scale,
            fps: self.rec_fps,
        }
    }

    fn export(&mut self, g: &Gfx, copy: bool) -> Action {
        if self.record {
            return Action::None;
        }
        self.commit_text();
        if self.sel.is_none() {
            // No area yet: take whatever is under the cursor (window / monitor).
            if let Some(cap) = &self.cap {
                self.sel = Some(self.snap.unwrap_or_else(|| cap.monitor_at(self.mouse).rect));
            }
        }
        let Some(sel) = self.sel else { return Action::None };
        let anchor = self.toolbar(g).map(|t| t.rect).unwrap_or(Rect::new(sel.cx(), sel.y1, sel.cx(), sel.y1));
        let scale = self.scale();
        match self.render_export(g, sel.round()) {
            Ok((bgra, w, h)) => {
                let (ox, oy) = self.cap.as_ref().map(|c| (c.origin_x as f32, c.origin_y as f32)).unwrap_or_default();
                self.drag = Drag::None;
                self.popover = false;
                self.start_close();
                // Hand the image over right away; the fade-out runs while it encodes.
                Action::Export { bgra, w, h, copy, anchor: anchor.offset(ox, oy), scale }
            }
            Err(e) => {
                crate::app::report_error(&format!("Rendering the snip failed: {e}"));
                Action::None
            }
        }
    }

    fn render_export(&self, g: &Gfx, r: Rect) -> Result<(Vec<u8>, u32, u32)> {
        let shot = self.shot.as_ref().ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
        let (w, h) = (r.w().max(1.0) as u32, r.h().max(1.0) as u32);
        let px = g.render_offscreen(w, h, || unsafe {
            g.ctx.SetTransform(&Matrix3x2::translation(-r.x0, -r.y0));
            g.ctx.DrawBitmap(
                shot,
                Some(&r.d2d()),
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                Some(&r.d2d()),
                None,
            );
            g.push_clip(r);
            for a in &self.annots {
                a.draw(g, self.mosaic.as_ref());
            }
            g.pop_clip();
        })?;
        Ok((px, w, h))
    }

    /// Text mode: asks for the area's text (after it is drawn, resized or moved, or Text mode is
    /// switched on with an area). The words show once `text_ready` brings them.
    fn read_area(&mut self, g: &Gfx) -> Action {
        self.clear_reading();
        let (Some(sel), Some(cap), Some(shot)) = (self.sel, self.cap.as_ref(), self.shot.as_ref()) else {
            return Action::None;
        };
        let r = sel.round();
        let scale = cap.monitor_at(r.center()).scale;
        let (w, h) = (r.w().max(1.0) as u32, r.h().max(1.0) as u32);
        let bgra = match g.render_offscreen(w, h, || unsafe {
            g.ctx.SetTransform(&Matrix3x2::translation(-r.x0, -r.y0));
            g.ctx.DrawBitmap(shot, Some(&r.d2d()), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, Some(&r.d2d()), None);
        }) {
            Ok(px) => px,
            Err(e) => {
                crate::app::report_error(&format!("Reading the selected area failed: {e}"));
                return Action::None;
            }
        };
        self.read_seq += 1;
        self.reading = Reading::Busy { id: self.read_seq, area: r };
        self.invalidate();
        Action::Recognize { id: self.read_seq, bgra, w, h, scale }
    }

    /// The recognized words of the current area, once they are back.
    fn words(&self) -> Option<&ocr::Recognized> {
        match &self.reading {
            Reading::Ready { area, text } if self.ocr && self.sel.map(|s| s.round()) == Some(*area) => Some(text),
            _ => None,
        }
    }

    /// The word under `p` (its box grown a little).
    fn word_at(&self, p: Pt) -> Option<usize> {
        let s = self.scale();
        self.words()?.words.iter().position(|w| w.rect.inflate(3.0 * s).contains(p))
    }

    /// The word a drag over `p` reaches: on the nearest row, the nearest word along it (so
    /// dragging over the gaps between words and rows keeps selecting).
    fn nearest_word(&self, p: Pt) -> Option<usize> {
        let span = |p: f32, a: f32, b: f32| if p < a { a - p } else if p > b { p - b } else { 0.0 };
        let key = |w: &ocr::Word| span(p.y, w.rect.y0, w.rect.y1) * 1000.0 + span(p.x, w.rect.x0, w.rect.x1);
        self.words()?.words.iter().enumerate().min_by(|(_, a), (_, b)| key(a).total_cmp(&key(b))).map(|(i, _)| i)
    }

    fn select_all_words(&mut self) {
        if let Some(n) = self.words().map(|t| t.words.len()).filter(|n| *n > 0) {
            self.word_sel = Some((0, n - 1));
        }
    }

    /// Text mode: copies the selected words (all when none are) and closes.
    fn copy_text_action(&mut self, g: &Gfx) -> Action {
        let Some(text) = self.words().filter(|t| !t.words.is_empty()) else {
            return Action::None;
        };
        let (a, b) = self.word_sel.map(|(x, y)| (x.min(y), x.max(y))).unwrap_or((0, text.words.len() - 1));
        let (copied, rows) = (text.text(a, b), text.rows(a, b));
        let (Some(sel), Some(cap)) = (self.sel, self.cap.as_ref()) else { return Action::None };
        let (ox, oy) = (cap.origin_x as f32, cap.origin_y as f32);
        let scale = cap.monitor_at(sel.center()).scale;
        let anchor = self.toolbar(g).map(|t| t.rect).unwrap_or(Rect::new(sel.cx(), sel.y1, sel.cx(), sel.y1)).offset(ox, oy);
        self.drag = Drag::None;
        self.popover = false;
        self.start_close();
        Action::CopyText { text: copied, rows, anchor, scale }
    }

    /// Text mode: the copy button's label (one width fits them all, so the bar never shifts).
    fn copy_label(&self) -> &'static str {
        match &self.reading {
            Reading::Busy { .. } => "Reading…",
            Reading::Failed => "Can't read text",
            Reading::Ready { text, .. } if text.words.is_empty() => "No text found",
            _ if self.word_sel.is_some() => "Copy",
            _ => "Copy all",
        }
    }

    /// What the words layer shows, for change detection.
    fn reading_key(&self) -> (u64, u8, usize, Option<(usize, usize)>, Option<usize>) {
        let (state, n) = match &self.reading {
            Reading::None => (0, 0),
            Reading::Busy { .. } => (1, 0),
            Reading::Ready { text, .. } => (2, text.words.len()),
            Reading::Failed => (3, 0),
        };
        (self.read_seq, state, n, self.word_sel, self.hover_word)
    }

    /// Text mode: dims the area a little and lifts the text out of it, a phrase at a time (the
    /// words of a line up to a tab or a row break), so what can be selected stands out; selected
    /// words get the accent, joined across a line's spaces.
    fn draw_words(&self, g: &Gfx, shot: Option<&ID2D1Bitmap1>, text: &ocr::Recognized, area: Rect, s: f32) {
        let ws = &text.words;
        if ws.is_empty() {
            return;
        }
        g.fill_rect(area, Color::hexa(0, 0.32));
        let pad = (2.0 * s).round();
        // Phrases: (first, last) word.
        let mut phrases: Vec<(usize, usize)> = Vec::new();
        for (i, w) in ws.iter().enumerate() {
            match phrases.last_mut() {
                Some((_, last)) if matches!(w.sep, ocr::Sep::Space | ocr::Sep::None) && i > 0 => *last = i,
                _ => phrases.push((i, i)),
            }
        }
        let bounds = |(a, b): (usize, usize)| ws[a..=b].iter().fold(ws[a].rect, |r, w| r.union(&w.rect)).inflate(pad).round();
        if let Some(shot) = shot {
            for &ph in &phrases {
                let r = bounds(ph);
                unsafe {
                    g.ctx.DrawBitmap(shot, Some(&r.d2d()), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, Some(&r.d2d()), None);
                }
            }
        }
        // The selection: one fill per phrase it covers (overlapping fills would stripe).
        if let Some((a, b)) = self.word_sel.map(|(x, y)| (x.min(y), x.max(y))) {
            for &(p0, p1) in &phrases {
                let (lo, hi) = (p0.max(a), p1.min(b));
                if lo <= hi {
                    g.fill_rect(bounds((lo, hi)), ACCENT.alpha(0.4));
                }
            }
        }
        for &ph in &phrases {
            let hovered = self.hover_word.is_some_and(|h| h >= ph.0 && h <= ph.1);
            g.stroke_rrect(bounds(ph).inflate(0.5), 3.0 * s, 1.0, Color::hexa(0xFFFFFF, if hovered { 0.95 } else { 0.5 }));
        }
    }

    /// Extracts the un-annotated selection pixels + translated live annotations for the image editor.
    fn edit_action(&mut self, g: &Gfx) -> Action {
        if self.record || !self.cfg_image_editor {
            return Action::None;
        }
        self.commit_text();
        if self.sel.is_none() {
            if let Some(cap) = &self.cap {
                self.sel = Some(self.snap.unwrap_or_else(|| cap.monitor_at(self.mouse).rect));
            }
        }
        let Some(sel) = self.sel else { return Action::None };
        let Some(cap) = &self.cap else { return Action::None };
        let r = sel.round();
        let Some(shot) = self.shot.as_ref() else { return Action::None };
        let (w, h) = (r.w().max(1.0) as u32, r.h().max(1.0) as u32);
        let bgra = match g.render_offscreen(w, h, || unsafe {
            g.ctx.SetTransform(&Matrix3x2::translation(-r.x0, -r.y0));
            g.ctx.DrawBitmap(
                shot,
                Some(&r.d2d()),
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                Some(&r.d2d()),
                None,
            );
        }) {
            Ok(px) => px,
            Err(e) => {
                crate::app::report_error(&format!("Opening the image editor failed: {e}"));
                return Action::None;
            }
        };
        let mut annots = self.annots.clone();
        let shift = Pt::new(-r.x0, -r.y0);
        for a in &mut annots {
            a.translate(shift);
        }
        let mon = cap.monitor_at(r.center());
        let (ox, oy) = (cap.origin_x as f32, cap.origin_y as f32);
        self.drag = Drag::None;
        self.popover = false;
        Action::Edit {
            bgra,
            w,
            h,
            annots,
            work: mon.work.offset(ox, oy),
        }
    }

    // ------------------------------------------------------------------ rendering

    /// Something is animating by time (not by input): keep painting.
    fn animating(&self) -> bool {
        let t = secs(self.opened_at);
        t < DIM_IN
            || self.toolbar_at.is_some_and(|a| secs(a) < TOOLBAR_IN)
            || self.closing.is_some()
            || self.size_flash.is_some_and(|a| secs(a) < 0.7)
    }

    fn loupe_visible(&self) -> bool {
        self.cfg_magnifier
            && !self.record
            && self.shot.is_some()
            && self.closing.is_none()
            && match self.drag {
                Drag::Select { .. } | Drag::Resize { .. } => true,
                Drag::None => self.sel.is_none() && !self.over_bar(self.mouse),
                _ => false,
            }
    }

    /// Tooltip label and key for a button; the rebindable keys come from `keys`.
    fn tooltip(&self, b: Btn) -> (&'static str, String) {
        let (label, key) = tooltip_fixed(b);
        let bound = match b {
            Btn::Mode(_) => self.keys.mode_next,
            Btn::Snip | Btn::Record => self.keys.snip_record,
            Btn::TextMode | Btn::CopyText => self.keys.copy_text,
            Btn::Edit => self.keys.edit,
            Btn::Tool(t) => self.keys.tool(t),
            _ => return (label, key.to_string()),
        };
        (label, bound.map(|k| k.text()).unwrap_or_default())
    }

    fn tooltip_on(&self) -> bool {
        self.hover.is_some() && self.pressed.is_none() && secs(self.hover_since) > TOOLTIP_DELAY
    }

    /// The scene as (bounds in overlay coordinates, content hash). A screen is redrawn when
    /// the hashes of the elements that touch it change.
    fn elements(&self, g: &Gfx) -> Vec<(Rect, u64)> {
        let s = self.scale();
        let b = self.bounds();
        let mut v = Vec::new();
        let dim_q = (self.dim_alpha() * 1000.0) as i32;
        let close_q = self.closing.map(|c| (secs(c) / CLOSE_FADE * 100.0).min(100.0) as i32);
        v.push((b, hash((0u8, dim_q, close_q, self.record))));
        let editing = matches!(self.drag, Drag::None | Drag::Button(_) | Drag::Resize { .. } | Drag::Move { .. });
        if let Some(r) = self.active_rect().or(self.snap) {
            let handles = self.sel.is_some() && editing && self.closing.is_none();
            let highlight = self.sel.is_none() && self.snap.is_some();
            v.push((r.inflate(12.0 * s), hash((1u8, rk(r), handles, highlight))));
        }
        if let Some(r) = self.active_rect() {
            if self.closing.is_none() {
                let label = self.size_label_rect(g, r, s);
                v.push((label.inflate(2.0), hash((2u8, rk(label)))));
            }
            let current = self.current.as_ref().map(|a| a.summary());
            let text = self.text.as_ref().map(|t| (t.text().to_string(), t.caret, self.caret_on, t.annot.summary()));
            v.push((r, hash((3u8, self.annot_version, current, text, self.selected, self.reading_key()))));
        }
        if self.loupe_visible() {
            if let Some(lr) = self.loupe_bounds() {
                let m = (self.mouse.x.floor() as i32, self.mouse.y.floor() as i32);
                v.push((lr, hash((4u8, m, self.loupe_rgb))));
            }
        }
        if self.closing.is_none() {
            if let Some(tb) = self.toolbar(g) {
                let mut area = tb.rect.inflate(16.0 * s);
                if let Some((pr, _)) = self.popover(&tb) {
                    area = area.union(&pr.inflate(16.0 * s));
                }
                // Tooltips sit just above or below the toolbar.
                area = area.union(&tb.rect.inflate(48.0 * s));
                let anim = self.toolbar_at.map(|a| (secs(a) / TOOLBAR_IN * 50.0).min(50.0) as i32);
                let state = (self.hover, self.pressed, self.tool, self.color, self.size, self.popover, self.rec_fps);
                let undo = (self.history.is_empty(), self.future.is_empty());
                v.push((area, hash((5u8, rk(tb.rect), state, undo, self.tooltip_on(), anim, self.reading_key()))));
            }
            if let Some(bar) = self.mode_bar(g) {
                let area = bar.rect.inflate(16.0 * self.bar_scale).union(&bar.rect.inflate(48.0 * self.bar_scale));
                v.push((area, hash((6u8, rk(bar.rect), self.mode, self.record, self.ocr, self.hover, self.pressed, self.tooltip_on()))));
            }
            if let Some(t) = self.size_flash {
                let a = ((1.0 - (secs(t) / 0.7).clamp(0.0, 1.0)) * 100.0) as i32;
                if a > 0 && self.sel.is_some() {
                    let r = Rect::xywh(self.mouse.x - 60.0 * s, self.mouse.y - 80.0 * s, 120.0 * s, 140.0 * s);
                    v.push((r, hash((7u8, a, rk(r), self.tool, self.size, self.color))));
                }
            }
        }
        v
    }

    fn dim_alpha(&self) -> f32 {
        self.cfg_dim * ease_out_cubic(secs(self.opened_at) / DIM_IN)
    }

    /// Redraws and presents every screen whose content changed.
    fn paint(&mut self, g: &Gfx) -> Action {
        if let Some(c) = self.closing {
            if secs(c) >= CLOSE_FADE {
                self.hide(g);
                return Action::Closed;
            }
        }
        if let Some(p) = &mut self.probe {
            if let Some(rgb) = p.poll(false) {
                self.loupe_rgb = rgb;
            }
        }
        let frames = self.paint_screens(g);
        let waiting = self.probe.as_ref().is_some_and(|p| p.pending());
        if self.animating() || waiting {
            if frames.is_empty() {
                // Nothing was presented, so nothing paces us to the display: use a timer.
                if let Some(h) = self.timer_hwnd() {
                    unsafe {
                        SetTimer(Some(h), TIMER_FRAME, 8, None);
                    }
                }
            } else {
                self.invalidate();
            }
        }
        Action::None
    }

    /// Returns (screen, draw ms, present ms) for each screen presented.
    fn paint_screens(&mut self, g: &Gfx) -> Vec<(usize, f64, f64)> {
        let elems = self.elements(g);
        let mut out = Vec::new();
        for i in 0..self.screens.len() {
            let rect = self.screens[i].rect;
            let key: Vec<u64> = elems.iter().filter(|(r, _)| r.intersect(&rect).is_some()).map(|(_, h)| *h).collect();
            if self.screens[i].key.as_ref() == Some(&key) {
                continue;
            }
            let Some(mut sf) = self.screens[i].surface.take() else { continue };
            let t0 = Instant::now();
            if sf.begin(g).is_ok() {
                let base = Matrix3x2::translation(-rect.x0, -rect.y0);
                g.set_transform(base);
                self.base.set(base);
                self.draw_frame(g, rect);
                self.base.set(Matrix3x2::identity());
                let t1 = Instant::now();
                match sf.end(g) {
                    Ok(()) => {
                        self.screens[i].key = Some(key);
                        out.push((i, (t1 - t0).as_secs_f64() * 1000.0, t1.elapsed().as_secs_f64() * 1000.0));
                    }
                    Err(e) => crate::app::report_error(&format!("Drawing failed: {e}")),
                }
            }
            self.screens[i].surface = Some(sf);
        }
        out
    }

    /// Draws the part of the overlay inside `view` (overlay coordinates). The caller sets the
    /// transform that maps `view` onto the target.
    fn draw_frame(&self, g: &Gfx, view: Rect) {
        if self.cap.is_none() {
            return;
        }
        let shot = self.shot.as_ref();
        let bounds = self.bounds();
        let s = self.scale();
        let close_t = self.closing.map(|c| (secs(c) / CLOSE_FADE).clamp(0.0, 1.0));
        g.clear(Color::hexa(0, 0.0));
        if let Some(t) = close_t {
            g.push_opacity(1.0 - ease_out_cubic(t));
        }
        // Record mode has no frozen image: the live screen shows through the cleared surface.
        if let (Some(shot), Some(v)) = (shot, view.intersect(&bounds)) {
            unsafe {
                g.ctx.DrawBitmap(shot, Some(&v.d2d()), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, Some(&v.d2d()), None);
            }
        }
        let dim = Color::hexa(0x000000, self.dim_alpha());
        let active = self.active_rect().or(self.snap);
        let fill = |r: Rect| {
            if let Some(r) = r.intersect(&view) {
                g.fill_rect(r, dim);
            }
        };
        match active {
            Some(r) => {
                fill(Rect::new(bounds.x0, bounds.y0, bounds.x1, r.y0));
                fill(Rect::new(bounds.x0, r.y1, bounds.x1, bounds.y1));
                fill(Rect::new(bounds.x0, r.y0, r.x0, r.y1));
                fill(Rect::new(r.x1, r.y0, bounds.x1, r.y1));
            }
            None => fill(bounds),
        }

        // Hovered window / monitor (Window and Screen modes) before anything is selected.
        if self.sel.is_none() && matches!(self.drag, Drag::None | Drag::Select { moved: false, .. }) {
            if let Some(r) = self.snap {
                g.stroke_rect(r.inflate(-1.0), 2.0, ACCENT);
            }
        }

        if let Some(r) = self.active_rect() {
            g.push_clip(r);
            for a in &self.annots {
                a.draw(g, self.mosaic.as_ref());
            }
            if let Some(a) = &self.current {
                a.draw(g, self.mosaic.as_ref());
            }
            if let Some(t) = &self.text {
                self.draw_text_edit(g, t, s);
            }
            // Outline on an annotation that can be dragged (hovered, or being dragged); the
            // selected one shows its frame and grips instead.
            let outline = match &self.drag {
                Drag::MoveAnnot { index: Some(i), .. } => Some(*i),
                Drag::None if self.text.is_none() && matches!(self.tool, Tool::Text | Tool::Select) => self.hover_annot,
                _ => None,
            };
            if let Some(a) = outline.filter(|i| Some(*i) != self.selected).and_then(|i| self.annots.get(i)) {
                g.stroke_rect_dashed(a.bounds(g).inflate(4.0 * s), 1.0, Color::hexa(0xFFFFFF, 0.6));
            }
            if let Some(a) = self.selected.filter(|_| self.text.is_none()).and_then(|i| self.annots.get(i)) {
                self.draw_selected(g, a, s);
            }
            if let Some(text) = self.words().filter(|_| !matches!(self.drag, Drag::Select { moved: true, .. })) {
                self.draw_words(g, shot, text, r, s);
            }
            g.pop_clip();

            // Crisp 1px border just outside the area, with a dark halo for contrast.
            g.stroke_rect(r.inflate(1.5), 1.0, Color::hexa(0, 0.35));
            g.stroke_rect(r.inflate(0.5), 1.0, Color::hexa(0xFFFFFF, 0.95));

            if self.closing.is_none() {
                let editing = matches!(self.drag, Drag::None | Drag::Button(_) | Drag::Resize { .. } | Drag::Move { .. });
                if self.sel.is_some() && editing {
                    self.draw_handles(g, r, s);
                }
                self.draw_size_label(g, r, s);
            }
        }

        if self.closing.is_none() {
            if let Some(tb) = self.toolbar(g) {
                self.draw_toolbar(g, &tb, s);
            }
            if let Some(bar) = self.mode_bar(g) {
                self.draw_mode_bar(g, &bar);
            }
            if let (true, Some(shot)) = (self.loupe_visible(), shot) {
                self.draw_loupe(g, shot, s);
            }
            if let Some(t) = self.size_flash {
                let a = 1.0 - (secs(t) / 0.7).clamp(0.0, 1.0);
                if a > 0.0 && self.sel.is_some() {
                    self.draw_size_preview(g, a);
                }
            }
        }
        if close_t.is_some() {
            g.pop_layer();
        }
    }

    /// The selected annotation: its frame (the box of a rectangle, ellipse or pixelated area,
    /// the bounds of a stroke, text or step number; none for a line) and its grips.
    fn draw_selected(&self, g: &Gfx, a: &Annot, s: f32) {
        let frame = match &a.shape {
            Shape::Line(..) | Shape::Arrow(..) => None,
            Shape::Rect(p, q) | Shape::Ellipse(p, q) | Shape::Pixelate(p, q) => Some(Rect::from_pts(*p, *q)),
            _ => Some(a.bounds(g).inflate(4.0 * s)),
        };
        if let Some(r) = frame {
            g.stroke_rect(r.inflate(0.5), 1.0, Color::hexa(0, 0.35));
            g.stroke_rect_dashed(r, 1.0, ACCENT);
        }
        let k = (4.0 * s).round();
        for (_, q) in grips(a) {
            let sq = Rect::new(q.x - k, q.y - k, q.x + k, q.y + k);
            g.fill_rect(sq.inflate(1.0), Color::hexa(0, 0.35));
            g.fill_rect(sq, ACCENT);
            g.fill_rect(sq.inflate(-1.5 * s), Color::hex(0xFFFFFF));
        }
    }

    fn draw_text_edit(&self, g: &Gfx, t: &TextEdit, s: f32) {
        t.annot.draw(g, None);
        let Shape::Text { pos, size, .. } = &t.annot.shape else { return };
        let b = t.annot.bounds(g).inflate(4.0 * s);
        g.stroke_rect_dashed(b, 1.0, Color::hexa(0xFFFFFF, 0.7));
        if self.caret_on {
            if let Some(l) = t.annot.text_layout(g) {
                let idx = t.text()[..t.caret].encode_utf16().count() as u32;
                let (mut x, mut y) = (0.0f32, 0.0f32);
                let mut m = windows::Win32::Graphics::DirectWrite::DWRITE_HIT_TEST_METRICS::default();
                unsafe {
                    let _ = l.HitTestTextPosition(idx, false, &mut x, &mut y, &mut m);
                }
                let h = if m.height > 0.0 { m.height } else { *size * 1.3 };
                let cx = (pos.x + x).round() + 0.5;
                g.line(Pt::new(cx, pos.y + y), Pt::new(cx, pos.y + y + h), (1.5 * s).max(1.0), t.annot.color);
            }
        }
    }

    fn draw_handles(&self, g: &Gfx, r: Rect, s: f32) {
        let rad = 4.5 * s;
        let pts = [
            Pt::new(r.x0, r.y0),
            Pt::new(r.cx(), r.y0),
            Pt::new(r.x1, r.y0),
            Pt::new(r.x1, r.cy()),
            Pt::new(r.x1, r.y1),
            Pt::new(r.cx(), r.y1),
            Pt::new(r.x0, r.y1),
            Pt::new(r.x0, r.cy()),
        ];
        let small = r.w() < 40.0 * s || r.h() < 40.0 * s;
        for (i, p) in pts.iter().enumerate() {
            if small && i % 2 == 1 {
                continue;
            }
            g.fill_circle(*p, rad + 1.0, Color::hexa(0, 0.35));
            g.fill_circle(*p, rad, Color::hex(0xFFFFFF));
        }
    }

    fn size_label_text(r: Rect) -> String {
        format!("{} × {}", r.w() as i32, r.h() as i32)
    }

    /// The "W × H" pill above the selection (inside it when there's no room).
    fn size_label_rect(&self, g: &Gfx, r: Rect, s: f32) -> Rect {
        let fs = 12.0 * s;
        let (tw, th) = g.measure(&Self::size_label_text(r), fs, W_SEMIBOLD);
        let pw = (tw + 16.0 * s).round();
        let ph = (th + 8.0 * s).round();
        let mut x = r.x0;
        let mut y = r.y0 - ph - 6.0 * s;
        let mon = self.cap.as_ref().map(|c| c.monitor_at(r.center()).rect).unwrap_or(self.bounds());
        if y < mon.y0 {
            x = r.x0 + 6.0 * s;
            y = r.y0 + 6.0 * s;
        }
        Rect::xywh(x.round(), y.round(), pw, ph).clamp_into(&mon)
    }

    fn draw_size_label(&self, g: &Gfx, r: Rect, s: f32) {
        let pr = self.size_label_rect(g, r, s);
        g.fill_rrect(pr, pr.h() * 0.5, Color::hexa(0x16161A, 0.88));
        g.text(&Self::size_label_text(r), pr, 12.0 * s, W_SEMIBOLD, theme::TEXT, Align::Center);
    }

    fn draw_mode_bar(&self, g: &Gfx, bar: &ModeBar) {
        let s = self.bar_scale;
        g.panel(bar.rect, 11.0 * s, s);
        for x in &bar.seps {
            g.line(Pt::new(*x, bar.rect.y0 + 12.0 * s), Pt::new(*x, bar.rect.y1 - 12.0 * s), 1.0, theme::SEPARATOR);
        }
        let brad = 7.0 * s;
        // Snip / text / record: a segmented control, so it reads as "what" next to the modes'
        // "how".
        g.fill_rrect(bar.kind, brad, theme::HOVER);
        for (b, r) in &bar.items {
            let hovered = self.hover == Some(*b);
            let pressed = self.pressed == Some(*b) && hovered;
            if matches!(b, Btn::Snip | Btn::TextMode | Btn::Record) {
                let on = match b {
                    Btn::Record => self.record,
                    Btn::TextMode => self.ocr,
                    _ => !self.record && !self.ocr,
                };
                let rad = brad - 2.0 * s;
                if on {
                    g.fill_rrect(*r, rad, Color::hexa(0xFFFFFF, 0.16));
                } else if pressed {
                    g.fill_rrect(*r, rad, theme::HOVER);
                } else if hovered {
                    g.fill_rrect(*r, rad, Color::hexa(0xFFFFFF, 0.05));
                }
                let fg = if on || hovered { theme::TEXT } else { theme::TEXT_DIM };
                if *b == Btn::Snip {
                    g.icon(Icon::Camera, r.center(), 18.0 * s, fg);
                } else if *b == Btn::TextMode {
                    g.icon(Icon::TextScan, r.center(), 18.0 * s, fg);
                } else {
                    g.icon(Icon::Video, r.center(), 18.0 * s, fg);
                    if on {
                        g.fill_circle(Pt::new(r.center().x - 2.25 * s, r.center().y), 1.75 * s, theme::ERROR);
                    }
                }
                continue;
            }
            let active = matches!(b, Btn::Mode(m) if *m == self.mode);
            if active {
                g.fill_rrect(*r, brad, ACCENT);
            } else if pressed {
                g.fill_rrect(*r, brad, theme::PRESSED);
            } else if hovered {
                g.fill_rrect(*r, brad, theme::HOVER);
            }
            let fg = if active { Color::hex(0xFFFFFF) } else { theme::TEXT };
            match b {
                Btn::Mode(m) => {
                    g.icon(m.icon(), Pt::new(r.x0 + 12.0 * s + 9.0 * s, r.cy()), 18.0 * s, fg);
                    let tr = Rect::new(r.x0 + 12.0 * s + 18.0 * s + 8.0 * s, r.y0, r.x1, r.y1);
                    g.text(m.label(), tr, 13.0 * s, W_SEMIBOLD, fg, Align::Left);
                }
                Btn::Close => g.icon(Icon::Close, r.center(), 19.0 * s, fg),
                _ => {}
            }
        }
        if let (Some(b), true) = (self.hover, self.tooltip_on()) {
            if let Some((_, r)) = bar.items.iter().find(|(x, _)| *x == b) {
                let (label, key) = self.tooltip(b);
                self.draw_tooltip(g, bar.rect, true, *r, label, &key, s);
            }
        }
    }

    fn draw_toolbar(&self, g: &Gfx, tb: &Toolbar, s: f32) {
        let t = self.toolbar_at.map(|a| ease_out_cubic(secs(a) / TOOLBAR_IN)).unwrap_or(1.0);
        let slide = (1.0 - t) * 8.0 * s * if tb.below { -1.0 } else { 1.0 };
        let animating = t < 1.0;
        if animating {
            g.push_opacity(t);
            g.set_transform(Matrix3x2::translation(0.0, slide) * self.base.get());
        }
        let rad = 11.0 * s;
        g.panel(tb.rect, rad, s);
        for x in &tb.seps {
            g.line(
                Pt::new(*x, tb.rect.y0 + 12.0 * s),
                Pt::new(*x, tb.rect.y1 - 12.0 * s),
                1.0,
                theme::SEPARATOR,
            );
        }
        let icon = 19.0 * s;
        let brad = 7.0 * s;
        for (b, r) in &tb.items {
            let hovered = self.hover == Some(*b);
            let pressed = self.pressed == Some(*b) && hovered;
            let disabled = match b {
                Btn::Undo => self.history.is_empty(),
                Btn::Redo => self.future.is_empty(),
                _ => false,
            };
            let active = matches!(b, Btn::Tool(t) if *t == self.tool) || (*b == Btn::Style && self.popover);
            if matches!(b, Btn::Copy | Btn::RecStart) {
                let bg = if pressed {
                    ACCENT.alpha(0.85)
                } else if hovered {
                    theme::ACCENT_HOVER
                } else {
                    ACCENT
                };
                g.fill_rrect(*r, brad, bg);
                let ic = Pt::new(r.x0 + 17.0 * s, r.cy());
                let label = if *b == Btn::Copy {
                    g.icon(Icon::Copy, ic, 17.0 * s, Color::hex(0xFFFFFF));
                    "Copy"
                } else {
                    g.fill_circle(ic, 6.25 * s, Color::hex(0xFFFFFF));
                    g.fill_circle(ic, 4.75 * s, theme::ERROR);
                    "Record"
                };
                g.text(label, Rect::new(r.x0 + 30.0 * s, r.y0, r.x1, r.y1), 13.0 * s, W_SEMIBOLD, Color::hex(0xFFFFFF), Align::Left);
                continue;
            }
            if *b == Btn::TextCopy {
                let ready = self.words().is_some_and(|t| !t.words.is_empty());
                let bg = if !ready {
                    theme::HOVER
                } else if pressed {
                    ACCENT.alpha(0.85)
                } else if hovered {
                    theme::ACCENT_HOVER
                } else {
                    ACCENT
                };
                g.fill_rrect(*r, brad, bg);
                let fg = if ready { Color::hex(0xFFFFFF) } else { theme::TEXT_DIM };
                g.icon(Icon::Copy, Pt::new(r.x0 + 17.0 * s, r.cy()), 17.0 * s, fg);
                g.text(self.copy_label(), Rect::new(r.x0 + 30.0 * s, r.y0, r.x1, r.y1), 13.0 * s, W_SEMIBOLD, fg, Align::Left);
                continue;
            }
            if *b == Btn::TextAll {
                let ready = self.words().is_some_and(|t| !t.words.is_empty());
                if ready && pressed {
                    g.fill_rrect(*r, brad, theme::PRESSED);
                } else if ready && hovered {
                    g.fill_rrect(*r, brad, theme::HOVER);
                }
                let fg = if ready { theme::TEXT } else { theme::TEXT.alpha(0.3) };
                g.text("Select all", *r, 13.0 * s, W_SEMIBOLD, fg, Align::Center);
                continue;
            }
            if *b == Btn::Fps {
                if self.popover || pressed {
                    g.fill_rrect(*r, brad, theme::PRESSED);
                } else if hovered {
                    g.fill_rrect(*r, brad, theme::HOVER);
                }
                let tr = Rect::new(r.x0 + 11.0 * s, r.y0, r.x1, r.y1);
                g.text(fps_label(self.rec_fps), tr, 13.0 * s, W_SEMIBOLD, theme::TEXT, Align::Left);
                g.icon(Icon::Chevron, Pt::new(r.x1 - 6.0 * s - 8.0 * s, r.cy()), 16.0 * s, theme::TEXT_DIM);
                continue;
            }
            if active {
                g.fill_rrect(*r, brad, if *b == Btn::Style { theme::PRESSED } else { ACCENT });
            } else if pressed && !disabled {
                g.fill_rrect(*r, brad, theme::PRESSED);
            } else if hovered && !disabled {
                g.fill_rrect(*r, brad, theme::HOVER);
            }
            let fg = if disabled {
                theme::TEXT.alpha(0.3)
            } else if active {
                Color::hex(0xFFFFFF)
            } else {
                theme::TEXT
            };
            let c = r.center();
            match b {
                Btn::Tool(t) => g.icon(t.icon(), c, icon, fg),
                Btn::Style => {
                    let col = self.color();
                    g.stroke_circle(c, 9.5 * s, 1.5 * s, Color::hexa(0xFFFFFF, 0.28));
                    let dot = [3.5, 5.0, 7.0][self.size] * s;
                    g.fill_circle(c, dot, col);
                    if col.luma() < 0.15 {
                        g.stroke_circle(c, dot, 1.0, Color::hexa(0xFFFFFF, 0.5));
                    }
                }
                Btn::Undo => g.icon(Icon::Undo, c, icon, fg),
                Btn::Redo => g.icon(Icon::Redo, c, icon, fg),
                Btn::CopyText => g.icon(Icon::TextScan, c, icon, fg),
                Btn::Edit => g.icon(Icon::Edit, c, icon, fg),
                Btn::Save => g.icon(Icon::Save, c, icon, fg),
                Btn::Close => g.icon(Icon::Close, c, icon, fg),
                _ => {}
            }
        }

        if let Some((pr, items)) = self.popover(tb) {
            g.panel(pr, 12.0 * s, s);
            for (b, r) in &items {
                let hovered = self.hover == Some(*b);
                match b {
                    Btn::Swatch(i) => {
                        let c = r.center();
                        let rad = r.w() * 0.5 - 3.0 * s;
                        if *i == self.color {
                            g.stroke_circle(c, rad + 2.5 * s, 2.0 * s, Color::hex(0xFFFFFF));
                        } else if hovered {
                            g.stroke_circle(c, rad + 2.5 * s, 2.0 * s, Color::hexa(0xFFFFFF, 0.35));
                        }
                        g.fill_circle(c, rad, theme::palette(*i));
                        if theme::palette(*i).luma() < 0.15 {
                            g.stroke_circle(c, rad, 1.0, Color::hexa(0xFFFFFF, 0.35));
                        }
                    }
                    Btn::Size(i) => {
                        if *i == self.size {
                            g.fill_rrect(*r, 7.0 * s, ACCENT);
                        } else if hovered {
                            g.fill_rrect(*r, 7.0 * s, theme::HOVER);
                        }
                        let w = [2.0, 4.0, 7.0][*i] * s;
                        let cy = r.cy();
                        g.line(Pt::new(r.x0 + 12.0 * s, cy), Pt::new(r.x1 - 12.0 * s, cy), w, theme::TEXT);
                    }
                    Btn::FpsOpt(f) => {
                        let on = *f == self.rec_fps;
                        if on {
                            g.fill_rrect(*r, 7.0 * s, ACCENT);
                        } else if hovered {
                            g.fill_rrect(*r, 7.0 * s, theme::HOVER);
                        }
                        let fg = if on { Color::hex(0xFFFFFF) } else { theme::TEXT };
                        g.text(fps_label(*f), *r, 13.0 * s, W_SEMIBOLD, fg, Align::Center);
                    }
                    _ => {}
                }
            }
        }

        // Tooltip after a short hover.
        if let (Some(b), true) = (self.hover, self.tooltip_on()) {
            if let Some((_, r)) = tb.items.iter().find(|(x, _)| *x == b) {
                let (label, key) = self.tooltip(b);
                self.draw_tooltip(g, tb.rect, tb.below && !self.popover, *r, label, &key, s);
            }
        }
        if animating {
            g.set_transform(self.base.get());
            g.pop_layer();
        }
    }

    /// Tooltip for a button of a bar (`bar`), placed below it or above it.
    #[allow(clippy::too_many_arguments)]
    fn draw_tooltip(&self, g: &Gfx, bar: Rect, below: bool, anchor: Rect, label: &str, key: &str, s: f32) {
        let fs = 12.0 * s;
        let (lw, lh) = g.measure(label, fs, W_MEDIUM);
        let (kw, _) = if key.is_empty() { (0.0, 0.0) } else { g.measure(key, fs, W_MEDIUM) };
        let pad = 9.0 * s;
        let w = (lw + if key.is_empty() { 0.0 } else { kw + 10.0 * s } + pad * 2.0).round();
        let h = (lh + 10.0 * s).round();
        let gap = 8.0 * s;
        let y = if below { bar.y1 + gap } else { bar.y0 - gap - h };
        let mon = self.cap.as_ref().map(|c| c.monitor_at(anchor.center()).rect).unwrap_or(self.bounds());
        let r = Rect::xywh((anchor.cx() - w * 0.5).round(), y.round(), w, h).clamp_into(&mon);
        g.shadow(r, 6.0 * s, 8.0 * s, 0.25, 2.0 * s);
        g.fill_rrect(r, 6.0 * s, Color::hexa(0x2A2A30, 0.98));
        g.text(label, Rect::new(r.x0 + pad, r.y0, r.x1, r.y1), fs, W_MEDIUM, theme::TEXT, Align::Left);
        if !key.is_empty() {
            g.text(key, Rect::new(r.x0, r.y0, r.x1 - pad, r.y1), fs, W_MEDIUM, theme::TEXT_DIM, Align::Right);
        }
    }

    /// Magnifier square (cells, cell size, rect) next to the cursor.
    fn loupe_layout(&self) -> Option<(i32, f32, Rect)> {
        let cap = self.cap.as_ref()?;
        let s = self.scale();
        let cells = 15i32;
        let cell = (8.0 * s).round().max(6.0);
        let size = cells as f32 * cell;
        let mon = cap.monitor_at(self.mouse).rect;
        let off = 22.0 * s;
        let info_h = (24.0 * s).round();
        let total_h = size + 6.0 * s + info_h;
        let mut x = self.mouse.x + off;
        let mut y = self.mouse.y + off;
        if x + size + 60.0 * s > mon.x1 {
            x = self.mouse.x - off - size;
        }
        if y + total_h > mon.y1 {
            y = self.mouse.y - off - total_h;
        }
        Some((cells, cell, Rect::xywh(x.round(), y.round(), size, size)))
    }

    /// Everything the magnifier draws (square, info pill, shadows).
    fn loupe_bounds(&self) -> Option<Rect> {
        let (_, _, lr) = self.loupe_layout()?;
        let s = self.scale();
        let info = Rect::xywh(lr.x0, lr.y1, (260.0 * s).max(lr.w()), 36.0 * s);
        Some(lr.union(&info).inflate(18.0 * s))
    }

    fn draw_loupe(&self, g: &Gfx, shot: &ID2D1Bitmap1, s: f32) {
        let Some(cap) = &self.cap else { return };
        let Some((cells, cell, lr)) = self.loupe_layout() else { return };
        let size = lr.w();
        let mx = self.mouse.x.floor() as i32;
        let my = self.mouse.y.floor() as i32;
        let info_h = (24.0 * s).round();
        g.shadow(lr, 8.0 * s, 12.0 * s, 0.35, 3.0 * s);
        g.fill_rect(lr, Color::hex(0x101012));

        // Source window, clipped to the capture, mapped cell-exact into the loupe.
        let half = cells / 2;
        let src = Rect::new((mx - half) as f32, (my - half) as f32, (mx + half + 1) as f32, (my + half + 1) as f32);
        if let Some(clip) = src.intersect(&self.bounds()) {
            let dst = Rect::new(
                lr.x0 + (clip.x0 - src.x0) * cell,
                lr.y0 + (clip.y0 - src.y0) * cell,
                lr.x0 + (clip.x1 - src.x0) * cell,
                lr.y0 + (clip.y1 - src.y0) * cell,
            );
            unsafe {
                g.ctx.DrawBitmap(
                    shot,
                    Some(&dst.d2d()),
                    1.0,
                    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    Some(&clip.d2d()),
                    None,
                );
            }
        }
        let grid = Color::hexa(0xFFFFFF, 0.07);
        for i in 1..cells {
            let o = (i as f32 * cell).round() + 0.5;
            g.fill_rect(Rect::new(lr.x0 + o - 0.5, lr.y0, lr.x0 + o + 0.5, lr.y1), grid);
            g.fill_rect(Rect::new(lr.x0, lr.y0 + o - 0.5, lr.x1, lr.y0 + o + 0.5), grid);
        }
        let c0 = Rect::xywh(lr.x0 + half as f32 * cell, lr.y0 + half as f32 * cell, cell, cell);
        g.stroke_rect(c0.inflate(0.5), 1.0, Color::hexa(0, 0.8));
        g.stroke_rect(c0.inflate(-0.5), 1.0, Color::hex(0xFFFFFF));
        g.stroke_rect(lr.inflate(-0.5), 1.0, Color::hexa(0xFFFFFF, 0.25));

        // Info pill: absolute coordinates + color under the cursor.
        let (r, gg, b) = self.loupe_rgb;
        let info = format!(
            "{}, {}   #{:02X}{:02X}{:02X}",
            mx + cap.origin_x,
            my + cap.origin_y,
            r,
            gg,
            b
        );
        let fs = 11.0 * s;
        let tw = g.measure(&info, fs, W_MEDIUM).0;
        let iw = (tw + 31.0 * s).max(size).round();
        let ir = Rect::xywh(lr.x0, lr.y1 + 6.0 * s, iw, info_h);
        g.shadow(ir, 6.0 * s, 8.0 * s, 0.25, 2.0 * s);
        g.fill_rrect(ir, 6.0 * s, Color::hexa(0x16161A, 0.94));
        let sw = Rect::xywh(ir.x0 + 7.0 * s, ir.cy() - 5.0 * s, 10.0 * s, 10.0 * s);
        g.fill_rrect(sw, 2.5 * s, Color::hex(((r as u32) << 16) | ((gg as u32) << 8) | b as u32));
        g.stroke_rrect(sw, 2.5 * s, 1.0, Color::hexa(0xFFFFFF, 0.3));
        g.text(&info, Rect::new(sw.x1 + 7.0 * s, ir.y0, ir.x1, ir.y1), fs, W_MEDIUM, theme::TEXT, Align::Left);
    }

    fn draw_size_preview(&self, g: &Gfx, alpha: f32) {
        let p = self.mouse;
        let c = self.color().alpha(alpha);
        let s = self.scale();
        match self.tool {
            Tool::Text => {
                let fs = theme::TEXT_SIZES[self.size] * s;
                let l = g.layout("Aa", fs, W_SEMIBOLD, true);
                let (w, h) = layout_size(&l);
                g.draw_layout(&l, Pt::new(p.x - w * 0.5, p.y - h - 14.0 * s), c);
            }
            Tool::Counter => {
                let r = theme::COUNTER_R[self.size] * s;
                g.stroke_circle(p, r, 1.5, c);
            }
            _ => {
                let w = if self.tool == Tool::Highlighter {
                    (self.stroke_width() * 3.6).max(12.0 * s)
                } else {
                    self.stroke_width()
                };
                g.stroke_circle(p, (w * 0.5).max(1.0) + 1.0, 1.0, Color::hexa(0, 0.5 * alpha));
                g.fill_circle(p, (w * 0.5).max(1.0), c);
            }
        }
    }
}

fn crate_scale(cap: Option<&Capture>, sel: Option<Rect>) -> f32 {
    match (cap, sel) {
        (Some(c), Some(r)) => c.monitor_at(r.center()).scale,
        _ => 1.0,
    }
}

fn tooltip_fixed(b: Btn) -> (&'static str, &'static str) {
    match b {
        Btn::Tool(t) => (t.label(), ""),
        Btn::Style => ("Color & size", "1–8  [ ]"),
        Btn::Undo => ("Undo", "Ctrl+Z"),
        Btn::Redo => ("Redo", "Ctrl+Y"),
        Btn::Edit => ("Edit image", ""),
        Btn::Save => ("Save to folder", "Ctrl+S"),
        Btn::Copy => ("Save & copy", "Ctrl+C"),
        Btn::Close => ("Close", "Esc"),
        Btn::Mode(m) => (m.hint(), ""),
        Btn::Snip => ("Snip a picture", ""),
        Btn::TextMode => ("Copy the text in an area", ""),
        Btn::Record => ("Record a GIF or video", ""),
        Btn::CopyText => ("Copy the text", ""),
        Btn::TextAll => ("Select all the text", "Ctrl+A"),
        Btn::TextCopy => ("Copy the selected text, or all of it", "Ctrl+C"),
        Btn::RecStart => ("Start recording", "Enter"),
        Btn::Fps => ("Frame rate", ""),
        Btn::Swatch(_) | Btn::Size(_) | Btn::FpsOpt(_) => ("", ""),
    }
}

/// Brings the overlay to the foreground even when Windows' foreground lock would refuse
/// (e.g. when triggered via the CLI from a background process).
pub fn force_foreground(hwnd: HWND) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return;
        }
        // Temporarily share input state with the current foreground thread.
        let fg = GetForegroundWindow();
        let fg_thread = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        let attached = fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        if attached {
            let _ = AttachThreadInput(me, fg_thread, false);
        }
    }
}

#[cfg(feature = "devtools")]
impl Overlay {
    /// Loads a capture without showing any window (offscreen rendering only).
    pub fn dev_load(&mut self, g: &Gfx, cap: Capture) -> Result<()> {
        self.probe = ColorProbe::new(g, &cap.shot);
        let mon = cap.monitor_at(Pt::new(-cap.origin_x as f32 + 10.0, -cap.origin_y as f32 + 10.0));
        self.bar_mon = mon.rect;
        self.bar_scale = mon.scale;
        self.shot = Some(cap.shot.clone());
        self.cap = Some(cap);
        self.visible = true;
        let old = now() - Duration::from_secs(5);
        self.opened_at = old;
        self.hover_since = old;
        Ok(())
    }

    /// Reads the color under the mouse, waiting for the GPU.
    pub fn dev_loupe(&mut self, g: &Gfx) {
        self.update_loupe_color(g);
        if let Some(rgb) = self.probe.as_mut().and_then(|p| p.poll(true)) {
            self.loupe_rgb = rgb;
        }
    }

    pub fn dev_scene(&mut self, sel: Option<Rect>, mouse: Pt, tool: Tool, hover: Option<Btn>, popover: bool) {
        self.sel = sel;
        self.mouse = mouse;
        self.tool = tool;
        self.hover = hover;
        self.popover = popover;
        self.toolbar_at = None;
        self.closing = None;
        self.drag = Drag::None;
        self.update_snap();
    }

    /// Switches the loaded overlay to record mode (no frozen image) to render its states.
    pub fn dev_record(&mut self) {
        self.record = true;
        self.shot = None;
        self.probe = None;
        self.popover = false;
    }

    /// Text mode on or off, as the toggle sets it.
    pub fn dev_set_text(&mut self, on: bool) {
        self.ocr = on;
    }

    pub fn dev_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.update_snap();
    }

    pub fn dev_current_mode(&self) -> Mode {
        self.mode
    }

    pub fn dev_mode_bar(&self, g: &Gfx) -> Option<(Rect, Vec<(Btn, Rect)>)> {
        self.mode_bar(g).map(|b| (b.rect, b.items))
    }

    pub fn dev_annots(&mut self, g: &Gfx, annots: Vec<Annot>) {
        self.ensure_mosaic(g);
        self.annots = annots;
        self.annot_version += 1;
    }

    pub fn dev_scale(&self) -> f32 {
        self.scale()
    }

    /// Renders the current frame, cropped to `crop`.
    pub fn dev_frame(&self, g: &Gfx, crop: Rect) -> Result<(Vec<u8>, u32, u32)> {
        let (w, h) = (crop.w() as u32, crop.h() as u32);
        let px = g.render_offscreen(w, h, || {
            let base = Matrix3x2::translation(-crop.x0, -crop.y0);
            g.set_transform(base);
            self.base.set(base);
            self.draw_frame(g, crop);
            self.base.set(Matrix3x2::identity());
        })?;
        Ok((px, w, h))
    }

    /// Feeds a window message as if it came from the message loop (overlay coordinates).
    pub fn dev_msg(&mut self, g: &Gfx, msg: u32, wp: usize, x: f32, y: f32) -> Action {
        if let Some(s) = self.screens.iter().find(|s| s.rect.contains(Pt::new(x, y))) {
            self.msg_hwnd = s.hwnd;
        }
        self.on_msg(g, msg, WPARAM(wp), LPARAM(0), Pt::new(x, y)).1
    }

    /// Bounds of the committed text annotations.
    pub fn dev_text_bounds(&self, g: &Gfx) -> Vec<Rect> {
        self.annots.iter().filter(|a| matches!(a.shape, Shape::Text { .. })).map(|a| a.bounds(g)).collect()
    }

    /// Bounds of every annotation.
    pub fn dev_annot_bounds(&self, g: &Gfx) -> Vec<Rect> {
        self.annots.iter().map(|a| a.bounds(g)).collect()
    }

    /// What each annotation looks like (shape, colour, size), as fingerprints.
    pub fn dev_annot_looks(&self) -> Vec<u64> {
        self.annots.iter().map(|a| a.summary()).collect()
    }

    /// A toolbar button's rectangle.
    /// Text mode: the recognized words (overlay coordinates) once they are back.
    pub fn dev_words(&self) -> Vec<(Rect, String)> {
        self.words().map(|t| t.words.iter().map(|w| (w.rect, w.text.clone())).collect()).unwrap_or_default()
    }

    pub fn dev_button(&self, g: &Gfx, b: Btn) -> Option<Rect> {
        self.toolbar(g)?.items.iter().find(|(x, _)| *x == b).map(|(_, r)| *r)
    }

    pub fn dev_state(&self) -> (Option<Rect>, usize, Tool) {
        (self.sel, self.annots.len(), self.tool)
    }

    pub fn dev_export(&self, g: &Gfx) -> Result<(Vec<u8>, u32, u32)> {
        self.render_export(g, self.sel.unwrap().round())
    }

    /// Input in overlay (virtual-desktop) coordinates, for the live benchmark.
    pub fn dev_input(&mut self, g: &Gfx, msg: u32, wp: usize, p: Pt) -> Action {
        self.dev_msg(g, msg, wp, p.x, p.y)
    }

    /// Runs a paint pass now; returns (screen, draw ms, present ms) for each screen presented.
    pub fn dev_paint(&mut self, g: &Gfx) -> Vec<(usize, f64, f64)> {
        if let Some(p) = &mut self.probe {
            if let Some(rgb) = p.poll(false) {
                self.loupe_rgb = rgb;
            }
        }
        self.paint_screens(g)
    }

    /// An overlay whose windows use a plain DefWindowProc class (the benchmark drives it
    /// directly instead of through window messages).
    pub fn dev_live(g: &Gfx) -> Result<Overlay> {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        let class = windows::core::w!("clack.dev-overlay");
        let hinst: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
        unsafe {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(dev_proc),
                hInstance: hinst,
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        Overlay::new(g, class, hinst, &UiState::default())
    }

    pub fn dev_hide(&mut self, g: &Gfx) {
        self.hide(g);
    }

    pub fn dev_settle(&mut self) {
        self.opened_at = now() - Duration::from_secs(5);
        self.toolbar_at = None;
    }
}
#[cfg(feature = "devtools")]
unsafe extern "system" fn dev_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn pts(s: &Shape) -> (Pt, Pt) {
        match s {
            Shape::Line(a, b) | Shape::Arrow(a, b) | Shape::Rect(a, b) | Shape::Ellipse(a, b) | Shape::Pixelate(a, b) => (*a, *b),
            _ => panic!("not a two-point shape"),
        }
    }

    #[test]
    fn line_and_arrow_grips_move_one_end() {
        let arrow = Shape::Arrow(Pt::new(10.0, 10.0), Pt::new(50.0, 10.0));
        let a = Annot::new(arrow.clone(), Color::hex(0xFF0000), 4.0);
        let g = grips(&a);
        assert_eq!(g, vec![(Grip::Start, Pt::new(10.0, 10.0)), (Grip::End, Pt::new(50.0, 10.0))]);
        let moved = reshape(&arrow, Grip::End, Pt::new(5.0, 7.0), false);
        assert_eq!(pts(&moved), (Pt::new(10.0, 10.0), Pt::new(55.0, 17.0)));
        assert!(matches!(moved, Shape::Arrow(..)), "stays an arrow");
        let start = reshape(&Shape::Line(Pt::new(0.0, 0.0), Pt::new(10.0, 0.0)), Grip::Start, Pt::new(-3.0, 0.0), false);
        assert_eq!(pts(&start), (Pt::new(-3.0, 0.0), Pt::new(10.0, 0.0)));
        // Shift snaps the moved end to 45° steps around the other one.
        let snapped = reshape(&arrow, Grip::End, Pt::new(0.0, 3.0), true);
        let (_, b) = pts(&snapped);
        assert!((b.y - 10.0).abs() < 1e-3, "a nearly flat drag snaps flat: {b:?}");
    }

    #[test]
    fn box_grips_move_their_sides_and_flip_cleanly() {
        let rect = Shape::Rect(Pt::new(40.0, 30.0), Pt::new(10.0, 10.0)); // drawn up-left
        let g = grips(&Annot::new(rect.clone(), Color::hex(0), 2.0));
        assert_eq!(g.len(), 8);
        assert_eq!(g[0], (Grip::Side(Handle::NW), Pt::new(10.0, 10.0)));
        assert_eq!(g[4], (Grip::Side(Handle::SE), Pt::new(40.0, 30.0)));
        let se = reshape(&rect, Grip::Side(Handle::SE), Pt::new(5.0, 6.0), false);
        assert_eq!(pts(&se), (Pt::new(10.0, 10.0), Pt::new(45.0, 36.0)));
        let n = reshape(&rect, Grip::Side(Handle::N), Pt::new(99.0, -4.0), false);
        assert_eq!(pts(&n), (Pt::new(10.0, 6.0), Pt::new(40.0, 30.0)), "a side grip moves one side only");
        // Dragged past the opposite side: the box flips and stays normalized.
        let flipped = reshape(&Shape::Ellipse(Pt::new(10.0, 10.0), Pt::new(40.0, 30.0)), Grip::Side(Handle::E), Pt::new(-50.0, 0.0), false);
        assert!(matches!(flipped, Shape::Ellipse(..)));
        assert_eq!(pts(&flipped), (Pt::new(-10.0, 10.0), Pt::new(10.0, 30.0)));
    }

    #[test]
    fn strokes_text_and_steps_have_no_grips() {
        for shape in [
            Shape::Pen(vec![Pt::new(0.0, 0.0), Pt::new(5.0, 5.0)]),
            Shape::Counter { center: Pt::new(5.0, 5.0), n: 1, r: 10.0 },
            Shape::Text { pos: Pt::new(0.0, 0.0), text: "x".into(), size: 16.0 },
        ] {
            let a = Annot::new(shape.clone(), Color::hex(0), 2.0);
            assert!(grips(&a).is_empty());
            assert_eq!(format!("{:?}", reshape(&shape, Grip::End, Pt::new(3.0, 3.0), false)), format!("{shape:?}"), "unchanged");
        }
    }
}
