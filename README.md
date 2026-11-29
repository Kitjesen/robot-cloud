# DOSO Robot Cloud

> **DOSO 四足机器人云端平台、双通道 OTA 发布与机端升级系统、443 WSS 反向运维通道与 Windows 桌面运维管理台。**

文档核对：`2026-11-28` ｜ 快速入口：[OTA 需求与项目交接文档](docs/OTA_REQUIREMENTS_AND_HANDOVER_20261128.md) · [OTA 生产运维手册](docs/OTA_PRODUCTION_RUNBOOK.md) · [架构与进程边界](ARCHITECTURE.md) · [通信协议与签名约定](CONTRACT.md) · [进度追踪](PROGRESS.md) · [测试与验证](TESTING.md)

---

## 一、系统全景架构

```mermaid
flowchart LR
    subgraph Build["自动构建与发版 (CI/CD)"]
        Tag["brainstem Git Tag (v*)"] --> Runner["阿里云 ECS 8核32G 编译机<br/>(Self-Hosted Runner)"]
        Runner --> GH["GitHub Release"]
        Runner -->|"30ms 同区高速上传"| OSS["阿里云私有 OSS<br/>(doso-ota-prod-shanghai)"]
    end

    subgraph Cloud["云端核心服务 (阿里云上海)"]
        OTA["SWAS OTA 发布中心<br/>(api.dosorobotics.com/ota)"]
        Supa["SWAS Supabase 业务后端<br/>(账号 / 归属 / Edge Functions)"]
        Frps["SWAS 运维隧道网关<br/>(443 WSS frps)"]
        GW["ECS 状态与远控网关<br/>(doso-cloud-gateway + MQTT mTLS)"]
    end

    subgraph Client["管理端与用户端"]
        Console["DOSO-OTA管理台.exe<br/>(车队 / 发版 / 机载 / 云端 / OSS)"]
        App["DOSO 手机 App<br/>(状态 / 控制 / 固件更新)"]
    end

    subgraph Robot["机器狗端 (RDK S100P / Jetson NX)"]
        OtaAgent["doso-ota.service<br/>(验签 / 断点续传 / 安全门禁)"]
        CloudLink["doso-cloud-link.service<br/>(实时遥测 / 远控桥)"]
        Tunnel["doso-ops-tunnel.service<br/>(反向运维 SSH/SFTP)"]
        Brain["doso-brainstem (:5054 / :13145 / :13146)"]
    end

    Runner --> OTA
    Console <--> OTA
    Console <--> OSS
    Console <--> Frps
    App <--> Supa
    Supa <--> OTA
    Supa <--> GW
    GW <--> CloudLink
    Frps <--> Tunnel
    OtaAgent <--> OTA
    OtaAgent -->|"短时效签名 URL"| OSS
    OtaAgent --> Brain
    CloudLink --> Brain
```

### 运行节点分工

| 节点 | 承载服务 | 核心职责 |
| :--- | :--- | :--- |
| **阿里云 SWAS（`47.103.89.137`）** | `doso-ota-release`、Supabase 全家桶、Nginx、`doso-frps` | OTA 生产网关（`api.dosorobotics.com/ota`）、账号与设备归属、App `firmware-ota` 云函数、443 WSS 运维隧道 |
| **阿里云 ECS（`8.153.169.177`）** | Mosquitto（`:8883` mTLS）、`doso-robot-cloud-gateway`、Nginx、GitHub Runner | 机器狗远程遥测/远控接入网关 + 独立限额的通用 ARM64 自动编译机（`aliyun-ecs-shanghai-builder`） |
| **阿里云私有 OSS（上海）** | `doso-ota-prod-shanghai`（Private ACL） | 存放固件 `.tar.gz`、策略包与 Android `.apk`，仅通过短时效签名 HTTPS URL 下发 |
| **机器狗端（ARM64 Linux）** | `doso-brainstem`、`doso-ota`、`doso-cloud-link`、`doso-ops-tunnel`、`doso-robot-authorizer` | 主控运动、安全门禁 OTA 升级、云端状态/远控通信、反向运维接入、本地云开关授权（服务解耦，互不连锁故障） |

---

## 二、当前能力完成度与缺口总览

图例：✅ **已上线并实测验收** ｜ 🟡 **源码/云端就绪，待真机终验或线上切流** ｜ ⬜ **二期按需规划**

| 模块 | 状态 | 已完成内容 | 当前缺口 / 下一步 |
| :--- | :---: | :--- | :--- |
| **OTA 发布中心与私有 OSS**（`cloud/release`） | ✅ | 正式域名切流、Ed25519 签名、防回滚递增 `sequence`、`arm64-universal` 兼容重写、多阶段灰度与故障自动熔断、Android APK 分渠道发布 | 补齐废弃测试版本删除接口 |
| **全自动编译上云链路**（`brainstem` CI） | ✅ | 阿里云 8 核 32G 自托管 Runner 已上线并实弹全绿，推 `v*` Tag 自动编译通用 ARM64（内置 35 套动作）→ GitHub Release → 私有 OSS → OTA 建灰度，消耗 GitHub 额度 **\$0** | 精简 `rust.yml` 普通 push CI，避免消耗私有库免费分钟 |
| **机端双通道 OTA Agent**（`ota`） | 🟡 | 断点续传、Ed25519 验签、安全窗门禁（接地/未使能/电压达标）、Channel B 策略零重启热更已在 3 号机生产实包验通 | 3 号机实测最新通用底座包升级 + 故意坏包自动回滚演练；1 号机补装接入 |
| **Windows 运维管理台**（`tools/ota-console`） | ✅ | 独立单文件 `DOSO-OTA管理台.exe`：车队总览、版本发版、GitHub 一键导入、新机签发、机载服务与文件管理、SWAS 云端文件/终端/日志/重启、OSS 管理、账号角色 | 接入第二台 ECS 监控、一键回滚按钮、机载命令行终端、配置加密导入导出与 EXE 自动检查更新 |
| **443 WSS 反向运维通道**（`tools/ops-tunnel`） | ✅ | 基于回环 `frp v0.72.0` 复用 443 HTTPS，不暴露公网 SSH，3 号机与 1 号机双机验通 | 补测整机断电自启与 5G 蜂窝切换长稳 |
| **App 分级 OTA 升级**（`doso-app`） | 🟡 | SWAS `firmware-ota` 云函数已上线（普通用户隔离 `qa/dev` 与底层硬件固件），App 升级页与单测通过 | 真机 App 登录账号实点一次新版本完成 UI 终验 |
| **机器狗云端实时遥测**（`robot` + `cloud/gateway`） | ✅ | 1 号机与 3 号机均已跑通 MQTT mTLS + Gateway `HTTP 200` 实时同步入库 | 真机本地断云持久化与重新授权复测 |
| **远程运动控制**（`cloud/gateway` + `robot`） | 🟡 | 已扩展 13 个控制动作、双向流中继与机端 300ms 看门狗，本地模拟闭环全通 | 升级 SWAS / ECS 线上旧版 Gateway 二进制，并做公网/5G 真机远控验收 |
| **视频 / GNSS 轨迹 / 历史遥测**（`media` / `telemetry` / `console`） | 🟡 | 局域网 WHEP 视频、本地 GPS 接口、ThingsBoard 历史投递与管理后台均完成本地验证 | 公网视频观看、真机 GNSS/RTK 硬件接入、正式云端历史投递上线 |
| **底层 MCU 烧录 & 量产优化** | ⬜ | 云端已预留 `fw-esp32` / `fw-bms` 管理员级升级通道与权限隔离 | 机端真实 MCU 烧录回滚、Delta 差分包（省 5G 流量）、内核/rootfs A/B（RAUC） |

---

## 三、仓库目录结构

```text
robot-cloud/
├── ota/                         机器狗端：doso-ota 双通道 / 多组件 OTA Agent
├── robot/                       机器狗端：doso-cloud-link（MQTT 遥测与远控桥）
├── robot-authorizer/            机器狗端：doso-robot-authorizer（本地云开关授权）
├── shared/                      端云共享协议、状态结构、TLS 与签名定义
├── cloud/                       云端服务
│   ├── release/                 doso-ota-release：OTA 发布中心、Ed25519 签名、OSS 签发与灰度熔断
│   ├── gateway/                 doso-cloud-gateway：状态查询、采集许可、远控中继与业务同步
│   ├── broker/                  Mosquitto MQTT 5 + mTLS 与主题 ACL 模板
│   ├── media/                   doso-cloud-media：视频信令与观看会话服务
│   ├── telemetry/               doso-cloud-telemetry：状态历史投递与 ThingsBoard 隔离部署
│   └── console/                 ThingsBoard 定制遥测后台
├── tools/                       运维、开发与测试工具
│   ├── ota-console/             DOSO-OTA管理台（本地 Web 服务 + 单文件 EXE 打包器）
│   ├── deploy/                  doso-ota-ops.py 运维 CLI、云端安装与设备登记脚本
│   ├── ops-tunnel/              443 WSS 反向运维通道安装与离线激活工具
│   └── lab/                     本地全链路模拟联调工具（模拟 Brainstem）
├── docs/                        交接手册、生产运维手册与各模块验收记录
├── 打开DOSO-OTA管理台.bat       Windows 一键启动本地管理台入口
├── Cargo.toml / Cargo.lock      Rust Workspace 统一构建与依赖锁定
└── PROGRESS.md / TESTING.md     开发进度总表与测试验证边界
```

---

## 四、快速上手

### 1. 启动或打包桌面运维管理台（`DOSO-OTA管理台.exe`）
```powershell
# 直接在本地启动管理台（自动读取 %USERPROFILE%\.doso-ota\console.env）
python tools/ota-console/server.py --port 8190

# 运行管理台单元测试
python -m unittest discover -s tools/ota-console -p "test_*.py"

# 打包为独立免环境单文件 EXE（输出至 artifacts/ota-console/DOSO-OTA管理台.exe）
python tools/ota-console/build_exe.py
```

### 2. 编译与运行 Rust 工作区测试
前置依赖：Rust `1.94+`、`protoc`（本地状态模拟链另需 Mosquitto 2.1.x 与 OpenSSL，见 [TESTING.md](TESTING.md)）。工具链版本由仓库根 `rust-toolchain.toml` 固定；Windows 上另有纯 ASCII 路径约束，见 [BUILD.md](BUILD.md) 的「Windows 本地构建与测试」。
```powershell
# 全工作区单元测试
cargo test --workspace --locked

# 构建核心组件
cargo build --locked -p doso-ota -p doso-ota-release -p doso-cloud-link -p doso-cloud-gateway

# 运行本地端到端模拟检查（状态与远控闭环）
cargo run --locked -p lab -- check
cargo run --locked -p lab -- control-check
```

### 3. 交叉编译生产 Linux 二进制（需 `zig` + `cargo-zigbuild`）
```bash
# 云端 OTA 服务端（SWAS x86_64）
cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.31 -p doso-ota-release

# 机器狗端 OTA Agent（RDK S100P / Jetson NX 通用 ARM64）
cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.31 -p doso-ota
```

### 4. 发布新版机器狗固件（全自动）
在 `Kitjesen/brainstem` 仓库推送版本标签即可自动触发阿里云 ECS 编译、发 GitHub Release、传上海私有 OSS、登记云端 OTA 并创建测试灰度：
```bash
git tag v0.0.7-qa.1 && git push origin v0.0.7-qa.1   # qa 测试渠道（推测试环）
git tag v0.0.7      && git push origin v0.0.7        # stable 正式渠道（挂 OSS 防误删）
```

---

## 五、核心接口速查与文档索引

### 关键服务接口
| 服务 | 核心端点 | 用途 |
| :--- | :--- | :--- |
| **OTA 发布中心**（`https://api.dosorobotics.com/ota`） | `GET /health` · `GET/POST /v1/releases` · `POST /v1/rollouts` · `GET /v1/devices` · `GET/POST /v1/apps/android/*` | 固件与 APK 版本登记、灰度编排、设备状态库存与下发（管理接口需 Bearer 鉴权） |
| **云端状态网关**（`doso-cloud-gateway`） | `POST /api/v1/robots/{id}/status` · `PUT /api/v1/robots/{id}/reporting` · `GET /api/v1/robots/{id}/status/latest` | 按需状态查询、短期采集许可设置、最新在线投影读取 |

### 核心文档索引
| 类别 | 文档 | 说明 |
| :--- | :--- | :--- |
| **交接与总览（推荐首读）** | [docs/OTA_REQUIREMENTS_AND_HANDOVER_20261128.md](docs/OTA_REQUIREMENTS_AND_HANDOVER_20261128.md) | **最新 OTA 需求全景、车队/版本快照、SOP、应急排障与交接清单** |
| **OTA 与运维手册** | [docs/OTA_PRODUCTION_RUNBOOK.md](docs/OTA_PRODUCTION_RUNBOOK.md) | OTA 生产部署、密钥托管、灰度熔断与 CLI 运维手册 |
| | [docs/OPS_TUNNEL_ACCEPTANCE_20261126.md](docs/OPS_TUNNEL_ACCEPTANCE_20261126.md) | 443 WSS 反向运维通道部署、验收与端口台账 |
| | [docs/HANDOVER_OTA_AND_ROBOT_20261126.md](docs/HANDOVER_OTA_AND_ROBOT_20261126.md) | 早期全量交接底稿（含域名、证书与历史服务清单） |
| **协议与架构规范** | [ARCHITECTURE.md](ARCHITECTURE.md) · [CONTRACT.md](CONTRACT.md) · [AGENTS.md](AGENTS.md) | 进程边界、状态真源、HTTP/MQTT 协议与代码规范 |
| **专题交付与验收** | [docs/REMOTE_CONTROL_DELIVERY.md](docs/REMOTE_CONTROL_DELIVERY.md) · [docs/GNSS.md](docs/GNSS.md) · [docs/TRACKS.md](docs/TRACKS.md) | 远控接入交付、GPS/GNSS 上报与轨迹地图 |
| | [PROGRESS.md](PROGRESS.md) · [TESTING.md](TESTING.md) · [BUILD.md](BUILD.md) | 历史研发进度流水、测试命令与 Linux 兼容构建说明 |
| | [tools/deploy/README.md](tools/deploy/README.md) · [tools/ops-tunnel/README.md](tools/ops-tunnel/README.md) · [cloud/console/README.md](cloud/console/README.md) | 各子模块独立部署与运行说明 |
