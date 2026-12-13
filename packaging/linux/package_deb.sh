#!/usr/bin/env bash
# 打包可直接安装的 Debian/Ubuntu .deb 安装包（含桌面菜单入口与 PNG/SVG 图标）。
# 用法：
#   packaging/linux/package_deb.sh <binary_path> <version_or_tag> <out_dir>

set -euo pipefail

if [[ $# -lt 3 ]]; then
  echo "用法: $0 <binary_path> <version_or_tag> <out_dir>" >&2
  exit 1
fi

BIN_PATH="$1"
RAW_TAG="$2"
OUT_DIR="$3"

VERSION="${RAW_TAG#v}"
TAG="v${VERSION}"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

if [[ ! -f "${BIN_PATH}" ]]; then
  echo "找不到可执行文件: ${BIN_PATH}" >&2
  exit 1
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/rustflows-deb.XXXXXX")"
trap 'rm -rf "${WORK_DIR}"' EXIT

PKG_ROOT="${WORK_DIR}/pkg"
mkdir -p \
  "${PKG_ROOT}/DEBIAN" \
  "${PKG_ROOT}/usr/bin" \
  "${PKG_ROOT}/usr/share/applications" \
  "${PKG_ROOT}/usr/share/icons/hicolor/512x512/apps" \
  "${PKG_ROOT}/usr/share/icons/hicolor/scalable/apps" \
  "${OUT_DIR}"

cp "${BIN_PATH}" "${PKG_ROOT}/usr/bin/rustflows"
chmod 0755 "${PKG_ROOT}/usr/bin/rustflows"
cp "${REPO_ROOT}/assets/icon.png" "${PKG_ROOT}/usr/share/icons/hicolor/512x512/apps/rustflows.png"
cp "${REPO_ROOT}/assets/icon.svg" "${PKG_ROOT}/usr/share/icons/hicolor/scalable/apps/rustflows.svg"

cat > "${PKG_ROOT}/usr/share/applications/rustflows.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=RustFlows
GenericName=Remote Desktop & Software KVM
Comment=跨平台远程桌面、键鼠共享与多屏协同工具
Exec=/usr/bin/rustflows
Icon=rustflows
Terminal=false
Categories=Network;RemoteAccess;Utility;
StartupWMClass=rustflows
EOF

INSTALLED_KB="$(du -sk "${PKG_ROOT}/usr" | awk '{print $1}')"

cat > "${PKG_ROOT}/DEBIAN/control" <<EOF
Package: rustflows
Version: ${VERSION}
Section: net
Priority: optional
Architecture: amd64
Installed-Size: ${INSTALLED_KB}
Depends: libc6, libx11-6
Maintainer: XiuchengWu <732857315@qq.com>
Homepage: https://github.com/732857315/rustflows
Description: Cross-platform Remote Desktop, Software KVM & Multi-Screen Workspace
 RustFlows provides end-to-end encrypted remote desktop, seamless screen switching,
 software KVM, SSH terminal, clipboard sync, file transfer, and privacy screen curtain.
EOF

cat > "${PKG_ROOT}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
EOF
chmod 0755 "${PKG_ROOT}/DEBIAN/postinst"

DEB_OUT="${OUT_DIR}/rustflows-${TAG}-linux-x86_64.deb"
rm -f "${DEB_OUT}"
dpkg-deb --build --root-owner-group "${PKG_ROOT}" "${DEB_OUT}"
ls -lh "${DEB_OUT}"
