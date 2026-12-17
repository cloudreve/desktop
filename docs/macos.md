# macOS Support

Cloudreve Desktop on macOS uses Apple's native File Provider framework (`NSFileProviderReplicatedExtension`) in the same workspace as the Windows client. Finder and macOS manage placeholders, on-demand hydration, eviction, and local change detection, while the embedded extension links the shared Rust backend (`cloudreve-api`, `cloudreve-sync`, and `cloudreve-file-provider`).

## Supported Versions & Architectures

- **Minimum OS**: **macOS 13.0 (Ventura)** or later (`LSMinimumSystemVersion` / `MACOSX_DEPLOYMENT_TARGET` = `13.0`).
  - Required by `SMAppService` (login items), `NSFileProviderDomain.userEnabled` (extension enablement check), and `NSFileProviderManager.requestModification` (conflict retry).
  - Newer OS APIs (`NSFileProviderError.versionNoLongerAvailable` on macOS 13.3+, `SMAppService.openSystemSettingsLoginItems()` on macOS 15+) are gated with `#available` and fall back automatically on older supported releases.
- **Architectures**:
  - **Apple Silicon (`arm64`)**: `CLOUDREVE_RUST_TARGET=aarch64-apple-darwin`
  - **Intel Mac (`x86_64`)**: `CLOUDREVE_RUST_TARGET=x86_64-apple-darwin`
  - **Universal (`arm64` + `x86_64`)**: `CLOUDREVE_RUST_TARGET=universal-apple-darwin`

Both Intel (`x86_64`) and Universal builds can be cross-compiled directly on an Apple Silicon Mac once the Intel Rust target is installed (`rustup target add x86_64-apple-darwin`).

## Architecture Overview

| Component | Responsibility |
|---|---|
| `crates/cloudreve-api` | Shared Cloudreve REST & SSE client, token refresh |
| `crates/cloudreve-sync` | Shared drive config/status models, inventory, logging, and multi-provider chunked uploader |
| `crates/cloudreve-file-provider` | Stable remote identities, lazy directory enumeration, SSE sync, durable change journal, upload/conflict recovery, and C ABI |
| `macos/Extension` | Sandboxed `NSFileProviderReplicatedExtension` (`CloudreveFileProvider.appex`), Finder badges, and custom context actions |
| `macos/Host` | Domain management, native menu-bar `NSPopover`, file-type icons, notifications, and `SMAppService` auto-start |
| `src-tauri`, `ui` | Shared Tauri host, OAuth flow, Settings, Conflicts window, and menu-bar status UI |

## Building Locally

### Prerequisites

- **macOS 13.0+** with Xcode (or Apple Command Line Tools for unsigned UI builds)
- **Rust** 1.89+ (`rustup target add x86_64-apple-darwin` if cross-compiling Intel / Universal from Apple Silicon)
- **Node.js** 18+, **Yarn**, and **Tauri CLI 2.11+** (`cargo install tauri-cli --version '^2.11'`)

### Unsigned Build (UI Preview Only)

```bash
yarn --cwd ui install
bash macos/build.sh --unsigned --debug
```

Ad-hoc builds verify packaging and UI layout only; macOS requires a valid signature and authorized App Group to run the File Provider extension. Plain `cargo tauri dev` does not embed `CloudreveFileProvider.appex`.

### Local Development Signing (Apple Development + Xcode)

For local end-to-end File Provider testing on your Mac using a Personal Team or Apple Developer account:

```bash
export CLOUDREVE_TEAM_ID="YOURTEAMID"
export CLOUDREVE_SIGNING_IDENTITY="Apple Development: Your Name (ID)"
export CLOUDREVE_BUNDLE_ID="dev.yourname.cloudreve"
export CLOUDREVE_APP_GROUP="$CLOUDREVE_TEAM_ID.$CLOUDREVE_BUNDLE_ID"

# Generates 7-day development profiles into ignored target/macos-provisioning/
bash macos/provision-development.sh
export CLOUDREVE_APP_PROFILE="$PWD/target/macos-provisioning/$CLOUDREVE_BUNDLE_ID/host.provisionprofile"
export CLOUDREVE_EXTENSION_PROFILE="$PWD/target/macos-provisioning/$CLOUDREVE_BUNDLE_ID/extension.provisionprofile"

bash macos/build.sh --debug
```

These exports can be saved in the gitignored `macos/development-signing.local` file and loaded via `source macos/development-signing.local`. Copy `target/<target>/debug/bundle/macos/Cloudreve.app` to `/Applications`, launch it, and enable Cloudreve under **System Settings → General → Login Items & Extensions → File Providers**.

> Do not publish `--debug` builds: debug signatures include `com.apple.security.get-task-allow` and omit Apple timestamps.

## Building & Publishing to GitHub Releases

Public releases must be **Release** builds signed with a **Developer ID Application** certificate (Apple Developer Program), notarized by Apple, and stapled.

- By default `macos/build.sh` uses a Team-ID-prefixed App Group (`<TEAM_ID>.<bundle_id>`), which works with Developer ID without provisioning profiles.
- If using a `group.*` App Group instead, set `CLOUDREVE_APP_GROUP` and supply matching Developer ID provisioning profiles via `CLOUDREVE_APP_PROFILE` and `CLOUDREVE_EXTENSION_PROFILE`.
- Never commit certificates, keys, or `.provisionprofile` files to the repository.

```bash
# 1. Build signed Release .app (aarch64-apple-darwin, x86_64-apple-darwin, or universal-apple-darwin)
export CLOUDREVE_SIGNING_IDENTITY="Developer ID Application: Example (TEAMID)"
export CLOUDREVE_TEAM_ID="TEAMID"
export CLOUDREVE_BUNDLE_ID="org.cloudreve.desktop"
export CLOUDREVE_APP_GROUP="TEAMID.org.cloudreve.desktop"
export CLOUDREVE_RUST_TARGET="universal-apple-darwin"
bash macos/build.sh

APP="target/$CLOUDREVE_RUST_TARGET/release/bundle/macos/Cloudreve.app"
DMG="dist/Cloudreve-0.3.0-universal.dmg"
mkdir -p dist

# 2. Package drag-to-Applications DMG
STAGE=$(mktemp -d)
ditto "$APP" "$STAGE/Cloudreve.app"
ln -s /Applications "$STAGE/Applications"
hdiutil create -volname "Cloudreve" -srcfolder "$STAGE" -ov -format UDZO "$DMG"
rm -rf "$STAGE"

# 3. Sign DMG, notarize with Apple, and staple
# (One-time setup: xcrun notarytool store-credentials "cloudreve-notary" --apple-id ... --team-id ... --password ...)
codesign --force --timestamp --sign "$CLOUDREVE_SIGNING_IDENTITY" "$DMG"
xcrun notarytool submit "$DMG" --keychain-profile "cloudreve-notary" --wait
xcrun stapler staple "$DMG"

# 4. Verify Gatekeeper acceptance before uploading to GitHub Releases
xcrun stapler validate "$DMG"
spctl -a -vvv -t open --context context:primary-signature "$DMG"
```

If shipping a `.zip` instead of a `.dmg`, submit the `.zip` to `notarytool`, run `xcrun stapler staple "$APP"`, and re-zip with `ditto -c -k --keepParent "$APP" dist/Cloudreve-0.3.0-universal.zip`.

## Platform Differences vs. Windows

| Area | macOS (File Provider) | Windows (CFAPI) |
|---|---|---|
| Local folder path | OS-managed under `~/Library/CloudStorage/` | User-chosen local directory |
| File manager UI | Finder sidebar, badges (shared / no access / conflict), cloud thumbnails, scoped sync & View online actions, native Remove Download | Explorer navigation pane, custom thumbnails, context menus |
| Menu bar / Tray | Accessory app (`LSUIElement`), monochrome template icon, native `NSPopover` | Colored tray icon and borderless popup |
| Conflict resolution | Saves local backup + Finder badge + notification + Conflicts window (`Keep remote` / `Use local` / `Keep both`) | Conflict copy file + Windows toast |
| Ignore files | `.ignore` / `.cloudreveignore` per folder; macOS downloads what they match, then the cloud copy is deleted. After typing rules into a blank file, run **Sync entire drive** if the editor saves in place | Same, applied by the app |
| Ignore patterns in Settings | Supported per drive, for new files only: files already in the cloud keep syncing | Supported per drive; matching files stop syncing |
| Storage bar | In Settings | In Settings and in Explorer |
| Downloads at once | 1 to 16 per drive, 8 by default | Same |
| Turning off virtual files | Supported per drive; macOS keeps everything downloaded | Supported per drive |
| Choosing folders, syncing a second folder, external drives | Not implemented. macOS picks the path itself, but from macOS 15 a drive can be put on an encrypted APFS disk | Supported per drive |
| Drive scope | Personal drive (`cloudreve://my/...`) | Personal drive |

## Verification

```bash
cargo test -p cloudreve-api -p cloudreve-sync -p cloudreve-file-provider -p cloudreve-desktop --lib
cargo clippy -p cloudreve-file-provider --all-targets --no-deps -- -D warnings
yarn --cwd ui lint && yarn --cwd ui build

# Native macOS popover & plugin-callback regression tests (briefly displays a test popover)
CLOUDREVE_RUN_NATIVE_UI_TESTS=1 cargo test -p cloudreve-desktop --test macos_popup
```
