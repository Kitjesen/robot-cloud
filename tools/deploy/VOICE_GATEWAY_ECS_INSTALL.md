# Shanghai ECS DOSO Voice Gateway Production Installation

量产上线步骤（对齐 [OTA_ECS_INSTALL.md](OTA_ECS_INSTALL.md) 规范，机身零第三方密钥）。

## 0. 已构建并实测的 Linux x86_64 生产发布包

- Archive: `artifacts/robot-cloud/releases/doso-voice-gateway-x86_64.tar.gz`（2.4 MB，纯 `libc`/`libm`/`libgcc_s`，零 OpenSSL / Python 依赖）
- Archive SHA-256: `47ffd16d6b060c78464f8138e66002a35b98df00f9b41ec1482935be67864fbc`
- Binary SHA-256: `065ebb2f554753902221ac958badef355f50088c6b097de47f2a60e32360b748`
- 重建命令（WSL/Linux）：`bash tools/deploy/package-voice-gateway-linux.sh`

## 1. 上线前必须完成的 1 项 ECS 网络调整

- 登录阿里云 ECS 控制台，将上海 ECS `i-uf6hb2phe34p0mt1xfca`（`8 vCPU / 32 GiB`）公网带宽从 **5 Mbps 固定带宽** 调整为 **按使用流量计费（峰值 50–100 Mbps）**。
- 配合机端默认 `HUOSHAN_AUDIO_FORMAT=auto`（网关模式下自动启用 `ogg_opus` ~28 kbps，比 24 kHz PCM 省 12 倍下行流量），单台 8C 32G ECS 可稳定支撑百台级机器人并发，且不会拖垮同机 MQTT 远控与 OTA。

## 2. 在 ECS 上安装并启动 `doso-voice-gateway`

```bash
# 1) 校验安装包 SHA-256 并解压
sha256sum -c doso-voice-gateway-x86_64.tar.gz.sha256
tar -xzf doso-voice-gateway-x86_64.tar.gz -C /tmp/

# 2) 安装二进制、systemd 单元、最小权限目录与默认配置模板（此时不会启动）
sudo bash /tmp/doso-voice-gateway-x86_64/install-voice-gateway.sh /tmp/doso-voice-gateway-x86_64

# 3) 在 ECS 终端本地输入上游密钥并启动 + 自动冒烟校验（healthz=200 & 未鉴权=401）
sudo bash /tmp/doso-voice-gateway-x86_64/configure-voice-gateway.sh --start
```

## 3. 接入 Nginx HTTPS 入口

在 `api.dosorobotics.com`（或 `api-test.dosorobotics.com`）的 `server { listen 443 ssl; ... }` 内引入：

```nginx
include /etc/doso/robot-cloud/voice-gateway/nginx-voice-gateway.conf;
```

执行 `sudo nginx -t && sudo systemctl reload nginx`。

## 4. 量产零手工配对：对接 Supabase `voice-token`

1. 将 ECS 上 `/etc/doso/robot-cloud/voice-gateway/voice-gateway.env` 里自动生成的 `DOSO_VOICE_TOKEN_SIGNING_SECRET` 同步写入 Supabase Edge Function Secrets。
2. 部署 `doso-app/supabase/functions/voice-token`。
3. 机器人端 `/etc/doso/voice.env` 只需写入：

```dotenv
DOSO_CLOUD_MODE=gateway
DOSO_DEVICE_ID=<出厂设备 UUID>
DOSO_VOICE_GATEWAY_URL=https://api.dosorobotics.com/voice
DOSO_VOICE_TOKEN_URL=https://api.dosorobotics.com/functions/v1/voice-token
DOSO_DEVICE_SIGNING_KEY_PATH=/etc/doso/robot-cloud/agent/device.key.pem
HUOSHAN_AUDIO_FORMAT=auto
```

机器狗开机自动用出厂 Ed25519 私钥换取 6 小时短期 `doso1.*` 令牌并自动续期，机身无需任何第三方 AI 密钥，也无需手工编辑 ECS `devices.json`。

## 5. 监控与回滚

- 监控：将 `check-voice-gateway-alerts.sh` 加入 root cron（每分钟巡检 `/voice/healthz`，断路器跳闸或音频并发超过 80% 推钉钉/飞书），或用 Prometheus 抓取 `http://127.0.0.1:8150/metrics/prom`。
- 一键回滚：
  ```bash
  sudo mv -f /opt/doso/bin/doso-voice-gateway.prev /opt/doso/bin/doso-voice-gateway
  sudo systemctl restart doso-voice-gateway.service
  ```
