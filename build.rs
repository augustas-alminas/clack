//! Build script: renders the app icon, writes an application manifest (Per-Monitor-V2 DPI,
//! common controls v6) and version info, compiles them with the Windows SDK `rc.exe`
//! and links the resulting .res into the binary.

#[path = "src/art.rs"]
mod art;

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="io.github.augustas-alminas.clack" version="1.0.0.0"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=src/art.rs");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CLACK_WRITE_ICO");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());

    // Icon with PNG-compressed entries (supported since Vista for all sizes).
    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 128, 256];
    let mut entries = Vec::new();
    for &s in &sizes {
        entries.push((s, encode_png(s, &art::render_icon_rgba(s))));
    }
    let ico = build_ico(&entries);
    fs::write(out.join("app.ico"), &ico).unwrap();
    if let Ok(extra) = env::var("CLACK_WRITE_ICO") {
        let p = PathBuf::from(extra);
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&p, &ico).expect("failed to write CLACK_WRITE_ICO");
    }
    fs::write(out.join("app.manifest"), MANIFEST).unwrap();

    let ver = env::var("CARGO_PKG_VERSION").unwrap();
    let mut parts: Vec<u32> = ver.split(['.', '-']).filter_map(|p| p.parse().ok()).collect();
    parts.resize(4, 0);
    let vcomma = format!("{},{},{},{}", parts[0], parts[1], parts[2], parts[3]);
    let rc = format!(
        r#"1 ICON "app.ico"
1 24 "app.manifest"
1 VERSIONINFO
FILEVERSION {vcomma}
PRODUCTVERSION {vcomma}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Augustas Alminas"
      VALUE "FileDescription", "Clack - screen snipper, annotator, and recorder"
      VALUE "FileVersion", "{ver}"
      VALUE "InternalName", "clack"
      VALUE "LegalCopyright", "Copyright (c) 2026 Augustas Alminas"
      VALUE "OriginalFilename", "clack.exe"
      VALUE "ProductName", "Clack"
      VALUE "ProductVersion", "{ver}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    fs::write(out.join("app.rc"), rc).unwrap();

    match find_rc() {
        Some(rc_exe) => {
            let status = Command::new(&rc_exe)
                .current_dir(&out)
                .args(["/nologo", "/fo", "app.res", "app.rc"])
                .status()
                .expect("failed to run rc.exe");
            assert!(status.success(), "rc.exe failed");
            println!("cargo:rustc-link-arg-bins={}", out.join("app.res").display());
        }
        None => {
            println!("cargo:warning=rc.exe (Windows SDK) not found: building without icon/manifest resources");
        }
    }
}

fn encode_png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut buf, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::High);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(rgba).unwrap();
    }
    buf
}

fn build_ico(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&0u16.to_le_bytes()); // reserved
    v.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * entries.len() as u32;
    for (size, data) in entries {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        v.push(dim);
        v.push(dim);
        v.push(0); // palette
        v.push(0); // reserved
        v.extend_from_slice(&1u16.to_le_bytes()); // planes
        v.extend_from_slice(&32u16.to_le_bytes()); // bpp
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in entries {
        v.extend_from_slice(data);
    }
    v
}

fn find_rc() -> Option<PathBuf> {
    if let Ok(p) = env::var("RC_PATH") {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    let host_arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    let roots = [
        env::var("WindowsSdkDir").ok().map(PathBuf::from),
        Some(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10")),
        Some(PathBuf::from(r"C:\Program Files\Windows Kits\10")),
    ];
    for root in roots.into_iter().flatten() {
        let bin = root.join("bin");
        let Ok(rd) = fs::read_dir(&bin) else { continue };
        let mut versions: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("10.")))
            .collect();
        versions.sort_by_key(|p| version_key(p));
        for v in versions.iter().rev() {
            let rc = v.join(host_arch).join("rc.exe");
            if rc.exists() {
                return Some(rc);
            }
        }
        let rc = bin.join(host_arch).join("rc.exe");
        if rc.exists() {
            return Some(rc);
        }
    }
    None
}

fn version_key(p: &Path) -> Vec<u32> {
    p.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .split('.')
        .map(|s| s.parse().unwrap_or(0))
        .collect()
}
