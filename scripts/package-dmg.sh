#!/bin/sh
# Package a completed macOS Persona Studio bundle into a compressed .dmg disk
# image containing Personas.app and an /Applications symlink for drag-to-install.
set -eu

if [ "$#" -lt 2 ]; then
    printf 'Usage: %s BUNDLE_DIR OUTPUT_DMG [VOLUME_NAME]\n' "$0" >&2
    exit 2
fi

bundle_dir=$1
output_dmg=$2
vol_name=${3:-"Persona Studio"}

[ "$(uname -s)" = Darwin ] || { printf 'macOS .dmg packaging requires Darwin.\n' >&2; exit 1; }
[ -d "$bundle_dir/Personas.app" ] || { printf 'Missing Personas.app in bundle: %s\n' "$bundle_dir" >&2; exit 1; }
[ -x "$bundle_dir/Personas.app/Contents/MacOS/personas-desktop" ] || {
    printf 'Missing personas-desktop executable inside %s/Personas.app\n' "$bundle_dir" >&2
    exit 1
}
[ -f "$bundle_dir/Personas.app/Contents/MacOS/scripts/browser_acp_bridge.py" ] || {
    printf 'Missing Browser ACP bridge script inside %s/Personas.app\n' "$bundle_dir" >&2
    exit 1
}
[ -f "$bundle_dir/Personas.app/Contents/MacOS/extensions/gemini-acp-bridge/manifest.json" ] || {
    printf 'Missing Chrome extension inside %s/Personas.app\n' "$bundle_dir" >&2
    exit 1
}
[ ! -e "$bundle_dir/Personas.app/Contents/MacOS/extensions/gemini-acp-bridge/bridge.test.mjs" ] || {
    printf 'Test file must not be shipped inside %s/Personas.app\n' "$bundle_dir" >&2
    exit 1
}
[ -f "$bundle_dir/Personas.app/Contents/Resources/NOTICE" ] || {
    printf 'Missing NOTICE inside %s/Personas.app/Contents/Resources\n' "$bundle_dir" >&2
    exit 1
}
[ -d "$bundle_dir/Personas.app/Contents/Resources/licenses/fonts" ] || {
    printf 'Missing font licenses inside %s/Personas.app/Contents/Resources\n' "$bundle_dir" >&2
    exit 1
}

stage=$(mktemp -d "${TMPDIR:-/tmp}/ai-personas-dmg.XXXXXX")
trap 'rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM

root="$stage/root"
mkdir -p "$root"
cp -RP "$bundle_dir/Personas.app" "$root/Personas.app"
ln -s /Applications "$root/Applications"
[ ! -f "$bundle_dir/README.md" ] || cp "$bundle_dir/README.md" "$root/README.md"
[ ! -f "$bundle_dir/LICENSE" ] || cp "$bundle_dir/LICENSE" "$root/LICENSE"
[ ! -f "$bundle_dir/NOTICE" ] || cp "$bundle_dir/NOTICE" "$root/NOTICE"
[ ! -d "$bundle_dir/licenses" ] || cp -RP "$bundle_dir/licenses" "$root/licenses"

mkdir -p "$(dirname "$output_dmg")"
hdiutil create \
    -volname "$vol_name" \
    -srcfolder "$root" \
    -ov \
    -format UDZO \
    -imagekey zlib-level=9 \
    "$stage/out.dmg" >/dev/null
mv -f "$stage/out.dmg" "$output_dmg"

printf 'macOS disk image: %s\n' "$output_dmg"
