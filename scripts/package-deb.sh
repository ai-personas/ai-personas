#!/bin/sh
# Package a completed Linux desktop bundle into a native Debian/Ubuntu .deb
# installer so Ubuntu users can double-click to install Persona Studio straight
# into their Applications launcher and PATH.
set -eu

if [ "$#" -lt 2 ]; then
    printf 'Usage: %s BUNDLE_DIR OUTPUT_DEB [VERSION] [DEB_ARCH]\n' "$0" >&2
    exit 2
fi

bundle_dir=$1
output_deb=$2
version=${3-}
deb_arch=${4-}

case "$0" in
    */*) script_dir=$(CDPATH= cd -P -- "${0%/*}" && pwd -P) ;;
    *)   script_dir=$(pwd -P) ;;
esac
checkout=$(CDPATH= cd -P -- "$script_dir/.." && pwd -P)

[ -d "$bundle_dir/bin" ] || { printf 'Missing bundle bin directory: %s\n' "$bundle_dir/bin" >&2; exit 1; }
for name in personas-desktop ai-personas personas-auth personas-provider; do
    [ -x "$bundle_dir/bin/$name" ] || { printf 'Missing executable in bundle: %s\n' "$bundle_dir/bin/$name" >&2; exit 1; }
done
[ -f "$bundle_dir/bin/scripts/browser_acp_bridge.py" ] || { printf 'Missing Browser ACP bridge script in bundle: %s\n' "$bundle_dir/bin/scripts/browser_acp_bridge.py" >&2; exit 1; }
[ -f "$bundle_dir/bin/extensions/gemini-acp-bridge/manifest.json" ] || { printf 'Missing Chrome extension in bundle: %s\n' "$bundle_dir/bin/extensions/gemini-acp-bridge/manifest.json" >&2; exit 1; }
[ ! -e "$bundle_dir/bin/extensions/gemini-acp-bridge/bridge.test.mjs" ] || { printf 'Test file must not be shipped in bundle: %s\n' "$bundle_dir/bin/extensions/gemini-acp-bridge/bridge.test.mjs" >&2; exit 1; }

if [ -z "$version" ]; then
    version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$checkout/Cargo.toml" | head -n 1)
    [ -n "$version" ] || version="0.4.0"
fi

if [ -z "$deb_arch" ]; then
    case "$(uname -m)" in
        x86_64)  deb_arch=amd64 ;;
        aarch64) deb_arch=arm64 ;;
        *) printf 'Unsupported architecture for .deb packaging: %s\n' "$(uname -m)" >&2; exit 1 ;;
    esac
fi

stage=$(mktemp -d "${TMPDIR:-/tmp}/ai-personas-deb.XXXXXX")
trap 'rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM

pkg="$stage/pkg"
mkdir -p \
    "$pkg/DEBIAN" \
    "$pkg/opt/ai-personas/bin" \
    "$pkg/usr/bin" \
    "$pkg/usr/share/applications" \
    "$pkg/usr/share/icons/hicolor/scalable/apps" \
    "$pkg/usr/share/doc/ai-personas"

cp -RP "$bundle_dir/bin/." "$pkg/opt/ai-personas/bin/"
cp "$bundle_dir/LICENSE" "$pkg/usr/share/doc/ai-personas/LICENSE"
if [ -f "$bundle_dir/NOTICE" ]; then
    cp "$bundle_dir/NOTICE" "$pkg/usr/share/doc/ai-personas/NOTICE"
elif [ -f "$checkout/NOTICE" ]; then
    cp "$checkout/NOTICE" "$pkg/usr/share/doc/ai-personas/NOTICE"
fi
cp "$bundle_dir/README.md" "$pkg/usr/share/doc/ai-personas/README.md"
if [ -d "$bundle_dir/licenses" ]; then
    cp -RP "$bundle_dir/licenses" "$pkg/usr/share/doc/ai-personas/licenses"
fi
chmod -R go-w "$pkg/opt/ai-personas" "$pkg/usr/share/doc/ai-personas"

ln -s /opt/ai-personas/bin/personas-desktop "$pkg/usr/bin/personas-desktop"
ln -s /opt/ai-personas/bin/ai-personas "$pkg/usr/bin/ai-personas"
ln -s /opt/ai-personas/bin/personas "$pkg/usr/bin/personas"
ln -s /opt/ai-personas/bin/personas-auth "$pkg/usr/bin/personas-auth"
ln -s /opt/ai-personas/bin/personas-provider "$pkg/usr/bin/personas-provider"

cat > "$pkg/usr/share/applications/org.ai-personas.desktop.desktop" <<'DESKTOP'
[Desktop Entry]
Version=1.0
Type=Application
Name=Persona Studio
Comment=Create personas, work together, and follow their results
Exec=/opt/ai-personas/bin/personas-desktop %F
Icon=org.ai-personas.desktop
Terminal=false
Categories=Office;Utility;
StartupWMClass=org.ai-personas.desktop
DESKTOP
chmod 644 "$pkg/usr/share/applications/org.ai-personas.desktop.desktop"

cp "$checkout/packaging/personas.svg" \
    "$pkg/usr/share/icons/hicolor/scalable/apps/org.ai-personas.desktop.svg"
chmod 644 "$pkg/usr/share/icons/hicolor/scalable/apps/org.ai-personas.desktop.svg"

installed_kb=$(du -sk "$pkg" | awk '{print $1}')

cat > "$pkg/DEBIAN/control" <<CONTROL
Package: ai-personas
Version: $version
Section: utils
Priority: optional
Architecture: $deb_arch
Installed-Size: $installed_kb
Maintainer: AI Personas <5106694+ai-personas@users.noreply.github.com>
Homepage: https://github.com/ai-personas/ai-personas
Depends: libc6, libxkbcommon0, libwayland-client0 | libx11-6, libgl1, libpango-1.0-0, libpangoft2-1.0-0, libharfbuzz0b, libfontconfig1, libglib2.0-0t64 | libglib2.0-0
Recommends: poppler-utils
Description: Persona Studio and AI Personas local runtime
 Open-source desktop studio and runtime for continuing AI personas that
 collaborate on shared work, stream live thoughts and real-time visual
 file changes, and deliver verifiable local artifacts.
CONTROL

cat > "$pkg/DEBIAN/postinst" <<'POSTINST'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
POSTINST
chmod 755 "$pkg/DEBIAN/postinst"

cat > "$pkg/DEBIAN/postrm" <<'POSTRM'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
POSTRM
chmod 755 "$pkg/DEBIAN/postrm"

mkdir -p "$(dirname "$output_deb")"
dpkg-deb --root-owner-group --build "$pkg" "$stage/out.deb" >/dev/null
mv -f "$stage/out.deb" "$output_deb"
printf 'Debian package: %s\n' "$output_deb"
