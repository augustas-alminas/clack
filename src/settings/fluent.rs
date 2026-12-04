//! Windows 11 (Fluent) look for the settings window: theme tokens that follow the system
//! light/dark setting and accent color, and the drawing of the standard controls.
//! Sizes are 96-DPI values multiplied by `s`.

use windows::core::w;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD};

use crate::gfx::{Align, Gfx, W_REGULAR};
use crate::icons::Icon;
use crate::util::{Color, Pt, Rect};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    pub dark: bool,
    /// Solid page color when no Mica backdrop is available.
    pub bg: Color,
    pub text: Color,
    pub text2: Color,
    pub text3: Color,
    pub disabled: Color,
    pub card: Color,
    pub card_stroke: Color,
    pub control: Color,
    pub control_hover: Color,
    pub control_pressed: Color,
    /// Control elevation border (top and bottom edge).
    pub stroke_top: Color,
    pub stroke_bottom: Color,
    /// Strong stroke / fill (toggle off, slider track, text box underline).
    pub strong: Color,
    pub subtle_hover: Color,
    pub subtle_pressed: Color,
    pub input_active: Color,
    pub toggle_off: Color,
    pub toggle_off_hover: Color,
    pub solid: Color,
    pub accent: Color,
    pub accent_hover: Color,
    pub accent_pressed: Color,
    /// Accent for text (links).
    pub accent_text: Color,
    pub on_accent: Color,
    pub critical: Color,
    pub focus_outer: Color,
    pub focus_inner: Color,
    pub scroll_thumb: Color,
}

const BLACK: u32 = 0x000000;
const WHITE: u32 = 0xFFFFFF;

impl Theme {
    /// Reads the Windows app theme (light/dark) and accent palette.
    pub fn system() -> Theme {
        let dark = !apps_use_light_theme();
        Theme::new(dark, accent_palette())
    }

    /// `palette`: the 7 accent shades (light3 … dark3) from the system, if available.
    pub fn new(dark: bool, palette: Option<[Color; 7]>) -> Theme {
        // Default Windows 11 blue.
        let pal = palette.unwrap_or([
            Color::hex(0x99EBFF),
            Color::hex(0x4CC2FF),
            Color::hex(0x0091F8),
            Color::hex(0x0078D4),
            Color::hex(0x005FB8),
            Color::hex(0x004275),
            Color::hex(0x001A68),
        ]);
        if dark {
            let accent = pal[1];
            Theme {
                dark,
                bg: Color::hex(0x202020),
                text: Color::hex(WHITE),
                text2: Color::hexa(WHITE, 0.786),
                text3: Color::hexa(WHITE, 0.545),
                disabled: Color::hexa(WHITE, 0.363),
                card: Color::hexa(WHITE, 0.051),
                card_stroke: Color::hexa(BLACK, 0.10),
                control: Color::hexa(WHITE, 0.061),
                control_hover: Color::hexa(WHITE, 0.084),
                control_pressed: Color::hexa(WHITE, 0.033),
                stroke_top: Color::hexa(WHITE, 0.093),
                stroke_bottom: Color::hexa(WHITE, 0.07),
                strong: Color::hexa(WHITE, 0.545),
                subtle_hover: Color::hexa(WHITE, 0.0605),
                subtle_pressed: Color::hexa(WHITE, 0.0419),
                input_active: Color::hexa(0x1E1E1E, 0.70),
                toggle_off: Color::hexa(BLACK, 0.10),
                toggle_off_hover: Color::hexa(WHITE, 0.0419),
                solid: Color::hex(0x454545),
                accent,
                accent_hover: accent.alpha(0.9),
                accent_pressed: accent.alpha(0.8),
                accent_text: pal[0],
                on_accent: Color::hex(BLACK),
                critical: Color::hex(0xFF99A4),
                focus_outer: Color::hex(WHITE),
                focus_inner: Color::hexa(BLACK, 0.70),
                scroll_thumb: Color::hexa(WHITE, 0.545),
            }
        } else {
            let accent = pal[4];
            Theme {
                dark,
                bg: Color::hex(0xF3F3F3),
                text: Color::hexa(BLACK, 0.894),
                text2: Color::hexa(BLACK, 0.62),
                text3: Color::hexa(BLACK, 0.447),
                disabled: Color::hexa(BLACK, 0.361),
                card: Color::hexa(WHITE, 0.70),
                card_stroke: Color::hexa(BLACK, 0.0578),
                control: Color::hexa(WHITE, 0.70),
                control_hover: Color::hexa(0xF9F9F9, 0.50),
                control_pressed: Color::hexa(0xF9F9F9, 0.30),
                stroke_top: Color::hexa(BLACK, 0.0578),
                stroke_bottom: Color::hexa(BLACK, 0.1622),
                strong: Color::hexa(BLACK, 0.447),
                subtle_hover: Color::hexa(BLACK, 0.0373),
                subtle_pressed: Color::hexa(BLACK, 0.0241),
                input_active: Color::hex(WHITE),
                toggle_off: Color::hexa(BLACK, 0.0241),
                toggle_off_hover: Color::hexa(BLACK, 0.0578),
                solid: Color::hex(WHITE),
                accent,
                accent_hover: accent.alpha(0.9),
                accent_pressed: accent.alpha(0.8),
                accent_text: pal[5],
                on_accent: Color::hex(WHITE),
                critical: Color::hex(0xC42B1C),
                focus_outer: Color::hexa(BLACK, 0.894),
                focus_inner: Color::hexa(WHITE, 0.70),
                scroll_thumb: Color::hexa(BLACK, 0.447),
            }
        }
    }
}

fn apps_use_light_theme() -> bool {
    let mut v = 1u32;
    let mut size = 4u32;
    unsafe {
        let r = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        );
        r.is_err() || v != 0
    }
}

/// The accent palette Windows derives from the user's accent color:
/// light3, light2, light1, base, dark1, dark2, dark3.
fn accent_palette() -> Option<[Color; 7]> {
    let mut buf = [0u8; 32];
    let mut size = buf.len() as u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Accent"),
            w!("AccentPalette"),
            RRF_RT_REG_BINARY,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    if size < 28 {
        return None;
    }
    let mut out = [Color::hex(0); 7];
    for (i, c) in out.iter_mut().enumerate() {
        let p = &buf[i * 4..i * 4 + 4];
        *c = Color::hex(((p[0] as u32) << 16) | ((p[1] as u32) << 8) | p[2] as u32);
    }
    Some(out)
}

// ------------------------------------------------------------------ control drawing

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct State {
    pub hover: bool,
    pub pressed: bool,
}

pub const RADIUS: f32 = 4.0;

pub fn card(g: &Gfx, t: &Theme, r: Rect, s: f32) {
    let rad = RADIUS * s;
    g.fill_rrect(r, rad, t.card);
    g.stroke_rrect(r.inflate(-0.5), rad, 1.0, t.card_stroke);
}

/// A card that is itself a button (opens a page): card look with hover / pressed fills.
pub fn link_card(g: &Gfx, t: &Theme, r: Rect, st: State, s: f32) {
    let rad = RADIUS * s;
    let fill = if st.pressed {
        t.control_pressed
    } else if st.hover {
        t.control_hover
    } else {
        t.card
    };
    g.fill_rrect(r, rad, fill);
    g.stroke_rrect(r.inflate(-0.5), rad, 1.0, t.card_stroke);
}

/// Control fill plus the 1px elevation border (darker bottom edge).
pub fn control_frame(g: &Gfx, t: &Theme, r: Rect, st: State, s: f32) {
    let rad = RADIUS * s;
    let fill = if st.pressed {
        t.control_pressed
    } else if st.hover {
        t.control_hover
    } else {
        t.control
    };
    g.fill_rrect(r, rad, fill);
    g.stroke_rrect(r.inflate(-0.5), rad - 0.5, 1.0, t.stroke_top);
    if !st.pressed {
        let y = r.y1 - 0.5;
        g.push_clip(Rect::new(r.x0, y - 1.5 * s, r.x1, r.y1));
        g.stroke_rrect(r.inflate(-0.5), rad - 0.5, 1.0, t.stroke_bottom);
        g.pop_clip();
    }
}

pub fn button(g: &Gfx, t: &Theme, r: Rect, label: &str, st: State, s: f32) {
    control_frame(g, t, r, st, s);
    let c = if st.pressed { t.text2 } else { t.text };
    g.text(label, r, 14.0 * s, W_REGULAR, c, Align::Center);
}

/// Icon-only subtle button (transparent until hovered).
pub fn subtle_icon_button(g: &Gfx, t: &Theme, r: Rect, icon: Icon, st: State, s: f32) {
    if st.pressed {
        g.fill_rrect(r, RADIUS * s, t.subtle_pressed);
    } else if st.hover {
        g.fill_rrect(r, RADIUS * s, t.subtle_hover);
    }
    g.icon(icon, r.center(), 14.0 * s, if st.pressed { t.text3 } else { t.text2 });
}

/// Toggle switch, 40×20 at 96 DPI. `on` animates 0..1.
pub fn toggle(g: &Gfx, t: &Theme, r: Rect, on: f32, st: State, s: f32) {
    let rad = r.h() * 0.5;
    let on = on.clamp(0.0, 1.0);
    if on < 1.0 {
        let fill = if st.hover || st.pressed { t.toggle_off_hover } else { t.toggle_off };
        g.fill_rrect(r, rad, fill.alpha(1.0 - on));
        g.stroke_rrect(r.inflate(-0.5 * s), rad - 0.5 * s, s, t.strong.alpha(1.0 - on));
    }
    if on > 0.0 {
        let fill = if st.pressed {
            t.accent_pressed
        } else if st.hover {
            t.accent_hover
        } else {
            t.accent
        };
        g.fill_rrect(r, rad, fill.alpha(on));
    }
    // Knob: 12px, 14px on hover; stretches while pressed.
    let kr = if st.pressed || st.hover { 7.0 * s } else { 6.0 * s };
    let stretch = if st.pressed { 3.0 * s } else { 0.0 };
    let pad = 10.0 * s;
    let x = r.x0 + pad + (r.w() - 2.0 * pad) * on;
    let knob_color = lerp(t.strong, t.on_accent, on);
    let kx0 = x - kr - stretch * on;
    let kx1 = x + kr + stretch * (1.0 - on);
    g.fill_rrect(Rect::new(kx0, r.cy() - kr, kx1, r.cy() + kr), kr, knob_color);
}

/// Slider: 4px track with the filled part in accent and a two-tone thumb.
pub fn slider(g: &Gfx, t: &Theme, track: Rect, value: f32, st: State, s: f32) {
    let v = value.clamp(0.0, 1.0);
    let rail = Rect::new(track.x0, track.cy() - 2.0 * s, track.x1, track.cy() + 2.0 * s);
    g.fill_rrect(rail, 2.0 * s, t.strong);
    let x = track.x0 + track.w() * v;
    if x > rail.x0 {
        g.fill_rrect(Rect::new(rail.x0, rail.y0, x, rail.y1), 2.0 * s, t.accent);
    }
    let c = Pt::new(x, track.cy());
    g.fill_circle(c, 10.0 * s, t.solid);
    g.stroke_circle(c, 10.0 * s - 0.5, 1.0, t.stroke_top);
    let inner = if st.pressed {
        5.0 * s
    } else if st.hover {
        7.0 * s
    } else {
        6.0 * s
    };
    g.fill_circle(c, inner, if st.pressed { t.accent_pressed } else if st.hover { t.accent_hover } else { t.accent });
}

/// Fluent focus visual: 2px outer ring, 1px inner ring.
pub fn focus_ring(g: &Gfx, t: &Theme, r: Rect, rad: f32, s: f32) {
    let outer = r.inflate(3.0 * s);
    g.stroke_rrect(outer.inflate(-s), rad + 2.0 * s, 2.0 * s, t.focus_outer);
    g.stroke_rrect(outer.inflate(-2.5 * s), rad + 0.5 * s, 1.0 * s, t.focus_inner);
}

pub fn lerp(a: Color, b: Color, k: f32) -> Color {
    let k = k.clamp(0.0, 1.0);
    Color { r: a.r + (b.r - a.r) * k, g: a.g + (b.g - a.g) * k, b: a.b + (b.b - a.b) * k, a: a.a + (b.a - a.a) * k }
}
