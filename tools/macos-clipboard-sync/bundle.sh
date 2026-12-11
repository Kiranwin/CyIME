#!/bin/bash
# 把 cargo 产物打成可双击的 .app。需要在 macOS 上运行（要 Xcode 命令行工具的 codesign/lipo）。
#
# 用法：./bundle.sh            # 只编当前架构
#       ./bundle.sh universal  # 同时编 arm64 + x86_64 并合并
set -euo pipefail
cd "$(dirname "$0")"

APP_NAME="Clipboard Sync for macOS"
BUNDLE_ID="io.github.kiranwin.clipboard-sync"
VERSION=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' Cargo.toml)

build() {
    local target="$1"
    cargo build --locked --release --target "$target"
    echo "target/$target/release/cyime-clipboard-sync"
}

case "${1:-native}" in
    universal)
        ARM=$(build aarch64-apple-darwin)
        X86=$(build x86_64-apple-darwin)
        BIN="target/cyime-clipboard-sync-universal"
        lipo -create -output "$BIN" "$ARM" "$X86"
        ;;
    *)
        BIN=$(build "$(rustc -vV | awk '/host:/ {print $2}')")
        ;;
esac

APP="dist/$APP_NAME.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/cyime-clipboard-sync"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>$APP_NAME</string>
    <key>CFBundleDisplayName</key><string>$APP_NAME</string>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleExecutable</key><string>cyime-clipboard-sync</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <!-- 只在菜单栏出现，不占 Dock。 -->
    <key>LSUIElement</key><true/>
    <key>NSLocalNetworkUsageDescription</key><string>在局域网发现 CyIME 设备并同步剪贴板。</string>
    <key>NSBonjourServices</key><array><string>_cyime-clip._tcp</string></array>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSHumanReadableCopyright</key><string>GPL-3.0-or-later</string>
</dict>
</plist>
PLIST

# 临时签名（ad-hoc）。没有它，从别的机器拷来的二进制会被 Gatekeeper 直接拦掉。
codesign --force --sign - "$APP"

echo "已生成：$APP"
echo "首次运行若被拦：系统设置 › 隐私与安全性 › 仍要打开。"
