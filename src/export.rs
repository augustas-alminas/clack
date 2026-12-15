//! Background save pipeline: PNG encode (with progress) → atomic write → clipboard payload.
//! Also writes files that are already encoded (recordings). Runs on a worker thread and
//! reports back to the main window via posted messages.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::clipboard::Payload;

pub const WM_EXPORT_PROGRESS: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 20;
pub const WM_EXPORT_DONE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 21;

/// What to write.
pub enum Content {
    /// Top-down premultiplied BGRA rows, stride = w * 4: encoded as PNG (RGB or RGBA auto).
    Image(Vec<u8>),
    /// Top-down premultiplied BGRA rows, stride = w * 4: encoded as high-quality JPG (white fill).
    ImageJpg(Vec<u8>),
    /// A finished file (a recording), with its extension.
    Encoded { bytes: Arc<Vec<u8>>, ext: &'static str },
}

pub struct Job {
    pub id: u64,
    pub content: Content,
    pub w: u32,
    pub h: u32,
    pub dir: PathBuf,
    pub pattern: String,
    /// Put the file on the clipboard.
    pub copy: bool,
    /// Also put pixels (PNG + DIB) on the clipboard (images only).
    pub copy_image: bool,
}

pub struct Outcome {
    pub id: u64,
    pub result: Result<PathBuf, String>,
    pub bytes: u64,
    pub w: u32,
    pub h: u32,
    pub copy: bool,
    pub payload: Option<Payload>,
}

pub fn spawn(job: Job, notify: HWND) {
    let hwnd = notify.0 as isize;
    std::thread::Builder::new()
        .name("clack-export".into())
        .spawn(move || {
            let notify = HWND(hwnd as *mut _);
            let outcome = run(job, notify);
            let ptr = Box::into_raw(Box::new(outcome));
            unsafe {
                if PostMessageW(Some(notify), WM_EXPORT_DONE, WPARAM(0), LPARAM(ptr as isize)).is_err() {
                    drop(Box::from_raw(ptr));
                }
            }
        })
        .expect("spawn export thread");
}

/// Runs a job on the calling thread (developer harness).
#[cfg(feature = "devtools")]
pub fn run_blocking(job: Job) -> Outcome {
    run(job, HWND::default())
}

fn progress(notify: HWND, id: u64, p: f32) {
    if notify.is_invalid() {
        return;
    }
    unsafe {
        let _ = PostMessageW(
            Some(notify),
            WM_EXPORT_PROGRESS,
            WPARAM(id as usize),
            LPARAM((p.clamp(0.0, 1.0) * 1000.0) as isize),
        );
    }
}

fn run(job: Job, notify: HWND) -> Outcome {
    let mut out = Outcome {
        id: job.id,
        result: Err(String::new()),
        bytes: 0,
        w: job.w,
        h: job.h,
        copy: job.copy,
        payload: None,
    };
    progress(notify, job.id, 0.02);
    let (data, ext): (Arc<Vec<u8>>, &str) = match &job.content {
        Content::Image(bgra) => match encode_png(bgra, job.w, job.h, job.id, notify) {
            Ok(p) => (Arc::new(p), "png"),
            Err(e) => {
                out.result = Err(format!("PNG encoding failed: {e}"));
                return out;
            }
        },
        Content::ImageJpg(bgra) => match crate::imageio::encode_jpg(bgra, job.w, job.h, [255, 255, 255]) {
            Ok(j) => (Arc::new(j), "jpg"),
            Err(e) => {
                out.result = Err(format!("JPG encoding failed: {e}"));
                return out;
            }
        },
        Content::Encoded { bytes, ext } => (bytes.clone(), ext),
    };
    progress(notify, job.id, 0.92);
    let path = match write_file(&job, &data, ext) {
        Ok(p) => p,
        Err(e) => {
            out.result = Err(e);
            return out;
        }
    };
    out.bytes = data.len() as u64;
    if job.copy {
        let image = match &job.content {
            Content::Image(bgra) if job.copy_image => Some(crate::clipboard::ClipImage { bgra, w: job.w, h: job.h, png: Some(&data) }),
            Content::ImageJpg(bgra) if job.copy_image => Some(crate::clipboard::ClipImage { bgra, w: job.w, h: job.h, png: None }),
            _ => None,
        };
        out.payload = Some(Payload::build(Some(&path), image));
    }
    progress(notify, job.id, 1.0);
    out.result = Ok(path);
    out
}

fn encode_png(bgra: &[u8], w: u32, h: u32, id: u64, notify: HWND) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || bgra.len() < w as usize * h as usize * 4 {
        return Err("empty image".into());
    }
    let hwnd = notify.0 as isize;
    let last = std::sync::atomic::AtomicU32::new(0);
    Ok(crate::pngfast::encode_rgba_auto(bgra, w, h, &|p| {
        // Report in ~5% steps; called from the encoder's worker threads.
        let step = (p * 20.0) as u32;
        if last.fetch_max(step, std::sync::atomic::Ordering::Relaxed) < step {
            progress(HWND(hwnd as *mut _), id, 0.02 + 0.88 * p);
        }
    }))
}

fn write_file(job: &Job, data: &[u8], ext: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&job.dir)
        .map_err(|e| format!("Can't create folder {}: {e}", job.dir.display()))?;
    let base = file_stem(&job.pattern, job.w, job.h);
    let path = unique_path(&job.dir, &base, ext);
    let part = path.with_extension(format!("{ext}.part"));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&part)?;
        f.write_all(data)?;
        f.flush()?;
        drop(f);
        std::fs::rename(&part, &path)
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&part);
        return Err(format!("Can't write {}: {e}", path.display()));
    }
    Ok(path)
}

pub fn file_stem(pattern: &str, w: u32, h: u32) -> String {
    let t = unsafe { GetLocalTime() };
    let date = format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay);
    let time = format!("{:02}.{:02}.{:02}", t.wHour, t.wMinute, t.wSecond);
    let s = pattern
        .replace("{date}", &date)
        .replace("{time}", &time)
        .replace("{w}", &w.to_string())
        .replace("{h}", &h.to_string());
    let cleaned: String = s
        .chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() { '-' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.').to_string();
    if cleaned.is_empty() {
        format!("Snip {date} {time}")
    } else {
        cleaned
    }
}

fn unique_path(dir: &Path, base: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{base}.{ext}"));
    if !first.exists() {
        return first;
    }
    for i in 2.. {
        let p = dir.join(format!("{base} ({i}).{ext}"));
        if !p.exists() {
            return p;
        }
    }
    unreachable!()
}
