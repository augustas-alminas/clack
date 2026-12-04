# Clack

A fast, native Windows screen snipper, annotator, and GIF/MP4 recorder written in pure Rust (Win32 + Direct2D + DirectComposition + DXGI Desktop Duplication + Media Foundation — no WebViews or heavy UI frameworks).

## Why Clack

Like the Windows Snipping Tool, but **file-first and built for speed**:

- **Real files first:** Pressing `Ctrl+C` writes a real PNG to your screenshots folder, shows save progress, and places **that file** (plus the raw image pixels) on the clipboard. You never lose a screenshot to an empty or hung clipboard.
- **Responsive on multi-monitor, mixed-DPI, hybrid-GPU setups:** One overlay window per monitor with element-level dirty tracking, parallel PNG encoding, and per-monitor Desktop Duplication recording.
- **Screenshots and recordings in one lightweight tray app:** Freeze-frame capture with inline annotation, instant one-key monitor capture, and live region/window/screen recording to trimmed **GIF** or hardware-accelerated **MP4**.

## Install (Windows x64)

Windows 10/11 (x64) is supported.

1. Download **`Clack_x.y.z_x64-setup.exe`** from [GitHub Releases](https://github.com/augustas-alminas/clack/releases/latest) (a portable zip archive and `SHA256SUMS.txt` are also attached to every release).
2. Run the per-user installer — installs to `%LOCALAPPDATA%\Programs\Clack\` with no UAC prompt, adds `clack.exe` to your user `PATH`, and supports Ed25519-signed in-app updates.

> **Verification & SmartScreen:** `0.x` releases are currently unsigned open-source builds, so Windows SmartScreen may prompt on first run (**More info → Run anyway**). Verify downloads with `gh attestation verify <file> -R augustas-alminas/clack` or `SHA256SUMS.txt` — see [`SECURITY.md`](SECURITY.md#release-verification--integrity).

## Shortcuts & CLI

Clack runs quietly in the system tray. Left-click the tray icon to open Settings; right-click for the menu (Snip, Capture screen, Record, open screenshots or recordings folder, Settings, Updates, Quit).

Four global shortcuts can be customized or turned off in **Settings** — any key works, including bare `F13`–`F24` macro keys:

- **Snip** (default `Win+Shift+A`): freeze the screen, pick an area/window/monitor, annotate, and save/copy. Pressing the shortcut again closes the overlay; pressing it in the recording area picker switches to snipping.
- **Capture screen** (off by default): immediately save and copy the monitor under the cursor with no overlay.
- **Record** (off by default): show or hide the live recording area picker (in an open snip, switch to recording); while recording, stop and discard.
- **Start / stop recording** (off by default): start recording the selected area (or what the cursor points at); while recording, stop and open the editor.

Keys inside the overlay can be changed under **Settings › Overlay keys**: **Switch capture mode** (default `Tab`), **Switch snip / record** (default `Ctrl+R`) and every tool key. Each shortcut has a reset button next to it once it differs from its default, and **Reset all overlay keys** puts that page back to the defaults.

**Win+Shift+S (Windows 11):** Windows reserves this shortcut and opens the default `ms-screenclip:` app on it. To make that Clack instead of Snipping Tool, click **Set up…** next to **Win+Shift+S** in Settings and choose Clack for **MS-SCREENCLIP** on the Windows default apps page that opens. The same choice applies to `Print Screen` when Windows is set to open screen capture with it.

Every action is also available from the command line (useful for macro pads or scripts):

```sh
clack                # start in the tray (or open Settings if already running)
clack --snip         # start a snip
clack --screen       # save and copy the monitor under the cursor, no overlay
clack --record       # toggle the recording area picker (while recording: discard)
clack --record-start # start recording the selected area (while recording: stop and keep)
clack --settings     # open Settings
clack --background   # start silently in the tray (used for "Start with Windows")
clack --quit         # quit the running instance
```

### In the snipping overlay

| Input | Action |
| --- | --- |
| Mode bar (top) | **Snip** / **Record** toggle, then **Area** (drag), **Window** (click a window), **Screen** (click a monitor) |
| `Tab` / `Shift+Tab` | Next / previous capture mode (Area, Window, Screen) |
| `Ctrl+R` | Switch between snipping and recording, keeping the selected area (annotations are dropped) |
| Drag | Select an area (in any mode) |
| Right-click | Clear the selection (restores the mode bar), or close |
| Drag handles / edges | Resize the selection |
| `Ctrl+C` / `Enter` | Save PNG and copy the file (+ pixels) to the clipboard |
| `Ctrl+S` | Save PNG only |
| `Esc` | Close |
| `V P H A L R E T N B` | Move/resize, pen, highlighter, arrow, line, rectangle, ellipse, text, step number, pixelate (changeable in Settings) |
| `1`–`8`, `[` `]`, mouse wheel | Color and stroke size |
| `Ctrl+Z` / `Ctrl+Y` | Undo / redo |
| `Ctrl+A` (`+Shift`) | Select the whole monitor (or whole desktop) |
| Arrow keys (`+Shift`, `+Ctrl`) | Nudge selection (by 10 px, or resize) |
| `Shift` while drawing | Constrain to 45° lines, squares, circles, or straight strokes |

## Screen Recording (GIF & MP4)

1. **Pick an area:** Trigger **Record** (or tray → **Record**, or the record toggle / `Ctrl+R` in a snip) to open the live overlay. Drag an area or click a window/monitor on a single display, choose the capture frame rate (15–60 fps), and click **Record** (or press `Enter` / double-click).
2. **Record:** A red border marks the area alongside a compact floating bar (Stop, Pause/Resume, elapsed time, stream size, and two-click Discard). Both the border and bar are excluded from capture, and the mouse cursor is recorded on a separate track so you can toggle it later.
3. **Trim & export:** Stopping opens the editor with frame-accurate playback, a filmstrip with trim handles, a **Cursor** toggle, **GIF** or **MP4** export, frame rate, and output scaling. Background export starts automatically as soon as your settings settle so the output file size is shown live and saving is fast.
4. **Save or copy:** **Save** writes to your recordings folder (default `Videos\Clack`); **Copy** also puts the file on the clipboard. The editor closes behind a confirmation toast (click the toast to reveal the file in Explorer).

GIF defaults to 20 fps at the 96-DPI size and preserves exact colors on frames with up to 255 colors (using Wu quantization and selective dithering otherwise). MP4 uses Media Foundation H.264 (hardware-accelerated when available) at 30 fps up to 4096 px wide with `fast_start` atom placement.

| Shortcut in the editor | Action |
| --- | --- |
| `Space` | Play / pause |
| `←` / `→` | Previous / next frame |
| `Home` / `End` | Jump to trim start / end |
| `I` / `O` | Set trim start / end at playhead |
| `Ctrl+S` / `Ctrl+C` | Save / save & copy |
| `Esc` | Close (prompts if unsaved) |

## Settings & Configuration

The **Settings** window follows your Windows light/dark theme, Mica backdrop, and accent color. Changes apply immediately and are persisted to `%APPDATA%\clack\config.toml` (commented and hot-reloaded when edited by hand). Last-used tool, color, stroke size, recording fps, and export preferences live in `%APPDATA%\clack\state.toml`.

## Build from Source

### Prerequisites

- **Windows 10/11** (x64)
- **Rust** (stable toolchain)
- **MSVC Build Tools** and **Windows 10/11 SDK** (`rc.exe`)

### Commands

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
target\release\clack.exe
```

See [`CONTRIBUTING.md`](CONTRIBUTING.md) and [`AGENTS.md`](AGENTS.md) for contributor guidelines and the offscreen dev harness.

## License

Licensed under the [MIT License](LICENSE).
