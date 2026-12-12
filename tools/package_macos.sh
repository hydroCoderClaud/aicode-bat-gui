#!/bin/bash
# 构建 macOS release 并安装成 /Applications 下的 .app（ad-hoc 签名，本机自用）。
#
#   ./tools/package_macos.sh            # 默认装到 /Applications
#   ./tools/package_macos.sh --no-install
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

APP_NAME="Codex 启动管理器"
BUNDLE_ID="com.hydrocoderclaud.aicode-bat-gui"
BIN="aicode-bat-gui"
VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"(.*)".*/\1/')"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "==> cargo build --release"
cargo build --release

echo "==> 生成图标"
python3 tools/gen_icon.py "$WORK/AppIcon.iconset" iconset
sips -z 512 512  "$WORK/AppIcon.iconset/icon_256x256@2x.png" --out "$WORK/AppIcon.iconset/icon_512x512.png" >/dev/null
sips -z 1024 1024 "$WORK/AppIcon.iconset/icon_256x256@2x.png" --out "$WORK/AppIcon.iconset/icon_512x512@2x.png" >/dev/null
iconutil -c icns "$WORK/AppIcon.iconset" -o "$WORK/AppIcon.icns"

echo "==> 组装 .app"
BUNDLE="$WORK/$APP_NAME.app"
mkdir -p "$BUNDLE/Contents/MacOS" "$BUNDLE/Contents/Resources"
cp "target/release/$BIN" "$BUNDLE/Contents/MacOS/$BIN"
cp "$WORK/AppIcon.icns" "$BUNDLE/Contents/Resources/AppIcon.icns"
cat > "$BUNDLE/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>$APP_NAME</string>
    <key>CFBundleDisplayName</key><string>$APP_NAME</string>
    <key>CFBundleExecutable</key><string>$BIN</string>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
codesign --force --sign - "$BUNDLE" >/dev/null 2>&1 || true

if [ "${1:-}" = "--no-install" ]; then
    echo "==> 已生成：$BUNDLE"
    cp -R "$BUNDLE" "$ROOT/target/$APP_NAME.app"
    echo "    保留在 $ROOT/target/$APP_NAME.app"
    exit 0
fi

echo "==> 安装到 /Applications"
rm -rf "/Applications/$APP_NAME.app"
cp -R "$BUNDLE" /Applications/
touch "/Applications/$APP_NAME.app"
echo "完成：/Applications/$APP_NAME.app"
