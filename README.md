# Cloudreve Desktop

![Hero Image](docs/hero.png)

A cross-platform desktop client for [Cloudreve](https://github.com/cloudreve/Cloudreve) cloud storage, built with Tauri and React. Provides native on-demand file synchronization via the **Windows Cloud Files API (CFAPI)** on Windows and **Apple File Provider** on macOS.

## Download

| Platform | System Requirements | Download |
|---|---|---|
| **Windows** | Windows 10 1903 (build 18362) or later (x64 / ARM64) |   <a href="https://apps.microsoft.com/store/detail/9p3gh5rnnzfd"> <img src="https://get.microsoft.com/images/en-us%20dark.svg" width="180"/></a> |
| **macOS** | macOS 13.0 (Ventura) or later (Apple Silicon / Intel) | [GitHub Releases](https://github.com/cloudreve/desktop/releases) |


## Features

- **Real-time bidirectional sync** powered by Cloudreve SSE events
- **On-demand file hydration & eviction** — browse your entire cloud drive locally while downloading files only when opened; virtual files can be turned off per drive to keep everything downloaded
- **Ignore files** — gitignore-style rules per drive in the settings, or per folder in a `.ignore` or `.cloudreveignore` file (a blank one ignores the whole folder); adding a file deletes what it matches from the cloud and keeps it on the device, removing it uploads everything again
- **Choose what to sync** (Windows) — tick the cloud folders you want on this PC, and sync more folders of the same account to places of their own, including external NTFS drives that are not always plugged in
- **Native Explorer & Finder integration**
  - **Windows Explorer**: context menus, cloud thumbnails, and custom sync states
  - **macOS Finder**: state badges (shared, no access, conflict), scoped manual sync actions, View online, conflict resolution, and native menu-bar popover
- **Multi-provider uploads** aligned with Cloudreve server (local, S3, OneDrive, Qiniu, Upyun, and encrypted storage)
- **System tray / menu bar app** with upload progress and multi-drive management

## Building from Source

### Windows

#### Prerequisites

- **Windows 10/11** with [Developer Mode enabled](https://learn.microsoft.com/en-us/windows/apps/get-started/enable-your-device-for-development) (`Settings → Privacy & security → For developers → Developer Mode`)
- **Rust** toolchain ([rustup](https://rustup.rs/)), with targets `x86_64-pc-windows-msvc` / `aarch64-pc-windows-msvc`
- **Node.js** 18+ and **Yarn**
- **Windows SDK** (for MSIX packaging)

#### Development & Build

```powershell
# Install frontend dependencies
cd ui
yarn install
cd ..

# Development mode with hot reload
cargo tauri dev

# Release binary (target/release/cloudreve-desktop.exe)
cargo tauri build
```

#### MSIX Registration & Packaging

Basic `cargo tauri dev/build` produces only the standalone binary. To test Windows Explorer shell integration (context menus, thumbnails, cloud file states), register as an MSIX package:

```powershell
# Build and register for local development
.\dev-install.ps1

# Unregister development package
Get-AppxPackage *Cloudreve* | Remove-AppxPackage

# Build distribution MSIX packages (x64, arm64, and bundle) into dist/
.\build-msix.ps1
.\build-msix.ps1 -Arch x64
.\build-msix.ps1 -Arch arm64
```

### macOS

#### Prerequisites

- **macOS 13.0+** with Xcode (or Apple Command Line Tools for unsigned builds)
- **Rust** 1.89+ (`rustup target add aarch64-apple-darwin x86_64-apple-darwin` for Intel / Universal builds)
- **Node.js** 18+, **Yarn**, and **Tauri CLI 2.11+** (`cargo install tauri-cli --version '^2.11'`)

#### Build & Packaging

Plain `cargo tauri dev` does not embed or sign the File Provider extension. Use `macos/build.sh` to build the complete `.app` bundle:

```bash
# Install frontend dependencies
yarn --cwd ui install

# Unsigned debug build (UI preview only; File Provider requires signing)
bash macos/build.sh --unsigned --debug

# Signed release build
export CLOUDREVE_SIGNING_IDENTITY="Developer ID Application: Example (TEAMID)"
export CLOUDREVE_TEAM_ID="TEAMID"
export CLOUDREVE_BUNDLE_ID="org.cloudreve.desktop"
export CLOUDREVE_APP_GROUP="TEAMID.org.cloudreve.desktop"
export CLOUDREVE_RUST_TARGET="universal-apple-darwin"   # or aarch64-apple-darwin / x86_64-apple-darwin
bash macos/build.sh
```

See [docs/macos.md](docs/macos.md) for local Xcode development signing, Intel / Universal cross-compilation, notarization, and GitHub Release DMG packaging.

## Project Structure

```
├── src-tauri/                    # Tauri desktop application shell
├── crates/
│   ├── cloudreve-sync/           # Core sync engine, uploader, and Windows CFAPI integration
│   ├── cloudreve-api/            # Cloudreve REST & SSE client
│   ├── cloudreve-file-provider/  # macOS File Provider backend and native host bridge
│   └── win32_notif/              # Windows toast notifications
├── macos/                        # Swift File Provider extension, entitlements, and bundle script
├── ui/                           # React frontend (Vite + MUI)
├── package/                      # Windows MSIX packaging assets
├── dev-install.ps1               # Windows dev build + MSIX registration
└── build-msix.ps1                # Windows MSIX bundle builder
```

## License

[MIT](LICENSE)
