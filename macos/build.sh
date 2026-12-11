#!/bin/bash
set -euo pipefail

cd "$(dirname "$0")/.."
unsigned=false
profile=release
for argument in "$@"; do
    case "$argument" in
        --unsigned) unsigned=true ;;
        --debug) profile=debug ;;
        *) echo "Usage: bash macos/build.sh [--unsigned] [--debug]" >&2; exit 2 ;;
    esac
done

case "$(uname -m)" in
    arm64) default_target=aarch64-apple-darwin ;;
    x86_64) default_target=x86_64-apple-darwin ;;
    *) echo "Build on macOS with the Apple SDK installed." >&2; exit 1 ;;
esac
target="${CLOUDREVE_RUST_TARGET:-$default_target}"
case "$target" in
    aarch64-apple-darwin) rust_targets=(aarch64-apple-darwin) ;;
    x86_64-apple-darwin) rust_targets=(x86_64-apple-darwin) ;;
    universal-apple-darwin) rust_targets=(aarch64-apple-darwin x86_64-apple-darwin) ;;
    *) echo "Unsupported macOS target: $target (use aarch64-apple-darwin, x86_64-apple-darwin, or universal-apple-darwin)" >&2; exit 1 ;;
esac
if command -v rustup >/dev/null 2>&1; then
    installed_targets=$(rustup target list --installed)
    for rust_target in "${rust_targets[@]}"; do
        if ! printf '%s\n' "$installed_targets" | grep -qx "$rust_target"; then
            echo "Missing Rust target $rust_target. Install it with: rustup target add $rust_target" >&2
            exit 1
        fi
    done
fi
identity="${CLOUDREVE_SIGNING_IDENTITY:-}"
team="${CLOUDREVE_TEAM_ID:-}"
bundle_id="${CLOUDREVE_BUNDLE_ID:-cloudreve.desktop}"
if ! $unsigned && { [ -z "$identity" ] || [ -z "$team" ]; }; then
    echo "Set CLOUDREVE_SIGNING_IDENTITY and CLOUDREVE_TEAM_ID, or use --unsigned for build-only verification." >&2
    exit 1
fi
if [ -n "${CLOUDREVE_APP_GROUP:-}" ]; then
    group="$CLOUDREVE_APP_GROUP"
elif $unsigned; then
    group=group.cloudreve.desktop
else
    group="$team.$bundle_id"
fi
if ! $unsigned; then
    case "$group" in
        "$team".*) ;;
        group.*)
            if [ ! -f "${CLOUDREVE_APP_PROFILE:-}" ] || [ ! -f "${CLOUDREVE_EXTENSION_PROFILE:-}" ]; then
                echo "A registered group.* App Group requires matching app and extension provisioning profiles. Alternatively use $team.$bundle_id." >&2
                exit 1
            fi
            ;;
        *) echo "Use a Team-ID-prefixed macOS App Group or an authorized registered group.* identifier." >&2; exit 1 ;;
    esac
fi

export MACOSX_DEPLOYMENT_TARGET=13.0
tauri_args=(tauri build --target "$target" --bundles app --no-sign --ci --config '{"build":{"beforeBuildCommand":""}}')
if [ "$profile" = debug ]; then tauri_args+=(--debug); fi
yarn --cwd ui build
for rust_target in "${rust_targets[@]}"; do
    cargo_args=(build -p cloudreve-file-provider --target "$rust_target")
    if [ "$profile" != debug ]; then cargo_args+=(--release); fi
    cargo "${cargo_args[@]}"
done
cargo "${tauri_args[@]}"

build_root="target/$target/$profile"
app="$build_root/bundle/macos/Cloudreve.app"
extension="$app/Contents/PlugIns/CloudreveFileProvider.appex"
mkdir -p "$extension/Contents/MacOS" "$build_root/file-provider"
cp macos/Extension/Info.plist "$extension/Contents/Info.plist"
cp macos/Host/Host.entitlements "$build_root/file-provider/Host.entitlements"
cp macos/Extension/Extension.entitlements "$build_root/file-provider/Extension.entitlements"

plist=/usr/libexec/PlistBuddy
"$plist" -c "Set :CFBundleIdentifier $bundle_id" "$app/Contents/Info.plist"
"$plist" -c "Set :CloudreveAppGroup $group" "$app/Contents/Info.plist"
"$plist" -c "Set :CFBundleIdentifier $bundle_id.fileprovider" "$extension/Contents/Info.plist"
"$plist" -c "Set :CloudreveAppGroup $group" "$extension/Contents/Info.plist"
"$plist" -c "Set :NSExtension:NSExtensionFileProviderDocumentGroup $group" "$extension/Contents/Info.plist"
for key in CFBundleVersion CFBundleShortVersionString; do
    version=$("$plist" -c "Print :$key" "$app/Contents/Info.plist")
    "$plist" -c "Set :$key $version" "$extension/Contents/Info.plist"
done
for component in Host Extension; do
    "$plist" -c "Set :com.apple.security.application-groups:0 $group" "$build_root/file-provider/$component.entitlements"
done

mkdir -p "$app/Contents/Resources" "$extension/Contents/Resources"
cp -R macos/Extension/Resources/. "$extension/Contents/Resources/"
for localization in en zh-Hans; do
    cp "$extension/Contents/Resources/$localization.lproj/Localizable.strings" \
        "$extension/Contents/Resources/$localization.lproj/InfoPlist.strings"
done
for icon in lock people; do
    iconset="$build_root/file-provider/$icon.iconset"
    source_png="$build_root/file-provider/$icon-source.png"
    rm -rf "$iconset"
    mkdir -p "$iconset"
    sips -s format png "package/Images/lightTheme/$icon.ico" --out "$source_png" >/dev/null
    sips -z 16 16 "$source_png" --out "$iconset/icon_16x16.png" >/dev/null
    sips -z 32 32 "$source_png" --out "$iconset/icon_16x16@2x.png" >/dev/null
    cp "$iconset/icon_16x16@2x.png" "$iconset/icon_32x32.png"
    sips -z 64 64 "$source_png" --out "$iconset/icon_32x32@2x.png" >/dev/null
    sips -z 128 128 "$source_png" --out "$iconset/icon_128x128.png" >/dev/null
    sips -z 256 256 "$source_png" --out "$iconset/icon_128x128@2x.png" >/dev/null
    iconutil -c icns "$iconset" -o "$app/Contents/Resources/cloudreve-$icon.icns"
done
conflict_iconset="$build_root/file-provider/conflict.iconset"
rm -rf "$conflict_iconset"
mkdir -p "$conflict_iconset"
xcrun swift - "$conflict_iconset" <<'SWIFT'
import AppKit
import CoreGraphics

let output = URL(fileURLWithPath: CommandLine.arguments[1])
let entries: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
]

for (filename, size) in entries {
    let s = CGFloat(size)
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size,
        bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
        colorSpaceName: .deviceRGB, bytesPerRow: size * 4, bitsPerPixel: 32
    )!
    NSGraphicsContext.saveGraphicsState()
    let nsContext = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.current = nsContext
    let ctx = nsContext.cgContext
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    ctx.clear(CGRect(x: 0, y: 0, width: s, height: s))

    // Full-bleed red badge circle with subtle darker border for Light/Dark Finder contrast.
    let strokeWidth = max(1.0, s * 0.04)
    let inset = strokeWidth * 0.5 + s * 0.015
    let circleRect = CGRect(x: inset, y: inset, width: s - inset * 2, height: s - inset * 2)
    ctx.setFillColor(red: 0.90, green: 0.22, blue: 0.21, alpha: 1.0)
    ctx.fillEllipse(in: circleRect)
    ctx.setStrokeColor(red: 0.72, green: 0.11, blue: 0.11, alpha: 1.0)
    ctx.setLineWidth(strokeWidth)
    ctx.strokeEllipse(in: circleRect)

    // Bold white exclamation mark centered in CoreGraphics bottom-left coordinates.
    ctx.setFillColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 1.0)
    let dotSize = s * 0.165
    let dotRect = CGRect(x: (s - dotSize) / 2.0, y: s * 0.185, width: dotSize, height: dotSize)
    ctx.fillEllipse(in: dotRect)

    let barWidth = s * 0.165
    let barBottom = s * 0.43
    let barTop = s * 0.815
    let barRect = CGRect(x: (s - barWidth) / 2.0, y: barBottom, width: barWidth, height: barTop - barBottom)
    let barPath = CGPath(roundedRect: barRect, cornerWidth: barWidth / 2.0, cornerHeight: barWidth / 2.0, transform: nil)
    ctx.addPath(barPath)
    ctx.fillPath()

    NSGraphicsContext.restoreGraphicsState()
    let data = rep.representation(using: .png, properties: [:])!
    try data.write(to: output.appendingPathComponent(filename))
}
SWIFT
iconutil -c icns "$conflict_iconset" -o "$app/Contents/Resources/cloudreve-conflict.icns"
python3 - "$app" "$extension" "$bundle_id" <<'PY'
import plistlib
import sys
from pathlib import Path

app, extension = map(Path, sys.argv[1:3])
bundle = sys.argv[3]
host_path = app / "Contents/Info.plist"
extension_path = extension / "Contents/Info.plist"
with host_path.open("rb") as source:
    host_info = plistlib.load(source)
with extension_path.open("rb") as source:
    extension_info = plistlib.load(source)
types = host_info.setdefault("UTExportedTypeDeclarations", [])
types[:] = [item for item in types if item.get("UTTypeIdentifier") not in
            {f"{bundle}.badge.lock", f"{bundle}.badge.people", f"{bundle}.badge.conflict", f"{bundle}.badge.conflict1"}]
host_info["CFBundleLocalizations"] = list(dict.fromkeys(
    host_info.get("CFBundleLocalizations", []) + ["en", "zh-Hans"]))
for icon in ("lock", "people", "conflict"):
    types.append({
        "UTTypeIdentifier": f"{bundle}.badge.{icon}",
        "UTTypeConformsTo": ["com.apple.icon-decoration.badge"],
        "UTTypeIconFile": f"cloudreve-{icon}.icns",
        "UTTypeDescription": f"Cloudreve {icon} badge",
    })
for decoration in extension_info["NSExtension"]["NSFileProviderDecorations"]:
    if "BadgeImageType" in decoration:
        icon = decoration["BadgeImageType"].rsplit(".", 1)[1]
        decoration["BadgeImageType"] = f"{bundle}.badge.{icon}"
with host_path.open("wb") as target:
    plistlib.dump(host_info, target)
with extension_path.open("wb") as target:
    plistlib.dump(extension_info, target)
PY

compile_extension() {
    local rust_target="$1"
    local output_bin="$2"
    local swift_arch
    case "$rust_target" in
        aarch64-apple-darwin) swift_arch=arm64 ;;
        x86_64-apple-darwin) swift_arch=x86_64 ;;
    esac
    xcrun swiftc -swift-version 5 -O -parse-as-library -emit-executable \
        -module-name CloudreveFileProvider -target "$swift_arch-apple-macosx13.0" \
        -import-objc-header macos/Extension/Bridge.h macos/Extension/*.swift \
        "target/$rust_target/$profile/libcloudreve_file_provider.a" \
        -framework FileProvider -framework Foundation -framework UniformTypeIdentifiers \
        -framework AppKit -framework Security -framework SystemConfiguration -framework ServiceManagement -framework WebKit -framework UserNotifications \
        -liconv -lresolv -lc++ -Xlinker -e -Xlinker _NSExtensionMain -Xlinker -dead_strip \
        -o "$output_bin"
}

if [ "$target" = universal-apple-darwin ]; then
    compile_extension aarch64-apple-darwin "$build_root/file-provider/CloudreveFileProvider-arm64"
    compile_extension x86_64-apple-darwin "$build_root/file-provider/CloudreveFileProvider-x86_64"
    lipo -create \
        "$build_root/file-provider/CloudreveFileProvider-arm64" \
        "$build_root/file-provider/CloudreveFileProvider-x86_64" \
        -output "$extension/Contents/MacOS/CloudreveFileProvider"
else
    compile_extension "$target" "$extension/Contents/MacOS/CloudreveFileProvider"
fi

sign_flags=(--force --options runtime --generate-entitlement-der)
if $unsigned; then
    identity=-
else
    if [ "$profile" = debug ]; then
        sign_flags+=(--timestamp=none)
    else
        sign_flags+=(--timestamp)
    fi
    for component in Host Extension; do
        component_id="$bundle_id"
        component_profile="${CLOUDREVE_APP_PROFILE:-}"
        component_bundle="$app"
        if [ "$component" = Extension ]; then
            component_id="$bundle_id.fileprovider"
            component_profile="${CLOUDREVE_EXTENSION_PROFILE:-}"
            component_bundle="$extension"
        fi
        # Without a profile, use the identity in the certificate and the signed
        # bundle identifier; do not claim profile-backed application entitlements.
        if [ -n "$component_profile" ]; then
            "$plist" -c "Add :com.apple.developer.team-identifier string $team" "$build_root/file-provider/$component.entitlements"
            "$plist" -c "Add :com.apple.application-identifier string $team.$component_id" "$build_root/file-provider/$component.entitlements"
            cp "$component_profile" "$component_bundle/Contents/embedded.provisionprofile"
        fi
        if [ "$profile" = debug ]; then
            "$plist" -c "Add :com.apple.security.get-task-allow bool true" "$build_root/file-provider/$component.entitlements"
        fi
    done
fi
codesign "${sign_flags[@]}" --sign "$identity" --identifier "$bundle_id.fileprovider" \
    --entitlements "$build_root/file-provider/Extension.entitlements" "$extension"
codesign "${sign_flags[@]}" --sign "$identity" --identifier "$bundle_id" \
    --entitlements "$build_root/file-provider/Host.entitlements" "$app"
codesign --verify --deep --strict "$app"
echo "Built: $app"
if $unsigned; then
    echo "UI-preview build only: protected App Group access and File Provider registration are disabled until properly signed."
else
    echo "Not notarized. Notarize and staple the complete app before distribution."
fi
