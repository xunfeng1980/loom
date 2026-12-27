#!/usr/bin/env bash
# Package a previously built reader. No dependency on a Python or SQL frontend.
set -euo pipefail
if [[ $# != 1 && $# != 3 && $# != 4 ]]; then
    echo "Usage: $0 OUTPUT.app [SINTEF.loom.tar SOURCES.md [review-3.8.substrait]]" >&2
    exit 2
fi
app=$1
[[ "$app" == *.app && ! -e "$app" ]] || { echo "Choose a new .app path." >&2; exit 2; }
src=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$src/../../.." && pwd)
runtime="${CARGO_TARGET_DIR:-$root/target}/reader/loom-runtime"
[[ -x "$runtime" ]] || { echo "Build with scripts/build-reader-macos.sh first." >&2; exit 1; }
work=$(mktemp -d "$(dirname "$app")/.loom-build.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
contents="$work/Reader.app/Contents"
mkdir -p "$contents"/{MacOS,Resources,Helpers}
cp "$src/Info.plist" "$contents/Info.plist"
install -m 755 "$runtime" "$contents/Helpers/loom-runtime"
xcrun swiftc -O -parse-as-library -swift-version 5 -target "$(uname -m)-apple-macos13.0" \
    "$src/Reader.swift" "$src/Runtime.swift" -o "$contents/MacOS/LoomReader"
if command -v rsvg-convert >/dev/null; then
    icons="$work/Loom.iconset"
    mkdir "$icons"
    for n in 16 32 128 256 512; do
        for scale in 1 2; do
            suffix=''
            if [[ $scale = 2 ]]; then suffix='@2x'; fi
            rsvg-convert -w "$((n * scale))" "$root/assets/loom-logo-minimal.svg" \
                -o "$icons/icon_${n}x${n}$suffix.png"
        done
    done
    iconutil --convert icns "$icons" -o "$contents/Resources/Loom.icns"
fi
if [[ $# -ge 3 ]]; then
    "$runtime" read "$2" > /dev/null
    cp "$2" "$contents/Resources/sintef.loom.tar"
    cp "$3" "$contents/Resources/SOURCES.md"
fi
if [[ $# = 4 ]]; then
    "$runtime" export "$4" --data-from "$2" -o "$work/check"
    cp "$4" "$contents/Resources/review-3.8.substrait"
fi
codesign --force --sign - "$contents/Helpers/loom-runtime"
codesign --force --sign - "$work/Reader.app"
codesign --verify --deep --strict "$work/Reader.app"
mv "$work/Reader.app" "$app"
