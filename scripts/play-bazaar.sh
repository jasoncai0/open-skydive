#!/usr/bin/env bash
# 一键用 Open-Skydive 打开并游玩《The Bazaar》
# 用法:
#   ./scripts/play-bazaar.sh           # 默认 --dry-run（真实录屏+识别+网页画红圈，不真点）
#   ./scripts/play-bazaar.sh --live    # 真机接管游玩（窗口锁死在 The Bazaar）
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
if [ ! -f .env ]; then
  echo "ERROR: 缺少 .env（请参考 config.example.toml 配置 SKYDIVE_PROVIDER 与 SKYDIVE_API_KEY）" >&2
  exit 1
fi
set -a && source .env && set +a

LIVE_FLAG=""
if [ "${1:-}" = "--live" ]; then
  LIVE_FLAG="--live"
  echo "[MODE] LIVE 真机接管（窗口锁死在 The Bazaar；晃动鼠标自动让权，Ctrl+C 急停）"
else
  echo "[MODE] DRY-RUN 安全试跑（真实录屏 + Gemini 决策 + 监控页画落点红圈，不真点）"
  echo "       确认落点准确后，执行 ./scripts/play-bazaar.sh --live 正式开玩"
fi

# 1. 确保 release 二进制已编译
cargo build --release --bin skydive-server --bin skydive-client --quiet

# 2. 启动云端服务端（1280px 高清全局图 + 2.5s 战斗动画冷却 + The Bazaar 专用策略）
RUST_LOG=info,webrtc_ice=error,webrtc_mdns=error \
  ./target/release/skydive-server \
  --listen 127.0.0.1:8787 \
  --global-width 1280 \
  --min-turn-interval-ms 2500 \
  --prompt-file prompts/the_bazaar.txt &
SERVER_PID=$!
trap 'kill "$SERVER_PID" 2>/dev/null || true' EXIT

sleep 1.2
echo "[DASHBOARD] 打开 http://127.0.0.1:8787/ 可实时观看识别画面与点击红圈"

# 3. 启动端侧 Harness（自动权限预检 + 置前 The Bazaar + 自动匹配屏幕索引 + 窗口锁死）
RUST_LOG=info,webrtc_ice=error,webrtc_mdns=error \
  ./target/release/skydive-client \
  --server http://127.0.0.1:8787 \
  --source screen \
  --screen-index auto \
  --capture-width 1280 \
  --fps 2 \
  --focus-app "The Bazaar" \
  --lock-window "The Bazaar" \
  --duration-secs 600 \
  $LIVE_FLAG \
  --goal "Play The Bazaar: navigate menus, pick encounters, buy/drag useful items onto the board, and fight battles."
