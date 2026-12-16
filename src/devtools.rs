//! Developer harness (cargo feature `devtools`): `clack --dev <out-dir>`.
//! Renders overlay/toast states offscreen to PNGs, runs the export pipeline headlessly and
//! writes timings to `report.txt`. Never shows a window or touches the clipboard.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

use windows::core::w;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::annot::{Annot, Shape, Tool};
use crate::capture::Capture;
use crate::gfx::Gfx;
use crate::overlay::{Btn, Overlay};
use crate::theme;
use crate::toast::{Kind, Toast};
use crate::util::{Pt, Rect};

thread_local! {
    static NOTES: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Timing notes from inside other modules.
pub fn note(s: &str) {
    NOTES.with(|n| {
        let mut n = n.borrow_mut();
        n.push_str(s);
        n.push('\n');
    });
}

pub fn run(out: &Path) -> i32 {
    let mut report = String::new();
    let code = match scenes(out, &mut report) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(report, "FAILED: {e}");
            1
        }
    };
    let _ = std::fs::create_dir_all(out);
    NOTES.with(|n| report.push_str(&format!("--- notes\n{}", n.borrow())));
    let _ = std::fs::write(out.join("report.txt"), &report);
    code
}

fn save_png(path: &Path, bgra: &[u8], w: u32, h: u32) -> Result<(), String> {
    // Un-premultiply BGRA → RGBA.
    let mut rgba = Vec::with_capacity(bgra.len());
    for px in bgra.as_chunks::<4>().0 {
        let a = px[3] as f32 / 255.0;
        let un = |c: u8| if a > 0.0 { ((c as f32 / a).min(255.0)) as u8 } else { 0 };
        rgba.extend_from_slice(&[un(px[2]), un(px[1]), un(px[0]), px[3]]);
    }
    let f = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(&rgba).map_err(|e| e.to_string())
}

/// The overlay keys a fresh install has (the app hands the overlay its configured ones).
fn default_keys() -> crate::overlay::Keys {
    use crate::settings::Slot;
    crate::overlay::Keys {
        mode_next: Slot::ModeNext.default_hotkey(),
        snip_record: Slot::SnipRecord.default_hotkey(),
        edit: Slot::Edit.default_hotkey(),
        copy_text: Slot::CopyText.default_hotkey(),
        tools: crate::annot::TOOLS.map(|t| Slot::Tool(t).default_hotkey()),
    }
}

fn scenes(out: &Path, rep: &mut String) -> Result<(), String> {
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let t = Instant::now();
    let g = Gfx::new().map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "gfx init: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);

    // A never-shown window to host the overlay's composition surface.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("Clack dev"),
            WS_POPUP,
            0,
            0,
            8,
            8,
            None,
            None,
            None,
            None,
        )
        .map_err(|e| e.to_string())?
    };
    let mut ov = Overlay::dev_live(&g).map_err(|e| e.to_string())?;
    ov.set_keys(default_keys());
    let mut dup = crate::capture::Duplicator::default();
    let t = Instant::now();
    dup.warm(&g);
    let _ = writeln!(rep, "duplicator warm-up: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    for i in 0..4 {
        let t = Instant::now();
        note(&format!("  capture #{i}"));
        let c = Capture::grab(&g, &mut dup, i % 2 == 0).map_err(|e| e.to_string())?;
        let _ = writeln!(
            rep,
            "bench capture #{i} (windows={}): {:.1} ms via {:?}",
            i % 2 == 0,
            t.elapsed().as_secs_f64() * 1000.0,
            c.sources
        );
        drop(c);
    }
    let t = Instant::now();
    let cap = Capture::grab(&g, &mut dup, true).map_err(|e| e.to_string())?;
    let _ = writeln!(
        rep,
        "capture {}x{} ({} monitors, {} windows): {:.1} ms",
        cap.width,
        cap.height,
        cap.monitors.len(),
        cap.windows.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    // Compare the duplication composite against a plain GDI grab, per monitor.
    {
        let t = Instant::now();
        let gdi = crate::capture::gdi_full(&g).map_err(|e| e.to_string())?;
        let _ = writeln!(rep, "gdi full grab+upload: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        let a = readback(&g, &cap.shot, cap.width, cap.height)?;
        let b = readback(&g, &gdi, cap.width, cap.height)?;
        for m in &cap.monitors {
            let mut diff = 0u64;
            let mut n = 0u64;
            let mut y = m.rect.y0 as usize;
            while y < m.rect.y1 as usize {
                let mut x = m.rect.x0 as usize;
                while x < m.rect.x1 as usize {
                    let o = (y * cap.width as usize + x) * 4;
                    for c in 0..3 {
                        diff += (a[o + c] as i32 - b[o + c] as i32).unsigned_abs() as u64;
                    }
                    n += 3;
                    x += 7;
                }
                y += 7;
            }
            let _ = writeln!(rep, "  dxgi vs gdi on {:?}: mean abs diff {:.2}", m.rect, diff as f64 / n.max(1) as f64);
        }
        save_png(&out.join("0-capture-dxgi.png"), &downscale(&a, cap.width, cap.height, 8), cap.width / 8, cap.height / 8)?;
        save_png(&out.join("0-capture-gdi.png"), &downscale(&b, cap.width, cap.height, 8), cap.width / 8, cap.height / 8)?;
    }
    for m in &cap.monitors {
        let _ = writeln!(rep, "  monitor {:?} scale {}", m.rect, m.scale);
    }
    // Primary monitor = the one containing the virtual (0,0) point.
    let primary_pt = Pt::new(-cap.origin_x as f32 + 10.0, -cap.origin_y as f32 + 10.0);
    let mon = cap.monitor_at(primary_pt);
    // Kept for the record-mode scenes (they show the overlay over the live screen).
    let monitors = cap.monitors.clone();
    let backdrop = (cap.shot.clone(), cap.width, cap.height, cap.origin_x, cap.origin_y);
    let t = Instant::now();
    ov.dev_load(&g, cap).map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "upload capture to GPU: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);

    // --- Scene 1: selecting (snap highlight + magnifier).
    let mouse = Pt::new(mon.rect.x0 + mon.rect.w() * 0.42, mon.rect.y0 + mon.rect.h() * 0.38);
    ov.dev_scene(None, mouse, Tool::Arrow, None, false);
    ov.dev_loupe(&g);
    let crop = Rect::xywh(mouse.x - 500.0, mouse.y - 320.0, 1000.0, 700.0).intersect(&mon.rect).unwrap();
    let t = Instant::now();
    let (px, w, h) = ov.dev_frame(&g, crop).map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "frame (selecting): {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    save_png(&out.join("1-selecting.png"), &px, w, h)?;

    // --- Scene 2: editing with every annotation type + tooltip.
    let s = mon.scale;
    let sel = Rect::xywh(
        (mon.rect.cx() - 460.0 * s).round(),
        (mon.rect.cy() - 300.0 * s).round(),
        (920.0 * s).round(),
        (520.0 * s).round(),
    );
    let p = |x: f32, y: f32| Pt::new(sel.x0 + x * sel.w(), sel.y0 + y * sel.h());
    let wd = |i: usize| theme::STROKES[i] * s;
    let mut pen = Vec::new();
    for i in 0..60 {
        let t = i as f32 / 59.0;
        pen.push(p(0.08 + t * 0.25, 0.75 + (t * 9.0).sin() * 0.06));
    }
    let mut hl = Vec::new();
    for i in 0..20 {
        hl.push(p(0.45 + i as f32 * 0.012, 0.13));
    }
    let annots = vec![
        Annot::new(Shape::Arrow(p(0.12, 0.18), p(0.36, 0.42)), theme::palette(0), wd(1)),
        Annot::new(Shape::Arrow(p(0.62, 0.62), p(0.55, 0.48)), theme::palette(4), wd(2)),
        Annot::new(Shape::Rect(p(0.40, 0.30), p(0.70, 0.55)), theme::palette(0), wd(1)),
        Annot::new(Shape::Ellipse(p(0.74, 0.20), p(0.93, 0.45)), theme::palette(3), wd(1)),
        Annot::new(Shape::Pen(pen), theme::palette(5), wd(1)),
        Annot::new(Shape::Highlighter(hl), theme::palette(2), (wd(1) * 3.6).max(12.0 * s)),
        Annot::new(Shape::Line(p(0.72, 0.85), p(0.95, 0.70)), theme::palette(1), wd(0)),
        Annot::new(
            Shape::Text { pos: p(0.40, 0.66), text: "Fix this padding ✨\nsecond line".into(), size: theme::TEXT_SIZES[1] * s },
            theme::palette(0),
            wd(1),
        ),
        Annot::new(Shape::Counter { center: p(0.08, 0.10), n: 1, r: theme::COUNTER_R[1] * s }, theme::palette(0), wd(1)),
        Annot::new(Shape::Counter { center: p(0.20, 0.10), n: 2, r: theme::COUNTER_R[1] * s }, theme::palette(2), wd(1)),
        Annot::new(Shape::Counter { center: p(0.32, 0.10), n: 12, r: theme::COUNTER_R[2] * s }, theme::palette(4), wd(1)),
        Annot::new(Shape::Pixelate(p(0.72, 0.52), p(0.95, 0.66)), theme::palette(0), wd(1)),
    ];
    ov.dev_annots(&g, annots);
    ov.dev_scene(Some(sel), p(0.5, 0.5), Tool::Arrow, Some(Btn::Tool(Tool::Highlighter)), false);
    let crop = sel.inflate(90.0 * s).intersect(&mon.rect).unwrap();
    let crop = Rect::new(crop.x0, crop.y0, crop.x1, (sel.y1 + 130.0 * s).min(mon.rect.y1));
    let t = Instant::now();
    let (px, w, h) = ov.dev_frame(&g, crop.round()).map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "frame (editing, 12 annotations): {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    save_png(&out.join("2-editing.png"), &px, w, h)?;

    // --- Scene 3: style popover open.
    ov.dev_scene(Some(sel), p(0.5, 0.5), Tool::Pen, Some(Btn::Swatch(4)), true);
    let crop = Rect::new(sel.x0, sel.y1 - 40.0 * s, sel.x1, (sel.y1 + 200.0 * s).min(mon.rect.y1));
    let (px, w, h) = ov.dev_frame(&g, crop.round()).map_err(|e| e.to_string())?;
    save_png(&out.join("3-popover.png"), &px, w, h)?;

    // --- Export pipeline (render → PNG → file → clipboard payload), headless.
    ov.dev_scene(Some(sel), p(0.5, 0.5), Tool::Arrow, None, false);
    let t = Instant::now();
    let (bgra, ew, eh) = ov.dev_export(&g).map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "export render+readback {ew}x{eh}: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    let t = Instant::now();
    let outcome = crate::export::run_blocking(crate::export::Job {
        id: 1,
        content: crate::export::Content::Image(bgra),
        w: ew,
        h: eh,
        dir: out.join("saved"),
        pattern: "Snip {date} {time}".into(),
        copy: true,
        copy_image: true,
    });
    let _ = writeln!(rep, "encode+write+payload: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    let path = outcome.result.map_err(|e| format!("export failed: {e}"))?;
    let _ = writeln!(rep, "saved: {} ({} bytes)", path.display(), outcome.bytes);
    // Verify the PNG decodes with the right size.
    let dec = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).map_err(|e| e.to_string())?));
    let reader = dec.read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    if info.width != ew || info.height != eh {
        return Err(format!("decoded size {}x{} != {}x{}", info.width, info.height, ew, eh));
    }
    let _ = writeln!(rep, "png decodes OK: {}x{} {:?}", info.width, info.height, info.color_type);
    let payload = outcome.payload.ok_or("no clipboard payload")?;
    let (files, formats) = payload.dev_describe();
    let _ = writeln!(rep, "clipboard payload formats: {formats:?}");
    let _ = writeln!(rep, "CF_HDROP files: {files:?}");
    if files.len() != 1 || !Path::new(&files[0]).exists() {
        return Err("CF_HDROP does not reference the saved file".into());
    }
    drop(payload);

    // --- Interaction: drive the overlay with synthetic input, like a user would.
    interaction(&g, &mut ov, &mon, out, rep)?;

    // --- Mode bar: Area (default, no highlight) and Window mode (hovered window outlined).
    {
        use crate::overlay::{Btn, Mode};
        let probe = Pt::new(mon.rect.x0 + mon.rect.w() * 0.5, mon.rect.y0 + mon.rect.h() * 0.45);
        ov.dev_annots(&g, Vec::new());
        ov.dev_scene(None, probe, Tool::Arrow, None, false);
        ov.dev_mode(Mode::Area);
        let (bar, items) = ov.dev_mode_bar(&g).ok_or("no mode bar without a selection")?;
        let crop = Rect::new(bar.x0 - 60.0 * s, mon.rect.y0, bar.x1 + 60.0 * s, bar.y1 + 70.0 * s).intersect(&mon.rect).unwrap();
        ov.dev_scene(None, Pt::new(bar.cx(), bar.y1 + 400.0), Tool::Arrow, Some(Btn::Mode(Mode::Window)), false);
        let (px, w, h) = ov.dev_frame(&g, crop.round()).map_err(|e| e.to_string())?;
        save_png(&out.join("3b-mode-bar.png"), &px, w, h)?;
        let _ = writeln!(rep, "mode bar {bar:?} with {} items", items.len());
        // Click "Window", then click in the middle of the monitor: the window there is selected.
        let (_, wr) = items.iter().find(|(b, _)| *b == Btn::Mode(Mode::Window)).copied().ok_or("no Window button")?;
        ov.dev_msg(&g, WM_MOUSEMOVE, 0, wr.cx(), wr.cy());
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, wr.cx(), wr.cy());
        ov.dev_msg(&g, WM_LBUTTONUP, 0, wr.cx(), wr.cy());
        ov.dev_msg(&g, WM_MOUSEMOVE, 0, probe.x, probe.y);
        let crop = Rect::new(mon.rect.x0, mon.rect.y0, mon.rect.x1, mon.rect.y1);
        let (px, w, h) = ov.dev_frame(&g, crop).map_err(|e| e.to_string())?;
        save_png(&out.join("3c-window-mode.png"), &downscale(&px, w, h, 2), w / 2, h / 2)?;
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, probe.x, probe.y);
        ov.dev_msg(&g, WM_LBUTTONUP, 0, probe.x, probe.y);
        let (sel, _, _) = ov.dev_state();
        let sel = sel.ok_or("Window mode click did not select")?;
        let _ = writeln!(rep, "window mode click selected {sel:?}");
        if ov.dev_mode_bar(&g).is_some() {
            return Err("mode bar still visible after selecting".into());
        }
        // Right-click clears the selection; the bar comes back. Back to Area mode.
        ov.dev_msg(&g, WM_RBUTTONDOWN, 2, probe.x, probe.y);
        let (_, items) = ov.dev_mode_bar(&g).ok_or("mode bar did not come back")?;
        let (_, ar) = items.iter().find(|(b, _)| *b == Btn::Mode(Mode::Area)).copied().ok_or("no Area button")?;
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, ar.cx(), ar.cy());
        ov.dev_msg(&g, WM_LBUTTONUP, 0, ar.cx(), ar.cy());
        // In Area mode a plain click selects nothing.
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, probe.x, probe.y);
        ov.dev_msg(&g, WM_LBUTTONUP, 0, probe.x, probe.y);
        if ov.dev_state().0.is_some() {
            return Err("Area mode click selected something".into());
        }
        let _ = writeln!(rep, "mode bar interaction OK (window click selects, right-click restores bar, area click selects nothing)");

        // Keys: the mode key cycles Area → Window; the snip / record key and the Record
        // toggle ask the app to switch. (Modifiers come from the real keyboard here, so the
        // snip / record key is bound to a bare key for the test.)
        use crate::overlay::{Action, Keys};
        use windows::Win32::UI::Input::KeyboardAndMouse::VK_TAB;
        // Default tool letters, except the pen moved to Q.
        let tools = crate::annot::TOOLS.map(|t| crate::hotkey::parse(&if t == Tool::Pen { 'Q' } else { t.key() }.to_string()).ok());
        ov.set_keys(Keys {
            mode_next: crate::hotkey::parse("Tab").ok(),
            snip_record: crate::hotkey::parse("M").ok(),
            edit: None,
            copy_text: crate::hotkey::parse("X").ok(),
            tools,
        });
        ov.dev_msg(&g, WM_KEYDOWN, VK_TAB.0 as usize, probe.x, probe.y);
        if ov.dev_current_mode() != Mode::Window {
            return Err(format!("Tab moved to {:?}, not Window", ov.dev_current_mode()));
        }
        ov.dev_msg(&g, WM_KEYDOWN, VK_TAB.0 as usize, probe.x, probe.y);
        ov.dev_msg(&g, WM_KEYDOWN, VK_TAB.0 as usize, probe.x, probe.y);
        if ov.dev_current_mode() != Mode::Area {
            return Err("three Tabs did not wrap back to Area".into());
        }
        if !matches!(ov.dev_msg(&g, WM_KEYDOWN, b'M' as usize, probe.x, probe.y), Action::Switch { record: true, .. }) {
            return Err("the snip / record key did not ask to switch to recording".into());
        }
        let (_, items) = ov.dev_mode_bar(&g).ok_or("no mode bar")?;
        let (_, rr) = items.iter().find(|(b, _)| *b == Btn::Record).copied().ok_or("no Record toggle")?;
        ov.dev_msg(&g, WM_MOUSEMOVE, 0, rr.cx(), rr.cy());
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, rr.cx(), rr.cy());
        if !matches!(ov.dev_msg(&g, WM_LBUTTONUP, 0, rr.cx(), rr.cy()), Action::Switch { record: true, .. }) {
            return Err("the Record toggle did not ask to switch to recording".into());
        }
        // The Snip toggle is already on: clicking it does nothing.
        let (_, sr) = items.iter().find(|(b, _)| *b == Btn::Snip).copied().ok_or("no Snip toggle")?;
        ov.dev_msg(&g, WM_MOUSEMOVE, 0, sr.cx(), sr.cy());
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, sr.cx(), sr.cy());
        if !matches!(ov.dev_msg(&g, WM_LBUTTONUP, 0, sr.cx(), sr.cy()), Action::None) {
            return Err("the Snip toggle acted while snipping".into());
        }
        // The Text toggle switches in place (same capture); the Text key switches back.
        let (_, tr) = items.iter().find(|(b, _)| *b == Btn::TextMode).copied().ok_or("no Text toggle")?;
        ov.dev_msg(&g, WM_MOUSEMOVE, 0, tr.cx(), tr.cy());
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, tr.cx(), tr.cy());
        if !matches!(ov.dev_msg(&g, WM_LBUTTONUP, 0, tr.cx(), tr.cy()), Action::None) || !ov.is_text() {
            return Err("the Text toggle did not switch to Text mode".into());
        }
        let (bar, _) = ov.dev_mode_bar(&g).ok_or("no mode bar in Text mode")?;
        let crop = Rect::new(bar.x0 - 60.0 * s, mon.rect.y0, bar.x1 + 60.0 * s, bar.y1 + 70.0 * s).intersect(&mon.rect).unwrap();
        ov.dev_scene(None, tr.center(), Tool::Arrow, Some(Btn::TextMode), false);
        let (px, w, h) = ov.dev_frame(&g, crop.round()).map_err(|e| e.to_string())?;
        save_png(&out.join("3d-mode-bar-text.png"), &px, w, h)?;
        ov.dev_msg(&g, WM_KEYDOWN, b'X' as usize, probe.x, probe.y);
        if ov.is_text() {
            return Err("the Text key did not switch back to snipping".into());
        }
        // A rebound tool key picks its tool; the old letter does nothing.
        ov.dev_scene(None, probe, Tool::Arrow, None, false);
        ov.dev_msg(&g, WM_KEYDOWN, b'P' as usize, probe.x, probe.y);
        if ov.dev_state().2 != Tool::Arrow {
            return Err("P still picks the pen after moving it to Q".into());
        }
        ov.dev_msg(&g, WM_KEYDOWN, b'Q' as usize, probe.x, probe.y);
        if ov.dev_state().2 != Tool::Pen {
            return Err("Q did not pick the pen".into());
        }
        ov.dev_msg(&g, WM_KEYDOWN, b'L' as usize, probe.x, probe.y);
        if ov.dev_state().2 != Tool::Line {
            return Err("L did not pick the line".into());
        }
        let _ = writeln!(rep, "mode keys OK (Tab cycles and wraps, snip / record key and toggle ask to switch, rebound tool key)");

        // Text mode: releasing an area asks for exactly its un-annotated pixels and keeps the
        // overlay; the words that come back can be selected and copied.
        ov.dev_scene(None, probe, Tool::Arrow, None, false);
        ov.dev_msg(&g, WM_KEYDOWN, b'X' as usize, probe.x, probe.y);
        let a = Pt::new((probe.x - 150.0).round(), (probe.y - 60.0).round());
        ov.dev_msg(&g, WM_MOUSEMOVE, 0, a.x, a.y);
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, a.x, a.y);
        ov.dev_msg(&g, WM_MOUSEMOVE, 1, a.x + 300.0, a.y + 120.0);
        let id = match ov.dev_msg(&g, WM_LBUTTONUP, 0, a.x + 300.0, a.y + 120.0) {
            Action::Recognize { id, w: 300, h: 120, bgra, .. } if bgra.len() == 300 * 120 * 4 => id,
            Action::Recognize { w, h, .. } => return Err(format!("Text mode asked to read {w}x{h}, not 300x120")),
            _ => return Err("releasing an area in Text mode did not ask to read it".into()),
        };
        // As if recognition found two rows: "Release notes 0.1.5" / "Item  Qty" (a table row).
        use crate::ocr::{Recognized, Sep, Word};
        let word = |x: f32, y: f32, w: f32, t: &str, sep: Sep| Word { rect: Rect::xywh(x, y, w, 14.0), text: t.into(), sep };
        let words = vec![
            word(12.0, 20.0, 58.0, "Release", Sep::None),
            word(76.0, 20.0, 40.0, "notes", Sep::Space),
            word(122.0, 20.0, 36.0, "0.1.5", Sep::Space),
            word(12.0, 60.0, 30.0, "Item", Sep::Newline),
            word(180.0, 60.0, 26.0, "Qty", Sep::Tab),
        ];
        ov.text_ready(&g, crate::ocr::Outcome { id, result: Ok(Recognized { words }) });
        let ws = ov.dev_words();
        if ws.len() != 5 || ws[0].0.x0 != a.x + 12.0 {
            return Err(format!("the words did not land on the area: {ws:?}"));
        }
        // Drag from "notes" to "Item": copies across the row break.
        ov.dev_msg(&g, WM_MOUSEMOVE, 0, ws[1].0.cx(), ws[1].0.cy());
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, ws[1].0.cx(), ws[1].0.cy());
        ov.dev_msg(&g, WM_MOUSEMOVE, 1, ws[3].0.cx(), ws[3].0.cy());
        ov.dev_msg(&g, WM_LBUTTONUP, 0, ws[3].0.cx(), ws[3].0.cy());
        let crop = Rect::xywh(a.x - 40.0, a.y - 40.0, 380.0, 260.0).intersect(&mon.rect).unwrap_or(mon.rect).round();
        let (px, w, h) = ov.dev_frame(&g, crop).map_err(|e| e.to_string())?;
        save_png(&out.join("3e-text-words.png"), &px, w, h)?;
        let cr = ov.dev_button(&g, Btn::TextCopy).ok_or("no Copy button in Text mode")?;
        ov.dev_msg(&g, WM_MOUSEMOVE, 0, cr.cx(), cr.cy());
        ov.dev_msg(&g, WM_LBUTTONDOWN, 1, cr.cx(), cr.cy());
        match ov.dev_msg(&g, WM_LBUTTONUP, 0, cr.cx(), cr.cy()) {
            Action::CopyText { text, rows: 2, .. } if text == "notes 0.1.5\r\nItem" => {}
            Action::CopyText { text, rows, .. } => return Err(format!("copied {text:?} ({rows} rows), not the dragged words")),
            _ => return Err("Copy in Text mode did not copy".into()),
        }
        ov.dev_set_text(false);
        ov.dev_scene(None, probe, Tool::Arrow, None, false);
        let _ = writeln!(rep, "text mode OK (toggle, key, release reads the area, words drag-select, Copy copies them)");
    }

    // --- Record mode: live screen (no frozen image), record bar, frame-rate menu, Enter,
    //     one-monitor limit; then the recording bar's states.
    record_scenes(&g, &mut ov, &mon, &monitors, &backdrop, out, rep)?;

    // --- Recording editor, on a synthetic recording made from the real screen.
    editor_scenes(&g, hwnd, &mon, &backdrop, out, rep)?;


    // --- Toast states.
    let ts = s.max(1.0);
    for (name, kind, title, detail, prog) in [
        ("4-toast-working.png", Kind::Working, "Saving & copying…", "Encoding PNG…", 0.62),
        (
            "5-toast-copied.png",
            Kind::Success,
            "Copied to clipboard",
            "Snip 2026-11-20 14.32.05.png  ·  1280×720  ·  412 KB",
            1.0,
        ),
        ("6-toast-error.png", Kind::Error, "Saved, but the clipboard is busy", "Another app is holding the clipboard", 1.0),
        ("6b-toast-reading-text.png", Kind::Working, "Reading text…", "548×192", 0.0),
        ("6c-toast-text-copied.png", Kind::Success, "Copied 7 lines of text", "Release notes 0.1.5", 1.0),
        ("6d-toast-no-text.png", Kind::Error, "No text found", "Nothing readable in English (United States)", 1.0),
    ] {
        let (px, w, h) = Toast::dev_render(&g, kind, title, detail, prog, ts).map_err(|e| e.to_string())?;
        save_png(&out.join(name), &px, w, h)?;
    }

    // --- App icon at a few sizes.
    for size in [16u32, 32, 256] {
        let rgba = crate::art::render_icon_rgba(size);
        let mut bgra = rgba.clone();
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
            let a = px[3] as u32;
            for ch in px.iter_mut().take(3) {
                *ch = ((*ch as u32 * a) / 255) as u8;
            }
        }
        save_png(&out.join(format!("icon-{size}.png")), &bgra, size, size)?;
    }
    let _ = writeln!(rep, "ui scale of selection monitor: {}", ov.dev_scale());

    // --- "Capture screen": one monitor straight to CPU + parallel PNG.
    screen_capture(&g, &mut dup, out, rep)?;

    // --- Settings window.
    settings_scenes(&g, out, rep)?;

    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// Benchmarks the capture-screen path on every monitor and checks each grab against the
/// (GDI-verified) duplication composite.
fn screen_capture(g: &Gfx, dup: &mut crate::capture::Duplicator, out: &Path, rep: &mut String) -> Result<(), String> {
    use windows::Win32::Foundation::POINT;
    let full = Capture::grab(g, dup, false).map_err(|e| e.to_string())?;
    let composite = readback(g, &full.shot, full.width, full.height)?;
    for (i, m) in full.monitors.clone().iter().enumerate() {
        let pt = POINT { x: (m.rect.cx() as i32) + full.origin_x, y: (m.rect.cy() as i32) + full.origin_y };
        note(&format!("  grab_monitor #{i}"));
        let mut times = Vec::new();
        let mut shot = None;
        for _ in 0..3 {
            let t = Instant::now();
            let s = crate::capture::grab_monitor(g, dup, pt).map_err(|e| e.to_string())?;
            times.push(ms(t));
            shot = Some(s);
        }
        let s = shot.unwrap();
        // Compare with the composite (sampled).
        let (ox, oy) = ((s.rect.x0 as i32 - full.origin_x) as usize, (s.rect.y0 as i32 - full.origin_y) as usize);
        let (mut diff, mut n) = (0u64, 0u64);
        for y in (0..s.h as usize).step_by(5) {
            for x in (0..s.w as usize).step_by(5) {
                let a = (y * s.w as usize + x) * 4;
                let b = ((oy + y) * full.width as usize + ox + x) * 4;
                for c in 0..3 {
                    diff += (s.bgra[a + c] as i32 - composite[b + c] as i32).unsigned_abs() as u64;
                }
                n += 3;
            }
        }
        let t = Instant::now();
        let fast = crate::pngfast::encode(&s.bgra, s.w, s.h, &|_| {});
        let t_fast = ms(t);
        // Reference: the png crate, single-threaded, "Fast" preset.
        let t = Instant::now();
        let mut reference = Vec::new();
        {
            let mut rgb = Vec::with_capacity((s.w * s.h * 3) as usize);
            for px in s.bgra.as_chunks::<4>().0 {
                rgb.extend_from_slice(&[px[2], px[1], px[0]]);
            }
            let mut enc = png::Encoder::new(&mut reference, s.w, s.h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::Fast);
            let mut w = enc.write_header().map_err(|e| e.to_string())?;
            w.write_image_data(&rgb).map_err(|e| e.to_string())?;
        }
        let t_ref = ms(t);
        // Decode our output and compare pixels exactly.
        let dec = png::Decoder::new(std::io::Cursor::new(&fast));
        let mut r = dec.read_info().map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; r.output_buffer_size().ok_or("size")?];
        r.next_frame(&mut buf).map_err(|e| e.to_string())?;
        let exact = buf.as_chunks::<3>().0.iter().zip(s.bgra.as_chunks::<4>().0).all(|(d, p)| d[0] == p[2] && d[1] == p[1] && d[2] == p[0]);
        let _ = writeln!(
            rep,
            "capture screen #{i} {}x{} via {}: grab {:.1}/{:.1}/{:.1} ms, mean diff vs composite {:.2}; pngfast {:.1} ms {} KB (exact={exact}); png crate {:.1} ms {} KB",
            s.w,
            s.h,
            s.source,
            times[0],
            times[1],
            times[2],
            diff as f64 / n.max(1) as f64,
            t_fast,
            fast.len() / 1024,
            t_ref,
            reference.len() / 1024
        );
        if !exact {
            return Err("pngfast output does not decode to the captured pixels".into());
        }
        // Level sweep: best of 5 runs each.
        let mut sweep = String::new();
        for level in [1u32, 2, 3, 4, 6] {
            let mut best = f64::MAX;
            let mut size = 0;
            for _ in 0..5 {
                let t = Instant::now();
                size = crate::pngfast::encode_with(&s.bgra, s.w, s.h, level, &|_| {}).len();
                best = best.min(ms(t));
            }
            let _ = write!(sweep, "  L{level}: {best:.1} ms {} KB", size / 1024);
        }
        let _ = writeln!(rep, "  level sweep #{i}:{sweep}");
        save_png(&out.join(format!("9-screen-{i}.png")), &downscale(&s.bgra, s.w, s.h, 8), s.w / 8, s.h / 8)?;
    }
    Ok(())
}

fn settings_scenes(g: &Gfx, out: &Path, rep: &mut String) -> Result<(), String> {
    use crate::settings::{Edit, Field, Folder, Model, SettingsWindow, Slot};
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, VK_RETURN, VK_TAB};
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("Clack dev settings"),
            WS_POPUP,
            0,
            0,
            8,
            8,
            None,
            None,
            None,
            None,
        )
        .map_err(|e| e.to_string())?
    };
    let cfg = crate::config::Config {
        screen_hotkey: "F16".into(),
        mode_key: "Alt+M".into(),
        toast_seconds: 2.2,
        ..Default::default()
    };
    let mut model = Model::from_config(
        &cfg,
        true,
        Some(false),
        crate::updater::UpdateState::Available { version: "0.2.0".into(), can_install: true },
        Some(Some("English (United States)".into())),
    );
    model.folder = r"C:\Users\User\Pictures\Clack".into();
    model.recordings_folder = r"C:\Users\User\Videos\Clack".into();
    let t = Instant::now();
    let mut sw = SettingsWindow::new(g, hwnd, model.clone()).map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "settings window create: {:.1} ms", ms(t));

    // Full page renders: light / dark at 100%, dark at 150%.
    for (name, dpi, dark) in [("s1-light.png", 96u32, false), ("s2-dark.png", 96, true), ("s3-dark-150.png", 144, true)] {
        let w = 700 * dpi / 96;
        sw.dev_setup(g, w, 600, dpi, dark);
        let h = sw.dev_page_height() as u32;
        let t = Instant::now();
        let px = sw.dev_render(g, w, h, dpi, dark).map_err(|e| e.to_string())?;
        let _ = writeln!(rep, "settings {name}: {w}x{h} rendered in {:.1} ms", ms(t));
        save_png(&out.join(name), &px, w, h)?;
    }
    // A second frame at the same state: cached text layouts (steady-state cost).
    let t = Instant::now();
    let _ = sw.dev_render(g, 700, 900, 96, true).map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "settings frame (warm, incl. readback): {:.1} ms", ms(t));

    // States: recording with modifiers held, an error, keyboard focus, text selection.
    sw.dev_set(Some("screen"), false, Some(Slot::Screen), MOD_CONTROL | MOD_ALT);
    sw.dev_errors(Slot::Snip, Some("Win+Shift+A is already used by another app. Pick another shortcut."));
    let px = sw.dev_render(g, 700, 330, 96, true).map_err(|e| e.to_string())?;
    save_png(&out.join("s4-recording-error.png"), &px, 700, 330)?;
    sw.dev_errors(Slot::Snip, None);
    sw.dev_set(Some("copyimage"), true, None, Default::default());
    sw.dev_scroll_to(200.0);
    let px = sw.dev_render(g, 700, 420, 96, false).map_err(|e| e.to_string())?;
    save_png(&out.join("s5-focus-ring.png"), &px, 700, 420)?;
    // Narrow and short: scrollbar visible.
    sw.dev_set(None, false, None, Default::default());
    sw.dev_scroll_to(300.0);
    let px = sw.dev_render(g, 560, 480, 96, true).map_err(|e| e.to_string())?;
    save_png(&out.join("s6-narrow-scrolled.png"), &px, 560, 480)?;

    // --- Interaction with synthetic input.
    sw.dev_scroll_to(0.0);
    sw.dev_setup(g, 700, 2000, 96, false);
    let mut edits: Vec<Edit> = Vec::new();
    let click = |sw: &mut SettingsWindow, name: &str| -> Result<Vec<Edit>, String> {
        let r = sw.dev_ctl(name).ok_or(format!("no control {name}"))?;
        let c = r.center();
        let mut e = sw.dev_msg(g, WM_MOUSEMOVE, 0, c.x, c.y);
        e.extend(sw.dev_msg(g, WM_LBUTTONDOWN, 1, c.x, c.y));
        e.extend(sw.dev_msg(g, WM_LBUTTONUP, 0, c.x, c.y));
        Ok(e)
    };
    edits.extend(click(&mut sw, "screenclip")?);
    edits.extend(click(&mut sw, "copyimage")?);
    edits.extend(click(&mut sw, "change")?);
    edits.extend(click(&mut sw, "rec-change")?);
    edits.extend(click(&mut sw, "clear")?);
    // The overlay keys page: a changed key's reset button, then "Reset all" (asks for a
    // second click), then back to the main page.
    edits.extend(click(&mut sw, "overlay-keys")?);
    let px = sw.dev_render(g, 700, 1100, 96, true).map_err(|e| e.to_string())?;
    save_png(&out.join("s8-overlay-keys.png"), &px, 700, 1100)?;
    edits.extend(click(&mut sw, "reset-mode-key")?);
    edits.extend(click(&mut sw, "reset-all")?);
    sw.dev_scroll_to(1e6);
    let px = sw.dev_render(g, 700, 600, 96, false).map_err(|e| e.to_string())?;
    save_png(&out.join("s9-overlay-keys-reset-light.png"), &px, 700, 600)?;
    sw.dev_scroll_to(0.0);
    edits.extend(click(&mut sw, "reset-all")?);
    edits.extend(click(&mut sw, "back")?);
    sw.dev_msg(g, WM_MOUSEMOVE, 0, 1.0, 1.0); // lays the page out again
    if sw.dev_ctl("filename").is_none() {
        return Err("the breadcrumb did not go back to the main page".into());
    }
    // Text box: click at the end, type, Enter commits.
    let r = sw.dev_ctl("filename").ok_or("no text box")?;
    let end = Pt::new(r.x1 - 12.0, r.cy());
    sw.dev_msg(g, WM_LBUTTONDOWN, 1, end.x, end.y);
    sw.dev_msg(g, WM_LBUTTONUP, 0, end.x, end.y);
    for ch in " #{w}".chars() {
        sw.dev_msg(g, WM_CHAR, ch as usize, 0.0, 0.0);
    }
    edits.extend(sw.dev_msg(g, WM_KEYDOWN, VK_RETURN.0 as usize, 0.0, 0.0));
    // Slider: drag the dim thumb to the far right.
    let r = sw.dev_ctl("dim").ok_or("no slider")?;
    sw.dev_msg(g, WM_LBUTTONDOWN, 1, r.x0 + 30.0, r.cy());
    for i in 0..8 {
        sw.dev_msg(g, WM_MOUSEMOVE, 1, r.x0 + 30.0 + i as f32 * 40.0, r.cy());
    }
    edits.extend(sw.dev_msg(g, WM_LBUTTONUP, 0, r.x1 + 50.0, r.cy()));
    // Keyboard: Tab to the first control, then on to the second.
    sw.dev_msg(g, WM_KEYDOWN, VK_TAB.0 as usize, 0.0, 0.0);
    edits.extend(click(&mut sw, "link")?);
    let _ = writeln!(rep, "settings interaction edits: {edits:?}");
    let _ = writeln!(rep, "settings text after typing: {:?}", sw.dev_text());
    let expect = [
        Edit::SetUpScreenclip,
        Edit::Toggle(Field::CopyImage, false),
        Edit::PickFolder(Folder::Screenshots),
        Edit::PickFolder(Folder::Recordings),
        Edit::Hotkey(Slot::Screen, None),
        Edit::Hotkey(Slot::ModeNext, crate::hotkey::parse("Tab").ok()),
        Edit::ResetOverlayKeys,
        Edit::FileName("Snip {date} {time} #{w}".into()),
        Edit::Dim(0.9),
        Edit::OpenConfigFile,
    ];
    if edits != expect {
        return Err(format!("settings interaction: expected {expect:?}"));
    }
    if sw.dev_model().copy_image {
        return Err("toggle did not flip the model".into());
    }
    let px = sw.dev_render(g, 700, 900, 96, false).map_err(|e| e.to_string())?;
    save_png(&out.join("s7-after-interaction.png"), &px, 700, 900)?;
    drop(sw);
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

fn readback(g: &Gfx, bmp: &windows::Win32::Graphics::Direct2D::ID2D1Bitmap1, w: u32, h: u32) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Direct2D::D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR;
    g.render_offscreen(w, h, || unsafe {
        g.ctx.DrawBitmap(bmp, None, 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
    })
    .map_err(|e| e.to_string())
}

fn downscale(px: &[u8], w: u32, h: u32, k: u32) -> Vec<u8> {
    let (nw, nh) = (w / k, h / k);
    let mut out = vec![0u8; (nw * nh * 4) as usize];
    for y in 0..nh {
        for x in 0..nw {
            let s = (((y * k) * w + x * k) * 4) as usize;
            let d = ((y * nw + x) * 4) as usize;
            out[d..d + 3].copy_from_slice(&px[s..s + 3]);
            out[d + 3] = 255;
        }
    }
    out
}

fn interaction(g: &Gfx, ov: &mut Overlay, mon: &crate::capture::Monitor, out: &Path, rep: &mut String) -> Result<(), String> {
    use crate::overlay::Action;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DELETE, VK_ESCAPE, VK_RETURN};
    ov.dev_annots(g, Vec::new());
    ov.dev_scene(None, Pt::new(0.0, 0.0), Tool::Arrow, None, false);
    let a = Pt::new(mon.rect.x0 + 200.0, mon.rect.y0 + 150.0);
    let b = Pt::new(a.x + 640.0, a.y + 360.0);
    let mv = |ov: &mut Overlay, p: Pt| ov.dev_msg(g, WM_MOUSEMOVE, 0, p.x, p.y);
    // Drag out a selection.
    mv(ov, a);
    ov.dev_msg(g, WM_LBUTTONDOWN, 1, a.x, a.y);
    for i in 1..=10 {
        mv(ov, a.lerp(b, i as f32 / 10.0));
    }
    ov.dev_msg(g, WM_LBUTTONUP, 0, b.x, b.y);
    let (sel, n, _) = ov.dev_state();
    let sel = sel.ok_or("drag did not create a selection")?;
    if (sel.w() - 640.0).abs() > 1.0 || (sel.h() - 360.0).abs() > 1.0 {
        return Err(format!("selection has wrong size: {sel:?}"));
    }
    let _ = writeln!(rep, "interaction: selection {sel:?}, annots {n}");
    let at = |fx: f32, fy: f32| Pt::new(sel.x0 + sel.w() * fx, sel.y0 + sel.h() * fy);
    let drag = |ov: &mut Overlay, p: Pt, q: Pt| {
        mv(ov, p);
        ov.dev_msg(g, WM_LBUTTONDOWN, 1, p.x, p.y);
        for i in 1..=8 {
            mv(ov, p.lerp(q, i as f32 / 8.0));
        }
        ov.dev_msg(g, WM_LBUTTONUP, 0, q.x, q.y);
    };
    // Rectangle via keyboard shortcut R.
    ov.dev_msg(g, WM_KEYDOWN, 'R' as usize, 0.0, 0.0);
    drag(ov, at(0.1, 0.2), at(0.45, 0.6));
    // Arrow via A.
    ov.dev_msg(g, WM_KEYDOWN, 'A' as usize, 0.0, 0.0);
    drag(ov, at(0.8, 0.85), at(0.5, 0.45));
    // Step numbers via N (single clicks).
    ov.dev_msg(g, WM_KEYDOWN, 'N' as usize, 0.0, 0.0);
    for f in [0.6, 0.7, 0.8] {
        let p = at(f, 0.15);
        ov.dev_msg(g, WM_LBUTTONDOWN, 1, p.x, p.y);
        ov.dev_msg(g, WM_LBUTTONUP, 0, p.x, p.y);
    }
    // Text via T: click, type, Esc commits.
    ov.dev_msg(g, WM_KEYDOWN, 'T' as usize, 0.0, 0.0);
    let p = at(0.12, 0.8);
    ov.dev_msg(g, WM_LBUTTONDOWN, 1, p.x, p.y);
    ov.dev_msg(g, WM_LBUTTONUP, 0, p.x, p.y);
    for ch in "Typed text".chars() {
        ov.dev_msg(g, WM_CHAR, ch as usize, 0.0, 0.0);
    }
    ov.dev_msg(g, WM_KEYDOWN, VK_ESCAPE.0 as usize, 0.0, 0.0);
    // Drag that text 60 px right / 30 px down with the Text tool, then undo and redo it.
    let b0 = *ov.dev_text_bounds(g).last().ok_or("no text annotation")?;
    let c = b0.center();
    mv(ov, c);
    ov.dev_msg(g, WM_LBUTTONDOWN, 1, c.x, c.y);
    for i in 1..=6 {
        mv(ov, Pt::new(c.x + 10.0 * i as f32, c.y + 5.0 * i as f32));
    }
    ov.dev_msg(g, WM_LBUTTONUP, 0, c.x + 60.0, c.y + 30.0);
    let b1 = *ov.dev_text_bounds(g).last().ok_or("text vanished")?;
    let moved = (b1.x0 - b0.x0, b1.y0 - b0.y0);
    let click = |ov: &mut Overlay, b: crate::overlay::Btn| -> Result<(), String> {
        let r = ov.dev_button(g, b).ok_or(format!("no {b:?} button"))?;
        mv(ov, r.center());
        ov.dev_msg(g, WM_LBUTTONDOWN, 1, r.cx(), r.cy());
        ov.dev_msg(g, WM_LBUTTONUP, 0, r.cx(), r.cy());
        Ok(())
    };
    click(ov, crate::overlay::Btn::Undo)?;
    let b2 = *ov.dev_text_bounds(g).last().ok_or("text vanished on undo")?;
    click(ov, crate::overlay::Btn::Redo)?;
    let b3 = *ov.dev_text_bounds(g).last().ok_or("text vanished on redo")?;
    let _ = writeln!(rep, "interaction: text dragged by {moved:?}; undo -> {:?}, redo -> {:?}", (b2.x0, b2.y0), (b3.x0, b3.y0));
    if (moved.0 - 60.0).abs() > 1.0 || (moved.1 - 30.0).abs() > 1.0 {
        return Err(format!("text moved by {moved:?}, expected (60, 30)"));
    }
    if (b2.x0, b2.y0) != (b0.x0, b0.y0) || (b3.x0, b3.y0) != (b1.x0, b1.y0) {
        return Err("undo/redo did not restore the text position".into());
    }
    // A plain click on it with the Text tool re-opens it for editing; Esc leaves it unchanged.
    mv(ov, b1.center());
    ov.dev_msg(g, WM_LBUTTONDOWN, 1, b1.cx(), b1.cy());
    ov.dev_msg(g, WM_LBUTTONUP, 0, b1.cx(), b1.cy());
    ov.dev_msg(g, WM_KEYDOWN, VK_ESCAPE.0 as usize, 0.0, 0.0);
    if ov.dev_text_bounds(g).len() != 1 {
        return Err("re-editing the text lost or duplicated it".into());
    }
    // Pixelate via B.
    ov.dev_msg(g, WM_KEYDOWN, 'B' as usize, 0.0, 0.0);
    drag(ov, at(0.55, 0.6), at(0.95, 0.75));
    let (_, n, tool) = ov.dev_state();
    let _ = writeln!(rep, "interaction: {n} annotations, tool {tool:?}");
    if n != 7 {
        return Err(format!("expected 7 annotations, got {n}"));
    }
    // The Move tool (V) moves the area, also when grabbed on an annotation.
    // Annotations: rect, arrow, 3 step numbers, text, pixelate.
    let shifted = |r: Rect, d: (f32, f32)| Rect::new(r.x0 + d.0, r.y0 + d.1, r.x1 + d.0, r.y1 + d.1);
    ov.dev_msg(g, WM_KEYDOWN, 'V' as usize, 0.0, 0.0);
    let before = ov.dev_annot_bounds(g);
    drag(ov, at(0.1, 0.4), Pt::new(at(0.1, 0.4).x + 40.0, at(0.1, 0.4).y + 10.0));
    if ov.dev_state().0 != Some(shifted(sel, (40.0, 10.0))) || ov.dev_annot_bounds(g) != before {
        return Err("the Move tool on an annotation did not move the area alone".into());
    }
    drag(ov, Pt::new(at(0.1, 0.4).x + 40.0, at(0.1, 0.4).y + 10.0), at(0.1, 0.4));
    if ov.dev_state().0 != Some(sel) {
        return Err("could not move the area back".into());
    }
    // The Select tool (S): drag an annotation by its drawn line to move it; the others stay.
    ov.dev_msg(g, WM_KEYDOWN, 'S' as usize, 0.0, 0.0);
    for (what, i, from) in [("rectangle edge", 0usize, at(0.1, 0.4)), ("arrow near its tip", 1, at(0.53, 0.49))] {
        let now = ov.dev_annot_bounds(g);
        drag(ov, from, Pt::new(from.x + 30.0, from.y + 20.0));
        let after = ov.dev_annot_bounds(g);
        if after[i] != shifted(now[i], (30.0, 20.0)) || after.iter().enumerate().any(|(j, r)| j != i && *r != now[j]) {
            return Err(format!("dragging the {what} with the Select tool: {:?} -> {:?}", now[i], after[i]));
        }
    }
    // The arrow is selected: its tip grip reshapes it, the other end stays.
    let tip = Pt::new(at(0.5, 0.45).x + 30.0, at(0.5, 0.45).y + 20.0);
    let now = ov.dev_annot_bounds(g);
    drag(ov, tip, Pt::new(tip.x + 20.0, tip.y));
    let after = ov.dev_annot_bounds(g);
    if (after[1].x0 - now[1].x0 - 20.0).abs() > 0.5 || after[1].x1 != now[1].x1 || after[1].y0 != now[1].y0 {
        return Err(format!("dragging the arrow's tip grip: {:?} -> {:?}", now[1], after[1]));
    }
    // Select the rectangle, pull its bottom-right grip; then restyle it with a colour key.
    let edge = Pt::new(at(0.1, 0.4).x + 30.0, at(0.1, 0.4).y + 20.0);
    mv(ov, edge);
    ov.dev_msg(g, WM_LBUTTONDOWN, 1, edge.x, edge.y);
    ov.dev_msg(g, WM_LBUTTONUP, 0, edge.x, edge.y);
    let corner = Pt::new(at(0.45, 0.6).x + 30.0, at(0.45, 0.6).y + 20.0);
    let now = ov.dev_annot_bounds(g);
    drag(ov, corner, Pt::new(corner.x + 10.0, corner.y + 10.0));
    let after = ov.dev_annot_bounds(g);
    if after[0] != Rect::new(now[0].x0, now[0].y0, now[0].x1 + 10.0, now[0].y1 + 10.0) {
        return Err(format!("dragging the rectangle's corner grip: {:?} -> {:?}", now[0], after[0]));
    }
    let looks = ov.dev_annot_looks();
    ov.dev_msg(g, WM_KEYDOWN, '3' as usize, 0.0, 0.0);
    let restyled = ov.dev_annot_looks();
    if restyled[0] == looks[0] || restyled[1..] != looks[1..] {
        return Err("a colour key did not restyle just the selected rectangle".into());
    }
    mv(ov, Pt::new(sel.cx(), sel.y1 - 4.0));
    let crop = Rect::new(sel.x0, sel.y0, sel.x0 + sel.w() * 0.7, sel.y1).round();
    let (px, w, h) = ov.dev_frame(g, crop).map_err(|e| e.to_string())?;
    save_png(&out.join("7b-select.png"), &px, w, h)?;
    // Delete removes the selected step number; undo brings it back.
    let step = at(0.6, 0.15);
    mv(ov, step);
    ov.dev_msg(g, WM_LBUTTONDOWN, 1, step.x, step.y);
    ov.dev_msg(g, WM_LBUTTONUP, 0, step.x, step.y);
    ov.dev_msg(g, WM_KEYDOWN, VK_DELETE.0 as usize, 0.0, 0.0);
    if ov.dev_state().1 != 6 {
        return Err("Delete did not remove the selected step number".into());
    }
    click(ov, crate::overlay::Btn::Undo)?;
    if ov.dev_state().1 != 7 {
        return Err("undo did not bring the deleted step number back".into());
    }
    // A double-click on a text with the Select tool types in it again.
    let tb = *ov.dev_text_bounds(g).last().ok_or("no text")?;
    mv(ov, tb.center());
    ov.dev_msg(g, WM_LBUTTONDOWN, 1, tb.cx(), tb.cy());
    ov.dev_msg(g, WM_LBUTTONUP, 0, tb.cx(), tb.cy());
    ov.dev_msg(g, WM_LBUTTONDBLCLK, 1, tb.cx(), tb.cy());
    ov.dev_msg(g, WM_LBUTTONUP, 0, tb.cx(), tb.cy());
    ov.dev_msg(g, WM_CHAR, '!' as usize, 0.0, 0.0);
    ov.dev_msg(g, WM_KEYDOWN, VK_ESCAPE.0 as usize, 0.0, 0.0);
    if ov.dev_state().1 != 7 || ov.dev_text_bounds(g).last().is_none_or(|b| b.w() <= tb.w()) {
        return Err("double-clicking a text with the Select tool did not let me type in it".into());
    }
    let _ = writeln!(rep, "interaction: Move moves the area only; Select moves, reshapes, restyles, deletes and edits text");
    ov.dev_msg(g, WM_KEYDOWN, 'B' as usize, 0.0, 0.0);
    let crop = sel.inflate(60.0).intersect(&mon.rect).unwrap();
    let crop = Rect::new(crop.x0, crop.y0, crop.x1, (sel.y1 + 110.0).min(mon.rect.y1)).round();
    let (px, w, h) = ov.dev_frame(g, crop).map_err(|e| e.to_string())?;
    save_png(&out.join("7-interaction.png"), &px, w, h)?;
    // Enter = save + copy.
    match ov.dev_msg(g, WM_KEYDOWN, VK_RETURN.0 as usize, 0.0, 0.0) {
        Action::Export { bgra, w, h, copy, .. } => {
            let _ = writeln!(rep, "interaction: Enter exported {w}x{h} copy={copy}");
            if w != 640 || h != 360 || !copy {
                return Err("export has wrong size or mode".into());
            }
            save_png(&out.join("8-exported.png"), &bgra, w, h)?;
        }
        _ => return Err("Enter did not export".into()),
    }
    Ok(())
}

type Backdrop = (windows::Win32::Graphics::Direct2D::ID2D1Bitmap1, u32, u32, i32, i32);

fn record_scenes(
    g: &Gfx,
    ov: &mut Overlay,
    mon: &crate::capture::Monitor,
    monitors: &[crate::capture::Monitor],
    backdrop: &Backdrop,
    out: &Path,
    rep: &mut String,
) -> Result<(), String> {
    use crate::overlay::{Action, Btn};
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_Q, VK_RETURN};
    let (shot, bw, bh, ox, oy) = backdrop;
    let full = readback(g, shot, *bw, *bh)?;
    // The overlay frame (premultiplied, mostly transparent) over the screen it shows through.
    let over = |px: &[u8], crop: Rect| -> Vec<u8> {
        let (w, h) = (crop.w() as usize, crop.h() as usize);
        let mut o = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let b = ((crop.y0 as usize + y) * *bw as usize + crop.x0 as usize + x) * 4;
                let a = px[i + 3] as u32;
                for c in 0..3 {
                    o[i + c] = (px[i + c] as u32 + full[b + c] as u32 * (255 - a) / 255).min(255) as u8;
                }
                o[i + 3] = 255;
            }
        }
        o
    };
    let s = mon.scale;
    ov.dev_record();
    ov.dev_annots(g, Vec::new());
    // The mode bar while picking: the toggle shows Record.
    ov.dev_scene(None, Pt::new(mon.rect.cx(), mon.rect.cy()), Tool::Arrow, Some(Btn::Snip), false);
    if let Some((bar, _)) = ov.dev_mode_bar(g) {
        let crop = Rect::new(bar.x0 - 40.0 * s, bar.y0 - 10.0 * s, bar.x1 + 40.0 * s, bar.y1 + 20.0 * s).intersect(&mon.rect).unwrap().round();
        let (px, w, h) = ov.dev_frame(g, crop).map_err(|e| e.to_string())?;
        save_png(&out.join("r0-record-mode-bar.png"), &over(&px, crop), w, h)?;
    }
    let sel = Rect::xywh((mon.rect.cx() - 380.0 * s).round(), (mon.rect.cy() - 220.0 * s).round(), (760.0 * s).round(), (400.0 * s).round());
    ov.dev_scene(Some(sel), Pt::new(sel.cx(), sel.cy()), Tool::Arrow, Some(Btn::RecStart), false);
    let crop = Rect::new(sel.x0 - 80.0 * s, sel.y0 - 60.0 * s, sel.x1 + 80.0 * s, sel.y1 + 130.0 * s).intersect(&mon.rect).unwrap().round();
    let (px, w, h) = ov.dev_frame(g, crop).map_err(|e| e.to_string())?;
    save_png(&out.join("r1-record-ready.png"), &over(&px, crop), w, h)?;
    ov.dev_scene(Some(sel), Pt::new(sel.cx(), sel.cy()), Tool::Arrow, Some(Btn::FpsOpt(60)), true);
    let crop = Rect::new(sel.x0, sel.y1 - 40.0 * s, sel.x1, sel.y1 + 200.0 * s).intersect(&mon.rect).unwrap().round();
    let (px, w, h) = ov.dev_frame(g, crop).map_err(|e| e.to_string())?;
    save_png(&out.join("r2-record-fps.png"), &over(&px, crop), w, h)?;

    // Tool keys do nothing; Enter starts recording the area (screen coordinates).
    ov.dev_scene(Some(sel), Pt::new(sel.cx(), sel.cy()), Tool::Arrow, None, false);
    ov.dev_msg(g, WM_KEYDOWN, VK_Q.0 as usize, sel.cx(), sel.cy()); // the pen, rebound above
    if ov.dev_state().2 != Tool::Arrow {
        return Err("a tool key changed the tool in record mode".into());
    }
    match ov.dev_msg(g, WM_KEYDOWN, VK_RETURN.0 as usize, sel.cx(), sel.cy()) {
        Action::Record { region, monitor, fps, scale, .. } => {
            let want = sel.offset(*ox as f32, *oy as f32);
            if region != want || monitor.intersect(&region) != Some(region) {
                return Err(format!("Enter recorded {region:?} on {monitor:?}, expected {want:?}"));
            }
            let _ = writeln!(rep, "record mode: Enter -> record {region:?} on monitor {monitor:?} at {fps} fps, scale {scale}");
        }
        _ => return Err("Enter did not start recording".into()),
    }
    // A drag across a monitor edge stays on the monitor it started on.
    if let Some(other) = monitors.iter().find(|m| m.rect != mon.rect) {
        let a = Pt::new(mon.rect.cx(), mon.rect.cy());
        let b = other.rect.center();
        ov.dev_scene(None, a, Tool::Arrow, None, false);
        ov.dev_msg(g, WM_LBUTTONDOWN, 1, a.x, a.y);
        ov.dev_msg(g, WM_MOUSEMOVE, 1, b.x, b.y);
        ov.dev_msg(g, WM_LBUTTONUP, 0, b.x, b.y);
        let sel = ov.dev_state().0.ok_or("drag across monitors selected nothing")?;
        if sel.intersect(&mon.rect) != Some(sel) {
            return Err(format!("record selection {sel:?} left its monitor {:?}", mon.rect));
        }
        let _ = writeln!(rep, "record mode: drag towards another monitor stays on its own: {sel:?}");
    }
    // The Start / stop key pressed mid-drag starts recording the area being dragged.
    let a = Pt::new(mon.rect.x0 + 100.0 * s, mon.rect.y0 + 120.0 * s);
    let b = Pt::new(a.x + 300.0 * s, a.y + 200.0 * s);
    ov.dev_scene(None, a, Tool::Arrow, None, false);
    ov.dev_msg(g, WM_LBUTTONDOWN, 1, a.x, a.y);
    ov.dev_msg(g, WM_MOUSEMOVE, 1, b.x, b.y);
    match ov.record_now() {
        Action::Record { region, .. } if region.w() >= 2.0 => {
            let _ = writeln!(rep, "record mode: Start / stop key mid-drag -> record {region:?}");
        }
        _ => return Err("the Start / stop key mid-drag did not start recording".into()),
    }

    // The recording bar: recording, paused, discard confirmation, 200% with hover.
    for (name, scale, paused, confirm, hover, ms, bytes) in [
        ("r3-recbar.png", s, false, false, false, 12_400u64, 14_890_000u64),
        ("r4-recbar-paused.png", s, true, false, false, 12_400, 14_890_000),
        ("r5-recbar-discard.png", s, false, true, false, 12_400, 14_890_000),
        ("r6-recbar-200.png", 2.0, false, false, true, 3_723_000, 1_610_612_736),
    ] {
        let (px, w, h) = crate::recbar::RecUi::dev_render(g, scale, paused, confirm, hover, ms, bytes).map_err(|e| e.to_string())?;
        save_png(&out.join(name), &px, w, h)?;
    }
    Ok(())
}

/// A 1280×720 crop of the screen, 6 s at 10 fps: a box moves across and the cursor (a
/// synthetic color arrow) follows it. Exercises the stream, the filmstrip and the cursor.
fn synthetic_recording(full: &[u8], bw: u32, mon: &crate::capture::Monitor) -> Result<crate::recfile::Recording, String> {
    use crate::recfile::{Codec, Cursor, CursorShape, Writer};
    let (w, h) = (1280usize, 720usize);
    let (x0, y0) = ((mon.rect.cx() as usize).saturating_sub(w / 2), (mon.rect.cy() as usize).saturating_sub(h / 2));
    let mut base = vec![0u8; w * h * 4];
    for y in 0..h {
        let s = ((y0 + y) * bw as usize + x0) * 4;
        base[y * w * 4..(y + 1) * w * 4].copy_from_slice(&full[s..s + w * 4]);
    }
    let path = std::env::temp_dir().join(format!("clack-dev-editor-{}.clkr", std::process::id()));
    let mut wr = Writer::create(&path, w, h, Codec::Auto).map_err(|e| e.to_string())?;
    // 12×19 arrow: white with a black edge, transparent outside.
    let (cw, ch) = (12u32, 19u32);
    let mut data = vec![0u8; (cw * ch * 4) as usize];
    for y in 0..ch {
        let edge = (y * cw / ch).min(cw - 1);
        for x in 0..=edge {
            let o = ((y * cw + x) * 4) as usize;
            let border = x == 0 || x == edge || y == ch - 1;
            let v = if border { 0 } else { 255 };
            data[o..o + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    let shape = wr.add_shape(CursorShape { kind: 2, w: cw, h: ch, pitch: cw * 4, hot_x: 0, hot_y: 0, data }).map_err(|e| e.to_string())?;
    for k in 0..60usize {
        let mut f = base.clone();
        let bx = 80 + k * 18;
        for y in 300..380 {
            for x in bx..bx + 120 {
                let o = (y * w + x) * 4;
                f[o..o + 4].copy_from_slice(&[0xF1, 0x66, 0x63, 255]);
            }
        }
        let cursor = Cursor { x: (bx + 100) as i32, y: 360, visible: true, shape };
        wr.push(k as u64 * 100_000, &f, None, cursor, false).map_err(|e| e.to_string())?;
    }
    // A click just before the editor scenes' 2.4 s, where the cursor is then.
    wr.add_click(crate::recfile::Click { t_us: 2_300_000, x: 80 + 24 * 18 + 100, y: 360, secondary: false });
    wr.finish(6_000_000).map_err(|e| e.to_string())
}

fn editor_scenes(
    g: &Gfx,
    hwnd: windows::Win32::Foundation::HWND,
    mon: &crate::capture::Monitor,
    backdrop: &Backdrop,
    out: &Path,
    rep: &mut String,
) -> Result<(), String> {
    use crate::editor::model::Format;
    use crate::editor::Editor;
    let (shot, bw, bh, _, _) = backdrop;
    let full = readback(g, shot, *bw, *bh)?;
    let rec = std::sync::Arc::new(synthetic_recording(&full, *bw, mon)?);
    let _ = writeln!(rep, "editor: synthetic recording {}x{}, {} frames, {} KB", rec.w, rec.h, rec.frames.len(), rec.bytes / 1024);
    let mut ed = Editor::dev_new(g, hwnd, rec.clone(), 1.0, 96).map_err(|e| e.to_string())?;
    ed.dev_model().seek(2_400_000, 0);
    let t = Instant::now();
    let px = ed.dev_render(g, 1280, 800, 96, true).map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "editor: first render (thumbnails, preview, draw) {:.1} ms", ms(t));
    save_png(&out.join("e1-editor.png"), &px, 1280, 800)?;
    {
        let m = ed.dev_model();
        m.set_trim_in(1_100_000, 0);
        m.set_trim_out(5_200_000, 0);
        m.seek(3_700_000, 0);
        m.format = Format::Mp4;
    }
    ed.dev_state(Some("trim-out"), None, false, g);
    save_png(&out.join("e2-editor-trim-mp4.png"), &ed.dev_render(g, 1280, 800, 96, true).map_err(|e| e.to_string())?, 1280, 800)?;
    ed.dev_state(None, Some("fps"), false, g);
    save_png(&out.join("e3-editor-fps-menu.png"), &ed.dev_render(g, 1280, 800, 96, true).map_err(|e| e.to_string())?, 1280, 800)?;
    ed.dev_model().format = Format::Gif;
    ed.dev_state(None, Some("size"), false, g);
    save_png(&out.join("e4-editor-size-menu.png"), &ed.dev_render(g, 1280, 800, 96, true).map_err(|e| e.to_string())?, 1280, 800)?;
    ed.dev_state(None, None, true, g);
    save_png(&out.join("e5-editor-confirm.png"), &ed.dev_render(g, 1280, 800, 96, true).map_err(|e| e.to_string())?, 1280, 800)?;
    ed.dev_state(Some("play"), None, false, g);
    let (w, h) = (1500u32, 1000u32);
    save_png(&out.join("e6-editor-light-150.png"), &ed.dev_render(g, w, h, 144, false).map_err(|e| e.to_string())?, w, h)?;
    // Export: the GIF made (its size shows), a Copy waiting at 42 %, the size being estimated.
    ed.dev_state(None, None, false, g);
    ed.dev_model().format = Format::Gif;
    let t = Instant::now();
    let (bytes, n) = ed.dev_encode()?;
    let _ = writeln!(rep, "editor: GIF for the current choices {} KB, {n} frames, {:.0} ms", bytes / 1024, ms(t));
    save_png(&out.join("e7-editor-gif-ready.png"), &ed.dev_render(g, 1280, 800, 96, true).map_err(|e| e.to_string())?, 1280, 800)?;
    ed.dev_export_progress(Some(true), 0.42, 300_000);
    save_png(&out.join("e8-editor-copying.png"), &ed.dev_render(g, 1280, 800, 96, true).map_err(|e| e.to_string())?, 1280, 800)?;
    ed.dev_export_progress(None, 0.3, 120_000);
    save_png(&out.join("e9-editor-estimating-light.png"), &ed.dev_render(g, 1280, 800, 96, false).map_err(|e| e.to_string())?, 1280, 800)?;
    // Playback through the whole recording, frame by frame (what the editor does while playing).
    let t = Instant::now();
    let frames = {
        let m = ed.dev_model();
        m.set_trim_in(0, 0);
        m.set_trim_out(u64::MAX, 0);
        m.frames()
    };
    for i in 0..frames {
        let tt = i as u64 * 100_000;
        ed.dev_model().seek(tt, 0);
        ed.dev_render(g, 1280, 800, 96, true).map_err(|e| e.to_string())?;
    }
    let _ = writeln!(rep, "editor: {frames} frames rendered in sequence, {:.2} ms per frame (preview update + full draw + readback)", ms(t) / frames as f64);
    drop(ed); // its surface holds the window
    editor_export_flow(g, hwnd, rec, rep)

}

/// The background export through the message queue, as in the app (the window is never
/// shown): choices settle → timer → job → news → size shown; Save then hands the file over
/// at once. Then a Copy asked for right after a change waits for the file and gets it.
fn editor_export_flow(g: &Gfx, hwnd: windows::Win32::Foundation::HWND, rec: std::sync::Arc<crate::recfile::Recording>, rep: &mut String) -> Result<(), String> {
    use crate::editor::{EditorAction, Editor, WM_EXPORT_NEWS};
    let mut ed = Editor::dev_new(g, hwnd, rec, 1.0, 96).map_err(|e| e.to_string())?;
    // Pumps the editor's timer and news messages until `done` or 10 s; returns an export
    // handed over meanwhile.
    let pump = |ed: &mut Editor, done: &dyn Fn(&Editor) -> bool| -> Result<Option<(usize, bool)>, String> {
        let t = Instant::now();
        while t.elapsed().as_secs() < 10 {
            let mut msg = MSG::default();
            if unsafe { PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == WM_TIMER || msg.message == WM_EXPORT_NEWS {
                    if let (_, EditorAction::Export(x)) = ed.handle(g, msg.message, msg.wParam, msg.lParam) {
                        return Ok(Some((x.bytes.len(), x.copy)));
                    }
                }
                continue;
            }
            if done(ed) {
                return Ok(None);
            }
            unsafe {
                let _ = MsgWaitForMultipleObjects(None, false, 20, QS_ALLINPUT);
            }
        }
        Err(format!("export flow: timed out ({})", ed.dev_status()))
    };
    let t = Instant::now();
    ed.dev_sync();
    let first = ed.dev_status();
    pump(&mut ed, &|e: &Editor| !e.dev_status().starts_with('≈') && (e.dev_status().ends_with(" KB") || e.dev_status().ends_with(" MB")))?;
    let size = ed.dev_status();
    let _ = writeln!(rep, "editor export flow: \"{first}\" → \"{size}\" in {:.0} ms (incl. the {} ms settle delay)", ms(t), 400);
    match ed.dev_request(false) {
        Some((n, false)) => {
            let _ = writeln!(rep, "editor export flow: Save hands over {n} bytes at once");
        }
        _ => return Err("export flow: Save didn't hand over the made file".into()),
    }
    ed.dev_model().gif_fps = 10;
    ed.dev_sync();
    if ed.dev_request(true).is_some() {
        return Err("export flow: Copy after a change used the old file".into());
    }
    let waiting = ed.dev_status();
    let t = Instant::now();
    match pump(&mut ed, &|_: &Editor| false)? {
        Some((n, true)) => {
            let _ = writeln!(rep, "editor export flow: Copy right after a change (\"{waiting}\") got {n} bytes after {:.0} ms", ms(t));
        }
        _ => return Err("export flow: the waiting Copy never got its file".into()),
    }
    // MP4: the background job through Media Foundation, then Copy hands it over at once.
    ed.dev_model().format = crate::editor::model::Format::Mp4;
    ed.dev_sync();
    let t = Instant::now();
    pump(&mut ed, &|e: &Editor| !e.dev_status().starts_with('≈') && (e.dev_status().ends_with(" KB") || e.dev_status().ends_with(" MB")))?;
    let size = ed.dev_status();
    match ed.dev_request(true) {
        Some((n, true)) => {
            let _ = writeln!(rep, "editor export flow: MP4 \"{size}\" ({n} bytes) {:.0} ms after the change; Copy hands it over at once", ms(t));
        }
        other => return Err(format!("export flow: Copy didn't hand over the made MP4 (status \"{size}\", got {other:?}, now \"{}\")", ed.dev_status())),
    }
    Ok(())
}

/// `--dev-editor-bench <dir>`: editor playback cost, headless. Synthetic recordings from the
/// real screen (small UI changes; 1080p scrolling; the whole ultrawide panning), shown in an
/// editor sized as it would open on a 5120×1440 monitor; per frame: decode, upload, draw (CPU)
/// and GPU time, with the preview scaled high-quality (as now) and bilinear.
pub fn editor_bench(out: &Path) -> i32 {
    let mut rep = String::new();
    let r = editor_bench_run(&mut rep);
    if let Err(e) = &r {
        let _ = writeln!(rep, "FAILED: {e}");
    }
    let _ = std::fs::create_dir_all(out);
    let _ = std::fs::write(out.join("editor-bench.txt"), &rep);
    if r.is_ok() {
        0
    } else {
        1
    }
}

fn editor_bench_run(rep: &mut String) -> Result<(), String> {
    use crate::editor::Editor;
    use crate::recfile::{Codec, Cursor, Writer};
    use windows::Win32::Graphics::Direct2D::{D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_INTERPOLATION_MODE_LINEAR};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let g = Gfx::new().map_err(|e| e.to_string())?;
    let hwnd = unsafe {
        CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW, w!("STATIC"), w!("Clack dev"), WS_POPUP, 0, 0, 8, 8, None, None, None, None).map_err(|e| e.to_string())?
    };
    let mut dup = crate::capture::Duplicator::default();
    let cap = Capture::grab(&g, &mut dup, false).map_err(|e| e.to_string())?;
    let full = readback(&g, &cap.shot, cap.width, cap.height)?;
    let (fw, fh) = (cap.width as usize, cap.height as usize);
    let crop = |w: usize, h: usize| -> Vec<u8> {
        let mut v = vec![0u8; w * h * 4];
        for y in 0..h.min(fh) {
            let n = w.min(fw) * 4;
            v[y * w * 4..y * w * 4 + n].copy_from_slice(&full[y * fw * 4..y * fw * 4 + n]);
        }
        v
    };
    // (name, w, h, generator, window w, window h)
    let cases: [(&str, usize, usize, Gen); 3] = [("1280x720 UI, small changes", 1280, 720, gen_typing), ("1920x1080 scrolling", 1920, 1080, gen_scroll), ("5120x1440 whole monitor panning", 5120, 1440, gen_pan)];
    for (name, w, h, gen) in cases {
        let base = crop(w, h);
        let path = std::env::temp_dir().join(format!("clack-editor-bench-{}.clkr", std::process::id()));
        let mut wr = Writer::create(&path, w, h, Codec::Auto).map_err(|e| e.to_string())?;
        let mut f = base.clone();
        let frames = 90usize;
        for k in 0..frames {
            if k > 0 {
                gen(k, &mut f, &base, w, h, (0, 0, w, h));
            }
            wr.push(k as u64 * 33_333, &f, None, Cursor::default(), false).map_err(|e| e.to_string())?;
        }
        let rec = std::sync::Arc::new(wr.finish(frames as u64 * 33_333).map_err(|e| e.to_string())?);
        let keys = rec.frames.iter().filter(|e| e.key).count();
        // Window as it would open on the ultrawide (5120x1392 work area, 100%).
        let (ww, wh) = (((w + 52) as f32).clamp(720.0, 5120.0 * 0.86) as u32, ((h + 302) as f32).clamp(520.0, 1392.0 * 0.88) as u32);
        let t = Instant::now();
        let mut ed = Editor::dev_new(&g, hwnd, rec.clone(), 1.0, 96).map_err(|e| e.to_string())?;
        let n = ed.dev_wait_thumbs(&g);
        let _ = writeln!(rep, "\n== {name}: {frames} frames, {keys} keys, {} KB; window {ww}x{wh}; filmstrip ({n} thumbs) {:.0} ms", rec.bytes / 1024, ms(t));
        let target = g.target_bitmap(ww, wh).map_err(|e| e.to_string())?;
        for (label, interp) in [("high-quality cubic", Some(D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC)), ("bilinear", Some(D2D1_INTERPOLATION_MODE_LINEAR))] {
            let (mut dec, mut up, mut draw, mut gpu, mut total) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for i in 0..frames {
                ed.dev_model().seek(i as u64 * 33_333 + 1, 0);
                let (a, b, c, d) = ed.dev_frame_timed(&g, &target, ww, wh, interp).map_err(|e| e.to_string())?;
                dec.push(a);
                up.push(b);
                draw.push(c);
                gpu.push(d);
                total.push(a + b + c + d);
            }
            let _ = writeln!(
                rep,
                "   {label:<18} per frame p50 / p95 / max: total {:.1} / {:.1} / {:.1} ms; decode {:.1} / {:.1}, upload {:.1} / {:.1}, draw {:.1} / {:.1}, gpu {:.1} / {:.1}",
                pct(&mut total, 0.5),
                pct(&mut total, 0.95),
                pct(&mut total, 1.0),
                pct(&mut dec, 0.5),
                pct(&mut dec, 0.95),
                pct(&mut up, 0.5),
                pct(&mut up, 0.95),
                pct(&mut draw, 0.5),
                pct(&mut draw, 0.95),
                pct(&mut gpu, 0.5),
                pct(&mut gpu, 0.95),
            );
        }
        // Loop back to the start (a seek backwards).
        ed.dev_model().seek(0, 0);
        let (a, b, c, d) = ed.dev_frame_timed(&g, &target, ww, wh, None).map_err(|e| e.to_string())?;
        let _ = writeln!(rep, "   loop to start: decode {a:.1}, upload {b:.1}, draw {c:.1}, gpu {d:.1} ms");
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

/// `--dev-editor-live <dir>`: opens the real editor window on every monitor in turn with a
/// synthetic recording (light: a box moving over a 1280×720 screen crop; heavy: 1920×1080
/// scrolling, 30 fps), plays it for 4 s presenting on change (current) and 4 s presenting on
/// every refresh (old), and reports presents per second, intervals, work and present times
/// and dropped frames. **Shows windows and takes focus: ask the owner first.**
pub fn editor_live(out: &Path) -> i32 {
    let mut rep = String::new();
    let r = editor_live_run(&mut rep);
    if let Err(e) = &r {
        let _ = writeln!(rep, "FAILED: {e}");
    }
    let _ = std::fs::create_dir_all(out);
    let _ = std::fs::write(out.join("editor-live.txt"), &rep);
    if r.is_ok() {
        0
    } else {
        1
    }
}

thread_local! {
    /// The live benchmark's editor, so its window procedure can forward to it (as the app does).
    static LIVE: std::cell::RefCell<Option<(std::rc::Rc<Gfx>, crate::editor::Editor)>> = const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn live_editor_proc(hwnd: windows::Win32::Foundation::HWND, msg: u32, wp: windows::Win32::Foundation::WPARAM, lp: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT {
    let r = LIVE.with(|c| {
        let mut b = c.try_borrow_mut().ok()?;
        let (g, e) = b.as_mut()?;
        if e.hwnd() != hwnd {
            return None;
        }
        e.handle(g, msg, wp, lp).0
    });
    match r {
        Some(r) => r,
        None => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn with_live<R>(f: impl FnOnce(&mut crate::editor::Editor) -> R) -> Option<R> {
    LIVE.with(|c| c.borrow_mut().as_mut().map(|(_, e)| f(e)))
}

fn editor_live_run(rep: &mut String) -> Result<(), String> {
    use crate::editor::{self, Editor};
    use crate::recfile::{Codec, Cursor, Writer};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let g = std::rc::Rc::new(Gfx::new().map_err(|e| e.to_string())?);
    let hinst: windows::Win32::Foundation::HINSTANCE = unsafe { GetModuleHandleW(None).map_err(|e| e.to_string())?.into() };
    let class = w!("clack.dev-editor");
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(live_editor_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
    let mut dup = crate::capture::Duplicator::default();
    let cap = Capture::grab(&g, &mut dup, false).map_err(|e| e.to_string())?;
    let full = readback(&g, &cap.shot, cap.width, cap.height)?;
    let primary = cap.monitor_at(Pt::new(-cap.origin_x as f32 + 10.0, -cap.origin_y as f32 + 10.0));
    let light = std::sync::Arc::new(synthetic_recording(&full, cap.width, &primary)?);
    let heavy = {
        let (w, h, fw) = (1920usize, 1080usize, cap.width as usize);
        let mut base = vec![0u8; w * h * 4];
        for y in 0..h.min(cap.height as usize) {
            base[y * w * 4..(y + 1) * w * 4].copy_from_slice(&full[y * fw * 4..y * fw * 4 + w * 4]);
        }
        let path = std::env::temp_dir().join(format!("clack-editor-live-{}.clkr", std::process::id()));
        let mut wr = Writer::create(&path, w, h, Codec::Auto).map_err(|e| e.to_string())?;
        let mut f = base.clone();
        for k in 0..150usize {
            if k > 0 {
                gen_scroll(k, &mut f, &base, w, h, (0, 0, w, h));
            }
            wr.push(k as u64 * 33_333, &f, None, Cursor::default(), false).map_err(|e| e.to_string())?;
        }
        std::sync::Arc::new(wr.finish(150 * 33_333).map_err(|e| e.to_string())?)
    };
    let (ox, oy) = (cap.origin_x as f32, cap.origin_y as f32);
    for (mi, m) in cap.monitors.iter().enumerate() {
        let work = m.work.offset(ox, oy);
        for (rname, rec) in [("light 1280x720 box", &light), ("heavy 1920x1080 scrolling", &heavy)] {
            let hwnd = editor::create_window(class, hinst).map_err(|e| e.to_string())?;
            let mut ed = Editor::open(&g, hwnd, rec.clone(), work, m.scale, &crate::config::UiState::default()).map_err(|e| e.to_string())?;
            ed.dev_wait_thumbs(&g);
            LIVE.with(|c| *c.borrow_mut() = Some((g.clone(), ed)));
            for always in [false, true] {
                with_live(|e| {
                    e.dev_always_present = always;
                    e.dev_play();
                });
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false);
                }
                // Playback runs only through the message loop, exactly as in the app: WM_PAINT
                // draws (or waits for the display) and asks for the next one.
                let (mut work_ms, mut present_ms, mut intervals) = (Vec::new(), Vec::new(), Vec::new());
                let (mut presents, mut passes) = (0usize, 0usize);
                let mut shown: Vec<usize> = Vec::new();
                let mut last_present: Option<Instant> = None;
                let t = Instant::now();
                while t.elapsed().as_millis() < 4000 {
                    let mut msg = MSG::default();
                    let got = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() };
                    if !got {
                        unsafe {
                            let _ = MsgWaitForMultipleObjects(None, false, 50, QS_ALLINPUT);
                        }
                        continue;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    if msg.message != WM_PAINT || msg.hwnd != hwnd {
                        continue;
                    }
                    passes += 1;
                    let (presented, wk, pr, idx) = with_live(|e| (e.timing.0, e.timing.1, e.timing.2, e.dev_frame_index())).unwrap_or_default();
                    if presented {
                        presents += 1;
                        work_ms.push(wk);
                        present_ms.push(pr);
                        let now = Instant::now();
                        if let Some(l) = last_present {
                            intervals.push((now - l).as_secs_f64() * 1000.0);
                        }
                        last_present = Some(now);
                        if shown.last() != Some(&idx) {
                            shown.push(idx);
                        }
                    }
                }
                with_live(|e| e.dev_pause());
                // Frames due in 4 s at 30 fps (looping) vs distinct frames that reached the screen.
                let due = (4.0 * rec.frames.len() as f64 / (rec.end_us as f64 / 1e6)).round() as usize;
                let _ = writeln!(
                    rep,
                    "monitor #{mi} ({}x{} @{}), {rname}, {}: {presents} presents / {passes} paints in 4 s; frames shown {} of ~{due}; interval p50 {:.1} / p95 {:.1} / max {:.1} ms; work p50 {:.1} / p95 {:.1}; present p50 {:.1} / p95 {:.1} / max {:.1} ms",
                    m.rect.w(),
                    m.rect.h(),
                    m.scale,
                    if always { "present every pass (old)" } else { "present on change (new)" },
                    shown.len(),
                    pct(&mut intervals, 0.5),
                    pct(&mut intervals, 0.95),
                    pct(&mut intervals, 1.0),
                    pct(&mut work_ms, 0.5),
                    pct(&mut work_ms, 0.95),
                    pct(&mut present_ms, 0.5),
                    pct(&mut present_ms, 0.95),
                    pct(&mut present_ms, 1.0),
                );
            }
            if let Some((_, mut e)) = LIVE.with(|c| c.borrow_mut().take()) {
                e.destroy();
            }
            pump();
        }
    }
    Ok(())
}

/// `--dev-shot <file.png>`: captures the screen (1/4 scale) — used to check the live overlay.
pub fn shot(path: &Path) -> i32 {
    let run = || -> Result<(), String> {
        let g = Gfx::new().map_err(|e| e.to_string())?;
        let mut dup = crate::capture::Duplicator::default();
        let cap = Capture::grab(&g, &mut dup, false).map_err(|e| e.to_string())?;
        let px = readback(&g, &cap.shot, cap.width, cap.height)?;
        save_png(path, &downscale(&px, cap.width, cap.height, 4), cap.width / 4, cap.height / 4)
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            let _ = std::fs::write(path.with_extension("err.txt"), e);
            1
        }
    }
}

/// `--dev-overlay-bench <dir>`: shows the real overlay on every monitor for a few seconds
/// and drives it with synthetic messages (the real mouse is not touched): a cursor sweep
/// across each monitor with the magnifier, a selection drag, idle frames. Writes per-phase
/// frame timings to `<dir>\overlay-bench.txt`.
pub fn overlay_bench(out: &Path) -> i32 {
    let mut rep = String::new();
    let r = overlay_bench_run(&mut rep);
    if let Err(e) = &r {
        let _ = writeln!(rep, "FAILED: {e}");
    }
    let _ = std::fs::create_dir_all(out);
    let _ = std::fs::write(out.join("overlay-bench.txt"), &rep);
    if r.is_ok() {
        0
    } else {
        1
    }
}

fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_PAINT {
                let _ = windows::Win32::Graphics::Gdi::ValidateRect(Some(msg.hwnd), None);
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn overlay_bench_run(rep: &mut String) -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let g = Gfx::new().map_err(|e| e.to_string())?;
    let mut dup = crate::capture::Duplicator::default();
    dup.warm(&g);
    let mut ov = crate::overlay::Overlay::dev_live(&g).map_err(|e| e.to_string())?;
    ov.set_keys(default_keys());
    let cfg = crate::config::Config { magnifier: true, ..Default::default() };
    let t = Instant::now();
    let cap = Capture::grab(&g, &mut dup, true).map_err(|e| e.to_string())?;
    let monitors = cap.monitors.clone();
    let (ox, oy) = (cap.origin_x as f32, cap.origin_y as f32);
    let t_cap = ms(t);
    let t = Instant::now();
    ov.begin(&g, cap, &cfg).map_err(|e| e.to_string())?;
    let _ = writeln!(rep, "capture {t_cap:.1} ms, begin (first frame + show) {:.1} ms", ms(t));
    ov.dev_settle();
    pump();

    // (phase, frame times: total per step incl. input, per-screen draw/present)
    let phase = |name: &str, steps: Vec<(u32, usize, Pt)>, ov: &mut crate::overlay::Overlay, rep: &mut String| {
        let mut totals = Vec::new();
        let mut draws = Vec::new();
        let mut presents = Vec::new();
        let mut screens = 0usize;
        let t_phase = Instant::now();
        for (msg, wp, p) in steps {
            let t = Instant::now();
            if msg != 0 {
                ov.dev_input(&g, msg, wp, p);
            }
            let frames = ov.dev_paint(&g);
            screens += frames.len();
            for (_, d, pr) in &frames {
                draws.push(*d);
                presents.push(*pr);
            }
            totals.push(ms(t));
            pump();
        }
        let stat = |v: &mut Vec<f64>| -> String {
            if v.is_empty() {
                return "-".into();
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mean = v.iter().sum::<f64>() / v.len() as f64;
            format!("mean {mean:.2} p50 {:.2} p95 {:.2} max {:.2}", v[v.len() / 2], v[(v.len() * 95 / 100).min(v.len() - 1)], v[v.len() - 1])
        };
        let n = totals.len();
        let _ = writeln!(
            rep,
            "{name}: {n} steps in {:.0} ms ({:.0} steps/s), {screens} screen presents\n    step  {}\n    draw  {}\n    present {}",
            ms(t_phase),
            n as f64 / t_phase.elapsed().as_secs_f64(),
            stat(&mut totals),
            stat(&mut draws),
            stat(&mut presents)
        );
    };

    for (i, m) in monitors.iter().enumerate() {
        let steps: Vec<(u32, usize, Pt)> = (0..90)
            .map(|k| {
                let f = k as f32 / 89.0;
                (WM_MOUSEMOVE, 0, Pt::new(m.rect.x0 + m.rect.w() * (0.1 + 0.8 * f), m.rect.y0 + m.rect.h() * (0.3 + 0.4 * f)))
            })
            .collect();
        phase(&format!("sweep monitor {i} {:?} (magnifier)", m.rect), steps, &mut ov, rep);
    }
    // Selection drag on the primary monitor (the one at screen 0,0).
    let prim = monitors.iter().find(|m| m.rect.contains(Pt::new(1.0 - ox, 1.0 - oy))).copied().unwrap_or(monitors[0]);
    let a = Pt::new(prim.rect.x0 + prim.rect.w() * 0.2, prim.rect.y0 + prim.rect.h() * 0.2);
    let b = Pt::new(prim.rect.x0 + prim.rect.w() * 0.7, prim.rect.y0 + prim.rect.h() * 0.75);
    let mut steps = vec![(WM_MOUSEMOVE, 0, a), (WM_LBUTTONDOWN, 1, a)];
    for k in 1..=80 {
        steps.push((WM_MOUSEMOVE, 1, a.lerp(b, k as f32 / 80.0)));
    }
    steps.push((WM_LBUTTONUP, 0, b));
    phase("selection drag", steps, &mut ov, rep);
    // Hovering over the toolbar area after selecting (toolbar sits under the selection).
    let steps: Vec<(u32, usize, Pt)> = (0..60)
        .map(|k| (WM_MOUSEMOVE, 0, Pt::new(b.x - 400.0 + k as f32 * 13.0, b.y + 40.0)))
        .collect();
    phase("hover along toolbar", steps, &mut ov, rep);
    let steps: Vec<(u32, usize, Pt)> = (0..30).map(|_| (0, 0, b)).collect();
    phase("idle repaint requests", steps, &mut ov, rep);
    ov.dev_hide(&g);
    pump();
    Ok(())
}

/// `--dev-shot-window <file.png>`: full-resolution screenshot of the settings window (as
/// composed on screen, backdrop included). Writes `<file>.txt` with the window state.
pub fn shot_window(path: &Path) -> i32 {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    let run = || -> Result<(), String> {
        let hwnd = unsafe { FindWindowW(w!("clack.settings"), None) }.map_err(|_| "settings window not found".to_string())?;
        let mut r = RECT::default();
        unsafe {
            DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32)
                .map_err(|e| e.to_string())?;
        }
        let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
        let fg = unsafe { GetForegroundWindow() } == hwnd;
        let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
        let _ = std::fs::write(path.with_extension("txt"), format!("rect {r:?} visible {visible} foreground {fg} dpi {dpi}\n"));
        let g = Gfx::new().map_err(|e| e.to_string())?;
        let mut dup = crate::capture::Duplicator::default();
        let cap = Capture::grab(&g, &mut dup, false).map_err(|e| e.to_string())?;
        let px = readback(&g, &cap.shot, cap.width, cap.height)?;
        let (x0, y0) = ((r.left - cap.origin_x).max(0) as usize, (r.top - cap.origin_y).max(0) as usize);
        let (w, h) = (((r.right - r.left) as usize).min(cap.width as usize - x0), ((r.bottom - r.top) as usize).min(cap.height as usize - y0));
        let mut crop = vec![0u8; w * h * 4];
        for y in 0..h {
            let s = ((y0 + y) * cap.width as usize + x0) * 4;
            crop[y * w * 4..(y + 1) * w * 4].copy_from_slice(&px[s..s + w * 4]);
        }
        for p in crop.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
        save_png(path, &crop, w as u32, h as u32)
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            let _ = std::fs::write(path.with_extension("err.txt"), e);
            1
        }
    }
}

/// `--dev-hotkey <combo>`: exit code 0 if the combo is free, 2 if another app owns it.
pub fn hotkey_free(combo: &str) -> i32 {
    use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
    let Ok(hk) = crate::hotkey::parse(combo) else { return 3 };
    unsafe {
        if RegisterHotKey(None, 77, hk.mods, hk.vk).is_ok() {
            let _ = UnregisterHotKey(None, 77);
            0
        } else {
            2
        }
    }
}

/// `--dev-record-bench <dir> [seconds]`: records every monitor headlessly (no window, the
/// screen as it is) with the screen recorder: whole monitor with each codec, then a 1280×720
/// area with a full-region check of every frame. Replays each recording and compares the end
/// with what was captured. Then runs synthetic heavy sequences (scroll, typing, panning
/// video-like area) through the stream writer. Writes `<dir>\record-bench.txt` and PNGs of
/// the first and last frames (real screen content: keep them out of the repo).
pub fn record_bench(out: &Path, secs: f64) -> i32 {
    let mut rep = String::new();
    let r = record_bench_run(out, secs, &mut rep);
    if let Err(e) = &r {
        let _ = writeln!(rep, "FAILED: {e}");
    }
    let _ = std::fs::create_dir_all(out);
    let _ = std::fs::write(out.join("record-bench.txt"), &rep);
    if r.is_ok() {
        0
    } else {
        1
    }
}

fn process_cpu_ms() -> f64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut a, mut b, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe {
        let _ = GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u);
    }
    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 10_000.0;
    t(k) + t(u)
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn record_bench_run(out: &Path, secs: f64, rep: &mut String) -> Result<(), String> {
    use crate::recfile::Codec;
    use windows::Win32::Foundation::RECT;
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let outs = crate::record::outputs();
    let _ = writeln!(rep, "{} monitors, {cores} logical cores, {secs} s per run, max 30 fps", outs.len());
    for (i, o) in outs.iter().enumerate() {
        let r = o.rect;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let _ = writeln!(rep, "\n== monitor #{i}: {w}x{h} at {},{}, rotation {}, {}", r.left, r.top, o.rotation, o.adapter);
        let (sw, sh) = (w.min(1280), h.min(720));
        let (sx, sy) = (r.left + (w - sw) / 2, r.top + (h - sh) / 2);
        let small = RECT { left: sx, top: sy, right: sx + sw, bottom: sy + sh };
        let mut last_full = None;
        let runs = [
            ("whole monitor, auto", r, Codec::Auto, false),
            ("whole monitor, qoi", r, Codec::Qoi, false),
            ("1280x720, auto, verified", small, Codec::Auto, true),
        ];
        for (n, (label, region, codec, verify)) in runs.into_iter().enumerate() {
            let png = (n == 0).then(|| out.join(format!("rec-{i}")));
            let last = record_run(label, region, codec, verify, secs, png.as_deref(), cores, rep)?;
            if png.is_some() {
                last_full = Some(last);
            }
        }
        if let Some(img) = last_full {
            synthetic(&img, w as usize, h as usize, rep)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_run(
    label: &str,
    region: windows::Win32::Foundation::RECT,
    codec: crate::recfile::Codec,
    verify: bool,
    secs: f64,
    png: Option<&Path>,
    cores: usize,
    rep: &mut String,
) -> Result<Vec<u8>, String> {
    use crate::record::{FrameTiming, Recorder, Spec};
    let rec = Recorder::arm(region);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let cpu0 = process_cpu_ms();
    let t = Instant::now();
    rec.start(Spec { region, max_fps: 30, codec, scale: 1.0, verify });
    std::thread::sleep(std::time::Duration::from_secs_f64(secs));
    let o = rec.stop()?;
    let wall = ms(t);
    let cpu = process_cpu_ms() - cpu0;
    let s = &o.stats;
    let (rw, rh) = s.region;
    let _ = writeln!(rep, "-- {label}: {rw}x{rh}");
    let _ = writeln!(
        rep,
        "   setup: device {:.1} ms (before start), duplication {:.1} ms, first frame {:.1} ms after start",
        s.device_ms, s.dup_ms, s.first_frame_ms
    );
    let _ = writeln!(
        rep,
        "   frames: {} acquired ({} with image, {} pointer only), {} unchanged in region, {} written ({} keys), {} without metadata, access lost {}",
        s.acquired, s.image_frames, s.pointer_only, s.unchanged, s.written, s.keys, s.no_metadata, s.access_lost
    );
    let mb = o.rec.bytes as f64 / 1_048_576.0;
    let secs_rec = (o.rec.end_us as f64 / 1e6).max(0.001);
    let _ = writeln!(
        rep,
        "   stream: {mb:.2} MB for {secs_rec:.1} s = {:.2} MB/s; process CPU {:.0}% of one core ({:.1}% of all {cores})",
        mb / secs_rec,
        cpu / wall * 100.0,
        cpu / wall * 100.0 / cores as f64
    );
    if !s.timings.is_empty() {
        let col = |f: fn(&FrameTiming) -> u32| -> Vec<f64> { s.timings.iter().map(|t| f(t) as f64 / 1000.0).collect() };
        let mut total = col(|t| t.gpu_us + t.read_us + t.diff_us + t.encode_us + t.write_us);
        let mut boxes: Vec<f64> = s.timings.iter().map(|t| t.boxes as f64).collect();
        let mut kb: Vec<f64> = s.timings.iter().map(|t| t.bytes as f64 / 1024.0).collect();
        let _ = writeln!(
            rep,
            "   per pixel frame ({}): total p50 {:.2} / p95 {:.2} / max {:.2} ms; p50 gpu {:.2}, read {:.2}, diff {:.2}, encode {:.2}, write {:.2} ms; p50 {} boxes, {:.1} KB",
            s.timings.len(),
            pct(&mut total, 0.5),
            pct(&mut total, 0.95),
            pct(&mut total, 1.0),
            pct(&mut col(|t| t.gpu_us), 0.5),
            pct(&mut col(|t| t.read_us), 0.5),
            pct(&mut col(|t| t.diff_us), 0.5),
            pct(&mut col(|t| t.encode_us), 0.5),
            pct(&mut col(|t| t.write_us), 0.5),
            pct(&mut boxes, 0.5),
            pct(&mut kb, 0.5),
        );
        if let Some(k) = s.timings.iter().find(|t| t.key) {
            let _ = writeln!(
                rep,
                "   key frame: gpu {:.2}, read {:.2}, encode {:.2}, write {:.2} ms, {:.0} KB",
                k.gpu_us as f64 / 1000.0,
                k.read_us as f64 / 1000.0,
                k.encode_us as f64 / 1000.0,
                k.write_us as f64 / 1000.0,
                k.bytes as f64 / 1024.0
            );
        }
    }
    if verify {
        let _ = writeln!(rep, "   verify: {} frames checked against a full read, {} mismatched", s.verify_frames, s.verify_mismatches);
    }
    if let Some(c) = &s.cursor_check {
        let _ = writeln!(rep, "   cursor: {c}");
    }
    if let Some(wn) = &o.warning {
        let _ = writeln!(rep, "   WARNING: {wn}");
    }
    // Replay: the end of the stream must equal what was captured.
    let mut p = crate::recfile::Player::new(&o.rec);
    let n = o.rec.frames.len();
    let t = Instant::now();
    p.seek(n - 1).map_err(|e| e.to_string())?;
    let replay = ms(t);
    let exact = p.canvas == o.last;
    let mut seeks = Vec::new();
    for k in 0..12 {
        let t = Instant::now();
        p.seek((k * 7919) % n).map_err(|e| e.to_string())?;
        seeks.push(ms(t));
    }
    let _ = writeln!(
        rep,
        "   replay of {n} frames {replay:.1} ms, end exact={exact}; random seek p50 {:.2} / max {:.2} ms",
        pct(&mut seeks, 0.5),
        pct(&mut seeks, 1.0)
    );
    if let Some(base) = png {
        let k = (rw.max(rh) as u32).div_ceil(1600).max(1);
        let (dw, dh) = (rw as u32 / k, rh as u32 / k);
        save_png(&base.with_extension("last.png"), &downscale(&o.last, rw as u32, rh as u32, k), dw, dh)?;
        p.seek(0).map_err(|e| e.to_string())?;
        save_png(&base.with_extension("first.png"), &downscale(&p.canvas, rw as u32, rh as u32, k), dw, dh)?;
    }
    if !exact {
        return Err(format!("{label}: replay does not match the captured image"));
    }
    if s.verify_mismatches > 0 {
        return Err(format!("{label}: incremental image differs from a full read"));
    }
    Ok(o.last)
}

type Gen = fn(usize, &mut [u8], &[u8], usize, usize, (usize, usize, usize, usize));

fn gen_scroll(k: usize, f: &mut [u8], src: &[u8], w: usize, h: usize, _: (usize, usize, usize, usize)) {
    for y in 0..h {
        let sy = (y + 9 * k) % h;
        f[y * w * 4..(y + 1) * w * 4].copy_from_slice(&src[sy * w * 4..(sy + 1) * w * 4]);
    }
}

fn gen_typing(k: usize, f: &mut [u8], src: &[u8], w: usize, h: usize, _: (usize, usize, usize, usize)) {
    let (bw, bh) = (10, 16);
    let (dx, dy) = ((100 + 11 * k) % (w - bw), 200 % (h - bh));
    let (sx, sy) = ((k * 37) % (w - bw), (k * 53) % (h - bh));
    for y in 0..bh {
        let d = ((dy + y) * w + dx) * 4;
        let s = ((sy + y) * w + sx) * 4;
        f[d..d + bw * 4].copy_from_slice(&src[s..s + bw * 4]);
    }
}

fn gen_pan(k: usize, f: &mut [u8], src: &[u8], w: usize, h: usize, (ax, ay, aw, ah): (usize, usize, usize, usize)) {
    for y in 0..ah {
        let sy = (ay + y + 7 * k) % h;
        for x in 0..aw {
            let sx = (ax + x + 13 * k) % w;
            let d = ((ay + y) * w + ax + x) * 4;
            let s = (sy * w + sx) * 4;
            f[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
}

/// Stands in for camera video: smooth moving gradients plus sensor-like noise in the area.
fn gen_video(k: usize, f: &mut [u8], _: &[u8], w: usize, _: usize, (ax, ay, aw, ah): (usize, usize, usize, usize)) {
    let mut s = (k as u32).wrapping_mul(0x9E37_79B9) | 1;
    for y in 0..ah {
        for x in 0..aw {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            let n = (s & 7) as usize;
            let g = (x * 255 / aw + k * 3) % 256;
            let b = (y * 255 / ah + k * 2) % 256;
            let d = ((ay + y) * w + ax + x) * 4;
            f[d..d + 4].copy_from_slice(&[((b + n) % 256) as u8, ((g + n) % 256) as u8, (((g + b) / 2 + n) % 256) as u8, 255]);
        }
    }
}

/// Heavy sequences through the stream writer, from a real screen image: the whole monitor
/// scrolling, typing (small changes), and a 1280×720 area panning (stands in for video).
fn synthetic(img: &[u8], w: usize, h: usize, rep: &mut String) -> Result<(), String> {
    use crate::recfile::{Codec, Cursor, Player, Writer};
    let (aw, ah) = (w.min(1280), h.min(720));
    let area = ((w - aw) / 2, (h - ah) / 2, aw, ah);
    let seqs: [(&str, Gen); 4] = [
        ("scroll whole screen", gen_scroll),
        ("typing", gen_typing),
        ("panning 1280x720 area", gen_pan),
        ("noisy video 1280x720", gen_video),
    ];
    let _ = writeln!(rep, "-- synthetic, {w}x{h}, 60 frames each (MB/s as if at 30 fps):");
    for codec in [Codec::Qoi, Codec::Lz4, Codec::Auto] {
        for (name, gen) in seqs.iter() {
            let path = std::env::temp_dir().join(format!("clack-bench-{}.clkr", std::process::id()));
            let mut wr = Writer::create(&path, w, h, codec).map_err(|e| e.to_string())?;
            let mut f = img.to_vec();
            let t = Instant::now();
            let key = wr.push(0, &f, None, Cursor::default(), false).map_err(|e| e.to_string())?;
            let key_ms = ms(t);
            let (mut times, mut bytes) = (Vec::new(), 0usize);
            for k in 1..=60 {
                gen(k, &mut f, img, w, h, area);
                let t = Instant::now();
                let pi = wr.push(k as u64 * 33_333, &f, None, Cursor::default(), false).map_err(|e| e.to_string())?;
                times.push(ms(t));
                bytes += pi.bytes;
            }
            let rec = wr.finish(61 * 33_333).map_err(|e| e.to_string())?;
            let mut p = Player::new(&rec);
            let mut play = Vec::new();
            for i in 0..rec.frames.len() {
                let t = Instant::now();
                p.seek(i).map_err(|e| e.to_string())?;
                play.push(ms(t));
            }
            let exact = p.canvas == f;
            let mut seeks = Vec::new();
            for k in 0..12 {
                let t = Instant::now();
                p.seek((k * 37) % rec.frames.len()).map_err(|e| e.to_string())?;
                seeks.push(ms(t));
            }
            let per = bytes as f64 / 60.0;
            let keys = rec.frames.iter().filter(|e| e.key).count();
            let _ = writeln!(
                rep,
                "   {:<4} {name:<22} key {key_ms:.1} ms {:.0} KB; push p50 {:.2} / p95 {:.2} ms, {:.0} KB/frame = {:.1} MB/s, {keys} keys; play p50 {:.2} ms/frame, seek max {:.1} ms; exact={exact}",
                codec.name(),
                key.bytes as f64 / 1024.0,
                pct(&mut times, 0.5),
                pct(&mut times, 0.95),
                per / 1024.0,
                per * 30.0 / 1_048_576.0,
                pct(&mut play, 0.5),
                pct(&mut seeks, 1.0),
            );
            if !exact {
                return Err(format!("synthetic {name} ({}): replay mismatch", codec.name()));
            }
        }
    }
    Ok(())
}

/// `--dev-exclude-check <dir>`: shows a small magenta box (no focus) on the primary monitor
/// for a few seconds and records the area around it twice: with the box excluded from
/// capture (as the recording bar and border are) and, as a control, without. Counts magenta
/// pixels in each recording. **Shows a window: ask the owner first.**
pub fn exclude_check(out: &Path) -> i32 {
    let mut rep = String::new();
    let r = exclude_check_run(&mut rep);
    if let Err(e) = &r {
        let _ = writeln!(rep, "FAILED: {e}");
    }
    let _ = std::fs::create_dir_all(out);
    let _ = std::fs::write(out.join("exclude-check.txt"), &rep);
    if r.is_ok() {
        0
    } else {
        1
    }
}

fn exclude_check_run(rep: &mut String) -> Result<(), String> {
    use crate::recfile::Codec;
    use crate::record::{Recorder, Spec};
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::CreateSolidBrush;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    let (bw, bh) = (240, 140);
    let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let (x, y) = ((sw - bw) / 2, (sh - bh) / 2);
    let hwnd = unsafe {
        let hinst: windows::Win32::Foundation::HINSTANCE = GetModuleHandleW(None).map_err(|e| e.to_string())?.into();
        let class = w!("clack.dev-exclude");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(dev_plain_proc),
            hInstance: hinst,
            hbrBackground: CreateSolidBrush(COLORREF(0x00FF00FF)),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, class, w!("Clack exclude check"), WS_POPUP, x, y, bw, bh, None, None, Some(hinst), None)
            .map_err(|e| e.to_string())?
    };
    let region = RECT { left: x - 40, top: y - 40, right: x + bw + 40, bottom: y + bh + 40 };
    let mut result = Ok(());
    for (label, affinity) in [("excluded", WDA_EXCLUDEFROMCAPTURE), ("control (not excluded)", WDA_NONE)] {
        unsafe {
            let _ = SetWindowDisplayAffinity(hwnd, affinity);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
        }
        pump();
        std::thread::sleep(std::time::Duration::from_millis(400));
        pump();
        let rec = Recorder::arm(region);
        std::thread::sleep(std::time::Duration::from_millis(300));
        rec.start(Spec { region, max_fps: 30, codec: Codec::Auto, scale: 1.0, verify: false });
        let t = Instant::now();
        while t.elapsed().as_millis() < 1000 {
            pump();
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        let o = rec.stop()?;
        let magenta = o.last.as_chunks::<4>().0.iter().filter(|p| p[2] > 240 && p[1] < 20 && p[0] > 240).count();
        let _ = writeln!(rep, "{label}: {} frames, {magenta} magenta pixels in the last frame (box is {} px)", o.rec.frames.len(), bw * bh);
        if label == "excluded" && magenta > 0 {
            result = Err("an excluded window showed up in the recording".to_string());
        }
        if label != "excluded" && magenta < (bw * bh) as usize / 2 {
            result = Err("control: the box did not show up without exclusion (test is not valid)".to_string());
        }
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    result
}

unsafe extern "system" fn dev_plain_proc(hwnd: windows::Win32::Foundation::HWND, msg: u32, wp: windows::Win32::Foundation::WPARAM, lp: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// `--dev-gif-bench <dir>`: GIF export cost and quality, headless. Synthetic recordings made
/// from a crop of the real screen (typing, scrolling, the whole monitor panning, noisy video;
/// a cursor moving over each), exported as the editor would; reports time, size, frames,
/// exact and dithered frames, and the error of the last frame against the source. Writes each
/// GIF and a PNG of its last frame into `dir` (they show the screen: keep them local).
pub fn gif_bench(out: &Path) -> i32 {
    export_bench(out, false)
}

/// `--dev-mp4-bench <dir>`: the same for MP4 (Media Foundation H.264), decoded back with
/// Media Foundation to check frames and error.
pub fn mp4_bench(out: &Path) -> i32 {
    export_bench(out, true)
}

fn export_bench(out: &Path, mp4: bool) -> i32 {
    let mut rep = String::new();
    let r = export_bench_run(out, &mut rep, mp4);
    if let Err(e) = &r {
        let _ = writeln!(rep, "FAILED: {e}");
    }
    let _ = std::fs::create_dir_all(out);
    let _ = std::fs::write(out.join(if mp4 { "mp4-bench.txt" } else { "gif-bench.txt" }), &rep);
    if r.is_ok() {
        0
    } else {
        1
    }
}

fn export_bench_run(out: &Path, rep: &mut String, mp4: bool) -> Result<(), String> {
    use crate::recexport::{encode_blocking, Spec};
    use crate::recfile::{Codec, Cursor, CursorShape, Writer};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let _ = std::fs::create_dir_all(out);
    let g = Gfx::new().map_err(|e| e.to_string())?;
    let mut dup = crate::capture::Duplicator::default();
    let cap = Capture::grab(&g, &mut dup, false).map_err(|e| e.to_string())?;
    let full = readback(&g, &cap.shot, cap.width, cap.height)?;
    let (fw, fh) = (cap.width as usize, cap.height as usize);
    let crop = |w: usize, h: usize| -> Vec<u8> {
        let mut v = vec![0u8; w * h * 4];
        for y in 0..h.min(fh) {
            let n = w.min(fw) * 4;
            v[y * w * 4..y * w * 4 + n].copy_from_slice(&full[y * fw * 4..y * fw * 4 + n]);
        }
        v
    };
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    let _ = writeln!(rep, "{} export bench, {threads} hardware threads", if mp4 { "MP4" } else { "GIF" });
    let _mf = if mp4 { Some(crate::mp4::Mf::start().map_err(|e| e.to_string())?) } else { None };
    let (pw, ph) = (fw.min(5120), fh.min(1440));
    // (name, w, h, generator, source frames at 30 fps)
    let cases: [(&str, usize, usize, Gen, usize); 4] = [
        ("typing-1280x720", 1280, 720, gen_typing, 300),
        ("scroll-1920x1080", 1920, 1080, gen_scroll, 90),
        ("pan-whole-monitor", pw, ph, gen_pan, 60),
        ("video-1280x720", 1280, 720, gen_video, 90),
    ];
    for (name, w, h, gen, frames) in cases {
        let base = crop(w, h);
        let path = std::env::temp_dir().join(format!("clack-gif-bench-{}.clkr", std::process::id()));
        let mut wr = Writer::create(&path, w, h, Codec::Auto).map_err(|e| e.to_string())?;
        // 12x19 arrow cursor, white with a black edge.
        let (cw, ch) = (12u32, 19u32);
        let mut data = vec![0u8; (cw * ch * 4) as usize];
        for y in 0..ch {
            let edge = (y * cw / ch).min(cw - 1);
            for x in 0..=edge {
                let o = ((y * cw + x) * 4) as usize;
                let v = if x == 0 || x == edge || y == ch - 1 { 0 } else { 255 };
                data[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let shape = wr.add_shape(CursorShape { kind: 2, w: cw, h: ch, pitch: cw * 4, hot_x: 0, hot_y: 0, data }).map_err(|e| e.to_string())?;
        let mut f = base.clone();
        for k in 0..frames {
            if k > 0 {
                gen(k, &mut f, &base, w, h, (0, 0, w, h));
            }
            let cursor = Cursor { x: (40 + k * 7 % (w - 80)) as i32, y: (h / 2 + (k % 40)) as i32, visible: true, shape };
            wr.push(k as u64 * 33_333, &f, None, cursor, false).map_err(|e| e.to_string())?;
        }
        let end = frames as u64 * 33_333;
        let rec = std::sync::Arc::new(wr.finish(end).map_err(|e| e.to_string())?);
        let _ = writeln!(rep, "\n== {name}: {w}x{h}, {frames} frames ({:.1} s), stream {} KB", end as f64 / 1e6, rec.bytes / 1024);
        let runs: [(u32, f32, bool); 3] = if mp4 { [(30, 1.0, true), (30, 0.5, true), (60, 1.0, false)] } else { [(20, 1.0, true), (20, 0.5, true), (30, 1.0, false)] };
        for (fps, k, cursor) in runs {
            let (mut ow, mut oh) = (((w as f32 * k).round() as u32).max(1), ((h as f32 * k).round() as u32).max(1));
            if mp4 {
                // As the editor's model does: at most 4096 wide, even sizes.
                if ow > 4096 {
                    oh = (oh as f32 * 4096.0 / ow as f32).round() as u32;
                    ow = 4096;
                }
                ow &= !1;
                oh &= !1;
            }
            let spec = Spec { t0: 0, t1: end, fps, w: ow, h: oh, cursor, clicks: cursor, mp4 };
            let t = Instant::now();
            let mut first_progress = None;
            let enc = encode_blocking(&rec, spec, &mut |p, _| {
                if first_progress.is_none() && p > 0.0 {
                    first_progress = Some(ms(t));
                }
            })?;
            let took = ms(t);
            // Decode it back: frame count, total delay, last frame against the source.
            let (gw, gh) = (ow as usize, oh as usize);
            let mut canvas = vec![0u8; gw * gh * 4];
            let (mut n, mut delay) = (0usize, 0u32);
            if mp4 {
                let t = Instant::now();
                let frames = crate::mp4::decode(&enc.bytes, gw, gh).map_err(|e| format!("decode: {e}"))?;
                let _ = writeln!(rep, "   (decoded {} frames in {:.0} ms; last at {:.2} s)", frames.len(), ms(t), frames.last().map(|f| f.0 as f64 / 1e7).unwrap_or(0.0));
                n = frames.len();
                delay = (end / 10_000) as u32;
                if let Some((_, px)) = frames.last() {
                    canvas = px.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]).collect();
                }
            }
            let mut opts = gif::DecodeOptions::new();
            opts.set_color_output(gif::ColorOutput::RGBA);
            let mut d = opts.read_info(if mp4 { &[][..] } else { enc.bytes.as_slice() }).ok().filter(|_| !mp4);
            while let Some(fr) = d.as_mut().map(|d| d.read_next_frame()).transpose().map_err(|e| e.to_string())?.flatten() {
                n += 1;
                delay += fr.delay as u32;
                for y in 0..fr.height as usize {
                    for x in 0..fr.width as usize {
                        let s = (y * fr.width as usize + x) * 4;
                        if fr.buffer[s + 3] != 0 {
                            let o = ((fr.top as usize + y) * gw + fr.left as usize + x) * 4;
                            canvas[o..o + 4].copy_from_slice(&fr.buffer[s..s + 4]);
                        }
                    }
                }
            }
            let mut err = String::new();
            if (gw, gh) == (w, h) && !cursor {
                let (mut sum, mut max) = (0u64, 0u8);
                for (a, b) in canvas.as_chunks::<4>().0.iter().zip(f.as_chunks::<4>().0) {
                    for (x, y) in [(a[0], b[2]), (a[1], b[1]), (a[2], b[0])] {
                        let e = x.abs_diff(y);
                        sum += e as u64;
                        max = max.max(e);
                    }
                }
                err = format!("; last frame error mean {:.2} max {max}", sum as f64 / (gw * gh * 3) as f64);
            }
            let label = format!("{fps} fps, {ow}x{oh}{}", if cursor { ", cursor" } else { "" });
            let _ = writeln!(
                rep,
                "   {label:<28} {took:>7.0} ms ({:.1} ms per frame; first progress {:.0} ms): {} KB, {} frames ({} exact, {} dithered), length {:.2} s, {}{err}",
                took / enc.frames.max(1) as f64,
                first_progress.unwrap_or(0.0),
                enc.bytes.len() / 1024,
                enc.frames,
                enc.exact,
                enc.dithered,
                delay as f64 / 100.0,
                enc.encoder,
            );
            if n != enc.frames {
                return Err(format!("{name}: decoded {n} frames, wrote {}", enc.frames));
            }
            let ext = if mp4 { "mp4" } else { "gif" };
            let stem = format!("{ext}-{name}-{fps}fps-{ow}x{oh}");
            let _ = std::fs::write(out.join(format!("{stem}.{ext}")), &enc.bytes);
            let rgba_to_bgra: Vec<u8> = canvas.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]).collect();
            save_png(&out.join(format!("{stem}-last.png")), &rgba_to_bgra, gw as u32, gh as u32)?;
        }
    }
    Ok(())
}

/// Offscreen visual + functional + 4K performance harness for the Image Editor (`--dev-imgedit`).
pub fn imgedit_harness(out: &Path) -> i32 {
    let mut rep = String::new();
    let code = match imgedit_scenes(out, &mut rep) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(rep, "FAILED: {e}");
            1
        }
    };
    let _ = std::fs::create_dir_all(out);
    let _ = std::fs::write(out.join("report.txt"), &rep);
    code
}

fn synth_test_card(w: u32, h: u32) -> crate::imageio::ImageBuf {
    // Rich asymmetric test card (gradient + left-side accent shapes + checkerboard + corner markers)
    // so mirroring, rotation, cropping and transparency are immediately obvious visually.
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let o = ((y * w + x) * 4) as usize;
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            let mut r = (36.0 + 180.0 * (1.0 - fx)) as u8;
            let mut g = (48.0 + 150.0 * fy) as u8;
            let mut b = (72.0 + 160.0 * fx) as u8;
            // Left half: bold geometric circles & bars so L->R mirroring is unmistakable
            let cx = w as f32 * 0.25;
            let cy = h as f32 * 0.45;
            let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
            if d < h as f32 * 0.18 {
                (r, g, b) = (245, 195, 45);
            } else if d < h as f32 * 0.23 {
                (r, g, b) = (255, 90, 70);
            }
            if x > w / 12 && x < w / 3 && y > h * 3 / 4 && y < h * 7 / 8 {
                (r, g, b) = (60, 220, 150);
            }
            // Right half: diagonal stripes so original right side is distinct from left
            if x > w / 2 && ((x + y) / 16) % 2 == 0 {
                r = r.saturating_sub(25);
                g = g.saturating_sub(25);
                b = b.saturating_add(30);
            }
            px[o] = b;
            px[o + 1] = g;
            px[o + 2] = r;
            px[o + 3] = 255;
        }
    }
    crate::imageio::ImageBuf::from_pbgra(w, h, px)
}

fn imgedit_scenes(out: &Path, rep: &mut String) -> Result<(), String> {
    use crate::imageio::{MirrorAxis, MirrorDir, MirrorMode};
    use crate::imgedit::model::BgFill;
    use crate::imgedit::ImageEditor;
    use crate::util::Color;

    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let g = Gfx::new().map_err(|e| e.to_string())?;
    let card = synth_test_card(800, 500);
    let annots = vec![
        Annot::new(Shape::Arrow(Pt::new(80.0, 90.0), Pt::new(190.0, 195.0)), theme::palette(0), 4.0),
        Annot::new(Shape::Text { pos: Pt::new(72.0, 52.0), text: "Left side".into(), size: 22.0 }, Color::hex(0xFFFFFF), 2.0),
        Annot::new(Shape::Counter { center: Pt::new(160.0, 395.0), n: 1, r: 16.0 }, theme::palette(3), 2.0),
    ];

    // 1. Dark theme with live annotations
    let mut ed = ImageEditor::dev_new(&g, card.clone(), annots.clone(), 1120, 740, true).map_err(|e| e.to_string())?;
    let (px, w, h) = ed.dev_frame(&g).map_err(|e| e.to_string())?;
    save_png(&out.join("1-dark-annots.png"), &px, w, h)?;

    // 2. Mirror mode (Vertical Replace L->R at 50%)
    ed.dev_enter_mirror(&g, MirrorAxis::Vertical, 400, MirrorDir::Forward, MirrorMode::Replace);
    let (px, w, h) = ed.dev_frame(&g).map_err(|e| e.to_string())?;
    save_png(&out.join("2-mirror-replace.png"), &px, w, h)?;

    // 3. Mirror mode (Horizontal Extend T->B at 200px -> 800x400)
    ed.dev_enter_mirror(&g, MirrorAxis::Horizontal, 200, MirrorDir::Forward, MirrorMode::Extend);
    let (px, w, h) = ed.dev_frame(&g).map_err(|e| e.to_string())?;
    save_png(&out.join("3-mirror-extend.png"), &px, w, h)?;
    ed.dev_apply_mode(&g);
    if (ed.model.w(), ed.model.h()) != (800, 400) {
        return Err(format!("mirror extend size mismatch: {}x{}", ed.model.w(), ed.model.h()));
    }
    let _ = writeln!(rep, "mirror extend applied: {}x{}", ed.model.w(), ed.model.h());

    // 4. Undo restores 800x500 + live annotations
    if !ed.model.undo() || (ed.model.w(), ed.model.h()) != (800, 500) || ed.model.annots.len() != 3 {
        return Err("undo after mirror extend did not restore size + live annotations".into());
    }

    // 4b. Extend drag: the kept side stays put on screen, so the axis follows the pointer.
    ed.dev_enter_mirror(&g, MirrorAxis::Vertical, 400, MirrorDir::Forward, MirrorMode::Extend);
    let ax0 = ed.dev_mirror_axis_x(&g).ok_or("no mirror axis")?;
    ed.dev_drag_mirror_to(300);
    let ax1 = ed.dev_mirror_axis_x(&g).ok_or("no mirror axis")?;
    let want = -100.0 * ed.model.camera.zoom;
    if ((ax1 - ax0) - want).abs() > 1.5 {
        return Err(format!("extend drag: axis moved {:.1} px, pointer moved {want:.1} px", ax1 - ax0));
    }
    let _ = writeln!(rep, "mirror extend drag: axis follows pointer ({:.1} px for {want:.1} px)", ax1 - ax0);

    // 4c. Leaving a mode by picking another tool applies it; one undo takes it back.
    ed.dev_pick_select(&g);
    if (ed.model.w(), ed.model.h()) != (600, 500) || ed.model.mirror.is_some() {
        return Err(format!("picking Select did not apply the mirror: {}x{}", ed.model.w(), ed.model.h()));
    }
    ed.dev_undo(&g);
    if (ed.model.w(), ed.model.h()) != (800, 500) || ed.model.annots.len() != 3 {
        return Err("undo after commit-on-leave did not restore size + live annotations".into());
    }
    let _ = writeln!(rep, "commit on leave: mirror applied by tool switch, undone in one step");

    // 4d. The crop bar keeps its layout when straightening starts, so nothing moves under the
    // pointer mid-drag (the fill choice used to appear and re-centre the bar).
    ed.dev_enter_crop(&g, Rect::new(0.0, 0.0, 800.0, 500.0), 0.0, BgFill::Transparent);
    let flat = ed.dev_rect(&g, "slider");
    ed.dev_enter_crop(&g, Rect::new(0.0, 0.0, 800.0, 500.0), 0.4, BgFill::Transparent);
    let tilted = ed.dev_rect(&g, "slider");
    if flat.is_none() || flat != tilted {
        return Err(format!("straighten slider moved when the angle left 0°: {flat:?} -> {tilted:?}"));
    }
    let _ = writeln!(rep, "crop bar: slider stays put when straightening starts");

    // 5. Crop + Straighten (12°) + Outward transparent expand
    ed.dev_enter_crop(&g, Rect::new(-40.0, -30.0, 840.0, 530.0), 12.0, BgFill::Transparent);
    let (px, w, h) = ed.dev_frame(&g).map_err(|e| e.to_string())?;
    save_png(&out.join("4-crop-straighten.png"), &px, w, h)?;
    ed.dev_apply_mode(&g);
    let baked = ed.dev_bake(&g).map_err(|e| e.to_string())?;
    if (baked.w, baked.h) != (880, 560) {
        return Err(format!("outward crop+straighten size mismatch: {}x{}", baked.w, baked.h));
    }
    // Corner must be transparent (alpha == 0)
    if baked.pixels[3] != 0 {
        return Err(format!("expected transparent corner after outward crop, got alpha={}", baked.pixels[3]));
    }
    // Verify auto-RGBA PNG and white-composite JPG export
    let png_bytes = crate::pngfast::encode_rgba_auto(&baked.pixels, baked.w, baked.h, &|_| {});
    let dec_png = crate::imageio::decode_bytes(&png_bytes)?;
    if dec_png.pixels[3] != 0 {
        return Err("PNG alpha round-trip lost corner transparency".into());
    }
    let jpg_bytes = crate::imageio::encode_jpg(&baked.pixels, baked.w, baked.h, [255, 255, 255])?;
    let dec_jpg = crate::imageio::decode_bytes(&jpg_bytes)?;
    let (jr, jg, jb, ja) = dec_jpg.pixel_straight(0, 0);
    if ja != 255 || jr < 245 || jg < 245 || jb < 245 {
        return Err(format!("JPG transparent corner should be white, got ({jr},{jg},{jb},{ja})"));
    }
    let _ = writeln!(rep, "crop+straighten+export OK: png {} KB (alpha preserved), jpg {} KB (white fill)", png_bytes.len() / 1024, jpg_bytes.len() / 1024);

    // 6. Region marquee: duplicate left half, flip H, slide onto right half
    let mut ed2 = ImageEditor::dev_new(&g, card.clone(), annots.clone(), 1120, 740, true).map_err(|e| e.to_string())?;
    ed2.dev_enter_region_patch(&g, Rect::xywh(0.0, 0.0, 400.0, 500.0));
    let (px, w, h) = ed2.dev_frame(&g).map_err(|e| e.to_string())?;
    save_png(&out.join("5-region-patch.png"), &px, w, h)?;
    ed2.dev_apply_mode(&g);
    if ed2.model.annots.len() != 3 {
        return Err(format!("region stamp flattened annotations: {} left live", ed2.model.annots.len()));
    }
    let _ = writeln!(rep, "region duplicate + stamp: annotations stay live");

    // 7. Light theme + Resize popover
    let mut ed_light = ImageEditor::dev_new(&g, card.clone(), annots, 1120, 740, false).map_err(|e| e.to_string())?;
    ed_light.dev_rotate_cw(&g);
    ed_light.dev_flip_h(&g);
    ed_light.dev_open_resize();
    let (px, w, h) = ed_light.dev_frame(&g).map_err(|e| e.to_string())?;
    save_png(&out.join("6-light-resize.png"), &px, w, h)?;
    ed_light.dev_resize(&g, 250, 400).map_err(|e| e.to_string())?;
    if (ed_light.model.w(), ed_light.model.h()) != (250, 400) {
        return Err("GPU resize failed".into());
    }

    // 8. 4K (3840x2160) live GPU Mirror drag benchmark (30 frames)
    let img4k = synth_test_card(3840, 2160);
    let mut ed4k = ImageEditor::dev_new(&g, img4k, Vec::new(), 1440, 900, true).map_err(|e| e.to_string())?;
    ed4k.dev_enter_mirror(&g, MirrorAxis::Vertical, 1920, MirrorDir::Forward, MirrorMode::Replace);
    // Warm up GPU texture + pipeline
    let _ = ed4k.dev_frame(&g).map_err(|e| e.to_string())?;
    let mut times = Vec::with_capacity(30);
    for i in 0..30 {
        ed4k.dev_set_mirror_pos(1200 + i * 48);
        let t0 = Instant::now();
        let _ = ed4k.dev_frame(&g).map_err(|e| e.to_string())?;
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(|a, b| a.total_cmp(b));
    let median = times[times.len() / 2];
    let p95 = times[(times.len() * 95) / 100];
    let _ = writeln!(rep, "4K (3840x2160) offscreen Mirror drag + readback (30 frames): median {median:.2} ms, p95 {p95:.2} ms");
    Ok(())
}

/// `--dev-imgedit-live <dir>`: dogfoods the real image editor window on every monitor. Input
/// is posted from a second thread at a 250 Hz pointer rate (the real mouse is not touched) and
/// goes through the same message loop and `WM_PAINT` path as in the app: hover, Mirror
/// (Replace, Extend), Crop with straighten, Region lift and move, wheel zoom, pan, drawing,
/// undo / redo, rotate and flip, the other theme, a move to the next monitor, Save. Then a
/// 6000×4000 image on the primary monitor. Writes input → `Present` latency, present intervals
/// against each monitor's refresh, draw / `Present` / handler times and memory to
/// `<dir>\imgedit-live.txt`, and a screenshot of each state.
/// **Shows windows and takes focus for about two minutes: ask the owner first.**
pub fn imgedit_live(out: &Path) -> i32 {
    imglive::run(out)
}

mod imglive {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW, ENUM_CURRENT_SETTINGS, MONITORINFO, MONITORINFOEXW,
        MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Controls::WM_MOUSELEAVE;
    use windows::Win32::UI::WindowsAndMessaging::*;

    use super::{pct, save_png, synth_test_card};
    use crate::annot::{Annot, Shape};
    use crate::capture::{Capture, Duplicator, Monitor};
    use crate::config::UiState;
    use crate::gfx::Gfx;
    use crate::imageio::ImageBuf;
    use crate::imgedit::{self, ImageEditor, ImgEditorAction};
    use crate::theme;
    use crate::util::{Color, Pt, Rect};

    /// Marks the harness's own posted input in `wParam` (bit 40; the editor reads the low 32).
    const SYNTH: usize = 1 << 40;
    /// Pointer report interval: 250 Hz, between an office mouse and a gaming one.
    const STEP: f64 = 4.0;
    const MK_L: usize = 0x0001;
    const MK_M: usize = 0x0010;

    thread_local! {
        /// The editor under test, so its window procedure can forward to it (as the app does).
        static LIVE: RefCell<Option<(Rc<Gfx>, ImageEditor)>> = const { RefCell::new(None) };
        /// What the editor asked the app to do (export, close, …).
        static ACTIONS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static TRIM_MS: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let r = LIVE.with(|c| {
            let mut b = c.try_borrow_mut().ok()?;
            let (g, e) = b.as_mut()?;
            if e.hwnd() != hwnd {
                return None;
            }
            let (res, action) = e.handle(g, msg, wp, lp);
            let what = match action {
                ImgEditorAction::None => None,
                ImgEditorAction::Discard => Some("discard".to_string()),
                ImgEditorAction::OpenFile(p) => Some(format!("open {}", p.display())),
                ImgEditorAction::Export { w, h, copy, .. } => Some(format!("export {w}x{h}{}", if copy { " + copy" } else { "" })),
            };
            if let Some(w) = what {
                ACTIONS.with(|a| a.borrow_mut().push(w));
            }
            res
        });
        match r {
            Some(r) => r,
            None => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    fn with<R>(f: impl FnOnce(&Gfx, &mut ImageEditor) -> R) -> Option<R> {
        LIVE.with(|c| c.borrow_mut().as_mut().map(|(g, e)| f(g, e)))
    }

    fn rect(what: &str) -> Result<Rect, String> {
        with(|g, e| e.dev_rect(g, what)).flatten().ok_or_else(|| format!("{what}: not on screen ({})", state()))
    }

    fn state() -> String {
        with(|_, e| e.dev_state()).unwrap_or_default()
    }

    /// Closes the editor the way the app does (`App::close_img_editor`).
    fn close() {
        if let Some((g, mut e)) = LIVE.with(|c| c.borrow_mut().take()) {
            e.destroy();
            let t = Instant::now();
            g.trim_memory();
            TRIM_MS.with(|c| c.set(ms(t)));
        }
    }

    fn trim_ms() -> f64 {
        TRIM_MS.with(|c| c.get())
    }

    fn ms(t: Instant) -> f64 {
        t.elapsed().as_secs_f64() * 1000.0
    }

    fn ease(t: f32) -> f32 {
        t * t * (3.0 - 2.0 * t)
    }

    fn mem() -> String {
        use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
        unsafe {
            let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS, c.cb);
        }
        format!("private {:.0} MB, working set {:.0} MB", c.PrivateUsage as f64 / 1048576.0, c.WorkingSetSize as f64 / 1048576.0)
    }

    /// Refresh period of the monitor the window is on.
    fn period_ms(hwnd: HWND) -> f64 {
        unsafe {
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let _ = GetMonitorInfoW(mon, &mut mi as *mut _ as *mut MONITORINFO);
            let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
            let hz = if EnumDisplaySettingsW(PCWSTR(mi.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
                dm.dmDisplayFrequency.max(1)
            } else {
                60
            };
            1000.0 / hz as f64
        }
    }

    #[derive(Clone, Copy)]
    struct Ev {
        at: f64,
        msg: u32,
        wp: usize,
        p: Pt,
    }

    /// A timed input sequence in client pixels.
    #[derive(Default)]
    struct Script {
        evs: Vec<Ev>,
        t: f64,
    }

    impl Script {
        fn push(&mut self, msg: u32, wp: usize, p: Pt) -> &mut Self {
            self.evs.push(Ev { at: self.t, msg, wp, p });
            self
        }

        fn wait(&mut self, ms: f64) -> &mut Self {
            self.t += ms;
            self
        }

        fn move_to(&mut self, p: Pt) -> &mut Self {
            self.push(WM_MOUSEMOVE, 0, p)
        }

        /// The pointer follows `path` (t from 0 to 1) over `ms`, holding the buttons in `wp`.
        fn glide(&mut self, ms: f64, wp: usize, path: impl Fn(f32) -> Pt) -> &mut Self {
            let n = (ms / STEP).ceil().max(1.0) as usize;
            for k in 1..=n {
                self.t += STEP;
                self.push(WM_MOUSEMOVE, wp, path(k as f32 / n as f32));
            }
            self
        }

        fn click(&mut self, p: Pt) -> &mut Self {
            self.move_to(p).wait(40.0).push(WM_LBUTTONDOWN, MK_L, p).wait(70.0).push(WM_LBUTTONUP, 0, p).wait(60.0)
        }

        fn drag(&mut self, ms: f64, path: impl Fn(f32) -> Pt) -> &mut Self {
            let a = path(0.0);
            self.move_to(a).wait(40.0).push(WM_LBUTTONDOWN, MK_L, a).wait(30.0);
            self.glide(ms, MK_L, &path);
            self.wait(30.0).push(WM_LBUTTONUP, 0, path(1.0)).wait(40.0)
        }

        fn middle_drag(&mut self, ms: f64, path: impl Fn(f32) -> Pt) -> &mut Self {
            let a = path(0.0);
            self.move_to(a).wait(40.0).push(WM_MBUTTONDOWN, MK_M, a).wait(30.0);
            self.glide(ms, MK_M, &path);
            self.wait(30.0).push(WM_MBUTTONUP, 0, path(1.0)).wait(40.0)
        }

        fn wheel(&mut self, p: Pt, delta: i16, n: usize, gap: f64) -> &mut Self {
            for _ in 0..n {
                self.push(WM_MOUSEWHEEL, (delta as u16 as usize) << 16, p).wait(gap);
            }
            self
        }
    }

    #[derive(Default)]
    struct Stats {
        inputs: usize,
        presents: usize,
        /// Frames that input was waiting for (a present had new input, or a refresh was missed).
        due: usize,
        missed: usize,
        noop: usize,
        stray: usize,
        intervals: Vec<f64>,
        draw: Vec<f64>,
        present: Vec<f64>,
        latency: Vec<f64>,
        handler: Vec<f64>,
        ms: f64,
    }

    fn is_input(m: u32) -> bool {
        matches!(
            m,
            WM_MOUSEMOVE
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_LBUTTONDBLCLK
                | WM_MBUTTONDOWN
                | WM_MBUTTONUP
                | WM_RBUTTONDOWN
                | WM_RBUTTONUP
                | WM_MOUSEWHEEL
                | WM_KEYDOWN
                | WM_KEYUP
                | WM_SYSKEYDOWN
                | WM_SYSKEYUP
                | WM_CHAR
        )
    }

    fn lparam(hwnd: HWND, msg: u32, p: Pt) -> isize {
        let (mut x, mut y) = (p.x.round() as i32, p.y.round() as i32);
        if msg == WM_MOUSEWHEEL {
            let mut pt = POINT { x, y };
            unsafe {
                let _ = ClientToScreen(hwnd, &mut pt);
            }
            (x, y) = (pt.x, pt.y);
        }
        (((y as u16 as u32) << 16) | x as u16 as u32) as i32 as isize
    }

    /// Plays `sc` from a second thread while this one runs the app's message loop, then keeps
    /// pumping for `settle` ms after the last event.
    fn phase(hwnd: HWND, sc: &Script, settle: f64, period: f64) -> Stats {
        let posted: Mutex<VecDeque<Instant>> = Mutex::new(VecDeque::new());
        let done = AtomicBool::new(false);
        let mut st = Stats::default();
        let t0 = Instant::now();
        let h = hwnd.0 as usize;
        std::thread::scope(|s| {
            s.spawn(|| {
                let hwnd = HWND(h as *mut _);
                for e in &sc.evs {
                    loop {
                        let now = t0.elapsed().as_secs_f64() * 1000.0;
                        if now >= e.at {
                            break;
                        }
                        if e.at - now > 2.5 {
                            std::thread::sleep(Duration::from_millis(1));
                        } else {
                            std::hint::spin_loop();
                        }
                    }
                    let lp = lparam(hwnd, e.msg, e.p);
                    if let Ok(mut q) = posted.lock() {
                        q.push_back(Instant::now());
                        unsafe {
                            let _ = PostMessageW(Some(hwnd), e.msg, WPARAM(e.wp | SYNTH), LPARAM(lp));
                        }
                    }
                }
                // Waits at the end of the script (a pointer resting) are part of it too.
                while t0.elapsed().as_secs_f64() * 1000.0 < sc.t {
                    std::thread::sleep(Duration::from_millis(1));
                }
                done.store(true, Ordering::Release);
            });
            let mut pending: Vec<Instant> = Vec::new();
            let mut last: Option<Instant> = None;
            let mut quiet: Option<Instant> = None;
            loop {
                if done.load(Ordering::Acquire) && ms(*quiet.get_or_insert_with(Instant::now)) >= settle {
                    break;
                }
                let mut msg = MSG::default();
                if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe {
                        let _ = MsgWaitForMultipleObjects(None, false, 1, QS_ALLINPUT);
                    }
                    continue;
                }
                // The real pointer is elsewhere; a user's pointer would be over the window.
                if msg.hwnd == hwnd && msg.message == WM_MOUSELEAVE {
                    continue;
                }
                let ours = msg.hwnd == hwnd && is_input(msg.message);
                let synth = ours && msg.wParam.0 & SYNTH != 0;
                if ours && !synth {
                    st.stray += 1;
                }
                if synth {
                    msg.wParam.0 &= !SYNTH;
                }
                let t = Instant::now();
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if synth {
                    st.handler.push(ms(t));
                    st.inputs += 1;
                    // A key release shows nothing new; it would wait for the next key's frame.
                    if let Some(at) = posted.lock().ok().and_then(|mut q| q.pop_front()) {
                        if !matches!(msg.message, WM_KEYUP | WM_SYSKEYUP) {
                            pending.push(at);
                        }
                    }
                }
                if msg.message != WM_PAINT || msg.hwnd != hwnd {
                    continue;
                }
                let (shown, d, p) = with(|_, e| e.timing).unwrap_or_default();
                if !shown {
                    st.noop += pending.len();
                    pending.clear();
                    continue;
                }
                let now = Instant::now();
                st.presents += 1;
                st.draw.push(d);
                st.present.push(p);
                if let Some(oldest) = pending.iter().min().copied() {
                    st.due += 1;
                    if let Some(l) = last {
                        let gap = (now - l).as_secs_f64() * 1000.0;
                        // Input was waiting before a refresh that got no frame.
                        if gap > 1.5 * period && oldest < l + Duration::from_secs_f64(period * 0.5 / 1000.0) {
                            let n = (gap / period).round() as usize - 1;
                            st.missed += n;
                            st.due += n;
                        }
                    }
                }
                if let Some(l) = last {
                    st.intervals.push((now - l).as_secs_f64() * 1000.0);
                }
                last = Some(now);
                for at in pending.drain(..) {
                    st.latency.push((now - at).as_secs_f64() * 1000.0);
                }
            }
        });
        st.ms = ms(t0);
        st
    }

    struct Ctx {
        g: Rc<Gfx>,
        dup: Duplicator,
        class: PCWSTR,
        hinst: HINSTANCE,
        out: PathBuf,
        rep: String,
        bad: usize,
        origin: (f32, f32),
        hwnd: HWND,
        period: f64,
        tag: String,
        shots: usize,
    }

    impl Ctx {
        fn open(&mut self, img: ImageBuf, annots: Vec<Annot>, work: Rect) -> Result<f64, String> {
            ACTIONS.with(|a| a.borrow_mut().clear());
            let t = Instant::now();
            let hwnd = imgedit::create_window(self.class, self.hinst).map_err(|e| e.to_string())?;
            let ed = ImageEditor::open(&self.g, hwnd, img, annots, work, &UiState::default(), true, None).map_err(|e| e.to_string())?;
            let took = ms(t);
            LIVE.with(|c| *c.borrow_mut() = Some((self.g.clone(), ed)));
            self.hwnd = hwnd;
            self.period = period_ms(hwnd);
            self.shots = 0;
            Ok(took)
        }

        /// Runs a phase and reports it. `motion`: the pointer moves the whole time, so every
        /// refresh should get a frame.
        fn run(&mut self, name: &str, sc: &Script, motion: bool) {
            let mut st = phase(self.hwnd, sc, 120.0, self.period);
            let mut s = format!("  {name}: {} inputs, {} frames in {:.0} ms", st.inputs, st.presents, st.ms);
            if motion {
                let _ = write!(
                    s,
                    "; interval p50 {:.1} / p95 {:.1} / max {:.1} (refresh {:.1}); missed {} of {} frames",
                    pct(&mut st.intervals, 0.5),
                    pct(&mut st.intervals, 0.95),
                    pct(&mut st.intervals, 1.0),
                    self.period,
                    st.missed,
                    st.due
                );
            }
            let _ = write!(
                s,
                "\n      input→Present p50 {:.1} / p95 {:.1} / max {:.1}; draw p50 {:.1} / p95 {:.1} / max {:.1}; Present p50 {:.1} / p95 {:.1}; handler p95 {:.2} / max {:.1} ms",
                pct(&mut st.latency, 0.5),
                pct(&mut st.latency, 0.95),
                pct(&mut st.latency, 1.0),
                pct(&mut st.draw, 0.5),
                pct(&mut st.draw, 0.95),
                pct(&mut st.draw, 1.0),
                pct(&mut st.present, 0.5),
                pct(&mut st.present, 0.95),
                pct(&mut st.handler, 0.95),
                pct(&mut st.handler, 1.0),
            );
            if st.noop > 0 {
                let _ = write!(s, "; {} inputs changed nothing on screen", st.noop);
            }
            if st.stray > 0 {
                let _ = write!(s, "; {} REAL input messages arrived (someone used the mouse or keyboard)", st.stray);
            }
            let _ = writeln!(self.rep, "{s}");
        }

        fn settle(&mut self, ms: f64) {
            let _ = phase(self.hwnd, &Script::default(), ms, self.period);
        }

        fn expect(&mut self, what: &str, ok: bool) {
            if !ok {
                self.bad += 1;
                let _ = writeln!(self.rep, "  UNEXPECTED: {what} (state: {})", state());
            }
        }

        /// Screenshot of the window as composed on screen (backdrop included). Skipped when
        /// another window covers part of it: the shot must never hold anything else.
        fn snap(&mut self, name: &str) {
            unsafe {
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
            self.settle(150.0);
            self.shots += 1;
            let file = format!("{}-{:02}-{name}.png", self.tag, self.shots);
            let r = (|| -> Result<(), String> {
                let mut r = RECT::default();
                unsafe {
                    DwmGetWindowAttribute(self.hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32)
                        .map_err(|e| e.to_string())?;
                }
                let covered = (0..5).any(|i| {
                    (0..5).any(|j| {
                        let x = r.left + 6 + (r.right - r.left - 12) * i / 4;
                        let y = r.top + 6 + (r.bottom - r.top - 12) * j / 4;
                        unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) != self.hwnd }
                    })
                });
                if covered {
                    return Err("skipped: another window or a screen edge covers part of the editor".into());
                }
                let c = POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 };
                let shot = crate::capture::grab_monitor(&self.g, &mut self.dup, c).map_err(|e| e.to_string())?;
                let (mx, my) = (shot.rect.x0 as i32, shot.rect.y0 as i32);
                let cl = |v: i32, hi: u32| v.clamp(0, hi as i32) as usize;
                let (x0, y0, x1, y1) = (cl(r.left - mx, shot.w), cl(r.top - my, shot.h), cl(r.right - mx, shot.w), cl(r.bottom - my, shot.h));
                let (w, h) = (x1 - x0, y1 - y0);
                if w == 0 || h == 0 {
                    return Err("window is off its monitor".into());
                }
                let mut px = vec![0u8; w * h * 4];
                for y in 0..h {
                    let s = ((y0 + y) * shot.w as usize + x0) * 4;
                    px[y * w * 4..(y + 1) * w * 4].copy_from_slice(&shot.bgra[s..s + w * 4]);
                }
                for p in px.as_chunks_mut::<4>().0 {
                    p[3] = 255;
                }
                save_png(&self.out.join(&file), &px, w as u32, h as u32)
            })();
            if let Err(e) = r {
                let _ = writeln!(self.rep, "  (screenshot {file} failed: {e})");
            }
        }

        fn click(&mut self, name: &str, what: &str) -> Result<(), String> {
            let p = rect(what)?.center();
            let mut sc = Script::default();
            sc.click(p);
            self.run(name, &sc, false);
            Ok(())
        }

        /// Everything a user does with a typical snip, on one monitor.
        fn snip(&mut self, mi: usize, m: &Monitor, next: Option<(usize, &Monitor)>) -> Result<(), String> {
            let (ox, oy) = self.origin;
            let annots = vec![
                Annot::new(Shape::Arrow(Pt::new(120.0, 140.0), Pt::new(330.0, 330.0)), theme::palette(0), 4.0),
                Annot::new(Shape::Text { pos: Pt::new(100.0, 70.0), text: "Left side".into(), size: 28.0 }, Color::hex(0xFFFFFF), 2.0),
                Annot::new(Shape::Counter { center: Pt::new(300.0, 790.0), n: 1, r: 16.0 }, theme::palette(3), 2.0),
                Annot::new(Shape::Rect(Pt::new(1000.0, 520.0), Pt::new(1420.0, 860.0)), theme::palette(1), 4.0),
            ];
            let open_ms = self.open(synth_test_card(1600, 1000), annots, m.work.offset(ox, oy))?;
            let _ = writeln!(
                self.rep,
                "\nmonitor #{mi}: {}x{} at {}x, {:.0} Hz; snip 1600x1000 with 4 annotations",
                m.rect.w(),
                m.rect.h(),
                m.scale,
                1000.0 / self.period
            );
            let mut wr = RECT::default();
            unsafe {
                let _ = GetWindowRect(self.hwnd, &mut wr);
            }
            let _ = writeln!(self.rep, "  open (create, first frame, show): {open_ms:.1} ms; window {wr:?}; {}; {}", state(), mem());
            self.run("idle after open", &Script::default(), false);
            self.snap("open");

            // Hover along the tools, then rest on the rail's Mirror button for its tooltip.
            let (a, b, mir) = (rect("tool:select")?.center(), rect("tool:text")?.center(), rect("rail:mirror")?.center());
            let mut sc = Script::default();
            sc.move_to(a).glide(800.0, 0, |t| a.lerp(b, t)).glide(300.0, 0, |t| b.lerp(mir, ease(t))).wait(700.0);
            self.run("hover across the tools, rest on Mirror", &sc, false);
            self.snap("tooltip");

            // Mirror, Replace: drag the split back and forth.
            self.click("open Mirror", "rail:mirror")?;
            self.expect("Mirror opens", state().contains("+mirror"));
            self.snap("mirror");
            let (ax, img) = (rect("axis")?, rect("image")?);
            let (p0, amp) = (Pt::new(ax.x0, ax.cy()), img.w() * 0.3);
            let mut sc = Script::default();
            sc.drag(1600.0, |t| Pt::new(p0.x + amp * (std::f32::consts::TAU * 0.875 * t).sin(), p0.y + 30.0 * t));
            self.run("Mirror Replace: drag the split", &sc, true);
            self.snap("mirror-replace");

            // Extend: the output grows and shrinks with the split.
            self.click("switch to Extend", "pill:extend")?;
            let (ax, img) = (rect("axis")?, rect("image")?);
            let (p0, amp) = (Pt::new(ax.x0, ax.cy()), img.w() * 0.2);
            let mut sc = Script::default();
            sc.drag(1600.0, |t| Pt::new(p0.x + amp * (std::f32::consts::TAU * 0.875 * t).sin(), p0.y));
            self.run("Mirror Extend: drag the split", &sc, true);
            self.snap("mirror-extend");
            self.click("Apply mirror", "pill:apply")?;
            self.expect("Apply closes Mirror", !state().contains("+mirror"));
            self.snap("mirror-applied");

            // Crop: pull the bottom-right corner in, then straighten.
            self.click("open Crop", "rail:crop")?;
            self.expect("Crop opens", state().contains("+crop"));
            self.snap("crop");
            let c = rect("crop")?;
            let (se, to) = (Pt::new(c.x1, c.y1), Pt::new(c.x1 - c.w() * 0.22, c.y1 - c.h() * 0.18));
            let mut sc = Script::default();
            sc.drag(900.0, |t| se.lerp(to, ease(t)));
            self.run("Crop: drag the bottom-right handle", &sc, true);
            let sl = rect("slider")?;
            let at = |deg: f32| Pt::new(sl.x0 + sl.w() * (deg + 45.0) / 90.0, sl.cy());
            let _ = writeln!(self.rep, "    slider {sl:?}, pill {:?}; {}", rect("pill").ok(), state());
            let mut sc = Script::default();
            sc.drag(1200.0, |t| at(15.0 * (std::f32::consts::TAU * 0.8 * t).sin()));
            self.run("Crop: drag the straighten slider", &sc, true);
            let _ = writeln!(self.rep, "    slider {:?}, pill {:?}; {}", rect("slider").ok(), rect("pill").ok(), state());
            self.snap("crop-straighten");
            self.click("Apply crop + straighten", "pill:apply")?;
            self.expect("Apply closes Crop", !state().contains("+crop"));
            self.snap("crop-applied");

            // Region: select, then drag the selection, which lifts it.
            self.click("open Region", "rail:region")?;
            let im = rect("image")?;
            let f = |x: f32, y: f32| Pt::new(im.x0 + im.w() * x, im.y0 + im.h() * y);
            let mut sc = Script::default();
            sc.drag(600.0, |t| f(0.15, 0.2).lerp(f(0.45, 0.6), t));
            self.run("Region: draw the selection", &sc, true);
            self.expect("a selection exists", state().contains("+selection"));
            self.snap("region-selected");
            let r = rect("region")?.center();
            let to = r.add(Pt::new(im.w() * 0.3, im.h() * 0.12));
            let mut sc = Script::default();
            sc.drag(900.0, |t| r.lerp(to, ease(t)));
            self.run("Region: drag the selection (lift + move)", &sc, true);
            self.expect("the selection floats", state().contains("+patch"));
            self.snap("region-moved");
            self.click("Apply region", "pill:apply")?;
            self.expect("Apply stamps the selection", !state().contains("+patch"));

            // Zoom with the wheel at the image centre, pan with the middle button, fit.
            let c = rect("image")?.center();
            let mut sc = Script::default();
            sc.move_to(c).wait(30.0).wheel(c, 120, 8, 70.0).wait(150.0).wheel(c, -120, 8, 70.0);
            self.run("zoom: 8 wheel notches in, 8 out", &sc, false);
            let mut sc = Script::default();
            sc.middle_drag(1000.0, |t| {
                let a = std::f32::consts::TAU * t;
                Pt::new(c.x + 140.0 * a.sin(), c.y + 90.0 * (1.0 - a.cos()))
            });
            self.run("pan: middle-button drag", &sc, true);
            self.click("Fit", "bar:fit")?;

            // Draw an arrow, a pen scribble and a rectangle.
            let im = rect("image")?;
            let f = |x: f32, y: f32| Pt::new(im.x0 + im.w() * x, im.y0 + im.h() * y);
            self.click("pick Arrow", "tool:arrow")?;
            let mut sc = Script::default();
            sc.drag(500.0, |t| f(0.2, 0.75).lerp(f(0.45, 0.45), ease(t)));
            self.run("draw an arrow", &sc, true);
            self.click("pick Pen", "tool:pen")?;
            let mut sc = Script::default();
            sc.drag(1500.0, |t| f(0.55 + 0.3 * t, 0.3 + 0.08 * (std::f32::consts::TAU * 5.0 * t).sin()));
            self.run("pen scribble", &sc, true);
            self.click("pick Rectangle", "tool:rect")?;
            let mut sc = Script::default();
            sc.drag(500.0, |t| f(0.6, 0.55).lerp(f(0.85, 0.8), ease(t)));
            self.run("draw a rectangle", &sc, true);
            self.expect("three new annotations", state().contains("annots 3"));
            self.snap("annotated");

            // Undo 4×, redo 2× from the bottom bar; rotate and flip from the rail.
            let (u, rd) = (rect("bar:undo")?.center(), rect("bar:redo")?.center());
            let mut sc = Script::default();
            for _ in 0..4 {
                sc.click(u).wait(80.0);
            }
            for _ in 0..2 {
                sc.click(rd).wait(80.0);
            }
            self.run("undo ×4, redo ×2", &sc, false);
            let (rc, fh) = (rect("rail:rotcw")?.center(), rect("rail:fliph")?.center());
            let mut sc = Script::default();
            sc.click(rc).wait(120.0).click(fh);
            self.run("rotate right, flip horizontally", &sc, false);
            self.snap("rotated");

            // Keyboard: M opens Mirror, arrows nudge the split, Enter applies; C opens Crop,
            // arrows straighten by 0.1°, Esc cancels and the view fits again.
            let key = |sc: &mut Script, vk: u16| {
                sc.push(WM_KEYDOWN, vk as usize, Pt::default()).wait(30.0).push(WM_KEYUP, vk as usize, Pt::default()).wait(90.0);
            };
            let zoom0 = state();
            let mut sc = Script::default();
            key(&mut sc, b'M' as u16);
            for _ in 0..10 {
                key(&mut sc, 0x27); // Right
            }
            key(&mut sc, 0x0D); // Enter
            self.run("keys: M, Right ×10, Enter", &sc, false);
            self.expect("M opened Mirror and Enter applied it", !state().contains("+mirror") && state().contains("undo true"));
            let mut sc = Script::default();
            key(&mut sc, b'C' as u16);
            for _ in 0..5 {
                key(&mut sc, 0x27);
            }
            self.run("keys: C, Right ×5", &sc, false);
            self.expect("arrows straighten by 0.1°", state().contains("+crop 0.5°"));
            let mut sc = Script::default();
            key(&mut sc, 0x1B); // Esc
            self.run("keys: Esc", &sc, false);
            let zoom = |st: &str| st.split(" zoom ").nth(1).and_then(|z| z.split(' ').next()).map(str::to_string);
            self.expect("Esc left Crop and the view fits again", !state().contains("+crop") && zoom(&state()) == zoom(&zoom0));
            let _ = writeln!(self.rep, "    before the keys: {zoom0}\n    after:          {}", state());

            // The other theme.
            let dark = with(|_, e| e.dev_is_dark()).unwrap_or(true);
            with(|_, e| e.dev_set_theme(Some(!dark)));
            self.snap(if dark { "light" } else { "dark" });
            with(|_, e| e.dev_set_theme(None));
            self.settle(100.0);

            // Move to the next monitor, as a title-bar drag across would (DPI change).
            if let Some((ni, n)) = next {
                let nw = n.work.offset(ox, oy);
                let dpi0 = state();
                let mut wr = RECT::default();
                unsafe {
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                let (ww, wh) = (wr.right - wr.left, wr.bottom - wr.top);
                let t = Instant::now();
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        nw.cx() as i32 - ww / 2,
                        (nw.cy() as i32 - wh / 2).max(nw.y0 as i32),
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                let set_ms = ms(t);
                self.period = period_ms(self.hwnd);
                // Centre again at the new size (as if dropped in the middle of the screen).
                unsafe {
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                    let (ww, wh) = (wr.right - wr.left, wr.bottom - wr.top);
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        (nw.cx() as i32 - ww / 2).max(nw.x0 as i32),
                        (nw.cy() as i32 - wh / 2).max(nw.y0 as i32),
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    let _ = GetWindowRect(self.hwnd, &mut wr);
                }
                let _ = writeln!(self.rep, "  move to monitor #{ni}: SetWindowPos (DPI change, resize, relayout) {set_ms:.1} ms; window {wr:?}");
                let _ = writeln!(self.rep, "    before: {dpi0}\n    after:  {}", state());
                self.run("first frames on the new monitor", &Script::default(), false);
                self.snap("moved");
            }

            // Esc with nothing left to back out of asks before discarding the edits.
            let mut sc = Script::default();
            key(&mut sc, 0x1B);
            self.run("keys: Esc with nothing open", &sc, false);
            self.snap("discard-dialog");
            self.click("Keep editing", "dlg:keep")?;

            // Save: bakes the image and hands it to the app (which hides the window and closes it).
            self.click("Save", "bar:save")?;
            let acts = ACTIONS.with(|a| a.borrow().join(", "));
            self.expect("Save hands an export to the app", acts.contains("export"));
            let _ = writeln!(self.rep, "  actions: {acts}");
            close();
            settle_closed();
            let _ = writeln!(self.rep, "  after close (trim {:.1} ms): {}", trim_ms(), mem());
            Ok(())
        }

        /// The same with a large photo: what costs grow with the image.
        fn photo(&mut self, m: &Monitor) -> Result<(), String> {
            let (ox, oy) = self.origin;
            let t = Instant::now();
            let img = synth_test_card(6000, 4000);
            let gen = ms(t);
            let open_ms = self.open(img, Vec::new(), m.work.offset(ox, oy))?;
            let _ = writeln!(
                self.rep,
                "\nprimary monitor, 6000x4000 photo ({:.0} Hz; image made in {gen:.0} ms)\n  open: {open_ms:.1} ms; {}; {}",
                1000.0 / self.period,
                state(),
                mem()
            );
            self.run("idle after open", &Script::default(), false);
            self.snap("open");
            self.click("open Mirror", "rail:mirror")?;
            let (ax, img) = (rect("axis")?, rect("image")?);
            let (p0, amp) = (Pt::new(ax.x0, ax.cy()), img.w() * 0.3);
            let mut sc = Script::default();
            sc.drag(1500.0, |t| Pt::new(p0.x + amp * (std::f32::consts::TAU * 0.875 * t).sin(), p0.y));
            self.run("Mirror Replace: drag the split", &sc, true);
            self.click("switch to Extend", "pill:extend")?;
            let (ax, img) = (rect("axis")?, rect("image")?);
            let (p0, amp) = (Pt::new(ax.x0, ax.cy()), img.w() * 0.15);
            let mut sc = Script::default();
            sc.drag(1500.0, |t| Pt::new(p0.x + amp * (std::f32::consts::TAU * 0.875 * t).sin(), p0.y));
            self.run("Mirror Extend: drag the split", &sc, true);
            self.click("Apply mirror", "pill:apply")?;
            let _ = writeln!(self.rep, "    {}; {}", state(), mem());
            self.snap("mirror-applied");
            self.click("open Crop", "rail:crop")?;
            let sl = rect("slider")?;
            let at = |deg: f32| Pt::new(sl.x0 + sl.w() * (deg + 45.0) / 90.0, sl.cy());
            let mut sc = Script::default();
            sc.drag(1200.0, |t| at(10.0 * (std::f32::consts::TAU * 0.8 * t).sin()));
            self.run("Crop: drag the straighten slider", &sc, true);
            self.click("Apply crop + straighten", "pill:apply")?;
            let _ = writeln!(self.rep, "    {}; {}", state(), mem());
            self.click("open Region", "rail:region")?;
            let im = rect("image")?;
            let f = |x: f32, y: f32| Pt::new(im.x0 + im.w() * x, im.y0 + im.h() * y);
            let mut sc = Script::default();
            sc.drag(500.0, |t| f(0.2, 0.2).lerp(f(0.5, 0.6), t));
            self.run("Region: draw the selection", &sc, true);
            let r = rect("region")?.center();
            let to = r.add(Pt::new(im.w() * 0.25, im.h() * 0.1));
            let mut sc = Script::default();
            sc.drag(900.0, |t| r.lerp(to, ease(t)));
            self.run("Region: drag the selection (lift + move)", &sc, true);
            self.click("Apply region", "pill:apply")?;
            let c = rect("image")?.center();
            let mut sc = Script::default();
            sc.move_to(c).wait(30.0).wheel(c, 120, 8, 70.0).wait(150.0).wheel(c, -120, 8, 70.0);
            self.run("zoom: 8 notches in, 8 out", &sc, false);
            let mut sc = Script::default();
            sc.middle_drag(1000.0, |t| {
                let a = std::f32::consts::TAU * t;
                Pt::new(c.x + 140.0 * a.sin(), c.y + 90.0 * (1.0 - a.cos()))
            });
            self.run("pan: middle-button drag", &sc, true);
            self.click("Fit", "bar:fit")?;
            self.click("rotate right", "rail:rotcw")?;
            let u = rect("bar:undo")?.center();
            let mut sc = Script::default();
            for _ in 0..4 {
                sc.click(u).wait(80.0);
            }
            self.run("undo ×4", &sc, false);
            let _ = writeln!(self.rep, "    {}; {}", state(), mem());
            self.snap("undone");
            self.click("Save", "bar:save")?;
            let acts = ACTIONS.with(|a| a.borrow().join(", "));
            self.expect("Save hands an export to the app", acts.contains("export"));
            let _ = writeln!(self.rep, "  actions: {acts}");
            close();
            settle_closed();
            let _ = writeln!(self.rep, "  after close (trim {:.1} ms): {}", trim_ms(), mem());
            Ok(())
        }
    }

    fn settle_closed() {
        let t = Instant::now();
        while ms(t) < 150.0 {
            let mut msg = MSG::default();
            if unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    pub fn run(out: &Path) -> i32 {
        let _ = std::fs::create_dir_all(out);
        let mut rep = String::new();
        let r = run_all(out, &mut rep);
        close();
        let code = match r {
            Ok(0) => 0,
            Ok(n) => {
                let _ = writeln!(rep, "\n{n} UNEXPECTED results");
                1
            }
            Err(e) => {
                let _ = writeln!(rep, "FAILED: {e}");
                1
            }
        };
        let _ = std::fs::write(out.join("imgedit-live.txt"), &rep);
        code
    }

    fn run_all(out: &Path, rep: &mut String) -> Result<usize, String> {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let g = Rc::new(Gfx::new().map_err(|e| e.to_string())?);
        let hinst: HINSTANCE = unsafe { GetModuleHandleW(None).map_err(|e| e.to_string())?.into() };
        let class = w!("clack.dev-imgedit");
        unsafe {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        let mut dup = Duplicator::default();
        let cap = Capture::grab(&g, &mut dup, false).map_err(|e| e.to_string())?;
        let monitors = cap.monitors.clone();
        let origin = (cap.origin_x as f32, cap.origin_y as f32);
        drop(cap);
        let mut cx = Ctx {
            g,
            dup,
            class,
            hinst,
            out: out.to_path_buf(),
            rep: String::new(),
            bad: 0,
            origin,
            hwnd: HWND::default(),
            period: 1000.0 / 60.0,
            tag: String::new(),
            shots: 0,
        };
        let _ = writeln!(
            cx.rep,
            "Image editor, live: real window, real message loop; input posted from a second thread at {:.0} Hz.\n\
             input→Present: from posting an input to Present returning for the first frame that shows it\n\
             (the display adds up to one refresh, DWM one more). {} monitors. Start: {}",
            1000.0 / STEP,
            monitors.len(),
            mem()
        );
        // `CLACK_LIVE_ONLY=m1,photo` runs just those parts.
        let only = std::env::var("CLACK_LIVE_ONLY").ok();
        let wanted = |part: &str| only.as_deref().is_none_or(|o| o.split(',').any(|p| p.trim() == part));
        for (i, m) in monitors.iter().enumerate() {
            if !wanted(&format!("m{i}")) {
                continue;
            }
            let next = (monitors.len() > 1).then(|| ((i + 1) % monitors.len(), &monitors[(i + 1) % monitors.len()]));
            cx.tag = format!("m{i}");
            if let Err(e) = cx.snip(i, m, next) {
                cx.bad += 1;
                let _ = writeln!(cx.rep, "  FAILED on monitor #{i}: {e} (state: {})", state());
                close();
            }
        }
        let (ox, oy) = origin;
        let primary = monitors.iter().find(|m| m.rect.contains(Pt::new(1.0 - ox, 1.0 - oy))).copied().unwrap_or(monitors[0]);
        cx.tag = "photo".into();
        if wanted("photo") {
            if let Err(e) = cx.photo(&primary) {
                cx.bad += 1;
                let _ = writeln!(cx.rep, "  FAILED on the photo: {e} (state: {})", state());
                close();
            }
        }
        let _ = writeln!(cx.rep, "\nend: {}", mem());
        rep.push_str(&cx.rep);
        Ok(cx.bad)
    }
}

/// `--dev-ocr <dir>`: text recognition accuracy and speed. Renders a corpus of screen text
/// with known content (UI sizes at 100% and 200%, dark and light, code, chat, a table, two
/// columns, low contrast, accent buttons, addresses and numbers) and scores each upscale factor
/// by character error rate, compares the engine's line order with `ocr::reading_order`, and
/// times real monitor captures (only times and line counts are written for those).
pub fn ocr_bench(out: &Path) -> i32 {
    let mut rep = String::new();
    let _ = std::fs::create_dir_all(out);
    let r = crate::ocr::with_winrt(|| ocr_bench_run(out, &mut rep));
    if let Err(e) = &r {
        let _ = writeln!(rep, "FAILED: {e}");
    }
    let _ = std::fs::write(out.join("ocr.txt"), &rep);
    if r.is_ok() {
        0
    } else {
        1
    }
}

struct OcrItem {
    x: f32,
    y: f32,
    family: &'static str,
    size: f32,
    bold: bool,
    color: u32,
    text: &'static str,
}

struct OcrSample {
    name: &'static str,
    w: u32,
    h: u32,
    bg: u32,
    /// Filled boxes behind the text (chat bubbles, buttons): (rect, colour).
    boxes: Vec<(Rect, u32)>,
    items: Vec<OcrItem>,
    /// Scored in the totals (the Lithuanian sample is shown apart).
    scored: bool,
    /// What the clipboard should get; default: the items, one per line.
    expect: Option<&'static str>,
    /// DPI scale the sample stands for.
    scale: f32,
}

fn it(x: f32, y: f32, family: &'static str, size: f32, color: u32, text: &'static str) -> OcrItem {
    OcrItem { x, y, family, size, bold: false, color, text }
}

fn ocr_corpus() -> Vec<OcrSample> {
    let prose = [
        "Clack is a fast, native Windows screen snipper and annotator.",
        "Select an area, draw an arrow, and press Enter to copy it.",
        "Recordings export to GIF or MP4 in the background (about 2 s).",
        "Version 0.1.5 adds text extraction: 14 lines in 52 ms.",
        "The quick brown fox jumps over the lazy dog; 1234567890.",
    ];
    let mut v = Vec::new();
    for (name, k, fam) in [("prose 12px Segoe", 1.0, "Segoe UI"), ("prose 12px Segoe @200%", 2.0, "Segoe UI"), ("prose 11px Calibri", 0.917, "Calibri")] {
        let size = 12.0 * k;
        v.push(OcrSample {
            name,
            w: (560.0 * k) as u32,
            h: (24.0 + 20.0 * k * prose.len() as f32) as u32,
            bg: 0xFFFFFF,
            boxes: vec![],
            items: prose.iter().enumerate().map(|(i, t)| it(12.0, 12.0 + i as f32 * 20.0 * k, fam, size, 0x1B1B1B, t)).collect(),
            scored: true,
            expect: None,
            scale: 1.0,
        });
    }
    v.push(OcrSample {
        name: "dark UI 11px",
        w: 460,
        h: 130,
        bg: 0x202020,
        boxes: vec![],
        items: vec![
            it(16.0, 12.0, "Segoe UI", 14.0, 0xFFFFFF, "Snipping overlay"),
            it(16.0, 40.0, "Segoe UI", 11.0, 0xCFCFCF, "Magnifier"),
            it(16.0, 56.0, "Segoe UI", 11.0, 0x9D9D9D, "Pixel loupe next to the cursor while selecting"),
            it(16.0, 82.0, "Segoe UI", 11.0, 0xCFCFCF, "Dim outside the selection"),
            it(16.0, 98.0, "Segoe UI", 11.0, 0x9D9D9D, "How dark the screen gets around your selection"),
        ],
        scored: true,
        expect: None,
        scale: 1.0,
    });
    v.push(OcrSample {
        name: "code 13px Consolas dark",
        w: 520,
        h: 130,
        bg: 0x1E1E1E,
        boxes: vec![],
        items: vec![
            it(12.0, 10.0, "Consolas", 13.0, 0x569CD6, "fn main() {"),
            it(12.0, 28.0, "Consolas", 13.0, 0x9CDCFE, "    let total = items.iter().sum::<u32>();"),
            it(12.0, 46.0, "Consolas", 13.0, 0xCE9178, "    println!(\"total = {total}\");"),
            it(12.0, 64.0, "Consolas", 13.0, 0x6A9955, "    // TODO: handle overflow"),
            it(12.0, 82.0, "Consolas", 13.0, 0x569CD6, "}"),
        ],
        scored: true,
        expect: None,
        scale: 1.0,
    });
    v.push(OcrSample {
        name: "chat 14px bubbles",
        w: 520,
        h: 170,
        bg: 0xF5F5F5,
        boxes: vec![(Rect::xywh(10.0, 26.0, 380.0, 30.0), 0xFFFFFF), (Rect::xywh(120.0, 96.0, 390.0, 30.0), 0xE8EBFA)],
        items: vec![
            it(12.0, 6.0, "Segoe UI", 12.0, 0x616161, "Lukas  10:42"),
            it(20.0, 31.0, "Segoe UI", 14.0, 0x242424, "Can you send me the screenshot?"),
            it(130.0, 76.0, "Segoe UI", 12.0, 0x616161, "Augustas  10:43"),
            it(130.0, 101.0, "Segoe UI", 14.0, 0x242424, "Sure, copied the text from it too."),
        ],
        scored: true,
        expect: None,
        scale: 1.0,
    });
    v.push(OcrSample {
        name: "table 12px",
        w: 420,
        h: 120,
        bg: 0xFFFFFF,
        boxes: vec![],
        items: vec![
            it(12.0, 10.0, "Segoe UI", 12.0, 0x000000, "Item"),
            it(200.0, 10.0, "Segoe UI", 12.0, 0x000000, "Qty"),
            it(300.0, 10.0, "Segoe UI", 12.0, 0x000000, "Price"),
            it(12.0, 34.0, "Segoe UI", 12.0, 0x333333, "Monitor arm"),
            it(200.0, 34.0, "Segoe UI", 12.0, 0x333333, "2"),
            it(300.0, 34.0, "Segoe UI", 12.0, 0x333333, "89.90"),
            it(12.0, 58.0, "Segoe UI", 12.0, 0x333333, "USB-C dock"),
            it(200.0, 58.0, "Segoe UI", 12.0, 0x333333, "1"),
            it(300.0, 58.0, "Segoe UI", 12.0, 0x333333, "149.00"),
            it(12.0, 82.0, "Segoe UI", 12.0, 0x333333, "Keyboard"),
            it(200.0, 82.0, "Segoe UI", 12.0, 0x333333, "3"),
            it(300.0, 82.0, "Segoe UI", 12.0, 0x333333, "64.50"),
        ],
        scored: true,
        expect: None,
        scale: 1.0,
    });
    v.push(OcrSample {
        name: "two columns 12px",
        w: 640,
        h: 110,
        bg: 0xFFFFFF,
        boxes: vec![],
        items: vec![
            it(12.0, 10.0, "Segoe UI", 12.0, 0x1B1B1B, "The left column starts here and"),
            it(12.0, 28.0, "Segoe UI", 12.0, 0x1B1B1B, "goes on for a few more lines of"),
            it(12.0, 46.0, "Segoe UI", 12.0, 0x1B1B1B, "text before it ends at the bottom."),
            it(340.0, 10.0, "Segoe UI", 12.0, 0x1B1B1B, "The right column is a different"),
            it(340.0, 28.0, "Segoe UI", 12.0, 0x1B1B1B, "story that should be read after"),
            it(340.0, 46.0, "Segoe UI", 12.0, 0x1B1B1B, "the whole left column is done."),
        ],
        scored: true,
        expect: None,
        scale: 1.0,
    });
    v.push(OcrSample {
        name: "low contrast 11px",
        w: 460,
        h: 70,
        bg: 0xF3F3F3,
        boxes: vec![],
        items: vec![
            it(12.0, 10.0, "Segoe UI", 11.0, 0x8A8A8A, "Last saved 3 minutes ago by Augustas"),
            it(12.0, 30.0, "Segoe UI", 11.0, 0x8A8A8A, "Read only; ask the owner for access"),
        ],
        scored: true,
        expect: None,
        scale: 1.0,
    });
    v.push(OcrSample {
        name: "accent buttons 12px",
        w: 420,
        h: 60,
        bg: 0x2B2B2B,
        boxes: vec![(Rect::xywh(10.0, 14.0, 90.0, 30.0), 0xC6A8E8), (Rect::xywh(110.0, 14.0, 90.0, 30.0), 0x3A3A3A), (Rect::xywh(210.0, 14.0, 120.0, 30.0), 0x0067C0)],
        items: vec![
            it(30.0, 20.0, "Segoe UI", 12.0, 0x1B1B1B, "Replace"),
            it(132.0, 20.0, "Segoe UI", 12.0, 0xFFFFFF, "Extend"),
            it(226.0, 20.0, "Segoe UI", 12.0, 0xFFFFFF, "Save & copy"),
        ],
        scored: true,
        expect: None,
        scale: 1.0,
    });
    v.push(OcrSample {
        name: "addresses and numbers 13px",
        w: 560,
        h: 120,
        bg: 0xFFFFFF,
        boxes: vec![],
        items: vec![
            it(12.0, 10.0, "Segoe UI", 13.0, 0x1B1B1B, "Email: augustas@example.com"),
            it(12.0, 30.0, "Segoe UI", 13.0, 0x0F6CBD, "https://github.com/augustas-alminas/clack/issues/11"),
            it(12.0, 50.0, "Segoe UI", 13.0, 0x1B1B1B, "Phone: +370 612 34567"),
            it(12.0, 70.0, "Segoe UI", 13.0, 0x1B1B1B, "Total: 1,249.99 EUR (VAT 21%)"),
            it(12.0, 90.0, "Segoe UI", 13.0, 0x1B1B1B, "2026-12-16 14:32"),
        ],
        scored: true,
        expect: None,
        scale: 1.0,
    });
    v.push(OcrSample {
        name: "Lithuanian 13px (no OCR pack)",
        w: 520,
        h: 50,
        bg: 0xFFFFFF,
        boxes: vec![],
        items: vec![
            it(12.0, 6.0, "Segoe UI", 13.0, 0x1B1B1B, "Ačiū, kad naudojate Clack."),
            it(12.0, 26.0, "Segoe UI", 13.0, 0x1B1B1B, "Žąsys šėlsta už ūkininko tvoros."),
        ],
        scored: false,
        expect: None,
        scale: 1.0,
    });
    for s in &mut v {
        if s.name.contains("@200%") {
            s.scale = 2.0;
        }
        if s.name.starts_with("chat") {
            s.items[0].bold = true;
            s.items[2].bold = true;
        }
        if s.name.starts_with("table") {
            s.expect = Some("Item\tQty\tPrice\nMonitor arm\t2\t89.90\nUSB-C dock\t1\t149.00\nKeyboard\t3\t64.50");
        }
        if s.name.starts_with("two columns") {
            // Rows across both columns (one column is one selection away).
            s.expect = Some(
                "The left column starts here and\tThe right column is a different\n\
                 goes on for a few more lines of\tstory that should be read after\n\
                 text before it ends at the bottom.\tthe whole left column is done.",
            );
        }
        if s.name.starts_with("accent") {
            s.expect = Some("Replace\tExtend\tSave & copy");
        }
    }
    v
}

fn render_ocr_sample(g: &Gfx, s: &OcrSample) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::DirectWrite::*;
    let fmt = |family: &str, size: f32, bold: bool| -> Result<IDWriteTextFormat, String> {
        let fam = crate::util::wide(family);
        unsafe {
            g.dwrite
                .CreateTextFormat(
                    windows::core::PCWSTR(fam.as_ptr()),
                    None,
                    if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL },
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-us"),
                )
                .map_err(|e| e.to_string())
        }
    };
    let mut layouts = Vec::new();
    for item in &s.items {
        let f = fmt(item.family, item.size, item.bold)?;
        let text: Vec<u16> = item.text.encode_utf16().collect();
        let l = unsafe { g.dwrite.CreateTextLayout(&text, &f, 10_000.0, 1_000.0) }.map_err(|e| e.to_string())?;
        layouts.push((l, Pt::new(item.x, item.y), crate::util::Color::hex(item.color)));
    }
    let px = g
        .render_offscreen(s.w, s.h, || {
            g.fill_rect(Rect::xywh(0.0, 0.0, s.w as f32, s.h as f32), crate::util::Color::hex(s.bg));
            for (r, c) in &s.boxes {
                g.fill_rrect(*r, 4.0, crate::util::Color::hex(*c));
            }
            for (l, p, c) in &layouts {
                g.draw_layout(l, *p, *c);
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(px)
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + usize::from(ca != cb));
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Character error rate of `got` against `want`, lines compared as a whole text (whitespace
/// runs folded to one space, line breaks kept).
fn cer(want: &str, got: &str) -> f64 {
    let norm = |s: &str| -> Vec<char> {
        s.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("\n").chars().collect()
    };
    let (a, b) = (norm(want), norm(got));
    levenshtein(&a, &b) as f64 / a.len().max(1) as f64
}

fn ocr_bench_run(out: &Path, rep: &mut String) -> Result<(), String> {
    use crate::ocr::{recognize, recognize_scaled, to_text};
    let g = Gfx::new().map_err(|e| e.to_string())?;
    let mem0 = private_mb();
    let t = Instant::now();
    let lang = crate::ocr::language();
    let _ = writeln!(rep, "OCR language: {lang:?} (engine probe {:.1} ms)", ms(t));
    let t = Instant::now();
    let _ = crate::ocr::language();
    let _ = writeln!(rep, "engine creation again: {:.1} ms\n", ms(t));
    let ups = [1.0f32, 1.5, 2.0];
    let mut totals = vec![(0.0f64, 0usize); ups.len() + 1];
    for s in ocr_corpus() {
        let px = render_ocr_sample(&g, &s)?;
        let file = s.name.replace([' ', '(', ')', '@', '%'], "_");
        save_png(&out.join(format!("{file}.png")), &px, s.w, s.h)?;
        let want = s.expect.map(str::to_string).unwrap_or_else(|| s.items.iter().map(|i| i.text).collect::<Vec<_>>().join("\n"));
        let _ = writeln!(rep, "{} ({}x{}, {}x)", s.name, s.w, s.h, s.scale);
        let mut show = |label: String, got: String, took: f64, slot: usize, totals: &mut Vec<(f64, usize)>| {
            let got = got.replace("\r\n", "\n");
            let e = cer(&want, &got);
            if s.scored {
                totals[slot].0 += e;
                totals[slot].1 += 1;
            }
            let _ = writeln!(rep, "  {label}: CER {:.1}%, {took:.0} ms", e * 100.0);
            if e > 0.0 {
                for l in got.lines() {
                    let _ = writeln!(rep, "      | {}", l.replace('\t', " \u{2192} "));
                }
            }
        };
        for (ui, &up) in ups.iter().enumerate() {
            let t = Instant::now();
            let (lines, _) = recognize_scaled(&px, s.w, s.h, up)?;
            let took = ms(t);
            show(format!("x{up}"), to_text(&lines).0, took, ui, &mut totals);
        }
        let t = Instant::now();
        let r = recognize(&px, s.w, s.h, s.scale)?;
        let took = ms(t);
        show(format!("Clack (x{:.2})", crate::ocr::upscale_for(s.w, s.h, s.scale)), r.all(), took, ups.len(), &mut totals);
    }
    let _ = writeln!(rep, "\nmean CER over the scored samples:");
    for (ui, &up) in ups.iter().enumerate() {
        let _ = writeln!(rep, "  x{up}: {:.2}%", totals[ui].0 / totals[ui].1.max(1) as f64 * 100.0);
    }
    let k = ups.len();
    let _ = writeln!(rep, "  Clack's choice: {:.2}%", totals[k].0 / totals[k].1.max(1) as f64 * 100.0);
    std::thread::sleep(std::time::Duration::from_secs(1));
    let _ = writeln!(rep, "private memory: {mem0:.0} MB before any recognition, {:.0} MB after {} (a second later)", private_mb(), 4 * 12);

    // Real screens: times and line counts only (their text stays on this machine).
    let _ = writeln!(rep, "\nmonitor captures (text not written):");
    let mut dup = crate::capture::Duplicator::default();
    let cap = Capture::grab(&g, &mut dup, false).map_err(|e| e.to_string())?;
    let (ox, oy) = (cap.origin_x, cap.origin_y);
    for m in cap.monitors.clone() {
        let c = windows::Win32::Foundation::POINT { x: (m.rect.cx() as i32) + ox, y: (m.rect.cy() as i32) + oy };
        let shot = crate::capture::grab_monitor(&g, &mut dup, c).map_err(|e| e.to_string())?;
        let t = Instant::now();
        let n = recognize(&shot.bgra, shot.w, shot.h, shot.scale).map(|r| r.rows(0, r.words.len().saturating_sub(1))).unwrap_or(0);
        let _ = writeln!(
            rep,
            "  {}x{} at {}x (x{:.2}): {n} rows in {:.0} ms",
            shot.w,
            shot.h,
            shot.scale,
            crate::ocr::upscale_for(shot.w, shot.h, shot.scale),
            ms(t)
        );
    }
    Ok(())
}

/// `--dev-text-live <dir>`: the real overlay in Text mode on every monitor. A test page with
/// known text (a heading, a paragraph, an address line, a small table) is shown on each
/// monitor at its DPI; the overlay opens on a fresh capture and an area is dragged over the page
/// as a user selects text. The hand-over goes through the OCR worker as in the app. Reports
/// the time from release to the text being ready, the error rate and which expected lines
/// did not come back exactly; nothing recognized is written, and a hand-over that is not
/// exactly the dragged area is not read at all. Screenshots show only the test page and the
/// mode bar. The clipboard is not touched. **Shows windows over every monitor for a few seconds: ask the owner first.**
pub fn text_live(out: &Path) -> i32 {
    let mut rep = String::new();
    let _ = std::fs::create_dir_all(out);
    let r = text_live_run(out, &mut rep);
    if let Err(e) = &r {
        let _ = writeln!(rep, "FAILED: {e}");
    }
    let _ = std::fs::write(out.join("text-live.txt"), &rep);
    match r {
        Ok(0) => 0,
        _ => 1,
    }
}

/// (x, y, size, semibold, text) in DIPs; the same text as the clipboard should get.
const TEXT_PAGE: [(f32, f32, f32, bool, &str); 13] = [
    (24.0, 20.0, 16.0, true, "Release notes 0.1.5"),
    (24.0, 54.0, 12.0, false, "Copy the text in any area of the screen with Text mode."),
    (24.0, 74.0, 12.0, false, "Recognition runs on this PC; nothing is uploaded."),
    (24.0, 94.0, 12.0, false, "Contact: support@example.com or https://example.com/clack"),
    (24.0, 128.0, 12.0, true, "Monitor"),
    (204.0, 128.0, 12.0, true, "Scale"),
    (304.0, 128.0, 12.0, true, "Time"),
    (24.0, 150.0, 12.0, false, "Portrait"),
    (204.0, 150.0, 12.0, false, "100%"),
    (304.0, 150.0, 12.0, false, "42 ms"),
    (24.0, 172.0, 12.0, false, "Laptop"),
    (204.0, 172.0, 12.0, false, "200%"),
    (304.0, 172.0, 12.0, false, "18 ms"),
];
const TEXT_PAGE_EXPECT: &str = "Release notes 0.1.5\nCopy the text in any area of the screen with Text mode.\n\
Recognition runs on this PC; nothing is uploaded.\nContact: support@example.com or https://example.com/clack\n\
Monitor\tScale\tTime\nPortrait\t100%\t42 ms\nLaptop\t200%\t18 ms";
const TEXT_PAGE_DIP: (f32, f32) = (560.0, 204.0);

unsafe extern "system" fn text_page_proc(hwnd: windows::Win32::Foundation::HWND, msg: u32, wp: windows::Win32::Foundation::WPARAM, lp: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// A topmost, non-activating window showing `TEXT_PAGE` at `scale`, centred in `work`
/// (screen coordinates). Returns the window, its surface and its screen rect.
fn text_page(g: &Gfx, hinst: windows::Win32::Foundation::HINSTANCE, work: Rect, scale: f32) -> Result<(windows::Win32::Foundation::HWND, crate::gfx::Surface, Rect), String> {
    use windows::Win32::Graphics::DirectWrite::*;
    let (w, h) = ((TEXT_PAGE_DIP.0 * scale).round(), (TEXT_PAGE_DIP.1 * scale).round());
    let r = Rect::xywh((work.cx() - w * 0.5).round(), (work.cy() - h * 0.5).round(), w, h);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            w!("clack.dev-textpage"),
            w!("Clack text test page"),
            WS_POPUP,
            r.x0 as i32,
            r.y0 as i32,
            w as i32,
            h as i32,
            None,
            None,
            Some(hinst),
            None,
        )
    }
    .map_err(|e| e.to_string())?;
    let mut sf = crate::gfx::Surface::new(g, hwnd, w as u32, h as u32).map_err(|e| e.to_string())?;
    let mut layouts = Vec::new();
    for (x, y, size, bold, text) in TEXT_PAGE {
        let fam = crate::util::wide("Segoe UI");
        let f = unsafe {
            g.dwrite.CreateTextFormat(
                windows::core::PCWSTR(fam.as_ptr()),
                None,
                if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL },
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size * scale,
                w!("en-us"),
            )
        }
        .map_err(|e| e.to_string())?;
        let t: Vec<u16> = text.encode_utf16().collect();
        let l = unsafe { g.dwrite.CreateTextLayout(&t, &f, 10_000.0, 1_000.0) }.map_err(|e| e.to_string())?;
        layouts.push((l, Pt::new((x * scale).round(), (y * scale).round())));
    }
    sf.begin(g).map_err(|e| e.to_string())?;
    g.fill_rect(Rect::xywh(0.0, 0.0, w, h), crate::util::Color::hex(0xFFFFFF));
    g.stroke_rect(Rect::xywh(0.5, 0.5, w - 1.0, h - 1.0), 1.0, crate::util::Color::hex(0xD0D0D0));
    for (l, p) in &layouts {
        g.draw_layout(l, *p, crate::util::Color::hex(0x1B1B1B));
    }
    sf.end(g).map_err(|e| e.to_string())?;
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    Ok((hwnd, sf, r))
}

fn text_live_run(out: &Path, rep: &mut String) -> Result<usize, String> {
    use crate::overlay::Action;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let g = Gfx::new().map_err(|e| e.to_string())?;
    let hinst: windows::Win32::Foundation::HINSTANCE = unsafe { GetModuleHandleW(None).map_err(|e| e.to_string())?.into() };
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(text_page_proc),
            hInstance: hinst,
            lpszClassName: w!("clack.dev-textpage"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
    // Receives the OCR worker's WM_OCR_DONE, as the app's main window does.
    let notify = unsafe {
        CreateWindowExW(Default::default(), w!("clack.dev-textpage"), w!(""), WS_POPUP, 0, 0, 1, 1, Some(HWND_MESSAGE), None, Some(hinst), None)
    }
    .map_err(|e| e.to_string())?;
    let mut dup = crate::capture::Duplicator::default();
    let layout = Capture::layout(&g).map_err(|e| e.to_string())?;
    let (ox, oy) = (layout.origin_x as f32, layout.origin_y as f32);
    let monitors = layout.monitors.clone();
    drop(layout);
    let mut ov = crate::overlay::Overlay::dev_live(&g).map_err(|e| e.to_string())?;
    ov.set_keys(default_keys());
    let cfg = crate::config::Config::default();
    let mut bad = 0usize;
    let _ = writeln!(rep, "Text mode, live: real overlay windows, real capture, the OCR worker; expected text:\n{TEXT_PAGE_EXPECT}\n");
    let mem_before = private_mb();

    // Waits for the worker's result like the app's message loop, painting the overlay's
    // fade-out in between; returns it and the time.
    let wait_ocr = |t0: Instant, ov: &mut crate::overlay::Overlay| -> Result<(crate::ocr::Outcome, f64), String> {
        let mut frames = 0;
        loop {
            let mut msg = MSG::default();
            if unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == crate::ocr::WM_OCR_DONE {
                    let o = unsafe { Box::from_raw(msg.lParam.0 as *mut crate::ocr::Outcome) };
                    return Ok((*o, ms(t0)));
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            } else if t0.elapsed().as_secs() > 20 {
                return Err("no OCR result within 20 s".into());
            } else if frames < 8 {
                ov.dev_paint(&g);
                frames += 1;
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    };

    for (mi, m) in monitors.iter().enumerate() {
        let work = m.work.offset(ox, oy);
        let (page, _sf, pr) = text_page(&g, hinst, work, m.scale)?;
        pump_all(150);
        let t = Instant::now();
        let cap = Capture::grab(&g, &mut dup, true).map_err(|e| e.to_string())?;
        let t_cap = ms(t);
        let t = Instant::now();
        ov.begin_text(&g, cap, &cfg).map_err(|e| e.to_string())?;
        let t_open = ms(t);
        ov.dev_settle();
        ov.dev_paint(&g);
        let _ = writeln!(rep, "monitor #{mi} ({}x{} at {}x): capture {t_cap:.0} ms, overlay up in Text mode {t_open:.0} ms", m.rect.w(), m.rect.h(), m.scale);
        // Overlay coordinates of the page.
        let p = pr.offset(-ox, -oy);
        if mi == 0 {
            if let Some((bar, _)) = ov.dev_mode_bar(&g) {
                let crop = bar.inflate(8.0 * m.scale).round();
                let (px, w, h) = ov.dev_frame(&g, crop).map_err(|e| e.to_string())?;
                save_png(&out.join("mode-bar-text.png"), &px, w, h)?;
            }
        }
        // Drag over the page (inside its border), as a user selects text.
        let (a, b) = (Pt::new(p.x0 + 6.0 * m.scale, p.y0 + 6.0 * m.scale), Pt::new(p.x1 - 6.0 * m.scale, p.y1 - 6.0 * m.scale));
        let want_size = ((b.x - a.x).round() as u32, (b.y - a.y).round() as u32);
        ov.dev_input(&g, WM_MOUSEMOVE, 0, a);
        ov.dev_input(&g, WM_LBUTTONDOWN, 1, a);
        for k in 1..=12 {
            ov.dev_input(&g, WM_MOUSEMOVE, 1, a.lerp(b, k as f32 / 12.0));
            ov.dev_paint(&g);
        }
        // Only the page itself: the shot must not hold anything else from the screen.
        let (px, w, h) = ov.dev_frame(&g, p.round()).map_err(|e| e.to_string())?;
        save_png(&out.join(format!("m{mi}-text-drag.png")), &px, w, h)?;
        let action = ov.dev_input(&g, WM_LBUTTONUP, 0, b);
        let t0 = Instant::now();
        let Action::Recognize { id, bgra, w, h, scale } = action else {
            bad += 1;
            let _ = writeln!(rep, "  UNEXPECTED: releasing the area did not ask to read it");
            ov.dev_hide(&g);
            unsafe {
                let _ = DestroyWindow(page);
            }
            continue;
        };
        // Never read anything but the test page (no screen content in this report).
        if (w, h) != want_size {
            bad += 1;
            let _ = writeln!(rep, "  UNEXPECTED: asked to read {w}x{h}, not the dragged {}x{}; not read", want_size.0, want_size.1);
            ov.dev_hide(&g);
            unsafe {
                let _ = DestroyWindow(page);
            }
            continue;
        }
        let direct = bgra.clone();
        crate::ocr::spawn(crate::ocr::Job { id, bgra, w, h, scale }, notify);
        let (o, took) = wait_ocr(t0, &mut ov)?;
        let all = match &o.result {
            Ok(r) => r.all(),
            Err(e) => {
                bad += 1;
                let _ = writeln!(rep, "  UNEXPECTED: {e}");
                ov.dev_hide(&g);
                unsafe {
                    let _ = DestroyWindow(page);
                }
                continue;
            }
        };
        // The overlay stays open: the words show over the area.
        ov.text_ready(&g, o);
        ov.dev_paint(&g);
        let shown = ms(t0);
        // The recognition alone, on this thread (engine warm).
        let t = Instant::now();
        let _ = crate::ocr::with_winrt(|| crate::ocr::recognize(&direct, w, h, scale));
        let alone = ms(t);
        let got = all.replace("\r\n", "\n");
        let e = cer(TEXT_PAGE_EXPECT, &got);
        let words = ov.dev_words();
        let _ = writeln!(
            rep,
            "  area {w}x{h} at {scale}x, x{:.2}: release -> words shown {shown:.0} ms (worker {took:.0}, recognition alone {alone:.0}); {} words; Copy all CER {:.1}%",
            crate::ocr::upscale_for(w, h, scale),
            words.len(),
            e * 100.0
        );
        let rows: Vec<&str> = got.lines().collect();
        for line in TEXT_PAGE_EXPECT.lines().filter(|l| !rows.contains(l)) {
            let _ = writeln!(rep, "    not exact: {}", line.replace('\t', " \u{2192} "));
        }
        if e > 0.02 {
            bad += 1;
            let _ = writeln!(rep, "    UNEXPECTED: more than 2% wrong");
        }
        // Drag over the second line's words, then Copy: exactly that line.
        let first = words.iter().position(|(_, t)| t == "Copy");
        let last = first.and_then(|f| words.iter().skip(f).position(|(_, t)| t == "mode.").map(|k| f + k));
        if let (Some(f), Some(l)) = (first, last) {
            let (fa, la) = (words[f].0, words[l].0);
            ov.dev_input(&g, WM_MOUSEMOVE, 0, fa.center());
            ov.dev_input(&g, WM_LBUTTONDOWN, 1, fa.center());
            for k in 1..=10 {
                ov.dev_input(&g, WM_MOUSEMOVE, 1, fa.center().lerp(la.center(), k as f32 / 10.0));
                ov.dev_paint(&g);
            }
            ov.dev_input(&g, WM_LBUTTONUP, 0, la.center());
            ov.dev_paint(&g);
            let (px, pw, ph) = ov.dev_frame(&g, p.round()).map_err(|e| e.to_string())?;
            save_png(&out.join(format!("m{mi}-text-words.png")), &px, pw, ph)?;
            let cr = ov.dev_button(&g, Btn::TextCopy).ok_or("no Copy button")?;
            ov.dev_input(&g, WM_MOUSEMOVE, 0, cr.center());
            ov.dev_input(&g, WM_LBUTTONDOWN, 1, cr.center());
            match ov.dev_input(&g, WM_LBUTTONUP, 0, cr.center()) {
                Action::CopyText { text, rows: 1, .. } if text == "Copy the text in any area of the screen with Text mode." => {
                    let _ = writeln!(rep, "    drag over line 2 + Copy: exactly that line");
                }
                Action::CopyText { rows, .. } => {
                    bad += 1;
                    let _ = writeln!(rep, "    UNEXPECTED: drag over line 2 copied something else ({rows} rows)");
                }
                _ => {
                    bad += 1;
                    let _ = writeln!(rep, "    UNEXPECTED: Copy did not copy");
                }
            }
        } else {
            let _ = writeln!(rep, "    line 2's first and last words were not read exactly; drag not tried");
        }
        for _ in 0..12 {
            ov.dev_paint(&g); // the fade-out after Copy
        }
        ov.dev_hide(&g);
        pump_all(60);
        unsafe {
            let _ = DestroyWindow(page);
        }
        pump_all(60);
    }
    unsafe {
        let _ = DestroyWindow(notify);
    }
    pump_all(1000);
    let _ = writeln!(rep, "\nprivate memory: {mem_before:.0} MB before the first recognition, {:.0} MB a second after the last", private_mb());
    Ok(bad)
}

fn private_mb() -> f64 {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut PROCESS_MEMORY_COUNTERS, c.cb);
    }
    c.PrivateUsage as f64 / 1048576.0
}

/// Dispatches every message for `ms` milliseconds (paints included).
fn pump_all(ms_: u64) {
    let t = Instant::now();
    while t.elapsed().as_millis() < ms_ as u128 {
        let mut msg = MSG::default();
        if unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        } else {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}
