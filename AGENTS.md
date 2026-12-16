# AGENTS.md

Guide for contributors and coding agents working in `clack` (**Clack** — fast, native Windows screen snipper, annotator, and GIF/MP4 recorder).

## Hard Constraints (Non-Negotiable)

1. **Pure Rust, native Windows UI only.** Keep the entire application in Rust using Win32, Direct2D, DirectWrite, DirectComposition, DXGI Desktop Duplication, Media Foundation, and WinHTTP through the `windows` crate. No WebViews, Electron, or heavy cross-platform GUI frameworks.
2. **Performance and polish come first.** Target multi-monitor, mixed-DPI, hybrid-GPU Windows machines:
   - Never add per-frame GPU readback stalls or desktop-spanning single-surface overlays; keep one overlay window per monitor with element-level change detection.
   - Keep UI state and actions separated from rendering (`model.rs` / `Edit` split in `settings/` and `editor/`).
   - Never run blocking network, file, or encoding work on the Win32 UI thread.
3. **Zero personal notes, plans, or roadmaps in git.** Do not commit handover documents, planning docs, roadmaps, personal hardware profiles, machine-specific paths, or dev-harness screenshots to this repository. Keep local scratch notes and captures under `.local/` (git-ignored).
4. **Update security boundary.** Auto-updates must fetch manifests and binaries over HTTPS and verify every downloaded update against the pinned Ed25519 public key before launching the installer. Never weaken, skip, or bypass signature verification, and never commit private signing keys.
5. **Input & capture safety.**
   - Always save a real file before publishing an image to the clipboard (recognized text goes to the clipboard as text alone).
   - Hide the status toast (`DwmFlush`) before capturing so it never appears in screenshots or recordings.
   - Exclude recording borders and controls from capture (`WDA_EXCLUDEFROMCAPTURE`).
   - Any low-level keyboard hook (`settings/recorder.rs`) must unhook deterministically on completion, cancel, focus loss, hide, or timeout.

## Architecture (`src/`)

- `main.rs` — CLI argument dispatch (including `ms-screenclip:` launches from Win+Shift+S), Per-Monitor-V2 DPI awareness, single-instance mutex (`Local\clack.single-instance`), command forwarding (`WM_COMMAND_FROM_CLI`).
- `app.rs` — Hidden message window, message pump with config-directory watch, global hotkeys (Snip, Capture screen, Copy text, Record, Start / stop recording), the text recognition → clipboard → toast flow, tray wiring, settings edits, export → clipboard → toast flow, recording flow, and updater lifecycle. App state lives in a thread-local `RefCell`; modal loops (tray menu, folder picker) must run outside the borrow.
- `capture.rs` — Per-output DXGI Desktop Duplication with staging copy across adapters, GDI fallback, monitor/window enumeration, and direct `grab_monitor` capture-screen path.
- `overlay.rs` — One-window-per-monitor selection & annotation overlay, mode bar (Snip / Text / Record toggle, Area / Window / Screen; rebindable keys), Text mode (releasing an area hands its pixels over for text recognition), toolbar (Select tool moves, reshapes, restyles and deletes annotations), popover, non-stalling magnifier (`ColorProbe`), and live record area picker. Every visible element must be included in `elements()` for dirty-screen tracking.
- `crosshair.rs` — Overlay crosshair: the system `IDC_CROSS` over the clear area, and over the dim (where an inverting cursor vanishes on mid-grey) a light copy of it built from the user's pointer scheme, cached per pixel size.
- `annot.rs` — Capture-pixel annotation model and Direct2D rendering shared between overlay and export.
- `record.rs` — Monitor-scoped recording thread with its own D3D11 device, kept-open Desktop Duplication, dirty-rect copies, CPU rotation, separate cursor track, and a click track from raw mouse input (input sink, no hook).
- `recfile.rs` — Lossless change-rectangle temp stream (`CLACKRC1`, 32×32 tiles, adaptive LZ4/QOI, bounded key frames, `FILE_FLAG_DELETE_ON_CLOSE`) and seeking `Player`.
- `recbar.rs` — Non-activating recording control bar and four layered click-through border strips, all excluded from capture.
- `editor/` — Post-recording editor (`mod.rs`, `model.rs`, `preview.rs`, `thumbs.rs`): playback, trim handles, cursor and click-highlight toggles, background export job, Save/Copy handoff.
- `imgedit/` — Opt-in native Fluent image editor (`mod.rs`, `model.rs`, `render.rs`), off until turned on in Settings › Snipping overlay (`image_editor`): opened from the snip overlay (`Edit` / `Ctrl+E`), tray ("Edit clipboard image" / "Open image…"), or drag-and-drop; GPU-accelerated canvas with zoom/pan, transparency checkerboard, split-axis mirror (Replace / Extend), lossless 90° rotate & H/V flip, crop with free-angle straighten & outward expand, region marquee with floating patches & `Ctrl+V` clipboard paste, resize popover, eyedropper, and the shared live annotation suite.
- `ocr.rs` — Text recognition with Windows' built-in OCR (`Windows.Media.Ocr`, installed OCR languages only) on a worker thread: enlarges 100% captures for small text, orders lines into rows (far-apart pieces tab-joined) and reports back with `WM_OCR_DONE`.
- `imageio.rs` — Native WIC image decode (PNG/JPG/BMP/WebP/GIF/TIFF with EXIF orientation), high-quality WIC JPG encode, and CPU `PBGRA` pixel transforms.
- `recexport.rs`, `quant.rs`, `mp4.rs`, `cursor.rs`, `pngfast.rs` — Parallel PNG encoder (auto-RGB/RGBA alpha), frame sampling/downscaling, exact/Wu GIF quantizer with parallel LZW, Media Foundation H.264 encoder with `fast_start`, and cursor / click-highlight compositing.
- `settings/` — Windows 11 Fluent settings window (`mod.rs`, `model.rs`, `fluent.rs`, `textbox.rs`, `recorder.rs`); main page plus an "Overlay keys" sub-page; `model::Slot` maps every shortcut (global, overlay, tool) to its config key and default.
- `updater.rs` — Native WinHTTP HTTPS update checker, Ed25519 manifest/artifact signature verification, download, and installer handoff.
- `gfx.rs`, `theme.rs`, `icons.rs`, `art.rs` — Shared D3D11/D2D/DComp device, swap chain `Surface`, vector icons, and procedural app/tray icon (shared with `build.rs`).
- `toast.rs`, `tray.rs`, `export.rs`, `clipboard.rs`, `config.rs`, `hotkey.rs`, `util.rs` — Status toast, tray icon/menu/folder picker/autostart/`ms-screenclip:` default-app registration (re-pointed at the running exe only when the registered one is gone), file export worker, clipboard payloads, `%APPDATA%\clack\config.toml` & `state.toml`, hotkeys.
- `devtools.rs` — Offscreen visual/benchmark harness behind `--features devtools`; also live runs that show real windows (`--dev-*-live`, `--dev-overlay-bench`: ask the owner first) and the `--dev-ocr` text recognition corpus.

## Conventions & Win32 Gotchas

- Overlay coordinates are physical pixels relative to the virtual-desktop origin; UI sizes are 96-DPI values times monitor `scale`.
- D2D runs in `D2D1_UNIT_MODE_PIXELS`; all target bitmaps are 96 DPI.
- `CopyFromBitmap` requires matching alpha modes; render `ALPHA_IGNORE` bitmaps into a premultiplied target (`Gfx::render_offscreen`) before readback.
- Animating windows must call `ValidateRect` *before* drawing in `WM_PAINT` so re-invalidation inside paint is not cancelled.
- Handle `WM_CLOSE` explicitly on long-lived windows rather than letting `DefWindowProc` destroy them.
- Avoid `unwrap()` on untrusted, external, or network input.
- Keep all source files LF (`\n`).

## Git & Commit Rules

- **Conventional Commits:** `<type>(<scope>): <imperative summary>`
  - Types: `feat`, `fix`, `refactor`, `docs`, `test`, `chore`, `ci`
  - Scopes: `capture`, `overlay`, `annot`, `record`, `editor`, `export`, `settings`, `tray`, `toast`, `updater`, `installer`, `ui`, `devtools`, `docs`, `ci`, `repo`
  - Lowercase summary, no trailing period, ≤72 characters; body explains *why* for non-obvious changes.
- **Safety:** Never `git push`, `git reset --hard`, or amend/rewrite published commits without explicit user approval. Never commit temporary artifacts, screenshots, or `.local/` files.

## Verification Gates

Run all relevant gates after code changes — green means zero errors and zero warnings:

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
CARGO_TARGET_DIR=target/devtools cargo clippy --features devtools --all-targets -- -D warnings
```
