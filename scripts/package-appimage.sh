#!/bin/sh
# Package a completed Linux desktop bundle into a self-contained Type-2 AppImage
# using the static FUSE 3 AppImage type2-runtime (no libfuse2 required on Ubuntu 24.04+).
set -eu

if [ "$#" -lt 3 ]; then
    printf 'Usage: %s BUNDLE_DIR OUTPUT_APPIMAGE RUNTIME_BINARY\n' "$0" >&2
    exit 2
fi

bundle_dir=$1
output_appimage=$2
runtime_bin=$3

case "$0" in
    */*) script_dir=$(CDPATH= cd -P -- "${0%/*}" && pwd -P) ;;
    *)   script_dir=$(pwd -P) ;;
esac
checkout=$(CDPATH= cd -P -- "$script_dir/.." && pwd -P)

[ -d "$bundle_dir/bin" ] || { printf 'Missing bundle bin directory: %s\n' "$bundle_dir/bin" >&2; exit 1; }
[ -f "$bundle_dir/bin/scripts/browser_acp_bridge.py" ] || { printf 'Missing Browser ACP bridge script in bundle: %s\n' "$bundle_dir/bin/scripts/browser_acp_bridge.py" >&2; exit 1; }
[ -f "$bundle_dir/bin/extensions/gemini-acp-bridge/manifest.json" ] || { printf 'Missing Chrome extension in bundle: %s\n' "$bundle_dir/bin/extensions/gemini-acp-bridge/manifest.json" >&2; exit 1; }
[ ! -e "$bundle_dir/bin/extensions/gemini-acp-bridge/bridge.test.mjs" ] || { printf 'Test file must not be shipped in bundle: %s\n' "$bundle_dir/bin/extensions/gemini-acp-bridge/bridge.test.mjs" >&2; exit 1; }
[ -f "$runtime_bin" ] || { printf 'Missing AppImage runtime binary: %s\n' "$runtime_bin" >&2; exit 1; }
command -v mksquashfs >/dev/null 2>&1 || { printf 'mksquashfs is required (install squashfs-tools).\n' >&2; exit 1; }

stage=$(mktemp -d "${TMPDIR:-/tmp}/ai-personas-appimage.XXXXXX")
trap 'rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM

appdir="$stage/AppDir"
mkdir -p \
    "$appdir/usr/bin" \
    "$appdir/usr/share/applications" \
    "$appdir/usr/share/icons/hicolor/scalable/apps" \
    "$appdir/usr/share/doc/ai-personas"

cp -RP "$bundle_dir/bin/." "$appdir/usr/bin/"
cp "$bundle_dir/LICENSE" "$appdir/usr/share/doc/ai-personas/LICENSE"
if [ -f "$bundle_dir/NOTICE" ]; then
    cp "$bundle_dir/NOTICE" "$appdir/usr/share/doc/ai-personas/NOTICE"
elif [ -f "$checkout/NOTICE" ]; then
    cp "$checkout/NOTICE" "$appdir/usr/share/doc/ai-personas/NOTICE"
fi
cp "$bundle_dir/README.md" "$appdir/usr/share/doc/ai-personas/README.md"
if [ -d "$bundle_dir/licenses" ]; then
    cp -RP "$bundle_dir/licenses" "$appdir/usr/share/doc/ai-personas/licenses"
fi

cat > "$appdir/AppRun" <<'APPRUN'
#!/bin/sh
set -eu
case "$0" in
    */*) HERE=$(CDPATH= cd -P -- "${0%/*}" && pwd -P) ;;
    *)   HERE=$(pwd -P) ;;
esac
exec "$HERE/usr/bin/personas" "$@"
APPRUN
chmod 755 "$appdir/AppRun"

cat > "$appdir/org.ai-personas.desktop.desktop" <<'DESKTOP'
[Desktop Entry]
Version=1.0
Type=Application
Name=Persona Studio
Comment=Create personas, work together, and follow their results
Exec=personas-desktop %F
Icon=org.ai-personas.desktop
Terminal=false
Categories=Office;Utility;
StartupWMClass=org.ai-personas.desktop
DESKTOP
chmod 644 "$appdir/org.ai-personas.desktop.desktop"
cp "$appdir/org.ai-personas.desktop.desktop" \
    "$appdir/usr/share/applications/org.ai-personas.desktop.desktop"

cp "$checkout/packaging/personas.svg" "$appdir/org.ai-personas.desktop.svg"
cp "$checkout/packaging/personas.svg" \
    "$appdir/usr/share/icons/hicolor/scalable/apps/org.ai-personas.desktop.svg"
ln -s org.ai-personas.desktop.svg "$appdir/.DirIcon"

mksquashfs "$appdir" "$stage/payload.squashfs" \
    -root-owned \
    -noappend \
    -comp zstd \
    -quiet

mkdir -p "$(dirname "$output_appimage")"
cat "$runtime_bin" "$stage/payload.squashfs" > "$stage/out.AppImage"
chmod 755 "$stage/out.AppImage"
mv -f "$stage/out.AppImage" "$output_appimage"
printf 'AppImage bundle: %s\n' "$output_appimage"
