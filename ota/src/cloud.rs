use crate::{
    ArtifactType, ComponentHttpHealthCheck, HealthCheck, HealthReport, Job, JobOrigin, JobPhase,
    ManifestEnvelope, SafetyDecision, Updater,
};
use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, watch};

#[derive(Debug, Clone)]
pub struct CloudPollConfig {
    pub cloud_url: String,
    pub token: Option<String>,
    pub poll_interval: Duration,
    pub health_poll_interval: Duration,
}

impl CloudPollConfig {
    pub fn from_env() -> Option<Self> {
        let cloud_url = std::env::var("DOSO_OTA_CLOUD_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())?;
        let token = std::env::var("DOSO_OTA_CLOUD_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let poll_secs: u64 = std::env::var("DOSO_OTA_POLL_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(15);
        Some(Self {
            cloud_url: cloud_url.trim_end_matches('/').to_owned(),
            token,
            poll_interval: Duration::from_secs(poll_secs),
            health_poll_interval: Duration::from_millis(500),
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudNextJob {
    pub job_id: String,
    pub idempotency_key: String,
    pub manifest: ManifestEnvelope,
}

#[derive(Debug, Clone, Deserialize)]
struct WrappedNextJob {
    job: Option<CloudNextJob>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudNextCommand {
    pub command_id: String,
    pub device_id: String,
    pub kind: String,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub lines: Option<u16>,
    #[serde(default)]
    pub component: Option<String>,
    #[serde(default)]
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudCommandReport {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudJobStatus {
    pub job_id: String,
    pub device_id: String,
    pub phase: String,
    pub terminal: bool,
    #[serde(default)]
    pub manifest: Option<ManifestEnvelope>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportJobOutcome {
    Accepted,
    AlreadyTerminal { cloud_phase: Option<String> },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudJobReport {
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_downloaded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSafetySnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motor_output_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cms_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vbus_min_v: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online_mask: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imu_fresh: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_voltage_lockout: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_alert: Option<String>,
}

impl DeviceSafetySnapshot {
    fn from_health_report(report: &HealthReport) -> Option<Self> {
        if report.motor_output_enabled.is_none()
            && report.cms_state.is_none()
            && report.vbus_min_v.is_none()
            && report.battery_percent.is_none()
            && report.online_mask.is_none()
            && report.imu_fresh.is_none()
            && report.low_voltage_lockout.is_none()
            && report.battery_alert.is_none()
        {
            return None;
        }
        Some(Self {
            motor_output_enabled: report.motor_output_enabled,
            cms_state: report.cms_state.clone(),
            vbus_min_v: report.vbus_min_v,
            battery_percent: report.battery_percent,
            online_mask: report.online_mask,
            imu_fresh: report.imu_fresh,
            low_voltage_lockout: report.low_voltage_lockout,
            battery_alert: report.battery_alert.clone(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceLocalJobSnapshot {
    pub job_id: String,
    pub origin: String,
    pub release_id: String,
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl DeviceLocalJobSnapshot {
    pub fn from_job(job: &Job) -> Self {
        Self {
            job_id: job.job_id.clone(),
            origin: job.origin.as_str().to_owned(),
            release_id: job.release_id.clone(),
            phase: job.phase.as_str().to_owned(),
            error: job.error.clone(),
        }
    }
}

pub fn agent_git_sha() -> Option<String> {
    option_env!("DOSO_GIT_SHA")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPolicyEntry {
    pub name: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default, alias = "warmup_us")]
    pub warmup_us: u64,
    #[serde(default, alias = "golden_steps")]
    pub golden_steps: usize,
    #[serde(default, alias = "golden_max_err")]
    pub golden_max_err: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalRtLoopMetrics {
    #[serde(default, alias = "max_tick_us")]
    pub max_tick_us: u64,
    #[serde(default, alias = "max_jitter_us")]
    pub max_jitter_us: u64,
    #[serde(default, alias = "max_mutex_wait_us")]
    pub max_mutex_wait_us: u64,
    #[serde(default)]
    pub ticks: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatusReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    pub brainstem_ready: bool,
    pub strategy_ready: bool,
    pub can_read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile: Option<String>,
    #[serde(default)]
    pub slots: BTreeMap<String, String>,
    #[serde(default)]
    pub policies: Vec<LocalPolicyEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rt_loop: Option<LocalRtLoopMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_git_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety: Option<DeviceSafetySnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_job: Option<DeviceLocalJobSnapshot>,
}

#[derive(Debug, Deserialize)]
struct LocalHealthPayload {
    #[serde(flatten)]
    report: HealthReport,
    #[serde(default, alias = "active_profile")]
    active_profile: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LocalPoliciesJson {
    #[serde(default)]
    active_profile: Option<String>,
    #[serde(default)]
    slots: BTreeMap<String, String>,
    #[serde(default)]
    policies: Vec<LocalPolicyEntry>,
    #[serde(default)]
    rt_loop: Option<LocalRtLoopMetrics>,
}

/// Collects live firmware version, safety snapshot, active profile, loaded policy slots, and RT
/// loop metrics from local `doso-brainstem` (`:5054/health` + `:5054/v1/policies`) for cloud
/// inventory reporting.
pub async fn collect_local_brainstem_status(
    admin_base_url: &str,
    admin_token: Option<&str>,
) -> Result<DeviceStatusReport> {
    let base = admin_base_url.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    let health_resp = client
        .get(format!("{base}/health"))
        .send()
        .await
        .context("local_health_send")?;
    let payload: LocalHealthPayload =
        serde_json::from_slice(&health_resp.bytes().await?).context("local_health_json")?;
    let health = payload.report;

    let mut pol_req = client.get(format!("{base}/v1/policies"));
    if let Some(tok) = admin_token.filter(|t| !t.trim().is_empty()) {
        pol_req = pol_req.bearer_auth(tok);
    }
    let pol_opt: Option<LocalPoliciesJson> = match pol_req.send().await {
        Ok(resp) if resp.status().is_success() => resp
            .bytes()
            .await
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok()),
        _ => None,
    };

    let (active_profile, slots, policies, rt_loop) = match pol_opt {
        Some(p) => (
            p.active_profile.or(payload.active_profile),
            p.slots,
            p.policies,
            p.rt_loop,
        ),
        None => (payload.active_profile, BTreeMap::new(), Vec::new(), None),
    };

    let non_empty = |s: String| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let safety = DeviceSafetySnapshot::from_health_report(&health);

    Ok(DeviceStatusReport {
        boot_id: non_empty(health.boot_id),
        firmware_version: non_empty(health.version),
        release_id: non_empty(health.release_id),
        brainstem_ready: health.brainstem_ready,
        strategy_ready: health.strategy_ready,
        can_read_only: health.can_read_only,
        active_profile,
        slots,
        policies,
        rt_loop,
        agent_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        agent_git_sha: agent_git_sha(),
        safety,
        local_job: None,
    })
}

/// Builds an enriched `DeviceStatusReport` combining live `:5054/health` + `:5054/v1/policies`
/// with agent metadata and `updater.job()`. When `:5054/health` is unreachable, still produces
/// a degraded heartbeat (`brainstemReady: false`, `strategyReady: false`, reconciled
/// `firmwareVersion`, `agentVersion`, `agentGitSha`, `localJob`) so the fleet stays visible.
pub async fn collect_device_status_report(
    updater: &Arc<Mutex<Updater>>,
    admin_base_url: &str,
    admin_token: Option<&str>,
) -> DeviceStatusReport {
    match collect_local_brainstem_status(admin_base_url, admin_token).await {
        Ok(mut status) => {
            let guard = updater.lock().await;
            let _ = guard.reconcile_brainstem_version_if_idle(status.firmware_version.as_deref());
            let _ = guard.reconcile_component_versions_if_idle();
            if status.firmware_version.is_none() {
                status.firmware_version = Some(guard.profile().current_version);
            }
            status.agent_version = Some(guard.effective_agent_version());
            status.agent_git_sha = agent_git_sha();
            status.local_job = guard
                .job()
                .ok()
                .flatten()
                .as_ref()
                .map(DeviceLocalJobSnapshot::from_job);
            status
        }
        Err(_) => {
            let guard = updater.lock().await;
            let _ = guard.reconcile_brainstem_version_if_idle(None);
            let _ = guard.reconcile_component_versions_if_idle();
            let profile = guard.profile();
            DeviceStatusReport {
                boot_id: None,
                firmware_version: Some(profile.current_version),
                release_id: None,
                brainstem_ready: false,
                strategy_ready: false,
                can_read_only: false,
                active_profile: None,
                slots: BTreeMap::new(),
                policies: Vec::new(),
                rt_loop: None,
                agent_version: Some(guard.effective_agent_version()),
                agent_git_sha: agent_git_sha(),
                safety: None,
                local_job: guard
                    .job()
                    .ok()
                    .flatten()
                    .as_ref()
                    .map(DeviceLocalJobSnapshot::from_job),
            }
        }
    }
}

/// Collects an enriched (or degraded) `DeviceStatusReport` and posts it to cloud once.
pub async fn report_device_status_once(
    updater: &Arc<Mutex<Updater>>,
    cloud: &CloudClient,
    admin_base_url: &str,
    admin_token: Option<&str>,
) -> Result<DeviceStatusReport> {
    let device_id = { updater.lock().await.profile().device_id };
    let status = collect_device_status_report(updater, admin_base_url, admin_token).await;
    cloud.report_device_status(&device_id, &status).await?;
    Ok(status)
}

#[derive(Clone)]
pub struct CloudClient {
    base_url: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl CloudClient {
    pub fn new(base_url: String, token: Option<String>) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(15));
        if url::Url::parse(&base_url)
            .ok()
            .and_then(|u| {
                u.host_str()
                    .map(|h| matches!(h, "127.0.0.1" | "localhost" | "::1"))
            })
            .unwrap_or(false)
        {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            token: token.filter(|t| !t.trim().is_empty()),
            http,
        })
    }

    pub async fn fetch_next_job(&self, device_id: &str) -> Result<Option<CloudNextJob>> {
        let url = format!("{}/v1/agent/devices/{device_id}/next-job", self.base_url);
        let mut req = self.http.get(&url);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.context("cloud_next_job_send")?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!("cloud_next_job_http_{}", resp.status().as_u16());
        }
        let body = resp.bytes().await?;
        if body.is_empty() {
            return Ok(None);
        }
        if let Ok(job) = serde_json::from_slice::<CloudNextJob>(&body) {
            return Ok(Some(job));
        }
        let wrapped: WrappedNextJob =
            serde_json::from_slice(&body).context("cloud_next_job_json")?;
        Ok(wrapped.job)
    }

    pub async fn fetch_job_status(
        &self,
        device_id: &str,
        job_id: &str,
        refresh: bool,
    ) -> Result<Option<CloudJobStatus>> {
        let url = if refresh {
            format!(
                "{}/v1/agent/devices/{device_id}/jobs/{job_id}?refresh=1",
                self.base_url
            )
        } else {
            format!(
                "{}/v1/agent/devices/{device_id}/jobs/{job_id}",
                self.base_url
            )
        };
        let mut req = self.http.get(&url);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.context("cloud_job_status_send")?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            let safe_text = crate::download::sanitize_url_secrets(text.trim());
            if safe_text.is_empty() {
                bail!("cloud_job_status_http_{}", status.as_u16());
            }
            bail!("cloud_job_status_http_{}: {}", status.as_u16(), safe_text);
        }
        let body = resp.bytes().await?;
        let status: CloudJobStatus =
            serde_json::from_slice(&body).context("cloud_job_status_json")?;
        Ok(Some(status))
    }

    pub async fn report_job_checked(
        &self,
        device_id: &str,
        job_id: &str,
        report: &CloudJobReport,
    ) -> Result<ReportJobOutcome> {
        let url = format!(
            "{}/v1/agent/devices/{device_id}/jobs/{job_id}/report",
            self.base_url
        );
        let mut req = self.http.post(&url).json(report);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.context("cloud_report_send")?;
        let status = resp.status();
        if status.is_success() {
            return Ok(ReportJobOutcome::Accepted);
        }
        let text = resp.text().await.unwrap_or_default();
        if status == StatusCode::CONFLICT {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                let err_obj = val.get("error").unwrap_or(&val);
                let code = err_obj.get("code").and_then(|v| v.as_str());
                let msg = err_obj
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if code == Some("job_already_terminal")
                    || msg.contains("job_already_terminal")
                    || text.contains("job_already_terminal")
                {
                    let cloud_phase = err_obj
                        .get("cloudPhase")
                        .or_else(|| err_obj.get("cloud_phase"))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    return Ok(ReportJobOutcome::AlreadyTerminal { cloud_phase });
                }
            } else if text.contains("job_already_terminal") {
                return Ok(ReportJobOutcome::AlreadyTerminal { cloud_phase: None });
            }
        }
        bail!("cloud_report_http_{}: {text}", status.as_u16());
    }

    pub async fn report_job(
        &self,
        device_id: &str,
        job_id: &str,
        report: &CloudJobReport,
    ) -> Result<()> {
        match self.report_job_checked(device_id, job_id, report).await? {
            ReportJobOutcome::Accepted => Ok(()),
            ReportJobOutcome::AlreadyTerminal { cloud_phase } => {
                bail!(
                    "cloud_report_http_409: job_already_terminal (cloudPhase={})",
                    cloud_phase.as_deref().unwrap_or("unknown")
                )
            }
        }
    }

    pub async fn report_device_status(
        &self,
        device_id: &str,
        status: &DeviceStatusReport,
    ) -> Result<()> {
        let url = format!("{}/v1/agent/devices/{device_id}/status", self.base_url);
        let mut req = self.http.post(&url).json(status);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.context("cloud_device_status_send")?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            bail!("cloud_device_status_http_{code}: {text}");
        }
        Ok(())
    }

    pub async fn fetch_next_command(&self, device_id: &str) -> Result<Option<CloudNextCommand>> {
        let url = format!(
            "{}/v1/agent/devices/{device_id}/next-command",
            self.base_url
        );
        let mut req = self.http.get(&url);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.context("cloud_next_command_send")?;
        if resp.status() == StatusCode::NO_CONTENT || resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!("cloud_next_command_http_{}", resp.status().as_u16());
        }
        let body = resp.bytes().await?;
        if body.is_empty() {
            return Ok(None);
        }
        let cmd: CloudNextCommand =
            serde_json::from_slice(&body).context("cloud_next_command_json")?;
        Ok(Some(cmd))
    }

    pub async fn report_command(
        &self,
        device_id: &str,
        command_id: &str,
        report: &CloudCommandReport,
    ) -> Result<()> {
        let url = format!(
            "{}/v1/agent/devices/{device_id}/commands/{command_id}/report",
            self.base_url
        );
        let mut req = self.http.post(&url).json(report);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        let resp = req.send().await.context("cloud_command_report_send")?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            bail!("cloud_command_report_http_{code}: {text}");
        }
        Ok(())
    }
}

fn collect_unit_journal_tail(unit: &str, lines: u16) -> Result<String> {
    if !crate::store::ALLOWED_REMOTE_UNITS.contains(&unit) {
        bail!("remote_unit_not_allowed");
    }
    let n = lines.clamp(10, 300).to_string();
    let out = std::process::Command::new("journalctl")
        .args(["-u", unit, "-n", &n, "--no-pager"])
        .output()
        .context("journalctl_spawn_failed")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() && stdout.trim().is_empty() {
        bail!("journalctl_failed: {}", stderr.trim());
    }
    Ok(stdout.into_owned())
}

fn collect_failure_diagnostic_snippet() -> Option<String> {
    #[cfg(unix)]
    {
        let mut combined = String::new();
        for unit in ["doso-ota.service", "doso-brainstem.service"] {
            if let Ok(text) = collect_unit_journal_tail(unit, 20) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    if !combined.is_empty() {
                        combined.push('\n');
                    }
                    combined.push_str(&format!("[{unit}]\n{trimmed}"));
                }
            }
        }
        if combined.is_empty() {
            None
        } else {
            let max = 3000;
            if combined.len() > max {
                let mut cut = combined.len() - max;
                while cut < combined.len() && !combined.is_char_boundary(cut) {
                    cut += 1;
                }
                Some(format!("...[tail]\n{}", &combined[cut..]))
            } else {
                Some(combined)
            }
        }
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn job_to_report(job: &Job, current_version: &str) -> CloudJobReport {
    let raw_message = match job.phase {
        crate::JobPhase::Failed
        | crate::JobPhase::RolledBack
        | crate::JobPhase::RecoveryRequired => {
            let base = job.error.clone().unwrap_or_default();
            match collect_failure_diagnostic_snippet() {
                Some(tail) if !base.contains("[doso-") => {
                    if base.is_empty() {
                        Some(tail)
                    } else {
                        Some(format!("{base}\n--- logs ---\n{tail}"))
                    }
                }
                _ => job.error.clone(),
            }
        }
        _ => job.error.clone(),
    };
    let message = raw_message.map(|m| crate::download::sanitize_url_secrets(&m));
    CloudJobReport {
        phase: job.phase.as_str().to_owned(),
        bytes_downloaded: Some(job.downloaded_bytes),
        current_version: Some(current_version.to_owned()),
        message,
    }
}

fn report_version_for_job(updater: &Updater, job: &Job) -> String {
    if job.manifest.artifact_type == crate::ArtifactType::ComponentRelease
        && let Some(comp) = job.manifest.component.as_deref()
        && let Some(ver) = updater.component_version(comp)
    {
        return ver;
    }
    updater.profile().current_version
}

enum PreSwitchSyncOutcome {
    Proceed,
    Deferred,
    Cancelled(Box<Job>),
}

fn classify_release_kill_switch(err: &anyhow::Error) -> Option<&'static str> {
    let msg = format!("{err:#}").to_ascii_lowercase();
    if msg.contains("release_revoked") {
        Some("release_revoked")
    } else if msg.contains("release_paused") {
        Some("release_paused")
    } else {
        None
    }
}

enum CloudDownloadOutcome {
    Ready,
    Deferred,
    Cancelled(Box<Job>),
    Failed(Box<Job>),
}

async fn report_job_and_reconcile(
    updater: &Arc<Mutex<Updater>>,
    cloud: &CloudClient,
    device_id: &str,
    job_id: &str,
    report: &CloudJobReport,
) -> Option<Job> {
    match cloud.report_job_checked(device_id, job_id, report).await {
        Ok(ReportJobOutcome::Accepted) => None,
        Ok(ReportJobOutcome::AlreadyTerminal { cloud_phase }) => {
            let reason = format!(
                "cloud_job_already_terminal: {}",
                cloud_phase.as_deref().unwrap_or("unknown")
            );
            let guard = updater.lock().await;
            guard.cancel_cloud_synced(job_id, &reason).ok().flatten()
        }
        Err(error) => {
            eprintln!("ota_cloud_report_error: {error}");
            None
        }
    }
}

async fn sync_pre_switch_cloud_job(
    updater: &Arc<Mutex<Updater>>,
    cloud: &CloudClient,
    device_id: &str,
    job: &Job,
) -> Result<PreSwitchSyncOutcome> {
    if job.origin != JobOrigin::Cloud || !job.phase.is_pre_switch() {
        return Ok(PreSwitchSyncOutcome::Proceed);
    }
    let needs_download = matches!(job.phase, JobPhase::Scheduled | JobPhase::Downloading);
    match cloud
        .fetch_job_status(device_id, &job.job_id, needs_download)
        .await
    {
        Ok(None) => {
            let guard = updater.lock().await;
            if let Some(cancelled) =
                guard.cancel_cloud_synced(&job.job_id, "cloud_job_not_found")?
            {
                return Ok(PreSwitchSyncOutcome::Cancelled(Box::new(cancelled)));
            }
            Ok(PreSwitchSyncOutcome::Proceed)
        }
        Ok(Some(status)) if status.terminal => {
            let reason = format!("cloud_job_terminal: {}", status.phase);
            let guard = updater.lock().await;
            if let Some(cancelled) = guard.cancel_cloud_synced(&job.job_id, &reason)? {
                return Ok(PreSwitchSyncOutcome::Cancelled(Box::new(cancelled)));
            }
            Ok(PreSwitchSyncOutcome::Proceed)
        }
        Ok(Some(status)) => {
            if needs_download && let Some(refreshed) = status.manifest {
                let guard = updater.lock().await;
                guard.apply_refreshed_manifest(&job.job_id, &refreshed)?;
            }
            Ok(PreSwitchSyncOutcome::Proceed)
        }
        Err(err) => match classify_release_kill_switch(&err) {
            Some("release_revoked") => {
                let guard = updater.lock().await;
                if let Some(cancelled) =
                    guard.cancel_cloud_synced(&job.job_id, "cloud_release_revoked")?
                {
                    return Ok(PreSwitchSyncOutcome::Cancelled(Box::new(cancelled)));
                }
                Ok(PreSwitchSyncOutcome::Deferred)
            }
            Some("release_paused") => {
                eprintln!(
                    "ota_cloud_release_paused: deferring pre-switch job {}",
                    job.job_id
                );
                Ok(PreSwitchSyncOutcome::Deferred)
            }
            _ => {
                // Never cancel local job on transient 5xx or network errors.
                eprintln!("ota_cloud_job_sync_error: {err}");
                Ok(PreSwitchSyncOutcome::Proceed)
            }
        },
    }
}

async fn report_live_job(
    updater: &Arc<Mutex<Updater>>,
    cloud: Option<&CloudClient>,
    device_id: &str,
    job: &Job,
) -> Option<Job> {
    let cloud = cloud?;
    let ver = {
        let guard = updater.lock().await;
        report_version_for_job(&guard, job)
    };
    let report = job_to_report(job, &ver);
    report_job_and_reconcile(updater, cloud, device_id, &job.job_id, &report).await
}

async fn download_cloud_job_with_retry_and_refresh(
    updater: &Arc<Mutex<Updater>>,
    cloud: &CloudClient,
    device_id: &str,
    job_id: &str,
) -> Result<CloudDownloadOutcome> {
    const MAX_RETRIES: usize = 2;
    let mut retries_done: usize = 0;
    let mut refreshed_once = false;
    let mut reported_downloading = false;

    loop {
        let plan_res = {
            let guard = updater.lock().await;
            let Some(current) = guard.job()? else {
                return Ok(CloudDownloadOutcome::Ready);
            };
            if current.job_id != job_id
                || !matches!(current.phase, JobPhase::Scheduled | JobPhase::Downloading)
            {
                return Ok(CloudDownloadOutcome::Ready);
            }
            guard.prepare_download_plan(job_id)
        };

        let download_step_res: Result<std::result::Result<u64, Job>> = match plan_res {
            Ok(None) => return Ok(CloudDownloadOutcome::Ready),
            Ok(Some((dl_job, plan))) => {
                if !reported_downloading {
                    if let Some(cancelled) =
                        report_live_job(updater, Some(cloud), device_id, &dl_job).await
                    {
                        return Ok(CloudDownloadOutcome::Cancelled(Box::new(cancelled)));
                    }
                    reported_downloading = true;
                }

                let (progress_tx, mut progress_rx) = watch::channel::<u64>(dl_job.downloaded_bytes);
                let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<Job>();
                let updater_bg = updater.clone();
                let cloud_bg = cloud.clone();
                let dev_id_bg = device_id.to_owned();
                let job_id_bg = job_id.to_owned();
                let reporter_handle: tokio::task::JoinHandle<Option<Job>> =
                    tokio::spawn(async move {
                        let mut cancel_tx = Some(cancel_tx);
                        let mut cancelled_job = None;
                        while progress_rx.changed().await.is_ok() {
                            let bytes = *progress_rx.borrow_and_update();
                            let updated_job = {
                                let guard = updater_bg.lock().await;
                                guard
                                    .update_download_progress(&job_id_bg, bytes)
                                    .ok()
                                    .flatten()
                            };
                            if let Some(j) = updated_job
                                && let Some(cancelled) =
                                    report_live_job(&updater_bg, Some(&cloud_bg), &dev_id_bg, &j)
                                        .await
                            {
                                cancelled_job = Some(cancelled.clone());
                                if let Some(tx) = cancel_tx.take() {
                                    let _ = tx.send(cancelled);
                                }
                                break;
                            }
                        }
                        cancelled_job
                    });

                let download_future = async {
                    let mut completed_prefix = 0u64;
                    for item in &plan.items {
                        if !std::fs::metadata(&item.dest)
                            .is_ok_and(|m| m.is_file() && m.len() == item.expected_size)
                        {
                            crate::download::download_resumable_with_progress(
                                &item.url,
                                &item.dest,
                                item.expected_size,
                                |item_bytes| {
                                    let _ = progress_tx
                                        .send(completed_prefix.saturating_add(item_bytes));
                                },
                            )
                            .await?;
                        }
                        let dest = item.dest.clone();
                        let expected_size = item.expected_size;
                        let expected_sha = item.expected_sha256.clone();
                        tokio::task::spawn_blocking(move || {
                            crate::download::verify_hash(&dest, expected_size, Some(&expected_sha))
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("verify_hash_join: {e}"))??;
                        completed_prefix = completed_prefix.saturating_add(item.expected_size);
                        let _ = progress_tx.send(completed_prefix);
                    }
                    Ok::<u64, anyhow::Error>(plan.total_bytes)
                };

                let select_res = tokio::select! {
                    res = download_future => match res {
                        Ok(total) => Ok(Ok(total)),
                        Err(err) => Err(err),
                    },
                    Ok(cancelled) = &mut cancel_rx => Ok(Err(cancelled)),
                };
                drop(progress_tx);
                let late_cancel = reporter_handle.await.ok().flatten();
                match select_res {
                    Ok(Err(cancelled)) => Ok(Err(cancelled)),
                    Ok(Ok(total)) => match late_cancel {
                        Some(cancelled) => Ok(Err(cancelled)),
                        None => Ok(Ok(total)),
                    },
                    Err(err) => match late_cancel {
                        Some(cancelled) => Ok(Err(cancelled)),
                        None => Err(err),
                    },
                }
            }
            Err(err) => Err(err),
        };

        match download_step_res {
            Ok(Err(cancelled)) => {
                return Ok(CloudDownloadOutcome::Cancelled(Box::new(cancelled)));
            }
            Ok(Ok(total_downloaded)) => {
                let verifying_opt = {
                    let guard = updater.lock().await;
                    guard.commit_downloaded_job(job_id, total_downloaded)?
                };
                if let Some(verifying_job) = verifying_opt
                    && let Some(cancelled) =
                        report_live_job(updater, Some(cloud), device_id, &verifying_job).await
                {
                    return Ok(CloudDownloadOutcome::Cancelled(Box::new(cancelled)));
                }
                return Ok(CloudDownloadOutcome::Ready);
            }
            Err(err) => {
                if crate::download::is_url_expiry_error(&err) && !refreshed_once {
                    refreshed_once = true;
                    match cloud.fetch_job_status(device_id, job_id, true).await {
                        Ok(None) => {
                            let guard = updater.lock().await;
                            if let Some(cancelled) =
                                guard.cancel_cloud_synced(job_id, "cloud_job_not_found")?
                            {
                                return Ok(CloudDownloadOutcome::Cancelled(Box::new(cancelled)));
                            }
                        }
                        Ok(Some(status)) if status.terminal => {
                            let reason = format!("cloud_job_terminal: {}", status.phase);
                            let guard = updater.lock().await;
                            if let Some(cancelled) = guard.cancel_cloud_synced(job_id, &reason)? {
                                return Ok(CloudDownloadOutcome::Cancelled(Box::new(cancelled)));
                            }
                        }
                        Ok(Some(status)) => {
                            if let Some(refreshed_env) = status.manifest {
                                let guard = updater.lock().await;
                                if let Err(tamper_err) =
                                    guard.apply_refreshed_manifest(job_id, &refreshed_env)
                                {
                                    let reason =
                                        format!("refreshed_manifest_rejected: {tamper_err:#}");
                                    let _ = guard.mark_job_failed_by_id(job_id, &reason);
                                    return Err(tamper_err);
                                }
                                continue;
                            }
                        }
                        Err(sync_err) => match classify_release_kill_switch(&sync_err) {
                            Some("release_revoked") => {
                                let guard = updater.lock().await;
                                if let Some(cancelled) =
                                    guard.cancel_cloud_synced(job_id, "cloud_release_revoked")?
                                {
                                    return Ok(CloudDownloadOutcome::Cancelled(Box::new(
                                        cancelled,
                                    )));
                                }
                                return Ok(CloudDownloadOutcome::Deferred);
                            }
                            Some("release_paused") => {
                                eprintln!(
                                    "ota_cloud_release_paused: deferring download for job {job_id}"
                                );
                                return Ok(CloudDownloadOutcome::Deferred);
                            }
                            _ => {
                                eprintln!("ota_cloud_url_refresh_error: {sync_err}");
                            }
                        },
                    }
                } else if crate::download::is_retryable_download_error(&err)
                    && retries_done < MAX_RETRIES
                {
                    retries_done += 1;
                    tokio::time::sleep(Duration::from_millis(200 * retries_done as u64)).await;
                    continue;
                }

                let sanitized_err = crate::download::sanitize_url_secrets(&format!("{err:#}"));
                let failed = {
                    let guard = updater.lock().await;
                    guard
                        .mark_job_failed_by_id(job_id, &sanitized_err)?
                        .context("ota_job_missing")?
                };
                if let Some(cancelled) =
                    report_live_job(updater, Some(cloud), device_id, &failed).await
                {
                    return Ok(CloudDownloadOutcome::Cancelled(Box::new(cancelled)));
                }
                return Ok(CloudDownloadOutcome::Failed(Box::new(failed)));
            }
        }
    }
}

async fn run_unlocked_rollback<C: HealthCheck + ?Sized + 'static>(
    updater: &Arc<Mutex<Updater>>,
    checker: Option<Arc<C>>,
    cloud: Option<&CloudClient>,
    device_id: &str,
    job_id: &str,
    poll_interval: Duration,
) -> Result<Option<Job>> {
    let (begin_opt, restarter) = {
        let guard = updater.lock().await;
        (
            guard.begin_rollback_restore(job_id)?,
            guard.restarter_handle(),
        )
    };
    let Some((rolling_job, unit_opt)) = begin_opt else {
        return updater.lock().await.job();
    };
    let Some(unit) = unit_opt else {
        let _ = report_live_job(updater, cloud, device_id, &rolling_job).await;
        return Ok(Some(rolling_job));
    };
    let _ = report_live_job(updater, cloud, device_id, &rolling_job).await;

    let unit_bg = unit.clone();
    let restart_res = tokio::task::spawn_blocking(move || restarter.restart(&unit_bg))
        .await
        .map_err(|e| anyhow::anyhow!("rollback_restart_join: {e}"))
        .and_then(|r| r);
    if let Err(error) = restart_res {
        let rec_opt = {
            let guard = updater.lock().await;
            guard.mark_recovery_required(job_id, &error.to_string())?
        };
        if let Some(ref rec) = rec_opt {
            let _ = report_live_job(updater, cloud, device_id, rec).await;
        }
        return Ok(rec_opt);
    }

    let Some(checker) = checker else {
        let done_opt = {
            let guard = updater.lock().await;
            guard.complete_rollback_without_health_url(job_id)?
        };
        if let Some(ref done) = done_opt {
            let _ = report_live_job(updater, cloud, device_id, done).await;
        }
        return Ok(done_opt);
    };

    let timeout = Duration::from_millis(rolling_job.manifest.rollback_policy.health_timeout_ms)
        .max(Duration::from_millis(1000));
    let deadline = tokio::time::Instant::now() + timeout;
    let last_check = loop {
        let checker_clone = checker.clone();
        let check_res = tokio::task::spawn_blocking(move || checker_clone.check())
            .await
            .map_err(|e| anyhow::anyhow!("health_check_join: {e}"))
            .and_then(|r| r);
        if let Ok(ref health) = check_res {
            let ready = {
                let guard = updater.lock().await;
                guard.is_rollback_health_ready(&rolling_job, health)
            };
            if ready {
                break check_res;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break check_res;
        }
        tokio::time::sleep(poll_interval).await;
    };

    let done_opt = {
        let guard = updater.lock().await;
        guard.finish_rollback_health(job_id, last_check)?
    };
    if let Some(ref done) = done_opt {
        let _ = report_live_job(updater, cloud, device_id, done).await;
    }
    Ok(done_opt)
}

pub(crate) async fn run_unlocked_health_and_rollback<C: HealthCheck + ?Sized + 'static>(
    updater: &Arc<Mutex<Updater>>,
    checker: Arc<C>,
    rollback_checker: Option<Arc<C>>,
    cloud: Option<(&CloudClient, &str)>,
    job_id: &str,
    health_timeout_ms: u64,
    poll_interval: Duration,
) -> Result<Option<Job>> {
    let (cloud_client, device_id) = match cloud {
        Some((c, d)) => (Some(c), d),
        None => (None, ""),
    };
    let checking_opt = {
        let guard = updater.lock().await;
        guard.begin_health_check(job_id)?
    };
    let Some(checking_job) = checking_opt else {
        return updater.lock().await.job();
    };
    let _ = report_live_job(updater, cloud_client, device_id, &checking_job).await;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(health_timeout_ms);
    let last_error = loop {
        let checker_clone = checker.clone();
        let check_res = tokio::task::spawn_blocking(move || checker_clone.check())
            .await
            .map_err(|e| anyhow::anyhow!("health_check_join: {e}"))
            .and_then(|r| r);
        let err = match check_res {
            Ok(report) => {
                let commit_res = {
                    let guard = updater.lock().await;
                    guard.try_commit_health_report(job_id, report)?
                };
                match commit_res {
                    None => return updater.lock().await.job(),
                    Some(Ok(succeeded)) => {
                        let _ = report_live_job(updater, cloud_client, device_id, &succeeded).await;
                        return Ok(Some(succeeded));
                    }
                    Some(Err(err_str)) => err_str,
                }
            }
            Err(error) => error.to_string(),
        };
        if tokio::time::Instant::now() >= deadline {
            break err;
        }
        tokio::time::sleep(poll_interval).await;
    };

    let rb_pending = {
        let guard = updater.lock().await;
        guard.mark_rollback_pending(job_id, &last_error)?
    };
    if let Some(ref rb) = rb_pending {
        let _ = report_live_job(updater, cloud_client, device_id, rb).await;
    }
    run_unlocked_rollback(
        updater,
        Some(rollback_checker.unwrap_or(checker)),
        cloud_client,
        device_id,
        job_id,
        poll_interval,
    )
    .await
}

async fn execute_cloud_job_streaming<C: HealthCheck + ?Sized + 'static>(
    updater: &Arc<Mutex<Updater>>,
    checker: Option<Arc<C>>,
    cloud: Option<&CloudClient>,
    device_id: &str,
    health_poll_interval: Duration,
) -> Result<Option<Job>> {
    let Some(mut job) = ({
        let guard = updater.lock().await;
        guard.job()?
    }) else {
        return Ok(None);
    };
    if job.phase.is_terminal() {
        return Ok(Some(job));
    }

    if matches!(job.phase, JobPhase::Verifying | JobPhase::WaitingSafeWindow) {
        match job.manifest.artifact_type {
            ArtifactType::PolicyPackage => {
                job = updater.lock().await.install_policy().await?;
                if let Some(cancelled) = report_live_job(updater, cloud, device_id, &job).await {
                    return Ok(Some(cancelled));
                }
                return Ok(Some(job));
            }
            ArtifactType::ReleaseBundle => {
                job = updater
                    .lock()
                    .await
                    .install_bundle(checker, health_poll_interval)
                    .await?;
                if let Some(cancelled) = report_live_job(updater, cloud, device_id, &job).await {
                    return Ok(Some(cancelled));
                }
                return Ok(Some(job));
            }
            ArtifactType::BrainstemRelease | ArtifactType::ComponentRelease => {
                let safety_inputs = {
                    let guard = updater.lock().await;
                    guard.safety_gate_inputs(&job.job_id)?
                };
                if let Some(safety_inputs) = safety_inputs
                    && let SafetyDecision::Unsafe(reason) =
                        Updater::evaluate_safety_inputs_unlocked(safety_inputs).await
                {
                    let parked = {
                        let guard = updater.lock().await;
                        guard.park_waiting_safe_window_by_id(&job.job_id, &reason)?
                    };
                    if let Some(p) = parked {
                        if let Some(cancelled) =
                            report_live_job(updater, cloud, device_id, &p).await
                        {
                            return Ok(Some(cancelled));
                        }
                        return Ok(Some(p));
                    }
                    return updater.lock().await.job();
                }

                let begin_res = {
                    let guard = updater.lock().await;
                    guard.begin_release_install(&job.job_id)
                };
                match begin_res {
                    Ok(None) => {
                        // Legacy A/B slot fallback or phase changed externally.
                        let legacy_res = {
                            let guard = updater.lock().await;
                            let still_pre = guard.job()?.is_some_and(|j| {
                                j.job_id == job.job_id
                                    && matches!(
                                        j.phase,
                                        JobPhase::Verifying | JobPhase::WaitingSafeWindow
                                    )
                            });
                            if still_pre {
                                Some(guard.install_async().await)
                            } else {
                                None
                            }
                        };
                        if let Some(res) = legacy_res {
                            match res {
                                Ok(next) => {
                                    job = next;
                                    if let Some(cancelled) =
                                        report_live_job(updater, cloud, device_id, &job).await
                                    {
                                        return Ok(Some(cancelled));
                                    }
                                    if job.phase == JobPhase::WaitingSafeWindow {
                                        return Ok(Some(job));
                                    }
                                }
                                Err(error) => {
                                    let failed = {
                                        let guard = updater.lock().await;
                                        let mut latest = guard.job()?.unwrap_or_else(|| {
                                            job.phase = JobPhase::Failed;
                                            job.error = Some(error.to_string());
                                            job.clone()
                                        });
                                        if !latest.phase.is_terminal()
                                            && !matches!(
                                                latest.phase,
                                                JobPhase::Rebooting | JobPhase::WaitingSafeWindow
                                            )
                                        {
                                            latest = guard
                                                .mark_job_failed_by_id(
                                                    &latest.job_id,
                                                    &error.to_string(),
                                                )?
                                                .unwrap_or(latest);
                                        }
                                        latest
                                    };
                                    let _ =
                                        report_live_job(updater, cloud, device_id, &failed).await;
                                    return Ok(Some(failed));
                                }
                            }
                        }
                    }
                    Ok(Some((installing_job, prepared))) => {
                        let _ = report_live_job(updater, cloud, device_id, &installing_job).await;

                        let prep_bg = prepared.clone();
                        let extract_res = tokio::task::spawn_blocking(move || {
                            Updater::extract_prepared_release(&prep_bg)
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("extract_release_join: {e}"))
                        .and_then(|r| r);
                        if let Err(err) = extract_res {
                            let failed_opt = {
                                let guard = updater.lock().await;
                                guard.mark_job_failed_by_id(&prepared.job_id, &err.to_string())?
                            };
                            if let Some(failed) = failed_opt {
                                let _ = report_live_job(updater, cloud, device_id, &failed).await;
                                return Ok(Some(failed));
                            }
                            return Ok(None);
                        }

                        let pre_boot_id = if prepared.component == "brainstem" {
                            let boot_inputs = { updater.lock().await.snapshot_boot_id_inputs() };
                            Some(Updater::snapshot_brainstem_boot_id_unlocked(boot_inputs).await)
                        } else {
                            None
                        };

                        let (switched, restarter) = {
                            let guard = updater.lock().await;
                            (
                                guard.commit_extracted_release_switch(&prepared, pre_boot_id)?,
                                guard.restarter_handle(),
                            )
                        };
                        let Some((rebooting_job, unit)) = switched else {
                            return updater.lock().await.job();
                        };
                        // Report `rebooting` live before restarting (critical for `ota` self-upgrade
                        // where systemd restart delivers SIGTERM immediately).
                        let _ = report_live_job(updater, cloud, device_id, &rebooting_job).await;

                        let unit_bg = unit.clone();
                        let restart_res =
                            tokio::task::spawn_blocking(move || restarter.restart(&unit_bg))
                                .await
                                .map_err(|e| anyhow::anyhow!("restart_join: {e}"))
                                .and_then(|r| r);
                        if let Err(error) = restart_res {
                            let failed_opt = {
                                let guard = updater.lock().await;
                                guard.rollback_failed_restart(
                                    &rebooting_job.job_id,
                                    &prepared.layout,
                                    &prepared.component,
                                    &error.to_string(),
                                )?
                            };
                            if let Some(failed) = failed_opt {
                                let _ = report_live_job(updater, cloud, device_id, &failed).await;
                            }
                            return Err(error);
                        }
                        if prepared.component == "ota" {
                            return Ok(Some(rebooting_job));
                        }
                        job = rebooting_job;
                    }
                    Err(err) => {
                        let failed = updater.lock().await.job()?.unwrap_or(job);
                        if failed.phase == JobPhase::Failed {
                            let _ = report_live_job(updater, cloud, device_id, &failed).await;
                            return Ok(Some(failed));
                        }
                        return Err(err);
                    }
                }
            }
        }
    }

    if job.phase == JobPhase::Installing {
        let recovered_opt = {
            let guard = updater.lock().await;
            guard.recover_interrupted_installing(&job.job_id)?
        };
        let Some(recovered) = recovered_opt else {
            return Ok(None);
        };
        job = recovered;
        if job.phase == JobPhase::Installing
            && job.manifest.artifact_type == ArtifactType::PolicyPackage
        {
            job = updater.lock().await.install_policy().await?;
            let _ = report_live_job(updater, cloud, device_id, &job).await;
            return Ok(Some(job));
        }
        if job.phase.is_terminal() {
            let _ = report_live_job(updater, cloud, device_id, &job).await;
            return Ok(Some(job));
        }
    }

    if matches!(job.phase, JobPhase::Rebooting | JobPhase::HealthChecking) {
        if job.manifest.artifact_type == ArtifactType::ComponentRelease
            && job.manifest.component.as_deref() != Some("brainstem")
        {
            let comp = job.manifest.component.as_deref().unwrap_or("");
            if let Some(ref url) = job.manifest.health_url {
                let comp_checker = Arc::new(ComponentHttpHealthCheck::for_component(
                    url.clone(),
                    comp,
                    Some(&job.manifest.version),
                ));
                let rollback_ver = (job.last_known_good_version != "0.0.0")
                    .then_some(job.last_known_good_version.as_str());
                let rollback_checker = Arc::new(ComponentHttpHealthCheck::for_component(
                    url.clone(),
                    comp,
                    rollback_ver,
                ));
                return run_unlocked_health_and_rollback(
                    updater,
                    comp_checker,
                    Some(rollback_checker),
                    cloud.map(|c| (c, device_id)),
                    &job.job_id,
                    job.manifest.rollback_policy.health_timeout_ms,
                    health_poll_interval,
                )
                .await;
            }
            let done_opt = {
                let guard = updater.lock().await;
                guard.complete_component_without_health_url(&job.job_id)?
            };
            if let Some(ref done) = done_opt {
                let _ = report_live_job(updater, cloud, device_id, done).await;
            }
            return Ok(done_opt);
        }
        let Some(checker) = checker else {
            anyhow::bail!("health_check_not_configured");
        };
        return run_unlocked_health_and_rollback(
            updater,
            checker,
            None,
            cloud.map(|c| (c, device_id)),
            &job.job_id,
            job.manifest.rollback_policy.health_timeout_ms,
            health_poll_interval,
        )
        .await;
    }

    if matches!(job.phase, JobPhase::RollbackPending | JobPhase::RollingBack) {
        if job.manifest.artifact_type == ArtifactType::ComponentRelease
            && job.manifest.component.as_deref() != Some("brainstem")
        {
            let comp = job.manifest.component.as_deref().unwrap_or("");
            let rollback_ver = (job.last_known_good_version != "0.0.0")
                .then_some(job.last_known_good_version.as_str());
            let comp_checker = job.manifest.health_url.as_ref().map(|url| {
                Arc::new(ComponentHttpHealthCheck::for_component(
                    url.clone(),
                    comp,
                    rollback_ver,
                ))
            });
            return run_unlocked_rollback(
                updater,
                comp_checker,
                cloud,
                device_id,
                &job.job_id,
                health_poll_interval,
            )
            .await;
        }
        let Some(checker) = checker else {
            anyhow::bail!("health_check_not_configured");
        };
        return run_unlocked_rollback(
            updater,
            Some(checker),
            cloud,
            device_id,
            &job.job_id,
            health_poll_interval,
        )
        .await;
    }

    Ok(Some(job))
}

async fn resume_or_execute_cloud_job<C: HealthCheck + ?Sized + 'static>(
    updater: &Arc<Mutex<Updater>>,
    checker: Option<Arc<C>>,
    cloud: Option<&CloudClient>,
    device_id: &str,
    job: &Job,
    sync_pre_switch: bool,
    health_poll_interval: Duration,
) -> Result<Option<Job>> {
    if job.phase.is_pre_switch()
        && let Some(cloud) = cloud
    {
        if sync_pre_switch {
            match sync_pre_switch_cloud_job(updater, cloud, device_id, job).await? {
                PreSwitchSyncOutcome::Proceed => {}
                PreSwitchSyncOutcome::Deferred => return Ok(Some(job.clone())),
                PreSwitchSyncOutcome::Cancelled(cancelled) => return Ok(Some(*cancelled)),
            }
        }
        let needs_dl = {
            let guard = updater.lock().await;
            guard
                .job()?
                .is_some_and(|j| matches!(j.phase, JobPhase::Scheduled | JobPhase::Downloading))
        };
        if needs_dl {
            match download_cloud_job_with_retry_and_refresh(updater, cloud, device_id, &job.job_id)
                .await?
            {
                CloudDownloadOutcome::Ready => {}
                CloudDownloadOutcome::Deferred => return Ok(Some(job.clone())),
                CloudDownloadOutcome::Cancelled(cancelled) => return Ok(Some(*cancelled)),
                CloudDownloadOutcome::Failed(failed) => return Ok(Some(*failed)),
            }
        }
    }
    execute_cloud_job_streaming(updater, checker, cloud, device_id, health_poll_interval).await
}

/// Runs startup recovery for any persisted incomplete job (including reconciling any pending
/// `doso-ota` self-upgrade), syncing pre-switch cloud jobs with SWAS and keeping `JobOrigin::Lan`
/// jobs isolated from cloud downloads/reporting.
pub async fn recover_on_startup<C: HealthCheck + ?Sized + 'static>(
    updater: &Arc<Mutex<Updater>>,
    checker: Option<Arc<C>>,
    cloud: Option<&CloudClient>,
    health_poll_interval: Duration,
) -> Result<Option<Job>> {
    let (device_id, reconciled, initial_job) = {
        let guard = updater.lock().await;
        let device_id = guard.profile().device_id;
        let reconciled = guard.reconcile_self_upgrade(true)?;
        let initial_job = if reconciled.is_some() {
            None
        } else {
            guard.job()?
        };
        (device_id, reconciled, initial_job)
    };

    if let Some(reconciled) = reconciled {
        if reconciled.origin == JobOrigin::Cloud {
            let _ = report_live_job(updater, cloud, &device_id, &reconciled).await;
        }
        return Ok(Some(reconciled));
    }

    let Some(job) = initial_job else {
        return Ok(None);
    };
    if job.phase.is_terminal() {
        return Ok(None);
    }

    // Never HTTP-download or report local LAN jobs to SWAS.
    if job.origin == JobOrigin::Lan {
        let guard = updater.lock().await;
        let incomplete_upload = matches!(job.phase, JobPhase::Scheduled | JobPhase::Downloading)
            || (job.phase.is_pre_switch() && !guard.has_complete_staged_artifacts(&job));
        if incomplete_upload {
            return guard.fail_lan_incomplete_on_startup(&job.job_id, "lan_upload_interrupted");
        }
        return guard
            .execute_active_job(checker, health_poll_interval, |_| {})
            .await;
    }

    resume_or_execute_cloud_job(
        updater,
        checker,
        cloud,
        &device_id,
        &job,
        true,
        health_poll_interval,
    )
    .await
}

/// Performs one cloud poll cycle: skips local `JobOrigin::Lan` jobs, syncs and resumes any
/// pre-switch/active `JobOrigin::Cloud` job (cancelling cleanly on cloud terminal/404/409 and
/// refreshing signed URLs when needed), or fetches `next-job` and executes it end-to-end.
pub async fn poll_and_execute_once<C: HealthCheck + ?Sized + 'static>(
    updater: &Arc<Mutex<Updater>>,
    checker: Option<Arc<C>>,
    cloud: &CloudClient,
    health_poll_interval: Duration,
) -> Result<Option<Job>> {
    let (device_id, existing_job) = {
        let guard = updater.lock().await;
        (guard.profile().device_id, guard.job()?)
    };

    if let Some(job) = existing_job
        && !job.phase.is_terminal()
    {
        // Never hijack or report an active local LAN job to SWAS.
        if job.origin == JobOrigin::Lan {
            return Ok(None);
        }
        return resume_or_execute_cloud_job(
            updater,
            checker,
            Some(cloud),
            &device_id,
            &job,
            true,
            health_poll_interval,
        )
        .await;
    }

    let Some(next) = cloud.fetch_next_job(&device_id).await? else {
        return Ok(None);
    };
    let scheduled = {
        let guard = updater.lock().await;
        match guard.schedule_with_id_and_origin(
            &next.manifest,
            &next.idempotency_key,
            Some(next.job_id.clone()),
            JobOrigin::Cloud,
        ) {
            Ok(job) => job,
            Err(error) => {
                let ver = guard.profile().current_version;
                let report = CloudJobReport {
                    phase: "failed".into(),
                    bytes_downloaded: Some(0),
                    current_version: Some(ver),
                    message: Some(format!("{error:#}")),
                };
                drop(guard);
                let _ = report_job_and_reconcile(updater, cloud, &device_id, &next.job_id, &report)
                    .await;
                return Err(error);
            }
        }
    };

    // If a terminal job already existed locally (previous report_job lost to network drop),
    // re-report its terminal phase so cloud/release stops returning it on next-job.
    if scheduled.phase.is_terminal() {
        let _ = report_live_job(updater, Some(cloud), &device_id, &scheduled).await;
        return Ok(Some(scheduled));
    }

    resume_or_execute_cloud_job(
        updater,
        checker,
        Some(cloud),
        &device_id,
        &scheduled,
        false,
        health_poll_interval,
    )
    .await
}

/// Polls and executes at most one pending cloud remote command for this robot,
/// reporting the structured outcome back to `cloud/release` over outbound HTTPS.
pub async fn poll_and_execute_command_once(
    updater: &Arc<Mutex<Updater>>,
    cloud: &CloudClient,
    admin_url: &str,
    admin_token: Option<&str>,
) -> Result<Option<String>> {
    let device_id = { updater.lock().await.profile().device_id };
    let Some(cmd) = cloud.fetch_next_command(&device_id).await? else {
        return Ok(None);
    };
    let _ = cloud
        .report_command(
            &device_id,
            &cmd.command_id,
            &CloudCommandReport {
                status: "running".into(),
                output: None,
                error: None,
            },
        )
        .await;

    let outcome: Result<String> = match cmd.kind.as_str() {
        "collect_logs" => {
            let unit = cmd
                .unit
                .clone()
                .unwrap_or_else(|| "doso-brainstem.service".into());
            let lines = cmd.lines.unwrap_or(100);
            tokio::task::spawn_blocking(move || collect_unit_journal_tail(&unit, lines))
                .await
                .map_err(|e| anyhow::anyhow!("collect_logs_join: {e}"))
                .and_then(|r| r)
        }
        "restart_service" => {
            let unit = cmd
                .unit
                .clone()
                .ok_or_else(|| anyhow::anyhow!("remote_unit_required"));
            match unit {
                Ok(u) => {
                    let updater_bg = updater.clone();
                    tokio::task::spawn_blocking(move || {
                        let guard = updater_bg.blocking_lock();
                        guard
                            .restart_allowed_service(&u)
                            .map(|()| format!("restarted {u}"))
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("restart_service_join: {e}"))
                    .and_then(|r| r)
                }
                Err(e) => Err(e),
            }
        }
        "ops_tunnel_ensure" => {
            let updater_bg = updater.clone();
            tokio::task::spawn_blocking(move || {
                let guard = updater_bg.blocking_lock();
                guard
                    .restart_allowed_service("doso-ops-tunnel.service")
                    .map(|()| "restarted doso-ops-tunnel.service".to_string())
            })
            .await
            .map_err(|e| anyhow::anyhow!("ops_tunnel_ensure_join: {e}"))
            .and_then(|r| r)
        }
        "rollback_firmware" => {
            let comp = cmd.component.clone().unwrap_or_else(|| "brainstem".into());
            let updater_bg = updater.clone();
            let res = tokio::task::spawn_blocking(move || {
                let guard = updater_bg.blocking_lock();
                guard
                    .rollback_to_last_known_good(&comp)
                    .map(|restored| format!("rolled back {comp} -> {restored}"))
            })
            .await
            .map_err(|e| anyhow::anyhow!("rollback_firmware_join: {e}"))
            .and_then(|r| r);
            if res.is_ok() {
                let status = collect_device_status_report(updater, admin_url, admin_token).await;
                let _ = cloud.report_device_status(&device_id, &status).await;
            }
            res
        }
        "clear_recovery" => {
            let updater_bg = updater.clone();
            let res = tokio::task::spawn_blocking(move || {
                let guard = updater_bg.blocking_lock();
                guard.clear_recovery().map(|job| {
                    let current_version = guard.profile().current_version;
                    serde_json::json!({
                        "clearedJobId": job.job_id,
                        "phase": job.phase.as_str(),
                        "currentVersion": current_version,
                        "note": job.error,
                    })
                    .to_string()
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("clear_recovery_join: {e}"))
            .and_then(|r| r);
            if res.is_ok() {
                let status = collect_device_status_report(updater, admin_url, admin_token).await;
                let _ = cloud.report_device_status(&device_id, &status).await;
            }
            res
        }
        "status_refresh" => {
            let status = collect_device_status_report(updater, admin_url, admin_token).await;
            let _ = cloud.report_device_status(&device_id, &status).await;
            let current_version = { updater.lock().await.profile().current_version };
            let mut diag = serde_json::to_value(&status)?;
            if let Some(obj) = diag.as_object_mut() {
                obj.insert(
                    "currentVersion".into(),
                    serde_json::Value::String(current_version),
                );
                if !obj.contains_key("localJob") {
                    obj.insert("localJob".into(), serde_json::Value::Null);
                }
                if !obj.contains_key("safety") {
                    obj.insert("safety".into(), serde_json::Value::Null);
                }
            }
            serde_json::to_string_pretty(&diag).map_err(Into::into)
        }
        other => Err(anyhow::anyhow!("unsupported_remote_command: {other}")),
    };

    let report = match outcome {
        Ok(out) => CloudCommandReport {
            status: "succeeded".into(),
            output: Some(out),
            error: None,
        },
        Err(err) => CloudCommandReport {
            status: "failed".into(),
            output: None,
            error: Some(format!("{err:#}")),
        },
    };
    if let Err(err) = cloud
        .report_command(&device_id, &cmd.command_id, &report)
        .await
    {
        eprintln!("ota_cloud_command_report_error: {err}");
    }
    Ok(Some(cmd.command_id))
}

/// Background autonomous cloud polling loop (interruptible by `shutdown_rx`).
pub async fn run_cloud_loop<C: HealthCheck + 'static>(
    updater: Arc<Mutex<Updater>>,
    checker: Option<Arc<C>>,
    config: CloudPollConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let Ok(cloud) = CloudClient::new(config.cloud_url.clone(), config.token.clone()) else {
        eprintln!("ota_cloud_client_init_failed");
        return;
    };
    if let Err(error) = recover_on_startup(
        &updater,
        checker.clone(),
        Some(&cloud),
        config.health_poll_interval,
    )
    .await
    {
        eprintln!("ota_startup_recovery_error: {error}");
    }
    let admin_url = std::env::var("DOSO_POLICY_ADMIN_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:5054".into());
    let admin_token = std::env::var("DOSO_POLICY_ADMIN_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty());

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        if let Err(error) =
            poll_and_execute_command_once(&updater, &cloud, &admin_url, admin_token.as_deref())
                .await
        {
            eprintln!("ota_cloud_command_poll_error: {error}");
        }
        if let Err(error) = poll_and_execute_once(
            &updater,
            checker.clone(),
            &cloud,
            config.health_poll_interval,
        )
        .await
        {
            eprintln!("ota_cloud_poll_error: {error}");
        }
        if let Err(error) =
            report_device_status_once(&updater, &cloud, &admin_url, admin_token.as_deref()).await
        {
            eprintln!("ota_device_status_report_error: {error}");
        }
        tokio::select! {
            _ = tokio::time::sleep(config.poll_interval) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ArtifactType, JobPhase, Manifest, ManifestEnvelope, RollbackPolicy, ServiceRestarter, Slot,
        SystemHealthCheck, UpdaterConfig,
    };
    use axum::{
        Json, Router,
        extract::State,
        routing::{get, post},
    };
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};

    struct NoopRestarter;
    impl ServiceRestarter for NoopRestarter {
        fn restart(&self, _unit: &str) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn collects_local_brainstem_health_and_policies_json() {
        let app = Router::new()
            .route(
                "/health",
                get(|| async {
                    Json(serde_json::json!({
                        "ok": true,
                        "boot_id": "boot-xyz",
                        "version": "v0.0.1",
                        "release_id": "v0.0.1",
                        "brainstem_ready": true,
                        "strategy_ready": true,
                        "can_read_only": true,
                        "active_profile": "flat_w5"
                    }))
                }),
            )
            .route(
                "/v1/policies",
                get(|| async {
                    Json(serde_json::json!({
                        "ok": true,
                        "active_profile": "flat_w5",
                        "slots": { "flat": "flat_w5", "stairs": "stairs_cts_v39" },
                        "policies": [
                            { "name": "flat_w5", "sha256": "deadbeef", "warmup_us": 42, "golden_steps": 1, "golden_max_err": 0.0 }
                        ],
                        "rt_loop": { "max_tick_us": 50, "max_jitter_us": 75, "max_mutex_wait_us": 0, "ticks": 999 }
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let report = collect_local_brainstem_status(&format!("http://{addr}"), None)
            .await
            .unwrap();
        assert_eq!(report.boot_id.as_deref(), Some("boot-xyz"));
        assert_eq!(report.firmware_version.as_deref(), Some("v0.0.1"));
        assert_eq!(report.active_profile.as_deref(), Some("flat_w5"));
        assert_eq!(
            report.slots.get("stairs").map(String::as_str),
            Some("stairs_cts_v39")
        );
        assert_eq!(report.policies.len(), 1);
        assert_eq!(
            report.rt_loop.as_ref().map(|r| r.max_mutex_wait_us),
            Some(0)
        );
        server.abort();
    }

    #[tokio::test]
    async fn poll_re_reports_already_terminal_job_if_cloud_report_was_previously_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[41; 32]);
        let key_path = dir.path().join("pub.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "dev-rereport".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.3".into(),
            current_version: "0.0.3".into(),
            battery_percent: 95,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(dir.path().join("components")),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: 44.0,
            ota_unit: "doso-ota.service".into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Updater::with_restarter(cfg, Arc::new(NoopRestarter)).unwrap();
        let manifest = Manifest {
            manifest_version: 1,
            release_id: "rel-rereport".into(),
            channel: "qa".into(),
            sequence: 5,
            version: "0.0.4".into(),
            issued_at_ms: 1,
            expires_at_ms: i64::MAX,
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            minimum_bootloader_version: "1.0.0".into(),
            minimum_brainstem_version: "0.0.1".into(),
            minimum_battery_percent: 20,
            min_app_version: None,
            artifact_url: "https://example.test/bs.tar.gz".into(),
            artifact_size_bytes: 3,
            artifact_sha256: Manifest::artifact_hash(b"abc"),
            key_id: "k1".into(),
            rollback_policy: RollbackPolicy {
                mode: "automatic".into(),
                health_timeout_ms: 1000,
            },
            artifact_type: ArtifactType::BrainstemRelease,
            policy_slot: None,
            shadow_frames: None,
            activate: None,
            component: None,
            systemd_unit: None,
            health_url: None,
            requires: BTreeMap::new(),
            bundle_items: Vec::new(),
            delta: None,
        };
        let payload = serde_json::to_vec(&manifest).unwrap();
        let env = ManifestEnvelope {
            payload: URL_SAFE_NO_PAD.encode(&payload),
            signature: URL_SAFE_NO_PAD.encode(key.sign(&payload).to_bytes()),
        };

        // Persist a locally completed terminal job for idem-dup (simulating prior missed cloud report).
        let done_job = Job {
            job_id: "job-dup-1".into(),
            idempotency_key: "idem-dup".into(),
            device_id: "dev-rereport".into(),
            release_id: "rel-rereport".into(),
            version: "0.0.4".into(),
            manifest: manifest.clone(),
            phase: JobPhase::Succeeded,
            origin: JobOrigin::Cloud,
            downloaded_bytes: 3,
            total_bytes: 3,
            active_slot: Slot::A,
            last_known_good_slot: Slot::A,
            last_known_good_version: "0.0.3".into(),
            progress_sequence: 4,
            boot_id_before: None,
            boot_id_after: None,
            error: None,
            previous_release_path: None,
            installed_release_path: None,
        };
        std::fs::write(
            dir.path().join("state/job.json"),
            serde_json::to_vec_pretty(&done_job).unwrap(),
        )
        .unwrap();

        let reports: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reports_srv = reports.clone();
        let env_srv = env.clone();
        let app = Router::new()
            .route(
                "/v1/agent/devices/{id}/next-job",
                get(move || {
                    let e = env_srv.clone();
                    async move {
                        Json(serde_json::json!({
                            "jobId": "job-dup-1",
                            "idempotencyKey": "idem-dup",
                            "manifest": e
                        }))
                    }
                }),
            )
            .route(
                "/v1/agent/devices/{id}/jobs/{job_id}/report",
                post(
                    move |State(rep): State<Arc<std::sync::Mutex<Vec<serde_json::Value>>>>,
                          Json(body): Json<serde_json::Value>| async move {
                        rep.lock().unwrap().push(body);
                        Json(serde_json::json!({"ok": true}))
                    },
                ),
            )
            .with_state(reports_srv);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = CloudClient::new(format!("http://{addr}"), None).unwrap();
        let updater = Arc::new(Mutex::new(updater));
        let res = poll_and_execute_once::<SystemHealthCheck>(
            &updater,
            None,
            &client,
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(res.phase, JobPhase::Succeeded);
        let posted = reports.lock().unwrap();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0]["phase"], "succeeded");
        server.abort();
    }

    #[tokio::test]
    async fn executes_remote_service_restart_command_and_reports_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[42; 32]);
        let key_path = dir.path().join("pub.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        struct RecordingRestarter(Arc<std::sync::Mutex<Vec<String>>>);
        impl ServiceRestarter for RecordingRestarter {
            fn restart(&self, unit: &str) -> Result<()> {
                self.0.lock().unwrap().push(unit.to_string());
                Ok(())
            }
        }
        let restarted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "dev-cmd".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.5".into(),
            current_version: "0.0.5".into(),
            battery_percent: 90,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(dir.path().join("components")),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: 44.0,
            ota_unit: "doso-ota.service".into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater =
            Updater::with_restarter(cfg, Arc::new(RecordingRestarter(restarted.clone()))).unwrap();

        let reports: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reports_srv = reports.clone();
        let app = Router::new()
            .route(
                "/v1/agent/devices/{id}/next-command",
                get(|| async {
                    Json(serde_json::json!({
                        "commandId": "cmd-test-1",
                        "deviceId": "dev-cmd",
                        "kind": "ops_tunnel_ensure",
                        "unit": "doso-ops-tunnel.service",
                        "expiresAtMs": i64::MAX
                    }))
                }),
            )
            .route(
                "/v1/agent/devices/{id}/commands/{cmd_id}/report",
                post(
                    move |State(rep): State<Arc<std::sync::Mutex<Vec<serde_json::Value>>>>,
                          Json(body): Json<serde_json::Value>| async move {
                        rep.lock().unwrap().push(body);
                        Json(serde_json::json!({"ok": true}))
                    },
                ),
            )
            .with_state(reports_srv);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = CloudClient::new(format!("http://{addr}"), None).unwrap();
        let updater = Arc::new(Mutex::new(updater));
        let cid = poll_and_execute_command_once(&updater, &client, "http://127.0.0.1:1", None)
            .await
            .unwrap();
        assert_eq!(cid.as_deref(), Some("cmd-test-1"));
        assert_eq!(
            restarted.lock().unwrap().as_slice(),
            &["doso-ops-tunnel.service".to_string()]
        );
        let posted = reports.lock().unwrap();
        assert_eq!(posted.len(), 2);
        assert_eq!(posted[0]["status"], "running");
        assert_eq!(posted[1]["status"], "succeeded");
        server.abort();
    }

    fn make_cloud_test_updater(dir: &std::path::Path, key: &SigningKey) -> Updater {
        let key_path = dir.join("pub.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let cfg = UpdaterConfig {
            root: dir.join("state"),
            device_id: "dev-sync".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.3".into(),
            current_version: "0.0.3".into(),
            battery_percent: 95,
            online: true,
            task_running: false,
            boot_id_path: dir.join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(dir.join("components")),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: 44.0,
            ota_unit: "doso-ota.service".into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        Updater::with_restarter(cfg, Arc::new(NoopRestarter)).unwrap()
    }

    fn make_cloud_manifest(url: &str, bytes: &[u8], seq: u64) -> Manifest {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        Manifest {
            manifest_version: 1,
            release_id: format!("rel-sync-{seq}"),
            channel: "stable".into(),
            sequence: seq,
            version: format!("0.0.{}", 3 + seq),
            issued_at_ms: now - 1000,
            expires_at_ms: now + 3_600_000,
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            minimum_bootloader_version: "1.0.0".into(),
            minimum_brainstem_version: "0.0.1".into(),
            minimum_battery_percent: 20,
            min_app_version: None,
            artifact_url: url.into(),
            artifact_size_bytes: bytes.len() as u64,
            artifact_sha256: Manifest::artifact_hash(bytes),
            key_id: "k1".into(),
            rollback_policy: RollbackPolicy {
                mode: "automatic".into(),
                health_timeout_ms: 1000,
            },
            artifact_type: ArtifactType::BrainstemRelease,
            policy_slot: None,
            shadow_frames: None,
            activate: None,
            component: None,
            systemd_unit: None,
            health_url: None,
            requires: BTreeMap::new(),
            bundle_items: Vec::new(),
            delta: None,
        }
    }

    fn sign_test_manifest(manifest: &Manifest, key: &SigningKey) -> ManifestEnvelope {
        let payload = serde_json::to_vec(manifest).unwrap();
        ManifestEnvelope {
            payload: URL_SAFE_NO_PAD.encode(&payload),
            signature: URL_SAFE_NO_PAD.encode(key.sign(&payload).to_bytes()),
        }
    }

    #[tokio::test]
    async fn cloud_poll_and_startup_recovery_isolate_lan_jobs_and_fail_incomplete_lan_upload() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[43; 32]);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let app = Router::new().fallback(get(move || {
            let h = hits_srv.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                (StatusCode::OK, "unexpected-hit")
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let updater = make_cloud_test_updater(dir.path(), &key);
        let manifest = make_cloud_manifest(&format!("http://{addr}/lan-artifact"), b"abc", 1);
        let lan_job = updater
            .schedule_lan_signed(&sign_test_manifest(&manifest, &key), "idem-lan-1")
            .unwrap();
        assert_eq!(lan_job.origin, JobOrigin::Lan);

        let updater = Arc::new(Mutex::new(updater));
        let client = CloudClient::new(format!("http://{addr}"), None).unwrap();

        // 1) poll_and_execute_once MUST skip local LAN job without touching cloud or artifact URL.
        let polled = poll_and_execute_once::<SystemHealthCheck>(
            &updater,
            None,
            &client,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert!(polled.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            updater.lock().await.job().unwrap().unwrap().phase,
            JobPhase::Scheduled
        );

        // 2) recover_on_startup MUST NOT HTTP-download an interrupted LAN upload; fails cleanly!
        let recovered = recover_on_startup::<SystemHealthCheck>(
            &updater,
            None,
            Some(&client),
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(recovered.phase, JobPhase::Failed);
        assert!(
            recovered
                .error
                .as_deref()
                .unwrap_or("")
                .contains("lan_upload_interrupted")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        server.abort();
    }

    #[tokio::test]
    async fn cloud_sync_cancels_pre_switch_on_terminal_or_404_and_preserves_on_5xx_or_post_switch()
    {
        use axum::extract::Query;
        use std::sync::atomic::{AtomicU8, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[44; 32]);
        // mode: 0 = terminal:true, 1 = 404, 2 = 503
        let mode = Arc::new(AtomicU8::new(0));
        let mode_srv = mode.clone();
        let refresh_seen = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
        let refresh_srv = refresh_seen.clone();

        let app = Router::new().route(
            "/v1/agent/devices/{id}/jobs/{job_id}",
            get(
                move |Query(q): Query<std::collections::HashMap<String, String>>| {
                    let m = mode_srv.load(Ordering::SeqCst);
                    let r = refresh_srv.clone();
                    async move {
                        r.lock().unwrap().push(q.get("refresh").cloned());
                        match m {
                            0 => (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "jobId": "job-sync-1",
                                    "deviceId": "dev-sync",
                                    "phase": "cancelled",
                                    "terminal": true
                                })),
                            ),
                            1 => (
                                StatusCode::NOT_FOUND,
                                Json(serde_json::json!({ "error": "not_found" })),
                            ),
                            _ => (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({ "error": "upstream_down" })),
                            ),
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let updater = make_cloud_test_updater(dir.path(), &key);
        let manifest = make_cloud_manifest(&format!("http://{addr}/unused"), b"abc", 1);
        let persist_job = |phase: JobPhase| {
            let j = Job {
                job_id: "job-sync-1".into(),
                idempotency_key: "idem-sync-1".into(),
                device_id: "dev-sync".into(),
                release_id: manifest.release_id.clone(),
                version: manifest.version.clone(),
                manifest: manifest.clone(),
                phase,
                origin: JobOrigin::Cloud,
                downloaded_bytes: 3,
                total_bytes: 3,
                active_slot: Slot::A,
                last_known_good_slot: Slot::A,
                last_known_good_version: "0.0.3".into(),
                progress_sequence: 2,
                boot_id_before: None,
                boot_id_after: None,
                error: None,
                previous_release_path: None,
                installed_release_path: None,
            };
            std::fs::write(
                dir.path().join("state/job.json"),
                serde_json::to_vec_pretty(&j).unwrap(),
            )
            .unwrap();
        };

        let staging_file = dir.path().join("state/staging/job-sync-1.artifact");
        let client = CloudClient::new(format!("http://{addr}"), None).unwrap();
        let updater = Arc::new(Mutex::new(updater));

        // 1) Cloud returns `terminal: true` on WaitingSafeWindow -> cancelled, staging cleaned, NO ?refresh=1!
        persist_job(JobPhase::WaitingSafeWindow);
        std::fs::write(&staging_file, b"abc").unwrap();
        mode.store(0, Ordering::SeqCst);
        let out = poll_and_execute_once::<SystemHealthCheck>(
            &updater,
            None,
            &client,
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out.phase, JobPhase::Cancelled);
        assert!(!staging_file.exists());
        assert_eq!(refresh_seen.lock().unwrap().last().cloned().flatten(), None);

        // 2) Cloud returns `404` on Downloading during recover_on_startup -> cancelled, ?refresh=1 sent!
        persist_job(JobPhase::Downloading);
        std::fs::write(&staging_file, b"abc").unwrap();
        mode.store(1, Ordering::SeqCst);
        let out_404 = recover_on_startup::<SystemHealthCheck>(
            &updater,
            None,
            Some(&client),
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out_404.phase, JobPhase::Cancelled);
        assert!(!staging_file.exists());
        assert_eq!(
            refresh_seen
                .lock()
                .unwrap()
                .last()
                .cloned()
                .flatten()
                .as_deref(),
            Some("1")
        );

        // 3) Cloud returns `503` on WaitingSafeWindow (with unsafe safety check) -> NEVER cancelled!
        struct AlwaysUnsafe;
        impl crate::SafetyPreCheck for AlwaysUnsafe {
            fn query_safety(&self) -> Result<crate::SafetyStatus> {
                Ok(crate::SafetyStatus {
                    motor_output_enabled: true,
                    cms_state: Some("standing".into()),
                    vbus_min_v: Some(48.0),
                    battery_percent: Some(90),
                    low_voltage_lockout: None,
                    battery_alert: None,
                })
            }
        }
        updater
            .lock()
            .await
            .set_safety_check(Some(Arc::new(AlwaysUnsafe)));
        persist_job(JobPhase::WaitingSafeWindow);
        std::fs::write(&staging_file, b"abc").unwrap();
        mode.store(2, Ordering::SeqCst);
        let out_503 = poll_and_execute_once::<SystemHealthCheck>(
            &updater,
            None,
            &client,
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out_503.phase, JobPhase::WaitingSafeWindow);
        assert!(staging_file.exists());

        // 4) Post-switch (`Rebooting`) is NEVER cancelled even when cloud returns 404!
        persist_job(JobPhase::Rebooting);
        mode.store(1, Ordering::SeqCst);
        let before_sync_calls = refresh_seen.lock().unwrap().len();
        let err = recover_on_startup::<SystemHealthCheck>(
            &updater,
            None,
            Some(&client),
            Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("health_check_not_configured"));
        assert_eq!(refresh_seen.lock().unwrap().len(), before_sync_calls);
        assert_eq!(
            updater.lock().await.job().unwrap().unwrap().phase,
            JobPhase::Rebooting
        );

        server.abort();
    }

    #[tokio::test]
    async fn report_job_409_already_terminal_cancels_local_pre_switch_cloud_job() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[45; 32]);
        let app = Router::new()
            .route(
                "/v1/agent/devices/{id}/jobs/{job_id}",
                get(|| async {
                    Json(serde_json::json!({
                        "jobId": "job-409",
                        "deviceId": "dev-sync",
                        "phase": "waiting_safe_window",
                        "terminal": false
                    }))
                }),
            )
            .route(
                "/v1/agent/devices/{id}/jobs/{job_id}/report",
                post(|| async {
                    (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({
                            "error": {
                                "code": "job_already_terminal",
                                "message": "job already cancelled in cloud",
                                "cloudPhase": "cancelled"
                            }
                        })),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        struct AlwaysUnsafe;
        impl crate::SafetyPreCheck for AlwaysUnsafe {
            fn query_safety(&self) -> Result<crate::SafetyStatus> {
                Ok(crate::SafetyStatus {
                    motor_output_enabled: true,
                    cms_state: Some("standing".into()),
                    vbus_min_v: Some(48.0),
                    battery_percent: Some(90),
                    low_voltage_lockout: None,
                    battery_alert: None,
                })
            }
        }
        let mut updater = make_cloud_test_updater(dir.path(), &key);
        updater.set_safety_check(Some(Arc::new(AlwaysUnsafe)));
        let manifest = make_cloud_manifest(&format!("http://{addr}/unused"), b"abc", 1);
        let job = Job {
            job_id: "job-409".into(),
            idempotency_key: "idem-409".into(),
            device_id: "dev-sync".into(),
            release_id: manifest.release_id.clone(),
            version: manifest.version.clone(),
            manifest,
            phase: JobPhase::WaitingSafeWindow,
            origin: JobOrigin::Cloud,
            downloaded_bytes: 3,
            total_bytes: 3,
            active_slot: Slot::A,
            last_known_good_slot: Slot::A,
            last_known_good_version: "0.0.3".into(),
            progress_sequence: 2,
            boot_id_before: None,
            boot_id_after: None,
            error: None,
            previous_release_path: None,
            installed_release_path: None,
        };
        std::fs::write(
            dir.path().join("state/job.json"),
            serde_json::to_vec_pretty(&job).unwrap(),
        )
        .unwrap();
        let staged = dir.path().join("state/staging/job-409.artifact");
        std::fs::write(&staged, b"abc").unwrap();

        let client = CloudClient::new(format!("http://{addr}"), None).unwrap();
        let updater = Arc::new(Mutex::new(updater));
        let out = poll_and_execute_once::<SystemHealthCheck>(
            &updater,
            None,
            &client,
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out.phase, JobPhase::Cancelled);
        assert!(
            out.error
                .as_deref()
                .unwrap_or("")
                .contains("cloud_job_already_terminal: cancelled")
        );
        assert!(!staged.exists());
        server.abort();
    }

    #[tokio::test]
    async fn remote_clear_recovery_enriched_status_refresh_and_degraded_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[46; 32]);
        let health_up = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let health_up_srv = health_up.clone();
        let health_app = Router::new().route(
            "/health",
            get(move || {
                let up = health_up_srv.load(std::sync::atomic::Ordering::SeqCst);
                async move {
                    if up {
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "ok": true,
                                "boot_id": "boot-live-9",
                                "version": "v0.0.3",
                                "release_id": "rel-0.0.3",
                                "brainstem_ready": true,
                                "strategy_ready": true,
                                "can_read_only": false,
                                "motor_output_enabled": false,
                                "cms_state": "grounded",
                                "online_mask": 65535,
                                "imu_fresh": true,
                                "vbus_min_v": 48.7,
                                "battery_percent": 91
                            })),
                        )
                    } else {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!("not-a-health-obj")),
                        )
                    }
                }
            }),
        );
        let h_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let h_addr = h_listener.local_addr().unwrap();
        let h_srv = tokio::spawn(async move {
            let _ = axum::serve(h_listener, health_app).await;
        });

        let cmd_queue: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(vec![
                serde_json::json!({
                    "commandId": "cmd-clear-1",
                    "deviceId": "dev-sync",
                    "kind": "clear_recovery",
                    "expiresAtMs": i64::MAX
                }),
                serde_json::json!({
                    "commandId": "cmd-status-1",
                    "deviceId": "dev-sync",
                    "kind": "status_refresh",
                    "expiresAtMs": i64::MAX
                }),
            ]));
        let cmd_reports: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let status_posts: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        let q_srv = cmd_queue.clone();
        let cr_srv = cmd_reports.clone();
        let sp_srv = status_posts.clone();
        let cloud_app = Router::new()
            .route(
                "/v1/agent/devices/{id}/next-command",
                get(move || {
                    let q = q_srv.clone();
                    async move {
                        let mut guard = q.lock().unwrap();
                        if guard.is_empty() {
                            (StatusCode::NO_CONTENT, Json(serde_json::Value::Null))
                        } else {
                            (StatusCode::OK, Json(guard.remove(0)))
                        }
                    }
                }),
            )
            .route(
                "/v1/agent/devices/{id}/commands/{cid}/report",
                post(move |Json(body): Json<serde_json::Value>| {
                    let cr = cr_srv.clone();
                    async move {
                        cr.lock().unwrap().push(body);
                        Json(serde_json::json!({"ok": true}))
                    }
                }),
            )
            .route(
                "/v1/agent/devices/{id}/status",
                post(move |Json(body): Json<serde_json::Value>| {
                    let sp = sp_srv.clone();
                    async move {
                        sp.lock().unwrap().push(body);
                        Json(serde_json::json!({"ok": true}))
                    }
                }),
            );
        let c_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c_addr = c_listener.local_addr().unwrap();
        let c_srv = tokio::spawn(async move {
            let _ = axum::serve(c_listener, cloud_app).await;
        });

        let mut updater = make_cloud_test_updater(dir.path(), &key);
        updater.set_safety_check(Some(Arc::new(crate::HttpSafetyPreCheck::new(format!(
            "http://{h_addr}/health"
        )))));
        let manifest = make_cloud_manifest("https://example.test/a", b"abc", 1);
        let rec_job = Job {
            job_id: "job-rec-cmd".into(),
            idempotency_key: "idem-rec-cmd".into(),
            device_id: "dev-sync".into(),
            release_id: manifest.release_id.clone(),
            version: manifest.version.clone(),
            manifest,
            phase: JobPhase::RecoveryRequired,
            origin: JobOrigin::Cloud,
            downloaded_bytes: 3,
            total_bytes: 3,
            active_slot: Slot::A,
            last_known_good_slot: Slot::A,
            last_known_good_version: "0.0.3".into(),
            progress_sequence: 4,
            boot_id_before: None,
            boot_id_after: None,
            error: Some("rollback_failed".into()),
            previous_release_path: None,
            installed_release_path: None,
        };
        std::fs::write(
            dir.path().join("state/job.json"),
            serde_json::to_vec_pretty(&rec_job).unwrap(),
        )
        .unwrap();

        let updater = Arc::new(Mutex::new(updater));
        let client = CloudClient::new(format!("http://{c_addr}"), None).unwrap();

        // 1) Execute `clear_recovery` remote command.
        let cid1 =
            poll_and_execute_command_once(&updater, &client, &format!("http://{h_addr}"), None)
                .await
                .unwrap();
        assert_eq!(cid1.as_deref(), Some("cmd-clear-1"));
        assert_eq!(
            updater.lock().await.job().unwrap().unwrap().phase,
            JobPhase::Cancelled
        );

        // 2) Execute `status_refresh` remote command -> enriched output with safety, localJob, currentVersion!
        let cid2 =
            poll_and_execute_command_once(&updater, &client, &format!("http://{h_addr}"), None)
                .await
                .unwrap();
        assert_eq!(cid2.as_deref(), Some("cmd-status-1"));
        {
            let cr = cmd_reports.lock().unwrap();
            let last_out = cr.last().unwrap()["output"].as_str().unwrap();
            let diag: serde_json::Value = serde_json::from_str(last_out).unwrap();
            assert_eq!(diag["currentVersion"], "0.0.3");
            assert_eq!(diag["localJob"]["jobId"], "job-rec-cmd");
            assert_eq!(diag["localJob"]["origin"], "cloud");
            assert_eq!(diag["localJob"]["phase"], "cancelled");
            assert_eq!(diag["safety"]["motorOutputEnabled"], false);
            assert_eq!(diag["safety"]["cmsState"], "grounded");
            assert_eq!(diag["safety"]["onlineMask"], 65535);
            assert_eq!(diag["safety"]["imuFresh"], true);
            assert_eq!(diag["agentVersion"], env!("CARGO_PKG_VERSION"));
        }

        // 3) Degraded heartbeat when :5054/health is unreachable STILL posts DeviceStatusReport!
        health_up.store(false, std::sync::atomic::Ordering::SeqCst);
        let degraded = report_device_status_once(&updater, &client, "http://127.0.0.1:1", None)
            .await
            .unwrap();
        assert!(!degraded.brainstem_ready);
        assert!(!degraded.strategy_ready);
        assert_eq!(degraded.firmware_version.as_deref(), Some("0.0.3"));
        assert_eq!(
            degraded.agent_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert!(degraded.safety.is_none());
        assert_eq!(
            degraded.local_job.as_ref().map(|j| j.job_id.as_str()),
            Some("job-rec-cmd")
        );
        {
            let posts = status_posts.lock().unwrap();
            assert_eq!(posts.len(), 3);
            assert_eq!(posts[0]["localJob"]["phase"], "cancelled");
            assert_eq!(posts[2]["brainstemReady"], false);
            assert_eq!(posts[2]["firmwareVersion"], "0.0.3");
            assert_eq!(posts[2]["localJob"]["phase"], "cancelled");
        }

        h_srv.abort();
        c_srv.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_cloud_job_keeps_updater_lock_responsive_and_streams_ordered_phases() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Notify;

        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[47; 32]);
        let key_path = dir.path().join("pub.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let components_root = dir.path().join("components");
        let lt_v0 = components_root.join("lingtu/releases/0.0.0");
        std::fs::create_dir_all(&lt_v0).unwrap();
        crate::atomic_swap_link(&components_root.join("lingtu/current"), &lt_v0).unwrap();

        // Build > 1 MiB incompressible lingtu tarball so mid-download byte checkpointing fires.
        let src = dir.path().join("lt-src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        let mut raw_bin = vec![0u8; 1_200_000];
        let mut x: u64 = 0x1234_5678_9abc_def0;
        for b in &mut raw_bin {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (x >> 56) as u8;
        }
        std::fs::write(src.join("bin/lt-host"), &raw_bin).unwrap();
        let tar_path = dir.path().join("lingtu-0.0.1.tar.gz");
        assert!(
            std::process::Command::new("tar")
                .args(["-czf"])
                .arg(&tar_path)
                .args(["-C"])
                .arg(&src)
                .arg(".")
                .status()
                .unwrap()
                .success()
        );
        let artifact_bytes = std::fs::read(&tar_path).unwrap();
        assert!(artifact_bytes.len() > 1_050_000);

        let dl_resume = Arc::new(Notify::new());
        let dl_resume_srv = dl_resume.clone();
        let (dl_started_tx, mut dl_started_rx) = watch::channel(false);

        let artifact_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let artifact_addr = artifact_listener.local_addr().unwrap();
        let artifact_arc = Arc::new(artifact_bytes.clone());
        let dl_started_srv = dl_started_tx;
        let artifact_srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut stream, _)) = artifact_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let total = artifact_arc.len();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                );
                let split = total - 65_536;
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(&artifact_arc[..split]).await.unwrap();
                stream.flush().await.unwrap();
                let _ = dl_started_srv.send(true);
                dl_resume_srv.notified().await;
                stream.write_all(&artifact_arc[split..]).await.unwrap();
                stream.flush().await.unwrap();
            }
        });

        let health_ok = Arc::new(AtomicBool::new(false));
        let health_ok_srv = health_ok.clone();
        let (health_polled_tx, mut health_polled_rx) = watch::channel(false);

        let reports: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reports_srv = reports.clone();
        let (dl_bytes_tx, mut dl_bytes_rx) = watch::channel(false);
        let (hc_seen_tx, mut hc_seen_rx) = watch::channel(false);

        let next_job_box: Arc<std::sync::Mutex<Option<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(None));
        let next_job_srv = next_job_box.clone();

        let app = Router::new()
            .route(
                "/api/v1/health",
                get(move || {
                    let ok = health_ok_srv.load(Ordering::SeqCst);
                    let polled = health_polled_tx.clone();
                    async move {
                        let _ = polled.send(true);
                        if ok {
                            Json(serde_json::json!({
                                "status": "ok",
                                "modules_ok": 8,
                                "modules_fail": 0
                            }))
                        } else {
                            Json(serde_json::json!({
                                "status": "unhealthy",
                                "modules_fail": 1
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/agent/devices/{id}/next-job",
                get(move || {
                    let nj = next_job_srv.clone();
                    async move {
                        match nj.lock().unwrap().take() {
                            Some(v) => (StatusCode::OK, Json(v)),
                            None => (StatusCode::NO_CONTENT, Json(serde_json::Value::Null)),
                        }
                    }
                }),
            )
            .route(
                "/v1/agent/devices/{id}/jobs/{jid}/report",
                post(move |Json(body): Json<serde_json::Value>| {
                    let rep = reports_srv.clone();
                    let dl_b = dl_bytes_tx.clone();
                    let hc_n = hc_seen_tx.clone();
                    async move {
                        let phase = body["phase"].as_str().unwrap_or("").to_owned();
                        let bytes = body["bytesDownloaded"].as_u64().unwrap_or(0);
                        rep.lock().unwrap().push(body);
                        if phase == "downloading" && bytes > 0 {
                            let _ = dl_b.send(true);
                        } else if phase == "health_checking" {
                            let _ = hc_n.send(true);
                        }
                        Json(serde_json::json!({"ok": true}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let restarted = Arc::new(std::sync::Mutex::new(Vec::new()));
        struct RecRestarter(Arc<std::sync::Mutex<Vec<String>>>);
        impl ServiceRestarter for RecRestarter {
            fn restart(&self, unit: &str) -> Result<()> {
                self.0.lock().unwrap().push(unit.to_owned());
                Ok(())
            }
        }
        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "dev-stream".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.8".into(),
            current_version: "0.0.8".into(),
            battery_percent: 95,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(components_root.clone()),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: 44.0,
            ota_unit: "doso-ota.service".into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Arc::new(Mutex::new(
            Updater::with_restarter(cfg, Arc::new(RecRestarter(restarted.clone()))).unwrap(),
        ));

        let mut manifest = make_cloud_manifest(
            &format!("http://{artifact_addr}/artifact"),
            &artifact_bytes,
            2,
        );
        manifest.artifact_type = ArtifactType::ComponentRelease;
        manifest.component = Some("lingtu".into());
        manifest.version = "0.0.1".into();
        manifest.systemd_unit = None;
        manifest.health_url = Some(format!("http://{addr}/api/v1/health"));
        manifest.rollback_policy.health_timeout_ms = 5000;
        let envelope = sign_test_manifest(&manifest, &key);
        *next_job_box.lock().unwrap() = Some(serde_json::json!({
            "jobId": "job-stream-lt-1",
            "idempotencyKey": "idem-stream-lt-1",
            "manifest": envelope
        }));

        let client = CloudClient::new(format!("http://{addr}"), None).unwrap();
        let updater_poll = updater.clone();
        let poll_task = tokio::spawn(async move {
            poll_and_execute_once::<SystemHealthCheck>(
                &updater_poll,
                None,
                &client,
                Duration::from_millis(20),
            )
            .await
        });

        // 1) During active paused download: SWAS ALREADY received intermediate `downloading` bytes, and updater.lock() does NOT block!
        tokio::time::timeout(Duration::from_secs(5), dl_started_rx.wait_for(|v| *v))
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), dl_bytes_rx.wait_for(|v| *v))
            .await
            .unwrap()
            .unwrap();
        {
            let guard = tokio::time::timeout(Duration::from_millis(50), updater.lock())
                .await
                .expect("updater.lock() must stay responsive during download");
            let cur = guard.job().unwrap().unwrap();
            assert_eq!(cur.phase, JobPhase::Downloading);
            assert!(cur.downloaded_bytes > 0 && cur.downloaded_bytes < artifact_bytes.len() as u64);
        }
        dl_resume.notify_one();

        // 2) During active health polling: SWAS ALREADY received `health_checking`, and updater.lock() stays responsive!
        tokio::time::timeout(Duration::from_secs(5), health_polled_rx.wait_for(|v| *v))
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), hc_seen_rx.wait_for(|v| *v))
            .await
            .unwrap()
            .unwrap();
        {
            let guard = tokio::time::timeout(Duration::from_millis(50), updater.lock())
                .await
                .expect("updater.lock() must stay responsive during health check");
            assert_eq!(
                guard.job().unwrap().unwrap().phase,
                JobPhase::HealthChecking
            );
        }
        health_ok.store(true, Ordering::SeqCst);

        let finished = poll_task.await.unwrap().unwrap().unwrap();
        assert_eq!(finished.phase, JobPhase::Succeeded);
        assert_eq!(
            restarted.lock().unwrap().as_slice(),
            &["lt-stack.target".to_string()]
        );

        let posted = reports.lock().unwrap();
        let phases: Vec<&str> = posted
            .iter()
            .map(|r| r["phase"].as_str().unwrap())
            .collect();
        // Expect multiple live phases in causal order: downloading(s) -> verifying -> installing -> rebooting -> health_checking -> succeeded
        let pos = |p: &str| phases.iter().position(|x| *x == p).unwrap();
        assert!(pos("downloading") < pos("verifying"), "phases={phases:?}");
        assert!(pos("verifying") < pos("installing"), "phases={phases:?}");
        assert!(pos("installing") < pos("rebooting"), "phases={phases:?}");
        assert!(
            pos("rebooting") < pos("health_checking"),
            "phases={phases:?}"
        );
        assert!(
            pos("health_checking") < pos("succeeded"),
            "phases={phases:?}"
        );
        let dl_bytes: Vec<u64> = posted
            .iter()
            .filter(|r| r["phase"] == "downloading")
            .filter_map(|r| r["bytesDownloaded"].as_u64())
            .collect();
        assert!(
            dl_bytes
                .iter()
                .any(|b| *b > 0 && *b <= artifact_bytes.len() as u64),
            "expected streamed byte updates, got {dl_bytes:?}"
        );

        srv.abort();
        artifact_srv.abort();
    }

    #[tokio::test]
    async fn status_report_uses_reconciled_ota_agent_version_over_cargo_pkg_version() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[48; 32]);
        let key_path = dir.path().join("pub.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let components_root = dir.path().join("components");
        let ota_rel = components_root.join("ota/releases/0.1.4");
        std::fs::create_dir_all(&ota_rel).unwrap();
        std::fs::write(ota_rel.join("release.json"), r#"{"version":"0.1.4"}"#).unwrap();
        crate::atomic_swap_link(&components_root.join("ota/current"), &ota_rel).unwrap();

        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "dev-ver".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.8".into(),
            current_version: "0.0.8".into(),
            battery_percent: 95,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(components_root),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: 44.0,
            ota_unit: "doso-ota.service".into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Arc::new(Mutex::new(
            Updater::with_restarter(cfg, Arc::new(NoopRestarter)).unwrap(),
        ));
        let rep = collect_device_status_report(&updater, "http://127.0.0.1:1", None).await;
        assert_eq!(rep.agent_version.as_deref(), Some("0.1.4"));
    }

    #[tokio::test]
    async fn executes_voice_and_lingtu_remote_commands_with_motion_safety_and_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[49; 32]);
        let key_path = dir.path().join("pub.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let components_root = dir.path().join("components");
        for (comp, old_v, cur_v) in [("lingtu", "0.0.1", "0.0.2"), ("voice", "0.6.0", "0.7.0")] {
            let p1 = components_root.join(comp).join("releases").join(old_v);
            let p2 = components_root.join(comp).join("releases").join(cur_v);
            std::fs::create_dir_all(&p1).unwrap();
            std::fs::create_dir_all(&p2).unwrap();
            crate::atomic_swap_link(&components_root.join(comp).join("last-known-good"), &p1)
                .unwrap();
            crate::atomic_swap_link(&components_root.join(comp).join("current"), &p2).unwrap();
        }

        let health_app = Router::new().route(
            "/health",
            get(|| async {
                Json(serde_json::json!({
                    "ok": true,
                    "boot_id": "boot-cmd-1",
                    "version": "0.0.8",
                    "release_id": "rel-0.0.8",
                    "brainstem_ready": true,
                    "strategy_ready": true,
                    "can_read_only": false,
                    "motor_output_enabled": false,
                    "cms_state": "grounded"
                }))
            }),
        );
        let h_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let h_addr = h_listener.local_addr().unwrap();
        let h_srv = tokio::spawn(async move {
            let _ = axum::serve(h_listener, health_app).await;
        });

        let restarted = Arc::new(std::sync::Mutex::new(Vec::new()));
        struct RecRestarter(Arc<std::sync::Mutex<Vec<String>>>);
        impl ServiceRestarter for RecRestarter {
            fn restart(&self, unit: &str) -> Result<()> {
                self.0.lock().unwrap().push(unit.to_owned());
                Ok(())
            }
        }
        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "dev-vc-lt".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.8".into(),
            current_version: "0.0.8".into(),
            battery_percent: 95,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(components_root),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: 44.0,
            ota_unit: "doso-ota.service".into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Updater::with_restarter(cfg, Arc::new(RecRestarter(restarted.clone())))
            .unwrap()
            .with_safety_check(Arc::new(crate::HttpSafetyPreCheck::new(format!(
                "http://{h_addr}/health"
            ))));
        let updater = Arc::new(Mutex::new(updater));

        let cmd_queue: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(vec![
                serde_json::json!({
                    "commandId": "c-lt-restart",
                    "deviceId": "dev-vc-lt",
                    "kind": "restart_service",
                    "unit": "lt-stack.target",
                    "expiresAtMs": i64::MAX
                }),
                serde_json::json!({
                    "commandId": "c-voice-restart",
                    "deviceId": "dev-vc-lt",
                    "kind": "restart_service",
                    "unit": "doso-voice.service",
                    "expiresAtMs": i64::MAX
                }),
                serde_json::json!({
                    "commandId": "c-lt-rb",
                    "deviceId": "dev-vc-lt",
                    "kind": "rollback_firmware",
                    "component": "lingtu",
                    "expiresAtMs": i64::MAX
                }),
                serde_json::json!({
                    "commandId": "c-voice-rb",
                    "deviceId": "dev-vc-lt",
                    "kind": "rollback_firmware",
                    "component": "voice",
                    "expiresAtMs": i64::MAX
                }),
            ]));
        let cmd_reports: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let q_srv = cmd_queue.clone();
        let cr_srv = cmd_reports.clone();
        let cloud_app = Router::new()
            .route(
                "/v1/agent/devices/{id}/next-command",
                get(move || {
                    let q = q_srv.clone();
                    async move {
                        let mut guard = q.lock().unwrap();
                        if guard.is_empty() {
                            (StatusCode::NO_CONTENT, Json(serde_json::Value::Null))
                        } else {
                            (StatusCode::OK, Json(guard.remove(0)))
                        }
                    }
                }),
            )
            .route(
                "/v1/agent/devices/{id}/commands/{cid}/report",
                post(move |Json(body): Json<serde_json::Value>| {
                    let cr = cr_srv.clone();
                    async move {
                        cr.lock().unwrap().push(body);
                        Json(serde_json::json!({"ok": true}))
                    }
                }),
            )
            .route(
                "/v1/agent/devices/{id}/status",
                post(|| async { Json(serde_json::json!({"ok": true})) }),
            );
        let c_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c_addr = c_listener.local_addr().unwrap();
        let c_srv = tokio::spawn(async move {
            let _ = axum::serve(c_listener, cloud_app).await;
        });

        let client = CloudClient::new(format!("http://{c_addr}"), None).unwrap();
        for _ in 0..4 {
            assert!(
                poll_and_execute_command_once(&updater, &client, &format!("http://{h_addr}"), None)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(
            restarted.lock().unwrap().as_slice(),
            &[
                "lt-stack.target".to_string(),
                "doso-voice.service".to_string(),
                "lt-stack.target".to_string(),
                "doso-voice.service".to_string(),
            ]
        );
        let succeeded_count = cmd_reports
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["status"] == "succeeded")
            .count();
        assert_eq!(succeeded_count, 4);

        c_srv.abort();
        h_srv.abort();
    }

    #[tokio::test]
    async fn sync_pre_switch_handles_release_paused_revoked_and_redacts_oss_download_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[59; 32]);
        let mode = Arc::new(AtomicUsize::new(0)); // 0=paused, 1=revoked, 2=active+403-download
        let reported = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let mode_srv = mode.clone();
        let rep_srv = reported.clone();

        let app = Router::new()
            .route(
                "/v1/agent/devices/{id}/jobs/{job_id}",
                get(move || {
                    let m = mode_srv.load(Ordering::SeqCst);
                    async move {
                        match m {
                            0 => (
                                StatusCode::CONFLICT,
                                Json(serde_json::json!({
                                    "error": { "code": "release_paused", "message": "release paused by operator" }
                                })),
                            ),
                            1 => (
                                StatusCode::GONE,
                                Json(serde_json::json!({
                                    "error": { "code": "release_revoked", "message": "release revoked" }
                                })),
                            ),
                            _ => (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "jobId": "job-ks",
                                    "deviceId": "dev-sync",
                                    "phase": "scheduled",
                                    "terminal": false
                                })),
                            ),
                        }
                    }
                }),
            )
            .route(
                "/v1/agent/devices/{id}/jobs/{job_id}/report",
                post(move |Json(body): Json<serde_json::Value>| {
                    let rep = rep_srv.clone();
                    async move {
                        rep.lock().unwrap().push(body);
                        (StatusCode::OK, Json(serde_json::json!({"ok": true})))
                    }
                }),
            )
            .route(
                "/oss/secret.tar.gz",
                get(|| async { StatusCode::FORBIDDEN }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let updater = Arc::new(Mutex::new(make_cloud_test_updater(dir.path(), &key)));
        let client = CloudClient::new(format!("http://{addr}"), None).unwrap();
        let signed_url = format!(
            "http://{addr}/oss/secret.tar.gz?OSSAccessKeyId=LTAI5tLEAKED&Expires=1800000000&Signature=SECRET_SIG"
        );
        let manifest = make_cloud_manifest(&signed_url, b"abc", 10);

        let seed_job = |id: &str| {
            let job = Job {
                job_id: id.into(),
                idempotency_key: format!("idem-{id}"),
                device_id: "dev-sync".into(),
                release_id: manifest.release_id.clone(),
                version: manifest.version.clone(),
                manifest: manifest.clone(),
                phase: JobPhase::Scheduled,
                origin: JobOrigin::Cloud,
                downloaded_bytes: 0,
                total_bytes: 3,
                active_slot: Slot::A,
                last_known_good_slot: Slot::A,
                last_known_good_version: "1.0.0".into(),
                progress_sequence: 1,
                boot_id_before: None,
                boot_id_after: None,
                error: None,
                previous_release_path: None,
                installed_release_path: None,
            };
            std::fs::write(
                dir.path().join("state/job.json"),
                serde_json::to_vec_pretty(&job).unwrap(),
            )
            .unwrap();
        };

        // 1. release_paused -> deferred (stays Scheduled, does NOT proceed to download/install).
        seed_job("job-ks");
        mode.store(0, Ordering::SeqCst);
        let paused_res = poll_and_execute_once::<SystemHealthCheck>(
            &updater,
            None,
            &client,
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(paused_res.phase, JobPhase::Scheduled);

        // 2. release_revoked -> local pre-switch job cancelled immediately.
        mode.store(1, Ordering::SeqCst);
        let revoked_res = poll_and_execute_once::<SystemHealthCheck>(
            &updater,
            None,
            &client,
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(revoked_res.phase, JobPhase::Cancelled);
        assert_eq!(revoked_res.error.as_deref(), Some("cloud_release_revoked"));

        // 3. Download 403 error strips presigned OSS query params from both local job.error and cloud report!
        seed_job("job-ks");
        mode.store(2, Ordering::SeqCst);
        let failed_res = poll_and_execute_once::<SystemHealthCheck>(
            &updater,
            None,
            &client,
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(failed_res.phase, JobPhase::Failed);
        let local_err = failed_res.error.as_deref().unwrap_or("");
        assert!(
            !local_err.contains("OSSAccessKeyId"),
            "leaked in job.error: {local_err}"
        );
        assert!(
            !local_err.contains("SECRET_SIG"),
            "leaked in job.error: {local_err}"
        );
        let cloud_msgs: String = reported
            .lock()
            .unwrap()
            .iter()
            .filter_map(|r| r.get("message").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !cloud_msgs.contains("OSSAccessKeyId"),
            "leaked in cloud report: {cloud_msgs}"
        );
        assert!(
            !cloud_msgs.contains("SECRET_SIG"),
            "leaked in cloud report: {cloud_msgs}"
        );

        srv.abort();
    }
}
