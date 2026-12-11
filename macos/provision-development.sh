#!/bin/bash
set -euo pipefail
umask 077

cd "$(dirname "$0")/.."
root="$PWD"
team="${CLOUDREVE_TEAM_ID:?Set CLOUDREVE_TEAM_ID to your development team.}"
bundle_id="${CLOUDREVE_BUNDLE_ID:?Set a unique CLOUDREVE_BUNDLE_ID for local testing.}"
group="${CLOUDREVE_APP_GROUP:-$team.$bundle_id}"
case "$bundle_id" in
    *[!A-Za-z0-9.-]*|.*|*.) echo "Invalid bundle identifier." >&2; exit 1 ;;
esac
case "$group" in
    "$team".*) ;;
    *) echo "This local-development helper requires a Team-ID-prefixed macOS App Group." >&2; exit 1 ;;
esac

if [ -z "${DEVELOPER_DIR:-}" ]; then
    developer_dir=$(xcode-select -p)
    if [ ! -x "$developer_dir/usr/bin/xcodebuild" ]; then
        developer_dir=/Applications/Xcode.app/Contents/Developer
    fi
    export DEVELOPER_DIR="$developer_dir"
fi
if [ ! -x "$DEVELOPER_DIR/usr/bin/xcodebuild" ]; then
    echo "Full Xcode is required. Set DEVELOPER_DIR to its Contents/Developer directory." >&2
    exit 1
fi

output="$root/target/macos-provisioning/$bundle_id"
mkdir -p "$output"
arch=$(uname -m)
for component in host extension; do
    component_id="$bundle_id"
    if [ "$component" = extension ]; then component_id="$bundle_id.fileprovider"; fi
    "$DEVELOPER_DIR/usr/bin/xcodebuild" \
        -project "$root/macos/SigningHelper.xcodeproj" \
        -target SigningHelper -configuration Debug -sdk macosx -arch "$arch" \
        -allowProvisioningUpdates -allowProvisioningDeviceRegistration \
        "DEVELOPMENT_TEAM=$team" "PRODUCT_BUNDLE_IDENTIFIER=$component_id" \
        "CLOUDREVE_APP_GROUP=$group" \
        "CONFIGURATION_BUILD_DIR=$output/$component-build" \
        "OBJROOT=$output/$component-intermediates" \
        -quiet build
    generated="$output/$component-build/SigningHelper.appex/Contents/embedded.provisionprofile"
    if [ ! -f "$generated" ]; then
        echo "Xcode did not generate a development profile for $component_id." >&2
        exit 1
    fi
    cp "$generated" "$output/$component.provisionprofile"
    printf '%s profile expires: ' "$component"
    security cms -D -i "$output/$component.provisionprofile" 2>/dev/null |
        plutil -extract ExpirationDate raw -o - -
done

printf '\nUse these profiles when building with your Apple Development identity:\n'
printf 'export CLOUDREVE_APP_PROFILE=%q\n' "$output/host.provisionprofile"
printf 'export CLOUDREVE_EXTENSION_PROFILE=%q\n' "$output/extension.provisionprofile"
printf 'bash macos/build.sh --debug\n'
