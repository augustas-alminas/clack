//! Text recognition for the overlay's Text mode with Windows' built-in OCR
//! (`Windows.Media.Ocr`): on the device, in the languages whose Windows OCR pack is installed.
//! A job runs on its own worker thread and reports back to the main window with `WM_OCR_DONE`.
//! The result is the words in reading order with their bounds, so any run of them can be
//! copied as text laid out like the screen (rows, and tabs between far-apart pieces).

use windows::core::Interface;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::IMemoryBufferByteAccess;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;

use crate::util::Rect;

pub const WM_OCR_DONE: u32 = WM_APP + 22;
/// `LPARAM`: a boxed `Option<String>`, the OCR language's display name (see `probe_language`).
pub const WM_OCR_LANGUAGE: u32 = WM_APP + 23;

pub struct Job {
    pub id: u64,
    /// Top-down BGRA rows, stride = w * 4.
    pub bgra: Vec<u8>,
    pub w: u32,
    pub h: u32,
    /// DPI scale of the monitor the pixels come from (1.0 = 100%).
    pub scale: f32,
}

pub struct Outcome {
    pub id: u64,
    pub result: Result<Recognized, String>,
}

/// What joins a word to the one before it in the copied text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sep {
    /// First word, or a language written without spaces.
    None,
    Space,
    /// The next piece of the same row, far away (a table cell, a label's value).
    Tab,
    Newline,
}

impl Sep {
    pub fn as_str(self) -> &'static str {
        match self {
            Sep::None => "",
            Sep::Space => " ",
            Sep::Tab => "\t",
            Sep::Newline => "\r\n",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    /// Bounds in the recognized image's pixels.
    pub rect: Rect,
    pub text: String,
    pub sep: Sep,
}

pub struct Recognized {
    /// Every word in reading order.
    pub words: Vec<Word>,
}

impl Recognized {
    /// Words `a..=b` (reading order) as clipboard text: CRLF between rows.
    pub fn text(&self, a: usize, b: usize) -> String {
        let mut s = String::new();
        for (i, w) in self.words.iter().enumerate().take(b.saturating_add(1)).skip(a) {
            if i > a {
                s.push_str(w.sep.as_str());
            }
            s.push_str(&w.text);
        }
        s
    }

    #[cfg(any(test, feature = "devtools"))]
    pub fn all(&self) -> String {
        self.text(0, self.words.len().saturating_sub(1))
    }

    /// Rows that words `a..=b` span.
    pub fn rows(&self, a: usize, b: usize) -> usize {
        if self.words.is_empty() {
            return 0;
        }
        1 + self.words.iter().take(b.saturating_add(1)).skip(a + 1).filter(|w| w.sep == Sep::Newline).count()
    }
}

/// A recognized line: its bounds and text, and its words (source pixels).
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub rect: Rect,
    pub text: String,
    pub words: Vec<(Rect, String)>,
}

pub fn spawn(job: Job, notify: HWND) {
    let hwnd = notify.0 as isize;
    std::thread::Builder::new()
        .name("clack-ocr".into())
        .spawn(move || {
            let notify = HWND(hwnd as *mut _);
            let id = job.id;
            let result = with_winrt(|| recognize(&job.bgra, job.w, job.h, job.scale));
            let ptr = Box::into_raw(Box::new(Outcome { id, result }));
            unsafe {
                if PostMessageW(Some(notify), WM_OCR_DONE, WPARAM(0), LPARAM(ptr as isize)).is_err() {
                    drop(Box::from_raw(ptr));
                }
            }
        })
        .expect("spawn OCR thread");
}

/// Finds the OCR language on a worker thread (creating the engine reads its model from disk)
/// and posts it to `notify` with `WM_OCR_LANGUAGE`.
pub fn probe_language(notify: HWND) {
    let hwnd = notify.0 as isize;
    let _ = std::thread::Builder::new().name("clack-ocr-language".into()).spawn(move || {
        let ptr = Box::into_raw(Box::new(with_winrt(language)));
        unsafe {
            if PostMessageW(Some(HWND(hwnd as *mut _)), WM_OCR_LANGUAGE, WPARAM(0), LPARAM(ptr as isize)).is_err() {
                drop(Box::from_raw(ptr));
            }
        }
    });
}

/// Runs `f` with the thread in the multithreaded apartment (WinRT's blocking waits need it).
pub fn with_winrt<T>(f: impl FnOnce() -> T) -> T {
    let inited = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let r = f();
    if inited {
        unsafe { CoUninitialize() };
    }
    r
}

/// The OCR language Clack would use (the first of the user's Windows languages that has an
/// OCR pack), or `None` when no OCR language is installed. Call from an MTA thread or one that
/// does not mind a short block.
pub fn language() -> Option<String> {
    let engine = OcrEngine::TryCreateFromUserProfileLanguages().ok()?;
    let lang = engine.RecognizerLanguage().ok()?;
    lang.DisplayName().ok().map(|s| s.to_string())
}

/// Pixels the engine is given at most after enlarging (time grows with them: about 0.4 s for
/// 7 MP); larger images are enlarged less.
const UPSCALE_BUDGET: f32 = 12.0e6;

/// How much to enlarge a capture before recognition. The engine reads text about 20 px tall
/// or more well and misses much of the 9–12 px text of a 100% screen; on the `--dev-ocr`
/// corpus enlarging 100% text twice cut the character error rate from 15% to 2%, while 200%
/// text was already exact. So: twice at 100%, nothing at 200%, within the pixel budget.
pub fn upscale_for(w: u32, h: u32, scale: f32) -> f32 {
    let want = (2.0 / scale.max(0.5)).clamp(1.0, 2.0);
    let fit = (UPSCALE_BUDGET / (w as f32 * h as f32).max(1.0)).sqrt();
    want.min(fit).max(1.0)
}

/// Recognizes the text in a BGRA capture from a monitor at DPI `scale`: its words in reading
/// order. Blocks; run it on a worker thread.
pub fn recognize(bgra: &[u8], w: u32, h: u32, scale: f32) -> Result<Recognized, String> {
    let (lines, _) = recognize_scaled(bgra, w, h, upscale_for(w, h, scale))?;
    Ok(Recognized { words: to_words(&lines) })
}

/// Recognition with the image scaled by `up` first; lines in the engine's own order, bounds
/// in source pixels.
pub fn recognize_scaled(bgra: &[u8], w: u32, h: u32, up: f32) -> Result<(Vec<Line>, String), String> {
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .map_err(|_| "Windows has no text recognition language installed".to_string())?;
    let language = engine.RecognizerLanguage().and_then(|l| l.DisplayName()).map(|s| s.to_string()).unwrap_or_default();
    // The engine takes at most `MaxImageDimension` pixels a side (10000 here); larger
    // selections are scaled down to fit.
    let max = OcrEngine::MaxImageDimension().unwrap_or(4096).max(256);
    let k = up.min(max as f32 / w.max(h) as f32);
    let (sw, sh) = (((w as f32 * k) as u32).max(1), ((h as f32 * k) as u32).max(1));
    let scaled;
    let px: &[u8] = if (sw, sh) != (w, h) {
        scaled = crate::imageio::ImageBuf::from_pbgra(w, h, bgra.to_vec()).resize_bilinear(sw, sh).pixels;
        &scaled
    } else {
        bgra
    };
    let bitmap = software_bitmap(px, sw, sh).map_err(|e| format!("Couldn't prepare the image: {e}"))?;
    let result = engine
        .RecognizeAsync(&bitmap)
        .and_then(|op| op.join())
        .map_err(|e| format!("Text recognition failed: {e}"))?;
    let mut lines = Vec::new();
    for line in result.Lines().map_err(|e| e.to_string())? {
        let text = line.Text().map(|s| s.to_string()).unwrap_or_default();
        let mut rect: Option<Rect> = None;
        let mut words = Vec::new();
        for word in line.Words().map_err(|e| e.to_string())? {
            if let (Ok(b), Ok(t)) = (word.BoundingRect(), word.Text()) {
                let r = Rect::xywh(b.X / k, b.Y / k, b.Width / k, b.Height / k);
                rect = Some(rect.map_or(r, |a| a.union(&r)));
                words.push((r, t.to_string()));
            }
        }
        if let (Some(rect), false) = (rect, text.trim().is_empty()) {
            lines.push(Line { rect, text, words });
        }
    }
    Ok((lines, language))
}

fn software_bitmap(bgra: &[u8], w: u32, h: u32) -> windows::core::Result<SoftwareBitmap> {
    let bitmap = SoftwareBitmap::CreateWithAlpha(BitmapPixelFormat::Bgra8, w as i32, h as i32, BitmapAlphaMode::Premultiplied)?;
    {
        let buffer = bitmap.LockBuffer(BitmapBufferAccessMode::Write)?;
        let plane = buffer.GetPlaneDescription(0)?;
        let reference = buffer.CreateReference()?;
        let access: IMemoryBufferByteAccess = reference.cast()?;
        let (mut data, mut cap) = (std::ptr::null_mut(), 0u32);
        unsafe { access.GetBuffer(&mut data, &mut cap)? };
        let row = w as usize * 4;
        let (stride, start) = (plane.Stride as usize, plane.StartIndex as usize);
        if data.is_null() || start + stride * (h as usize - 1) + row > cap as usize || bgra.len() < row * h as usize {
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL));
        }
        let dst = unsafe { std::slice::from_raw_parts_mut(data, cap as usize) };
        for y in 0..h as usize {
            dst[start + y * stride..start + y * stride + row].copy_from_slice(&bgra[y * row..(y + 1) * row]);
        }
        reference.Close()?;
        buffer.Close()?;
    }
    Ok(bitmap)
}

/// Reading order: lines that share a row (their vertical centres within half a line height
/// of each other), rows top to bottom, each row left to right.
pub fn rows(lines: &[Line]) -> Vec<Vec<usize>> {
    let mut idx: Vec<usize> = (0..lines.len()).collect();
    idx.sort_by(|&a, &b| lines[a].rect.cy().total_cmp(&lines[b].rect.cy()));
    let mut rows: Vec<Vec<usize>> = Vec::new();
    for i in idx {
        let r = lines[i].rect;
        let joins = rows.last().is_some_and(|row| {
            let last = lines[*row.last().unwrap_or(&i)].rect;
            (r.cy() - last.cy()).abs() <= 0.5 * r.h().min(last.h()).max(1.0)
        });
        if joins {
            if let Some(row) = rows.last_mut() {
                row.push(i);
            }
        } else {
            rows.push(vec![i]);
        }
    }
    for row in &mut rows {
        row.sort_by(|&a, &b| lines[a].rect.x0.total_cmp(&lines[b].rect.x0));
    }
    rows
}

/// The words in reading order, each with what joins it to the one before: a new row starts a
/// line; pieces of a row far apart (table cells, a label and its value) are joined with a tab,
/// so a table pastes into a spreadsheet as cells, close ones with a space; within a line,
/// whatever the engine's line text has between the words (a space, or nothing for languages
/// written without spaces).
pub fn to_words(lines: &[Line]) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();
    for (ri, row) in rows(lines).iter().enumerate() {
        for (k, &li) in row.iter().enumerate() {
            let line = &lines[li];
            let first = if out.is_empty() {
                Sep::None
            } else if k == 0 && ri > 0 {
                Sep::Newline
            } else {
                let (a, b) = (lines[row[k - 1]].rect, line.rect);
                if b.x0 - a.x1 > 1.5 * a.h().min(b.h()) {
                    Sep::Tab
                } else {
                    Sep::Space
                }
            };
            let mut at = 0usize;
            for (wi, (rect, text)) in line.words.iter().enumerate() {
                let sep = if wi == 0 {
                    first
                } else {
                    match line.text.get(at..).and_then(|rest| rest.find(text.as_str())) {
                        Some(0) => Sep::None,
                        _ => Sep::Space,
                    }
                };
                if let Some(i) = line.text.get(at..).and_then(|rest| rest.find(text.as_str())) {
                    at += i + text.len();
                }
                out.push(Word { rect: *rect, text: text.clone(), sep });
            }
        }
    }
    out
}

/// The whole text and its row count (the corpus harness scores this).
#[cfg(any(test, feature = "devtools"))]
pub fn to_text(lines: &[Line]) -> (String, usize) {
    let r = Recognized { words: to_words(lines) };
    (r.all(), r.rows(0, r.words.len().saturating_sub(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line whose words share its width in proportion to their length.
    fn line(x: f32, y: f32, w: f32, h: f32, t: &str) -> Line {
        let parts: Vec<&str> = t.split(' ').collect();
        let total: usize = parts.iter().map(|p| p.len()).sum::<usize>().max(1);
        let mut cx = x;
        let words = parts
            .iter()
            .map(|p| {
                let pw = w * p.len() as f32 / total as f32;
                let r = Rect::xywh(cx, y, pw, h);
                cx += pw;
                (r, p.to_string())
            })
            .collect();
        Line { rect: Rect::xywh(x, y, w, h), text: t.into(), words }
    }

    #[test]
    fn rows_go_top_down_then_left_to_right() {
        let lines = vec![
            line(400.0, 102.0, 80.0, 14.0, "right"),
            line(10.0, 200.0, 300.0, 14.0, "second row"),
            line(10.0, 100.0, 200.0, 16.0, "left"),
            line(10.0, 10.0, 200.0, 20.0, "Title"),
        ];
        assert_eq!(rows(&lines), vec![vec![3], vec![2, 0], vec![1]]);
        assert_eq!(to_text(&lines), ("Title\r\nleft\tright\r\nsecond row".to_string(), 3));
    }

    #[test]
    fn close_lines_stay_separate_rows() {
        // 14 px lines 18 px apart: their centres differ by more than half a line height.
        let lines = vec![line(0.0, 18.0, 100.0, 14.0, "b"), line(0.0, 0.0, 100.0, 14.0, "a"), line(0.0, 36.0, 100.0, 14.0, "c")];
        assert_eq!(to_text(&lines).0, "a\r\nb\r\nc");
    }

    #[test]
    fn near_pieces_join_with_a_space_far_ones_with_a_tab() {
        // A line the engine split at a wide space stays one sentence; table cells get tabs.
        let lines = vec![
            line(0.0, 0.0, 60.0, 14.0, "Lukas"),
            line(70.0, 0.0, 40.0, 14.0, "10:42"),
            line(0.0, 30.0, 80.0, 14.0, "Monitor arm"),
            line(200.0, 30.0, 10.0, 14.0, "2"),
            line(300.0, 30.0, 40.0, 14.0, "89.90"),
        ];
        assert_eq!(to_text(&lines).0, "Lukas 10:42\r\nMonitor arm\t2\t89.90");
    }

    #[test]
    fn a_run_of_words_copies_with_its_layout() {
        let lines = vec![line(0.0, 0.0, 200.0, 14.0, "Release notes 0.1.5"), line(0.0, 30.0, 80.0, 14.0, "Item"), line(200.0, 30.0, 40.0, 14.0, "Qty")];
        let r = Recognized { words: to_words(&lines) };
        let texts: Vec<&str> = r.words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, ["Release", "notes", "0.1.5", "Item", "Qty"]);
        assert_eq!(r.text(1, 2), "notes 0.1.5");
        assert_eq!(r.text(2, 4), "0.1.5\r\nItem\tQty");
        assert_eq!(r.text(3, 3), "Item");
        assert_eq!((r.rows(0, 4), r.rows(1, 2), r.rows(2, 3)), (2, 1, 2));
    }

    #[test]
    fn words_without_spaces_join_without_spaces() {
        // Languages written without spaces: the engine's line text has none between words.
        let words = vec![(Rect::xywh(0.0, 0.0, 14.0, 14.0), "日本".to_string()), (Rect::xywh(14.0, 0.0, 14.0, 14.0), "語".to_string())];
        let lines = vec![Line { rect: Rect::xywh(0.0, 0.0, 28.0, 14.0), text: "日本語".into(), words }];
        assert_eq!(to_text(&lines).0, "日本語");
    }

    #[test]
    fn upscale_doubles_100_percent_text_within_the_budget() {
        assert_eq!(upscale_for(800, 400, 1.0), 2.0);
        assert_eq!(upscale_for(800, 400, 2.0), 1.0);
        assert!((upscale_for(800, 400, 1.5) - 4.0 / 3.0).abs() < 1e-4);
        // A whole 5120x1440 screen at 100% is enlarged only as far as 12 MP allows.
        let k = upscale_for(5120, 1440, 1.0);
        assert!(k > 1.2 && k < 1.35, "{k}");
        // Never shrinks below the capture.
        assert_eq!(upscale_for(10_000, 10_000, 1.0), 1.0);
    }

    #[test]
    fn empty_input_gives_empty_text() {
        assert!(rows(&[]).is_empty());
        assert_eq!(to_text(&[]), (String::new(), 0));
        let r = Recognized { words: Vec::new() };
        assert_eq!((r.all(), r.rows(0, 0)), (String::new(), 0));
    }
}
