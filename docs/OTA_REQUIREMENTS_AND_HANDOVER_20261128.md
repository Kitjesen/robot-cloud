# DOSO OTA 系统需求梳理与项目交接文档（2026-11-28）

> **一句话结论**：DOSO 机器人与 App 的 **OTA 主体架构、自动化构建、云端发布、机端安全升级、App 升级页与 Windows 运维管理台均已完成并上线运行（整体完成度约 90%）**，现已具备真实发版与远程升级能力；剩余工作集中在**少量真机终验、旧机迁移、云主机续费与体验打磨**。

---

## 一、整体架构与核心链路

```mermaid
flowchart LR
    Dev["研发推送 Git Tag (v*)"] --> Runner["阿里云 ECS 8核32G 编译机<br/>(aliyun-ecs-shanghai-builder)"]
    Runner -->|"交叉编译通用 ARM64 + 35套动作"| GH["GitHub Release (私有库)"]
    Runner -->|"30ms 同区高速直传"| OSS["阿里云私有 OSS<br/>(doso-ota-prod-shanghai)"]
    Runner -->|"登记版本 + 自动建 canary 灰度"| Cloud["阿里云 SWAS OTA 服务<br/>(api.dosorobotics.com/ota)"]
    Console["DOSO-OTA管理台.exe"] <-->|"发布 / 灰度 / 监控 / 文件 / 终端"| Cloud
    Console <-->|"直管对象与防误删"| OSS
    App["DOSO 手机 App"] <-->|"分级权限校验 (普通用户仅见 stable)"| Edge["Supabase Edge Function<br/>(firmware-ota)"]
    Edge <--> Cloud
    Robot["机器狗 doso-ota.service"] -->|"轮询任务 + Ed25519 验签"| Cloud
    Robot -->|"短时效签名 URL 断点续传"| OSS
    Robot -->|"安全窗校验 + A/B 切换 / 策略热更"| Brain["doso-brainstem (:5054)"]
```

### 基础设施清单

| 节点 / 资源 | 地址 / 标识 | 硬件与系统 | 承载的核心服务 | 备注 |
| :--- | :--- | :--- | :--- | :--- |
| **业务与 OTA 云主机（SWAS）** | `47.103.89.137`（`e86b553bc0de4181ac17f0ecc0fce86a`） | 2 核 / 3.4 GiB / 49G，Ubuntu 22.04 | `doso-ota-release`（`:8140`）、Nginx（`api.dosorobotics.com/ota`）、Supabase 全家桶、`doso-frps`（443 WSS 运维隧道） | SSH `:22` 直连畅通；已接入管理台监控/文件/终端 |
| **远程网关与编译云主机（ECS）** | `8.153.169.177`（`i-uf6hb2phe34p0mt1xfca`） | 8 核 / 32 GiB / 80G NVMe，Ubuntu 24.04 | Mosquitto MQTT（`:8883` mTLS）、`doso-robot-cloud-gateway`、Nginx、**GitHub Self-Hosted Runner**（限 4 核 16G） | ⚠️ **2026-12-02 23:59 到期（手动续费），请第一时间续费**；日常通过阿里云云助手运维 |
| **私有对象存储（OSS）** | `doso-ota-prod-shanghai`（华东2上海） | Private ACL | 固件包（`firmware/`）、策略包（`policies/`）、Android APK（`apps/android/`） | 仅云端签名短时效 URL 下载；正式版受管理台「线上在用」防误删保护 |
| **生产域名** | `api.dosorobotics.com` / `api-test.dosorobotics.com` | 阿里云 ESA DNS + Let's Encrypt TLS | OTA 正式网关 `/ota/`；业务接口与运维隧道 `/~!frp` | 证书有效期至 `2027-02-24` |

---

## 二、OTA 需求清单与当前落地状态

状态图例：✅ **已上线/已验收** ｜ 🟡 **代码就绪，待真机终验** ｜ ⬜ **二期按需推进**

### 1. 固件打包与自动化构建（CI/CD）
| 需求项 | 状态 | 落地说明 |
| :--- | :---: | :--- |
| 通用 ARM64 跨板卡兼容包（一套包通吃 RDK S100P + Jetson Xavier NX） | ✅ | 基于 `zig 0.15.2 + cargo-zigbuild` 锁定 GLIBC 2.31+；云端 `arm64-universal` 兼容匹配，并在 Ed25519 签名前动态对齐机端 `hardwareRevision`，兼容老版本 `doso-ota` |
| 主控与 35 套内置动作库原子打包 / 原子回滚 | ✅ | `package_release.py` 将 `data/gestures/{index.json,library.json}` 随二进制打入同一压缩包；`doso-brainstem` 优先加载当前版本槽位目录，回滚时动作与主控同步回退 |
| **方案 A**：打 Git Tag 全自动编译、发 GitHub Release、传私有 OSS、登记 OTA、建灰度 | ✅ | 部署于阿里云 8 核 32G ECS（`aliyun-ecs-shanghai-builder`，隔离用户 `ghrunner` + cgroup 限额 + NVMe 增量缓存），消耗 GitHub 私有库额度 **\$0**；实弹构建 Run `#46133996202` 全绿通过 |
| **方案 B**：管理台一键从 GitHub Release 拉取并导入云端 OTA | ✅ | 已在 `DOSO-OTA管理台.exe` 上线并实测同步 `v0.0.5`（`stable` 渠道）入库 |

### 2. 云端发布、灰度与安全体系（`doso-ota-release`）
| 需求项 | 状态 | 落地说明 |
| :--- | :---: | :--- |
| 四类升级载体支持 | ✅ | `brainstem_release`（底座主控 A/B 升级）、`policy_package`（RL 策略零重启热更）、`component_release`（独立组件槽位）、`release_bundle`（整机组合包）+ `android_apk`（手机端渠道分发） |
| 渠道隔离与防回滚 | ✅ | 机器狗支持 `dev / qa / stable` 三渠道，App 支持 `qa / beta / prod` 三渠道；递增 `sequence` 防重放/降级；Ed25519 Manifest 强验签 |
| 分环灰度与自动熔断 | ✅ | 设备分环 `dev / canary / prod`，支持多阶段灰度、故障率自动熔断（`paused_circuit_open`）、人工推进/暂停/恢复/中止；发新版自动中止同机型同渠道旧灰度并按需创建 `canary` 灰度（`prod` 默认人工把关） |
| 生产域名切流与接口鉴权 | ✅ | `https://api.dosorobotics.com/ota` 线上健康（`200`），管理接口 Bearer Token 鉴权（未授权返回 `401`） |
| 废弃测试版本删除接口 | ⬜ | 目前云端版本库为只增模式，二期可在保证非线上在用前提下补清理能力 |

### 3. 机器狗机端升级与安全门禁（`doso-ota`）
| 需求项 | 状态 | 落地说明 |
| :--- | :---: | :--- |
| 独立常驻服务与云端业务解耦 | ✅ | `doso-ota.service` 独立于 `doso-cloud-link.service` 与 `doso-brainstem.service`，互相故障不连锁 |
| 断点续传与完整性校验 | ✅ | 支持 `HTTP Range` 断点续传（`.part` + `.journal`）、SHA-256 与 Ed25519 公钥验签 |
| 运动安全门禁（防空中/使能状态误升级） | ✅ | 强校验 `:5054/health`：`!motor_output_enabled && cms_state=="grounded"` 且电压/电量达标，否则自动进入 `waiting_safe_window` 排队 |
| Channel B 策略包零重启热更 | ✅ | 3 号机（`THUNDER-DEV-003`）已完成生产域名实包验收（`sequence=202`，零重启，状态 `succeeded`） |
| Channel A 底座升级 + 坏包自动回滚真机终验 | 🟡 | 单测/E2E 全通过，3 号机已验过 `v0.0.4` 底座升级；待实测最新 `v0.0.6-qa.1`（`arm64-universal` + 35 动作）与一次故意坏包回滚演练 |
| 1 号研发机（`THUNDER-DEV-001`）接入 OTA | 🟡 | 1 号机目前仍运行旧 Dart 主控，下次开机联网后执行一键补装 `doso-ota` 并切换 Rust `doso-brainstem` 即可纳入车队 |

### 4. App 端用户 OTA 升级（`doso-app` + Edge Function）
| 需求项 | 状态 | 落地说明 |
| :--- | :---: | :--- |
| 云端分级鉴权（客户仅见正式版与用户级固件） | ✅ | Supabase Edge Function `firmware-ota` 已上线 SWAS，强隔离 `qa/dev` 测试版，普通用户仅可见整机/主控/策略/语音升级，屏蔽 `fw-esp32 / fw-bms / ota`（越权返回 `403`） |
| App 固件更新页（版本检测、一键升级、实时进度、取消） | 🟡 | `FirmwareUpdateScreen` 与 `firmwareOta` 已合并主线并通过单测与 `tsc` 检查；待用真机 App 登录账号实点一次新版本完成最终 UI 验收 |

### 5. Windows 桌面运维管理台（`DOSO-OTA管理台.exe`）
| 需求项 | 状态 | 落地说明 |
| :--- | :---: | :--- |
| 车队总览、3 链路诊断、巡检报告与详情抽屉 | ✅ | 聚合展示 OTA 链路、云端遥测、运维隧道状态与异常汇总 |
| 版本发版（本地上传 / GitHub 导入 / 组合包 / APK 分发 / 灰度控制） | ✅ | 完整覆盖机器狗固件与 Android APK 发布全流程 |
| 新机一键签发与账号角色管理 | ✅ | 一键探测、入库 Supabase、写机端凭据、装 443 WSS 运维隧道、签发 MQTT 证书 |
| 机载运维（四服务控制、实时日志、SFTP 文件管理） | ✅ | 走 443 WSS 隧道或局域网直连，零暴露公网 SSH |
| 云端与 OSS 一体化管理（健康检查、日志、重启、文件管理、云端终端、OSS 管理） | ✅ | 已覆盖 SWAS（`47.103.89.137`）与私有 OSS，含危险路径/命令拦截与 `supabase-db` / 正式包防误删保护 |
| 单文件独立 EXE 交付 | ✅ | 已打包为 `D:\DOSO\robot-cloud\artifacts\ota-console\DOSO-OTA管理台.exe`（`15.72 MB`） |
| 二期体验增强（中文化防呆、一键回滚、机载终端、ECS 接入、配置导入导出、EXE 自更新） | ⬜ | 详见第八节后续路线图 |

---

## 三、代码仓库与最新基线（2026-11-28）

| 仓库 | 分支 | 最新提交 | 核心内容 |
| :--- | :--- | :--- | :--- |
| `Kitjesen/robot-cloud` | `feat/ota-https-publish-and-console`（PR #4） | `63ee64d` | `ota` 机端、`cloud/release` 云端（含 `arm64-universal` 签名重写）、`tools/ota-console` 桌面管理台与独立 EXE |
| `Kitjesen/brainstem` | `master` | `668688e` | Rust 主控（支持槽位动作库加载）、`scripts/package_release.py`、`scripts/publish_cloud_ota.py`、阿里云自托管 `release.yml` |
| `Kitjesen/doso-app` | `main` | `3d3b544` | `supabase/functions/firmware-ota`、`src/screens/FirmwareUpdateScreen.tsx`、客户渠道隔离（`ab237fa`） |

配套详细手册（位于 `D:\DOSO\robot-cloud\docs\`）：
- 生产运维手册：[OTA_PRODUCTION_RUNBOOK.md](OTA_PRODUCTION_RUNBOOK.md)
- 反向运维通道验收：[OPS_TUNNEL_ACCEPTANCE_20261126.md](OPS_TUNNEL_ACCEPTANCE_20261126.md)
- 3 号机云端状态与 App OTA 记录：[DOG3_CLOUD_AND_APP_OTA_20261127.md](DOG3_CLOUD_AND_APP_OTA_20261127.md)
- 历史全量交接底稿：[HANDOVER_OTA_AND_ROBOT_20261126.md](HANDOVER_OTA_AND_ROBOT_20261126.md)

---

## 四、日常高频操作 SOP（上手即用）

### 1. 发布新版机器狗固件（全自动，零手工）
在 `Kitjesen/brainstem` 仓库确认代码提交后：
- **发测试版（`qa` 渠道，仅推测试环如 3 号狗）**：
  ```bash
  git tag v0.0.7-qa.1 && git push origin v0.0.7-qa.1
  ```
- **发正式版（`stable` 渠道，挂 OSS 防误删保护，生产环人工推进）**：
  ```bash
  git tag v0.0.7 && git push origin v0.0.7
  ```
推送后等待约 30–60 秒（阿里云 ECS 自动增量编译 → 发 GitHub Release → 上传上海 OSS → 登记云端 OTA → 创建灰度），在 `DOSO-OTA管理台.exe` 点击刷新即可看到新版本。

### 2. 日常运维与升级推送
1. 双击启动 `DOSO-OTA管理台.exe`（本地凭据文件默认在 `%USERPROFILE%\.doso-ota\console.env`）；
2. 在 **「版本发版 → 灰度计划」** 观察测试机状态，确认无异常后点击「推进阶段」；
3. 单机排查可进入 **「机载运维」** 通过 443 WSS 隧道直接看日志、重启服务、改文件；
4. 云端排查可进入 **「云端与 OSS」** 查看 SWAS 负载、服务日志、文件及 OSS 对象。

---

## 五、当前车队设备与云端版本快照（2026-11-28）

### 1. 已登记设备清单

| 设备名称 | 序列号 | 设备 UUID | 分环 / 隧道端口 | 当前接入状态 |
| :--- | :--- | :--- | :--- | :--- |
| **THUNDER 研发机 003（3 号机）** | `THUNDER-DEV-003` | `13131313-1313-4131-8131-131313131313` | `canary` · `:22003` | OTA + MQTT 遥测 + 443 运维隧道全部打通（主测试机） |
| **THUNDER 研发机 001（1 号机）** | `THUNDER-DEV-001` | `d82a831a-2e86-4b46-975b-3d42473583b7` | `:22001` | MQTT 遥测与运维隧道已通；仍为旧 Dart 主控，待下次开机补装 `doso-ota` 并迁 Rust 主控 |
| **云端联调模拟机** | `DOSO-SIM-20261107-001` | `78ec077d-0cde-441b-bddc-022cfc850676` | 测试账号 | 仅用于云端模拟联调 |

### 2. 云端版本库现状（`sequence 200..206`）

| 序号 | Release ID | 渠道 | 架构 / 类型 | 说明 |
| :---: | :--- | :---: | :--- | :--- |
| `200–202` | `rel-policy-flat-live-20261124*` | `qa` | `policy_package` | 早期策略零重启热更实测包（历史记录，可按需清理） |
| `203–204` | `brainstem-0.0.4-*` | `qa` | `rdk-s100p` | `v0.0.4` 阶段实机测试包（历史记录，可按需清理） |
| **`205`** | **`brainstem-0.0.5-stable-s205`** | **`stable`** | `rdk-s100p` | **当前正式稳定版**（受 OSS「线上在用」防误删保护） |
| **`206`** | **`brainstem-0.0.6-qa.1-qa`** | **`qa`** | **`arm64-universal`** | **最新通用 ARM64 测试包**（内置 35 套动作，兼容 S100P + Jetson NX） |

---

## 六、故障应急、回滚与二次开发打包速查

### 1. 常见故障应急排查
- **机器狗升级卡在 `waiting_safe_window`**：属于正常安全门禁保护——需确认机器狗处于 **落地（`grounded`）、电机未使能（`motor_output_enabled=false`）且电压达标**，满足后机端会自动继续升级。
- **底座升级异常需手工回滚**：在管理台「机载运维」连接该狗，检查 `/opt/doso/last-known-good` 软链指向，并在 `doso-ota.service` / `doso-brainstem.service` 日志中定位失败原因（自动回滚失败进入 `recovery_required` 时可直接切回 `last-known-good` 并重启 `doso-brainstem.service`）。
- **SWAS SSH 被 `fail2ban` 临时封禁**：在阿里云 SWAS 控制台「命令助手」执行 `fail2ban-client set sshd unbanip <你的公网IP>` 即可解封（不要关闭 `ufw` / `fail2ban`）。
- **阿里云自动编译机（ECS Runner）异常或磁盘增长**：
  - 查看/重启服务：`systemctl status|restart actions.runner.Kitjesen-brainstem.aliyun-ecs-shanghai-builder.service`；
  - 清理增量编译缓存（如磁盘占用过高）：`rm -rf /home/ghrunner/cargo-target-brainstem/*`（下次构建会自动重建）。

### 2. 二次开发与重新打包命令（接手人本地开发用）
- **运行管理台单元测试**：
  ```bash
  python -m unittest discover -s tools/ota-console -p "test_*.py"
  ```
- **重新打包单文件 `DOSO-OTA管理台.exe`**：
  ```bash
  python tools/ota-console/build_exe.py
  # 产物位置：artifacts/ota-console/DOSO-OTA管理台.exe
  ```
- **交叉编译云端 OTA 服务（SWAS x86_64）**：
  ```bash
  cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.31 -p doso-ota-release
  ```
- **交叉编译机端 OTA Agent（机器狗 ARM64）**：
  ```bash
  cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.31 -p doso-ota
  ```

### 3. 已知边界与避坑提醒
1. **`DOSO-SDK` 拉取方式**：`Kitjesen/DOSO-SDK` 当前为公开库，`release.yml` 已自动优先 HTTPS 拉取，切勿覆盖为失效的旧 SSH Deploy Key。
2. **线上 Gateway 二进制基线**：SWAS `doso-ota-release` 已升级至支持 `arm64-universal` 的最新基线；但 SWAS `doso-flow-gateway` 与 ECS `doso-robot-cloud-gateway` 仍为 2026-11 月初构建版（待后续远控上线窗口统一升级）。
3. **GitHub 私有库免费分钟保护**：`brainstem` 仓库 `.github/workflows/rust.yml` 目前在普通 `push` 时仍使用 GitHub 托管机，如团队频繁提交建议迁到自托管 Runner 或改为手动触发，以免耗尽每月 2,000 分钟私有库免费额度。

---

## 七、交接核对清单（账号、凭据与安全红线）

> ⚠️ **安全红线**：所有正式密钥、私钥与密码**严禁提交到任何 Git 仓库**，且核心业务仓库务必保持 **Private（私有）**。

交接时需向接手人同步以下访问权与凭据（均通过离线安全方式传递）：
1. **阿里云账号 / RAM 权限**：覆盖 SWAS（`47.103.89.137`）、ECS（`8.153.169.177`）、私有 OSS（`doso-ota-prod-shanghai`）、ESA DNS（`dosorobotics.com`）。
2. **GitHub 仓库权限**：`Kitjesen/brainstem`、`Kitjesen/robot-cloud`、`Kitjesen/doso-app` 管理员权限（`brainstem` 仓库内已配妥 3 项 Actions Secrets：`DOSO_OSS_ACCESS_KEY_ID`、`DOSO_OSS_ACCESS_KEY_SECRET`、`DOSO_RELEASE_API_TOKEN`）。
3. **本机管理台凭据与 SSH 密钥**：
   - `%USERPROFILE%\.doso-ota\console.env`（含 OTA Bearer Token、OSS AK/SK、机端 SSH 密码等）；
   - `~/.ssh/inovxio_deploy`（SWAS `47.103.89.137` 运维私钥）。
4. **线上关键密钥托管位置（留在云端，切勿外泄）**：
   - Ed25519 发布签名私钥：SWAS `/etc/doso/ota-release/release-signing.key.pem`（机端仅存放 `.pub.pem` 公钥）；
   - MQTT CA 私钥：ECS `/etc/doso-mqtt/`；
   - GitHub Runner 服务：ECS `/opt/doso-gh-runner`（systemd `actions.runner.Kitjesen-brainstem.aliyun-ecs-shanghai-builder.service`，配置文件含 cgroup 限额 `/etc/systemd/system/.../limits.conf`）。

---

## 八、剩余收口与后续规划（给朋友的工作排期）

### P0｜本周必做收口（做完即 100% 交付闭环）
1. **续费阿里云 ECS（`8.153.169.177`）**：**`2026-12-02 23:59:59` 到期**，建议立即续费并开启自动续费。
2. **将 `DOSO-OTA管理台.exe` 归档分发给团队**（PR #4 已合入 `Kitjesen/robot-cloud` `main`；若本地还有未合入的远控指令 WIP 改动，建议验收后另开 PR 合入）。
3. **真机端到端终验（约 30 分钟）**：
   - 3 号狗开机联网，实推一次 `v0.0.6-qa.1`（或新打 `v0.0.7-qa.1` Tag 走全自动编译），验证通用 ARM64 + 35 套动作原子升级；
   - 故意推一次坏包验证机端自动回滚 `last-known-good`；
   - 用真机 App 登录账号，在「固件更新」页实点一次升级完成 UI 验收。
4. **1 号研发机（`THUNDER-DEV-001`）开机接入**：执行一键补装 `doso-ota` 并切换 Rust `doso-brainstem`。

### P1｜近期实用增强（提升团队日常运维效率）
5. **管理台接入第二台云主机（ECS `8.153.169.177`）**：在「云端与 OSS」同时查看 MQTT 网关状态、在线连接数与自动编译机状态。
6. **管理台体验补齐**：
   - 界面中文化与状态防呆（如已完成灰度隐藏无效按钮、清晰标注测试/正式渠道）；
   - 「云端版本库」支持删除废弃 `qa/dev` 测试版本；
   - 「机器狗详情」增加**一键回滚上一版**；
   - 「机载运维」补齐**机器狗远程命令行终端**；
   - 支持**加密配置包一键导入导出**及 **EXE 启动自动检查更新**。
7. **精简 `brainstem` 普通 push CI 消耗**：将 `.github/workflows/rust.yml` 改为手动或迁到阿里云自托管 Runner，避免普通提交消耗 GitHub 私有库免费额度。

### P2｜量产车队阶段扩展（按需规划）
8. 增量差分升级（`zstd_patch` Delta，节省 5G 流量）；
9. Linux 内核 / 系统级 A/B 分区升级（RAUC）；
10. 底层 MCU 硬件固件（`fw-esp32` / `fw-bms`）真机烧录与回滚链路。
