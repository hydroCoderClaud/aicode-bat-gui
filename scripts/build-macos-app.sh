#!/bin/bash
# 构建 macOS release，打包成 .app（含图标、ad-hoc 签名），默认安装到 /Applications。
#
#   ./scripts/build-macos-app.sh              # 构建并装到 /Applications
#   ./scripts/build-macos-app.sh --no-install # 只产出到 dist/
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"

APP_NAME="zysAITools"
BUNDLE_ID="com.hydrocoderclaud.zysaitools"
BINARY_NAME="aicode-bat-gui"
VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"(.*)".*/\1/')"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

cargo build --release

# 生成 .icns（复用仓库内的图标渲染器）
python3 tools/gen_icon.py "$WORK/AppIcon.iconset" iconset
iconutil -c icns "$WORK/AppIcon.iconset" -o "$WORK/AppIcon.icns"

APP_DIR="$ROOT_DIR/dist/$APP_NAME.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "target/release/$BINARY_NAME" "$APP_DIR/Contents/MacOS/$BINARY_NAME"
chmod 755 "$APP_DIR/Contents/MacOS/$BINARY_NAME"
cp "$WORK/AppIcon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"

cat > "$APP_DIR/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>$APP_NAME</string>
    <key>CFBundleDisplayName</key><string>$APP_NAME</string>
    <key>CFBundleExecutable</key><string>$BINARY_NAME</string>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>12.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSPrincipalClass</key><string>NSApplication</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

codesign --force --sign - "$APP_DIR" >/dev/null 2>&1 || true

if [ "${1:-}" = "--no-install" ]; then
    echo "已生成：$APP_DIR"
    exit 0
fi

rm -rf "/Applications/$APP_NAME.app"
cp -R "$APP_DIR" /Applications/
touch "/Applications/$APP_NAME.app"
echo "已安装：/Applications/$APP_NAME.app"
