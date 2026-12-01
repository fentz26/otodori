#!/usr/bin/env bash
# Packages a release build into dist/.
#   scripts/package.sh <rust target> <updater asset name>
# dist/<asset> is the raw executable the in-app updater downloads; the archive is for people.
set -euo pipefail

TARGET="$1"
ASSET="$2"
VERSION="$(grep -m1 '^version' Cargo.toml | cut -d '"' -f2)"
BIN_DIR="${CARGO_TARGET_DIR:-target}/$TARGET/release"
mkdir -p dist

case "$TARGET" in
  *apple-darwin)
    ARCH="$( [[ "$TARGET" == aarch64* ]] && echo arm64 || echo x64 )"
    cp "$BIN_DIR/otodori" "dist/$ASSET"

    APP="dist/Otodori.app"
    rm -rf "$APP"
    mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
    cp "$BIN_DIR/otodori" "$APP/Contents/MacOS/otodori"

    ICONSET="$(mktemp -d)/Otodori.iconset"
    mkdir -p "$ICONSET"
    for s in 16 32 128 256 512; do
      sips -z $s $s assets/icon-1024.png --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
      sips -z $((s * 2)) $((s * 2)) assets/icon-1024.png --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
    done
    iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Otodori.icns"

    cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Otodori</string>
  <key>CFBundleDisplayName</key><string>Otodori</string>
  <key>CFBundleIdentifier</key><string>io.github.fentz26.otodori</string>
  <key>CFBundleExecutable</key><string>otodori</string>
  <key>CFBundleIconFile</key><string>Otodori</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.music</string>
</dict>
</plist>
PLIST
    codesign --force --deep --sign - "$APP" 2>/dev/null || true
    (cd dist && ditto -c -k --norsrc --noextattr --noqtn --keepParent Otodori.app "Otodori-$VERSION-macos-$ARCH.zip")
    rm -rf "$APP"
    ;;
  *linux*)
    cp "$BIN_DIR/otodori" "dist/$ASSET"
    STAGE="$(mktemp -d)/otodori-$VERSION"
    mkdir -p "$STAGE"
    cp "$BIN_DIR/otodori" assets/icon.png LICENSE README.md "$STAGE/"
    cat > "$STAGE/otodori.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Otodori
Comment=Song checker: BPM, key and quality
Exec=otodori %F
Icon=otodori
Categories=AudioVideo;Audio;
DESKTOP
    tar -C "$(dirname "$STAGE")" -czf "dist/otodori-$VERSION-linux-x64.tar.gz" "otodori-$VERSION"
    ;;
  *windows*)
    cp "$BIN_DIR/otodori.exe" "dist/$ASSET"
    STAGE="$(mktemp -d)/otodori-$VERSION"
    mkdir -p "$STAGE"
    cp "$BIN_DIR/otodori.exe" LICENSE README.md "$STAGE/"
    (cd "$(dirname "$STAGE")" && 7z a -tzip "$OLDPWD/dist/otodori-$VERSION-windows-x64.zip" "otodori-$VERSION" >/dev/null)
    ;;
esac
ls -la dist
