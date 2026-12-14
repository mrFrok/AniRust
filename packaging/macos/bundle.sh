#!/bin/sh
# Wraps the release build in AniRust.app with libmpv and everything it
# links copied inside, and puts it in a disk image under dist/.
#
#   packaging/macos/bundle.sh 1.1.1
#
# Needs `dylibbundler` (Homebrew) and the tools macOS ships: sips, iconutil,
# hdiutil, rsvg-convert from librsvg for the icon.
set -eu

version="$1"
root="$(cd "$(dirname "$0")/../.." && pwd)"
app="$root/dist/AniRust.app"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$app/Contents/Frameworks"
sh "$root/packaging/notices.sh" "$app/Contents/Resources/licenses"
cp "$root/LICENSE" "$app/Contents/Resources/licenses/LICENSE"
cp "$root/target/release/anirust" "$app/Contents/MacOS/"

# The icon: the SVG drawn at the sizes an .icns holds.
iconset="$root/dist/AniRust.iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
  rsvg-convert -w "$size" -h "$size" "$root/packaging/icons/anirust.svg" -o "$iconset/icon_${size}x${size}.png"
  rsvg-convert -w "$((size * 2))" -h "$((size * 2))" "$root/packaging/icons/anirust.svg" -o "$iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AniRust.icns"
rm -rf "$iconset"

# The bundled Homebrew libraries require macOS 15.
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>AniRust</string>
  <key>CFBundleDisplayName</key><string>AniRust</string>
  <key>CFBundleIdentifier</key><string>io.github.mrfrok.AniRust</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleExecutable</key><string>anirust</string>
  <key>CFBundleIconFile</key><string>AniRust</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSMinimumSystemVersion</key><string>15.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

# Frame generation's RIFE plugin and models, when the caller fetched them
# (packaging/fetch-rife.sh macos-arm64 DIR; RIFE_DIR=DIR). In Resources, where
# the player looks for them (../Resources/rife from the executable): folders
# beside the executable read as nested bundles to codesign, and the models'
# folders are not bundles. The plugin is code, so it is signed itself — on
# Apple silicon an unsigned library does not load.
if [ -n "${RIFE_DIR:-}" ]; then
  cp -R "$RIFE_DIR" "$app/Contents/Resources/rife"
  codesign --force --sign - "$app/Contents/Resources/rife/librife.dylib"
fi

# libmpv and its dependencies, rewritten to load from inside the bundle.
dylibbundler -od -b -x "$app/Contents/MacOS/anirust" \
  -d "$app/Contents/Frameworks" -p @executable_path/../Frameworks/

# dylibbundler can rewrite several different rpaths to the same directory.
# macOS rejects duplicate LC_RPATH commands, so leave one copy of each path.
for binary in "$app/Contents/MacOS/anirust" "$app/Contents/Frameworks/"*.dylib; do
  [ -f "$binary" ] || continue
  load_commands=$(otool -l "$binary")
  printf '%s\n' "$load_commands" | awk '
    $1 == "cmd" { rpath = ($2 == "LC_RPATH") }
    rpath && $1 == "path" {
      sub(/^[[:space:]]*path /, "")
      sub(/ \(offset [0-9]+\)$/, "")
      if (seen[$0]++) print
    }
  ' | while IFS= read -r duplicate; do
    install_name_tool -delete_rpath "$duplicate" "$binary"
  done
  codesign --force --sign - "$binary"
done
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"
"$app/Contents/MacOS/anirust" --version

image="$root/dist/anirust-$version-macos-arm64.dmg"
hdiutil create -volname AniRust -srcfolder "$app" -ov -format UDZO "$image"
hdiutil verify "$image"
