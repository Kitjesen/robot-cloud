# 3 号机云端状态上报与 App ↔ 云端 OTA 闭环交付记录（2026-11-27）

## 一、3 号机云端实时状态上报（端到端已验通）

- **设备统一身份**：`13131313-1313-4131-8131-131313131313`（序列号 `THUNDER-DEV-003`，名称 `THUNDER 研发机 003`，归属账号 `e934cee0-2b14-45f9-bcf7-2679cb9ef372`）。
- **机端部署（`192.168.66.13`）**：
  - 安装 `20261115-cloud-link-boot-resume` ARM64 `doso-cloud-link`（`SHA256SUMS` 全检通过），对接本机 Rust `doso-brainstem v0.0.3` 已监听的只读端口 `127.0.0.1:13146`。
  - 机端现场生成独立 P-256 TLS 密钥与 Ed25519 状态签名密钥（私钥留在 `/root/doso-link-private` 与 `/etc/doso/robot-cloud/agent/`，从未离机），由现网 MQTT CA 签发 `CN=13131313-1313-4131-8131-131313131313` 客户端证书（有效期 `2026-11-26` 至 `2027-11-26`）。
  - 新增 systemd drop-in `/etc/systemd/system/doso-cloud-link.service.d/state.conf`（`StateDirectory=doso-cloud`），开启 `/var/lib/doso-cloud/choice=true` 并启用 `doso-cloud-link.service`。
- **云端安全登记**：
  - SWAS `47.103.89.137`（`t-sh074aof96lhxq8`）：Supabase 事务内写入 `public.devices` 并开启 `private.device_remote_state`（`enabled=true`、`revision=2`）。
  - ECS `8.153.169.177`（`t-sh074appdbellvk`）：落盘 `/etc/doso/robot-cloud/gateway/device-13131313-1313-4131-8131-131313131313-signing.pub`（`root:doso-cloud 0640`），更新 `devices.json` 与 `/etc/doso-mqtt/acl.conf` 并 `mosquitto --test-config && systemctl reload mosquitto`。
- **实测验收结果**：
  - 3 号机：`doso-cloud-link.service = active`，TCP `8.153.169.177:8883` `ESTAB`，日志 `cloud_connected`。
  - ECS 网关（`t-sh074ashdeksvsw`）：`GET /api/v1/robots/13131313-1313-4131-8131-131313131313/status/latest` 返回 **`HTTP 200`**，`reachable: true`，`fresh: true`，`deviceConfirmed: true`，`CMS_STATE_KIND_GROUNDED`，`motorOutputEnabled: false`，零错误日志。
  - SWAS 业务库（`t-sh074aumae28jcw`）：`private.device_remote_state` 实时同步 `enabled = t`、`gateway_reachable = t`、`last_seq = 1388`。

---

## 二、App ↔ 云端 ↔ 机器狗 OTA 升级闭环

### 2.1 分级升级策略
- **普通用户（设备归属人）**：App 默认展示整机一键升级（优先 `release_bundle`，其次 `brainstem_release` / `policy_package` / `voice`）；云端强拦截并隐藏 `fw-esp32`、`fw-bms`、`ota`（越权调用返回 `403 firmware_admin_only`）。
- **管理员（`role === "admin"`）**：可查看并触发全部非 demo 设备的整机及底层硬件固件（`fw-esp32` / `fw-bms` / `ota`）。

### 2.2 云端部署（SWAS `47.103.89.137`）
- **Edge Function**：`/opt/doso-backend-shadow/runtime-20261027/docker/doso/remote-history-20261109/functions/firmware-ota/{index.ts,handler.ts}`（源码同步保存于 `D:\DOSO\app-workspace\doso-app\supabase\functions\firmware-ota\`）。
- **独立叠层配置**：
  - `/etc/doso/ota-release/edge-bridge.env`（`0600`，含 `DOSO_OTA_RELEASE_URL=https://api.dosorobotics.com/ota` 与 `DOSO_OTA_RELEASE_TOKEN`）
  - `/opt/doso-backend-shadow/runtime-20261027/docker/doso/firmware-ota-20261127/compose.firmware-ota.yml`
  - `/opt/doso-backend-shadow/runtime-20261027/docker/doso/firmware-ota-20261127/lds.template.yaml`（新增 `doso-firmware-ota-only` 路由，克隆自 `remote-history` Bearer 鉴权规则）
- **Nginx 路由**：`/etc/nginx/sites-available/doso-api` 函数白名单新增 `firmware-ota` 并热重载。
- **现网实测（`t-sh074bcpwu253b4`、`t-sh074bh6uoak3r4`）**：
  - `supabase-edge-functions` 与 `supabase-envoy` 均 `healthy`（零触碰 `supabase-db` / `auth` / `rest`）。
  - 公网 `POST https://api-test.dosorobotics.com/functions/v1/firmware-ota` 无令牌返回预期 **`HTTP 401 missing_authorization`**；既有 `remote-state`（`401`）与 `remote-history`（`405`）保持完整。
  - `doso-ota-release` 实测 3 号机在线上报（`v0.0.3`，`lastSeenAgeMs: 2154`），且存在已完成的 `policy_package` 热更记录（`jobId: a8e1835d-dd45-4ab3-87a1-636a2a46bb72`，`phase: succeeded`）。

### 2.3 App 客户端改造（`D:\DOSO\app-workspace\doso-app`）
- `src/services/firmwareOtaCore.ts`：纯逻辑分级筛选、阶段/字节格式化与 `POST /functions/v1/firmware-ota` 请求封装。
- `src/services/firmwareOta.ts`：接入 Supabase 会话令牌。
- `src/screens/FirmwareUpdateScreen.tsx`：真实固件更新页（设备切换、在线状态、当前版本、一键升级、2 秒轮询字节进度、取消更新、管理员底层固件区）。
- `App.tsx`：开启 `ProfileScreen` 固件更新入口并替换原 `DeviceUnavailableScreen` 占位页。
- **本地验证**：`node --experimental-strip-types --test scripts/firmware-ota.test.mjs` **3/3 PASS**；`npx tsc --noEmit` **0 errors**。

### 2.4 剩余现场验收项
- 使用打包后的 Android/Web App 登录设备归属账号打开“固件更新”，在 UI 上实点一次针对 3 号机的新版本（`sequence > 202`）验证端到端点击体验；
- 研发机 1 下次开机后按 [OPS_TUNNEL_ACCEPTANCE_20261126.md](OPS_TUNNEL_ACCEPTANCE_20261126.md#53-经反向通道一键远程补装-doso-ota研发机-1-及后续在线机器) 执行一条命令补装 `doso-ota` 即同等接入 App OTA。
