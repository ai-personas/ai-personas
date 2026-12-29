#!/bin/sh
# Package a completed native build. No downloads, signing, or publishing.
set -eu
case "$0" in
    */*) script_dir=$(CDPATH= cd -P -- "${0%/*}" && pwd -P) ;;
    *)   script_dir=$(pwd -P) ;;
esac
checkout=$(CDPATH= cd -P -- "$script_dir/.." && pwd -P)
build=${1:-"$checkout/target/release"}
output=${2:-"$checkout/target/desktop-bundle"}
version_arg=${3-}
platform=$(uname -s)
case "$platform" in Linux|Darwin) ;; *) printf '%s\n' 'Desktop bundles support Linux and macOS.' >&2; exit 1 ;; esac
for name in personas-desktop ai-personas personas-auth personas-provider; do
    [ -f "$build/$name" ] && [ -x "$build/$name" ] || { printf 'Missing executable: %s\nBuild with cargo build --locked --release --features desktop --bins first.\n' "$build/$name" >&2; exit 1; }
done
if [ -d "$build/document-printer" ] && [ ! -x "$build/document-printer/bin/python3" ]; then
    printf 'Document printer is incomplete: %s\n' "$build/document-printer" >&2
    exit 1
fi
# Refuse to overwrite a bundle that may be in use.
[ ! -e "$output" ] || { printf 'Destination already exists: %s\nChoose a new output folder.\n' "$output" >&2; exit 1; }
mkdir -p "$output"
output=$(CDPATH= cd -P -- "$output" && pwd -P)
if [ "$platform" = Darwin ]; then
    app="$output/Personas.app/Contents"
    mkdir -p "$app/MacOS" "$app/Resources/licenses/fonts"
    version=$version_arg
    if [ -z "$version" ]; then
        version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$checkout/Cargo.toml" | head -n 1)
        [ -n "$version" ] || version="0.4.0"
    fi
    escaped_version=$(printf '%s' "$version" | sed -e 's/[\\&|]/\\&/g')
    sed \
        -e "s|\(<key>CFBundleShortVersionString</key>[[:space:]]*<string>\)[^<]*\(</string>\)|\1$escaped_version\2|" \
        -e "s|\(<key>CFBundleVersion</key>[[:space:]]*<string>\)[^<]*\(</string>\)|\1$escaped_version\2|" \
        "$checkout/packaging/macos/Info.plist" > "$app/Info.plist"
    cp "$checkout/packaging/personas.svg" "$app/Resources/personas.svg"
    cp "$checkout/LICENSE" "$app/Resources/LICENSE"
    cp "$checkout/NOTICE" "$app/Resources/NOTICE"
    cp \
        "$checkout/src/desktop/fonts/InstrumentSerif-OFL.txt" \
        "$checkout/src/desktop/fonts/Inter-OFL.txt" \
        "$checkout/src/desktop/fonts/JetBrainsMono-OFL.txt" \
        "$checkout/src/desktop/fonts/DejaVu-LICENSE.txt" \
        "$checkout/src/desktop/fonts/README.txt" \
        "$app/Resources/licenses/fonts/"
    binaries="$app/MacOS"
else
    mkdir -p "$output/bin" "$output/share/applications" "$output/share/icons/hicolor/scalable/apps"
    binaries="$output/bin"
    cp "$checkout/packaging/linux/org.ai-personas.desktop.desktop" "$output/share/applications/"
    cp "$checkout/packaging/personas.svg" "$output/share/icons/hicolor/scalable/apps/org.ai-personas.desktop.svg"
fi
for name in personas-desktop ai-personas personas-auth personas-provider; do
    cp "$build/$name" "$binaries/$name"
    chmod 755 "$binaries/$name"
done
if [ -d "$build/document-printer" ]; then
    mkdir "$binaries/document-printer"
    cp -RP "$build/document-printer/." "$binaries/document-printer/"
fi
# Include the optional terminal interface and the Browser ACP bridge + Chrome MV3 extension.
cp "$checkout/personas" "$binaries/personas"
chmod 755 "$binaries/personas"
mkdir -p "$binaries/scripts" "$binaries/extensions/gemini-acp-bridge"
cp "$checkout/scripts/personas_studio.py" "$binaries/scripts/"
[ -f "$checkout/scripts/browser_acp_bridge.py" ] || { printf 'Missing Browser ACP bridge script: %s\n' "$checkout/scripts/browser_acp_bridge.py" >&2; exit 1; }
cp "$checkout/scripts/browser_acp_bridge.py" "$binaries/scripts/browser_acp_bridge.py"
chmod 755 "$binaries/scripts/browser_acp_bridge.py"
[ -f "$checkout/extensions/gemini-acp-bridge/manifest.json" ] || { printf 'Missing Chrome extension manifest: %s\n' "$checkout/extensions/gemini-acp-bridge/manifest.json" >&2; exit 1; }
for ext_item in "$checkout/extensions/gemini-acp-bridge"/*; do
    [ -e "$ext_item" ] || continue
    ext_base=$(basename "$ext_item")
    case "$ext_base" in
        bridge.test.mjs|*.test.mjs|*.test.js|node_modules|.DS_Store) continue ;;
    esac
    cp -RP "$ext_item" "$binaries/extensions/gemini-acp-bridge/$ext_base"
done
cp "$checkout/LICENSE" "$output/LICENSE"
cp "$checkout/NOTICE" "$output/NOTICE"
mkdir -p "$output/licenses/fonts"
cp "$checkout/src/desktop/fonts/InstrumentSerif-OFL.txt" "$checkout/src/desktop/fonts/Inter-OFL.txt" "$checkout/src/desktop/fonts/JetBrainsMono-OFL.txt" "$checkout/src/desktop/fonts/DejaVu-LICENSE.txt" "$checkout/src/desktop/fonts/README.txt" "$output/licenses/fonts/"
cat > "$output/README.md" <<'GUIDE'
# Persona Studio

On Linux, open `Personas`. On macOS, open `Personas.app`. The native interface includes the runtime and provider helpers.

Choose **New workspace** to enter starting profiles and connect a reasoning provider, or **Open folder** for an existing workspace. Persona Studio opens directly into a unified **Stage** with zero left navigation rail and no multi-page switching:

- **Top bar (42px)**: Workspace switcher, optional work scope filter, live **Ensemble Pulse** status pill with a single smart transport control (**Run** / **Pause** / **Wake / Resume**), **⌘K** / **Ctrl+K** **Command & Jump Palette**, **+ Brief**, and the **Graphite** / **Paper** appearance toggle.
- **Three connected Stage lanes**: **Personas · Doing Now** ──▶ **Work & Outcomes** ──▶ **Deliverables**, linked by live flow strands and left-gutter peer collaboration arcs. Hovering or clicking any persona, work, outcome, or delivery highlights its connected subgraph across all three lanes (**Esc** clears focus).
- **Contextual right Focus drawer**: Follows the focused persona, work, outcome, delivery, event, or request — or shows the **Ensemble Pulse** overview when nothing is focused. Send messages directly to a persona or work room, inspect a persona's inline **Living mind** character summary, open delivery artifacts or **Accept** / **Return…** editions inline, and reply directly to human requests without leaving the Stage.
- **Inline Needs-you strip**: Appears directly above the timeline only when human-blocking items exist (open requests, paused controls, or complete deliveries awaiting sign-off), staying hidden while the ensemble runs cleanly.
- **Collapsible Activity timeline & scrubber**: Unified bottom event stream with a persona-colored density scrubber and event/focus filters (**All**, **Dialogue**, **Deliveries**, **Tools**, **Outcomes**, **Only focus**, and **Bookkeeping**).
- **Command & search**: Press **⌘K** / **Ctrl+K** for the **Command & Jump Palette** to jump to any persona, work, outcome, delivery, urgent need, or workspace command; press **⌘F** / **Ctrl+F** (**Find…**) to search across people, activities, task roles, requests, deliveries, numbered events (`#number`), and exact file revisions.
- **Floating deep-tool sheets**: Specialist tools — **Activity board**, **Delivery desk**, **Persona profile**, **Agreement book**, **Files**, **Character Lab** (plus **Character Atlas**, **Responsibilities**, **Usage**, and **Request**) — open in a floating sheet over the Stage from the Focus drawer or **⌘K** / **Ctrl+K** and return to the exact same Stage and Focus when closed.

Use **+ Brief** in the top bar (or **⌘K** / **Ctrl+K** → **New brief…** or **New conversation…**) to invite personas to a task or voluntary conversation. **Invite & run workspace** starts listening across activities; **Run** in the top bar starts or continues listening across the workspace. Each persona chooses whether and how to participate. **Character Lab** shows how each persona's numerical model develops. **Files** (**⌘K** / **Ctrl+K** → **Files & artifacts**) searches retained versions and exports exact deliveries. **Usage** shows provider receipts, context use, and workspace storage.

In **Personas · Doing Now**, each card follows a persona's live work, active tool, wait reason, and incoming **Draft reply** as words arrive. Click a persona or work to message them straight from the right **Focus drawer** composer while watching everyone work, or click **↗** beside the composer to attach files in the **Activity board** floating sheet. The latest draft lines stay in view until you scroll back or select a passage, and the composer stays available.

When a persona needs a human, click an item in the inline **Needs-you strip** to reply directly in the Focus drawer, or choose **Full request options ↗** to open the **Request** floating sheet (**Field desk**). There, **Save handoff…** gives you a printable request and its attached files, and if the requester has issued a **Field packet**, **Save field packet…** exports its current instructions and files. The person on site can fill out the offline field report in `Request.html`; back in the original request, use **Import field report…**, attach the named evidence files, and review the report before sending it to the persona. In **Request → Correspondence**, open a returned file, its receipt, or the requester's reply to a human report. The request header shows the requester's portrait and whether they chose to wait for an update; expand their continuation to read their reason.

Click a persona on the Stage and open **Profile ↗** (**Persona profile** floating sheet) to inspect **Current work**, **Authored files**, and **Correspondence**. In **Correspondence**, select a contact to follow the exchanges behind that connection and open an agreement they encountered. In **Authored files**, inspect current and earlier work by that person; in **File history**, compare revisions or open **Deliveries using this revision** to follow a file into the packages that used it. Focus a work in **Work & Outcomes** and open **Agreements ↗** (**Agreement book** floating sheet) to read and respond to the exact terms of a proposal.

Open **Character Lab ↗** from a focused persona's Focus drawer to inspect **Development**, following a persona's account of a character change through the later decision, the reader's report, and the persona's own judgment. Open **Character Atlas** (**⌘K** / **Ctrl+K** → **Character Atlas**, or from **Character Lab**) to compare each persona's first and later models on one shared situation, or choose **Inspect decisions → Use situation in Atlas** to use an actual input instead. The source generation and other local comparisons stay distinct, and neither view starts work.

In the bottom **Activity timeline & scrubber** or **Activity board → Live stream**, expand a message and choose **As sent** to inspect or copy its exact text. A late human message can be read even after that activity has stopped: **Delivery status → Read in another activity** identifies the later decision separately from delivery in the original activity. In **Delivery status**, a file's **Local command inputs → Inspect run** shows the exact attachment staged for the recipient's command, and **Receiving decision** opens the choice that received its standard output when verified.

In **Activity board → Live stream → Ensemble & tools**, **Last tool result** opens what a persona's most recent tool actually returned, and **Event #** takes you to the action in the timeline. Open **Activity board → Brief & files → Activity thread → Brief receipts** to follow a brief between personas, select **Requesting choice** or **Receiving choice** to open the decision journal at that moment, and follow replies and returned editions under **Correspondence**.

Click an issued delivery in **Deliverables** to review its files, declared scope, check status, and inline **Accept** / **Return…** actions in the Focus drawer, or choose **Delivery desk & previews ↗** to open the split-pane **Delivery desk** floating sheet for drawings, file revisions, and remaining checks. **File origins…** traces exact files back to the activities that produced them, and **File origins… → Issuing decision** opens the actual handoff choice — choose **Character at this decision… → Compare another package… → Previous active epoch** to see whether an edit changed values on that choice. **Save handoff…** places the printable `Delivery.html` alongside `Files.zip`, **Send feedback…** addresses a message or attachment to the issuer with that edition, **Check receipt** shows what reached the persona, and **New brief from edition…** invites someone to revise or check that exact delivery (with the new activity's **Intake record** linking back to its starting edition).

In **Delivery desk**, **Receiving checks** shows which persona exercised the issued files in a fresh folder, their purpose, and the observed exit status; **Inspect run** opens the inputs and diagnostics, and **Earlier receiving runs** opens observations and original issues from before the handoff when someone hands on the same files. To send one volunteer their own instructions and files, select their dispatch slip and choose **Save recipient packet…**, unpack the packet, and open `Dispatch.html` (original files live in `Files/`).

If a delivery is a single archive, **Save original ZIP…** in the heading saves the exact issued bytes. In a larger delivery, select an archive in **File preview**, inspect its members, and choose **Save this ZIP unchanged…** — or select a single form or drawing and choose **Save this file…**. **Command receipt** or **Tool receipt** on an action in the timeline opens the persona's execution receipt.

**Delivery desk** and the retained **File viewer** also include specialized local inspection views: select a row number or **Record** in a CSV or workbook table to read and copy fields without horizontal scrolling; select an STL in **File preview → Inside this archive** and choose **Measure mesh…** to inspect its envelope and measure a line through the original file; use **Centerlines** and **Copy dimensions** on straight-line SVGs to inspect cut paths without altering the file; select a Tajima DST member to inspect the needle path with **Show travel** and **Copy measurements**; and choose **Print preview** on a saved HTML document to inspect its paginated print layout and save that PDF. Studio and the personas use local WeasyPrint for layout and the Poppler programs `pdfinfo` and `pdftoppm` on PATH to display individual PDF pages; a PDF attachment keeps its original bytes and its page receipts.

**Browser ACP & CLI helpers**: This bundle also includes the Chrome MV3 Gemini Browser ACP extension (`extensions/gemini-acp-bridge/`, loadable via `chrome://extensions` → **Load unpacked**), the CDP fallback script (`scripts/browser_acp_bridge.py`), and the headless CLI (`personas --neural --help` / `ai-personas --help`).

- [AI Personas](https://github.com/ai-personas/ai-personas)
- [AI Personas Design](https://github.com/ai-personas/ai-personas-design)
GUIDE
if [ "$platform" = Linux ]; then
    cat > "$output/Personas" <<'LAUNCHER'
#!/bin/sh
set -eu
resolve_self_dir() {
    target=$1
    case "$target" in
        */*) ;;
        *) target=$(command -v -- "$target" 2>/dev/null) || return 1 ;;
    esac
    case "$target" in
        /*) ;;
        *) target=./$target ;;
    esac
    hops=0
    while [ -L "$target" ]; do
        hops=$((hops + 1))
        [ "$hops" -le 40 ] || return 1
        dir=${target%/*}
        [ -n "$dir" ] || dir=/
        dir=$(CDPATH= cd -P -- "$dir" && pwd -P) || return 1
        link=$(readlink "$target") || return 1
        case "$link" in
            /*) target=$link ;;
            *)
                case "$dir" in
                    /) target=/$link ;;
                    *) target=$dir/$link ;;
                esac
                ;;
        esac
    done
    dir=${target%/*}
    [ -n "$dir" ] || dir=/
    CDPATH= cd -P -- "$dir" && pwd -P
}
here=$(resolve_self_dir "$0") || { printf '%s\n' 'Cannot locate Personas bundle directory.' >&2; exit 1; }
exec "$here/bin/personas-desktop" "$@"
LAUNCHER
    chmod 755 "$output/Personas"
fi
printf 'Desktop bundle: %s\n' "$output"
