# Open-Skydive

纯 Rust + WebRTC（H.264 视频轨 + Opus 音频轨 + DataChannel）+ 可插拔多模态 VLM 的 OpenAI Skydive 逆向工程原型。
在本地用一条命令即可完成「全双工音视频推流 → Drop-Oldest 双尺度视觉采样 → 多模态推理 → 坐标栅栏防错点 → 两层同步安全门控」全链路验证：

```bash
cargo run --bin skydive-e2e
```

---

## 演示（Live Demo）

### 动态演示（真实调用 Google `gemini-3.5-flash-lite`）

![Open-Skydive Live Demo](docs/assets/demo.gif)

- 完整高清演示视频：[docs/assets/demo.mp4](docs/assets/demo.mp4)
- 长任务实战：真实 `gemini-3.5-flash-lite` 经 WebRTC 玩一轮 **Neon Target Arena** 小游戏（4/5 命中、0 误触炸弹）：

![Open-Skydive Live Game Demo](docs/assets/game-demo.gif)

### 实时可观测性控制台（`http://127.0.0.1:8787/`）

运行 `skydive-server` 后浏览器访问 `http://127.0.0.1:8787/`，每 500ms 刷新展示：
- 左侧：**Global 低清全局画面 + HTML Canvas 实时叠加层**（红色圆为 AI 点击落点，青色圆为只指不点的 Guide 引导圈）
- 右侧：**Dirty Rect 高清局部 ROI 裁剪图**（仅对像素突变区域切高清大图，省视觉 Token）
- 底部：**Action Ledger 动作账本**（含 `ACK` / `IN_FLIGHT` 状态、窗口指纹、Tier 2 冻结告警）

![Open-Skydive Live Telemetry Dashboard](docs/assets/dashboard-live.png)

---

## 系统架构

![Open-Skydive Architecture](docs/assets/architecture.svg)

核心逆向复刻的 5 项机制：
1. **反向云游戏 WebRTC 管道**：端侧 `skydive-client` 通过 `webrtc-rs` 同时上行零 B 帧 H.264 视频轨、48kHz Opus 音频轨（含 RMS 能量 VAD 语音唤醒）与 SCTP DataChannel 控制信令。
2. **时间维 + 空间维双尺度视觉采样**：云端 `openh264` 解码写入 `tokio::sync::watch` **Drop-Oldest** 单槽通道（永不积压旧帧），通过像素差分跳过静止帧，并在突变帧切出「Global 低清 + Dirty Rect 高清 ROI」双图。
3. **跨 OS 归一化坐标与坐标栅栏（Coordinate-Fencing）**：云端仅输出 `[0, 1000]` 归一化坐标与 OS 无关动作原语；端侧自动探测主屏逻辑分辨率映射落点，并在注入前校验 `expected_win_id` 与 `--lock-window`，窗口切走立刻丢弃并回传 `ActionNack`。
4. **分层上下文与投机回滚**：维护任务目标 + 轻量动作账本 + 最近 3 帧热视觉窗口；发生人类 `Barge-in` 打断、物理鼠标抢占（`HumanOverride`）或 `ActionNack` 时，云端立刻截断回滚未 ACK 的在途投机动作。
5. **两层同步安全门控**：Tier 1 亚毫秒级拦截高危终端命令（如 `rm -rf`）、敏感窗口（密码管理器/支付页）与意图-动作背离（防视觉提示词注入）；命中后冻结下发，推送 Tier 2 `ConfirmRequest` 等待人类在终端输入 `y/n` 放行或拒绝。

---

## 安装说明

### 环境要求

| 依赖 | 最低版本 | 说明 |
| :--- | :--- | :--- |
| Rust (`rustc` / `cargo`) | 1.80+（已实测 1.101.0） | 编译纯 Rust Workspace |
| `ffmpeg` | 6.0+（macOS `brew install ffmpeg`） | 仅 `--source screen` 真机录屏需要；合成帧与 E2E 无需 |
| 操作系统 | macOS 13+（Apple Silicon / Intel） | Linux/Windows 可运行服务端与合成帧 E2E |

### 安装步骤

1. **安装 Rust 工具链**（如尚未安装）：
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   source "$HOME/.cargo/env"
   ```

2. **克隆仓库并构建**：
   ```bash
   git clone https://github.com/jasoncai0/open-skydive.git
   cd open-skydive
   cargo build --workspace
   ```

3. **（可选）安装 `ffmpeg`**（仅 macOS 真机录屏模式需要）：
   ```bash
   brew install ffmpeg
   ```

4. **配置多模态模型密钥**（离线 Mock 模式可跳过）：
   复制配置模板并创建 `.env`（`.gitignore` 已忽略，**切勿提交密钥**）：
   ```bash
   cp config.example.toml .env
   chmod 600 .env
   ```
   支持三种 Provider：
   - **Google Gemini（原生多模态，推荐免费层快速验证）**：
     ```bash
     export SKYDIVE_PROVIDER="gemini"
     export SKYDIVE_API_KEY="你的_GEMINI_API_KEY"
     export SKYDIVE_MODEL="gemini-3.5-flash-lite"
     ```
   - **OpenAI-compatible（兼容 OpenAI / OpenRouter / 硅基流动 / 阿里云百炼 Qwen-VL / 本地 Ollama）**：
     ```bash
     export SKYDIVE_PROVIDER="openai_compat"
     export SKYDIVE_API_BASE="https://api.openai.com/v1"
     export SKYDIVE_API_KEY="你的_API_KEY"
     export SKYDIVE_MODEL="gpt-4o-mini"
     ```
   - **离线 Mock（默认，零成本自动化验证）**：
     ```bash
     export SKYDIVE_PROVIDER="mock"
     ```

---

## 使用说明

### 场景 1：运行全套单元测试与 V1–V7 端到端验证

离线 Mock 模式（约 4 秒，验证全部 7 项链路）：
```bash
cargo test --workspace
RUST_LOG=info,webrtc_ice=error,webrtc_mdns=error cargo run --bin skydive-e2e
```

使用真实多模态模型跑端到端验证（先 `export` 上述 Gemini 或 OpenAI-compatible 环境变量）：
```bash
set -a && source .env && set +a
RUST_LOG=info,webrtc_ice=error,webrtc_mdns=error cargo run --bin skydive-e2e
```

V1–V7 验证项一览：
- **V1**：WebRTC ICE/DTLS 握手 + H.264 视频轨解码 + DataChannel 建连
- **V2**：时间维静止帧跳过 / Drop-Oldest 去积压 + 空间维 Dirty Rect 高清 ROI 裁剪
- **V3**：多模态 VLM 推理返回归一化坐标 → 端侧映射执行并回传 `ActionAck`
- **V4**：动作在途切窗 → 端侧坐标栅栏拦截并回传 `ActionNack` + 云端上下文回滚
- **V5**：高危输入触发 Tier 1 冻结 → Tier 2 人工审批放行 → `Barge-in` 语音/文本打断改向
- **V6**：物理鼠标抢占 `HumanOverride` 自动让权 + `/api/state` 遥测面板校验
- **V7**：WebRTC Opus 音频轨双轨上行 + VAD 语音唤醒 + Guide 只指不点叠加层

### 场景 1.5：运行实时率与响应速率基准评测（`skydive-bench`）

```bash
# 离线管线天花板评测（含 <=200ms 实时率、RTF、CPM 与 Tier 1 微秒级门禁）
RUST_LOG=warn,webrtc_ice=error,webrtc_mdns=error,skydive_bench=info \
  cargo run --release --bin skydive-bench
```

在 Apple Silicon (`--release`) 下的实测结果：
- **本地全管线 P50**：`8.13 ms`（理论上限 `123.1 FPS`，`@3 FPS RTF = 0.024`），Tier 1 安全门控 `0.369 µs/op`
- **WebRTC 端到端天花板（Mock 0ms）**：`P50 = 12.2 ms`、`P95 = 20.0 ms`、等效速率 `4,910.2 CPM`、`≤200ms` 实时达标率 `100%`
- **公网真实 Gemini 3.5 Flash Lite**：`P50 = 2,259.8 ms`（本地管线仅占 `0.4%`，云端 HTTP VLM 推理占 `99.6%`）

完整数据与延迟归因分析见 [docs/BENCHMARKS.md](docs/BENCHMARKS.md)。

### 场景 2：启动本地服务端 + 实时监控面板 + macOS 端侧 Harness

**终端 1 — 启动云端服务与 Web 控制台**：
```bash
set -a && source .env && set +a
RUST_LOG=info,webrtc_ice=error,webrtc_mdns=error cargo run --bin skydive-server -- --listen 127.0.0.1:8787
```
打开浏览器访问 **http://127.0.0.1:8787/** 实时观察画面、ROI 裁剪、落点叠加与账本。

**终端 2 — 启动端侧 Harness（默认 `--dry-run` 安全仿真，不真实点击）**：
```bash
# 真实录屏模式（需在「系统设置 → 隐私与安全性 → 屏幕录制」授权当前终端）
cargo run --bin skydive-client -- \
  --server http://127.0.0.1:8787 \
  --source screen \
  --fps 4 \
  --goal "找到当前窗口的主按钮并标出位置"

# 或使用内置合成测试帧（无需屏幕录制权限）
cargo run --bin skydive-client -- \
  --server http://127.0.0.1:8787 \
  --source synthetic \
  --fps 2 \
  --goal "Click the primary blue button in the center"
```

**真机执行模式（`--live`）**：
如需让 AI 真实控制鼠标与键盘，需在 macOS「隐私与安全性 → 辅助功能」授权当前终端，并强烈建议配合 `--lock-window` 把操作范围锁死在指定测试窗口内：
```bash
cargo run --bin skydive-client -- \
  --server http://127.0.0.1:8787 \
  --source screen \
  --screen-index auto \
  --live \
  --lock-window "Notes" \
  --goal "在备忘录中输入一段测试文字"
```

### 场景 3：真机一键游玩《The Bazaar》

已内置 macOS 权限预检、`AVFoundation` 自动匹配 `Capture screen 0`（`-pixel_format nv12` + 5s 首帧超时）、1280px 高清采样、2.5s 战斗动画防抖与 [prompts/the_bazaar.txt](prompts/the_bazaar.txt) 策略提示词：

```bash
# 第一步：安全试跑（真实录屏 + Gemini 决策 + 在 http://127.0.0.1:8787/ 画落点红圈，不真点）
./scripts/play-bazaar.sh

# 第二步：确认落点准确后，真机接管游玩（窗口锁死在 The Bazaar；晃动鼠标自动让权，Ctrl+C 急停）
./scripts/play-bazaar.sh --live
```

### 交互终端快捷键与命令（REPL）

客户端运行期间可直接在终端输入：
- **任意自然语言指令**：触发 `Barge-in` 实时打断改向，云端立刻回滚未确认动作
- `y` / `n`：审批或拒绝 Tier 2 高危操作确认弹窗
- **晃动物理鼠标（位移 ≥ 25px）**：自动触发 `HumanOverride` 零延迟锁死 AI 注入（停手 2.5s 自动恢复，或输入 `resume` 立即恢复）
- `abort` / `esc` / `Ctrl+C`：立即切断本地事件注入并中止会话

---

## 目录结构

```text
open-skydive/
├── Cargo.toml                  # Rust Workspace 配置
├── config.example.toml         # 环境变量配置样例
├── docs/assets/                # 演示动图、视频、实时监控截图与架构图
└── crates/
    ├── skydive-proto/          # DataChannel 双向协议、归一化坐标与窗口指纹
    ├── skydive-server/         # Axum 信令、WebRTC 终结、采样器、Provider、安全门控、Web 控制台
    ├── skydive-client/         # ffmpeg/合成采集、Opus+VAD、坐标栅栏、物理抢占、执行器、REPL
    └── skydive-e2e/            # V1-V7 全链路自动化验证套件
```

## 开源许可

本项目采用 [MIT License](LICENSE) 开源。
