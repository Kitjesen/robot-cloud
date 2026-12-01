(() => {
  const STATE = {
    view: "devices",
    overview: null,
    localArtifacts: { apks: [], robotFiles: [] },
    pubSourceMode: "local_dir",
    pubUpload: null,
    pubReleaseIdTouched: false,
    apkSourceMode: "upload",
    apkUpload: null,
    apkLocalPath: "",
    pollTimer: null,
    editingDeviceId: null,
    opsMode: "tunnel",
    opsTab: "control",
    opsTunnels: [],
    opsQuickDirs: [],
    opsPath: "/opt/doso",
    opsConnected: false,
    fleetFilter: "all",
    showSimulated: false,
    selectedDevices: new Set(),
    jobsFilter: "all",
    detailDeviceId: null,
    accountsLoaded: false,
    accounts: [],
    cloudTab: "server",
    cloudLoaded: false,
    cloudStatus: null,
    cloudLogTarget: null,
    ossLoaded: false,
    ossData: null,
    ossFilter: "all",
    ossSourceMode: "upload",
    ossUpload: null,
    ossLocalPath: "",
    ossSelectedName: "",
    ossKeyTouched: false,
    ghReleases: [],
    ghRepoLoaded: "",
    cloudPath: "/opt/doso",
    cloudFilesLoaded: false,
    cloudQuickDirs: [],
    cloudShellCwd: "/home/admin",
    cloudShellHistory: [],
    cloudShellHistIdx: -1,
    fileEditScope: "robot",
    pushPreflight: null,
  };

  const VIEW_META = {
    devices: { title: "车队总览", cta: "发布固件" },
    jobs: { title: "版本发版", cta: "发布固件" },
    releases: { title: "版本发版", cta: "发布固件" },
    rollouts: { title: "版本发版", cta: "手动推送" },
    android: { title: "版本发版", cta: null },
    ops: { title: "机载运维", cta: null },
    cloud: { title: "云端与 OSS", cta: "上传文件" },
    accounts: { title: "账号权限", cta: null },
    settings: { title: "系统配置", cta: null },
  };
  const RELEASE_HUB_VIEWS = new Set(["releases", "jobs", "rollouts", "android"]);

  const ARTIFACT_LABELS = {
    brainstem_release: "核心固件",
    policy_package: "运动策略",
    component_release: "独立组件",
    release_bundle: "整机组合包",
  };

  const PHASE_MAP = {
    scheduled: { label: "已调度", pct: 15, cls: "badge-info" },
    downloading: { label: "下载中", pct: 35, cls: "badge-info" },
    verifying: { label: "校验中", pct: 48, cls: "badge-info" },
    waiting_safe_window: { label: "等待安全窗", pct: 55, cls: "badge-warn" },
    installing: { label: "安装中", pct: 72, cls: "badge-info" },
    rebooting: { label: "重启中", pct: 85, cls: "badge-info" },
    health_checking: { label: "健康检查", pct: 92, cls: "badge-info" },
    rollback_pending: { label: "准备回滚", pct: 90, cls: "badge-warn" },
    rolling_back: { label: "回滚中", pct: 95, cls: "badge-warn" },
    succeeded: { label: "已完成", pct: 100, cls: "badge-ok" },
    failed: { label: "失败", pct: 100, cls: "badge-err" },
    rolled_back: { label: "已回滚", pct: 100, cls: "badge-err" },
    recovery_required: { label: "恢复锁定", pct: 100, cls: "badge-err" },
    cancelled: { label: "已取消", pct: 100, cls: "badge-neutral" },
  };

  const ROLLOUT_STATUS_MAP = {
    active: { label: "进行中", cls: "badge-info" },
    paused_manual: { label: "已暂停", cls: "badge-warn" },
    paused_circuit_open: { label: "熔断暂停", cls: "badge-err" },
    completed: { label: "已完成", cls: "badge-ok" },
    aborted: { label: "已中止", cls: "badge-neutral" },
  };

  const CANCELLABLE_PHASES = new Set(["scheduled", "downloading", "verifying", "waiting_safe_window"]);
  const ACTIVE_PHASES = new Set([
    "scheduled",
    "downloading",
    "verifying",
    "waiting_safe_window",
    "installing",
    "rebooting",
    "health_checking",
    "rollback_pending",
    "rolling_back",
  ]);
  const TERMINAL_PHASES = new Set([
    "succeeded",
    "failed",
    "rolled_back",
    "recovery_required",
    "cancelled",
  ]);

  const $ = (id) => document.getElementById(id);

  function esc(str) {
    return String(str ?? "")
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;")
      .replaceAll("'", "&#39;");
  }

  function formatBytes(bytes) {
    const n = Number(bytes || 0);
    if (n <= 0) return "—";
    if (n < 1024) return `${n} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
    if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
    return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  }

  function formatAge(ms) {
    if (ms === null || ms === undefined) return "—";
    const s = Math.floor(Number(ms) / 1000);
    if (s < 60) return `${s} 秒前`;
    if (s < 3600) return `${Math.floor(s / 60)} 分钟前`;
    if (s < 86400) return `${Math.floor(s / 3600)} 小时前`;
    return `${Math.floor(s / 86400)} 天前`;
  }

  function formatTime(ms) {
    if (!ms) return "—";
    const d = new Date(Number(ms));
    const pad = (v) => String(v).padStart(2, "0");
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }

  function toast(message, kind = "info") {
    const stack = $("toast-stack");
    const el = document.createElement("div");
    el.className = `toast ${kind === "err" ? "toast-err" : kind === "ok" ? "toast-ok" : ""}`;
    el.textContent = message;
    stack.appendChild(el);
    setTimeout(() => el.remove(), kind === "err" ? 5500 : 3200);
  }

  async function apiFetch(path, options = {}) {
    const headers = Object.assign({ "X-DOSO-Console": "1" }, options.headers || {});
    if (options.json !== undefined) {
      headers["Content-Type"] = "application/json";
    }
    const resp = await fetch(path, {
      method: options.method || (options.json !== undefined ? "POST" : "GET"),
      headers,
      body: options.json !== undefined ? JSON.stringify(options.json) : options.body,
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      throw new Error(data.error || `请求失败 (${resp.status})`);
    }
    return data;
  }

  async function uploadRawFile(file, onMetaEl) {
    if (onMetaEl) onMetaEl.textContent = `正在上传 ${file.name} (${formatBytes(file.size)})…`;
    const resp = await fetch("/api/uploads", {
      method: "POST",
      headers: {
        "X-DOSO-Console": "1",
        "X-Upload-Filename": encodeURIComponent(file.name),
      },
      body: file,
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      throw new Error(data.error || `上传失败 (${resp.status})`);
    }
    return data;
  }

  function renderSteps(container, steps, extraText = "") {
    if (!steps || !steps.length) {
      container.classList.add("hidden");
      return;
    }
    const STEP_LABELS = {
      download: "拉取产物",
      package: "打包校验",
      upload: "上传存储",
      register: "云端登记",
      dispatch: "下发任务",
      publish: "发布版本",
      verify: "接口校验",
    };
    const STATUS_BADGE = {
      ok: `<span class="badge badge-ok">完成</span>`,
      pending: `<span class="badge badge-warn">待完成</span>`,
      dry_run: `<span class="badge badge-info">预检</span>`,
      skipped: `<span class="badge badge-neutral">跳过</span>`,
    };
    const rows = steps
      .map(
        (s) =>
          `<div class="step-row">${STATUS_BADGE[s.status] || ""}<strong>${esc(
            STEP_LABELS[s.step] || s.step
          )}</strong><span class="sub-line">${esc(s.detail || "")}</span></div>`
      )
      .join("");
    container.innerHTML = rows + (extraText ? `<div class="sub-line" style="margin-top:6px">${esc(extraText)}</div>` : "");
    container.classList.remove("hidden");
  }

  function syncConfigBannerVisibility() {
    const banner = $("config-banner");
    const shouldShow = banner.dataset.active === "1" && STATE.view !== "settings";
    banner.classList.toggle("hidden", !shouldShow);
  }

  function setView(viewName) {
    STATE.view = viewName;
    const isReleaseHub = RELEASE_HUB_VIEWS.has(viewName);
    const activeNav = isReleaseHub ? "releases" : viewName;
    document.querySelectorAll(".nav-item").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.view === activeNav);
    });
    const hubBar = $("release-hub-tabs");
    if (hubBar) {
      hubBar.classList.toggle("hidden", !isReleaseHub);
      document.querySelectorAll("#release-hub-tabs .hub-tab").forEach((t) => {
        t.classList.toggle("active", t.dataset.releaseTab === viewName);
      });
    }
    document.querySelectorAll(".view").forEach((sec) => {
      sec.classList.toggle("active", sec.id === `view-${viewName}`);
    });
    const meta = VIEW_META[viewName] || VIEW_META.devices;
    $("page-title").textContent = meta.title;
    const cta = $("btn-primary-cta");
    if (meta.cta) {
      cta.textContent = meta.cta;
      cta.classList.remove("hidden");
    } else {
      cta.classList.add("hidden");
    }
    syncConfigBannerVisibility();
    $("sidebar").classList.remove("open");
    if (viewName === "ops" && !STATE.opsTunnels.length) {
      scanOpsTunnels(true);
    }
    if (viewName === "accounts" && !STATE.accountsLoaded) {
      loadAccounts(true);
    }
    if (viewName === "cloud") {
      if (STATE.cloudTab === "server" && !STATE.cloudLoaded) {
        loadCloudServerStatus(true);
      } else if (STATE.cloudTab === "files" && !STATE.cloudFilesLoaded) {
        loadCloudFiles(STATE.cloudPath);
      } else if (STATE.cloudTab === "oss" && !STATE.ossLoaded) {
        loadOssObjects(true);
      }
    }
  }

  function openDrawer(id) {
    $(id).classList.remove("hidden");
  }

  function closeDrawer(id) {
    $(id).classList.add("hidden");
  }

  function isDeviceRecoveryRequired(dev) {
    const st = dev?.otaStatus || {};
    const localJob = dev?.localJob || st.localJob || null;
    if (String(localJob?.phase || "") === "recovery_required") return true;
    const latestJob = dev?.latestJob || null;
    if (String(latestJob?.phase || "") !== "recovery_required") return false;
    const hasP0Hb = Boolean(st.agentVersion) || Boolean(st.safety && typeof st.safety === "object");
    const hbTs = Number(st.reportedAtMs || 0);
    const jobTs = Number(latestJob?.updatedAtMs || latestJob?.createdAtMs || 0);
    if (hasP0Hb && jobTs > 0 && hbTs > jobTs) return false;
    return true;
  }

  function getDevicePreflight(dev) {
    if (dev?.preflight && typeof dev.preflight === "object") {
      return dev.preflight;
    }
    const st = dev?.otaStatus || {};
    const safety = dev?.safety || st.safety || {};
    const localJob = dev?.localJob || st.localJob || {};
    const tel = dev?.telemetry || {};
    const otaOnline = Boolean(dev?.otaOnline);
    const motorEnabled = safety.motorOutputEnabled ?? tel.motorOutputEnabled ?? null;
    const rawCms = String(safety.cmsState || tel.cmsState || "").replace(/^CMS_STATE_KIND_/i, "").trim().toLowerCase();
    const vbusMinV = typeof safety.vbusMinV === "number" ? safety.vbusMinV : null;
    const batteryPercent = typeof safety.batteryPercent === "number" ? safety.batteryPercent : null;
    const localPhase = String(localJob.phase || "");
    const activePhase = String(dev?.activeJob?.phase || "");
    const recoveryRequired = isDeviceRecoveryRequired(dev);
    const hasActiveJob = ACTIVE_PHASES.has(localPhase) || ACTIVE_PHASES.has(activePhase);

    const blockers = [];
    const warnings = [];
    if (recoveryRequired) blockers.push({ code: "recovery_required", level: "blocker", label: "恢复锁定" });
    if (motorEnabled === true) blockers.push({ code: "motor_enabled", level: "blocker", label: "电机使能" });
    if (rawCms && rawCms !== "grounded") blockers.push({ code: "unsafe_pose", level: "blocker", label: "未趴伏" });
    if (vbusMinV !== null && vbusMinV > 0 && vbusMinV < 44.0) blockers.push({ code: "low_vbus", level: "blocker", label: `欠压 ${vbusMinV.toFixed(1)}V` });
    if (batteryPercent !== null && batteryPercent < 20) blockers.push({ code: "low_battery", level: "blocker", label: `低电量 ${batteryPercent}%` });

    if (!otaOnline) warnings.push({ code: "ota_offline", level: "warn", label: "心跳离线" });
    if (otaOnline && st.brainstemReady === false) warnings.push({ code: "brainstem_not_ready", level: "warn", label: "主控未就绪" });
    if (hasActiveJob) warnings.push({ code: "job_in_progress", level: "warn", label: "任务进行中" });
    if (otaOnline && safety.imuFresh === false) warnings.push({ code: "imu_stale", level: "warn", label: "姿态过期" });

    return {
      status: blockers.length ? "blocked" : warnings.length ? "warn" : "ok",
      safe: blockers.length === 0,
      ready: blockers.length === 0 && warnings.length === 0,
      recoveryRequired,
      motorOutputEnabled: motorEnabled,
      cmsState: rawCms || null,
      vbusMinV,
      batteryPercent,
      onlineMask: typeof safety.onlineMask === "number" ? safety.onlineMask : null,
      imuFresh: typeof safety.imuFresh === "boolean" ? safety.imuFresh : null,
      brainstemReady: typeof st.brainstemReady === "boolean" ? st.brainstemReady : null,
      otaOnline,
      localJobPhase: localPhase || null,
      localJobOrigin: localJob.origin || null,
      localJobReleaseId: localJob.releaseId || null,
      localJobError: localJob.error || null,
      blockers,
      warnings,
      issues: [...blockers, ...warnings],
    };
  }

  function renderDispatchModeBadges(ov) {
    const mode = ov?.rolloutAutoDispatch;
    const isOff = mode === false;
    const isOn = mode === true;
    const topBadge = $("dispatch-mode-badge");
    if (topBadge) {
      topBadge.classList.toggle("hidden", !isOff);
      topBadge.textContent = "手动推送模式";
    }
    const roBadge = $("rollout-dispatch-badge");
    if (roBadge) {
      if (isOff) {
        roBadge.className = "badge badge-warn";
        roBadge.textContent = "自动灰度已关闭";
      } else if (isOn) {
        roBadge.className = "badge badge-ok";
        roBadge.textContent = "自动灰度已开启";
      } else {
        roBadge.className = "badge badge-warn hidden";
      }
    }
    $("pub-rollout-off-badge")?.classList.toggle("hidden", !isOff);
    $("ro-drawer-mode-badge")?.classList.toggle("hidden", !isOff);
  }

  async function sendClearRecoveryCommand(deviceId, triggerBtn = null) {
    const cleanId = String(deviceId || "").trim();
    if (!cleanId) return;
    if (!window.confirm("确认下发「解除恢复锁定」指令？")) return;
    if (triggerBtn) triggerBtn.disabled = true;
    try {
      await apiFetch(`/api/devices/${encodeURIComponent(cleanId)}/commands`, {
        method: "POST",
        json: { kind: "clear_recovery" },
      });
      toast("已下发解除恢复锁定指令", "ok");
      if (STATE.detailDeviceId === cleanId) {
        await loadDeviceCommands(cleanId);
      }
      await refreshAll(true);
    } catch (err) {
      toast(err.message, "err");
    } finally {
      if (triggerBtn) triggerBtn.disabled = false;
    }
  }

  function mergeFleetDevices(ov) {
    if (Array.isArray(ov?.fleet) && ov.fleet.length) {
      return ov.fleet;
    }
    const statusMap = new Map();
    for (const st of ov?.devices || []) {
      statusMap.set(st.deviceId, st);
    }
    const merged = [];
    const seen = new Set();
    for (const reg of ov?.registeredDevices || []) {
      seen.add(reg.deviceId);
      const st = statusMap.get(reg.deviceId);
      const online = st && st.lastSeenAgeMs !== null && st.lastSeenAgeMs !== undefined && st.lastSeenAgeMs <= 120000;
      const localJob = st?.localJob || null;
      const entry = {
        deviceId: reg.deviceId,
        displayName: reg.deviceId.slice(0, 8),
        serialNumber: "",
        ownerEmail: "",
        isSimulated: false,
        inInventory: false,
        otaRegistered: true,
        model: reg.model,
        hardwareRevision: reg.hardwareRevision,
        ring: reg.ring || "prod",
        enabled: reg.enabled !== false,
        tags: reg.tags || [],
        otaOnline: Boolean(online),
        otaStatus: st || null,
        agentVersion: st?.agentVersion || null,
        agentGitSha: st?.agentGitSha || null,
        safety: st?.safety || null,
        localJob,
        recoveryRequired: localJob?.phase === "recovery_required",
        cloudReachable: false,
        tunnelPort: null,
        healthLevel: online ? "ok" : "offline",
        anomalies: [],
        hasAnomaly: false,
        recentJobs: [],
      };
      entry.preflight = getDevicePreflight(entry);
      merged.push(entry);
    }
    for (const st of ov?.devices || []) {
      if (!seen.has(st.deviceId)) {
        const localJob = st?.localJob || null;
        const entry = {
          deviceId: st.deviceId,
          displayName: st.deviceId.slice(0, 8),
          serialNumber: "",
          ownerEmail: "",
          isSimulated: false,
          inInventory: false,
          otaRegistered: false,
          model: "",
          hardwareRevision: "",
          ring: "prod",
          enabled: true,
          tags: [],
          otaOnline: true,
          otaStatus: st,
          agentVersion: st?.agentVersion || null,
          agentGitSha: st?.agentGitSha || null,
          safety: st?.safety || null,
          localJob,
          recoveryRequired: localJob?.phase === "recovery_required",
          cloudReachable: false,
          tunnelPort: null,
          healthLevel: "ok",
          anomalies: [],
          hasAnomaly: false,
          recentJobs: [],
        };
        entry.preflight = getDevicePreflight(entry);
        merged.push(entry);
      }
    }
    return merged;
  }

  function renderConnectionStatus(ov) {
    const dot = $("conn-dot");
    const label = $("conn-label");
    const banner = $("config-banner");
    const bannerText = $("config-banner-text");

    if (!ov.cloudReachable) {
      dot.className = "dot dot-err";
      label.textContent = "云端离线";
      bannerText.textContent = ov.warnings?.[0] || "无法连接云端服务";
      banner.dataset.active = "1";
      syncConfigBannerVisibility();
      return;
    }
    if (!ov.config?.tokenConfigured) {
      dot.className = "dot dot-warn";
      label.textContent = "待配置令牌";
      bannerText.textContent = "尚未配置云端发布令牌";
      banner.dataset.active = "1";
      syncConfigBannerVisibility();
      return;
    }
    if (!ov.authOk) {
      dot.className = "dot dot-err";
      label.textContent = "鉴权失败";
      bannerText.textContent = ov.warnings?.[0] || "访问令牌无效";
      banner.dataset.active = "1";
      syncConfigBannerVisibility();
      return;
    }
    dot.className = "dot dot-ok";
    label.textContent = "云端在线";
    banner.dataset.active = "0";
    syncConfigBannerVisibility();
  }

  function renderMetrics(ov) {
    const fleet = mergeFleetDevices(ov);
    const real = fleet.filter((d) => !d.isSimulated);
    const sum = ov.fleetSummary || {};
    const releases = ov.releases || [];
    const rollouts = ov.rollouts || [];
    const jobs = ov.jobs || ov.trackedJobs || [];
    const totalReal = sum.totalReal ?? real.length;
    const onlineCount = sum.onlineCount ?? real.filter((d) => d.otaOnline || d.cloudReachable || d.tunnelPort).length;
    const anomalyCount = sum.anomalyCount ?? real.filter((d) => d.hasAnomaly).length;
    const tunnelCount = sum.tunnelCount ?? (ov.tunnelPorts || []).length;

    $("stat-devices").textContent = String(totalReal);
    $("stat-online").textContent = String(onlineCount);
    $("stat-anomalies").textContent = String(anomalyCount);
    $("stat-anomalies").classList.toggle("metric-value-err", anomalyCount > 0);
    $("stat-tunnels").textContent = String(tunnelCount);

    $("nav-count-devices").textContent = String(totalReal);
    const navAlert = $("nav-alert-devices");
    if (anomalyCount > 0) {
      navAlert.textContent = String(anomalyCount);
      navAlert.classList.remove("hidden");
    } else {
      navAlert.classList.add("hidden");
    }
    const attentionJobs = jobs.filter(
      (j) => ACTIVE_PHASES.has(j.phase) || j.phase === "failed" || j.phase === "rolled_back" || j.phase === "recovery_required"
    ).length;
    if ($("tab-count-jobs")) $("tab-count-jobs").textContent = String(attentionJobs || jobs.length);
    if ($("nav-count-releases")) $("nav-count-releases").textContent = String(releases.length);
    if ($("tab-count-rollouts")) $("tab-count-rollouts").textContent = String(rollouts.length);

    // Sync batch release selector
    const batchSel = $("batch-release-select");
    if (batchSel) {
      const prev = batchSel.value;
      const sorted = [...releases].sort((a, b) => Number(b.sequence || 0) - Number(a.sequence || 0));
      batchSel.innerHTML = sorted.length
        ? sorted
            .map((r) => `<option value="${esc(r.releaseId)}">${esc(r.releaseId)} (${esc(r.channel)})</option>`)
            .join("")
        : `<option value="">暂无可用版本</option>`;
      if (prev && sorted.some((r) => r.releaseId === prev)) batchSel.value = prev;
    }
  }

  function renderTrackedJobs(jobs) {
    const block = $("active-jobs-block");
    const list = $("job-list");
    if (!jobs || !jobs.length) {
      block.classList.add("hidden");
      list.innerHTML = "";
      return;
    }
    block.classList.remove("hidden");
    list.innerHTML = jobs
      .map((j) => {
        const info = PHASE_MAP[j.phase] || { label: j.phase, pct: 20, cls: "badge-neutral" };
        const canCancel = CANCELLABLE_PHASES.has(j.phase);
        return `
          <div class="job-card">
            <div class="job-meta">
              <div class="job-title">
                <span class="mono">${esc(j.deviceId)}</span>
                <span class="badge ${info.cls}">${esc(info.label)}</span>
              </div>
              <div class="sub-line">版本 <span class="mono">${esc(j.releaseId)}</span>${
                j.bytesDownloaded ? ` · 已下载 ${formatBytes(j.bytesDownloaded)}` : ""
              }${j.message ? ` · ${esc(j.message)}` : ""}</div>
            </div>
            <div style="display:flex;align-items:center;gap:12px;">
              <div class="progress-track"><div class="progress-fill" style="width:${info.pct}%"></div></div>
              ${
                j.phase === "recovery_required"
                  ? `<button class="btn btn-sm btn-danger" data-clear-recovery-dev="${esc(j.deviceId)}" type="button">解除恢复锁定</button>`
                  : ""
              }
              ${
                canCancel
                  ? `<button class="btn btn-sm btn-danger" data-cancel-job="${esc(j.jobId)}" data-cancel-dev="${esc(
                      j.deviceId
                    )}" type="button">取消</button>`
                  : ""
              }
            </div>
          </div>`;
      })
      .join("");
  }

  function healthBadgeHtml(d) {
    if (!d.enabled) return `<span class="badge badge-err">已停用</span>`;
    if (d.healthLevel === "critical") return `<span class="badge badge-err"><span class="dot dot-err"></span>严重异常</span>`;
    if (d.healthLevel === "warn") return `<span class="badge badge-warn"><span class="dot dot-warn"></span>存在告警</span>`;
    if (d.healthLevel === "ok") return `<span class="badge badge-ok"><span class="dot dot-ok"></span>运行正常</span>`;
    return `<span class="badge badge-neutral"><span class="dot dot-neutral"></span>离线</span>`;
  }

  function syncBatchBar() {
    const count = STATE.selectedDevices.size;
    $("batch-count-label").textContent = `已选 ${count} 台`;
    $("batch-bar").classList.toggle("hidden", count === 0);
    const pfWrap = $("batch-preflight-summary");
    const skipWrap = $("batch-skip-unsafe-wrap");
    if (!pfWrap || count === 0) {
      if (pfWrap) pfWrap.innerHTML = "";
      skipWrap?.classList.add("hidden");
      return;
    }
    const fleetMap = new Map(mergeFleetDevices(STATE.overview).map((d) => [d.deviceId, d]));
    const blocked = [];
    const warned = [];
    for (const did of STATE.selectedDevices) {
      const dev = fleetMap.get(did);
      const pf = getDevicePreflight(dev || { deviceId: did, otaOnline: false });
      if (pf.status === "blocked") {
        blocked.push({
          name: dev?.displayName || did.slice(0, 8),
          reasons: (pf.blockers || []).map((b) => b.label).join("、"),
        });
      } else if (pf.status === "warn") {
        warned.push(dev?.displayName || did.slice(0, 8));
      }
    }
    if (blocked.length) {
      const preview = blocked
        .slice(0, 2)
        .map((x) => `${x.name}: ${x.reasons}`)
        .join("；");
      pfWrap.innerHTML = `<span class="badge badge-err">风险 ${blocked.length} 台</span><span class="sub-line">${esc(preview)}${
        blocked.length > 2 ? ` 等` : ""
      }</span>`;
      skipWrap?.classList.remove("hidden");
    } else if (warned.length) {
      pfWrap.innerHTML = `<span class="badge badge-warn">注意 ${warned.length} 台</span>`;
      skipWrap?.classList.add("hidden");
    } else {
      pfWrap.innerHTML = `<span class="badge badge-ok">预检通过</span>`;
      skipWrap?.classList.add("hidden");
    }
  }

  function renderDevices(ov) {
    const fleet = mergeFleetDevices(ov);
    const q = ($("device-search").value || "").trim().toLowerCase();
    const filtered = fleet.filter((d) => {
      if (!STATE.showSimulated && d.isSimulated) return false;
      if (STATE.fleetFilter === "anomaly" && !d.hasAnomaly) return false;
      if (STATE.fleetFilter === "online" && !(d.otaOnline || d.cloudReachable || d.tunnelPort)) return false;
      if (STATE.fleetFilter === "offline" && (d.otaOnline || d.cloudReachable || d.tunnelPort)) return false;
      if (STATE.fleetFilter === "canary" && d.ring !== "canary") return false;
      if (STATE.fleetFilter === "prod" && d.ring !== "prod") return false;
      if (!q) return true;
      const st = d.otaStatus || d.status;
      return (
        String(d.deviceId || "").toLowerCase().includes(q) ||
        String(d.displayName || "").toLowerCase().includes(q) ||
        String(d.serialNumber || "").toLowerCase().includes(q) ||
        String(d.ownerEmail || "").toLowerCase().includes(q) ||
        String(d.ring || "").toLowerCase().includes(q) ||
        String(st?.firmwareVersion || "").toLowerCase().includes(q) ||
        (d.tags || []).join(" ").toLowerCase().includes(q) ||
        (d.anomalies || []).map((a) => a.label).join(" ").toLowerCase().includes(q)
      );
    });

    const datalist = $("known-devices-list");
    datalist.innerHTML = fleet
      .map((d) => `<option value="${esc(d.deviceId)}">${esc(d.displayName)} ${esc(d.serialNumber)}</option>`)
      .join("");

    const tbody = $("devices-tbody");
    if (!filtered.length) {
      tbody.innerHTML = `<tr><td colspan="6" class="empty-cell">暂无匹配的机器狗</td></tr>`;
      syncBatchBar();
      return;
    }

    tbody.innerHTML = filtered
      .map((d) => {
        const st = d.otaStatus || d.status;
        const pf = getDevicePreflight(d);
        const primaryAnom = (d.anomalies || []).find((a) => a.level === "critical" || a.level === "warn");
        const extraAnomCount = (d.anomalies || []).filter((a) => a.level === "critical" || a.level === "warn").length - 1;
        const ringCls = d.ring === "prod" ? "badge-info" : d.ring === "canary" ? "badge-warn" : "badge-neutral";
        const checked = STATE.selectedDevices.has(d.deviceId) ? "checked" : "";
        const subMeta = [d.serialNumber, d.ownerEmail, d.isSimulated ? "模拟机" : ""].filter(Boolean).join(" · ");
        const otaPill = d.otaOnline
          ? `<span class="link-pill on">OTA</span>`
          : d.otaRegistered
          ? `<span class="link-pill">OTA</span>`
          : `<span class="link-pill warn">无OTA</span>`;
        const cloudPill = d.cloudReachable ? `<span class="link-pill on">云端</span>` : `<span class="link-pill">云端</span>`;
        const tunPill = d.tunnelPort
          ? `<span class="link-pill on">:${esc(d.tunnelPort)}</span>`
          : `<span class="link-pill">隧道</span>`;
        const hbAge = st?.lastSeenAgeMs !== undefined ? formatAge(st.lastSeenAgeMs) : d.telemetry?.lastSeenAt ? formatTime(Date.parse(d.telemetry.lastSeenAt)) : "未上报";
        const safetyTags = (pf.blockers || [])
          .filter((b) => !primaryAnom || b.label !== primaryAnom.label)
          .slice(0, 2)
          .map((b) => `<span class="badge badge-err">${esc(b.label)}</span>`)
          .join("");

        return `
          <tr class="row-clickable" data-row-device="${esc(d.deviceId)}">
            <td><input type="checkbox" class="fleet-row-check" value="${esc(d.deviceId)}" ${checked} /></td>
            <td>
              <div><strong>${esc(d.displayName || d.deviceId.slice(0, 8))}</strong></div>
              <div class="sub-line">${esc(subMeta || d.deviceId)}</div>
            </td>
            <td>
              <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;">
                ${healthBadgeHtml(d)}
                ${safetyTags}
                <span class="sub-line">${esc(hbAge)}</span>
              </div>
              ${
                primaryAnom
                  ? `<div class="sub-line" style="margin-top:3px;color:${
                      primaryAnom.level === "critical" ? "var(--err-text)" : "var(--warn-text)"
                    }">${esc(primaryAnom.label)}${extraAnomCount > 0 ? ` +${extraAnomCount}` : ""}</div>`
                  : ""
              }
            </td>
            <td><div class="link-pills">${otaPill}${cloudPill}${tunPill}</div></td>
            <td>
              <span class="badge ${ringCls}">${esc(d.ring)}</span>
              <span style="margin-left:6px;">${esc(st?.firmwareVersion || "—")}</span>
              <div class="sub-line mono">${esc(d.hardwareRevision || d.model || "")}${
                typeof pf.vbusMinV === "number" && pf.vbusMinV > 0 ? ` · ${pf.vbusMinV.toFixed(1)}V` : ""
              }</div>
            </td>
            <td class="col-actions">
              ${
                pf.recoveryRequired
                  ? `<button class="btn btn-sm btn-danger" data-clear-recovery-dev="${esc(d.deviceId)}" type="button">解除锁定</button>`
                  : ""
              }
              <button class="btn btn-sm btn-ghost" data-detail-device="${esc(d.deviceId)}" type="button">详情</button>
              ${
                d.tunnelPort
                  ? `<button class="btn btn-sm btn-ghost" data-jump-ops-port="${esc(d.tunnelPort)}" type="button">运维</button>`
                  : ""
              }
              <button class="btn btn-sm btn-primary" data-push-device="${esc(d.deviceId)}" type="button">推送</button>
            </td>
          </tr>`;
      })
      .join("");
    syncBatchBar();
  }

  function renderJobsHistory(ov) {
    const jobs = ov?.jobs || ov?.trackedJobs || [];
    const fleetMap = new Map(mergeFleetDevices(ov).map((d) => [d.deviceId, d]));
    const q = ($("jobs-search")?.value || "").trim().toLowerCase();
    const filtered = jobs.filter((j) => {
      const ph = String(j.phase || "");
      if (STATE.jobsFilter === "active" && !ACTIVE_PHASES.has(ph)) return false;
      if (STATE.jobsFilter === "failed" && !["failed", "rolled_back", "recovery_required"].includes(ph)) return false;
      if (STATE.jobsFilter === "waiting" && ph !== "waiting_safe_window") return false;
      if (STATE.jobsFilter === "succeeded" && ph !== "succeeded") return false;
      if (!q) return true;
      const dev = fleetMap.get(j.deviceId);
      return (
        String(j.deviceId || "").toLowerCase().includes(q) ||
        String(dev?.displayName || "").toLowerCase().includes(q) ||
        String(dev?.serialNumber || "").toLowerCase().includes(q) ||
        String(j.releaseId || "").toLowerCase().includes(q) ||
        String(j.message || "").toLowerCase().includes(q)
      );
    });

    const tbody = $("jobs-history-tbody");
    if (!tbody) return;
    if (!filtered.length) {
      tbody.innerHTML = `<tr><td colspan="6" class="empty-cell">暂无匹配的升级记录</td></tr>`;
      return;
    }

    tbody.innerHTML = filtered
      .map((j) => {
        const dev = fleetMap.get(j.deviceId);
        const info = PHASE_MAP[j.phase] || { label: j.phase, cls: "badge-neutral" };
        const canCancel = CANCELLABLE_PHASES.has(j.phase);
        const canRetry = ["failed", "rolled_back", "cancelled"].includes(j.phase);
        const showClearRec = j.phase === "recovery_required" && (!dev || getDevicePreflight(dev).recoveryRequired);
        return `
          <tr>
            <td>
              <div><strong>${esc(dev?.displayName || j.deviceId.slice(0, 8))}</strong></div>
              <div class="sub-line mono">${esc(dev?.serialNumber || j.deviceId)}</div>
            </td>
            <td class="mono">${esc(j.releaseId)}</td>
            <td><span class="badge ${info.cls}">${esc(info.label)}</span></td>
            <td>
              <div>${j.bytesDownloaded ? formatBytes(j.bytesDownloaded) : "—"}</div>
              <div class="sub-line">${esc(j.message || "")}</div>
            </td>
            <td>${esc(formatTime(j.updatedAtMs || j.createdAtMs))}</td>
            <td class="col-actions">
              ${
                showClearRec
                  ? `<button class="btn btn-sm btn-danger" data-clear-recovery-dev="${esc(j.deviceId)}" type="button">解除恢复锁定</button>`
                  : ""
              }
              ${
                canCancel
                  ? `<button class="btn btn-sm btn-danger" data-cancel-job="${esc(j.jobId)}" data-cancel-dev="${esc(
                      j.deviceId
                    )}" type="button">取消</button>`
                  : ""
              }
              ${
                canRetry
                  ? `<button class="btn btn-sm btn-ghost" data-retry-dev="${esc(j.deviceId)}" data-retry-rel="${esc(
                      j.releaseId
                    )}" type="button">重试</button>`
                  : ""
              }
              <button class="btn btn-sm btn-ghost" data-detail-device="${esc(j.deviceId)}" type="button">设备</button>
            </td>
          </tr>`;
      })
      .join("");
  }

  function renderPatrolReport(report) {
    const card = $("fleet-patrol-card");
    const list = $("patrol-list");
    $("patrol-meta").textContent = `${formatTime(report.checkedAtMs)} · 在线 ${report.total} 台 · 异常 ${report.issueCount} 台`;
    if (!report.items || !report.items.length) {
      list.innerHTML = `<div class="empty-cell">当前没有在线的运维隧道机器狗</div>`;
    } else {
      list.innerHTML = report.items
        .map((it) => {
          const badge =
            it.level === "critical"
              ? `<span class="badge badge-err">异常</span>`
              : it.level === "warn"
              ? `<span class="badge badge-warn">告警</span>`
              : `<span class="badge badge-ok">健康</span>`;
          const h = it.health || {};
          const svcsOk = (it.services || []).filter((s) => s.state === "active").length;
          const vbus = typeof h.vbus_min_v === "number" && h.vbus_min_v > 0 ? `${h.vbus_min_v.toFixed(1)}V` : "—";
          const disk = it.disk?.usePercent || "—";
          const issueTxt = (it.issues || []).map((x) => x.label).join(" · ") || "4 服务正常，近 1 小时无错误日志";
          return `
            <div class="patrol-row">
              <div>
                <div style="display:flex;align-items:center;gap:8px;">
                  <strong>${esc(it.displayName)}</strong>
                  <span class="mono sub-line">:${esc(it.port)}</span>
                  ${badge}
                </div>
                <div class="sub-line" style="margin-top:4px;">服务 ${svcsOk}/${(it.services || []).length} · 磁盘 ${esc(
            disk
          )} · 电压 ${esc(vbus)} · 近1h错误 ${esc(it.recentErrorCount)} 条</div>
                <div class="sub-line" style="margin-top:2px;color:${it.issues?.length ? "var(--warn-text)" : "var(--ok-text)"}">${esc(
            issueTxt
          )}</div>
              </div>
              <div style="display:flex;gap:6px;">
                <button class="btn btn-sm btn-ghost" data-jump-ops-port="${esc(it.port)}" type="button">进入运维</button>
                ${
                  it.deviceId
                    ? `<button class="btn btn-sm btn-ghost" data-detail-device="${esc(it.deviceId)}" type="button">详情</button>`
                    : ""
                }
              </div>
            </div>`;
        })
        .join("");
    }
    card.classList.remove("hidden");
  }

  function openDeviceDetailDrawer(deviceId) {
    const fleet = mergeFleetDevices(STATE.overview);
    const d = fleet.find((x) => x.deviceId === deviceId);
    if (!d) return;
    STATE.detailDeviceId = deviceId;
    $("det-title").textContent = d.displayName || d.deviceId;
    $("det-health-badge").innerHTML = healthBadgeHtml(d);
    $("det-errlogs-section").classList.add("hidden");
    $("btn-det-ops").disabled = !d.tunnelPort;
    $("btn-det-errlogs").disabled = !d.tunnelPort;
    const pf = getDevicePreflight(d);
    const clearRecBtn = $("btn-det-clear-recovery");
    if (clearRecBtn) {
      clearRecBtn.classList.toggle("hidden", !pf.recoveryRequired);
      clearRecBtn.disabled = !d.otaRegistered;
    }

    // Anomalies
    const anomWrap = $("det-anomalies");
    if (!d.anomalies || !d.anomalies.length) {
      anomWrap.innerHTML = `<div class="anomaly-item" style="border-color:var(--ok-border);background:var(--ok-bg);color:var(--ok-text);"><strong>各项指标正常</strong><span>未检测到硬件、链路或升级异常</span></div>`;
    } else {
      anomWrap.innerHTML = d.anomalies
        .map((a) => {
          const cls = a.level === "critical" ? "badge-err" : a.level === "warn" ? "badge-warn" : "badge-info";
          return `<div class="anomaly-item"><span class="badge ${cls}">${esc(a.label)}</span><span>${esc(a.detail)}</span></div>`;
        })
        .join("");
    }

    // Identity
    $("det-identity-grid").innerHTML = [
      ["设备 UUID", `<span class="mono">${esc(d.deviceId)}</span>`],
      ["出厂序列号", esc(d.serialNumber || "未入库存")],
      ["机型 / 硬件", esc([d.model, d.hardwareRevision].filter(Boolean).join(" · ") || "—")],
      ["发布分环 / 标签", `${esc(d.ring)} ${d.tags?.length ? `· ${esc(d.tags.join(", "))}` : ""}`],
    ]
      .map(([k, v]) => `<div><div class="detail-kv-label">${k}</div><div>${v}</div></div>`)
      .join("");
    $("det-owner-input").value = d.ownerEmail || "";
    $("det-owner-input").disabled = !d.inInventory;
    $("btn-det-save-owner").disabled = !d.inInventory;

    // 3-Link live grid
    const st = d.otaStatus || {};
    const tel = d.telemetry || {};
    const localJob = d.localJob || st.localJob || null;
    const agentVer = d.agentVersion || st.agentVersion || "";
    const agentSha = d.agentGitSha || st.agentGitSha || "";
    const agentTxt = agentVer ? `${agentVer}${agentSha ? ` (${agentSha.slice(0, 7)})` : ""}` : "—";
    const localJobInfo = localJob?.phase ? PHASE_MAP[localJob.phase]?.label || localJob.phase : "无";
    const vbusTxt = typeof pf.vbusMinV === "number" && pf.vbusMinV > 0 ? `${pf.vbusMinV.toFixed(1)}V` : "—";
    const batTxt = typeof pf.batteryPercent === "number" ? `${pf.batteryPercent}%` : "—";
    const poseTxt = pf.cmsState === "grounded" ? "已趴伏" : pf.cmsState || "—";
    const locTxt = tel.location ? `${Number(tel.location.lat).toFixed(4)}, ${Number(tel.location.lon).toFixed(4)}` : "—";
    $("det-links-grid").innerHTML = `
      <div class="detail-link-card">
        <div><strong>OTA 链路</strong> ${d.otaOnline ? `<span class="badge badge-ok">在线</span>` : `<span class="badge badge-neutral">离线</span>`}</div>
        <div>固件：${esc(st.firmwareVersion || "—")}</div>
        <div>代理：${esc(agentTxt)}</div>
        <div>本地任务：${esc(localJobInfo)}${localJob?.error ? ` · ${esc(localJob.error)}` : ""}</div>
        <div>心跳：${esc(formatAge(st.lastSeenAgeMs))}</div>
      </div>
      <div class="detail-link-card">
        <div><strong>安全状态</strong> ${
          pf.status === "blocked"
            ? `<span class="badge badge-err">存在风险</span>`
            : pf.status === "warn"
            ? `<span class="badge badge-warn">注意</span>`
            : `<span class="badge badge-ok">就绪</span>`
        }</div>
        <div>姿态：${esc(poseTxt)} · 电机：${
          pf.motorOutputEnabled === true ? "使能中" : pf.motorOutputEnabled === false ? "已关闭" : "—"
        }</div>
        <div>电压：${esc(vbusTxt)} · 电量：${esc(batTxt)}</div>
        <div>主控：${st.brainstemReady === true ? "就绪" : st.brainstemReady === false ? "未就绪" : "—"} · 云端：${
          d.cloudReachable ? "在线" : "离线"
        }</div>
        <div>位置：${esc(locTxt)}</div>
      </div>
      <div class="detail-link-card">
        <div><strong>运维隧道</strong> ${d.tunnelPort ? `<span class="badge badge-ok">:${esc(d.tunnelPort)}</span>` : `<span class="badge badge-neutral">未连接</span>`}</div>
        <div>预期端口：${d.expectedTunnelPort ? `:${esc(d.expectedTunnelPort)}` : "—"}</div>
        <div>可远程操控服务、文件与日志</div>
      </div>
    `;

    // Persisted job history for this device
    const jobsBox = $("det-jobs-list");
    const devJobs = d.recentJobs || [];
    if (!devJobs.length) {
      jobsBox.innerHTML = `<div class="sub-line">暂无历史升级记录</div>`;
    } else {
      jobsBox.innerHTML = devJobs
        .map((j) => {
          const info = PHASE_MAP[j.phase] || { label: j.phase, cls: "badge-neutral" };
          const canCancel = CANCELLABLE_PHASES.has(j.phase);
          return `
            <div class="det-job-row">
              <div>
                <div style="display:flex;align-items:center;gap:6px;">
                  <span class="mono">${esc(j.releaseId)}</span>
                  <span class="badge ${info.cls}">${esc(info.label)}</span>
                </div>
                <div class="sub-line">${esc(formatTime(j.updatedAtMs || j.createdAtMs))}${
            j.bytesDownloaded ? ` · ${formatBytes(j.bytesDownloaded)}` : ""
          }${j.message ? ` · ${esc(j.message)}` : ""}</div>
              </div>
              ${
                canCancel
                  ? `<button class="btn btn-sm btn-danger" data-cancel-job="${esc(j.jobId)}" data-cancel-dev="${esc(
                      j.deviceId
                    )}" type="button">取消</button>`
                  : ""
              }
            </div>`;
        })
        .join("");
    }
    const cmdOut = $("det-cmd-output");
    if (cmdOut) {
      cmdOut.textContent = "";
      cmdOut.classList.add("hidden");
    }
    document.querySelectorAll("#det-remote-cmd-btns button").forEach((b) => {
      b.disabled = !d.otaRegistered;
    });
    if (d.otaRegistered) {
      void loadDeviceCommands(deviceId);
    } else if ($("det-cmds-list")) {
      $("det-cmds-list").innerHTML = `<div class="sub-line">设备未登记 OTA，暂无法下发云端远控指令</div>`;
    }
    openDrawer("drawer-device-detail");
  }

  const CMD_KIND_LABELS = {
    collect_logs: "拉取云端日志",
    ops_tunnel_ensure: "恢复运维隧道",
    restart_service: "重启服务",
    status_refresh: "刷新状态",
    clear_recovery: "解除恢复锁定",
    rollback_firmware: "回滚上一版",
  };

  const CMD_STATUS_MAP = {
    pending: { label: "待下发", cls: "badge-info" },
    dispatched: { label: "已送达", cls: "badge-info" },
    running: { label: "执行中", cls: "badge-warn" },
    succeeded: { label: "已完成", cls: "badge-ok" },
    failed: { label: "失败", cls: "badge-err" },
    cancelled: { label: "已取消", cls: "badge-neutral" },
    expired: { label: "已超时", cls: "badge-neutral" },
  };

  let detCmdPollTimer = null;

  async function loadDeviceCommands(deviceId, silent = false) {
    const box = $("det-cmds-list");
    if (!box) return;
    if (detCmdPollTimer) {
      clearTimeout(detCmdPollTimer);
      detCmdPollTimer = null;
    }
    if (!silent) box.innerHTML = `<div class="sub-line">加载远控指令…</div>`;
    try {
      const items = await apiFetch(`/api/devices/${encodeURIComponent(deviceId)}/commands`);
      if (STATE.detailDeviceId !== deviceId) return;
      STATE.detailCommands = Array.isArray(items) ? items : [];
      if (!STATE.detailCommands.length) {
        box.innerHTML = `<div class="sub-line">暂无云端远控记录</div>`;
        return;
      }
      box.innerHTML = STATE.detailCommands
        .slice(0, 8)
        .map((c) => {
          const st = CMD_STATUS_MAP[c.status] || { label: c.status, cls: "badge-neutral" };
          const label = CMD_KIND_LABELS[c.kind] || c.kind;
          const extra = c.unit ? ` · ${c.unit}` : c.component ? ` · ${c.component}` : "";
          const canCancel = c.status === "pending" || c.status === "dispatched";
          const hasOut = Boolean(c.output || c.error);
          return `
            <div class="det-job-row">
              <div>
                <div style="display:flex;align-items:center;gap:6px;">
                  <strong>${esc(label)}</strong>
                  <span class="sub-line mono">${esc(extra)}</span>
                  <span class="badge ${st.cls}">${esc(st.label)}</span>
                </div>
                <div class="sub-line">${esc(formatTime(c.updatedAtMs || c.createdAtMs))}${
            c.error ? ` · ${esc(c.error)}` : ""
          }</div>
              </div>
              <div style="display:flex;gap:6px;">
                ${
                  hasOut
                    ? `<button class="btn btn-sm btn-ghost" data-view-cmd-out="${esc(c.commandId)}" type="button">查看输出</button>`
                    : ""
                }
                ${
                  canCancel
                    ? `<button class="btn btn-sm btn-danger" data-cancel-cmd="${esc(c.commandId)}" type="button">取消</button>`
                    : ""
                }
              </div>
            </div>`;
        })
        .join("");

      const hasPending = STATE.detailCommands.some((c) => c.status === "pending" || c.status === "dispatched" || c.status === "running");
      if (hasPending && !$("drawer-device-detail").classList.contains("hidden")) {
        detCmdPollTimer = setTimeout(() => {
          void loadDeviceCommands(deviceId, true);
        }, 4000);
      }
    } catch (err) {
      if (!silent) box.innerHTML = `<div class="sub-line">${esc(err.message)}</div>`;
    }
  }

  async function jumpToOpsTunnel(port) {
    setView("ops");
    setOpsMode("tunnel");
    await scanOpsTunnels(true);
    const sel = $("ops-tunnel-select");
    if (sel) sel.value = String(port);
    await connectOpsRobot();
  }

  async function loadAccounts(silent = false) {
    const tbody = $("accounts-tbody");
    if (!tbody) return;
    if (!silent) tbody.innerHTML = `<tr><td colspan="5" class="empty-cell">加载中…</td></tr>`;
    try {
      const res = await apiFetch("/api/accounts");
      STATE.accounts = res.accounts || [];
      STATE.accountsLoaded = true;
      const primary = (res.primaryAdminEmail || "").toLowerCase();
      if (!STATE.accounts.length) {
        tbody.innerHTML = `<tr><td colspan="5" class="empty-cell">暂无账号</td></tr>`;
        return;
      }
      tbody.innerHTML = STATE.accounts
        .map((acc) => {
          const isPrimary = String(acc.email || "").toLowerCase() === primary;
          const roleBadge =
            acc.appRole === "admin"
              ? `<span class="badge badge-info">管理员</span>`
              : acc.appRole === "support"
              ? `<span class="badge badge-warn">技术支持</span>`
              : `<span class="badge badge-neutral">普通用户</span>`;
          const devsTxt = (acc.devices || []).length ? acc.devices.join("、") : "无";
          return `
            <tr>
              <td>
                <div>${esc(acc.email || acc.id)} ${isPrimary ? `<span class="badge badge-ok">主管理员</span>` : ""}</div>
                <div class="sub-line mono">${esc(acc.id)}</div>
              </td>
              <td>${esc(acc.displayName || "—")}</td>
              <td>${esc(devsTxt)}</td>
              <td>
                <div style="display:flex;align-items:center;gap:8px;">
                  ${roleBadge}
                  <select class="compact-select" data-role-select="${esc(acc.id)}" ${isPrimary ? "disabled" : ""}>
                    <option value="user" ${acc.appRole === "user" ? "selected" : ""}>普通用户</option>
                    <option value="support" ${acc.appRole === "support" ? "selected" : ""}>技术支持</option>
                    <option value="admin" ${acc.appRole === "admin" ? "selected" : ""}>管理员</option>
                  </select>
                </div>
              </td>
              <td class="col-actions">
                <button class="btn btn-sm btn-ghost" data-save-role="${esc(acc.id)}" data-save-email="${esc(
            acc.email
          )}" type="button" ${isPrimary ? "disabled" : ""}>保存角色</button>
              </td>
            </tr>`;
        })
        .join("");
    } catch (err) {
      tbody.innerHTML = `<tr><td colspan="5" class="empty-cell" style="color:var(--err-text)">${esc(err.message)}</td></tr>`;
      if (!silent) toast(err.message, "err");
    }
  }

  function renderReleases(releases) {
    const q = ($("release-search").value || "").trim().toLowerCase();
    const sorted = [...(releases || [])].sort((a, b) => Number(b.sequence || 0) - Number(a.sequence || 0));
    const filtered = sorted.filter((r) => {
      if (!q) return true;
      return (
        String(r.releaseId || "").toLowerCase().includes(q) ||
        String(r.version || "").toLowerCase().includes(q) ||
        String(r.channel || "").toLowerCase().includes(q)
      );
    });

    const tbody = $("releases-tbody");
    if (!filtered.length) {
      tbody.innerHTML = `<tr><td colspan="7" class="empty-cell">暂无已登记版本</td></tr>`;
      return;
    }

    tbody.innerHTML = filtered
      .map((r) => {
        const typeLabel = ARTIFACT_LABELS[r.artifactType] || r.artifactType || "核心固件";
        const bundleItems = Array.isArray(r.bundleItems) ? r.bundleItems : [];
        const extra = r.artifactType === "release_bundle" && bundleItems.length
          ? ` · ${bundleItems.length} 项`
          : r.policySlot
            ? ` · ${r.policySlot}`
            : r.component
              ? ` · ${r.component}`
              : "";
        const chCls = r.channel === "stable" ? "badge-ok" : "badge-neutral";
        const adminOnlyComp = new Set(["ota", "bootloader", "mcu", "fw-esp32", "fw-bms", "hardware"]);
        const hasAdminBundleItem = bundleItems.some((item) => {
          const comp = String(item.component || "").toLowerCase();
          return adminOnlyComp.has(comp) || comp.startsWith("fw-");
        });
        const isPublicStable =
          r.channel === "stable" &&
          (!r.component || !adminOnlyComp.has(String(r.component).toLowerCase())) &&
          !hasAdminBundleItem;
        const reqEntries = r.requires && typeof r.requires === "object" ? Object.entries(r.requires) : [];
        const metaBadges = [];
        if (r.minAppVersion) {
          metaBadges.push(`<span class="badge badge-warn" style="margin-left:4px;">App ≥ v${esc(r.minAppVersion)}</span>`);
        }
        if (reqEntries.length) {
          const reqStr = reqEntries.map(([k, v]) => `${k}≥${v}`).join(", ");
          metaBadges.push(`<span class="badge badge-neutral" style="margin-left:4px;" title="组件依赖">${esc(reqStr)}</span>`);
        }
        const subParts = [];
        if (r.artifactSha256) subParts.push(r.artifactSha256.slice(0, 12));
        if (bundleItems.length) {
          subParts.push(bundleItems.map((it) => `${it.component} v${it.version}`).join(" + "));
        }
        if (r.changelog) subParts.push(String(r.changelog).slice(0, 48));
        return `
          <tr>
            <td>
              <div class="mono">${esc(r.releaseId)}</div>
              <div class="sub-line mono">${esc(subParts.join(" · "))}</div>
            </td>
            <td>${esc(typeLabel + extra)}</td>
            <td>
              <span class="badge ${chCls}">${esc(r.channel)}</span>
              ${isPublicStable ? `<span class="badge badge-info" style="margin-left:4px;">App 公开</span>` : ""}
              ${metaBadges.join("")}
            </td>
            <td>${esc(r.version)}</td>
            <td class="mono">${esc(r.sequence)}</td>
            <td>${esc(formatBytes(r.artifactSizeBytes))}</td>
            <td class="col-actions">
              <button class="btn btn-sm btn-primary" data-push-release="${esc(r.releaseId)}" type="button">推送设备</button>
              <button class="btn btn-sm btn-ghost" data-rollout-release="${esc(r.releaseId)}" type="button">发起灰度</button>
            </td>
          </tr>`;
      })
      .join("");
  }

  function renderRollouts(rollouts) {
    const wrap = $("rollout-list");
    if (!rollouts || !rollouts.length) {
      wrap.innerHTML = `<div class="empty-cell">暂无灰度发布计划</div>`;
      return;
    }

    const sorted = [...rollouts].sort((a, b) => Number(b.createdAtMs || 0) - Number(a.createdAtMs || 0));
    wrap.innerHTML = sorted
      .map((r) => {
        const st = ROLLOUT_STATUS_MAP[r.status] || { label: r.status, cls: "badge-neutral" };
        const canPromote = r.status === "active";
        const canPause = r.status === "active";
        const canResume = r.status === "paused_manual" || r.status === "paused_circuit_open";
        const canAbort = r.status !== "completed" && r.status !== "aborted";
        const stagesHtml = (r.stageCounts || [])
          .map((s) => {
            const isCur = s.stageIndex === r.currentStageIndex && r.status === "active";
            return `
              <div class="stage-box ${isCur ? "current" : ""}">
                <div class="stage-name">${esc(s.name)} · ${esc(s.ring)} (${esc(s.percent)}%)</div>
                <div class="stage-stats">成功 ${s.succeeded} / 进行中 ${s.inProgress} / 失败 ${
              s.failed + s.rolledBack + s.recoveryRequired
            }</div>
              </div>`;
          })
          .join("");

        return `
          <div class="rollout-card">
            <div class="rollout-top">
              <div>
                <div class="rollout-title">
                  <span class="mono">${esc(r.rolloutId)}</span>
                  <span class="badge ${st.cls}">${esc(st.label)}</span>
                </div>
                <div class="sub-line">版本 <span class="mono">${esc(r.releaseId)}</span> · 机型 ${esc(
          r.targetModel || "—"
        )}${r.circuitOpenReason ? ` · 熔断原因 ${esc(r.circuitOpenReason)}` : ""}</div>
              </div>
              <div class="rollout-actions">
                ${
                  canPromote
                    ? `<button class="btn btn-sm btn-primary" data-ro-act="promote" data-ro-id="${esc(
                        r.rolloutId
                      )}" type="button">推进阶段</button>`
                    : ""
                }
                ${
                  canPause
                    ? `<button class="btn btn-sm btn-ghost" data-ro-act="pause" data-ro-id="${esc(
                        r.rolloutId
                      )}" type="button">暂停</button>`
                    : ""
                }
                ${
                  canResume
                    ? `<button class="btn btn-sm btn-primary" data-ro-act="resume" data-ro-id="${esc(
                        r.rolloutId
                      )}" type="button">恢复</button>`
                    : ""
                }
                ${
                  canAbort
                    ? `<button class="btn btn-sm btn-danger" data-ro-act="abort" data-ro-id="${esc(
                        r.rolloutId
                      )}" type="button">中止</button>`
                    : ""
                }
              </div>
            </div>
            <div class="stages-row">${stagesHtml}</div>
          </div>`;
      })
      .join("");
  }

  function renderAndroidChannels(androidMap) {
    const wrap = $("android-channels");
    const channels = ["prod", "qa", "beta"];
    wrap.innerHTML = channels
      .map((ch) => {
        const item = androidMap?.[ch];
        if (!item) {
          return `
            <div class="channel-card">
              <div class="channel-head">
                <span class="channel-name">${esc(ch)}</span>
                <span class="badge badge-neutral">未发布</span>
              </div>
              <div class="sub-line">暂无线上版本</div>
            </div>`;
        }
        return `
          <div class="channel-card">
            <div class="channel-head">
              <span class="channel-name">${esc(ch)}</span>
              ${
                item.mandatory
                  ? `<span class="badge badge-warn">强制更新</span>`
                  : `<span class="badge badge-ok">线上生效</span>`
              }
            </div>
            <div class="channel-ver">v${esc(item.versionName)} <span class="sub-line mono">(${esc(
          item.versionCode
        )})</span></div>
            <div class="sub-line">${esc(formatBytes(item.apkSizeBytes))} · ${esc(formatTime(item.publishedAtMs))}</div>
            ${item.changelog ? `<div class="channel-desc">${esc(item.changelog)}</div>` : ""}
          </div>`;
      })
      .join("");

    const selectedCh = $("apk-channel").value || "prod";
    const cur = androidMap?.[selectedCh];
    if (!$("apk-version-code").value) {
      $("apk-version-code").value = String(cur ? Number(cur.versionCode) + 1 : 57);
    }
    if (!$("apk-version-name").value) {
      $("apk-version-name").value = cur ? cur.versionName : "0.1.0";
    }
  }

  function populateSettingsForm(cfg) {
    if (!cfg) return;
    $("cfg-cloud-url").value = cfg.cloudUrl || "";
    $("cfg-oss-bucket").value = cfg.ossBucket || "";
    $("cfg-oss-endpoint").value = cfg.ossEndpoint || "";
    $("cfg-model").value = cfg.defaultModel || "";
    $("cfg-hw").value = cfg.defaultHardwareRevision || "";
    $("cfg-key-id").value = cfg.signingKeyId || "";
    $("cfg-token-status").textContent = cfg.tokenConfigured ? `已配置 ${cfg.tokenPreview}` : "未配置";
    $("cfg-akid-status").textContent = cfg.ossAkIdConfigured ? `已配置 ${cfg.ossAkIdPreview}` : "未配置";
    $("cfg-aksec-status").textContent = cfg.ossAkSecretConfigured ? `已配置 ${cfg.ossAkSecretPreview}` : "未配置";
    $("cfg-ops-host").value = cfg.opsJumpHost || "";
    $("cfg-ops-user").value = cfg.opsJumpUser || "";
    $("cfg-ops-key").value = cfg.opsJumpKey || "";
    $("cfg-ops-key-status").textContent = cfg.opsJumpKeyReady ? "已就绪" : "未检测到";
    $("cfg-ops-robot-user").value = cfg.opsRobotUser || "sunrise";
    $("cfg-ops-pwd-status").textContent = cfg.opsRobotPasswordConfigured ? "已配置" : "未配置";
    $("cfg-owner-email").value = cfg.defaultOwnerEmail || "";
    $("cfg-ecs-instance").value = cfg.ecsInstanceId || "";
    $("cfg-ecsak-status").textContent = cfg.ecsAkIdConfigured ? `已配置 ${cfg.ecsAkIdPreview}` : "未配置";
    $("cfg-ecssec-status").textContent = cfg.ecsAkSecretConfigured ? "已配置" : "未配置";
    if ($("cfg-gh-repo")) $("cfg-gh-repo").value = cfg.githubRepo || "Kitjesen/brainstem";
    if ($("cfg-gh-status")) {
      $("cfg-gh-status").textContent = cfg.githubTokenConfigured
        ? `已配置 ${cfg.githubTokenPreview}`
        : cfg.githubAuthSource === "gh_cli"
        ? "已就绪 (本机 gh)"
        : "未配置";
    }
    if ($("pub-gh-repo") && !$("pub-gh-repo").value) {
      $("pub-gh-repo").value = cfg.githubRepo || "Kitjesen/brainstem";
    }
    if ($("apk-github-repo") && !$("apk-github-repo").value) {
      $("apk-github-repo").value = cfg.androidGithubRepo || "Kitjesen/doso-app";
    }
  }

  function renderLocalArtifactChips() {
    const apkWrap = $("local-apk-chips");
    const apks = STATE.localArtifacts.apks || [];
    apkWrap.innerHTML = apks
      .map(
        (a, idx) =>
          `<button type="button" class="chip-btn" data-local-apk-idx="${idx}">本机 ${esc(a.label)} · ${esc(
            formatBytes(a.sizeBytes)
          )}</button>`
      )
      .join("");

    const robotWrap = $("local-robot-chips");
    const rFiles = STATE.localArtifacts.robotFiles || [];
    robotWrap.innerHTML = rFiles
      .map(
        (f, idx) =>
          `<button type="button" class="chip-btn" data-local-robot-idx="${idx}">本机 ${esc(f.label)} · ${esc(
            formatBytes(f.sizeBytes)
          )}</button>`
      )
      .join("");
  }

  function scheduleJobPolling() {
    if (STATE.pollTimer) {
      clearTimeout(STATE.pollTimer);
      STATE.pollTimer = null;
    }
    if (document.hidden) return;
    const jobs = STATE.overview?.trackedJobs || [];
    const hasActive = jobs.some((j) => ACTIVE_PHASES.has(j.phase));
    if (hasActive) {
      STATE.pollTimer = setTimeout(() => refreshAll(true), 5000);
    }
  }

  const OVERVIEW_CACHE_KEY = "doso_ota_overview_v1";
  let swasHydrateTimer = null;

  function applyOverviewToDom(ov, deferInactive = false) {
    STATE.overview = ov;
    renderConnectionStatus(ov);
    renderDispatchModeBadges(ov);
    renderMetrics(ov);
    const renderActiveOnly = () => {
      renderTrackedJobs(ov.trackedJobs);
      renderDevices(ov);
    };
    const renderRest = () => {
      renderJobsHistory(ov);
      renderReleases(ov.releases);
      renderRollouts(ov.rollouts);
      renderAndroidChannels(ov.android);
      populateSettingsForm(ov.config);
      if (STATE.detailDeviceId && !$("drawer-device-detail").classList.contains("hidden")) {
        openDeviceDetailDrawer(STATE.detailDeviceId);
      }
    };
    if (deferInactive && STATE.view === "devices") {
      renderActiveOnly();
      const schedule = typeof window.requestAnimationFrame === "function"
        ? window.requestAnimationFrame
        : (fn) => setTimeout(fn, 0);
      schedule(renderRest);
    } else {
      renderActiveOnly();
      renderRest();
    }
  }

  function hydrateCachedOverview() {
    try {
      const raw = sessionStorage.getItem(OVERVIEW_CACHE_KEY);
      if (!raw) {
        const tbody = $("devices-tbody");
        if (tbody) tbody.innerHTML = `<tr><td colspan="6" class="empty-cell">加载中…</td></tr>`;
        return;
      }
      const parsed = JSON.parse(raw);
      if (parsed && typeof parsed === "object" && parsed.config) {
        applyOverviewToDom(parsed, true);
      }
    } catch {
      // Ignore storage errors.
    }
  }

  async function refreshAll(silent = false, force = false, fast = false) {
    const btn = $("btn-refresh");
    const icon = btn.querySelector("svg");
    if (!silent) icon.classList.add("spin");
    if (swasHydrateTimer) {
      clearTimeout(swasHydrateTimer);
      swasHydrateTimer = null;
    }
    try {
      const qs = force ? "?force=1" : fast ? "?fast=1" : silent ? "?light=1" : "";
      const ov = await apiFetch(`/api/overview${qs}`);
      applyOverviewToDom(ov, fast);
      try {
        sessionStorage.setItem(OVERVIEW_CACHE_KEY, JSON.stringify(ov));
      } catch {
        // Ignore quota errors.
      }
      scheduleJobPolling();
      if (fast && (ov.swasPending || ov.androidPending)) {
        swasHydrateTimer = setTimeout(() => {
          swasHydrateTimer = null;
          void refreshAll(true, false, false);
        }, 1200);
      }
    } catch (err) {
      if (!STATE.overview) {
        const dot = $("conn-dot");
        const label = $("conn-label");
        if (dot) dot.className = "dot dot-err";
        if (label) label.textContent = "连接异常";
        const tbody = $("devices-tbody");
        if (tbody) tbody.innerHTML = `<tr><td colspan="6" class="empty-cell">加载失败，请点击右上角「刷新」重试</td></tr>`;
      }
      if (!silent) toast(err.message, "err");
    } finally {
      icon.classList.remove("spin");
    }
  }

  async function loadLocalArtifacts() {
    try {
      STATE.localArtifacts = await apiFetch("/api/local-artifacts");
      renderLocalArtifactChips();
    } catch {
      // Optional local convenience probe
    }
  }

  // Device Registry Drawer
  function openDeviceDrawer(existing = null) {
    STATE.editingDeviceId = existing ? existing.deviceId : null;
    const cfg = STATE.overview?.config;
    $("drawer-device-title").textContent = existing ? "编辑机器狗" : "登记机器狗";
    $("dev-id-input").value = existing ? existing.deviceId : "";
    $("dev-id-input").disabled = Boolean(existing);
    $("dev-model-input").value = existing?.model || cfg?.defaultModel || "THUNDER 01";
    $("dev-hw-input").value = existing?.hardwareRevision || cfg?.defaultHardwareRevision || "rdk-s100p";
    $("dev-ring-input").value = existing?.ring || "prod";
    $("dev-enabled-input").checked = existing ? existing.enabled !== false : true;
    $("dev-tags-input").value = (existing?.tags || []).join(", ");
    $("btn-dev-delete").classList.toggle("hidden", !existing);
    openDrawer("drawer-device");
  }

  // Bundle Composer Drawer
  function openBundleDrawer() {
    const releases = STATE.overview?.releases || [];
    const maxSeq = releases.reduce((acc, r) => Math.max(acc, Number(r.sequence || 0)), 0);
    const eligible = [...releases]
      .filter(
        (r) =>
          r.artifactType === "brainstem_release" ||
          r.artifactType === "policy_package" ||
          (r.artifactType === "component_release" && r.component !== "ota")
      )
      .sort((a, b) => Number(b.sequence || 0) - Number(a.sequence || 0));

    const box = $("bundle-source-list");
    if (!eligible.length) {
      box.innerHTML = `<div class="sub-line">暂无可合成的组件或策略版本</div>`;
    } else {
      box.innerHTML = eligible
        .map((r) => {
          const badgeLabel =
            r.artifactType === "policy_package"
              ? `策略 · ${r.policySlot || "default"}`
              : r.artifactType === "component_release"
                ? `组件 · ${r.component || "unknown"}`
                : "核心 · brainstem";
          const appReqTag = r.minAppVersion
            ? `<span class="badge badge-warn">App≥${esc(r.minAppVersion)}</span>`
            : "";
          return `
          <label class="check-row">
            <input type="checkbox" value="${esc(r.releaseId)}" data-min-app="${esc(r.minAppVersion || "")}" />
            <span class="mono">${esc(r.releaseId)}</span>
            <span class="badge badge-neutral">${esc(badgeLabel)}</span>
            <span class="sub-line">v${esc(r.version)}</span>
            ${appReqTag}
          </label>`;
        })
        .join("");
    }
    $("bnd-version").value = "1.0.0";
    $("bnd-sequence").value = String(maxSeq + 1);
    $("bnd-release-id").value = `bundle-1.0.0-${$("bnd-channel").value}-s${maxSeq + 1}`;
    if ($("bnd-min-app-version")) $("bnd-min-app-version").value = "";
    if ($("bnd-requires")) $("bnd-requires").value = "";
    if ($("bnd-changelog")) $("bnd-changelog").value = "";
    openDrawer("drawer-bundle");
  }

  // Robot Remote Ops Helpers
  function currentOpsTarget() {
    const username = $("ops-user-override")?.value.trim() || undefined;
    const password = $("ops-pwd-override")?.value.trim() || undefined;
    if (STATE.opsMode === "direct") {
      return { mode: "direct", host: $("ops-direct-host").value.trim(), port: 22, username, password };
    }
    const port = Number($("ops-tunnel-select").value || 0);
    return { mode: "tunnel", port, username, password };
  }

  function setOpsMode(mode) {
    STATE.opsMode = mode;
    document.querySelectorAll("#ops-mode-tabs .seg-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.opsMode === mode);
    });
    $("ops-tunnel-picker").classList.toggle("hidden", mode !== "tunnel");
    $("ops-direct-picker").classList.toggle("hidden", mode !== "direct");
  }

  function setOpsTab(tab) {
    STATE.opsTab = tab;
    document.querySelectorAll("#ops-subtabs .subtab").forEach((b) => {
      b.classList.toggle("active", b.dataset.opsTab === tab);
    });
    document.querySelectorAll(".ops-pane").forEach((p) => {
      p.classList.toggle("active", p.id === `ops-pane-${tab}`);
    });
  }

  async function scanOpsTunnels(silent = false) {
    try {
      const data = await apiFetch("/api/ops/tunnels");
      STATE.opsTunnels = data.tunnels || [];
      STATE.opsQuickDirs = data.quickDirs || [];
      const sel = $("ops-tunnel-select");
      if (!STATE.opsTunnels.length) {
        sel.innerHTML = `<option value="">暂无在线隧道</option>`;
      } else {
        sel.innerHTML = STATE.opsTunnels
          .map((t) => `<option value="${esc(t.port)}">${esc(t.label)}</option>`)
          .join("");
      }
      $("ops-quick-dirs").innerHTML = STATE.opsQuickDirs
        .map((d) => `<button type="button" class="chip-btn" data-quick-dir="${esc(d.path)}">${esc(d.label)}</button>`)
        .join("");
      if (!silent) toast(`发现 ${STATE.opsTunnels.length} 台在线隧道设备`, "ok");
    } catch (err) {
      if (!silent) toast(err.message, "err");
    }
  }

  async function loadOpsStatus() {
    const data = await apiFetch("/api/ops/status", { json: { target: currentOpsTarget() } });
    STATE.opsConnected = true;
    const h = data.health || {};
    $("ops-st-ready").textContent = h.brainstem_ready ? (h.cms_state || "就绪") : "未就绪";
    $("ops-st-motor").textContent = h.motor_output_enabled ? "已使能" : "已关闭";
    $("ops-st-vbus").textContent = typeof h.vbus_min_v === "number" ? `${h.vbus_min_v.toFixed(1)} V` : "—";
    $("ops-st-disk").textContent = data.disk ? `${data.disk.usePercent} (${formatBytes(data.disk.availBytes)} 可用)` : "—";
    $("ops-host-meta").textContent = `${data.hostname || ""} · ${data.uptime || ""}`;

    const tbody = $("ops-services-tbody");
    tbody.innerHTML = (data.services || [])
      .map((s) => {
        const active = s.state === "active";
        const badge = active
          ? `<span class="badge badge-ok">运行中</span>`
          : `<span class="badge badge-neutral">${esc(s.state)}</span>`;
        return `
          <tr>
            <td class="mono">${esc(s.unit)}</td>
            <td>${badge}</td>
            <td class="col-actions">
              <button class="btn btn-sm btn-ghost" data-svc-unit="${esc(s.unit)}" data-svc-act="restart" type="button">重启</button>
              <button class="btn btn-sm btn-ghost" data-svc-unit="${esc(s.unit)}" data-svc-act="${active ? "stop" : "start"}" type="button">${active ? "停止" : "启动"}</button>
            </td>
          </tr>`;
      })
      .join("");
  }

  async function loadOpsFiles(pathStr) {
    const path = pathStr || $("fs-path-input").value.trim() || "/opt/doso";
    const data = await apiFetch("/api/ops/files/list", { json: { target: currentOpsTarget(), path } });
    STATE.opsPath = data.path;
    $("fs-path-input").value = data.path;
    $("btn-fs-up").disabled = !data.parent;
    $("btn-fs-up").dataset.parent = data.parent || "";

    const tbody = $("ops-files-tbody");
    if (!data.entries.length) {
      tbody.innerHTML = `<tr><td colspan="5" class="empty-cell">空目录</td></tr>`;
      return;
    }
    tbody.innerHTML = data.entries
      .map((e) => {
        const nameCell = e.isDir
          ? `<button type="button" class="dir-link" data-fs-open-dir="${esc(e.path)}">${esc(e.name)}/</button>`
          : `<span class="mono">${esc(e.name)}</span>`;
        const actions = e.isDir
          ? `<button class="btn btn-sm btn-danger" data-fs-del="${esc(e.path)}" type="button">删除</button>`
          : `<button class="btn btn-sm btn-ghost" data-fs-edit="${esc(e.path)}" type="button">编辑</button>
             <button class="btn btn-sm btn-ghost" data-fs-dl="${esc(e.path)}" type="button">下载</button>
             <button class="btn btn-sm btn-danger" data-fs-del="${esc(e.path)}" type="button">删除</button>`;
        return `
          <tr>
            <td>${nameCell}</td>
            <td>${e.isDir ? "—" : esc(formatBytes(e.sizeBytes))}</td>
            <td class="mono">${esc(e.mode)}</td>
            <td>${esc(formatTime(e.modifiedAtMs))}</td>
            <td class="col-actions">${actions}</td>
          </tr>`;
      })
      .join("");
  }

  async function loadOpsCanConfig(silent = false) {
    const meta = $("ops-can-meta");
    const chips = $("ops-can-ifaces");
    if (!meta || !chips) return;
    try {
      const data = await apiFetch("/api/ops/can/get", { json: { target: currentOpsTarget() } });
      const m = data.mapping || {};
      if (m.fr) $("ops-can-fr").value = m.fr;
      if (m.fl) $("ops-can-fl").value = m.fl;
      if (m.rr) $("ops-can-rr").value = m.rr;
      if (m.rl) $("ops-can-rl").value = m.rl;
      const srcLabel = data.source === "env" ? "环境变量" : data.source === "yaml" ? "硬件配置" : "默认映射";
      meta.textContent = `${m.fr || "—"},${m.fl || "—"},${m.rr || "—"},${m.rl || "—"} · 来源：${srcLabel}`;
      const ifaces = data.interfaces || [];
      if (!ifaces.length) {
        chips.innerHTML = `<span class="sub-line">未检测到在线 CAN 网卡</span>`;
      } else {
        chips.innerHTML = ifaces
          .map((it) => {
            const cls = it.state === "UP" ? "badge-ok" : "badge-warn";
            const aliasTxt = it.alias ? ` · ${esc(it.alias)}` : "";
            return `<span class="badge ${cls} mono">${esc(it.iface)} ${esc(it.state)}${aliasTxt}</span>`;
          })
          .join("");
      }
      if (!silent) toast("已读取机载 CAN 映射", "ok");
    } catch (err) {
      meta.textContent = "读取失败";
      if (!silent) toast(err.message, "err");
    }
  }

  async function saveOpsCanConfig() {
    if (!STATE.opsConnected) {
      toast("请先连接机器狗", "err");
      return;
    }
    const mapping = {
      fr: $("ops-can-fr").value,
      fl: $("ops-can-fl").value,
      rr: $("ops-can-rr").value,
      rl: $("ops-can-rl").value,
    };
    const vals = [mapping.fr, mapping.fl, mapping.rr, mapping.rl];
    if (new Set(vals).size !== 4) {
      toast("四条腿的 CAN 通道不能重复", "err");
      return;
    }
    const restart = Boolean($("ops-can-restart")?.checked);
    const label = `FR=${mapping.fr}, FL=${mapping.fl}, RR=${mapping.rr}, RL=${mapping.rl}`;
    const confirmMsg = restart
      ? `确认将 CAN 映射保存为 ${label} 并重启主控？`
      : `确认将 CAN 映射保存为 ${label}（不重启主控）？`;
    if (!window.confirm(confirmMsg)) return;

    const btn = $("btn-ops-can-save");
    btn.disabled = true;
    try {
      const res = await apiFetch("/api/ops/can/set", {
        json: { target: currentOpsTarget(), mapping, restartBrainstem: restart },
      });
      const h = res.health || {};
      const onlineOk = h.onlineMask === 65535 ? " · 16轴在线" : "";
      toast(`CAN 映射已保存 (${res.envValue})${onlineOk}`, "ok");
      await loadOpsStatus();
      await loadOpsCanConfig(true);
    } catch (err) {
      toast(err.message, "err");
    } finally {
      btn.disabled = false;
    }
  }

  async function connectOpsRobot() {
    const btn = $("btn-ops-connect");
    btn.disabled = true;
    try {
      await loadOpsStatus();
      await Promise.all([loadOpsFiles(STATE.opsPath), loadOpsCanConfig(true)]);
      toast("已连接机器狗", "ok");
    } catch (err) {
      toast(err.message, "err");
    } finally {
      btn.disabled = false;
    }
  }

  // Publish Robot Drawer helpers
  function suggestNextReleaseMeta() {
    const releases = STATE.overview?.releases || [];
    const maxSeq = releases.reduce((acc, r) => Math.max(acc, Number(r.sequence || 0)), 0);
    $("pub-sequence").value = String(maxSeq + 1);
    if (!$("pub-version").value) $("pub-version").value = "0.2.0";
    const cfg = STATE.overview?.config;
    if (cfg) {
      $("pub-model").value = cfg.defaultModel || "THUNDER 01";
      $("pub-hw").value = cfg.defaultHardwareRevision || "rdk-s100p";
    }
    STATE.pubReleaseIdTouched = false;
    updateAutoReleaseId();
  }

  function updateAutoReleaseId() {
    if (STATE.pubReleaseIdTouched) return;
    const type = $("pub-type").value;
    const prefix = type === "policy_package" ? "policy" : type === "component_release" ? "comp" : "brainstem";
    const ver = ($("pub-version").value || "0.1.0").trim().replace(/^v/, "");
    const ch = $("pub-channel").value || "qa";
    const seq = $("pub-sequence").value || "1";
    $("pub-release-id").value = `${prefix}-${ver}-${ch}-s${seq}`;
  }

  function setPubSourceMode(mode) {
    STATE.pubSourceMode = mode;
    document.querySelectorAll("#pub-source-tabs .seg-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.source === mode);
    });
    $("pane-local-dir").classList.toggle("hidden", mode !== "local_dir");
    $("pane-upload").classList.toggle("hidden", mode !== "upload");
    $("pane-local-file").classList.toggle("hidden", mode !== "local_file");
    $("pane-github").classList.toggle("hidden", mode !== "github");
    if ($("pub-sync-github")) {
      $("pub-sync-github").checked = mode !== "github";
    }
    if (mode === "github" && !STATE.ghReleases.length) {
      loadGithubReleases(true);
    }
  }

  function applySelectedGithubRelease() {
    const tag = $("pub-gh-release").value;
    const rel = STATE.ghReleases.find((r) => r.tagName === tag);
    const assetSel = $("pub-gh-asset");
    const meta = $("pub-gh-meta");
    if (!rel) {
      assetSel.innerHTML = `<option value="">暂无可用产物</option>`;
      meta.textContent = "未找到可导入的 Release 资产";
      return;
    }
    assetSel.innerHTML = rel.assets
      .map(
        (a) =>
          `<option value="${esc(a.id)}" data-name="${esc(a.name)}" data-sha="${esc(a.sha256 || "")}">${esc(
            a.name
          )} (${formatBytes(a.sizeBytes)})</option>`
      )
      .join("");
    const first = rel.assets[0];
    $("pub-type").value = "brainstem_release";
    syncPubTypeFields();
    if (rel.version) $("pub-version").value = rel.version;
    if (rel.suggestedChannel) $("pub-channel").value = rel.suggestedChannel;
    if (first?.name?.toLowerCase().includes("linux-arm64")) {
      $("pub-hw").value = "arm64-universal";
    }
    STATE.pubReleaseIdTouched = false;
    updateAutoReleaseId();
    const publishedText = rel.publishedAt ? formatTime(Date.parse(rel.publishedAt)) : "";
    meta.textContent = `${rel.tagName} · ${publishedText}${first?.sha256 ? ` · SHA-256 ${first.sha256.slice(0, 12)}` : ""}`;
  }

  async function loadGithubReleases(silent = false) {
    const repoInput = $("pub-gh-repo");
    const repo = (repoInput.value || STATE.overview?.config?.githubRepo || "Kitjesen/brainstem").trim();
    repoInput.value = repo;
    const btn = $("btn-pub-gh-refresh");
    const meta = $("pub-gh-meta");
    btn.disabled = true;
    meta.textContent = `正在从 ${repo} 读取 Release 列表…`;
    try {
      const data = await apiFetch(`/api/github/releases?repo=${encodeURIComponent(repo)}`);
      STATE.ghReleases = data.releases || [];
      STATE.ghRepoLoaded = data.repo || repo;
      const relSel = $("pub-gh-release");
      if (!STATE.ghReleases.length) {
        relSel.innerHTML = `<option value="">暂无 Release</option>`;
        $("pub-gh-asset").innerHTML = `<option value="">—</option>`;
        meta.textContent = `${STATE.ghRepoLoaded} 暂无可导入的压缩包`;
        return;
      }
      relSel.innerHTML = STATE.ghReleases
        .map(
          (r, idx) =>
            `<option value="${esc(r.tagName)}">${esc(r.tagName)}${idx === 0 ? " (最新)" : ""} · ${esc(
              r.name
            )}</option>`
        )
        .join("");
      applySelectedGithubRelease();
      if (!silent) toast(`已加载 ${STATE.ghReleases.length} 个 GitHub Release`, "ok");
    } catch (err) {
      meta.textContent = err.message;
      if (!silent) toast(err.message, "err");
    } finally {
      btn.disabled = false;
    }
  }

  async function inspectAndShowPath(pathStr, metaEl) {
    if (!pathStr.trim()) {
      metaEl.textContent = "";
      return;
    }
    try {
      const info = await apiFetch("/api/inspect-path", { json: { path: pathStr } });
      if (!info.exists) {
        metaEl.textContent = "路径不存在";
        return;
      }
      if (info.isDir) {
        const tag = info.hasBrainstemBin
          ? "检测到核心固件"
          : info.hasPolicyYaml
          ? "检测到运动策略"
          : `包含 ${info.fileCount} 个文件`;
        metaEl.textContent = `${tag} · 共 ${info.fileCount} 个文件`;
        if (info.hasBrainstemBin) $("pub-type").value = "brainstem_release";
        else if (info.hasPolicyYaml) $("pub-type").value = "policy_package";
        syncPubTypeFields();
        updateAutoReleaseId();
      } else {
        metaEl.textContent = `${info.name} · ${formatBytes(info.sizeBytes)} · SHA-256 ${info.sha256.slice(0, 12)}`;
      }
    } catch (err) {
      metaEl.textContent = err.message;
    }
  }

  function syncPubTypeFields() {
    const t = $("pub-type").value;
    $("pub-policy-slot-wrap").classList.toggle("hidden", t !== "policy_package");
    $("pub-component-wrap").classList.toggle("hidden", t !== "component_release");
  }

  function syncPubDispatchFields() {
    const m = $("pub-dispatch-mode").value;
    $("pub-device-wrap").classList.toggle("hidden", m !== "device");
    $("pub-rollout-wrap").classList.toggle("hidden", m !== "rollout");
  }

  async function submitRobotPublish(dryRun) {
    const ghAssetSel = $("pub-gh-asset");
    const ghOpt = ghAssetSel?.selectedOptions?.[0];
    const payload = {
      artifactType: $("pub-type").value,
      channel: $("pub-channel").value,
      version: $("pub-version").value.trim(),
      sequence: Number($("pub-sequence").value),
      releaseId: $("pub-release-id").value.trim(),
      sourceMode: STATE.pubSourceMode,
      localPath: STATE.pubSourceMode === "local_dir" ? $("pub-dir-path").value.trim() : $("pub-file-path").value.trim(),
      uploadId: STATE.pubUpload?.uploadId || "",
      githubRepo: $("pub-gh-repo")?.value.trim() || "",
      githubAssetId: Number(ghAssetSel?.value || 0),
      githubAssetName: ghOpt?.dataset?.name || "",
      githubAssetSha256: ghOpt?.dataset?.sha || "",
      policySlot: $("pub-policy-slot").value.trim(),
      component: $("pub-component").value.trim(),
      dispatchMode: $("pub-dispatch-mode").value,
      deviceId: $("pub-device-id").value.trim(),
      rolloutId: $("pub-rollout-id").value.trim(),
      model: $("pub-model").value.trim(),
      hardwareRevision: $("pub-hw").value.trim(),
      minBattery: Number($("pub-min-battery").value || 20),
      minAppVersion: $("pub-min-app-version")?.value.trim() || "",
      requires: $("pub-requires")?.value.trim() || "",
      objectKey: $("pub-object-key").value.trim(),
      changelog: $("pub-changelog")?.value.trim() || "",
      syncGithubRelease: $("pub-sync-github") ? $("pub-sync-github").checked : STATE.pubSourceMode !== "github",
      githubReleaseRepo: $("pub-sync-github-repo")?.value.trim() || "",
      overwrite: $("pub-overwrite").checked,
      dryRun,
    };

    const btnSub = $("btn-pub-submit");
    const btnDry = $("btn-pub-dryrun");
    const resultEl = $("robot-publish-result");
    btnSub.disabled = true;
    btnDry.disabled = true;
    resultEl.innerHTML = `<div>正在执行发布流程…</div>`;
    resultEl.classList.remove("hidden");
    try {
      const res = await apiFetch("/api/releases/publish", { json: payload });
      renderSteps(resultEl, res.steps, dryRun ? "预检通过，未修改云端状态" : `版本 ${res.releaseId} 已就绪`);
      if (!dryRun && res.releaseId) {
        const actions = document.createElement("div");
        actions.style.cssText = "display:flex;flex-wrap:wrap;gap:8px;margin-top:10px;";
        actions.innerHTML = `
          <button class="btn btn-primary btn-sm" type="button" data-quick-push-release="${esc(res.releaseId)}">立即推送测试机</button>
          <button class="btn btn-ghost btn-sm" type="button" data-quick-rollout-release="${esc(res.releaseId)}">创建灰度</button>`;
        resultEl.appendChild(actions);
      }
      toast(dryRun ? "预检通过" : `版本 ${res.releaseId} 发布成功`, "ok");
      if (!dryRun) {
        await refreshAll(true);
      }
    } catch (err) {
      resultEl.innerHTML = `<div style="color:var(--err-text)">${esc(err.message)}</div>`;
      toast(err.message, "err");
    } finally {
      btnSub.disabled = false;
      btnDry.disabled = false;
    }
  }

  function renderPushPreflight(deviceId, liveItem = null) {
    const box = $("push-preflight-box");
    if (!box) return;
    const cleanId = String(deviceId || "").trim();
    if (!cleanId) {
      STATE.pushPreflight = null;
      box.className = "preflight-box hidden";
      box.innerHTML = "";
      return;
    }
    const fleet = mergeFleetDevices(STATE.overview);
    const dev = fleet.find((d) => d.deviceId === cleanId);
    const pf = liveItem?.preflight || (dev ? getDevicePreflight(dev) : null);
    STATE.pushPreflight = pf ? { deviceId: cleanId, preflight: pf } : null;
    if (!pf) {
      box.className = "preflight-box preflight-warn";
      box.innerHTML = `<div class="preflight-head"><strong>安全预检</strong><span class="badge badge-warn">未上报心跳</span></div>`;
      return;
    }
    const cls = pf.status === "blocked" ? "preflight-blocked" : pf.status === "warn" ? "preflight-warn" : "preflight-ok";
    const statusBadge =
      pf.status === "blocked"
        ? `<span class="badge badge-err">存在风险</span>`
        : pf.status === "warn"
        ? `<span class="badge badge-warn">注意状态</span>`
        : `<span class="badge badge-ok">安全就绪</span>`;
    const issueBadges = (pf.issues || [])
      .map((it) => `<span class="badge ${it.level === "blocker" ? "badge-err" : "badge-warn"}">${esc(it.label)}</span>`)
      .join("");
    const vbusNum = typeof pf.vbusMinV === "number" && pf.vbusMinV > 0 ? pf.vbusMinV : null;
    const vbusCls = vbusNum !== null ? (vbusNum < 44.0 ? "v-err" : "v-ok") : "";
    const vbusTxt =
      vbusNum !== null
        ? `${vbusNum.toFixed(1)}V${typeof pf.batteryPercent === "number" ? ` · ${pf.batteryPercent}%` : ""}`
        : typeof pf.batteryPercent === "number"
        ? `${pf.batteryPercent}%`
        : "—";
    const motorCls = pf.motorOutputEnabled === true ? "v-err" : pf.motorOutputEnabled === false ? "v-ok" : "";
    const motorTxt = pf.motorOutputEnabled === true ? "使能中" : pf.motorOutputEnabled === false ? "已关闭" : "—";
    const poseCls = pf.cmsState ? (pf.cmsState === "grounded" ? "v-ok" : "v-err") : "";
    const poseTxt = pf.cmsState === "grounded" ? "已趴伏" : pf.cmsState || "—";
    const recCls = pf.recoveryRequired ? "v-err" : "v-ok";
    const recTxt = pf.recoveryRequired ? "恢复锁定" : "正常";
    const fwVer = liveItem?.firmwareVersion || dev?.otaStatus?.firmwareVersion || "—";
    const agVer = liveItem?.agentVersion || dev?.agentVersion || "";
    const agSha = liveItem?.agentGitSha || dev?.agentGitSha || "";
    const metaParts = [`当前固件 ${fwVer}`];
    if (agVer) metaParts.push(`代理 ${agVer}${agSha ? ` (${agSha.slice(0, 7)})` : ""}`);
    if (pf.localJobPhase) {
      const phLabel = PHASE_MAP[pf.localJobPhase]?.label || pf.localJobPhase;
      metaParts.push(`本地任务 ${phLabel}${pf.localJobError ? ` · ${pf.localJobError}` : ""}`);
    }
    box.className = `preflight-box ${cls}`;
    box.innerHTML = `
      <div class="preflight-head">
        <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;">
          <strong>安全预检</strong>
          ${statusBadge}
          ${issueBadges}
        </div>
        ${
          pf.recoveryRequired
            ? `<button class="btn btn-sm btn-danger" data-clear-recovery-dev="${esc(cleanId)}" type="button">解除恢复锁定</button>`
            : ""
        }
      </div>
      <div class="preflight-grid">
        <div class="preflight-kv"><span class="preflight-k">电压/电量</span><span class="preflight-v ${vbusCls}">${esc(vbusTxt)}</span></div>
        <div class="preflight-kv"><span class="preflight-k">电机输出</span><span class="preflight-v ${motorCls}">${esc(motorTxt)}</span></div>
        <div class="preflight-kv"><span class="preflight-k">当前姿态</span><span class="preflight-v ${poseCls}">${esc(poseTxt)}</span></div>
        <div class="preflight-kv"><span class="preflight-k">恢复状态</span><span class="preflight-v ${recCls}">${esc(recTxt)}</span></div>
      </div>
      <div class="sub-line" style="margin-top:6px;">${esc(metaParts.join(" · "))}</div>
    `;
  }

  async function refreshPushPreflightLive(deviceId) {
    const cleanId = String(deviceId || "").trim();
    if (!cleanId) return;
    try {
      const res = await apiFetch("/api/fleet/preflight", { json: { deviceIds: [cleanId] } });
      if (($("push-device-id")?.value || "").trim() !== cleanId) return;
      const item = (res.devices || []).find((x) => x.deviceId === cleanId);
      if (item) renderPushPreflight(cleanId, item);
    } catch {
      // Keep cached overview preflight state
    }
  }

  async function openPushDrawer({ deviceId = "", releaseId = "" } = {}) {
    $("push-device-id").value = deviceId;
    renderPushPreflight(deviceId);
    const select = $("push-release-id");
    let items = STATE.overview?.releases || [];
    if (deviceId) {
      void refreshPushPreflightLive(deviceId);
      try {
        const compat = await apiFetch(`/api/devices/${encodeURIComponent(deviceId)}/releases`);
        if (Array.isArray(compat) && compat.length) items = compat;
      } catch {
        // Fallback to global catalog
      }
    }
    const sorted = [...items].sort((a, b) => Number(b.sequence || 0) - Number(a.sequence || 0));
    if (!sorted.length) {
      select.innerHTML = `<option value="">暂无可推送版本</option>`;
    } else {
      select.innerHTML = sorted
        .map(
          (r) =>
            `<option value="${esc(r.releaseId)}" ${r.releaseId === releaseId ? "selected" : ""}>${esc(
              r.releaseId
            )} · v${esc(r.version)} (${esc(r.channel)})</option>`
        )
        .join("");
    }
    openDrawer("drawer-push");
  }

  function openRolloutDrawer(releaseId = "") {
    const items = [...(STATE.overview?.releases || [])].sort((a, b) => Number(b.sequence || 0) - Number(a.sequence || 0));
    const select = $("ro-release-id");
    if (!items.length) {
      select.innerHTML = `<option value="">暂无可用版本</option>`;
    } else {
      select.innerHTML = items
        .map(
          (r) =>
            `<option value="${esc(r.releaseId)}" ${r.releaseId === releaseId ? "selected" : ""}>${esc(
              r.releaseId
            )} · v${esc(r.version)}</option>`
        )
        .join("");
    }
    $("ro-id").value = "";
    openDrawer("drawer-rollout");
  }

  async function submitAndroidPublish(dryRun) {
    const payload = {
      sourceMode: STATE.apkSourceMode,
      uploadId: STATE.apkUpload?.uploadId || "",
      localPath: STATE.apkLocalPath,
      channel: $("apk-channel").value,
      versionName: $("apk-version-name").value.trim(),
      versionCode: Number($("apk-version-code").value),
      minSupportedCode: Number($("apk-min-code").value || 0),
      mandatory: $("apk-mandatory").checked,
      changelog: $("apk-changelog").value.trim(),
      objectKey: $("apk-object-key").value.trim(),
      githubRepo: $("apk-github-repo")?.value.trim() || "",
      syncGithubRelease: $("apk-sync-github") ? $("apk-sync-github").checked : true,
      overwrite: $("apk-overwrite").checked,
      dryRun,
    };

    const btnSub = $("btn-apk-submit");
    const btnDry = $("btn-apk-dryrun");
    const resultEl = $("apk-publish-result");
    btnSub.disabled = true;
    btnDry.disabled = true;
    resultEl.innerHTML = `<div>正在上传并发布…</div>`;
    resultEl.classList.remove("hidden");
    try {
      const res = await apiFetch("/api/android/publish", { json: payload });
      renderSteps(resultEl, res.steps, dryRun ? "预检通过，未上传云端" : "客户端现在即可检测到新版本");
      toast(dryRun ? "APK 预检通过" : "App 新版本已上线", "ok");
      if (!dryRun) await refreshAll(true);
    } catch (err) {
      resultEl.innerHTML = `<div style="color:var(--err-text)">${esc(err.message)}</div>`;
      toast(err.message, "err");
    } finally {
      btnSub.disabled = false;
      btnDry.disabled = false;
    }
  }

  // ---------- Cloud Server & Private OSS Management ----------
  const OSS_CAT_LABELS = {
    firmware: { label: "固件", cls: "badge-info" },
    apps: { label: "App", cls: "badge-ok" },
    files: { label: "文件", cls: "badge-neutral" },
  };

  async function copyTextSafe(text, okMsg) {
    try {
      await navigator.clipboard.writeText(text);
      toast(okMsg, "ok");
    } catch {
      window.prompt("请复制以下链接", text);
    }
  }

  function setCloudTab(tab) {
    const valid = new Set(["server", "files", "shell", "oss"]);
    STATE.cloudTab = valid.has(tab) ? tab : "server";
    document.querySelectorAll("#cloud-subtabs .hub-tab").forEach((b) => {
      b.classList.toggle("active", b.dataset.cloudTab === STATE.cloudTab);
    });
    $("cloud-pane-server").classList.toggle("active", STATE.cloudTab === "server");
    $("cloud-pane-files").classList.toggle("active", STATE.cloudTab === "files");
    $("cloud-pane-shell").classList.toggle("active", STATE.cloudTab === "shell");
    $("cloud-pane-oss").classList.toggle("active", STATE.cloudTab === "oss");
    if (STATE.cloudTab === "server" && !STATE.cloudLoaded) {
      loadCloudServerStatus(true);
    } else if (STATE.cloudTab === "files" && !STATE.cloudFilesLoaded) {
      loadCloudFiles(STATE.cloudPath);
    } else if (STATE.cloudTab === "shell") {
      const cfg = STATE.overview?.config;
      if (cfg && $("cloud-shell-host-meta")) {
        $("cloud-shell-host-meta").textContent = `${cfg.opsJumpUser || "admin"}@${cfg.opsJumpHost || "47.103.89.137"}`;
      }
      setTimeout(() => $("cloud-shell-input")?.focus(), 40);
    } else if (STATE.cloudTab === "oss" && !STATE.ossLoaded) {
      loadOssObjects(true);
    }
  }

  function renderCloudQuickDirs() {
    const wrap = $("cloud-quick-dirs");
    if (!wrap) return;
    wrap.innerHTML = (STATE.cloudQuickDirs || [])
      .map((d) => `<button type="button" class="chip-btn" data-cloud-quick-dir="${esc(d.path)}">${esc(d.label)}</button>`)
      .join("");
  }

  async function loadCloudFiles(pathStr) {
    const targetPath = (pathStr || STATE.cloudPath || "/opt/doso").trim();
    const tbody = $("cloud-files-tbody");
    tbody.innerHTML = `<tr><td colspan="5" class="empty-cell">正在读取目录…</td></tr>`;
    try {
      const res = await apiFetch("/api/cloud/files/list", { json: { path: targetPath } });
      STATE.cloudPath = res.path;
      STATE.cloudFilesLoaded = true;
      if (Array.isArray(res.quickDirs) && res.quickDirs.length) {
        STATE.cloudQuickDirs = res.quickDirs;
        renderCloudQuickDirs();
      }
      $("cfs-path-input").value = res.path;
      $("btn-cfs-up").disabled = !res.parent;
      $("btn-cfs-up").dataset.parent = res.parent || "";
      const entries = res.entries || [];
      if (!entries.length) {
        tbody.innerHTML = `<tr><td colspan="5" class="empty-cell">空目录</td></tr>`;
        return;
      }
      tbody.innerHTML = entries
        .map((f) => {
          const nameCell = f.isDir
            ? `<button class="dir-link" data-cfs-open-dir="${esc(f.path)}" type="button">${esc(f.name)}/</button>`
            : `<span class="mono">${esc(f.name)}</span>${f.isLink ? ` <span class="badge badge-neutral">链接</span>` : ""}`;
          const acts = f.isDir
            ? `<button class="btn btn-sm btn-ghost" data-cfs-open-dir="${esc(f.path)}" type="button">打开</button>
               <button class="btn btn-sm btn-danger" data-cfs-del="${esc(f.path)}" type="button">删除</button>`
            : `<button class="btn btn-sm btn-ghost" data-cfs-edit="${esc(f.path)}" type="button">编辑</button>
               <button class="btn btn-sm btn-ghost" data-cfs-dl="${esc(f.path)}" type="button">下载</button>
               <button class="btn btn-sm btn-danger" data-cfs-del="${esc(f.path)}" type="button">删除</button>`;
          return `
            <tr>
              <td>${nameCell}</td>
              <td class="mono">${f.isDir ? "—" : formatBytes(f.sizeBytes)}</td>
              <td class="mono">${esc(f.mode)}</td>
              <td class="sub-line">${formatTime(f.modifiedAtMs)}</td>
              <td class="col-actions">${acts}</td>
            </tr>`;
        })
        .join("");
    } catch (err) {
      tbody.innerHTML = `<tr><td colspan="5" class="empty-cell">${esc(err.message)}</td></tr>`;
      toast(err.message, "err");
    }
  }

  async function runCloudShellCommand(rawCmd) {
    const cmd = String(rawCmd || "").trim();
    if (!cmd) return;
    const term = $("cloud-term-output");
    const runBtn = $("btn-cloud-shell-run");
    const input = $("cloud-shell-input");
    if (!STATE.cloudShellHistory.length || STATE.cloudShellHistory[STATE.cloudShellHistory.length - 1] !== cmd) {
      STATE.cloudShellHistory.push(cmd);
      if (STATE.cloudShellHistory.length > 50) STATE.cloudShellHistory.shift();
    }
    STATE.cloudShellHistIdx = STATE.cloudShellHistory.length;

    const entry = document.createElement("div");
    entry.className = "term-entry";
    entry.innerHTML = `<div class="term-cmd">${esc(STATE.cloudShellCwd)} $ ${esc(cmd)}</div><div class="term-meta">执行中…</div>`;
    term.appendChild(entry);
    term.scrollTop = term.scrollHeight;
    runBtn.disabled = true;
    input.disabled = true;
    try {
      const res = await apiFetch("/api/cloud/exec", {
        json: { command: cmd, cwd: STATE.cloudShellCwd, timeoutSeconds: 30 },
      });
      if (res.nextCwd) {
        STATE.cloudShellCwd = res.nextCwd;
        $("cloud-shell-cwd").textContent = res.nextCwd;
      }
      const parts = [`<div class="term-cmd">${esc(res.cwd)} $ ${esc(res.command)}</div>`];
      if (res.stdout) parts.push(`<pre class="term-out">${esc(res.stdout)}</pre>`);
      if (res.stderr) parts.push(`<pre class="term-err">${esc(res.stderr)}</pre>`);
      parts.push(`<div class="term-meta">exit ${res.exitCode} · ${res.durationMs} ms${res.truncated ? " · 已截断" : ""}</div>`);
      entry.innerHTML = parts.join("");
    } catch (err) {
      entry.innerHTML = `<div class="term-cmd">${esc(STATE.cloudShellCwd)} $ ${esc(cmd)}</div><pre class="term-err">${esc(
        err.message
      )}</pre>`;
      toast(err.message, "err");
    } finally {
      runBtn.disabled = false;
      input.disabled = false;
      input.value = "";
      input.focus();
      term.scrollTop = term.scrollHeight;
    }
  }

  function renderCloudServerStatus(data) {
    if (!data) return;
    const host = data.host || {};
    const probes = data.probes || [];
    const okProbes = probes.filter((p) => p.ok).length;

    if (data.sshOk) {
      $("cloud-st-load").textContent = Number(host.load1 || 0).toFixed(2);
      $("cloud-st-load-sub").textContent = `${host.cpuCores || 0} 核 · ${host.uptime || "在线"}`;
      $("cloud-st-mem").textContent = `${host.memPercent ?? 0}%`;
      $("cloud-st-mem-sub").textContent = `${formatBytes(host.memUsedBytes)} / ${formatBytes(host.memTotalBytes)}`;
      $("cloud-st-disk").textContent = `${host.diskPercent ?? 0}%`;
      $("cloud-st-disk-sub").textContent = `可用 ${formatBytes(host.diskAvailBytes)}`;
      $("cloud-host-meta").textContent = `${host.hostname || host.address || ""} · ${formatTime(data.checkedAtMs)}`;
    } else {
      $("cloud-st-load").textContent = "未连接";
      $("cloud-st-load-sub").textContent = data.sshError || "请检查系统配置中的跳板密钥";
      $("cloud-st-mem").textContent = "—";
      $("cloud-st-mem-sub").textContent = "—";
      $("cloud-st-disk").textContent = "—";
      $("cloud-st-disk-sub").textContent = "—";
      $("cloud-host-meta").textContent = host.address || "";
    }

    $("cloud-st-probes").textContent = `${okProbes} / ${probes.length}`;
    $("cloud-st-probes").classList.toggle("metric-value-err", okProbes < probes.length);
    $("cloud-st-probes-sub").textContent = okProbes === probes.length ? "公网正常" : "存在异常";

    $("cloud-probes-grid").innerHTML = probes.length
      ? probes
          .map(
            (p) => `
            <div class="probe-card">
              <div>
                <div class="probe-title">${esc(p.label)}</div>
                <div class="sub-line mono">${esc(p.detail || "")}${p.latencyMs != null ? ` · ${p.latencyMs} ms` : ""}</div>
              </div>
              <span class="badge ${p.ok ? "badge-ok" : "badge-err"}">${p.ok ? "正常" : "异常"}</span>
            </div>`
          )
          .join("")
      : `<div class="probe-card"><span class="sub-line">暂无探针数据</span></div>`;

    const tbody = $("cloud-services-tbody");
    const rows = [
      ...(data.systemd || []).map((s) => ({
        kind: "systemd",
        kindLabel: "系统",
        name: s.name,
        label: s.label,
        healthy: s.healthy,
        stateText: s.activeState === "active" ? "运行中" : s.activeState || "未知",
        subText: s.subState || "",
        actions: s.allowedActions || [],
      })),
      ...(data.docker || []).map((c) => ({
        kind: "docker",
        kindLabel: "容器",
        name: c.name,
        label: c.label,
        healthy: c.healthy,
        stateText: c.healthy ? "运行中" : c.state || "异常",
        subText: c.status || "",
        actions: c.allowedActions || [],
      })),
    ];

    if (!rows.length) {
      tbody.innerHTML = `<tr><td colspan="4" class="empty-cell">${esc(data.sshError || "未获取到云端服务状态")}</td></tr>`;
      return;
    }

    tbody.innerHTML = rows
      .map((r) => {
        const actionBtns = r.actions
          .map((act) => {
            const label = act === "reload" ? "重载" : "重启";
            return `<button class="btn btn-sm btn-ghost" data-cloud-svc-kind="${esc(r.kind)}" data-cloud-svc-name="${esc(
              r.name
            )}" data-cloud-svc-act="${esc(act)}" type="button">${label}</button>`;
          })
          .join("");
        const guardTag = r.actions.length ? "" : `<span class="badge badge-neutral">受保护</span>`;
        return `
          <tr>
            <td>
              <div><strong>${esc(r.label)}</strong></div>
              <div class="sub-line mono">${esc(r.name)}</div>
            </td>
            <td><span class="badge badge-neutral">${r.kindLabel}</span></td>
            <td>
              <span class="badge ${r.healthy ? "badge-ok" : "badge-err"}">${esc(r.stateText)}</span>
              ${r.subText ? `<div class="sub-line">${esc(r.subText)}</div>` : ""}
            </td>
            <td class="col-actions">
              ${guardTag}
              ${actionBtns}
              <button class="btn btn-sm btn-ghost" data-cloud-log-kind="${esc(r.kind)}" data-cloud-log-name="${esc(
          r.name
        )}" data-cloud-log-label="${esc(r.label)}" type="button">日志</button>
            </td>
          </tr>`;
      })
      .join("");
  }

  async function loadCloudServerStatus(silent = false) {
    const btn = $("btn-cloud-refresh");
    if (btn) {
      btn.disabled = true;
      btn.textContent = "体检中…";
    }
    try {
      const data = await apiFetch("/api/cloud/status");
      STATE.cloudStatus = data;
      STATE.cloudLoaded = true;
      renderCloudServerStatus(data);
      if (!silent) toast("云端体检已更新", "ok");
    } catch (err) {
      if (!silent) toast(err.message, "err");
      $("cloud-services-tbody").innerHTML = `<tr><td colspan="4" class="empty-cell">${esc(err.message)}</td></tr>`;
    } finally {
      if (btn) {
        btn.disabled = false;
        btn.textContent = "刷新体检";
      }
    }
  }

  async function reloadCloudLogs() {
    const target = STATE.cloudLogTarget;
    if (!target) return;
    const box = $("cloud-log-output");
    box.textContent = "正在拉取日志…";
    try {
      const res = await apiFetch("/api/cloud/logs", {
        json: {
          kind: target.kind,
          name: target.name,
          lines: Number($("cloud-log-lines").value || 120),
          keyword: $("cloud-log-keyword").value.trim(),
        },
      });
      box.textContent = res.text || "无匹配日志";
      box.scrollTop = box.scrollHeight;
    } catch (err) {
      box.textContent = err.message;
      toast(err.message, "err");
    }
  }

  function syncOssAutoKey() {
    if (STATE.ossKeyTouched || !STATE.ossSelectedName) return;
    const dir = $("oss-prefix-dir").value || "files/";
    $("oss-object-key").value = `${dir}${STATE.ossSelectedName}`;
  }

  function renderOssObjects() {
    const data = STATE.ossData;
    if (!data) return;
    const objects = data.objects || [];
    const byCat = data.byCategory || {};
    const fw = byCat.firmware || { count: 0, sizeBytes: 0 };
    const apps = byCat.apps || { count: 0, sizeBytes: 0 };
    const files = byCat.files || { count: 0, sizeBytes: 0 };

    $("oss-stat-count").textContent = String(data.totalCount || 0);
    $("oss-stat-size").textContent = formatBytes(data.totalSizeBytes || 0);
    $("oss-stat-fw").textContent = `${fw.count} 个 · ${formatBytes(fw.sizeBytes)}`;
    $("oss-stat-other").textContent = `${apps.count + files.count} 个 · ${formatBytes(apps.sizeBytes + files.sizeBytes)}`;
    $("oss-bucket-meta").textContent = `${data.bucket || ""}${data.endpoint ? ` · ${data.endpoint}` : ""}`;
    if ($("tab-count-oss")) $("tab-count-oss").textContent = String(data.totalCount || 0);

    const unusedList = objects.filter((obj) => !obj.protected && !obj.releaseTag);
    const unusedBytes = unusedList.reduce((sum, obj) => sum + Number(obj.sizeBytes || 0), 0);
    const cleanupBtn = $("btn-oss-cleanup");
    if (cleanupBtn) {
      cleanupBtn.disabled = unusedList.length === 0;
      cleanupBtn.textContent = unusedList.length > 0
        ? `清理闲置包 (${unusedList.length} · ${formatBytes(unusedBytes)})`
        : "无闲置包";
    }

    const q = ($("oss-search").value || "").trim().toLowerCase();
    const filtered = objects.filter((obj) => {
      if (STATE.ossFilter === "protected" && !obj.protected) return false;
      if (STATE.ossFilter === "unused" && (obj.protected || obj.releaseTag)) return false;
      if (
        STATE.ossFilter !== "all" &&
        STATE.ossFilter !== "protected" &&
        STATE.ossFilter !== "unused" &&
        obj.category !== STATE.ossFilter
      ) {
        return false;
      }
      if (!q) return true;
      return (
        String(obj.key || "").toLowerCase().includes(q) ||
        String(obj.releaseTag || "").toLowerCase().includes(q)
      );
    });

    const tbody = $("oss-objects-tbody");
    if (!filtered.length) {
      tbody.innerHTML = `<tr><td colspan="5" class="empty-cell">暂无匹配对象</td></tr>`;
      return;
    }

    tbody.innerHTML = filtered
      .map((obj) => {
        const cat = OSS_CAT_LABELS[obj.category] || OSS_CAT_LABELS.files;
        const ts = obj.lastModified ? formatTime(Date.parse(obj.lastModified)) : "—";
        const tagHtml = obj.releaseTag ? ` <span class="badge badge-neutral">${esc(obj.releaseTag)}</span>` : "";
        const protHtml = obj.protected
          ? `<span class="badge badge-ok" title="${esc(obj.protectReason || "线上在用")}">线上在用</span>`
          : `<button class="btn btn-sm btn-danger" data-oss-del="${esc(obj.key)}" type="button">删除</button>`;
        return `
          <tr>
            <td>
              <div><strong class="mono">${esc(obj.name)}</strong>${tagHtml}</div>
              <div class="sub-line mono">${esc(obj.key)}</div>
            </td>
            <td><span class="badge ${cat.cls}">${cat.label}</span></td>
            <td class="mono">${formatBytes(obj.sizeBytes)}</td>
            <td class="sub-line">${esc(ts)}</td>
            <td class="col-actions">
              <button class="btn btn-sm btn-ghost" data-oss-sign="${esc(obj.key)}" type="button">复制链接</button>
              ${protHtml}
            </td>
          </tr>`;
      })
      .join("");
  }

  async function loadOssObjects(silent = false) {
    const btn = $("btn-oss-refresh");
    if (btn) btn.disabled = true;
    try {
      const data = await apiFetch("/api/cloud/oss/list");
      STATE.ossData = data;
      STATE.ossLoaded = true;
      renderOssObjects();
      if (!silent) toast(`已加载 ${data.totalCount} 个存储对象`, "ok");
    } catch (err) {
      if (!silent) toast(err.message, "err");
      $("oss-objects-tbody").innerHTML = `<tr><td colspan="5" class="empty-cell">${esc(err.message)}</td></tr>`;
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  function setupDropzone(zoneId, fileInputId, onFile) {
    const zone = $(zoneId);
    const input = $(fileInputId);
    zone.addEventListener("dragover", (e) => {
      e.preventDefault();
      zone.classList.add("dragover");
    });
    zone.addEventListener("dragleave", () => zone.classList.remove("dragover"));
    zone.addEventListener("drop", (e) => {
      e.preventDefault();
      zone.classList.remove("dragover");
      const file = e.dataTransfer?.files?.[0];
      if (file) onFile(file);
    });
    input.addEventListener("change", () => {
      const file = input.files?.[0];
      if (file) onFile(file);
      input.value = "";
    });
  }

  function bindEvents() {
    document.querySelectorAll(".nav-item").forEach((btn) => {
      btn.addEventListener("click", () => setView(btn.dataset.view));
    });
    document.querySelectorAll("#release-hub-tabs .hub-tab").forEach((btn) => {
      btn.addEventListener("click", () => setView(btn.dataset.releaseTab));
    });
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) scheduleJobPolling();
    });
    $("mobile-menu-btn").addEventListener("click", () => $("sidebar").classList.toggle("open"));
    $("conn-pill").addEventListener("click", () => setView("settings"));
    $("btn-goto-settings").addEventListener("click", () => setView("settings"));
    $("btn-refresh").addEventListener("click", () => {
      if (STATE.view === "cloud") {
        if (STATE.cloudTab === "oss") loadOssObjects(false);
        else if (STATE.cloudTab === "files") loadCloudFiles(STATE.cloudPath);
        else if (STATE.cloudTab === "server") loadCloudServerStatus(false);
        return;
      }
      refreshAll(false, true);
    });

    $("btn-primary-cta").addEventListener("click", () => {
      if (STATE.view === "rollouts") {
        openPushDrawer();
      } else if (STATE.view === "cloud") {
        setCloudTab("oss");
        $("oss-upload-card")?.scrollIntoView({ behavior: "smooth", block: "nearest" });
        $("oss-file-input")?.click();
      } else {
        suggestNextReleaseMeta();
        $("robot-publish-result").classList.add("hidden");
        openDrawer("drawer-publish");
      }
    });
    $("btn-rollout-manual-push")?.addEventListener("click", () => openPushDrawer());
    $("btn-rollout-create")?.addEventListener("click", () => openRolloutDrawer());

    document.querySelectorAll("[data-close-drawer]").forEach((btn) => {
      btn.addEventListener("click", () => closeDrawer(btn.dataset.closeDrawer));
    });
    document.querySelectorAll(".drawer-backdrop").forEach((bg) => {
      bg.addEventListener("click", (e) => {
        if (e.target === bg) bg.classList.add("hidden");
      });
    });

    // Devices & Registry
    $("device-search").addEventListener("input", () => renderDevices(STATE.overview));
    $("release-search").addEventListener("input", () => renderReleases(STATE.overview?.releases));
    $("btn-manual-push").addEventListener("click", () => {
      if ($("fleet-more-menu")) $("fleet-more-menu").open = false;
      openPushDrawer();
    });
    $("btn-add-device").addEventListener("click", () => {
      if ($("fleet-more-menu")) $("fleet-more-menu").open = false;
      openDeviceDrawer(null);
    });
    $("btn-open-provision").addEventListener("click", () => openProvisionDrawer());
    $("btn-open-bundle").addEventListener("click", () => openBundleDrawer());
    $("btn-open-github-import")?.addEventListener("click", () => {
      suggestNextReleaseMeta();
      $("robot-publish-result").classList.add("hidden");
      setPubSourceMode("github");
      openDrawer("drawer-publish");
    });
    $("btn-pub-gh-refresh")?.addEventListener("click", () => loadGithubReleases(false));
    $("pub-gh-release")?.addEventListener("change", () => applySelectedGithubRelease());
    $("pub-gh-asset")?.addEventListener("change", () => {
      const opt = $("pub-gh-asset").selectedOptions?.[0];
      const tag = $("pub-gh-release").value;
      const sha = opt?.dataset?.sha || "";
      $("pub-gh-meta").textContent = `${tag} · ${opt?.dataset?.name || ""}${sha ? ` · SHA-256 ${sha.slice(0, 12)}` : ""}`;
    });

    // One-Click Provision Drawer Events
    let lastProvisionResult = null;
    function openProvisionDrawer() {
      const cfg = STATE.overview?.config || {};
      $("prov-model").value = cfg.defaultModel || "THUNDER 01";
      $("prov-owner").value = cfg.defaultOwnerEmail || "";
      $("prov-result-box").classList.add("hidden");
      $("prov-ecs-manual-box").classList.add("hidden");
      $("prov-ecs-bundle").value = "";
      $("prov-probe-summary").textContent = "输入地址后先探测硬件与空闲编号";
      lastProvisionResult = null;
      openDrawer("drawer-provision");
    }

    $("prov-num").addEventListener("input", () => {
      const n = Number($("prov-num").value || 0);
      if (n >= 1 && n <= 999) {
        const pad = String(n).padStart(3, "0");
        $("prov-serial").value = `THUNDER-DEV-${pad}`;
        $("prov-tunnel-port").value = String(22000 + n);
      }
    });

    $("btn-prov-probe").addEventListener("click", async () => {
      const btn = $("btn-prov-probe");
      const summary = $("prov-probe-summary");
      btn.disabled = true;
      summary.textContent = "正在探测机器狗与云端空闲编号…";
      try {
        const res = await apiFetch("/api/provision/probe", {
          json: {
            host: $("prov-host").value.trim(),
            username: $("prov-user").value.trim(),
            password: $("prov-pwd").value,
          },
        });
        $("prov-hw").value = res.hardwareRevision || "";
        $("prov-model").value = res.model || "THUNDER 01";
        $("prov-num").value = String(res.suggestedNumber || 4);
        $("prov-serial").value = res.suggestedSerial || "";
        $("prov-tunnel-port").value = String(res.suggestedTunnelPort || 22004);
        $("prov-device-id").value = res.existingValidUuid || res.suggestedUuid || "";
        const missing = Array.isArray(res.missingComponents) ? res.missingComponents : [];
        const autoNote = missing.length ? ` · 待补齐：${missing.join("、")}` : " · 组件齐全";
        summary.textContent = res.alreadyProvisioned
          ? `已登记 ${res.suggestedSerial || res.existingValidUuid.slice(0, 8)} · ${res.hardwareRevision}${autoNote}`
          : `${res.hostname} · ${res.hardwareRevision}${autoNote}`;
        toast("探测完成", "ok");
      } catch (err) {
        summary.textContent = err.message;
        toast(err.message, "err");
      } finally {
        btn.disabled = false;
      }
    });

    $("provision-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const btn = $("btn-prov-submit");
      const box = $("prov-result-box");
      const ecsBox = $("prov-ecs-manual-box");
      btn.disabled = true;
      ecsBox.classList.add("hidden");
      box.innerHTML = "<div>正在执行签发入网，请稍候…</div>";
      box.classList.remove("hidden");
      try {
        const num = Number($("prov-num").value || 4);
        const hw = $("prov-hw").value.trim();
        const res = await apiFetch("/api/provision/run", {
          json: {
            host: $("prov-host").value.trim(),
            username: $("prov-user").value.trim(),
            password: $("prov-pwd").value,
            robotNumber: num,
            serialNumber: $("prov-serial").value.trim(),
            tunnelPort: Number($("prov-tunnel-port").value || 22000 + num),
            model: $("prov-model").value.trim(),
            hardwareRevision: hw,
            ring: $("prov-ring").value,
            ownerEmail: $("prov-owner").value.trim(),
            deviceId: $("prov-device-id").value.trim(),
            tags: [`dog${num}`, hw].filter(Boolean),
            enableInventory: $("prov-opt-inv").checked,
            enableOta: $("prov-opt-ota").checked,
            enableTunnel: $("prov-opt-tunnel").checked,
            enableCloudLinkKeys: $("prov-opt-mqtt").checked,
          },
        });
        lastProvisionResult = res;
        $("prov-device-id").value = res.deviceId || "";
        const tail =
          res.ecsStatus === "manual_required"
            ? `设备 ${res.deviceId} 已完成 OTA 与隧道入网，还差一步 ECS 证书签发`
            : `设备 ${res.deviceId} 已全部签发入网`;
        renderSteps(box, res.steps, tail);
        if (res.ecsStatus === "manual_required" && res.ecsScript) {
          ecsBox.classList.remove("hidden");
        }
        toast("签发流程已执行完成", "ok");
        await refreshAll(true);
      } catch (err) {
        box.innerHTML = `<div style="color:var(--err-text)">${esc(err.message)}</div>`;
        toast(err.message, "err");
      } finally {
        btn.disabled = false;
      }
    });

    $("btn-prov-copy-ecs").addEventListener("click", async () => {
      if (!lastProvisionResult?.ecsScript) return;
      try {
        await navigator.clipboard.writeText(lastProvisionResult.ecsScript);
        toast("已复制 ECS 签发脚本", "ok");
      } catch {
        toast("复制失败，请手动选中复制", "err");
      }
    });

    $("btn-prov-finish-mqtt").addEventListener("click", async () => {
      const btn = $("btn-prov-finish-mqtt");
      const bundleText = $("prov-ecs-bundle").value.trim();
      if (!bundleText) {
        toast("请先粘贴 ECS 签发回执", "err");
        return;
      }
      btn.disabled = true;
      try {
        const res = await apiFetch("/api/provision/finish-mqtt", {
          json: {
            host: $("prov-host").value.trim(),
            username: $("prov-user").value.trim(),
            password: $("prov-pwd").value,
            deviceId: $("prov-device-id").value.trim(),
            bundleText,
            enableService: true,
          },
        });
        toast(`连云证书已安装 (${res.serviceState})`, "ok");
        $("prov-ecs-manual-box").classList.add("hidden");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      } finally {
        btn.disabled = false;
      }
    });

    // Metric card quick filters & fleet filter bar
    function setFleetFilter(val) {
      STATE.fleetFilter = val;
      document.querySelectorAll("#fleet-filter-chips .filter-pill").forEach((b) => {
        b.classList.toggle("active", b.dataset.fleetFilter === val);
      });
      renderDevices(STATE.overview);
    }
    $("metric-all").addEventListener("click", () => setFleetFilter("all"));
    $("metric-online").addEventListener("click", () => setFleetFilter("online"));
    $("metric-anomalies").addEventListener("click", () => setFleetFilter("anomaly"));
    $("metric-tunnels").addEventListener("click", () => setView("ops"));
    $("btn-goto-jobs").addEventListener("click", () => setView("jobs"));

    document.querySelectorAll("#fleet-filter-chips .filter-pill").forEach((b) => {
      b.addEventListener("click", () => setFleetFilter(b.dataset.fleetFilter));
    });
    $("fleet-show-sim").addEventListener("change", () => {
      STATE.showSimulated = $("fleet-show-sim").checked;
      renderDevices(STATE.overview);
    });

    // Fleet Patrol
    $("btn-patrol-close").addEventListener("click", () => $("fleet-patrol-card").classList.add("hidden"));
    $("btn-fleet-patrol").addEventListener("click", async () => {
      const btn = $("btn-fleet-patrol");
      btn.disabled = true;
      btn.textContent = "巡检中…";
      try {
        const report = await apiFetch("/api/fleet/patrol", { json: {} });
        renderPatrolReport(report);
        toast(`巡检完成：${report.total} 台在线，${report.issueCount} 台存在告警`, report.issueCount ? "info" : "ok");
      } catch (err) {
        toast(err.message, "err");
      } finally {
        btn.disabled = false;
        btn.textContent = "巡检";
      }
    });
    $("patrol-list").addEventListener("click", (e) => {
      const opsBtn = e.target.closest("[data-jump-ops-port]");
      if (opsBtn) {
        jumpToOpsTunnel(Number(opsBtn.dataset.jumpOpsPort));
        return;
      }
      const detBtn = e.target.closest("[data-detail-device]");
      if (detBtn) openDeviceDetailDrawer(detBtn.dataset.detailDevice);
    });

    // Batch Selection & Actions
    $("fleet-check-all").addEventListener("change", () => {
      const checked = $("fleet-check-all").checked;
      document.querySelectorAll(".fleet-row-check").forEach((cb) => {
        cb.checked = checked;
        if (checked) STATE.selectedDevices.add(cb.value);
        else STATE.selectedDevices.delete(cb.value);
      });
      syncBatchBar();
    });
    $("btn-batch-clear").addEventListener("click", () => {
      STATE.selectedDevices.clear();
      $("fleet-check-all").checked = false;
      renderDevices(STATE.overview);
    });
    $("btn-batch-ring").addEventListener("click", async () => {
      const ids = Array.from(STATE.selectedDevices);
      if (!ids.length) return;
      const ring = $("batch-ring-select").value;
      if (!window.confirm(`确认将已选 ${ids.length} 台机器狗切换至 ${ring} 环？`)) return;
      try {
        const res = await apiFetch("/api/fleet/batch-ring", { json: { deviceIds: ids, ring } });
        const okCnt = (res.results || []).filter((x) => x.ok).length;
        toast(`已更新 ${okCnt}/${ids.length} 台设备分环为 ${ring}`, "ok");
        STATE.selectedDevices.clear();
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });
    $("btn-batch-push").addEventListener("click", async () => {
      const ids = Array.from(STATE.selectedDevices);
      const releaseId = $("batch-release-select").value;
      if (!ids.length || !releaseId) {
        toast("请先选择设备与目标版本", "err");
        return;
      }
      let blockedDevices = [];
      try {
        const pfRes = await apiFetch("/api/fleet/preflight", { json: { deviceIds: ids } });
        const fleetMap = new Map(mergeFleetDevices(STATE.overview).map((d) => [d.deviceId, d]));
        blockedDevices = (pfRes.devices || [])
          .filter((x) => x.preflight?.status === "blocked")
          .map((x) => ({
            id: x.deviceId,
            name: fleetMap.get(x.deviceId)?.displayName || x.deviceId.slice(0, 8),
            reasons: (x.preflight.blockers || []).map((b) => b.label).join("、"),
          }));
      } catch {
        const fleetMap = new Map(mergeFleetDevices(STATE.overview).map((d) => [d.deviceId, d]));
        blockedDevices = ids
          .map((did) => ({ did, dev: fleetMap.get(did) }))
          .filter(({ dev }) => getDevicePreflight(dev).status === "blocked")
          .map(({ did, dev }) => ({
            id: did,
            name: dev?.displayName || did.slice(0, 8),
            reasons: (getDevicePreflight(dev).blockers || []).map((b) => b.label).join("、"),
          }));
      }
      const skipUnsafe = Boolean(blockedDevices.length && $("batch-skip-unsafe")?.checked);
      if (skipUnsafe && blockedDevices.length >= ids.length) {
        toast("所选设备均存在风险", "err");
        return;
      }
      let confirmMsg = `确认向已选 ${ids.length} 台机器狗批量推送 ${releaseId}？`;
      if (blockedDevices.length) {
        const listTxt = blockedDevices
          .slice(0, 4)
          .map((d) => `${d.name}（${d.reasons}）`)
          .join("、");
        confirmMsg = skipUnsafe
          ? `检测到 ${blockedDevices.length} 台风险设备（${listTxt}），将自动跳过并推送其余 ${
              ids.length - blockedDevices.length
            } 台。确认继续？`
          : `警告：${blockedDevices.length} 台设备预检未通过（${listTxt}），确认仍推送 ${releaseId}？`;
      }
      if (!window.confirm(confirmMsg)) return;
      try {
        const res = await apiFetch("/api/fleet/batch-push", {
          json: { deviceIds: ids, releaseId, skipUnsafe },
        });
        const items = res.results || [];
        const okCnt = items.filter((x) => x.ok).length;
        const skipCnt = items.filter((x) => x.skipped).length;
        const failedItems = items.filter((x) => !x.ok && !x.skipped);
        const parts = [`批量推送已下发 ${okCnt}/${ids.length} 台`];
        if (skipCnt) parts.push(`跳过 ${skipCnt} 台`);
        if (failedItems.length) {
          const errPreview = failedItems
            .slice(0, 2)
            .map((x) => x.error || "失败")
            .join("；");
          parts.push(`失败 ${failedItems.length} 台（${errPreview}）`);
        }
        toast(parts.join("，"), failedItems.length || okCnt === 0 ? "err" : "ok");
        STATE.selectedDevices.clear();
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });

    // Unified Fleet Table Clicks
    $("devices-tbody").addEventListener("click", (e) => {
      const cb = e.target.closest(".fleet-row-check");
      if (cb) {
        if (cb.checked) STATE.selectedDevices.add(cb.value);
        else STATE.selectedDevices.delete(cb.value);
        syncBatchBar();
        return;
      }
      const clearBtn = e.target.closest("[data-clear-recovery-dev]");
      if (clearBtn) {
        void sendClearRecoveryCommand(clearBtn.dataset.clearRecoveryDev, clearBtn);
        return;
      }
      const pushBtn = e.target.closest("[data-push-device]");
      if (pushBtn) {
        openPushDrawer({ deviceId: pushBtn.dataset.pushDevice });
        return;
      }
      const opsBtn = e.target.closest("[data-jump-ops-port]");
      if (opsBtn) {
        jumpToOpsTunnel(Number(opsBtn.dataset.jumpOpsPort));
        return;
      }
      const detBtn = e.target.closest("[data-detail-device]");
      if (detBtn) {
        openDeviceDetailDrawer(detBtn.dataset.detailDevice);
        return;
      }
      const editBtn = e.target.closest("[data-edit-device]");
      if (editBtn) {
        const fleet = mergeFleetDevices(STATE.overview);
        const found = fleet.find((d) => d.deviceId === editBtn.dataset.editDevice);
        if (found) openDeviceDrawer(found);
        return;
      }
      const row = e.target.closest("tr[data-row-device]");
      if (row && !e.target.closest("button, input")) {
        openDeviceDetailDrawer(row.dataset.rowDevice);
      }
    });

    // Device 360° Detail Drawer Actions
    $("btn-det-push").addEventListener("click", () => {
      if (!STATE.detailDeviceId) return;
      closeDrawer("drawer-device-detail");
      openPushDrawer({ deviceId: STATE.detailDeviceId });
    });
    $("btn-det-clear-recovery")?.addEventListener("click", () => {
      if (!STATE.detailDeviceId) return;
      void sendClearRecoveryCommand(STATE.detailDeviceId, $("btn-det-clear-recovery"));
    });
    $("btn-det-edit").addEventListener("click", () => {
      if (!STATE.detailDeviceId) return;
      const found = mergeFleetDevices(STATE.overview).find((d) => d.deviceId === STATE.detailDeviceId);
      closeDrawer("drawer-device-detail");
      if (found) openDeviceDrawer(found);
    });
    $("btn-det-ops").addEventListener("click", () => {
      const found = mergeFleetDevices(STATE.overview).find((d) => d.deviceId === STATE.detailDeviceId);
      if (!found?.tunnelPort) return;
      closeDrawer("drawer-device-detail");
      jumpToOpsTunnel(found.tunnelPort);
    });
    $("btn-det-errlogs").addEventListener("click", async () => {
      const found = mergeFleetDevices(STATE.overview).find((d) => d.deviceId === STATE.detailDeviceId);
      if (!found?.tunnelPort) return;
      const sec = $("det-errlogs-section");
      const box = $("det-errlogs-output");
      sec.classList.remove("hidden");
      box.textContent = "正在拉取近 2 小时警告与错误日志…";
      try {
        const res = await apiFetch("/api/ops/error-logs", {
          json: { target: { mode: "tunnel", port: found.tunnelPort }, hours: 2, lines: 80 },
        });
        $("det-errlogs-meta").textContent = `近 ${res.hours} 小时 · ${res.count} 条`;
        box.textContent = res.text;
      } catch (err) {
        box.textContent = err.message;
        toast(err.message, "err");
      }
    });
    $("btn-det-save-owner").addEventListener("click", async () => {
      if (!STATE.detailDeviceId) return;
      const email = $("det-owner-input").value.trim();
      try {
        await apiFetch("/api/devices/owner", { json: { deviceId: STATE.detailDeviceId, ownerEmail: email } });
        toast(email ? `设备归属已更新为 ${email}` : "已解除设备归属", "ok");
        STATE.accountsLoaded = false;
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });
    $("det-jobs-list").addEventListener("click", async (e) => {
      const btn = e.target.closest("[data-cancel-job]");
      if (!btn) return;
      btn.disabled = true;
      try {
        await apiFetch(
          `/api/jobs/${encodeURIComponent(btn.dataset.cancelDev)}/${encodeURIComponent(btn.dataset.cancelJob)}/cancel`,
          { method: "POST", json: {} }
        );
        toast("已取消任务", "ok");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
        btn.disabled = false;
      }
    });

    $("btn-det-cmds-refresh")?.addEventListener("click", () => {
      if (STATE.detailDeviceId) void loadDeviceCommands(STATE.detailDeviceId);
    });
    $("det-remote-cmd-btns")?.addEventListener("click", async (e) => {
      const btn = e.target.closest("[data-remote-cmd]");
      if (!btn || !STATE.detailDeviceId) return;
      const kind = btn.dataset.remoteCmd;
      const unit = btn.dataset.remoteUnit || "";
      if (kind === "rollback_firmware") {
        if (!confirm("确认下发远程回滚指令？机器狗将在电机失能后切换回上一版本并重启主控。")) return;
      } else if (kind === "clear_recovery") {
        if (!confirm("确认下发「解除恢复锁定」指令？")) return;
      } else if (kind === "restart_service" && unit === "doso-brainstem.service") {
        if (!confirm("确认远程重启主控服务？（若电机处于使能状态，机端会自动拒绝重启）")) return;
      } else if (kind === "restart_service" && unit === "lt-stack.target") {
        if (!confirm("确认远程重启导航服务栈？（若电机处于使能状态，机端会自动拒绝重启）")) return;
      }
      btn.disabled = true;
      try {
        const body = { kind };
        if (unit) body.unit = unit;
        if (kind === "collect_logs") body.lines = 120;
        if (kind === "rollback_firmware") body.component = "brainstem";
        await apiFetch(`/api/devices/${encodeURIComponent(STATE.detailDeviceId)}/commands`, {
          method: "POST",
          json: body,
        });
        toast("远控指令已入队，等待机器狗轮询执行", "ok");
        await loadDeviceCommands(STATE.detailDeviceId);
      } catch (err) {
        toast(err.message, "err");
      } finally {
        btn.disabled = false;
      }
    });
    $("det-cmds-list")?.addEventListener("click", async (e) => {
      const viewBtn = e.target.closest("[data-view-cmd-out]");
      if (viewBtn) {
        const cmd = (STATE.detailCommands || []).find((c) => c.commandId === viewBtn.dataset.viewCmdOut);
        const box = $("det-cmd-output");
        if (cmd && box) {
          box.textContent = cmd.output || cmd.error || "无输出";
          box.classList.remove("hidden");
        }
        return;
      }
      const cancelBtn = e.target.closest("[data-cancel-cmd]");
      if (!cancelBtn || !STATE.detailDeviceId) return;
      cancelBtn.disabled = true;
      try {
        await apiFetch(
          `/api/devices/${encodeURIComponent(STATE.detailDeviceId)}/commands/${encodeURIComponent(cancelBtn.dataset.cancelCmd)}/cancel`,
          { method: "POST", json: {} }
        );
        toast("已取消远控指令", "ok");
        await loadDeviceCommands(STATE.detailDeviceId);
      } catch (err) {
        toast(err.message, "err");
        cancelBtn.disabled = false;
      }
    });

    // Persisted Jobs History View Events
    document.querySelectorAll("#jobs-filter-chips .filter-pill").forEach((b) => {
      b.addEventListener("click", () => {
        STATE.jobsFilter = b.dataset.jobsFilter;
        document.querySelectorAll("#jobs-filter-chips .filter-pill").forEach((p) => {
          p.classList.toggle("active", p.dataset.jobsFilter === STATE.jobsFilter);
        });
        renderJobsHistory(STATE.overview);
      });
    });
    $("jobs-search").addEventListener("input", () => renderJobsHistory(STATE.overview));
    $("jobs-history-tbody").addEventListener("click", async (e) => {
      const clearBtn = e.target.closest("[data-clear-recovery-dev]");
      if (clearBtn) {
        void sendClearRecoveryCommand(clearBtn.dataset.clearRecoveryDev, clearBtn);
        return;
      }
      const cancelBtn = e.target.closest("[data-cancel-job]");
      if (cancelBtn) {
        cancelBtn.disabled = true;
        try {
          await apiFetch(
            `/api/jobs/${encodeURIComponent(cancelBtn.dataset.cancelDev)}/${encodeURIComponent(cancelBtn.dataset.cancelJob)}/cancel`,
            { method: "POST", json: {} }
          );
          toast("已取消任务", "ok");
          await refreshAll(true);
        } catch (err) {
          toast(err.message, "err");
          cancelBtn.disabled = false;
        }
        return;
      }
      const retryBtn = e.target.closest("[data-retry-dev]");
      if (retryBtn) {
        openPushDrawer({ deviceId: retryBtn.dataset.retryDev, releaseId: retryBtn.dataset.retryRel });
        return;
      }
      const detBtn = e.target.closest("[data-detail-device]");
      if (detBtn) openDeviceDetailDrawer(detBtn.dataset.detailDevice);
    });

    // Accounts RBAC View Events
    $("btn-reload-accounts").addEventListener("click", () => loadAccounts(false));

    // Cloud Server & Private OSS Events
    document.querySelectorAll("#cloud-subtabs .hub-tab").forEach((b) => {
      b.addEventListener("click", () => setCloudTab(b.dataset.cloudTab));
    });
    $("btn-cloud-refresh").addEventListener("click", () => loadCloudServerStatus(false));

    $("cloud-services-tbody").addEventListener("click", async (e) => {
      const logBtn = e.target.closest("[data-cloud-log-name]");
      if (logBtn) {
        STATE.cloudLogTarget = {
          kind: logBtn.dataset.cloudLogKind,
          name: logBtn.dataset.cloudLogName,
          label: logBtn.dataset.cloudLogLabel || logBtn.dataset.cloudLogName,
        };
        $("cloud-log-title").textContent = `${STATE.cloudLogTarget.label} 日志`;
        $("cloud-log-keyword").value = "";
        openDrawer("drawer-cloud-logs");
        reloadCloudLogs();
        return;
      }
      const svcBtn = e.target.closest("[data-cloud-svc-name]");
      if (!svcBtn) return;
      const kind = svcBtn.dataset.cloudSvcKind;
      const name = svcBtn.dataset.cloudSvcName;
      const action = svcBtn.dataset.cloudSvcAct;
      const actLabel = action === "reload" ? "重载" : "重启";
      if (!window.confirm(`确认${actLabel}云端服务 ${name}？`)) return;
      svcBtn.disabled = true;
      try {
        const res = await apiFetch("/api/cloud/service", { json: { kind, name, action } });
        toast(`${name} 已${actLabel} (${res.state})`, "ok");
        await loadCloudServerStatus(true);
      } catch (err) {
        toast(err.message, "err");
        svcBtn.disabled = false;
      }
    });

    $("btn-cloud-log-reload").addEventListener("click", () => reloadCloudLogs());
    $("cloud-log-keyword").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        reloadCloudLogs();
      }
    });

    // Cloud Server File Manager Events
    $("cloud-quick-dirs")?.addEventListener("click", (e) => {
      const btn = e.target.closest("[data-cloud-quick-dir]");
      if (btn) loadCloudFiles(btn.dataset.cloudQuickDir);
    });
    $("btn-cfs-open-shell")?.addEventListener("click", () => {
      STATE.cloudShellCwd = STATE.cloudPath || "/opt/doso";
      $("cloud-shell-cwd").textContent = STATE.cloudShellCwd;
      setCloudTab("shell");
    });
    $("btn-cfs-up")?.addEventListener("click", () => {
      const p = $("btn-cfs-up").dataset.parent;
      if (p) loadCloudFiles(p);
    });
    $("btn-cfs-go")?.addEventListener("click", () => loadCloudFiles($("cfs-path-input").value.trim()));
    $("cfs-path-input")?.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        loadCloudFiles($("cfs-path-input").value.trim());
      }
    });
    $("btn-cfs-mkdir")?.addEventListener("click", async () => {
      const name = window.prompt("输入新目录名");
      if (!name || !name.trim()) return;
      const base = (STATE.cloudPath || "/opt/doso").replace(/\/+$/, "");
      try {
        await apiFetch("/api/cloud/files/mkdir", { json: { path: `${base}/${name.trim()}` } });
        toast("目录已创建", "ok");
        await loadCloudFiles(STATE.cloudPath);
      } catch (err) {
        toast(err.message, "err");
      }
    });
    $("btn-cfs-upload")?.addEventListener("click", () => $("cfs-upload-input").click());
    $("cfs-upload-input")?.addEventListener("change", async () => {
      const file = $("cfs-upload-input").files?.[0];
      $("cfs-upload-input").value = "";
      if (!file) return;
      try {
        toast(`正在上传 ${file.name}…`);
        const rec = await uploadRawFile(file, null);
        await apiFetch("/api/cloud/files/upload", {
          json: { remoteDir: STATE.cloudPath, uploadId: rec.uploadId, filename: file.name },
        });
        toast(`${file.name} 已上传至云端`, "ok");
        await loadCloudFiles(STATE.cloudPath);
      } catch (err) {
        toast(err.message, "err");
      }
    });
    $("cloud-files-tbody")?.addEventListener("click", async (e) => {
      const openDir = e.target.closest("[data-cfs-open-dir]");
      if (openDir) {
        loadCloudFiles(openDir.dataset.cfsOpenDir);
        return;
      }
      const editBtn = e.target.closest("[data-cfs-edit]");
      if (editBtn) {
        try {
          const res = await apiFetch("/api/cloud/files/read", { json: { path: editBtn.dataset.cfsEdit } });
          STATE.fileEditScope = "cloud";
          $("drawer-file-title").textContent = res.path;
          $("file-edit-path").value = res.path;
          $("file-edit-content").value = res.content;
          openDrawer("drawer-file-edit");
        } catch (err) {
          toast(err.message, "err");
        }
        return;
      }
      const dlBtn = e.target.closest("[data-cfs-dl]");
      if (dlBtn) {
        try {
          const p = dlBtn.dataset.cfsDl;
          const resp = await fetch("/api/cloud/files/download", {
            method: "POST",
            headers: { "X-DOSO-Console": "1", "Content-Type": "application/json" },
            body: JSON.stringify({ path: p }),
          });
          if (!resp.ok) {
            const errObj = await resp.json().catch(() => ({}));
            throw new Error(errObj.error || `下载失败 (${resp.status})`);
          }
          const blob = await resp.blob();
          const url = URL.createObjectURL(blob);
          const a = document.createElement("a");
          a.href = url;
          a.download = p.split("/").pop() || "file";
          document.body.appendChild(a);
          a.click();
          a.remove();
          URL.revokeObjectURL(url);
        } catch (err) {
          toast(err.message, "err");
        }
        return;
      }
      const delBtn = e.target.closest("[data-cfs-del]");
      if (delBtn) {
        const p = delBtn.dataset.cfsDel;
        if (!window.confirm(`确认删除云端路径 ${p}？`)) return;
        try {
          await apiFetch("/api/cloud/files/delete", { json: { path: p } });
          toast("已删除", "ok");
          await loadCloudFiles(STATE.cloudPath);
        } catch (err) {
          toast(err.message, "err");
        }
      }
    });

    // Cloud Command Console Events
    $("cloud-shell-presets")?.addEventListener("click", (e) => {
      const btn = e.target.closest("[data-shell-cmd]");
      if (btn) runCloudShellCommand(btn.dataset.shellCmd);
    });
    $("btn-cloud-shell-clear")?.addEventListener("click", () => {
      $("cloud-term-output").innerHTML = `<div class="term-meta">输出已清空</div>`;
    });
    $("cloud-shell-form")?.addEventListener("submit", (e) => {
      e.preventDefault();
      runCloudShellCommand($("cloud-shell-input").value);
    });
    $("cloud-shell-input")?.addEventListener("keydown", (e) => {
      if (e.key === "ArrowUp" && STATE.cloudShellHistory.length) {
        e.preventDefault();
        STATE.cloudShellHistIdx = Math.max(0, STATE.cloudShellHistIdx - 1);
        $("cloud-shell-input").value = STATE.cloudShellHistory[STATE.cloudShellHistIdx] || "";
      } else if (e.key === "ArrowDown" && STATE.cloudShellHistory.length) {
        e.preventDefault();
        STATE.cloudShellHistIdx = Math.min(STATE.cloudShellHistory.length, STATE.cloudShellHistIdx + 1);
        $("cloud-shell-input").value = STATE.cloudShellHistory[STATE.cloudShellHistIdx] || "";
      }
    });

    // OSS Storage Events
    $("btn-oss-refresh").addEventListener("click", () => loadOssObjects(false));
    $("btn-oss-cleanup")?.addEventListener("click", async () => {
      const objects = STATE.ossData?.objects || [];
      const unusedList = objects.filter((obj) => !obj.protected && !obj.releaseTag);
      if (!unusedList.length) {
        toast("当前没有可清理的闲置包", "info");
        return;
      }
      const totalBytes = unusedList.reduce((sum, obj) => sum + Number(obj.sizeBytes || 0), 0);
      const ok = window.confirm(
        `确认清理 ${unusedList.length} 个未被引用的闲置对象（可释放 ${formatBytes(totalBytes)}）？线上固件、App 安装包与离线引导服务均受保护不会被删除。`
      );
      if (!ok) return;
      const btn = $("btn-oss-cleanup");
      btn.disabled = true;
      btn.textContent = "清理中…";
      try {
        const res = await apiFetch("/api/cloud/oss/cleanup-unused", { json: {} });
        toast(`已清理 ${res.deletedCount} 个闲置对象，释放 ${formatBytes(res.deletedBytes)}`, "ok");
        await loadOssObjects(true);
      } catch (err) {
        toast(err.message, "err");
        renderOssObjects();
      }
    });
    $("oss-search").addEventListener("input", () => renderOssObjects());
    document.querySelectorAll("#oss-filter-chips .filter-pill").forEach((b) => {
      b.addEventListener("click", () => {
        STATE.ossFilter = b.dataset.ossFilter;
        document.querySelectorAll("#oss-filter-chips .filter-pill").forEach((p) => {
          p.classList.toggle("active", p.dataset.ossFilter === STATE.ossFilter);
        });
        renderOssObjects();
      });
    });

    $("btn-oss-select").addEventListener("click", () => $("oss-file-input").click());
    setupDropzone("oss-dropzone", "oss-file-input", async (file) => {
      try {
        const rec = await uploadRawFile(file, $("oss-file-meta"));
        STATE.ossSourceMode = "upload";
        STATE.ossUpload = rec;
        STATE.ossLocalPath = "";
        STATE.ossSelectedName = rec.filename;
        STATE.ossKeyTouched = false;
        $("oss-file-label").textContent = rec.filename;
        $("oss-file-meta").textContent = `${formatBytes(rec.sizeBytes)} · SHA-256 ${rec.sha256.slice(0, 12)}`;
        syncOssAutoKey();
      } catch (err) {
        $("oss-file-meta").textContent = err.message;
        toast(err.message, "err");
      }
    });

    $("btn-oss-pick").addEventListener("click", async () => {
      try {
        const res = await apiFetch("/api/pick-path", { json: { kind: "file" } });
        if (!res.supported) {
          toast("当前环境不支持本机弹窗，请直接拖入文件", "err");
          return;
        }
        if (res.path) {
          const info = await apiFetch("/api/inspect-path", { json: { path: res.path } });
          if (!info.exists || info.isDir) return;
          STATE.ossSourceMode = "local_file";
          STATE.ossLocalPath = info.path;
          STATE.ossUpload = null;
          STATE.ossSelectedName = info.name;
          STATE.ossKeyTouched = false;
          $("oss-file-label").textContent = info.name;
          $("oss-file-meta").textContent = `${formatBytes(info.sizeBytes)} · SHA-256 ${info.sha256.slice(0, 12)}`;
          syncOssAutoKey();
        }
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("oss-prefix-dir").addEventListener("change", () => syncOssAutoKey());
    $("oss-object-key").addEventListener("input", () => {
      STATE.ossKeyTouched = Boolean($("oss-object-key").value.trim());
    });

    $("oss-upload-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      if (STATE.ossSourceMode === "upload" && !STATE.ossUpload?.uploadId) {
        toast("请先选择或拖入要上传的文件", "err");
        return;
      }
      if (STATE.ossSourceMode === "local_file" && !STATE.ossLocalPath) {
        toast("请先选择要上传的文件", "err");
        return;
      }
      const btn = $("btn-oss-submit");
      const resultBox = $("oss-upload-result");
      btn.disabled = true;
      btn.textContent = "上传中…";
      try {
        const res = await apiFetch("/api/cloud/oss/upload", {
          json: {
            sourceMode: STATE.ossSourceMode,
            uploadId: STATE.ossUpload?.uploadId || "",
            localPath: STATE.ossLocalPath || "",
            prefixDir: $("oss-prefix-dir").value,
            objectKey: $("oss-object-key").value.trim(),
            overwrite: $("oss-overwrite").checked,
          },
        });
        resultBox.innerHTML = `
          <div class="oss-result-row">
            <div>
              <span class="badge badge-ok">上传完成</span>
              <strong class="mono" style="margin-left:6px;">${esc(res.objectKey)}</strong>
              <span class="sub-line" style="margin-left:8px;">${formatBytes(res.sizeBytes)} · SHA-256 ${esc(
                String(res.sha256 || "").slice(0, 12)
              )}</span>
            </div>
            <button class="btn btn-sm btn-ghost" data-copy-signed="${esc(res.signedUrl || "")}" type="button">复制临时链接</button>
          </div>`;
        resultBox.classList.remove("hidden");
        STATE.ossUpload = null;
        STATE.ossLocalPath = "";
        STATE.ossSelectedName = "";
        STATE.ossKeyTouched = false;
        $("oss-file-label").textContent = "拖拽文件到此处，或点击选择";
        $("oss-file-meta").textContent = "";
        $("oss-object-key").value = "";
        toast(`已上传至 ${res.objectKey}`, "ok");
        await loadOssObjects(true);
      } catch (err) {
        toast(err.message, "err");
      } finally {
        btn.disabled = false;
        btn.textContent = "立即上传";
      }
    });

    $("oss-upload-result").addEventListener("click", (e) => {
      const btn = e.target.closest("[data-copy-signed]");
      if (btn && btn.dataset.copySigned) {
        copyTextSafe(btn.dataset.copySigned, "已复制 30 分钟临时下载链接");
      }
    });

    $("oss-objects-tbody").addEventListener("click", async (e) => {
      const signBtn = e.target.closest("[data-oss-sign]");
      if (signBtn) {
        const key = signBtn.dataset.ossSign;
        signBtn.disabled = true;
        try {
          const res = await apiFetch("/api/cloud/oss/presign", { json: { objectKey: key, ttlSeconds: 1800 } });
          await copyTextSafe(res.url, "已复制 30 分钟临时下载链接");
        } catch (err) {
          toast(err.message, "err");
        } finally {
          signBtn.disabled = false;
        }
        return;
      }
      const delBtn = e.target.closest("[data-oss-del]");
      if (delBtn) {
        const key = delBtn.dataset.ossDel;
        if (!window.confirm(`确认删除 OSS 对象 ${key}？此操作不可恢复。`)) return;
        delBtn.disabled = true;
        try {
          await apiFetch("/api/cloud/oss/delete", { json: { objectKey: key } });
          toast(`已删除 ${key}`, "ok");
          await loadOssObjects(true);
        } catch (err) {
          toast(err.message, "err");
          delBtn.disabled = false;
        }
      }
    });
    $("accounts-tbody").addEventListener("click", async (e) => {
      const btn = e.target.closest("[data-save-role]");
      if (!btn) return;
      const uid = btn.dataset.saveRole;
      const email = btn.dataset.saveEmail || uid;
      const sel = document.querySelector(`[data-role-select="${CSS.escape(uid)}"]`);
      const role = sel ? sel.value : "user";
      if (!window.confirm(`确认将账号 ${email} 的角色设为 ${role}？`)) return;
      btn.disabled = true;
      try {
        await apiFetch("/api/accounts/role", { json: { userId: uid, appRole: role } });
        toast(`${email} 角色已更新为 ${role}`, "ok");
        await loadAccounts(true);
      } catch (err) {
        toast(err.message, "err");
        btn.disabled = false;
      }
    });

    $("device-upsert-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const saved = await apiFetch("/api/devices/upsert", {
          json: {
            deviceId: STATE.editingDeviceId || $("dev-id-input").value.trim(),
            model: $("dev-model-input").value.trim(),
            hardwareRevision: $("dev-hw-input").value.trim(),
            ring: $("dev-ring-input").value,
            enabled: $("dev-enabled-input").checked,
            tags: $("dev-tags-input").value,
          },
        });
        toast(`设备 ${saved.deviceId} 已保存`, "ok");
        closeDrawer("drawer-device");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("btn-dev-delete").addEventListener("click", async () => {
      if (!STATE.editingDeviceId) return;
      if (!window.confirm(`确认移除设备 ${STATE.editingDeviceId}？`)) return;
      try {
        await apiFetch(`/api/devices/${encodeURIComponent(STATE.editingDeviceId)}/delete`, { json: {} });
        toast("设备已移除", "ok");
        closeDrawer("drawer-device");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });

    // Bundle Composer
    $("bundle-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const checked = Array.from(document.querySelectorAll("#bundle-source-list input[type=checkbox]:checked")).map(
        (el) => el.value
      );
      if (!checked.length) {
        toast("请至少勾选 1 个组件版本", "err");
        return;
      }
      try {
        const rel = await apiFetch("/api/releases/bundle", {
          json: {
            releaseId: $("bnd-release-id").value.trim(),
            version: $("bnd-version").value.trim(),
            sequence: Number($("bnd-sequence").value),
            channel: $("bnd-channel").value,
            sourceReleaseIds: checked,
            minAppVersion: $("bnd-min-app-version")?.value.trim() || "",
            requires: $("bnd-requires")?.value.trim() || "",
            changelog: $("bnd-changelog")?.value.trim() || "",
          },
        });
        toast(`整机包 ${rel.releaseId} 已生成`, "ok");
        closeDrawer("drawer-bundle");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });

    // Releases & Jobs & Rollouts
    $("releases-tbody").addEventListener("click", (e) => {
      const pushBtn = e.target.closest("[data-push-release]");
      if (pushBtn) {
        openPushDrawer({ releaseId: pushBtn.dataset.pushRelease });
        return;
      }
      const roBtn = e.target.closest("[data-rollout-release]");
      if (roBtn) openRolloutDrawer(roBtn.dataset.rolloutRelease);
    });

    $("job-list").addEventListener("click", async (e) => {
      const clearBtn = e.target.closest("[data-clear-recovery-dev]");
      if (clearBtn) {
        void sendClearRecoveryCommand(clearBtn.dataset.clearRecoveryDev, clearBtn);
        return;
      }
      const btn = e.target.closest("[data-cancel-job]");
      if (!btn) return;
      btn.disabled = true;
      try {
        await apiFetch(
          `/api/jobs/${encodeURIComponent(btn.dataset.cancelDev)}/${encodeURIComponent(btn.dataset.cancelJob)}/cancel`,
          { method: "POST", json: {} }
        );
        toast("已取消任务", "ok");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
        btn.disabled = false;
      }
    });

    $("rollout-list").addEventListener("click", async (e) => {
      const btn = e.target.closest("[data-ro-act]");
      if (!btn) return;
      btn.disabled = true;
      try {
        await apiFetch(`/api/rollouts/${encodeURIComponent(btn.dataset.roId)}/${btn.dataset.roAct}`, {
          method: "POST",
          json: {},
        });
        toast("灰度状态已更新", "ok");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
        btn.disabled = false;
      }
    });

    // Robot Remote Ops Events
    document.querySelectorAll("#ops-mode-tabs .seg-btn").forEach((b) => {
      b.addEventListener("click", () => setOpsMode(b.dataset.opsMode));
    });
    document.querySelectorAll("#ops-subtabs .subtab").forEach((b) => {
      b.addEventListener("click", () => setOpsTab(b.dataset.opsTab));
    });
    $("btn-ops-scan").addEventListener("click", () => scanOpsTunnels(false));
    $("btn-ops-connect").addEventListener("click", () => connectOpsRobot());
    $("btn-ops-can-reload")?.addEventListener("click", () => loadOpsCanConfig(false));
    $("btn-ops-can-save")?.addEventListener("click", () => saveOpsCanConfig());
    $("ops-can-section")?.addEventListener("click", (e) => {
      const chip = e.target.closest("[data-can-preset]");
      if (!chip) return;
      const parts = String(chip.dataset.canPreset || "").split(",");
      if (parts.length === 4) {
        $("ops-can-fr").value = parts[0];
        $("ops-can-fl").value = parts[1];
        $("ops-can-rr").value = parts[2];
        $("ops-can-rl").value = parts[3];
      }
    });

    $("ops-services-tbody").addEventListener("click", async (e) => {
      const btn = e.target.closest("[data-svc-unit]");
      if (!btn) return;
      const unit = btn.dataset.svcUnit;
      const action = btn.dataset.svcAct;
      btn.disabled = true;
      try {
        const res = await apiFetch("/api/ops/service", {
          json: { target: currentOpsTarget(), unit, action },
        });
        toast(`${res.unit} 已执行 ${res.action} (${res.state})`, "ok");
        await loadOpsStatus();
      } catch (err) {
        toast(err.message, "err");
        btn.disabled = false;
      }
    });

    $("ops-quick-dirs").addEventListener("click", (e) => {
      const btn = e.target.closest("[data-quick-dir]");
      if (!btn) return;
      loadOpsFiles(btn.dataset.quickDir).catch((err) => toast(err.message, "err"));
    });
    $("btn-fs-up").addEventListener("click", () => {
      const p = $("btn-fs-up").dataset.parent;
      if (p) loadOpsFiles(p).catch((err) => toast(err.message, "err"));
    });
    $("btn-fs-go").addEventListener("click", () => {
      loadOpsFiles($("fs-path-input").value.trim()).catch((err) => toast(err.message, "err"));
    });
    $("fs-path-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        loadOpsFiles($("fs-path-input").value.trim()).catch((err) => toast(err.message, "err"));
      }
    });
    $("btn-fs-mkdir").addEventListener("click", async () => {
      const name = window.prompt("输入新目录名");
      if (!name || !name.trim()) return;
      const base = STATE.opsPath.replace(/\/+$/, "");
      try {
        await apiFetch("/api/ops/files/mkdir", {
          json: { target: currentOpsTarget(), path: `${base}/${name.trim()}` },
        });
        toast("目录已创建", "ok");
        await loadOpsFiles(STATE.opsPath);
      } catch (err) {
        toast(err.message, "err");
      }
    });
    $("btn-fs-upload").addEventListener("click", () => $("fs-upload-input").click());
    $("fs-upload-input").addEventListener("change", async () => {
      const file = $("fs-upload-input").files?.[0];
      $("fs-upload-input").value = "";
      if (!file) return;
      try {
        toast(`正在上传 ${file.name}…`);
        const rec = await uploadRawFile(file, null);
        await apiFetch("/api/ops/files/upload", {
          json: { target: currentOpsTarget(), remoteDir: STATE.opsPath, uploadId: rec.uploadId, filename: file.name },
        });
        toast(`${file.name} 已上传至机器狗`, "ok");
        await loadOpsFiles(STATE.opsPath);
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("ops-files-tbody").addEventListener("click", async (e) => {
      const openDir = e.target.closest("[data-fs-open-dir]");
      if (openDir) {
        loadOpsFiles(openDir.dataset.fsOpenDir).catch((err) => toast(err.message, "err"));
        return;
      }
      const editBtn = e.target.closest("[data-fs-edit]");
      if (editBtn) {
        try {
          const res = await apiFetch("/api/ops/files/read", {
            json: { target: currentOpsTarget(), path: editBtn.dataset.fsEdit },
          });
          STATE.fileEditScope = "robot";
          $("drawer-file-title").textContent = res.path;
          $("file-edit-path").value = res.path;
          $("file-edit-content").value = res.content;
          openDrawer("drawer-file-edit");
        } catch (err) {
          toast(err.message, "err");
        }
        return;
      }
      const dlBtn = e.target.closest("[data-fs-dl]");
      if (dlBtn) {
        try {
          const path = dlBtn.dataset.fsDl;
          const resp = await fetch("/api/ops/files/download", {
            method: "POST",
            headers: { "X-DOSO-Console": "1", "Content-Type": "application/json" },
            body: JSON.stringify({ target: currentOpsTarget(), path }),
          });
          if (!resp.ok) {
            const errObj = await resp.json().catch(() => ({}));
            throw new Error(errObj.error || `下载失败 (${resp.status})`);
          }
          const blob = await resp.blob();
          const url = URL.createObjectURL(blob);
          const a = document.createElement("a");
          a.href = url;
          a.download = path.split("/").pop() || "file";
          document.body.appendChild(a);
          a.click();
          a.remove();
          URL.revokeObjectURL(url);
        } catch (err) {
          toast(err.message, "err");
        }
        return;
      }
      const delBtn = e.target.closest("[data-fs-del]");
      if (delBtn) {
        const p = delBtn.dataset.fsDel;
        if (!window.confirm(`确认删除 ${p}？`)) return;
        try {
          await apiFetch("/api/ops/files/delete", { json: { target: currentOpsTarget(), path: p } });
          toast("已删除", "ok");
          await loadOpsFiles(STATE.opsPath);
        } catch (err) {
          toast(err.message, "err");
        }
      }
    });

    $("file-edit-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        if (STATE.fileEditScope === "cloud") {
          await apiFetch("/api/cloud/files/write", {
            json: {
              path: $("file-edit-path").value,
              content: $("file-edit-content").value,
            },
          });
          toast("云端文件已保存", "ok");
          closeDrawer("drawer-file-edit");
          await loadCloudFiles(STATE.cloudPath);
        } else {
          await apiFetch("/api/ops/files/write", {
            json: {
              target: currentOpsTarget(),
              path: $("file-edit-path").value,
              content: $("file-edit-content").value,
            },
          });
          toast("文件已保存", "ok");
          closeDrawer("drawer-file-edit");
          await loadOpsFiles(STATE.opsPath);
        }
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("btn-ops-logs").addEventListener("click", async () => {
      const box = $("ops-log-output");
      box.textContent = "正在拉取日志…";
      try {
        const res = await apiFetch("/api/ops/logs", {
          json: {
            target: currentOpsTarget(),
            unit: $("ops-log-unit").value,
            lines: Number($("ops-log-lines").value || 100),
            keyword: $("ops-log-keyword").value.trim(),
          },
        });
        box.textContent = res.text || "无匹配日志";
        box.scrollTop = box.scrollHeight;
      } catch (err) {
        box.textContent = err.message;
        toast(err.message, "err");
      }
    });

    // Robot Publish Form
    document.querySelectorAll("#pub-source-tabs .seg-btn").forEach((btn) => {
      btn.addEventListener("click", () => setPubSourceMode(btn.dataset.source));
    });
    $("pub-type").addEventListener("change", () => {
      syncPubTypeFields();
      updateAutoReleaseId();
    });
    $("pub-channel").addEventListener("change", updateAutoReleaseId);
    $("pub-version").addEventListener("input", updateAutoReleaseId);
    $("pub-sequence").addEventListener("input", updateAutoReleaseId);
    $("pub-release-id").addEventListener("input", () => {
      STATE.pubReleaseIdTouched = true;
    });
    $("pub-dispatch-mode").addEventListener("change", syncPubDispatchFields);

    $("pub-dir-path").addEventListener("change", () => inspectAndShowPath($("pub-dir-path").value, $("pub-dir-meta")));
    $("pub-file-path").addEventListener("change", () => inspectAndShowPath($("pub-file-path").value, $("pub-file-meta")));

    $("btn-pick-dir").addEventListener("click", async () => {
      try {
        const res = await apiFetch("/api/pick-path", { json: { kind: "dir" } });
        if (!res.supported) {
          toast("当前环境不支持本机弹窗，请改用上传模式", "err");
          return;
        }
        if (res.path) {
          $("pub-dir-path").value = res.path;
          await inspectAndShowPath(res.path, $("pub-dir-meta"));
        }
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("btn-pick-file").addEventListener("click", async () => {
      try {
        const res = await apiFetch("/api/pick-path", { json: { kind: "archive" } });
        if (!res.supported) {
          toast("当前环境不支持本机弹窗，请改用上传模式", "err");
          return;
        }
        if (res.path) {
          $("pub-file-path").value = res.path;
          await inspectAndShowPath(res.path, $("pub-file-meta"));
        }
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("local-robot-chips").addEventListener("click", async (e) => {
      const btn = e.target.closest("[data-local-robot-idx]");
      if (!btn) return;
      const item = STATE.localArtifacts.robotFiles[Number(btn.dataset.localRobotIdx)];
      if (!item) return;
      setPubSourceMode("local_file");
      $("pub-file-path").value = item.path;
      await inspectAndShowPath(item.path, $("pub-file-meta"));
    });

    $("btn-robot-upload").addEventListener("click", () => $("robot-file-input").click());
    setupDropzone("robot-dropzone", "robot-file-input", async (file) => {
      try {
        const rec = await uploadRawFile(file, $("robot-file-meta"));
        STATE.pubUpload = rec;
        $("robot-file-label").textContent = rec.filename;
        $("robot-file-meta").textContent = `${formatBytes(rec.sizeBytes)} · SHA-256 ${rec.sha256.slice(0, 12)}`;
      } catch (err) {
        $("robot-file-meta").textContent = err.message;
        toast(err.message, "err");
      }
    });

    $("btn-pub-dryrun").addEventListener("click", () => submitRobotPublish(true));
    $("robot-publish-form").addEventListener("submit", (e) => {
      e.preventDefault();
      submitRobotPublish(false);
    });
    $("robot-publish-result").addEventListener("click", (e) => {
      const pushBtn = e.target.closest("[data-quick-push-release]");
      if (pushBtn) {
        closeDrawer("drawer-publish");
        openPushDrawer({ releaseId: pushBtn.dataset.quickPushRelease });
        return;
      }
      const roBtn = e.target.closest("[data-quick-rollout-release]");
      if (roBtn) {
        closeDrawer("drawer-publish");
        openRolloutDrawer(roBtn.dataset.quickRolloutRelease);
      }
    });

    // Push Job & Rollout Forms
    $("push-device-id").addEventListener("input", () => {
      renderPushPreflight($("push-device-id").value);
    });
    $("push-device-id").addEventListener("change", () => {
      const did = $("push-device-id").value.trim();
      renderPushPreflight(did);
      if (did) void refreshPushPreflightLive(did);
    });
    $("push-preflight-box")?.addEventListener("click", (e) => {
      const clearBtn = e.target.closest("[data-clear-recovery-dev]");
      if (clearBtn) {
        void sendClearRecoveryCommand(clearBtn.dataset.clearRecoveryDev, clearBtn);
      }
    });
    $("push-job-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const targetId = $("push-device-id").value.trim();
      const pf =
        STATE.pushPreflight?.deviceId === targetId
          ? STATE.pushPreflight.preflight
          : getDevicePreflight(mergeFleetDevices(STATE.overview).find((d) => d.deviceId === targetId));
      if (pf?.status === "blocked") {
        const reasons = (pf.blockers || []).map((b) => b.label).join("、");
        if (!window.confirm(`设备存在安全风险（${reasons}），确认继续推送？`)) return;
      }
      try {
        const job = await apiFetch("/api/jobs/start", {
          json: {
            deviceId: targetId,
            releaseId: $("push-release-id").value,
          },
        });
        toast(`已下发至 ${job.deviceId}`, "ok");
        closeDrawer("drawer-push");
        setView("devices");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("create-rollout-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const ro = await apiFetch("/api/rollouts", {
          json: {
            releaseId: $("ro-release-id").value,
            rolloutId: $("ro-id").value.trim() || undefined,
            preset: $("ro-preset").value,
            canaryMaxDevices: Number($("ro-canary-max").value || 1),
            maxFailureCount: Number($("ro-max-fail").value || 1),
          },
        });
        toast(`灰度 ${ro.rolloutId} 已创建`, "ok");
        closeDrawer("drawer-rollout");
        setView("rollouts");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });

    // Android APK Form
    $("btn-apk-upload").addEventListener("click", () => $("apk-file-input").click());
    setupDropzone("apk-dropzone", "apk-file-input", async (file) => {
      try {
        const rec = await uploadRawFile(file, $("apk-file-meta"));
        STATE.apkSourceMode = "upload";
        STATE.apkUpload = rec;
        STATE.apkLocalPath = "";
        $("apk-file-label").textContent = rec.filename;
        $("apk-file-meta").textContent = `${formatBytes(rec.sizeBytes)} · SHA-256 ${rec.sha256.slice(0, 12)}`;
      } catch (err) {
        $("apk-file-meta").textContent = err.message;
        toast(err.message, "err");
      }
    });

    $("btn-apk-pick").addEventListener("click", async () => {
      try {
        const res = await apiFetch("/api/pick-path", { json: { kind: "apk" } });
        if (!res.supported) {
          toast("当前环境不支持本机弹窗，请直接拖入 APK", "err");
          return;
        }
        if (res.path) {
          const info = await apiFetch("/api/inspect-path", { json: { path: res.path } });
          if (!info.exists) return;
          STATE.apkSourceMode = "local_file";
          STATE.apkLocalPath = info.path;
          STATE.apkUpload = null;
          $("apk-file-label").textContent = info.name;
          $("apk-file-meta").textContent = `${formatBytes(info.sizeBytes)} · SHA-256 ${info.sha256.slice(0, 12)}`;
        }
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("local-apk-chips").addEventListener("click", async (e) => {
      const btn = e.target.closest("[data-local-apk-idx]");
      if (!btn) return;
      const item = STATE.localArtifacts.apks[Number(btn.dataset.localApkIdx)];
      if (!item) return;
      try {
        $("apk-file-meta").textContent = "正在校验本机 APK…";
        const info = await apiFetch("/api/inspect-path", { json: { path: item.path } });
        STATE.apkSourceMode = "local_file";
        STATE.apkLocalPath = info.path;
        STATE.apkUpload = null;
        $("apk-channel").value = item.channelHint || "qa";
        $("apk-file-label").textContent = info.name;
        $("apk-file-meta").textContent = `${formatBytes(info.sizeBytes)} · SHA-256 ${info.sha256.slice(0, 12)}`;
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("apk-channel").addEventListener("change", () => {
      const ch = $("apk-channel").value;
      const cur = STATE.overview?.android?.[ch];
      if (cur) $("apk-version-code").value = String(Number(cur.versionCode) + 1);
    });

    $("btn-apk-dryrun").addEventListener("click", () => submitAndroidPublish(true));
    $("android-publish-form").addEventListener("submit", (e) => {
      e.preventDefault();
      submitAndroidPublish(false);
    });

    // Settings Form
    $("settings-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const updated = await apiFetch("/api/config", {
          json: {
            cloudUrl: $("cfg-cloud-url").value.trim(),
            apiToken: $("cfg-api-token").value.trim() || undefined,
            ossBucket: $("cfg-oss-bucket").value.trim(),
            ossEndpoint: $("cfg-oss-endpoint").value.trim(),
            ossAccessKeyId: $("cfg-oss-ak-id").value.trim() || undefined,
            ossAccessKeySecret: $("cfg-oss-ak-secret").value.trim() || undefined,
            defaultModel: $("cfg-model").value.trim(),
            defaultHardwareRevision: $("cfg-hw").value.trim(),
            signingKeyId: $("cfg-key-id").value.trim(),
            opsJumpHost: $("cfg-ops-host").value.trim(),
            opsJumpUser: $("cfg-ops-user").value.trim(),
            opsJumpKey: $("cfg-ops-key").value.trim(),
            opsRobotUser: $("cfg-ops-robot-user").value.trim(),
            opsRobotPassword: $("cfg-ops-robot-pwd").value.trim() || undefined,
            defaultOwnerEmail: $("cfg-owner-email").value.trim(),
            ecsInstanceId: $("cfg-ecs-instance").value.trim(),
            ecsAccessKeyId: $("cfg-ecs-ak-id").value.trim() || undefined,
            ecsAccessKeySecret: $("cfg-ecs-ak-secret").value.trim() || undefined,
            githubRepo: $("cfg-gh-repo")?.value.trim() || undefined,
            githubToken: $("cfg-gh-token")?.value.trim() || undefined,
          },
        });
        $("cfg-api-token").value = "";
        $("cfg-oss-ak-id").value = "";
        $("cfg-oss-ak-secret").value = "";
        $("cfg-ops-robot-pwd").value = "";
        $("cfg-ecs-ak-id").value = "";
        $("cfg-ecs-ak-secret").value = "";
        if ($("cfg-gh-token")) $("cfg-gh-token").value = "";
        populateSettingsForm(updated);
        toast("配置已保存", "ok");
        await refreshAll(true);
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("btn-cfg-export")?.addEventListener("click", async () => {
      if (!window.confirm("导出的配置文件包含云端令牌与存储密钥，请仅在团队内部流转。确认导出？")) return;
      try {
        const bundle = await apiFetch("/api/config/export");
        const blob = new Blob([JSON.stringify(bundle, null, 2)], { type: "application/json;charset=utf-8" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = "doso-ota-console-config.json";
        document.body.appendChild(a);
        a.click();
        a.remove();
        URL.revokeObjectURL(url);
        toast("配置已导出", "ok");
      } catch (err) {
        toast(err.message, "err");
      }
    });

    $("btn-cfg-import")?.addEventListener("click", () => $("cfg-import-input")?.click());
    $("cfg-import-input")?.addEventListener("change", async () => {
      const file = $("cfg-import-input").files?.[0];
      $("cfg-import-input").value = "";
      if (!file) return;
      try {
        const text = await file.text();
        let payload;
        if (file.name.toLowerCase().endsWith(".json") || text.trim().startsWith("{")) {
          payload = JSON.parse(text);
        } else {
          payload = { envText: text };
        }
        const res = await apiFetch("/api/config/import", { json: payload });
        populateSettingsForm(res.config);
        toast(`已导入 ${res.importedKeys?.length || 0} 项配置`, "ok");
        await refreshAll(true);
      } catch (err) {
        toast(err.message || "导入失败", "err");
      }
    });

    $("btn-test-conn").addEventListener("click", async () => {
      const box = $("conn-test-result");
      box.innerHTML = "正在检测连接…";
      box.classList.remove("hidden");
      try {
        const h = await apiFetch("/api/health");
        const rows = [
          `<div class="step-row">${
            h.cloudReachable ? '<span class="badge badge-ok">正常</span>' : '<span class="badge badge-err">失败</span>'
          }<strong>云端可达</strong><span class="sub-line">${esc(h.cloudVersion || h.error || "")}</span></div>`,
          `<div class="step-row">${
            h.authOk ? '<span class="badge badge-ok">通过</span>' : '<span class="badge badge-warn">未通过</span>'
          }<strong>接口鉴权</strong><span class="sub-line">${esc(h.authOk ? "令牌有效" : h.error || "")}</span></div>`,
          `<div class="step-row">${
            h.releasesApiReady
              ? '<span class="badge badge-ok">已支持</span>'
              : '<span class="badge badge-warn">待升级</span>'
          }<strong>云端版本登记</strong><span class="sub-line">${
            h.releasesApiReady ? "支持一键登记" : "云端服务尚未升级"
          }</span></div>`,
          `<div class="step-row">${
            h.ossConfigured ? '<span class="badge badge-ok">已配置</span>' : '<span class="badge badge-warn">未配置</span>'
          }<strong>对象存储凭证</strong></div>`,
          ...(typeof h.rolloutAutoDispatch === "boolean"
            ? [
                `<div class="step-row">${
                  h.rolloutAutoDispatch
                    ? '<span class="badge badge-ok">已开启</span>'
                    : '<span class="badge badge-warn">已关闭</span>'
                }<strong>自动灰度分发</strong><span class="sub-line">${
                  h.rolloutAutoDispatch ? "灰度自动派发" : "手动推送模式"
                }</span></div>`,
              ]
            : []),
        ];
        box.innerHTML = rows.join("");
      } catch (err) {
        box.innerHTML = `<div style="color:var(--err-text)">${esc(err.message)}</div>`;
      }
    });
  }

  bindEvents();
  hydrateCachedOverview();
  refreshAll(false, false, true);
  loadLocalArtifacts();
})();
