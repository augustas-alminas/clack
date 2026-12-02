# Contributing to Clack

Thanks for your interest in contributing to **Clack**.

## Prerequisites

- **Windows 10 or 11** (x64)
- **Rust** (stable toolchain)
- **Visual Studio Build Tools** with the MSVC C++ toolchain and **Windows 10/11 SDK** (`rc.exe` is used by `build.rs` to embed the icon, manifest, and PE version info)

## Local Setup

```sh
cargo test
cargo build --release
target\release\clack.exe
```

To stop a running tray instance:

```sh
target\release\clack.exe --quit
```

To run the offscreen visual and benchmark harness (kept behind a feature flag so normal builds stay lean):

```sh
CARGO_TARGET_DIR=target/devtools cargo build --release --features devtools
target\devtools\release\clack.exe --dev .local\dev-out
```

## Constraints & Architecture

Read [`AGENTS.md`](AGENTS.md) before making changes — it covers Clack's non-negotiable rules (pure Rust Win32/Direct2D UI, multi-monitor/hybrid-GPU performance invariants, signed update verification, and keeping personal notes/captures out of git).

## Commit Format

Use Conventional Commits:

```text
<type>(<scope>): <imperative summary>
```

- **Types:** `feat`, `fix`, `refactor`, `docs`, `test`, `chore`, `ci`
- **Scopes:** `capture`, `overlay`, `annot`, `record`, `editor`, `export`, `settings`, `tray`, `toast`, `updater`, `installer`, `ui`, `devtools`, `docs`, `ci`, `repo`
- Keep summaries lowercase, ≤72 characters, with no trailing period.

## Verification Gates

Pull requests must pass all checks with zero errors and zero warnings:

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
CARGO_TARGET_DIR=target/devtools cargo clippy --features devtools --all-targets -- -D warnings
```
