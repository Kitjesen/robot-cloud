# DOSO Unified Platform Architecture & RK3588 Bring-Up Guide

Canonical engineering reference for the DOSO end-to-cloud robotics platform spanning **Voice Gateway**, **Supabase Identity & RBAC**, **OTA Release Control Plane**, **Edge OTA Agent (`doso-ota`)**, **Brainstem & Voice Watchdogs**, **Board Profiles**, **Zero-Touch Factory Provisioning**, and **RK3588 Hardware Bring-Up**.

---

## 1. End-to-Cloud Platform Topology

```mermaid
flowchart LR
    subgraph Cloud["Cloud Control Plane (Shanghai ECS / SWAS + Private OSS)"]
        OSS["Aliyun Private OSS\n(doso-ota-prod-shanghai)\nImmutable .tar.gz / .apk"]
        OtaRel["doso-ota-release (:8140)\nhttps://api.dosorobotics.com/ota\nEd25519 signing, rings, CB, revoke"]
        VoiceGW["doso-voice-gateway (:8150)\nhttps://api.dosorobotics.com/voice\nLLM/ASR/TTS/Realtime + ETag Remote Config\n+ /voice/admin/v1/*"]
        Supa["Supabase\nprivate.voice_device_identities\n/functions/v1/voice-token\n/functions/v1/firmware-ota"]
        Alert["Unified Fleet Watchdog\ncheck-fleet-alerts.py\nWebhook + cooldown dedup"]
    end

    subgraph Robot["Robot Edge Runtime (ARM64 Linux: RDK S100P / RK3588)"]
        BoardProf["/etc/doso/board-profile.json\nBoardProfile + SystemSlotBackend"]
        OtaAgent["doso-ota.service (:13147)\nEd25519 verify, safety gate,\nA/B swap, auto-rollback"]
        Lock["/var/lib/doso-ota/ota-in-progress\nShared OTA Mutex (TTL 900s)"]
        Brainstem["doso-brainstem.service\n:5054 loopback signed /health\n:13146 RO status, CAN/IMU/RT"]
        BsWD["doso-brainstem-watchdog.sh\nOnFailure + timer"]
        Voice["doso-voice.service umbrella\napi :8770 | audio :8780 | mem :8766\nZero vendor keys (LoadCredential)"]
        VoiceWD["doso-voice-watchdog.sh\nCrash-loop rollback"]
    end

    OtaAgent -->|"Poll next-job & report status"| OtaRel
    OtaAgent -->|"Short-lived signed HTTPS Range"| OSS
    OtaAgent -->|"Read board identity & compat"| BoardProf
    OtaAgent -->|"Verify signed /health & hot policy"| Brainstem
    OtaAgent -->|"Verify /api/status ok + version"| Voice
    OtaAgent -.->|"Atomic write during active OTA"| Lock
    BsWD -.->|"Yield if non-stale lock"| Lock
    VoiceWD -.->|"Yield if non-stale lock"| Lock
    Voice -->|"Ed25519 challenge -> short-lived doso1 token"| Supa
    Voice -->|"Bearer doso1 + ETag /v1/config"| VoiceGW
    Alert -->|"Poll /health, /v1/rollouts, /v1/devices"| OtaRel
    Alert -->|"Poll /voice/healthz, /metrics"| VoiceGW
```

### 1.1 Service & Secret Custody Boundary

| Plane | Component | Bind / Endpoint | Secret Custody |
| :--- | :--- | :--- | :--- |
| Cloud | `doso-ota-release` | ECS `127.0.0.1:8140` -> `/ota/` | Holds Ed25519 `release-signing.key.pem`, OSS AK/SK, `DOSO_RELEASE_API_TOKEN` |
| Cloud | `doso-voice-gateway` | ECS `127.0.0.1:8150` -> `/voice/` | Holds all third-party vendor keys (`DASHSCOPE_API_KEY`, Volcengine ASR/TTS, `MOONSHOT_API_KEY`), HMAC token signing keys, `DOSO_VOICE_ADMIN_TOKEN` |
| Cloud | Supabase (`voice-token`, `firmware-ota`) | `https://api.dosorobotics.com/functions/v1/*` | Stores device public keys in `private.voice_device_identities`; issues short-lived HMAC `doso1.<payload>.<sig>` tokens |
| Robot | `doso-ota.service` | `127.0.0.1:13147` | Holds ONLY public keys (`ota-release-signing.pub.pem`, `health-signing.pub.pem`) + robot OTA cloud token |
| Robot | `doso-brainstem.service` | `127.0.0.1:5054` (policy/health), `127.0.0.1:13146` (RO gRPC), `:5052`, `:7447` | Holds ONLY local `/etc/doso/health-signing.key.pem` (`0640`) for `/health` proofs |
| Robot | `doso-voice.service` (`api`/`audio`/`memory`) | `127.0.0.1:8770`, `:8780`, `:8766` | **ZERO vendor API keys.** Mounts `/etc/doso/device-identity.key.pem` read-only in RAM via systemd `LoadCredential=device-signing.key:/etc/doso/device-identity.key.pem` |

> **Hard Security Invariant**: No third-party LLM/ASR/TTS API key (`DASHSCOPE_API_KEY`, `HUOSHAN_ACCESS_TOKEN`, `VOLC_ASR_API_KEY`, `MOONSHOT_API_KEY`, etc.), OSS credential, release-signing private key, or cloud admin token may ever be written to a robot filesystem or committed to Git.

---

## 2. Unified Multi-Component OTA Architecture

`doso-ota` manages the full software stack on a robot through a single signed `ManifestEnvelope` (`payload` + 64-byte Ed25519 `signature`, verified before JSON deserialization).

### 2.1 Supported Artifact Types & Anti-Replay Isolation

| `artifactType` | Target Layout | Activation & Verification | Anti-Replay Sequence File |
| :--- | :--- | :--- | :--- |
| `brainstem_release` | `/opt/doso/{releases,current,last-known-good,previous-good}` | Motion safety gate -> symlink swap -> `systemctl restart doso-brainstem.service` -> signed `:5054/health` + hardware gates | `components/brainstem/last-sequence` |
| `policy_package` | Zero-restart hot-push to Brainstem `:5054/v1/policies/push` | Pre-mutation safety gate (`Grounded && !motor_output_enabled && !low_voltage_lockout`), persisted `previous_slots` | `policies/<slot>/last-sequence` |
| `component_release` (`voice`, `ota`, `cloud-link`, ...) | `/opt/doso/components/<comp>/{releases,current,last-known-good}` | Symlink swap -> restart `systemdUnit` (`doso-voice.service` cascades via `PartOf=`) -> `ComponentHttpHealthCheck` | `components/<comp>/last-sequence` |
| `release_bundle` | Ordered multi-item list (e.g. `brainstem` + `voice` + `policy`) | Downloads & verifies all items up front; switches sequentially; **rolls back previously switched items if any later item fails health check** | `bundle-last-sequence` |

### 2.2 Packaging, ELF & Zero-Secret Guarantees

- **Brainstem (`Kitjesen/brainstem/scripts/package_release.py`)**: deterministic `.tar.gz` with AArch64 ELF validation (`EM_AARCH64=183`), bundled `data/gestures/*`, `release.json`, and pure-LF `SHA256SUMS`.
- **Voice (`Kitjesen/doso-voice/scripts/package_release.py`)**: deterministic `.tar.gz` (sorted entries, `mtime=0`, `uid/gid=0`), static zero-secret guard rejecting any leaked vendor key or private key PEM, `release.json` (`component: "voice"`, `systemdUnit: "doso-voice.service"`, `healthUrl: "http://127.0.0.1:8770/api/status"`), and pure-LF `SHA256SUMS`.
- **Pre-switch ELF check**: `doso-ota` verifies ELF machine architecture before flipping any binary symlink.

### 2.3 Motion Safety Gate & Signed Health Proofs

1. **Pre-switch Motion Interlock**: `doso-ota` queries Brainstem `http://127.0.0.1:5054/health`, verifies the 14-field canonical Ed25519 signature using `DOSO_OTA_HEALTH_VERIFY_KEY`, and blocks switching (`waiting_safe_window`) unless:
   - `motor_output_enabled == false`
   - `cms_state == "grounded"` (or damped/idle safe state)
   - `low_voltage_lockout != true` and `battery_alert != "critical"` and `vbus_min_v >= DOSO_OTA_MIN_VBUS_V` (default `44.0 V`)
2. **Post-boot Hardware Health Gates**: On production robots, `doso-provision.py` enables:
   - `DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE=1` (`online_mask == 0xFFFF` when not in `can_read_only` mode)
   - `DOSO_OTA_REQUIRE_IMU_FRESH=1` (`imu_fresh == true`)

### 2.4 Component HTTP Health & Version Parity Contract

When upgrading `doso-voice` (or any HTTP-checked component), `doso-ota`'s `ComponentHttpHealthCheck` polls `http://127.0.0.1:8770/api/status` and enforces:
- HTTP `2xx` JSON response with `ok == true` (rejecting `ok: false`, `ready: false`, unhealthy `status`, or `modules_fail > 0`).
- Exact SemVer parity between response `version` (leading `v`/`V` normalized) and `manifest.version` (on rollback, checks `last_known_good_version`).
- `doso-voice` resolves `/api/status` `version` in order: `DOSO_VOICE_VERSION` env override -> `release.json` / `manifest.json` in `/opt/doso/components/voice/current/` -> package fallback.
  - **CRITICAL**: Never pin `DOSO_VOICE_VERSION` in `/etc/doso/voice.env` — doing so freezes `/api/status` across upgrades and causes `component_health_version_mismatch` rollbacks. `doso-provision.py --mode verify` explicitly rejects pinned `DOSO_VOICE_VERSION`.

### 2.5 Shared Watchdog OTA-in-Progress Mutex Contract

Both `doso-brainstem-watchdog.sh` and `doso-voice-watchdog.sh` coordinate with `doso-ota` via a shared atomic lockfile so crash-loop watchdogs never race an active OTA restart or rollback:

- **Path**: `DOSO_OTA_LOCK_FILE` (default `/var/lib/doso-ota/ota-in-progress`, permissions `0644` so non-root watchdogs can read it).
- **Schema**:
  ```json
  {
    "jobId": "job-20261204-001",
    "component": "voice",
    "phase": "installing",
    "startedAtMs": 1796340000000
  }
  ```
- **Lifecycle**: Atomically created/updated by `doso-ota` during `installing | rebooting | health_checking | rollback_pending | rolling_back` (and manual rollback); removed on any terminal phase (`succeeded | rolled_back | failed | cancelled | recovery_required`), RAII drop, and agent startup orphan cleanup.
- **Watchdog Yield & Clock-Skew Rule**:
  - Stale TTL: `DOSO_OTA_LOCK_STALE_SEC` (default `900` seconds).
  - Age is computed from `startedAtMs` (fallback to file `mtime` if JSON is unreadable/missing).
  - **Backward NTP/RTC Skew Guard**: If `startedAtMs > now + 60s`, fall back to file `mtime`; if `mtime` is also future-skewed `> now + 60s`, treat the lockfile as stale rather than yielding indefinitely.
  - If `0 <= age < 900s`, the watchdog logs yield and exits `0` without incrementing failure counts or rolling back.

### 2.6 Cloud Circuit Breaker, Kill-Switch & E2E Verification

- **Ring Rollouts & Circuit Breaker**: `doso-ota-release` dispatches staged rollouts (`dev` -> `canary` -> `prod`). When failure count/rate breaches `circuitBreaker` thresholds (e.g. a bad package auto-rolls back on canary), the rollout transitions to `paused_circuit_open` and stops dispatching to subsequent devices.
- **Kill-Switch**: `POST /v1/releases/{id}/pause` defers pre-switch jobs; `POST /v1/releases/{id}/revoke` cancels pre-switch jobs (`terminal: true, phase: "cancelled"`) and falls back `/v1/public/firmware/latest`.
- **Automated E2E Lifecycle Verification**: `tools/deploy/simulate_ota_lifecycle.py` runs real local `doso-ota-release` + `doso-ota` binaries through staged canary rollout -> healthy v1.0.0 bundle -> unhealthy v1.1.0 auto-rollback + circuit breaker trip -> v1.2.0 revoke kill-switch with zero physical robot required.

---

## 3. Board Profile & `SystemSlotBackend` Contract

### 3.1 Canonical `BoardProfile` JSON Schema

Canonical profiles live in `board-profiles/` and are installed onto each robot at `/etc/doso/board-profile.json` (`DOSO_BOARD_PROFILE`). `doso-ota` loads the profile at startup (falling back gracefully to built-in `rdk-s100p` / `rk3588` / `generic-arm64` defaults if absent) and exposes it under `boardProfile` in `doso-ota inspect` and `GET /v1/ota/status`.

| Field | Type | Description | `rdk-s100p` | `rk3588` |
| :--- | :--- | :--- | :--- | :--- |
| `boardId` | `string` | Canonical board identifier | `"rdk-s100p"` | `"rk3588"` |
| `soc` | `string` | SoC family description | `"Horizon RDK S100P"` | `"Rockchip RK3588"` |
| `arch` | `string` | CPU architecture (`uname -m`) | `"aarch64"` | `"aarch64"` |
| `hardwareRevision` | `string` | Exact hardware revision reported to cloud | `"rdk-s100p"` | `"rk3588"` |
| `compatibleHardwareRevisions` | `string[]` | Accepted manifest `hardwareRevision` values | `["rdk-s100p", "arm64-universal"]` | `["rk3588", "arm64-universal"]` |
| `canInterface` | `string` | Primary SocketCAN interface | `"can0"` | `"can0"` |
| `audioDevice` | `string` | Default voice audio front-end device | `"usb-esp32-audio"` | `"usb-esp32-audio"` |
| `systemSlotBackend` | `enum` | OS/userspace slot backend (`userspace-only \| rauc \| uboot-ab`) | `"userspace-only"` | `"userspace-only"` |
| `notes` | `string` | Board bring-up and RT/CAN notes | RDK S100P notes | RK3588 notes |

Canonical files:
- [`board-profiles/rdk-s100p.json`](../board-profiles/rdk-s100p.json)
- [`board-profiles/rk3588.json`](../board-profiles/rk3588.json)

### 3.2 `SystemSlotBackend` Abstraction (`ota/src/system_slot.rs`)

To allow future RK3588 OS-level A/B rootfs/kernel updates without touching cloud manifests, signing, or rollout workflows, `doso-ota` isolates system-slot switching behind the `SystemSlotBackend` trait:

```text
SystemSlotBackend
├── backend_name()        -> "userspace-only" | "rauc" | "uboot-ab"
├── probe_status()        -> active/inactive slot & boot health state
├── stage_system_image()  -> write OS bundle/image to inactive partition
├── activate_slot()       -> mark inactive slot try-next
├── mark_boot_good()      -> commit current slot after post-boot health pass
└── trigger_rollback()    -> revert boot selection to previous good slot
```

- **`userspace-only` (default today)**: Atomic symlink swaps under `/opt/doso/...` for `brainstem`, `voice`, `ota`, and `policy` packages; zero bootloader coupling during bring-up.
- **`rauc` (planned RK3588 OS A/B)**: Plugs RAUC D-Bus/CLI (`rauc install`, `rauc status mark-good`) behind `SystemSlotBackend`.
- **`uboot-ab` (alternative RK3588 OS A/B)**: Plugs `fw_setenv` / U-Boot `bootcount` + `altbootcmd` A/B slot flipping behind `SystemSlotBackend`.

---

## 4. Zero-Touch Factory Provisioning SOP (`tools/provision/doso-provision.py`)

`tools/provision/doso-provision.py` is a zero-dependency Python 3 + `openssl` CLI that replaces manual SSH editing, eliminates leaked vendor keys, and enforces a repeatable factory QC gate.

### Step 1 — On-Robot Provisioning (`--mode robot`)

Run as root on the robot (or with `--root /path/to/rootfs` when staging an offline golden image):

```bash
python3 tools/provision/doso-provision.py \
  --mode robot \
  --board rk3588 \
  --label thunder-rk3588-001 \
  --ring canary \
  --tenant-id fudan_expo \
  --ota-verify-key-src /path/to/release-signing.pub.pem \
  --bundle-out /tmp/thunder-rk3588-001.bundle.json
```

What `--mode robot` guarantees:
1. Installs validated `/etc/doso/board-profile.json` (`0644`).
2. Generates two Ed25519 keypairs if missing — **idempotently preserving existing keys on re-run** (pass `--rotate-keys` only for intentional key rotation):
   - `/etc/doso/device-identity.{key,pub}.pem` (`0640` / `0644`) — cloud/voice identity
   - `/etc/doso/health-signing.{key,pub}.pem` (`0640` / `0644`) — Brainstem `/health` Ed25519 proof
3. Atomically renders `/etc/doso/ota.env`, `/etc/doso/brainstem.env`, and `/etc/doso/voice.env` (`0640`, pure LF):
   - Binds `DOSO_POLICY_ADMIN_LISTEN=127.0.0.1:5054` and `DOSO_OTA_BIND=127.0.0.1:13147` strictly to loopback.
   - Wires `DOSO_OTA_HEALTH_VERIFY_KEY=/etc/doso/health-signing.pub.pem`, `DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE=1`, `DOSO_OTA_REQUIRE_IMU_FRESH=1`, `DOSO_BOARD_PROFILE=/etc/doso/board-profile.json`.
   - Configures `DOSO_CLOUD_MODE=gateway`, `https://api.dosorobotics.com/{ota,voice,functions/v1/voice-token}`, leaves `DOSO_VOICE_VERSION` unset, and embeds **zero vendor API keys**.
4. Emits a **public-key-only** enrollment bundle JSON (`--bundle-out`); refuses to run if private key markers ever appear in bundle output.

### Step 2 — Read-Only Factory QC Gate (`--mode verify`)

```bash
python3 tools/provision/doso-provision.py --mode verify --check-systemd
```

Returns exit code `0` (`{"pass": true, "passedCount": 8, "failedCount": 0, "checks": [...]}`) only when all **8 production readiness invariants** pass:

| # | Check Name | Enforced Invariant |
| :-: | :--- | :--- |
| 1 | `board_profile_valid` | `/etc/doso/board-profile.json` matches schema (`arm64-universal` included) and aligns with `DOSO_BOARD_PROFILE` & `DOSO_HARDWARE_REVISION` in env files |
| 2 | `device_identity_keypair` | Ed25519 keypair exists, pub matches priv, POSIX mode has no world/group-write bits |
| 3 | `health_signing_keypair` | Ed25519 keypair exists, pub matches priv, POSIX mode has no world/group-write bits |
| 4 | `zero_vendor_keys` | Zero forbidden vendor keys (`DASHSCOPE_API_KEY`, `HUOSHAN_ACCESS_TOKEN`, `sk-*`, runtime `dashscope.env`/`huoshan.env`) and no pinned `DOSO_VOICE_VERSION` |
| 5 | `policy_admin_loopback_bind` | `DOSO_POLICY_ADMIN_LISTEN` bound to loopback `:5054`; `DOSO_OTA_BIND` bound to loopback |
| 6 | `health_verify_key_wired` | `DOSO_OTA_HEALTH_VERIFY_KEY` matches `health-signing.pub.pem`, `DOSO_HEALTH_SIGNING_KEY` present, `DOSO_OTA_REQUIRE_ALL_MOTORS_ONLINE=1`, `DOSO_OTA_REQUIRE_IMU_FRESH=1`, `DOSO_OTA_VERIFY_KEY` configured |
| 7 | `gateway_and_identity_wired` | Consistent `DOSO_DEVICE_ID` across `ota.env`/`brainstem.env`/`voice.env`, `DOSO_CLOUD_MODE=gateway`, valid HTTPS gateway/token/OTA URLs |
| 8 | `systemd_and_watchdogs` | (With `--check-systemd`) Required units exist (`doso-ota`, `doso-brainstem` with `OnFailure=doso-brainstem-watchdog.service`, `doso-brainstem-watchdog`, `doso-voice`) and watchdog `.sh` files use pure LF |

### Step 3 — Cloud Fleet Enrollment (`--mode cloud-enroll`)

Transfer ONLY the public `*.bundle.json` off the robot to the ops/factory station. Preview first with `--dry-run`, then enroll:

```bash
# 1. Dry-run preview (zero mutations, zero tokens required)
python3 tools/provision/doso-provision.py \
  --mode cloud-enroll \
  --bundle /tmp/thunder-rk3588-001.bundle.json \
  --dry-run

# 2. Live enrollment (reads Bearer tokens strictly from env)
export DOSO_RELEASE_API_TOKEN="<ota-release-token>"
export DOSO_VOICE_ADMIN_TOKEN="<voice-gateway-admin-token>"

python3 tools/provision/doso-provision.py \
  --mode cloud-enroll \
  --bundle /tmp/thunder-rk3588-001.bundle.json \
  --sql-out /tmp/thunder-rk3588-001.voice-identity.sql
```

Wire contracts executed by `--mode cloud-enroll`:
1. **`doso-ota-release`**: `PUT https://api.dosorobotics.com/ota/v1/devices/{device_id}` with `Authorization: Bearer $DOSO_RELEASE_API_TOKEN` and body `{"model","hardwareRevision","enabled":true,"ring","tags"}`.
2. **Supabase Voice Identity**: Renders idempotent `INSERT INTO private.voice_device_identities (...) ON CONFLICT (device_id) DO UPDATE ...` SQL (`--sql-out`, matching `tools/deploy/enroll-voice-device.sh`) and optionally POSTs to `--voice-identity-api-url`.
3. **`doso-voice-gateway` Tenant Mapping**: `PUT https://api.dosorobotics.com/voice/admin/v1/devices/{device_id}/tenant` with `Authorization: Bearer $DOSO_VOICE_ADMIN_TOKEN` and body `{"tenant_id": "<tenant_id>"}` (atomically snapshots `remote-config.json`, refreshes in-memory cache immediately, and supports instant rollback via `POST /voice/admin/v1/config/rollback`).

---

## 5. RK3588 Hardware Bring-Up Checklist

### 5.1 What Stays 100% Unchanged vs What Changes on RK3588

| Layer | Status on RK3588 | Details |
| :--- | :--- | :--- |
| Cloud Control Plane (`doso-ota-release`, `doso-voice-gateway`, Supabase, Private OSS, Alert Watchdog) | **100% Unchanged** | Zero cloud code changes; RK3588 registers with `hardwareRevision: "rk3588"` and receives `arm64-universal` or `rk3588` releases |
| Signing, Auth & Security Model | **100% Unchanged** | Same Ed25519 manifest verify, signed 14-field `/health`, Ed25519 `voice-token` challenge-exchange, zero vendor keys, `:5054` loopback bind |
| Userspace ARM64 Binaries (`doso-ota`, `doso-brainstem`, `doso-voice`) | **100% Unchanged** | `aarch64-unknown-linux-gnu.2.31` cross-builds (`arm64-universal`) run directly on RK3588 Ubuntu 22.04/24.04 ARM64 without recompilation |
| OTA State Machine, Safety Gates & Watchdog Mutex | **100% Unchanged** | Same `waiting_safe_window`, `ComponentHttpHealthCheck` `:8770/api/status`, `/var/lib/doso-ota/ota-in-progress` mutex, partial bundle rollback |
| Board Identity & Profile | **Changes** | Provision with `--board rk3588` -> installs `board-profiles/rk3588.json` (`hardwareRevision: "rk3588"`, `compatibleHardwareRevisions: ["rk3588", "arm64-universal"]`) |
| BSP, Kernel & SocketCAN Transport | **Changes** | RK3588 Linux BSP/DTB (PREEMPT_RT or low-latency kernel); map physical 4-channel CAN (`can0..can3`) via RK3588 native CAN-FD / SPI MCP2518FD / USB-CAN and verify bitrate/txqueuelen |
| RT CPU Affinity & IRQ Isolation | **Changes** | RK3588 big.LITTLE topology (4x A55 cores `0..3` + 4x A76 big cores `4..7`): pin `DOSO_RT_CPUS=6,7` (default set by `doso-provision.py --board rk3588`) and bind CAN/IMU IRQs away from auxiliary cores `0..3` |
| Sensor udev Rules & Audio Routing | **Changes** | Update udev symlinks (`/dev/imu`, `/dev/yunzhuo`) for RK3588 USB/UART bus paths; confirm ESP32 USB audio enumeration (`usb-esp32-audio`) or onboard I2S codec fallback |
| Future OS-Level A/B Rootfs | **Optional Phase 2** | Flip `systemSlotBackend` in `board-profile.json` from `"userspace-only"` to `"rauc"` or `"uboot-ab"` once RK3588 dual-rootfs partition table & bootloader script are finalized |

### 5.2 Ordered RK3588 Bring-Up Verification Checklist

#### Phase 0 — OS, Kernel & Runtime Prerequisites
- [ ] Flash Ubuntu 22.04/24.04 ARM64 (`aarch64`, `glibc >= 2.31`) on RK3588 with `systemd`, `openssl`, `python3`, `can-utils`, and `libonnxruntime.so` installed.
- [ ] Verify clock sync (`timedatectl status` -> NTP synchronized) and create service user `sunrise` + directories `/opt/doso/{releases,components,data,bin}`, `/ota/staging`, `/var/lib/doso-ota`, `/run/doso` (`tmpfiles.d`).
- [ ] Confirm CPU topology (`lscpu -e`) matches A55 `0..3` + A76 `4..7` and verify RT scheduling limits (`LimitRTPRIO=95`, `LimitMEMLOCK=infinity`) + IRQ tuning for `DOSO_RT_CPUS=6,7`.

#### Phase 1 — Hardware Buses, CAN, IMU & Audio
- [ ] Bring up 4-channel SocketCAN (`can0`=FR, `can1`=RR, `can2`=FL, `can3`=RL) at target bitrate (`ip -details link show can0..can3`) with zero bus-off/error frames under 5-minute soak.
- [ ] Install RK3588 udev rules and verify stable symlinks `/dev/imu` and `/dev/yunzhuo` across reboots.
- [ ] Confirm ESP32 USB audio link (`lsusb`, `:8780/health` `usb_connected: true`) and speaker/mic loopback quality.
- [ ] Verify Brainstem bench bring-up with `THUNDER_ALLOW_MOTOR_ENABLE=false`: confirm `127.0.0.1:5054/health` returns `online_mask == 0xFFFF`, `imu_fresh == true`, valid `vbus_min_v`, and RT loop jitter within budget (`max_tick_us < 2000`).

#### Phase 2 — Zero-Touch Provisioning & Factory QC Gate
- [ ] Run `doso-provision.py --mode robot --board rk3588 --ring canary --tenant-id <tenant> --ota-verify-key-src <release-signing.pub.pem> --bundle-out /tmp/rk3588.bundle.json`.
- [ ] Install systemd units (`doso-ota`, `doso-brainstem` with `OnFailure=doso-brainstem-watchdog.service`, `doso-brainstem-watchdog.{service,timer}`, `doso-voice*` with `LoadCredential=device-signing.key:/etc/doso/device-identity.key.pem`) and pure-LF watchdog scripts.
- [ ] Run `doso-provision.py --mode verify --check-systemd` and archive the `"pass": true` (8/8) JSON QC report.

#### Phase 3 — Cloud Enrollment & End-to-End Voice/OTA Validation
- [ ] Run `doso-provision.py --mode cloud-enroll --bundle /tmp/rk3588.bundle.json --sql-out /tmp/rk3588.sql` (`--dry-run` first, then live) and apply `/tmp/rk3588.sql` to Supabase `private.voice_device_identities`.
- [ ] Confirm `doso-ota inspect` and `GET http://127.0.0.1:13147/v1/ota/status` report `boardProfile.boardId == "rk3588"` and valid Ed25519-verified Brainstem health proof.
- [ ] Confirm `GET http://127.0.0.1:8770/api/status` reports `ok: true`, `cloud.mode: "gateway"`, `cloud.zero_vendor_keys: true`, `cloud.gateway_active: true`, and exact `version` from `release.json`, and complete a live voice dialogue turn through `doso-voice-gateway`.
- [ ] Execute one canary `arm64-universal` `release_bundle` OTA (`brainstem` + `voice`) and one deliberate bad-package auto-rollback test on bench (motors disarmed), verifying `doso-ota` rolls back cleanly to `last-known-good` and watchdogs yield properly while `/var/lib/doso-ota/ota-in-progress` is held.

#### Phase 4 — Physical Motion Safety Sign-Off
- [ ] Suspend robot safely, verify emergency stop & `cms_state` transitions, flip `THUNDER_ALLOW_MOTOR_ENABLE=true` only after bench checks pass.
- [ ] Confirm `doso-ota` holds `waiting_safe_window` while motors are enabled and only switches after robot is grounded and disarmed.
- [ ] Promote device from `ring=canary` to `ring=prod` via `PUT /v1/devices/{device_id}` once soak testing completes.
