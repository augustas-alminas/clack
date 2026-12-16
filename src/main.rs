//! Clack — fast, native Windows screen snipper, annotator, and GIF/MP4 recorder.
//!
//! Runs as a tray app. Press the Snip shortcut (default Win+Shift+A) or run `clack --snip`
//! to freeze the screen, select an area, annotate it, and press Ctrl+C: the image is saved
//! as a real PNG file first and that file (plus the pixels) is placed on the clipboard.

#![windows_subsystem = "windows"]

mod annot;
mod app;
mod art;
mod capture;
mod clipboard;
mod config;
mod crosshair;
#[allow(dead_code)]
mod cursor;
#[cfg(feature = "devtools")]
mod devtools;
mod editor;
mod export;
mod gfx;
mod hotkey;
mod icons;
mod imageio;
mod imgedit;
mod mp4;
mod ocr;
mod overlay;
mod pngfast;
mod quant;
mod recbar;
mod recexport;
// Screen recording: wired into the UI step by step; parts are unused until then.
#[allow(dead_code)]
mod recfile;
#[allow(dead_code)]
mod record;
mod settings;
mod theme;
mod toast;
mod tray;
mod updater;
mod util;

use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, LPARAM, WPARAM};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::*;

const USAGE: &str = "Clack — screen snipper, annotator, and GIF/MP4 recorder

Usage:
  clack                Start in the tray (or open Settings if already running)
  clack --snip         Start a snip (bind to any key in your keyboard or macro tool)
  clack --screen       Save and copy the monitor under the cursor, no overlay
  clack --text         Select an area and copy the text in it
  clack --record       Show or hide the recording area picker (while recording: discard)
  clack --record-start Start recording the selected area, or stop and keep a recording
  clack --settings     Open the Settings window
  clack --background   Start silently in the tray (used for \"Start with Windows\")
  clack --quit         Quit the running instance

In the overlay:
  Drag              Select an area (click = snap to window or screen)
  Tab / Shift+Tab   Area, Window, Screen   Ctrl+R  Switch snip / record
  Ctrl+T            Switch to text; with an area selected, copy its text
  Ctrl+E            Open in image editor
  Ctrl+C / Enter    Save PNG and copy the file to the clipboard
  Ctrl+S            Save only          Esc     Close
  V P H A L R E T N B   Tools          1-8     Colors     [ ]  Size
  (Overlay and tool keys can be changed in Settings > Overlay keys.)
  Ctrl+Z / Ctrl+Y   Undo / redo        Ctrl+A  Whole monitor
";

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // Lossy: the first argument can come from outside (an `ms-screenclip:` link).
    let arg = std::env::args_os().nth(1).map(|a| a.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let arg = arg.trim_start_matches(['-', '/']);
    let start = match arg {
        "" => app::Start::Normal,
        "snip" | "s" => app::Start::Snip,
        "screen" | "fullscreen" => app::Start::Screen,
        "text" | "ocr" => app::Start::Text,
        "record" | "rec" => app::Start::Record,
        "record-start" | "rec-start" | "record-stop" => app::Start::RecordStart,
        "settings" | "config" => app::Start::Settings,
        "background" | "bg" | "tray" => app::Start::Background,
        uri if uri.starts_with(tray::SCREENCLIP_SCHEME) => match screenclip_start(uri) {
            Some(start) => start,
            None => return,
        },
        #[cfg(feature = "devtools")]
        "dev-shot" => std::process::exit(devtools::shot(std::path::Path::new(&std::env::args().nth(2).unwrap_or_default()))),
        #[cfg(feature = "devtools")]
        "dev-overlay-bench" => std::process::exit(devtools::overlay_bench(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-shot-window" => std::process::exit(devtools::shot_window(std::path::Path::new(&std::env::args().nth(2).unwrap_or_default()))),
        #[cfg(feature = "devtools")]
        "dev-record-bench" => {
            let out = std::env::args().nth(2).unwrap_or_else(|| ".".into());
            let secs = std::env::args().nth(3).and_then(|s| s.parse().ok()).unwrap_or(4.0);
            std::process::exit(devtools::record_bench(std::path::Path::new(&out), secs));
        }
        #[cfg(feature = "devtools")]
        "dev-editor-live" => std::process::exit(devtools::editor_live(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-mp4-bench" => std::process::exit(devtools::mp4_bench(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-gif-bench" => std::process::exit(devtools::gif_bench(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-editor-bench" => std::process::exit(devtools::editor_bench(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-imgedit" => std::process::exit(devtools::imgedit_harness(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-text-live" => std::process::exit(devtools::text_live(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-ocr" => std::process::exit(devtools::ocr_bench(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-imgedit-live" => std::process::exit(devtools::imgedit_live(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-exclude-check" => std::process::exit(devtools::exclude_check(std::path::Path::new(&std::env::args().nth(2).unwrap_or_else(|| ".".into())))),
        #[cfg(feature = "devtools")]
        "dev-hotkey" => std::process::exit(devtools::hotkey_free(&std::env::args().nth(2).unwrap_or_default())),
        #[cfg(feature = "devtools")]
        "dev" => {
            let out = std::env::args().nth(2).unwrap_or_else(|| ".".into());
            std::process::exit(devtools::run(std::path::Path::new(&out)));
        }
        "quit" | "exit" => {
            forward(app::CMD_QUIT);
            return;
        }
        "update-user-path" => {
            let op = std::env::args().nth(2).unwrap_or_default().to_ascii_lowercase();
            let dir = std::env::var_os("CLACK_INSTDIR")
                .map(std::path::PathBuf::from)
                .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())));
            let ok = match (op.as_str(), dir) {
                ("add", Some(d)) => tray::update_user_path(true, &d),
                ("remove", Some(d)) => tray::update_user_path(false, &d),
                _ => false,
            };
            std::process::exit(if ok { 0 } else { 1 });
        }
        _ => {
            let text = util::wide(USAGE);
            unsafe {
                MessageBoxW(None, windows::core::PCWSTR(text.as_ptr()), w!("Clack"), MB_OK | MB_ICONINFORMATION);
            }
            return;
        }
    };

    // Single instance per session. A second launch forwards its command and exits.
    let _mutex = unsafe { CreateMutexW(None, false, w!("Local\\clack.single-instance")) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let cmd = match start {
            app::Start::Background => return,
            app::Start::Snip => app::CMD_SNIP,
            app::Start::Screen => app::CMD_SCREEN,
            app::Start::Text => app::CMD_TEXT,
            app::Start::Record => app::CMD_RECORD,
            app::Start::RecordStart => app::CMD_RECORD_START,
            app::Start::RecordPicker => app::CMD_RECORD_PICKER,
            app::Start::Normal | app::Start::Settings => app::CMD_SETTINGS,
        };
        forward(cmd);
        return;
    }
    if arg == "quit" {
        return;
    }
    std::process::exit(app::run(start));
}

/// What an `ms-screenclip:` launch starts. Windows opens the protocol's default app for
/// Win+Shift+S (and Print Screen, when set to open screen capture), and any app or web page
/// can open such a link. So the URI only ever picks between a snip and the record picker
/// (`ms-screenclip://capture/video`, or the older `ms-screenclip:?type=recording`);
/// everything else in it is ignored. `ms-screenclip://discover` asks what the app can do and
/// expects no capture UI: `None`.
fn screenclip_start(uri: &str) -> Option<app::Start> {
    let rest = uri.strip_prefix(tray::SCREENCLIP_SCHEME).unwrap_or(uri);
    let rest = rest.split('#').next().unwrap_or_default();
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let path = path.trim_matches('/');
    if path.starts_with("discover") {
        return None;
    }
    let recording = path.ends_with("video") || query.split('&').any(|pair| pair == "type=recording");
    Some(if recording { app::Start::RecordPicker } else { app::Start::Snip })
}

/// Sends a command to the running instance (if any).
fn forward(cmd: usize) {
    unsafe {
        if let Ok(h) = FindWindowW(app::MAIN_CLASS, None) {
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            // Let the running instance take the foreground for its overlay.
            let _ = AllowSetForegroundWindow(pid);
            let _ = PostMessageW(Some(h), app::WM_COMMAND_FROM_CLI, WPARAM(cmd), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenclip_uris_pick_snip_or_record_picker() {
        for uri in ["ms-screenclip:", "ms-screenclip:?source=hotkey", "ms-screenclip://capture/image?redirect-uri=app://video"] {
            assert_eq!(screenclip_start(uri), Some(app::Start::Snip), "{uri}");
        }
        for uri in ["ms-screenclip://capture/video?user-agent=x", "ms-screenclip:?source=hotkey&type=recording"] {
            assert_eq!(screenclip_start(uri), Some(app::Start::RecordPicker), "{uri}");
        }
        assert_eq!(screenclip_start("ms-screenclip://discover?redirect-uri=app://x"), None);
    }
}
