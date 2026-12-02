# Security Policy

## Reporting a Vulnerability

Please report security issues privately using **GitHub Private Vulnerability Reporting** (the **Security → Advisories → Report a vulnerability** button on this repository).

Do not open a public GitHub issue for security vulnerabilities. Include reproduction steps, the affected component (capture, shortcut recorder, export, updater, or installer), and impact where possible.

## Security Boundaries

Clack is a local-only Windows screen capture and recording tool. Key boundaries we enforce and treat as security bugs if broken:

- **Local-only captures:** Screenshots, recordings, and temporary recording streams never leave your machine. Temporary lossless recording streams are created with `FILE_FLAG_DELETE_ON_CLOSE` and removed automatically when closed or if the process exits.
- **Ed25519-signed auto-updates:** Clack fetches release metadata and update installers over HTTPS using Windows WinHTTP and verifies both the downloaded installer's SHA-256 digest and its Ed25519 signature against the public key pinned in `src/updater.rs` before executing anything.
- **Scoped keyboard hook:** The low-level keyboard hook (`WH_KEYBOARD_LL`) is installed only while actively recording a custom shortcut in Settings and is deterministically unhooked on completion, cancel, focus loss, hide, or timeout.
- **No silent privilege escalation:** The application manifest declares `asInvoker`, and the Windows installer performs a per-user install under `%LOCALAPPDATA%\Programs\Clack\` with no UAC elevation.

## Release Verification & Integrity

`0.x` Windows releases (`Clack_x.y.z_x64-setup.exe` and `clack-vX.Y.Z-x86_64-pc-windows-msvc.zip`) are unsigned open-source builds produced directly by `.github/workflows/release.yml` on GitHub-hosted runners. Because they do not yet carry an Authenticode certificate, Windows SmartScreen may show an **Unknown publisher** prompt on first run (**More info → Run anyway**).

You can independently verify any release artifact before running it:

- **GitHub SLSA Build Provenance Attestations:** Tagged releases publish Sigstore/OIDC build provenance attestations for the NSIS installer, the portable zip archive, and `clack.exe`:
  ```sh
  gh attestation verify Clack_x.y.z_x64-setup.exe -R augustas-alminas/clack
  gh attestation verify clack-vX.Y.Z-x86_64-pc-windows-msvc.zip -R augustas-alminas/clack
  ```
- **SHA-256 Checksums (`SHA256SUMS.txt`):** Every GitHub Release attaches `SHA256SUMS.txt`:
  ```powershell
  Get-FileHash -Algorithm SHA256 Clack_x.y.z_x64-setup.exe
  ```
- **Ed25519 Signed Auto-Updates:** In-app updates verify the Ed25519 signature against the public key embedded in `clack.exe` before launching the installer.
- **Build from Source & False Positives:** You can also build directly from source (see [`README.md`](README.md#build-from-source)). If Windows Defender or another scanner flags a release artifact, please open a GitHub issue with the release tag, SHA-256 hash, and detection name.
