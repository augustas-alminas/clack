//! Colors and sizes. UI sizes are in 96-DPI pixels and get multiplied by the monitor scale.

use crate::util::Color;

pub const ACCENT: Color = Color::hex(0x6366F1);
pub const ACCENT_HOVER: Color = Color::hex(0x7C7FF7);
pub const PANEL: Color = Color::hexa(0x1C1C21, 0.96);
pub const PANEL_BORDER: Color = Color::hexa(0xFFFFFF, 0.09);
pub const TEXT: Color = Color::hex(0xEDEDF2);
pub const TEXT_DIM: Color = Color::hexa(0xEDEDF2, 0.55);
pub const HOVER: Color = Color::hexa(0xFFFFFF, 0.08);
pub const PRESSED: Color = Color::hexa(0xFFFFFF, 0.14);
pub const SEPARATOR: Color = Color::hexa(0xFFFFFF, 0.10);
pub const SUCCESS: Color = Color::hex(0x34C759);
pub const ERROR: Color = Color::hex(0xFF453A);
pub const WARN: Color = Color::hex(0xFFB020);

/// Annotation palette.
pub const PALETTE: [(u32, &str); 8] = [
    (0xFF3B30, "Red"),
    (0xFF9500, "Orange"),
    (0xFFD60A, "Yellow"),
    (0x34C759, "Green"),
    (0x0A84FF, "Blue"),
    (0xBF5AF2, "Purple"),
    (0xFFFFFF, "White"),
    (0x1C1C1E, "Black"),
];

/// Stroke widths for S / M / L (96-DPI pixels).
pub const STROKES: [f32; 3] = [2.0, 4.0, 7.0];
/// Text sizes for S / M / L.
pub const TEXT_SIZES: [f32; 3] = [16.0, 22.0, 32.0];
/// Counter badge radius for S / M / L.
pub const COUNTER_R: [f32; 3] = [10.0, 13.0, 17.0];

pub fn palette(i: usize) -> Color {
    Color::hex(PALETTE[i.min(PALETTE.len() - 1)].0)
}
