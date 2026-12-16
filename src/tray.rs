//! Notification-area icon, its context menu, the folder picker, "start with Windows" and the
//! Win+Shift+S (`ms-screenclip:`) default-app registration.

use std::path::PathBuf;

use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT, WPARAM, LPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::{from_wide, wide};

pub const WM_TRAY: u32 = WM_APP + 1;

pub struct Tray {
    hwnd: HWND,
    icon: HICON,
    added: bool,
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
        unsafe {
            let _ = DestroyIcon(self.icon);
        }
    }
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

impl Tray {
    pub fn new(hwnd: HWND) -> Tray {
        let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()) }.max(16) as u32;
        Tray { hwnd, icon: make_icon(size), added: false }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    pub fn add(&mut self, tip: &str) {
        let mut d = self.data();
        d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        d.uCallbackMessage = WM_TRAY;
        d.hIcon = self.icon;
        copy_wide(&mut d.szTip, tip);
        unsafe {
            self.added = Shell_NotifyIconW(NIM_ADD, &d).as_bool();
            d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &d);
        }
    }

    /// Explorer restarted: the icon is gone and must be re-added.
    pub fn readd(&mut self, tip: &str) {
        self.added = false;
        self.add(tip);
    }

    pub fn balloon(&self, title: &str, text: &str, error: bool) {
        let mut d = self.data();
        d.uFlags = NIF_INFO;
        copy_wide(&mut d.szInfoTitle, title);
        copy_wide(&mut d.szInfo, text);
        d.dwInfoFlags = if error { NIIF_ERROR } else { NIIF_USER | NIIF_LARGE_ICON };
        d.hBalloonIcon = self.icon;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
        }
    }

    pub fn remove(&mut self) {
        if self.added {
            let d = self.data();
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &d);
            }
            self.added = false;
        }
    }
}

/// Builds an HICON from the procedural artwork at exactly `size` pixels.
pub fn make_icon(size: u32) -> HICON {
    let rgba = crate::art::render_icon_rgba(size);
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: size as i32, // bottom-up
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        };
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (size * size * 4) as usize);
        let n = size as usize;
        for y in 0..n {
            for x in 0..n {
                let s = (y * n + x) * 4;
                let d = ((n - 1 - y) * n + x) * 4;
                dst[d] = rgba[s + 2];
                dst[d + 1] = rgba[s + 1];
                dst[d + 2] = rgba[s];
                dst[d + 3] = rgba[s + 3];
            }
        }
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, None);
        let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

// ------------------------------------------------------------------ menu

pub const ID_SNIP: usize = 1;
pub const ID_OPEN_FOLDER: usize = 2;
pub const ID_SCREEN: usize = 3;
pub const ID_RECORD: usize = 4;
pub const ID_OPEN_RECORDINGS: usize = 5;
pub const ID_SETTINGS: usize = 6;
pub const ID_UPDATE: usize = 7;
pub const ID_QUIT: usize = 9;
pub const ID_EDIT_CLIPBOARD: usize = 10;
pub const ID_OPEN_IMAGE: usize = 11;
pub const ID_TEXT: usize = 12;

pub struct MenuInfo {
    pub hotkey: String,
    pub screen_hotkey: String,
    pub text_hotkey: String,
    pub record_hotkey: String,
    pub record_start_hotkey: String,
    /// A recording is running: the Record item stops it.
    pub recording: bool,
    /// The image editor is turned on in settings: offer its entries.
    pub image_editor: bool,
    /// Newer version available, if known.
    pub update_version: Option<String>,
}

/// Runs the context menu modally and returns the chosen command id (0 = none).
pub fn show_menu(hwnd: HWND, at: POINT, info: &MenuInfo) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        let add = |id: usize, text: &str| {
            let t = wide(text);
            let _ = AppendMenuW(menu, MF_STRING, id, PCWSTR(t.as_ptr()));
        };
        let sep = || {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        };
        let with_key = |label: &str, key: &str| if key.trim().is_empty() { label.to_string() } else { format!("{label}\t{key}") };
        add(ID_SNIP, &with_key("Snip", &info.hotkey));
        add(ID_SCREEN, &with_key("Capture screen", &info.screen_hotkey));
        add(ID_TEXT, &with_key("Copy text", &info.text_hotkey));
        if info.recording {
            add(ID_RECORD, &with_key("Stop recording", &info.record_start_hotkey));
        } else {
            add(ID_RECORD, &with_key("Record", &info.record_hotkey));
        }
        if info.image_editor {
            sep();
            add(ID_EDIT_CLIPBOARD, "Edit clipboard image");
            add(ID_OPEN_IMAGE, "Open image…");
        }
        sep();
        add(ID_OPEN_FOLDER, "Open screenshots folder");
        add(ID_OPEN_RECORDINGS, "Open recordings folder");
        if let Some(ver) = &info.update_version {
            add(ID_UPDATE, &format!("Update to v{ver}…"));
        }
        add(ID_SETTINGS, "Settings…");
        sep();
        add(ID_QUIT, "Quit Clack");
        let _ = SetMenuDefaultItem(menu, ID_SETTINGS as u32, 0);

        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            at.x,
            at.y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    }
}


/// Modal folder picker. Returns the chosen folder.
pub fn pick_folder(owner: HWND, current: &std::path::Path, title: &str) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().unwrap_or_default();
        dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST).ok()?;
        let t = wide(title);
        let _ = dlg.SetTitle(PCWSTR(t.as_ptr()));
        let _ = dlg.SetOkButtonLabel(w!("Use this folder"));
        let _ = std::fs::create_dir_all(current);
        let cur = HSTRING::from(current.as_os_str());
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&cur, None) {
            let _ = dlg.SetFolder(&item);
        }
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        let _ = dlg.cast::<IFileDialog>();
        s.map(PathBuf::from)
    }
}

/// Modal image file picker for "Open image…".
pub fn pick_image(owner: HWND, current: &std::path::Path) -> Option<PathBuf> {
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().unwrap_or_default();
        dlg.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST).ok()?;
        let _ = dlg.SetTitle(w!("Open image in Clack"));
        let filters = [
            COMDLG_FILTERSPEC {
                pszName: w!("Images"),
                pszSpec: w!("*.png;*.jpg;*.jpeg;*.bmp;*.webp;*.gif;*.tif;*.tiff"),
            },
            COMDLG_FILTERSPEC { pszName: w!("All files"), pszSpec: w!("*.*") },
        ];
        let _ = dlg.SetFileTypes(&filters);
        let cur = HSTRING::from(current.as_os_str());
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&cur, None) {
            let _ = dlg.SetFolder(&item);
        }
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// Opens a file with its associated app, falling back to Notepad (for .toml).
pub fn open_file(path: &std::path::Path) {
    let p = HSTRING::from(path.as_os_str());
    unsafe {
        let r = ShellExecuteW(None, w!("open"), &p, None, None, SW_SHOWNORMAL);
        if (r.0 as isize) <= 32 {
            let args = HSTRING::from(format!("\"{}\"", path.display()));
            ShellExecuteW(None, w!("open"), w!("notepad.exe"), &args, None, SW_SHOWNORMAL);
        }
    }
}

pub fn open_folder(path: &std::path::Path) {
    let _ = std::fs::create_dir_all(path);
    let p = HSTRING::from(path.as_os_str());
    unsafe {
        ShellExecuteW(None, w!("explore"), &p, None, None, SW_SHOWNORMAL);
    }
}

pub fn open_url(url: &str) {
    let u = HSTRING::from(url);
    unsafe {
        ShellExecuteW(None, w!("open"), &u, None, None, SW_SHOWNORMAL);
    }
}

// ------------------------------------------------------------------ autostart

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("Clack");

pub fn autostart_enabled() -> bool {
    unsafe {
        let mut size = 0u32;
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, Some(&mut size)).is_ok()
    }
}

pub fn set_autostart(enable: bool) -> bool {
    unsafe {
        if enable {
            let Ok(exe) = std::env::current_exe() else { return false };
            let cmd = wide(&format!("\"{}\" --background", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(cmd.as_ptr() as *const _),
                (cmd.len() * 2) as u32,
            )
            .is_ok()
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE).is_ok()
        }
    }
}

/// The exe a registered command line starts: its first argument, quoted or not.
fn command_exe(command: &str) -> Option<std::path::PathBuf> {
    let c = command.trim_start();
    let exe = match c.strip_prefix('"') {
        Some(rest) => &rest[..rest.find('"')?],
        None => c.split_whitespace().next()?,
    };
    (!exe.is_empty()).then(|| std::path::PathBuf::from(exe))
}

/// Where the installer recorded the installed copy.
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Clack";

/// The installed copy's exe, when Clack is installed.
fn installed_exe() -> Option<std::path::PathBuf> {
    let dir = reg_string(HKEY_CURRENT_USER, UNINSTALL_KEY, Some("InstallLocation"))?;
    let dir = dir.trim();
    (!dir.is_empty()).then(|| std::path::Path::new(dir).join("clack.exe"))
}

fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.as_os_str().to_string_lossy().eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

/// Whether a registration that runs `command` should be pointed at `exe` (the running copy):
/// when the exe it names is gone (that copy was moved or deleted), or when `exe` is the
/// installed copy and the registration names another. Any other copy that runs (a portable
/// one, a development build) leaves a working registration alone.
fn should_repoint(command: &str, exe: &std::path::Path, installed: Option<&std::path::Path>) -> bool {
    let Some(old) = command_exe(command) else { return true };
    if same_path(&old, exe) {
        return false;
    }
    installed.is_some_and(|i| same_path(i, exe)) || !old.is_file()
}

/// Whether a registration that runs `command` should be pointed at the running exe.
fn stale_command(command: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    should_repoint(command, &exe, installed_exe().as_deref())
}

/// If autostart is on but runs another copy that is gone, or this is the installed copy,
/// points it at this one. Checks the file system: call it off the UI thread.
pub fn refresh_autostart_path() {
    unsafe {
        let mut buf = [0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        if RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
        .is_ok()
            && stale_command(&from_wide(&buf))
        {
            set_autostart(true);
        }
    }
}

// ------------------------------------------------------------------ Win+Shift+S (ms-screenclip default app)

/// The URI scheme Windows 11 launches for Win+Shift+S (and for Print Screen, when that key is
/// set to open screen capture). The app the user chose as its default is started with the URI.
pub const SCREENCLIP_SCHEME: &str = "ms-screenclip:";

const SCREENCLIP_PROGID: &str = "Clack.screenclip";
const SCREENCLIP_CLASS_KEY: &str = "Software\\Classes\\Clack.screenclip";
const SCREENCLIP_COMMAND_KEY: &str = "Software\\Classes\\Clack.screenclip\\shell\\open\\command";
const CAPABILITIES_KEY: &str = "Software\\Clack\\Capabilities";
/// Name under `RegisteredApplications`; the installer removes it on uninstall.
const REGISTERED_APP: &str = "Clack";
const SCREENCLIP_CHOICE_KEY: &str = "Software\\Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\ms-screenclip\\UserChoice";
/// Newer Windows 11 builds record the choice here and leave `UserChoice` at its old value.
const SCREENCLIP_CHOICE_LATEST_KEY: &str = "Software\\Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\ms-screenclip\\UserChoiceLatest\\ProgId";

fn reg_string(root: HKEY, key: &str, name: Option<&str>) -> Option<String> {
    let key = HSTRING::from(key);
    let name = name.map(HSTRING::from);
    let name = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    unsafe {
        RegGetValueW(root, &key, name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size))
            .is_ok()
            .then(|| from_wide(&buf))
    }
}

/// Sets a string under HKCU, creating the key; `name: None` is the key's default value.
fn set_user_reg_string(key: &str, name: Option<&str>, value: &str) -> bool {
    let key = HSTRING::from(key);
    let name = name.map(HSTRING::from);
    let name = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
    let data = wide(value);
    unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, &key, name, REG_SZ.0, Some(data.as_ptr() as *const _), (data.len() * 2) as u32).is_ok()
    }
}

/// Whether to offer the Win+Shift+S option. Windows 11 starts the default `ms-screenclip:`
/// app on that shortcut; this has not been checked on Windows 10, so it is not offered there.
pub fn screenclip_supported() -> bool {
    reg_string(HKEY_LOCAL_MACHINE, "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion", Some("CurrentBuildNumber"))
        .and_then(|b| b.trim().parse::<u32>().ok())
        .is_some_and(|b| b >= 22000)
}

/// True when the user picked Clack as the default app for `ms-screenclip:` and Clack is still
/// registered for it (an uninstall removes the registration, but not the user's choice).
pub fn screenclip_default() -> bool {
    let latest = reg_string(HKEY_CURRENT_USER, SCREENCLIP_CHOICE_LATEST_KEY, Some("ProgId"));
    let choice = reg_string(HKEY_CURRENT_USER, SCREENCLIP_CHOICE_KEY, Some("ProgId"));
    is_screenclip_choice(latest.as_deref(), choice.as_deref()) && reg_string(HKEY_CURRENT_USER, SCREENCLIP_COMMAND_KEY, None).is_some()
}

/// Whether the stored default-app choice names Clack. `UserChoiceLatest` wins when present:
/// Windows builds that have it stop updating `UserChoice`.
fn is_screenclip_choice(latest: Option<&str>, choice: Option<&str>) -> bool {
    latest.or(choice).is_some_and(|p| p.eq_ignore_ascii_case(SCREENCLIP_PROGID))
}

/// Registers this exe (per user) as an app that can open `ms-screenclip:` links, so it shows
/// up in Windows' default apps. Windows only lets the user make it the default.
pub fn register_screenclip() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = exe.display().to_string();
    let icon = format!("{exe},0");
    let command = format!("\"{exe}\" \"%1\"");
    let class = |sub: &str| format!("{SCREENCLIP_CLASS_KEY}{sub}");
    let values = [
        (class(""), None, "URL:Clack screen capture"),
        (class(""), Some("URL Protocol"), ""),
        (class("\\DefaultIcon"), None, icon.as_str()),
        (SCREENCLIP_COMMAND_KEY.to_string(), None, command.as_str()),
        (class("\\Application"), Some("ApplicationName"), "Clack"),
        (class("\\Application"), Some("ApplicationIcon"), icon.as_str()),
        (CAPABILITIES_KEY.to_string(), Some("ApplicationName"), "Clack"),
        (CAPABILITIES_KEY.to_string(), Some("ApplicationDescription"), "Screen snipper, annotator, and GIF/MP4 recorder"),
        (format!("{CAPABILITIES_KEY}\\URLAssociations"), Some("ms-screenclip"), SCREENCLIP_PROGID),
        ("Software\\RegisteredApplications".to_string(), Some(REGISTERED_APP), CAPABILITIES_KEY),
    ];
    let ok = values.iter().all(|(key, name, value)| set_user_reg_string(key, *name, value));
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
    ok
}

/// Likewise for the `ms-screenclip:` registration. Call it off the UI thread.
pub fn refresh_screenclip_path() {
    let Some(command) = reg_string(HKEY_CURRENT_USER, SCREENCLIP_COMMAND_KEY, None) else { return };
    if stale_command(&command) {
        register_screenclip();
    }
}

/// Opens Clack's page in Windows' default apps, where the user picks it for MS-SCREENCLIP.
pub fn open_default_apps() {
    open_url(&format!("ms-settings:defaultapps?registeredAppUser={REGISTERED_APP}"));
}

// ------------------------------------------------------------------ user PATH (NSIS installer helper)

const ENV_KEY: PCWSTR = w!("Environment");
const PATH_VALUE: PCWSTR = w!("Path");

/// Adds or removes `dir` in `HKCU\Environment\Path`, preserving `REG_EXPAND_SZ` and handling
/// arbitrary PATH lengths without NSIS's 1024-char truncation limit.
pub fn update_user_path(add: bool, dir: &std::path::Path) -> bool {
    let target = dir.display().to_string();
    if target.trim().is_empty() {
        return false;
    }
    unsafe {
        let mut hkey = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            ENV_KEY,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .is_err()
        {
            return false;
        }

        let mut reg_type = REG_VALUE_TYPE(0);
        let mut bytes = 0u32;
        let query = RegQueryValueExW(hkey, PATH_VALUE, None, Some(&mut reg_type), None, Some(&mut bytes));
        let (existing, kind) = if query.is_ok() && bytes > 0 {
            let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
            let ok = RegQueryValueExW(
                hkey,
                PATH_VALUE,
                None,
                Some(&mut reg_type),
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
            .is_ok();
            let s = if ok { from_wide(&buf) } else { String::new() };
            let k = if reg_type == REG_SZ || reg_type == REG_EXPAND_SZ { reg_type } else { REG_EXPAND_SZ };
            (s, k)
        } else {
            (String::new(), REG_EXPAND_SZ)
        };

        let updated = if add {
            add_path_entry(&existing, &target)
        } else {
            remove_path_entry(&existing, &target)
        };

        let ok = if updated == existing {
            true
        } else {
            let wval = wide(&updated);
            let slice = std::slice::from_raw_parts(wval.as_ptr().cast::<u8>(), wval.len() * 2);
            RegSetValueExW(hkey, PATH_VALUE, None, kind, Some(slice)).is_ok()
        };
        let _ = RegCloseKey(hkey);
        ok
    }
}

fn norm_path_entry(s: &str) -> String {
    s.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase()
}

fn add_path_entry(path: &str, dir: &str) -> String {
    let needle = norm_path_entry(dir);
    let mut entries: Vec<&str> = path.split(';').map(str::trim).filter(|s| !s.is_empty()).collect();
    if entries.iter().any(|e| norm_path_entry(e) == needle) {
        return path.to_string();
    }
    entries.push(dir.trim());
    entries.join(";")
}

fn remove_path_entry(path: &str, dir: &str) -> String {
    let needle = norm_path_entry(dir);
    let entries: Vec<&str> = path
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty() && norm_path_entry(s) != needle)
        .collect();
    entries.join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenclip_choice_prefers_user_choice_latest() {
        let other = "AppXfeq5vwnakrw6cy02kzhq8ekhhsremh62";
        assert!(is_screenclip_choice(Some("Clack.screenclip"), Some(other)));
        assert!(!is_screenclip_choice(Some(other), Some("Clack.screenclip")));
        assert!(is_screenclip_choice(None, Some("clack.SCREENCLIP")));
        assert!(!is_screenclip_choice(None, Some(other)));
        assert!(!is_screenclip_choice(None, None));
    }

    #[test]
    fn command_exe_reads_the_first_argument() {
        let exe = |c: &str| command_exe(c).map(|p| p.display().to_string());
        assert_eq!(exe(r#""C:\Program Files\Clack\clack.exe" --background"#).as_deref(), Some(r"C:\Program Files\Clack\clack.exe"));
        assert_eq!(exe(r#""C:\x\clack.exe" "%1""#).as_deref(), Some(r"C:\x\clack.exe"));
        assert_eq!(exe(r"C:\x\clack.exe --background").as_deref(), Some(r"C:\x\clack.exe"));
        assert_eq!(exe(r#""C:\x\clack.exe"#), None);
        assert_eq!(exe(""), None);
        assert_eq!(exe(r#""""#), None);
    }

    #[test]
    fn repoint_only_from_a_missing_exe_or_to_the_installed_copy() {
        // An exe that exists (this test binary) and one that doesn't.
        let other = std::env::current_exe().unwrap();
        let gone = other.with_file_name("clack-moved-away-for-this-test.exe");
        let me = std::path::Path::new(r"C:\dev\clack\target\release\clack.exe");
        let cmd = |p: &std::path::Path| format!("\"{}\" --background", p.display());
        let installed = Some(me);
        assert!(!should_repoint(&cmd(me), me, None), "already this copy");
        let upper = std::path::PathBuf::from(me.to_string_lossy().to_uppercase());
        assert!(!should_repoint(&cmd(&upper), me, None), "case does not matter");
        assert!(!should_repoint(&cmd(&other), me, None), "another copy that works stays");
        assert!(should_repoint(&cmd(&gone), me, None), "a copy that is gone is replaced");
        assert!(should_repoint(&cmd(&other), me, installed), "the installed copy takes it back");
        assert!(should_repoint("garbage \"", me, None));
        assert!(should_repoint("", me, None));
    }

    #[test]
    fn user_path_add_and_remove_preserve_env_vars_and_dedupe() {
        let base = r"%USERPROFILE%\.cargo\bin;C:\Tools\";
        let added = add_path_entry(base, r"C:\Users\Me\AppData\Local\Programs\Clack");
        assert_eq!(added, r"%USERPROFILE%\.cargo\bin;C:\Tools\;C:\Users\Me\AppData\Local\Programs\Clack");
        // Adding again with different case and trailing slash is a no-op.
        assert_eq!(add_path_entry(&added, r"c:\users\me\appdata\local\programs\clack\"), added);
        // Removing strips only Clack and preserves %USERPROFILE%.
        let removed = remove_path_entry(&added, r"C:\Users\Me\AppData\Local\Programs\Clack\");
        assert_eq!(removed, r"%USERPROFILE%\.cargo\bin;C:\Tools\");
    }
}
