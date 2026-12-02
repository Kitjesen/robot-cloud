# DOSO Voice Gateway (`doso-voice-gateway`)

自建上海 ECS 云端语音 AI 网关，将机器人端 `doso-voice` 的全部外部云服务调用统一收口到公司服务器，实现 **机身零第三方密钥、按设备鉴权/限流/熔断、模型与上游热切换**。

## 暴露接口（默认监听 `127.0.0.1:8150`）

| 路径 | 协议 | 用途 | 上游注入凭据 |
| --- | --- | --- | --- |
| `POST /voice/v1/chat/completions` | HTTP / SSE | LLM 对话、流式输出、后台摘要、联网搜索、VLM 识图 | `DASHSCOPE_API_KEY`（`kimi`/`moonshot` 模型走 `MOONSHOT_API_KEY`） |
| `GET /voice/v1/asr` | WebSocket | 火山豆包流式 ASR 2.0 双向二进制透传 | `VOLC_ASR_API_KEY` 或 `X-Api-App-Key` / `X-Api-Access-Key` |
| `GET /voice/v1/tts` | WebSocket | 火山双向流式 TTS 透传 | `HUOSHAN_APP_ID` / `HUOSHAN_ACCESS_TOKEN` |
| `GET /voice/healthz` | HTTP | 健康检查与活跃流数（无密钥） | 无 |
| `GET /metrics` | HTTP（仅回环） | 请求/限流/活跃流指标 | 无 |

## 机器人端配置（`/etc/doso/voice.env`）

```dotenv
DOSO_CLOUD_MODE=gateway
DOSO_DEVICE_ID=doso-dog-001
DOSO_VOICE_GATEWAY_URL=https://api.dosorobotics.com/voice
DOSO_VOICE_GATEWAY_TOKEN=<该机器人专属随机 Token>
```

机身无需配置任何 `DASHSCOPE_API_KEY`、`HUOSHAN_APP_ID`、`HUOSHAN_ACCESS_TOKEN` 或 `VOLC_ASR_*` 密钥。

## ECS 带宽保护说明

当前上海 ECS（`8 vCPU / 32 GiB / 5 Mbps`）公网带宽约 `625 KB/s`：
- **LLM / 搜索 / VLM**：每轮仅数 KB，5 Mbps 可支撑数十至上百台并发。
- **ASR + TTS 音频流**：`DOSO_VOICE_MAX_TOTAL_AUDIO_STREAMS`（默认 `16`）与每设备并发上限（默认各 `2`）确保语音流量不会打满带宽拖垮同机 MQTT/OTA。多机规模化时建议将 ECS 带宽改为「按使用流量计费（峰值 50–100 Mbps）」。

## 构建与部署

```bash
cargo build --release -p doso-voice-gateway
# 上传 target/release/doso-voice-gateway 至 ECS /opt/doso/bin/doso-voice-gateway
# 准备 /etc/doso/robot-cloud/voice-gateway/{voice-gateway.env,devices.json}
# 安装 doso-voice-gateway.service 并引入 nginx-voice-gateway.conf
```
