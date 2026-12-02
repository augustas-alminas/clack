//! Native Windows auto-updater using WinHTTP (HTTPS-only) and Ed25519 minisign signature
//! verification. All network, hashing, and signature verification runs on a short-lived worker
//! thread and reports progress/results back to the UI thread via `WM_UPDATE_NEWS`.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use minisign_verify::{PublicKey, Signature};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::System::Threading::{
    CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::util::wide;

pub const WM_UPDATE_NEWS: u32 = WM_APP + 50;

pub const RELEASES_URL: &str = "https://github.com/augustas-alminas/clack/releases/latest";
const MANIFEST_URL: &str =
    "https://github.com/augustas-alminas/clack/releases/latest/download/latest.json";

/// Pinned minisign Ed25519 public key (key ID `AA91026BFD30B2FA`).
pub const PUBLIC_KEY: &str = "RWT6sjD9awKRqmFzZtZCbCnPQfpEu2XCltsrKJeusLxSc9rhFK1r8ty/";

const ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_INSTALLER_BYTES: usize = 64 * 1024 * 1024;
/// Minimum seconds between silent startup update checks (24 hours).
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        can_install: bool,
    },
    Downloading {
        version: String,
        percent: u8,
    },
    Verifying {
        version: String,
    },
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Available {
    pub version: String,
    pub notes: String,
    pub url: String,
    pub sha256: String,
    pub signature: String,
}

#[derive(Debug)]
pub enum News {
    CheckDone { silent: bool, result: Result<Option<Available>, String> },
    Progress { version: String, percent: u8 },
    Verifying { version: String },
    ReadyToInstall { version: String, installer: PathBuf },
    InstallError(String),
}

#[derive(Debug, Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    notes: String,
    url: String,
    sha256: String,
    signature: String,
}

/// Queue shared between the updater worker thread and the main UI thread.
pub struct Channel {
    inbox: Arc<Mutex<Vec<News>>>,
}

impl Channel {
    pub fn new() -> Self {
        Self { inbox: Arc::new(Mutex::new(Vec::new())) }
    }

    pub fn poll(&self) -> Vec<News> {
        self.inbox
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    pub fn spawn_check(&self, notify: HWND, silent: bool) {
        let inbox = self.inbox.clone();
        let hwnd = notify.0 as isize;
        let _ = std::thread::Builder::new().name("clack-updater".into()).spawn(move || {
            let result = check_now(env!("CARGO_PKG_VERSION"));
            push_news(&inbox, hwnd, News::CheckDone { silent, result });
        });
    }

    pub fn spawn_install(&self, notify: HWND, avail: Available) {
        let inbox = self.inbox.clone();
        let hwnd = notify.0 as isize;
        let _ = std::thread::Builder::new().name("clack-updater".into()).spawn(move || {
            let ver = avail.version.clone();
            let result = download_and_verify(&avail, PUBLIC_KEY, |percent| {
                push_news(&inbox, hwnd, News::Progress { version: ver.clone(), percent });
            }, || {
                push_news(&inbox, hwnd, News::Verifying { version: ver.clone() });
            });
            match result {
                Ok(installer) => {
                    push_news(&inbox, hwnd, News::ReadyToInstall { version: ver, installer });
                }
                Err(e) => push_news(&inbox, hwnd, News::InstallError(e)),
            }
        });
    }
}

fn push_news(inbox: &Arc<Mutex<Vec<News>>>, hwnd: isize, item: News) {
    if let Ok(mut q) = inbox.lock() {
        q.push(item);
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_UPDATE_NEWS, WPARAM(0), LPARAM(0));
    }
}

pub fn signing_configured() -> bool {
    !PUBLIC_KEY.trim().is_empty()
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Launches the verified NSIS installer in passive update mode (`/UPDATE /P`).
/// Uses `CreateProcessW` directly with no shell interpolation.
pub fn launch_installer(installer: &Path) -> Result<(), String> {
    let app = wide(&installer.display().to_string());
    let mut cmd = wide(&format!("\"{}\" /UPDATE /P", installer.display()));
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR(app.as_ptr()),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
        .map_err(|e| format!("Couldn't start the installer: {e}"))?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

/// Checks `MANIFEST_URL` and returns `Some(Available)` if a newer valid release exists.
fn check_now(current_version: &str) -> Result<Option<Available>, String> {
    let current = Semver::parse(current_version)
        .ok_or_else(|| format!("invalid local version: {current_version}"))?;
    let bytes = http_get(MANIFEST_URL, MAX_MANIFEST_BYTES, |_| {})?;
    let manifest = parse_manifest(&bytes)?;
    let remote = Semver::parse(&manifest.version)
        .ok_or_else(|| format!("invalid remote version: {}", manifest.version))?;
    if remote <= current {
        return Ok(None);
    }
    Ok(Some(Available {
        version: manifest.version.trim_start_matches('v').to_string(),
        notes: manifest.notes,
        url: manifest.url,
        sha256: manifest.sha256,
        signature: manifest.signature,
    }))
}

fn download_and_verify(
    avail: &Available,
    pubkey_b64: &str,
    mut on_progress: impl FnMut(u8),
    mut on_verifying: impl FnMut(),
) -> Result<PathBuf, String> {
    if pubkey_b64.trim().is_empty() {
        return Err("Automatic updates are not enabled in this build. Download from GitHub Releases.".into());
    }
    validate_https_url(&avail.url)?;
    let mut last_pct = u8::MAX;
    let bytes = http_get(&avail.url, MAX_INSTALLER_BYTES, |pct| {
        if pct != last_pct {
            last_pct = pct;
            on_progress(pct);
        }
    })?;
    on_verifying();
    verify_artifact(&bytes, &avail.sha256, &avail.signature, pubkey_b64)?;

    let safe_ver: String = avail
        .version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let path = std::env::temp_dir().join(format!(
        "clack-update-{}-{}.exe",
        if safe_ver.is_empty() { "new" } else { &safe_ver },
        std::process::id()
    ));
    std::fs::write(&path, &bytes).map_err(|e| format!("Couldn't save installer: {e}"))?;
    Ok(path)
}

fn parse_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    let m: Manifest =
        serde_json::from_slice(bytes).map_err(|e| format!("Invalid update manifest: {e}"))?;
    if Semver::parse(&m.version).is_none() {
        return Err(format!("Invalid version in update manifest: {}", m.version));
    }
    validate_https_url(&m.url)?;
    if parse_sha256_hex(&m.sha256).is_none() {
        return Err("Update manifest has an invalid SHA-256 digest.".into());
    }
    if m.signature.trim().is_empty() {
        return Err("Update manifest is missing an Ed25519 signature.".into());
    }
    Ok(m)
}

/// Verifies both the SHA-256 digest and the Ed25519 minisign signature over `bytes`.
/// Always rejects legacy un-prehashed signatures and empty public keys.
pub fn verify_artifact(
    bytes: &[u8],
    expected_sha256: &str,
    signature_text: &str,
    pubkey_b64: &str,
) -> Result<(), String> {
    let key_str = pubkey_b64.trim();
    if key_str.is_empty() {
        return Err("Update signing public key is not configured.".into());
    }
    let expected =
        parse_sha256_hex(expected_sha256).ok_or("Invalid SHA-256 digest in update manifest.")?;
    let actual = Sha256::digest(bytes);
    let mut diff = 0u8;
    for (a, b) in actual.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err("Downloaded update failed SHA-256 verification.".into());
    }

    let pk = if key_str.contains('\n') {
        PublicKey::decode(key_str)
    } else {
        PublicKey::from_base64(key_str)
    }
    .map_err(|e| format!("Invalid pinned signing key: {e}"))?;

    let sig = Signature::decode(signature_text.trim())
        .map_err(|e| format!("Invalid update signature format: {e}"))?;

    pk.verify(bytes, &sig, false)
        .map_err(|e| format!("Update signature verification failed: {e}"))?;
    Ok(())
}

fn parse_sha256_hex(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let b = s.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(b[i * 2])?;
        let lo = hex_nibble(b[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Validates an HTTPS URL against Clack's allowed GitHub release hosts and returns `(host, path)`.
pub fn validate_https_url(url: &str) -> Result<(String, String), String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("https://")
        .ok_or("Update URL must use HTTPS.")?;
    if rest.chars().any(|c| c.is_control() || c.is_whitespace() || c == '#') {
        return Err("Update URL contains invalid characters.".into());
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("Update URL has an invalid host.".into());
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(p) = port {
        if p != "443" {
            return Err("Update URL must use standard HTTPS port 443.".into());
        }
    }
    let host_lower = host.to_ascii_lowercase();
    if !ALLOWED_HOSTS.contains(&host_lower.as_str()) {
        return Err(format!("Untrusted update host: {host}"));
    }
    Ok((host_lower, path.to_string()))
}

// ------------------------------------------------------------------ WinHTTP

struct HttpHandle(*mut core::ffi::c_void);

impl HttpHandle {
    fn new(ptr: *mut core::ffi::c_void, what: &str) -> Result<Self, String> {
        if ptr.is_null() {
            Err(format!("WinHTTP {what} failed: {}", std::io::Error::last_os_error()))
        } else {
            Ok(Self(ptr))
        }
    }
}

impl Drop for HttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn http_get(url: &str, max_bytes: usize, mut on_progress: impl FnMut(u8)) -> Result<Vec<u8>, String> {
    let (host, path) = validate_https_url(url)?;
    let agent = wide(&format!("Clack/{}", env!("CARGO_PKG_VERSION")));
    let host_w = wide(&host);
    let path_w = wide(&path);

    unsafe {
        let session = HttpHandle::new(
            WinHttpOpen(
                PCWSTR(agent.as_ptr()),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ),
            "open",
        )?;
        let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP.to_ne_bytes();
        let _ = WinHttpSetOption(Some(session.0), WINHTTP_OPTION_REDIRECT_POLICY, Some(&policy));

        let connect = HttpHandle::new(
            WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0),
            "connect",
        )?;
        let req = HttpHandle::new(
            WinHttpOpenRequest(
                connect.0,
                w!("GET"),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "request",
        )?;

        WinHttpSendRequest(req.0, None, None, 0, 0, 0)
            .map_err(|e| format!("Network request failed: {e}"))?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut())
            .map_err(|e| format!("No response from server: {e}"))?;

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let mut idx: u32 = 0;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut status_len,
            &mut idx,
        )
        .map_err(|e| format!("Couldn't read HTTP status: {e}"))?;
        if status == 404 {
            return Err("No published release manifest was found.".into());
        }
        if status != 200 {
            return Err(format!("Server returned HTTP {status}."));
        }

        let mut content_len: u64 = 0;
        let mut cl_size = std::mem::size_of::<u64>() as u32;
        let mut cl_idx: u32 = 0;
        let total = if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER64,
            PCWSTR::null(),
            Some((&mut content_len as *mut u64).cast()),
            &mut cl_size,
            &mut cl_idx,
        )
        .is_ok()
            && content_len > 0
        {
            if content_len as usize > max_bytes {
                return Err("Update download exceeds the allowed size limit.".into());
            }
            Some(content_len as usize)
        } else {
            None
        };

        let mut out = Vec::with_capacity(total.unwrap_or(16 * 1024).min(max_bytes));
        let mut chunk = [0u8; 32 * 1024];
        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(req.0, &mut avail)
                .map_err(|e| format!("Download interrupted: {e}"))?;
            if avail == 0 {
                break;
            }
            let want = (avail as usize).min(chunk.len()) as u32;
            let mut read: u32 = 0;
            WinHttpReadData(req.0, chunk.as_mut_ptr().cast(), want, &mut read)
                .map_err(|e| format!("Download read failed: {e}"))?;
            if read == 0 {
                break;
            }
            if out.len() + read as usize > max_bytes {
                return Err("Update download exceeds the allowed size limit.".into());
            }
            out.extend_from_slice(&chunk[..read as usize]);
            if let Some(t) = total {
                let pct = ((out.len() as u64 * 100) / t.max(1) as u64).min(100) as u8;
                on_progress(pct);
            }
        }
        on_progress(100);
        Ok(out)
    }
}

// ------------------------------------------------------------------ SemVer

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreIdent {
    Num(u64),
    Alpha(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreIdent::Num(a), PreIdent::Num(b)) => a.cmp(b),
            (PreIdent::Alpha(a), PreIdent::Alpha(b)) => a.cmp(b),
            (PreIdent::Num(_), PreIdent::Alpha(_)) => Ordering::Less,
            (PreIdent::Alpha(_), PreIdent::Num(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Semver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreIdent>,
}

impl Semver {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().strip_prefix('v').unwrap_or(s.trim());
        let s = s.split('+').next()?;
        let (core, pre_str) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let mut nums = core.split('.');
        let major = nums.next()?.parse().ok()?;
        let minor = nums.next()?.parse().ok()?;
        let patch = nums.next()?.parse().ok()?;
        if nums.next().is_some() {
            return None;
        }
        let mut pre = Vec::new();
        if let Some(p) = pre_str {
            if p.is_empty() {
                return None;
            }
            for part in p.split('.') {
                if part.is_empty() {
                    return None;
                }
                if part.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreIdent::Num(part.parse().ok()?));
                } else {
                    pre.push(PreIdent::Alpha(part.to_string()));
                }
            }
        }
        Some(Self { major, minor, patch, pre })
    }
}

impl Ord for Semver {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Official minisign-verify test vectors over `b"test"`.
    const TEST_PK: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    const TEST_PREHASHED_SIG: &str = "\
untrusted comment: signature from minisign secret key
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=
trusted comment: timestamp:1556193335\tfile:test
y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==";
    const TEST_LEGACY_SIG: &str = "\
untrusted comment: signature from minisign secret key
RWQf6LRCGA9i59SLOFxz6NxvASXDJeRtuZykwQepbDEGt87ig1BNpWaVWuNrm73YiIiJbq71Wi+dP9eKL8OC351vwIasSSbXxwA=
trusted comment: timestamp:1555779966\tfile:test
QtKMXWyYcwdpZAlPF7tE2ENJkRd1ujvKjlj1m9RtHTBnZPa5WKU5uWRs5GoP5M/VqE81QFuMKI5k/SfNQUaOAA==";

    #[test]
    fn pinned_public_key_is_valid_minisign() {
        assert!(signing_configured());
        assert!(PublicKey::from_base64(PUBLIC_KEY).is_ok());
    }

    #[test]
    fn semver_ordering() {
        let v = |s| Semver::parse(s).unwrap();
        assert!(v("0.1.1") > v("0.1.0"));
        assert!(v("v0.2.0") > v("0.1.99"));
        assert!(v("1.0.0") > v("1.0.0-rc.1"));
        assert!(v("1.0.0-beta.2") > v("1.0.0-beta.1"));
        assert!(v("1.0.0-beta") > v("1.0.0-alpha.9"));
        assert!(v("1.0.0-1") < v("1.0.0-alpha"));
        assert_eq!(v("v0.1.0+build1"), v("0.1.0"));
        assert!(Semver::parse("0.1").is_none());
        assert!(Semver::parse("0.1.0-").is_none());
        assert!(Semver::parse("abc").is_none());
    }

    #[test]
    fn url_validation_enforces_https_and_github_hosts() {
        assert!(validate_https_url(MANIFEST_URL).is_ok());
        assert!(validate_https_url(
            "https://objects.githubusercontent.com/github-production-release-asset/foo.exe"
        )
        .is_ok());
        assert!(validate_https_url("http://github.com/augustas-alminas/clack/releases/latest").is_err());
        assert!(validate_https_url("https://evil.example/Clack_setup.exe").is_err());
        assert!(validate_https_url("https://github.com@evil.example/Clack_setup.exe").is_err());
        assert!(validate_https_url("https://github.com:8443/a/b").is_err());
        assert!(validate_https_url("https://github.com/a b").is_err());
    }

    #[test]
    fn verify_accepts_valid_prehashed_and_rejects_tamper_or_legacy() {
        let payload = b"test";
        let digest = format!("{:x}", Sha256::digest(payload));
        // Valid prehashed minisign signature + matching SHA-256 passes.
        assert!(verify_artifact(payload, &digest, TEST_PREHASHED_SIG, TEST_PK).is_ok());
        // Multiline minisign.pub format also works.
        let multiline_pk = format!("untrusted comment: minisign public key\n{TEST_PK}");
        assert!(verify_artifact(payload, &digest, TEST_PREHASHED_SIG, &multiline_pk).is_ok());
        // Legacy non-prehashed signature is rejected.
        assert!(verify_artifact(payload, &digest, TEST_LEGACY_SIG, TEST_PK).is_err());
        // Single-byte tampered payload fails even if its SHA-256 is updated to match.
        let tampered = b"Test";
        let tampered_digest = format!("{:x}", Sha256::digest(tampered));
        assert!(verify_artifact(tampered, &tampered_digest, TEST_PREHASHED_SIG, TEST_PK).is_err());
        // Empty pinned key must always refuse.
        assert!(verify_artifact(payload, &digest, TEST_PREHASHED_SIG, "").is_err());
        // Wrong SHA-256 fails immediately.
        assert!(verify_artifact(payload, &"0".repeat(64), TEST_PREHASHED_SIG, TEST_PK).is_err());
    }

    #[test]
    fn parse_manifest_checks_required_fields() {
        let good = serde_json::json!({
            "version": "0.2.0",
            "notes": "Bug fixes",
            "url": "https://github.com/augustas-alminas/clack/releases/download/v0.2.0/Clack_0.2.0_x64-setup.exe",
            "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "signature": "untrusted comment: test\nAAA=\ntrusted comment: test\nBBB="
        });
        let m = parse_manifest(good.to_string().as_bytes()).unwrap();
        assert_eq!(m.version, "0.2.0");

        let bad_http = serde_json::json!({
            "version": "0.2.0",
            "url": "http://github.com/augustas-alminas/clack/releases/download/v0.2.0/a.exe",
            "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "signature": "sig"
        });
        assert!(parse_manifest(bad_http.to_string().as_bytes()).is_err());

        let bad_sha = serde_json::json!({
            "version": "0.2.0",
            "url": "https://github.com/augustas-alminas/clack/releases/download/v0.2.0/a.exe",
            "sha256": "not-a-hash",
            "signature": "sig"
        });
        assert!(parse_manifest(bad_sha.to_string().as_bytes()).is_err());
    }
}
