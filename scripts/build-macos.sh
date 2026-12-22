#!/bin/bash
# macOS 一键构建 + .app 打包 + 可选 .dmg 镜像（MACOS-P4-BUNDLE-001/002 + T3.6）
#
#   bash scripts/build-macos.sh                 # 完整 release 构建 + .app 打包 + 签名
#   bash scripts/build-macos.sh --dmg           # 额外生成拖拽安装 .dmg 镜像
#   bash scripts/build-macos.sh --no-app        # 只构建二进制，不打 .app 包
#
# 签名说明：
#   - 本地调试默认证书名 "Feiyin Dev"（可用 CODESIGN_IDENTITY 覆盖；禁止静默退化为 ad-hoc，以免 TCC 权限失效）。
#   - 若 CODESIGN_IDENTITY 为 "Developer ID Application: ..."（或设 CODESIGN_RUNTIME=1），自动附加
#     --options runtime --timestamp 与 scripts/entitlements-macos.plist；若另设公证凭据
#     （MACOS_NOTARY_APPLE_ID / MACOS_NOTARY_PASSWORD / MACOS_NOTARY_TEAM_ID），自动执行 notarytool + stapler。
set -e

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

# ---- 签名身份（BUNDLE-002：自签名证书 / Developer ID，禁止 ad-hoc）----
CODESIGN_IDENTITY="${CODESIGN_IDENTITY:-Feiyin Dev}"
CODESIGN_RUNTIME="${CODESIGN_RUNTIME:-0}"

# ---- 参数解析 ----
PACK_APP=1
PACK_DMG=0
for arg in "$@"; do
  case "$arg" in
    --no-app) PACK_APP=0 ;;
    --dmg) PACK_DMG=1 ;;
    *) echo "未知参数: $arg（支持 --no-app / --dmg）" >&2; exit 1 ;;
  esac
done

echo "=== voice-ime macOS Build ==="

# 载入 Rust PATH
# shellcheck source=./env-macos.sh
source "$REPO_ROOT/scripts/env-macos.sh"

# Kill running instance
pkill -f feiyin-ime || true

# ---- Step 1: 主程序 + crash-reporter ----
echo "[1/4] cargo build --release (main + crash-reporter)..."
cargo build --release

# ---- Step 2: Tauri 设置界面（必须带 custom-protocol，否则 UI 空白页）----
echo "[2/4] npm run build + Tauri UI (custom-protocol)..."
cd ui && npm run build && cd ..
cargo build --release --manifest-path "$REPO_ROOT/src-tauri/Cargo.toml" --features custom-protocol
cp src-tauri/target/release/feiyin-ime-ui target/release/feiyin-ime-ui

# ---- Step 3: 验证 ----
echo "[3/4] Verifying artifacts..."
ls -lh target/release/feiyin-ime
ls -lh target/release/crash-reporter
ls -lh target/release/feiyin-ime-ui
ls -lh ui/dist/

# ---- Step 4: .app 打包 + 签名 (+ 可选 .dmg & 公证) ----
if [ "$PACK_APP" = "1" ]; then
  echo "[4/4] Packaging .app bundle..."

  if ! security find-identity -p codesigning | grep -q "$CODESIGN_IDENTITY"; then
    cat >&2 <<'HINT'
[错误] 未找到代码签名证书，且本脚本禁止使用 ad-hoc 签名。
原因：ad-hoc 每次重签 cdhash 都变，macOS 会当成另一个 App，
      辅助功能/麦克风授权每次构建后都会失效，需反复重新授权。

请先一次性创建自签名证书：
  钥匙串访问 → 证书助理 → 创建证书
    名称：Feiyin Dev
    身份类型：自签名根证书
    证书类型：代码签名
创建后重跑本脚本；也可用 CODESIGN_IDENTITY=<证书名> 覆盖默认值。
HINT
    exit 1
  fi
  echo "  codesign identity: $CODESIGN_IDENTITY"

  APP_DIR="dist/飞音智能语音输入.app"
  MACOS_DIR="$APP_DIR/Contents/MacOS"
  RES_DIR="$APP_DIR/Contents/Resources"
  ARCH="$(uname -m)"

  rm -rf "$APP_DIR"
  mkdir -p "$MACOS_DIR" "$RES_DIR"

  VERSION="$(grep '^version' Cargo.toml | head -1 | sed -E 's/.*"([0-9]+\.[0-9]+\.[0-9]+)".*/\1/')"
  if [ -z "$VERSION" ]; then
    echo "  [错误] 无法从 Cargo.toml 提取版本号" >&2
    exit 1
  fi
  echo "  bundle version = $VERSION"

  cp target/release/feiyin-ime "$MACOS_DIR/feiyin-ime"
  cp target/release/feiyin-ime-ui "$MACOS_DIR/feiyin-ime-ui"
  cp target/release/crash-reporter "$MACOS_DIR/crash-reporter"
  chmod +x "$MACOS_DIR/feiyin-ime" "$MACOS_DIR/feiyin-ime-ui" "$MACOS_DIR/crash-reporter"

  for f in itn-rules.toml scene-rules.toml homophone-rules.toml wordbook-rules.toml; do
    cp "$f" "$RES_DIR/$f"
    ln -s "../Resources/$f" "$MACOS_DIR/$f"
  done

  cp src-tauri/icons/icon.icns "$RES_DIR/icon.icns"

  cp scripts/Info.plist "$APP_DIR/Contents/Info.plist"
  /usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION" -c "Set :CFBundleVersion $VERSION" "$APP_DIR/Contents/Info.plist"

  # Developer ID 正式签名启用 Hardened Runtime + 安全时间戳；本地自签名保持无时间戳
  CODESIGN_ARGS=(--force --sign "$CODESIGN_IDENTITY")
  USE_RUNTIME=0
  if [ "$CODESIGN_RUNTIME" = "1" ] || echo "$CODESIGN_IDENTITY" | grep -q "Developer ID Application"; then
    USE_RUNTIME=1
    CODESIGN_ARGS+=(--options runtime --timestamp --entitlements "$REPO_ROOT/scripts/entitlements-macos.plist")
  else
    CODESIGN_ARGS+=(--timestamp=none)
  fi

  echo "  codesign app bundle (hardened_runtime=$USE_RUNTIME)..."
  codesign "${CODESIGN_ARGS[@]}" "$MACOS_DIR/crash-reporter"
  codesign "${CODESIGN_ARGS[@]}" "$MACOS_DIR/feiyin-ime-ui"
  codesign "${CODESIGN_ARGS[@]}" "$APP_DIR"

  codesign --verify --deep --strict "$APP_DIR" \
    && echo "  codesign strict verify OK" || { echo "  [错误] 签名验证失败" >&2; exit 1; }
  codesign -dv --verbose=4 "$APP_DIR" 2>&1 | grep -E "Signature|Identifier|Authority|Runtime" || true

  if [ "$USE_RUNTIME" = "1" ] \
    && [ -n "${MACOS_NOTARY_APPLE_ID:-}" ] \
    && [ -n "${MACOS_NOTARY_PASSWORD:-}" ] \
    && [ -n "${MACOS_NOTARY_TEAM_ID:-}" ]; then
    NOTARY_ZIP="dist/feiyin-notary-tmp.zip"
    ditto -c -k --sequesterRsrc --keepParent "$APP_DIR" "$NOTARY_ZIP"
    xcrun notarytool submit "$NOTARY_ZIP" \
      --apple-id "$MACOS_NOTARY_APPLE_ID" \
      --password "$MACOS_NOTARY_PASSWORD" \
      --team-id "$MACOS_NOTARY_TEAM_ID" \
      --wait
    rm -f "$NOTARY_ZIP"
    xcrun stapler staple "$APP_DIR"
    echo "  notarized & stapled .app OK"
  fi

  if [ "$PACK_DMG" = "1" ]; then
    DMG_PATH="dist/FeiyinIME-macos-${ARCH}-${VERSION}.dmg"
    DMG_STAGE="dist/dmg-stage"
    rm -rf "$DMG_STAGE" "$DMG_PATH"
    mkdir -p "$DMG_STAGE"
    cp -R "$APP_DIR" "$DMG_STAGE/"
    ln -s /Applications "$DMG_STAGE/Applications"
    hdiutil create -volname "飞音智能语音输入" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_PATH"
    rm -rf "$DMG_STAGE"
    if [ "$USE_RUNTIME" = "1" ]; then
      codesign --force --timestamp --sign "$CODESIGN_IDENTITY" "$DMG_PATH"
      if [ -n "${MACOS_NOTARY_APPLE_ID:-}" ] \
        && [ -n "${MACOS_NOTARY_PASSWORD:-}" ] \
        && [ -n "${MACOS_NOTARY_TEAM_ID:-}" ]; then
        xcrun notarytool submit "$DMG_PATH" \
          --apple-id "$MACOS_NOTARY_APPLE_ID" \
          --password "$MACOS_NOTARY_PASSWORD" \
          --team-id "$MACOS_NOTARY_TEAM_ID" \
          --wait
        xcrun stapler staple "$DMG_PATH"
      fi
    fi
    echo "  ✅ DMG 产物: $DMG_PATH"
  fi

  echo "  ✅ 产物: $APP_DIR"
fi

echo "=== Build Complete ==="
