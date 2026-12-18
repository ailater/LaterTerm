#!/usr/bin/env bash
# 开发期启动器：以 .app bundle 形态运行 target/debug/laterterm。
# cargo run 裸跑二进制时 macOS 找不到 Info.plist/.icns，Dock 只能给默认图标；
# 本脚本组装一个 dev bundle（bundle 标识带 .dev 后缀，与正式安装版互不干扰），
# 二进制用符号链接——改码后重跑本脚本即用最新构建，无需重新组装。
# stdout/stderr 留在终端（直接 exec bundle 内二进制，不经 open）。
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

export PATH="$HOME/.cargo/bin:$PATH"
# LATERTERM_BUILD=release 跑 release 构建（输出洪峰/大粘贴的流畅度对比用：
# debug 无优化版 render 成本高数倍，性能问题须先在 release 排除构建因素）。
if [[ "${LATERTERM_BUILD:-debug}" == "release" ]]; then
  cargo build --release
  BIN="$ROOT/target/release/laterterm"
else
  cargo build
  BIN="$ROOT/target/debug/laterterm"
fi
[ -x "$BIN" ] || { echo "构建产物不存在: $BIN" >&2; exit 1; }

# 用固定证书重签 dev 二进制：linker ad-hoc 签名每次重编译都变，TCC 按
# 签名识别应用——「完全磁盘访问」等勾选在下次重编译后就静默失效（设置
# 面板探测依旧 EPERM）。固定证书 + 固定 bundle id 让授权一次勾选长期
# 生效。证书缺失（新机器/CI）则跳过，行为同前；可用环境变量覆盖。
IDENTITY="${LATERTERM_CODESIGN_IDENTITY:-4677314D3A3B6288D5D039079556CBA5FB22E00A}"
if [[ "$(uname)" == "Darwin" ]] && security find-identity -v -p codesigning 2>/dev/null | grep -q "$IDENTITY"; then
  codesign --force --sign "$IDENTITY" "$BIN" >/dev/null 2>&1 \
    || echo "dev 签名失败，按 ad-hoc 继续（TCC 勾选可能随重编译失效）" >&2
fi

VERSION=$(python3 -I -c "import tomllib; print(tomllib.load(open('Cargo.toml','rb'))['workspace']['package']['version'])")

APP="target/dev-app/LaterTerm.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
ln -s "$BIN" "$APP/Contents/MacOS/laterterm"
cp assets/icons/laterterm.icns "$APP/Contents/Resources/laterterm.icns"
sed "s/@VERSION@/$VERSION/; s|<string>io.github.crazykun.LaterTerm</string>|<string>io.github.crazykun.LaterTerm.dev</string>|" \
  packaging/macos/Info.plist.in > "$APP/Contents/Info.plist"

exec "$APP/Contents/MacOS/laterterm" "$@"
