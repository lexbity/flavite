#!/usr/bin/env bash
# Assemble and build the Flavite x86_64 AppImage from a GoReleaser tarball.
#
# Usage: scripts/package-appimage.sh <release-tarball> <output-dir>
#
#   <release-tarball>  a goreleaser-produced tarball, flavite_<ver>_linux_amd64.tar.gz
#                      (as built by `just release-snapshot` / `just release`)
#   <output-dir>       where flavite_<ver>_linux_amd64.AppImage is written (dist/)
#
# The pipeline is self-provisioning: appimagetool is downloaded from a pinned
# release with sha256 verification (same convention as goreleaser/zig in
# release.yml) and cached under target/appimage/tools/, then run with
# --appimage-extract-and-run so neither FUSE2 nor a system appimagetool is
# required to BUILD. Launching the produced AppImage normally does need
# fuse2 (or use --appimage-extract-and-run).
#
# Layout produced (AppDir):
#   AppRun                                    — dispatches the three binaries
#   flavite.desktop                            — root desktop entry (AppImage convention)
#   .DirIcon -> usr/share/icons/.../flavite.png
#   usr/bin/{flavite,flavite-cli,flavite-text-search-worker}
#   usr/lib/                                   — dlopen'd runtime libs (see BUNDLE_SONAMES)
#   usr/share/applications/flavite.desktop, usr/share/icons/hicolor/…, usr/share/doc/flavite/
#
# All three binaries MUST stay in the same directory: the regex search worker
# is resolved as a sibling of the running executable
# (crates/flavite-vault/src/text_worker.rs), never via PATH — usr/bin/ keeps
# that invariant inside the image.
#
# x86_64 only (goreleaser's `amd64` archives): AppImageKit publishes no
# aarch64 appimagetool. Aarch64 AppImage packaging is future work
# (docs/RELEASING.md).
set -euo pipefail
cd "$(dirname "$0")/.."
repo_root="$PWD"

for tool in curl sha256sum tar desktop-file-validate readlink ldconfig; do
    command -v "$tool" >/dev/null || { echo "missing required tool: $tool" >&2; exit 2; }
done

if [ "$#" -ne 2 ]; then
    echo "usage: scripts/package-appimage.sh <release-tarball> <output-dir>" >&2
    exit 2
fi

tarball="$1"
out_dir="$2"

# --- Pinned appimagetool ----------------------------------------------------
# AppImageKit ships only a rolling "continuous" build (no stable release since
# 2021), so the pin is the content hash of that asset at adoption time
# (2026-11-25). Bumping means: download the new asset, verify it, replace this
# sha256, and rerun the local validation in docs/RELEASING.md.
APPIMAGETOOL_VERSION="continuous"
APPIMAGETOOL_SHA256="b90f4a8b18967545fda78a445b27680a1642f1ef9488ced28b65398f2be7add2"
APPIMAGETOOL_URL="https://github.com/AppImage/AppImageKit/releases/download/${APPIMAGETOOL_VERSION}/appimagetool-x86_64.AppImage"

tools_dir="$repo_root/target/appimage/tools"
tool="$tools_dir/appimagetool-x86_64.AppImage"
mkdir -p "$tools_dir"
actual_sha256="$(sha256sum "$tool" 2>/dev/null | awk '{print $1}' || true)"
if [ "$actual_sha256" != "$APPIMAGETOOL_SHA256" ]; then
    if [ -n "$actual_sha256" ]; then
        echo "cached appimagetool hash mismatch ($actual_sha256) — re-downloading" >&2
    fi
    curl -sSfL -o "$tool" "$APPIMAGETOOL_URL"
    actual_sha256="$(sha256sum "$tool" | awk '{print $1}')"
    if [ "$actual_sha256" != "$APPIMAGETOOL_SHA256" ]; then
        echo "appimagetool download checksum mismatch: got $actual_sha256" >&2
        exit 1
    fi
fi
chmod 755 "$tool"

# --- Tarball ---------------------------------------------------------------
if [ ! -f "$tarball" ]; then
    echo "release tarball not found: $tarball" >&2
    exit 2
fi
tarball_name="$(basename "$tarball")"
case "$tarball_name" in
    # goreleaser's rust builder names archives with GOARCH arches (amd64/arm64).
    flavite_*_linux_amd64.tar.gz) ;;
    *)
        echo "unexpected tarball name: $tarball_name (want flavite_<ver>_linux_amd64.tar.gz)" >&2
        exit 2
        ;;
esac
appimage_name="${tarball_name%.tar.gz}.AppImage"

work_dir="$repo_root/target/appimage/build"
rm -rf "$work_dir"
mkdir -p "$work_dir/extract" "$work_dir/AppDir/usr/bin" "$work_dir/AppDir/usr/lib" "$out_dir"

# --- Binaries from the release tarball --------------------------------------
tar -xzf "$tarball" -C "$work_dir/extract"
for binary in flavite flavite-cli flavite-text-search-worker; do
    if [ ! -f "$work_dir/extract/$binary" ]; then
        echo "tarball is missing the $binary binary" >&2
        exit 2
    fi
    cp "$work_dir/extract/$binary" "$work_dir/AppDir/usr/bin/$binary"
    chmod 755 "$work_dir/AppDir/usr/bin/$binary"
done
mkdir -p "$work_dir/AppDir/usr/share/doc/flavite"
# README.md and LICENSE are included in goreleaser archives by default
# (.goreleaser.yaml archives comment); require them like the binaries.
for doc in README.md LICENSE; do
    if [ ! -f "$work_dir/extract/$doc" ]; then
        echo "tarball is missing the $doc document" >&2
        exit 2
    fi
    cp "$work_dir/extract/$doc" "$work_dir/AppDir/usr/share/doc/flavite/$doc"
done

# --- Desktop entry + icons ---------------------------------------------------
desktop="packaging/deb/flavite.desktop"
icon_png="packaging/icons/flavite.png"
icon_svg="packaging/icons/flavite.svg"
desktop-file-validate "$desktop"
cp "$desktop" "$work_dir/AppDir/flavite.desktop"
# appimagetool resolves the desktop file's Icon=flavite against the AppDir
# root, so the png lives there; .DirIcon points at it (AppImage convention).
cp "$icon_png" "$work_dir/AppDir/flavite.png"
ln -s flavite.png "$work_dir/AppDir/.DirIcon"
icons_dir="$work_dir/AppDir/usr/share/icons/hicolor"
mkdir -p "$icons_dir/256x256/apps" "$icons_dir/scalable/apps" "$work_dir/AppDir/usr/share/applications"
cp "$icon_png" "$icons_dir/256x256/apps/flavite.png"
cp "$icon_svg" "$icons_dir/scalable/apps/flavite.svg"
cp "$desktop" "$work_dir/AppDir/usr/share/applications/flavite.desktop"

# --- dlopen'd runtime libraries ----------------------------------------------
# The binaries link no system libraries at build time (zig cc / static
# sqlite); wayland and xkbcommon are dlopen'd by winit at runtime
# (wayland-dlopen / xkbcommon-dl), so linuxdeploy-style dependency scanning
# would miss them — they are copied explicitly. Vulkan, EGL/GL and the X11
# stack stay host-provided on purpose: bundling a GL/Vulkan loader without
# its ICDs/vendor stack is broken anyway, and the app degrades to the canvas
# renderer (FLAVITE_GRAPH_BACKEND=canvas semantics) when they are absent.
BUNDLE_SONAMES=(
    libwayland-client.so.0
    libwayland-cursor.so.0
    libwayland-egl.so.1
    libxkbcommon.so.0
    libxkbcommon-x11.so.0
)
for soname in "${BUNDLE_SONAMES[@]}"; do
    # Consume ldconfig's full output (no early exit — pipefail would turn a
    # SIGPIPE'd ldconfig into a spurious failure even with a match found).
    lib_path="$(ldconfig -p | awk -v s="$soname" '$1 == s && $2 ~ /x86-64/ { if (!found) { p = $NF; found = 1 } } END { if (found) print p }')"
    if [ -z "$lib_path" ]; then
        # Tuple-less ldconfig output (some non-multiarch glibc hosts).
        lib_path="$(ldconfig -p | awk -v s="$soname" '$1 == s { p = $NF } END { if (p) print p }')"
    fi
    if [ -z "$lib_path" ]; then
        echo "cannot bundle $soname: not found by ldconfig — install the matching runtime library" >&2
        exit 2
    fi
    cp -L "$lib_path" "$work_dir/AppDir/usr/lib/$soname"
done

# --- AppRun -----------------------------------------------------------------
# Dispatches the bundled binaries so the CLI is reachable without extracting:
#   ./flavite_<ver>_linux_amd64.AppImage --appimage-extract-and-run \
#       flavite-cli doctor --path /some/vault
# Any other invocation (including the desktop entry's Exec=flavite) launches
# the desktop app.
cat > "$work_dir/AppDir/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
case "$1" in
    flavite-cli|flavite-text-search-worker)
        app="$1"
        shift
        exec "$HERE/usr/bin/$app" "$@"
        ;;
esac
exec "$HERE/usr/bin/flavite" "$@"
EOF
chmod 755 "$work_dir/AppDir/AppRun"

# --- Build the image ---------------------------------------------------------
# --appimage-extract-and-run drops squashfs-root/ into the CURRENT directory,
# so run from the scratch build dir, never the repo root.
(
    cd "$work_dir"
    "$tool" --appimage-extract-and-run \
        "$work_dir/AppDir" "$repo_root/$out_dir/$appimage_name"
)

# --- Smoke validation ---------------------------------------------------------
# Run the CLI from inside the produced image (extraction + AppRun dispatch +
# sibling-worker layout), then a real vault round trip on an adopted vault.
smoke_dir="$repo_root/target/appimage/smoke"
rm -rf "$smoke_dir"
mkdir -p "$smoke_dir/vault"
appimage_path="$repo_root/$out_dir/$appimage_name"
(
    cd "$smoke_dir"
    "$appimage_path" --appimage-extract-and-run flavite-cli --version
    "$appimage_path" --appimage-extract-and-run flavite-cli init --path "$smoke_dir/vault"
    "$appimage_path" --appimage-extract-and-run flavite-cli doctor --path "$smoke_dir/vault"
)
rm -rf "$smoke_dir"

echo "appimage built: $out_dir/$appimage_name"
sha256sum "$out_dir/$appimage_name"
