# Open-Skydive 实时率、响应速率评测与测试报告

本文记录 `open-skydive` 在 Apple Silicon（macOS 15.6 arm64, `rustc 1.101.0`, `--release` 优化编译）下的全量单元测试、本地管线实时率基准（B1）与 WebRTC 全双工端到端响应速率评测（B2）。

---

## 1. 复现命令

```bash
# 全量单元测试（16 项）
cargo test --workspace

# 离线全管线实时率 & 响应速率天花板评测（含 CI 性能门禁断言）
RUST_LOG=warn,webrtc_ice=error,webrtc_mdns=error,skydive_bench=info \
  cargo run --release --bin skydive-bench

# 真实云端多模态 VLM 端到端评测（需先配置 .env）
set -a && source .env && set +a
RUST_LOG=warn,webrtc_ice=error,webrtc_mdns=error,skydive_bench=info \
  cargo run --release --bin skydive-bench
```

---

## 2. 单元测试覆盖清单（16/16 PASS）

| Crate | 测试用例数 | 覆盖核心模块与断言点 |
| :--- | :---: | :--- |
| `skydive-proto` | 2 | 归一化坐标 `[0,1000]` 越界 clamp、多屏逻辑分辨率映射、`ActionKind`/`DownlinkMsg`/`UplinkMsg` 全量 JSON 往返 |
| `skydive-server` | 7 | `VisualSampler` 静止帧 100% 跳过 + 因果强制采样 + 脏矩形 ROI 裁剪；`SessionContext` 热窗口 FIFO 淘汰 + Barge-in 未 ACK 投机回滚；`SafetyGate` 高危命令 / 敏感窗口写拦截 / `Guide` 放行 / 视觉提示词注入终端背离拦截 |
| `skydive-client` | 7 | `CoordinateFence` 陈旧窗口 / `--lock-window` 校验；`Audio` RMS 能量 VAD 静音与语音区分；`Capture` OpenH264 Annex-B 编码与多 NALU 切分；`Executor` `--dry-run` 全 8 种动作原语覆盖 |

---

## 3. 实时率微基准（B1：60 帧 640×360，80% 静态 + 20% 突变）

| 指标 | `--release` 实测值 | 说明 |
| :--- | :---: | :--- |
| H.264 编码（OpenH264） | **P50 = 0.60 ms** / P95 = 1.14 ms | 零 B 帧低延迟编码 |
| H.264 解码（OpenH264） | **P50 = 0.08 ms** / P95 = 0.17 ms | 内存直解 YUV → RGB |
| 静止帧跳帧检查 | **P50 = 0.65 ms** / 跳帧率 **80.0%** (48/60) | 静止画面直接跳过 JPEG 与 VLM |
| 双尺度 Global + Dirty Rect ROI 编码 | **P50 = 7.45 ms** / P95 = 7.58 ms | 全局缩略图 + 突变区域高清切片 |
| 单帧全管线总耗时（P50） | **8.13 ms** | 理论吞吐上限 **123.1 FPS** |
| **实时因子 RTF（@3 FPS / 333ms）** | **0.024**（< 1.0 达标） | 相对 3 FPS 拥有 **41x** 实时余量 |
| **实时因子 RTF（@15 FPS / 67ms）** | **0.122**（< 1.0 达标） | 相对 15 FPS 拥有 **8.2x** 实时余量 |
| Tier 1 同步安全门控（10,000 次压测） | **0.369 µs / op** | 亚微秒级同步拦截，零感知延迟 |

---

## 4. 端到端响应速率与延迟归因（B2：真实 WebRTC 双向闭环）

对照「纯 Rust WebRTC 管线天花板（Mock 0ms）」与「公网无状态 HTTP VLM（`gemini-3.5-flash-lite`）」实测数据：

| 评测模式 | 建连耗时 | 完成率 | Min RTT | **P50 RTT** | **P95 RTT** | 等效速率（CPM） | `≤200ms` 实时达标率 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Offline Harness 天花板**（20 轮，Mock 0ms） | 209.2 ms | 100% (20/20) | 11.9 ms | **12.2 ms** | **20.0 ms** | **4,910.2 clicks/min** | **100.0%** |
| **Live Cloud VLM**（4 轮，`gemini-3.5-flash-lite`） | 212.8 ms | 100% (4/4) | 2,083.1 ms | **2,259.8 ms** | **4,062.6 ms** | **26.6 clicks/min** | 0.0% |

### 核心工程结论

1. **端云管线本身不是瓶颈**：纯 Rust + WebRTC（H.264 编码 → ICE/DTLS/SRTP 传输 → OpenH264 解码 → 双尺度 ROI 采样 → Tier 1 门控 → DataChannel 下发 → 端侧坐标栅栏 → ACK）全链路 P50 仅 **12.2 ms**，在公网 VLM 总延迟中仅占 **0.4%**。
2. **外部公网 HTTP VLM 占总延迟的 99.6%**：这直接验证了 OpenAI Skydive 实现 ~200ms / 300 CPM 的真正壁垒不在前端或 WebRTC 传输，而在云端 **Transceiver 直连推理集群 + GPU 显存持久化增量 KV-Cache（省去 HTTP 往返与全量视觉重编码）+ 专用实时多模态模型（GPT-6.1 Terra）**。
3. **CI 性能回归门禁**：`skydive-bench` 在离线模式下内置硬断言（`RTF @3FPS < 1.0`、`Tier 1 < 100 µs`、`P95 RTT < 200 ms`、`≤200ms 实时率 ≥ 95%`），已接入 GitHub Actions 自动防性能退化。

---

## 5. 长任务实战 Case：Neon Target Arena 完整一轮游戏（`skydive-game-case`）

在交互式小游戏 `Neon Target Arena` 中，每回合画布刷新一个绿色/金色靶心与一个红色炸弹陷阱，并中途注入 **Barge-in 策略切换（第 5 回合）** 与 **OS 突发弹窗（第 6 回合，验证坐标栅栏防误点）**，完整跑完一整轮游戏直至通关结算。

```bash
# 离线 20 回合长任务压测（像素视觉求解器，不作弊读状态）
RUST_LOG=warn,webrtc_ice=error,webrtc_mdns=error,skydive_game_case=info \
  cargo run --release --bin skydive-game-case

# 真实 Google Gemini 3.5 Flash Lite 亲自玩一轮 5 回合游戏
set -a && source .env && set +a
SKYDIVE_GAME_ROUNDS=5 RUST_LOG=warn,webrtc_ice=error,webrtc_mdns=error,skydive_game_case=info \
  cargo run --release --bin skydive-game-case
```

| 模式 | 回合数 | 总耗时 | 得分 / 最高连击 | 命中率 | 误触炸弹 | 单回合 P50 RTT | WebRTC 指标 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **Offline Vision Bot**（20 轮 + 弹窗 + Barge-in） | 20 | **0.51 s** | **295 pts / 15 Combo** | **95.0%** (19/20) | **0** | **18.0 ms** | `decoded=21, roi=19, acked=21, nacked=17(弹窗全拦), rollbacks=18` |
| **LIVE `gemini-3.5-flash-lite`**（5 轮 + Barge-in） | 5 | **13.60 s** | **40 pts / 4 Combo** | **80.0%** (4/5) | **0** | **2,383.3 ms** | `decoded=5, roi=4, acked=5, rollbacks=1` |

真实 `gemini-3.5-flash-lite` 玩一轮游戏录屏动图见 [docs/assets/game-demo.gif](assets/game-demo.gif)。
