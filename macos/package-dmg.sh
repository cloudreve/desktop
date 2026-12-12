#!/bin/bash
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "Usage: bash macos/package-dmg.sh <path-to-Cloudreve.app> <output.dmg>" >&2
    exit 2
fi

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
app_path="$1"
output_dmg="$2"

if [ ! -d "$app_path" ]; then
    echo "App bundle not found: $app_path" >&2
    exit 1
fi

app_abs="$(cd "$(dirname "$app_path")" && pwd)/$(basename "$app_path")"
mkdir -p "$(dirname "$output_dmg")"
output_abs="$(cd "$(dirname "$output_dmg")" && pwd)/$(basename "$output_dmg")"
rm -f "$output_abs"

dmgbuild_cmd=()
venv_dir=""
cleanup() {
    if [ -n "$venv_dir" ] && [ -d "$venv_dir" ]; then
        rm -rf "$venv_dir"
    fi
}
trap cleanup EXIT

if command -v dmgbuild >/dev/null 2>&1; then
    dmgbuild_cmd=(dmgbuild)
elif command -v uvx >/dev/null 2>&1; then
    dmgbuild_cmd=(uvx --from dmgbuild dmgbuild)
else
    venv_dir="$(mktemp -d)"
    python3 -m venv "$venv_dir"
    "$venv_dir/bin/pip" install --quiet --disable-pip-version-check dmgbuild
    dmgbuild_cmd=("$venv_dir/bin/dmgbuild")
fi

"${dmgbuild_cmd[@]}" \
    -s "$repo_root/macos/dmg/settings.py" \
    -D "app=$app_abs" \
    -D "background=$repo_root/macos/dmg/background.png" \
    -D "icon=$repo_root/src-tauri/icons/icon.icns" \
    --detach-retries 10 \
    "Cloudreve" \
    "$output_abs"

hdiutil verify "$output_abs"
echo "Packaged DMG: $output_abs"
