#!/usr/bin/env bash
# 打包可直接双击安装的 macOS RustFlows.app 与 .dmg 磁盘镜像（支持单架构与 arm64+x86_64 通用 Universal 合并）。
# 用法：
#   packaging/macos/package_dmg.sh <binary_path> <version_or_tag> <arch_suffix> <out_dir> [extra_arch_binary]
# 例如：
#   packaging/macos/package_dmg.sh target/release/rustflows v0.3.8 macos-x86_64 dist
#   packaging/macos/package_dmg.sh arm64/rustflows v0.3.8 macos dist x86_64/rustflows

set -euo pipefail

if [[ $# -lt 4 ]]; then
  echo "用法: $0 <binary_path> <version_or_tag> <arch_suffix> <out_dir> [extra_arch_binary]" >&2
  exit 1
fi

BIN_PATH="$1"
RAW_TAG="$2"
SUFFIX="$3"
OUT_DIR="$4"
EXTRA_BIN="${5:-}"

VERSION="${RAW_TAG#v}"
TAG="v${VERSION}"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ICON_PNG="${REPO_ROOT}/assets/icon.png"

if [[ ! -f "${BIN_PATH}" ]]; then
  echo "找不到可执行文件: ${BIN_PATH}" >&2
  exit 1
fi
if [[ ! -f "${ICON_PNG}" ]]; then
  echo "找不到图标文件: ${ICON_PNG}" >&2
  exit 1
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/rustflows-dmg.XXXXXX")"
trap 'rm -rf "${WORK_DIR}"' EXIT

APP_BUNDLE="${WORK_DIR}/stage/RustFlows.app"
mkdir -p "${APP_BUNDLE}/Contents/MacOS" "${APP_BUNDLE}/Contents/Resources" "${OUT_DIR}"

if [[ -n "${EXTRA_BIN}" ]]; then
  if [[ ! -f "${EXTRA_BIN}" ]]; then
    echo "找不到附加架构可执行文件: ${EXTRA_BIN}" >&2
    exit 1
  fi
  lipo -create "${BIN_PATH}" "${EXTRA_BIN}" -output "${APP_BUNDLE}/Contents/MacOS/rustflows"
  lipo -info "${APP_BUNDLE}/Contents/MacOS/rustflows"
else
  cp "${BIN_PATH}" "${APP_BUNDLE}/Contents/MacOS/rustflows"
fi
chmod 0755 "${APP_BUNDLE}/Contents/MacOS/rustflows"

# 由 assets/icon.png 生成全套 Retina 多分辨率 .icns 图标。
ICONSET="${WORK_DIR}/RustFlows.iconset"
mkdir -p "${ICONSET}"
for sz in 16 32 128 256 512; do
  sips -z "${sz}" "${sz}" "${ICON_PNG}" --out "${ICONSET}/icon_${sz}x${sz}.png" >/dev/null
  sz2=$((sz * 2))
  sips -z "${sz2}" "${sz2}" "${ICON_PNG}" --out "${ICONSET}/icon_${sz}x${sz}@2x.png" >/dev/null
done
iconutil -c icns "${ICONSET}" -o "${APP_BUNDLE}/Contents/Resources/RustFlows.icns"

cat > "${APP_BUNDLE}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>RustFlows</string>
  <key>CFBundleExecutable</key>
  <string>rustflows</string>
  <key>CFBundleIconFile</key>
  <string>RustFlows</string>
  <key>CFBundleIdentifier</key>
  <string>dev.rustflows.app</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>RustFlows</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key>
  <string>11.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAppSleepDisabled</key>
  <true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
  <key>NSLocalNetworkUsageDescription</key>
  <string>RustFlows 需要访问局域网以发现并高速直连你的其他设备。</string>
  <key>NSScreenCaptureUsageDescription</key>
  <string>RustFlows 需要屏幕录制权限以向你的其他设备共享桌面画面。</string>
  <key>NSAppleEventsUsageDescription</key>
  <string>RustFlows 需要系统控制权限以同步跨设备键鼠与剪贴板。</string>
</dict>
</plist>
EOF

# 若配置了 Apple Developer ID 证书则使用正式签名，否则使用固定 Identifier 的 ad-hoc 签名：
# 固定 designated => identifier "dev.rustflows.app" 后，用户授权一次录屏/辅助功能即可跨后续自动更新永久保持有效。
if [[ -n "${APPLE_SIGN_IDENTITY:-}" ]]; then
  codesign --force --deep --options runtime --timestamp --sign "${APPLE_SIGN_IDENTITY}" "${APP_BUNDLE}"
else
  codesign --force --deep --sign - \
    --identifier dev.rustflows.app \
    -r='designated => identifier "dev.rustflows.app"' \
    "${APP_BUNDLE}"
fi
codesign --verify --deep --strict "${APP_BUNDLE}"

# 同时输出可直接拷贝使用的 .app（可选环境变量 COPY_APP_OUT=1 时导出）。
if [[ "${COPY_APP_OUT:-0}" == "1" ]]; then
  rm -rf "${OUT_DIR}/RustFlows.app"
  cp -R "${APP_BUNDLE}" "${OUT_DIR}/RustFlows.app"
fi

# 在 DMG 根目录添加 /Applications 软链，用户双击 DMG 后拖拽即可完成安装。
ln -s /Applications "${WORK_DIR}/stage/Applications"

DMG_OUT="${OUT_DIR}/rustflows-${TAG}-${SUFFIX}.dmg"
rm -f "${DMG_OUT}"
hdiutil create \
  -volname "RustFlows ${TAG}" \
  -srcfolder "${WORK_DIR}/stage" \
  -ov \
  -format UDZO \
  -imagekey zlib-level=9 \
  "${DMG_OUT}" >/dev/null

hdiutil verify "${DMG_OUT}" >/dev/null
ls -lh "${DMG_OUT}"
