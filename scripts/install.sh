#!/bin/sh
# One-command installer for AI Personas / Persona Studio on Linux and macOS.
# Downloads the latest verified prebuilt bundle from GitHub Releases, checks
# SHA256SUMS, and registers the desktop launcher icon so Persona Studio can be
# opened with one click from your Applications menu (no browser warning).
#
# Usage:
#   curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/ai-personas/ai-personas/main/scripts/install.sh | sh
#   curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/ai-personas/ai-personas/main/scripts/install.sh | AI_PERSONAS_RELEASE=v0.4.0 sh
set -eu

REPO=${AI_PERSONAS_REPO:-ai-personas/ai-personas}
TAG=${AI_PERSONAS_RELEASE:-latest-build}

os=$(uname -s)
arch=$(uname -m)
case "$os-$arch" in
    Linux-x86_64)  platform=linux-x86_64 ;;
    Linux-aarch64|Linux-arm64) platform=linux-aarch64 ;;
    Darwin-arm64)  platform=macos-arm64 ;;
    Darwin-x86_64) platform=macos-x86_64 ;;
    *)
        printf 'Unsupported platform: %s-%s\n' "$os" "$arch" >&2
        exit 1
        ;;
esac

archive="ai-personas-${platform}.tar.gz"
base_url="https://github.com/${REPO}/releases/download/${TAG}"

stage=$(mktemp -d "${TMPDIR:-/tmp}/ai-personas-install.XXXXXX")
swap_parent=""
desktop_tmp=""
icon_tmp=""
cleanup() {
    rm -rf "$stage" "${swap_parent-}" "${desktop_tmp-}" "${icon_tmp-}"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

desktop_escape_exec() {
    # Per the Freedesktop Desktop Entry Spec, double-quoted Exec arguments
    # escape \, ", $, and ` (plus general string escaping for \) and % as %%.
    printf '%s' "$1" | sed \
        -e 's/\\/\\\\\\\\/g' \
        -e 's/"/\\\\"/g' \
        -e 's/\$/\\\\$/g' \
        -e 's/`/\\\\`/g' \
        -e 's/%/%%/g'
}

printf 'Downloading %s (%s)...\n' "$archive" "$TAG"
curl --proto '=https' --tlsv1.2 -fsSL --retry 2 "${base_url}/${archive}" -o "${stage}/${archive}"
curl --proto '=https' --tlsv1.2 -fsSL --retry 2 "${base_url}/SHA256SUMS" -o "${stage}/SHA256SUMS"

expected=$(awk -v f="$archive" '
    {
        sub(/\r$/, "")
        name = $2
        sub(/^\*/, "", name)
        if (name == f) {
            count++
            hash = tolower($1)
        }
    }
    END {
        if (count == 1 && length(hash) == 64 && hash ~ /^[0-9a-f]+$/) print hash
    }
' "${stage}/SHA256SUMS")
[ -n "$expected" ] || { printf 'Could not find a valid unique entry for %s in SHA256SUMS.\n' "$archive" >&2; exit 1; }
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "${stage}/${archive}" | awk '{print tolower($1)}')
else
    actual=$(shasum -a 256 "${stage}/${archive}" | awk '{print tolower($1)}')
fi
[ "$actual" = "$expected" ] || {
    printf 'SHA-256 mismatch for %s (expected %s, got %s)\n' "$archive" "$expected" "$actual" >&2
    exit 1
}

tar -xzf "${stage}/${archive}" -C "$stage"
extracted="${stage}/ai-personas-${platform}"

if [ "$os" = "Linux" ]; then
    install_dir="${XDG_DATA_HOME:-$HOME/.local/share}/ai-personas"
    bin_dir="$HOME/.local/bin"
    apps_dir="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
    icons_dir="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps"

    parent_dir=$(dirname "$install_dir")
    mkdir -p "$bin_dir" "$apps_dir" "$icons_dir" "$parent_dir"

    swap_parent=$(mktemp -d "${parent_dir}/.ai-personas-swap.XXXXXX")
    next_dir="${swap_parent}/next"
    prev_dir="${swap_parent}/prev"
    cp -RP "$extracted" "$next_dir"
    if [ -e "$install_dir" ]; then
        mv "$install_dir" "$prev_dir"
    fi
    if mv "$next_dir" "$install_dir"; then
        rm -rf "$swap_parent"
        swap_parent=""
    else
        if [ -e "$prev_dir" ] && [ ! -e "$install_dir" ]; then
            mv "$prev_dir" "$install_dir" || true
        fi
        exit 1
    fi

    for tool_bin in personas-desktop ai-personas personas personas-auth personas-provider; do
        if [ -x "$install_dir/bin/$tool_bin" ]; then
            ln -sf "$install_dir/bin/$tool_bin" "$bin_dir/$tool_bin"
        fi
    done

    exec_path=$(desktop_escape_exec "${install_dir}/bin/personas-desktop")
    desktop_tmp=$(mktemp "${apps_dir}/.org.ai-personas.desktop.XXXXXX")
    cat > "$desktop_tmp" <<DESKTOP
[Desktop Entry]
Version=1.0
Type=Application
Name=Persona Studio
Comment=Create personas, work together, and follow their results
Exec="${exec_path}" %F
Icon=org.ai-personas.desktop
Terminal=false
Categories=Office;Utility;
StartupWMClass=org.ai-personas.desktop
DESKTOP
    chmod 644 "$desktop_tmp"
    mv -f "$desktop_tmp" "$apps_dir/org.ai-personas.desktop.desktop"
    desktop_tmp=""

    icon_tmp=$(mktemp "${icons_dir}/.org.ai-personas.desktop.svg.XXXXXX")
    cp "$install_dir/share/icons/hicolor/scalable/apps/org.ai-personas.desktop.svg" "$icon_tmp"
    chmod 644 "$icon_tmp"
    mv -f "$icon_tmp" "$icons_dir/org.ai-personas.desktop.svg"
    icon_tmp=""

    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database -q "$apps_dir" || true
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -q -t -f "${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor" || true
    fi

    printf '\nInstalled Persona Studio to %s\n' "$install_dir"
    printf 'Open "Persona Studio" from your Applications menu, or run:\n  "%s/personas-desktop"\n' "$bin_dir"
else
    app_dest="/Applications/Personas.app"
    if [ ! -w "/Applications" ]; then
        app_dest="$HOME/Applications/Personas.app"
        mkdir -p "$HOME/Applications"
    fi
    app_parent=$(dirname "$app_dest")
    swap_parent=$(mktemp -d "${app_parent}/.Personas.app-swap.XXXXXX")
    next_app="${swap_parent}/Personas.app"
    prev_app="${swap_parent}/prev.app"
    cp -RP "$extracted/Personas.app" "$next_app"
    if [ -e "$app_dest" ]; then
        mv "$app_dest" "$prev_app"
    fi
    if mv "$next_app" "$app_dest"; then
        rm -rf "$swap_parent"
        swap_parent=""
    else
        if [ -e "$prev_app" ] && [ ! -e "$app_dest" ]; then
            mv "$prev_app" "$app_dest" || true
        fi
        exit 1
    fi
    printf '\nInstalled Persona Studio to %s\n' "$app_dest"
    printf 'Launch with: open "%s"\n' "$app_dest"
fi
