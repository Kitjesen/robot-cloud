# DOSO Voice Gateway v2 (`doso-voice-gateway`)

自建上海 ECS 云端语音 AI 网关，将机器人端 `doso-voice` 的全部外部云服务调用统一收口到公司服务器，实现 **机身零第三方密钥、短期签名/设备表双模鉴权、多上游熔断故障切换、用量计量与预算止损、原生 Qwen-Omni Realtime S2S 通道**。

## 暴露接口（默认监听 `127.0.0.1:8150`）

| 路径 | 协议 | 用途 | 上游注入凭据 |
| --- | --- | --- | --- |
| `POST /voice/v1/chat/completions` | HTTP / SSE | LLM 对话、流式输出、后台摘要、联网搜索、VLM 识图（含自动熔断与多上游 Failover、云端模型别名重写） | `DASHSCOPE_API_KEY` → `MOONSHOT_API_KEY` / 自定义兜底 |
| `GET /voice/v1/asr` | WebSocket | 火山豆包流式 ASR 2.0 双向二进制透传 | `VOLC_ASR_API_KEY` 或 `X-Api-App-Key` / `X-Api-Access-Key` |
| `GET /voice/v1/tts` | WebSocket | 火山双向流式 TTS 透传 | `HUOSHAN_APP_ID` / `HUOSHAN_ACCESS_TOKEN` |
| `GET /voice/v1/realtime` | WebSocket | 端到端语音对语音（Qwen3-Omni-Flash-Realtime，支持 `?model=`） | `DOSO_VOICE_REALTIME_API_KEY`（默认复用 `DASHSCOPE_API_KEY`） |
| `GET /voice/healthz` | HTTP | 健康检查、上游配置状态、熔断器状态与活跃流数（无密钥） | 无 |
| `GET /metrics` / `GET /metrics/prom` | HTTP（仅回环） | JSON & Prometheus 指标（TTFT 均值/P95、Token/音频日用量、熔断与限流） | 无 |

## 为什么单台 ECS 暂不需要 Redis？

- 单节点场景下，Rust 进程内限流与并发状态为纳秒级、内存 <5 MB，无额外中间件故障面。
- 日用量配额与审计账本通过 `DOSO_VOICE_STATE_DIR` 落盘为原子快照 `daily-usage.json` + `usage-audit.jsonl`，重启自动恢复今日用量。
- 仅当未来扩容到 **2 台以上无状态 ECS 挂 SLB 多活** 时，再引入 Redis 共享跨节点限流与吊销表。

## 机器人端配置（`/etc/doso/voice.env`）

```dotenv
DOSO_CLOUD_MODE=gateway
DOSO_DEVICE_ID=doso-dog-001
DOSO_VOICE_GATEWAY_URL=https://api.dosorobotics.com/voice
DOSO_VOICE_GATEWAY_TOKEN=<静态设备 Token 或短期签名令牌 doso1.<payload>.<sig>>
```

## 构建与部署

```bash
cargo build --release -p doso-voice-gateway
# 上传 target/release/doso-voice-gateway 至 ECS /opt/doso/bin/doso-voice-gateway
# 准备 /etc/doso/robot-cloud/voice-gateway/{voice-gateway.env,devices.json}
# 安装 doso-voice-gateway.service 并引入 nginx-voice-gateway.conf
```
