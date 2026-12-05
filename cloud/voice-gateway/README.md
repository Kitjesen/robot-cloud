# DOSO Voice Gateway v2 (`doso-voice-gateway`)

自建上海 ECS 云端语音 AI 网关，将机器人端 `doso-voice` 的全部外部云服务调用统一收口到公司服务器，实现 **机身零第三方密钥、短期签名/设备表双模鉴权、多上游熔断故障切换、用量计量与预算止损、原生 Qwen-Omni Realtime S2S 通道**。

## 暴露接口（默认监听 `127.0.0.1:8150`）

| 路径 | 协议 | 用途 | 上游注入凭据 |
| --- | --- | --- | --- |
| `POST /voice/v1/chat/completions` | HTTP / SSE | LLM 对话、流式输出、后台摘要、联网搜索、VLM 识图 | 策略中各供应商的 `api_key_env`，或旧环境变量配置 |
| `GET /voice/v1/asr` | WebSocket | 火山豆包流式 ASR 2.0 双向二进制透传 | `VOLC_ASR_API_KEY` 或 `X-Api-App-Key` / `X-Api-Access-Key` |
| `GET /voice/v1/tts` | WebSocket | 火山双向流式 TTS 透传 | `HUOSHAN_APP_ID` / `HUOSHAN_ACCESS_TOKEN` |
| `GET /voice/v1/realtime` | WebSocket | 端到端语音对语音（Qwen3-Omni-Flash-Realtime，支持 `?model=`） | `DOSO_VOICE_REALTIME_API_KEY`（默认复用 `DASHSCOPE_API_KEY`） |
| `GET /voice/healthz` | HTTP | 健康检查、上游配置状态、熔断器状态与活跃流数（无密钥） | 无 |
| `GET /metrics` / `GET /metrics/prom` | HTTP（仅回环） | JSON & Prometheus 指标（TTFT 均值/P95、Token/音频日用量、熔断与限流） | 无 |

## 按用途配置模型

将 [路由示例](config/model-routes.example.json) 复制到服务可写的 `/var/lib/doso-voice-gateway/model-routes.json`，在服务环境中设置 `DOSO_VOICE_ROUTES_FILE` 指向该文件。每个供应商的 `base_url` 可以填写完整的 OpenAI 兼容聊天接口地址，`api_key_env` 填写保存密钥的环境变量名。`default_headers` 仅用于区域、版本等非敏感元数据。供应商 ID 可以自定义，因此也可使用火山方舟的推理接入点作为 `model`。文件未启用时继续使用 `DOSO_VOICE_MODEL_ROUTES` 和原环境变量路由，支持 `DEEPSEEK_API_KEY` 与 `DEEPSEEK_BASE_URL`。

客户端通过 `X-Voice-Purpose` 选择用途，省略时使用 `chat`。示例将快速对话、视觉和导航规划分别配置为独立链。各次上游请求使用该路由的 `timeout_ms`，省略时沿用 `DOSO_VOICE_CHAT_TIMEOUT_SEC`。连接错误、超时以及 `retry_on_statuses` 指定的响应码触发下一次尝试。默认响应码为 403、404、408、429、500、502、503、504。网关按供应商和模型记录熔断状态。策略模式下的成功响应包含 `X-Doso-Provider`、`X-Doso-Model`、`X-Doso-Route-Purpose` 和布尔值 `X-Doso-Failover`。已开始下发的 SSE 流在同一上游完成。

显式指定用途时优先使用同名路由，未声明的用途只尝试 `default`。省略用途时，`model_aliases` 可以将请求模型指向单个部署。对象别名直接指定供应商与模型。字符串别名优先在当前路由中匹配模型，再查找其他已声明路由中的同名模型。没有匹配时使用当前路由首个供应商。未命中别名时依次选择 `chat`、`default`。外部文件出现无效内容后，网关继续使用最近一次有效策略。管理员可通过 PUT 修复文件，此时快照保存最近一次有效策略。

管理接口使用 `Authorization: Bearer <DOSO_VOICE_ADMIN_TOKEN>`，支持以下操作，路径也可省略 `/voice` 前缀。

| 方法与路径 | 行为 |
| --- | --- |
| `GET /voice/admin/v1/routes` | 返回当前策略、历史文件名、各供应商密钥是否已配置、各模型的熔断状态 |
| `PUT /voice/admin/v1/routes` | 提交完整 JSON 策略（上限 256 KiB）。通过校验后备份原文件并原子替换，新请求立即使用新策略 |
| `POST /voice/admin/v1/routes/rollback` | 空请求体或 `{}` 恢复最近一次备份，`{"snapshot":"文件名"}` 恢复指定备份 |

备份保存在 `DOSO_VOICE_STATE_DIR/model-routes-history/`，保留最近 20 份。直接替换磁盘文件也可热加载，磁盘状态检查间隔为一秒。管理令牌未设置时，接口返回 `503 admin_api_disabled`。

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
