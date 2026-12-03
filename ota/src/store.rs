use crate::{
    archive,
    board::BoardProfile,
    download,
    health::{ComponentHttpHealthCheck, HealthCheck, HealthReport, SafetyPreCheck},
    manifest::{
        ArtifactType, Manifest, ManifestEnvelope, compare_versions, normalize_version,
        policy_bundle_component_key, validate_artifact_url, validate_component_name,
        validate_policy_slot, validate_requires, validate_semver, validate_unit_name,
    },
    policy::PolicyAdminClient,
    system_slot::{SystemSlotBackend, SystemSlotStatus, system_slot_backend_for_kind},
};
use anyhow::{Context, Result, ensure};
use ed25519_dalek::{VerifyingKey, pkcs8::DecodePublicKey};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const DEFAULT_KEEP_HISTORY: usize = 2;
pub const DEFAULT_MIN_VBUS_V: f32 = 44.0;
pub const DEFAULT_OTA_UNIT: &str = "doso-ota.service";
pub const DEFAULT_BRAINSTEM_UNIT: &str = "doso-brainstem.service";
pub const OTA_IN_PROGRESS_FILENAME: &str = "ota-in-progress";
pub const DEFAULT_OTA_LOCK_STALE_SECS: u64 = 900;
pub const ALLOWED_REMOTE_UNITS: &[&str] = &[
    "doso-brainstem.service",
    "doso-ota.service",
    "doso-cloud-link.service",
    "doso-ops-tunnel.service",
    "doso-voice.service",
    "doso-voice-api.service",
    "doso-voice-audio.service",
    "doso-voice-memory.service",
    "lt-stack.target",
    "lt-host.service",
    "lt-driver.service",
    "lt-lidar.service",
    "lt-slam.service",
    "lt-maps.service",
    "lt-nav.service",
    "lt-terrain.service",
    "lt-explore.service",
];
pub const ALLOWED_ROLLBACK_COMPONENTS: &[&str] =
    &["brainstem", "ota", "cloud-link", "voice", "lingtu"];

fn is_motion_guarded_unit(unit: &str) -> bool {
    matches!(
        unit,
        "doso-brainstem.service" | "lt-stack.target" | "lt-driver.service" | "lt-nav.service"
    )
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Slot {
    A,
    B,
}

impl Slot {
    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Scheduled,
    Downloading,
    Verifying,
    WaitingSafeWindow,
    Installing,
    Rebooting,
    HealthChecking,
    Succeeded,
    RollbackPending,
    RollingBack,
    RolledBack,
    RecoveryRequired,
    Failed,
    Cancelled,
}

impl JobPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::WaitingSafeWindow => "waiting_safe_window",
            Self::Installing => "installing",
            Self::Rebooting => "rebooting",
            Self::HealthChecking => "health_checking",
            Self::Succeeded => "succeeded",
            Self::RollbackPending => "rollback_pending",
            Self::RollingBack => "rolling_back",
            Self::RolledBack => "rolled_back",
            Self::RecoveryRequired => "recovery_required",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded
                | Self::RolledBack
                | Self::Failed
                | Self::RecoveryRequired
                | Self::Cancelled
        )
    }

    pub fn is_pre_switch(self) -> bool {
        matches!(
            self,
            Self::Scheduled | Self::Downloading | Self::Verifying | Self::WaitingSafeWindow
        )
    }

    pub fn holds_ota_lock(self) -> bool {
        matches!(
            self,
            Self::Installing
                | Self::Rebooting
                | Self::HealthChecking
                | Self::RollbackPending
                | Self::RollingBack
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OtaInProgressLock {
    pub job_id: String,
    pub component: String,
    pub phase: String,
    pub started_at_ms: i64,
}

/// RAII guard for `<root>/ota-in-progress`. Removes the lockfile on drop unless disarmed
/// (e.g. when a job legitimately stays in `Rebooting` awaiting health verification or
/// `doso-ota` self-restart).
pub struct OtaLockGuard {
    path: PathBuf,
    armed: bool,
}

impl OtaLockGuard {
    pub fn acquire(path: PathBuf, lock: &OtaInProgressLock) -> Result<Self> {
        write_ota_lock_file(&path, lock)?;
        Ok(Self { path, armed: true })
    }

    pub fn update(&self, lock: &OtaInProgressLock) -> Result<()> {
        write_ota_lock_file(&self.path, lock)
    }

    pub fn disarm(&mut self) {
        self.armed = false;
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for OtaLockGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectOutput {
    #[serde(flatten)]
    pub profile: DeviceProfile,
    pub board_profile: BoardProfile,
    pub system_slot: SystemSlotStatus,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum JobOrigin {
    #[default]
    Cloud,
    Lan,
}

impl JobOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloud => "cloud",
            Self::Lan => "lan",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseIdentity {
    pub version: Option<String>,
    pub release_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafetyDecision {
    Safe,
    Unsafe(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSafetySummary {
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motor_output_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cms_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vbus_min_v: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_voltage_lockout: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_alert: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LocalUploadTarget {
    pub part_path: PathBuf,
    pub dest_path: PathBuf,
    pub expected_size: u64,
    pub expected_sha256: String,
}

#[derive(Debug, Clone)]
pub struct ComponentLayout {
    pub component: String,
    pub releases_dir: PathBuf,
    pub current_link: PathBuf,
    pub last_good_link: PathBuf,
    pub previous_good_link: PathBuf,
    pub state_dir: PathBuf,
    pub systemd_unit: String,
}

#[derive(Debug, Clone)]
pub struct DownloadItemPlan {
    pub url: String,
    pub dest: PathBuf,
    pub expected_size: u64,
    pub expected_sha256: String,
}

#[derive(Debug, Clone)]
pub struct DownloadPlan {
    pub job_id: String,
    pub items: Vec<DownloadItemPlan>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct PreparedReleaseInstall {
    pub job_id: String,
    pub artifact: PathBuf,
    pub expected_size: u64,
    pub expected_sha256: String,
    pub component: String,
    pub version: String,
    pub release_id: String,
    pub artifact_type: ArtifactType,
    pub layout: ComponentLayout,
    pub target_release: PathBuf,
}

#[derive(Clone)]
pub struct SafetyGateInputs {
    pub manifest: Manifest,
    pub profile: DeviceProfile,
    pub safety_check: Option<Arc<dyn SafetyPreCheck>>,
    pub min_vbus_v: f32,
}

#[derive(Clone)]
pub struct BootIdSnapshotInputs {
    pub safety_check: Option<Arc<dyn SafetyPreCheck>>,
    pub health_check: Option<Arc<dyn HealthCheck>>,
    pub boot_id_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSelfUpgrade {
    pub job_id: String,
    pub release_id: String,
    pub version: String,
    pub component: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_release_path: Option<String>,
    pub installed_release_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceProfile {
    pub device_id: String,
    pub model: String,
    pub hardware_revision: String,
    pub bootloader_version: String,
    pub brainstem_version: String,
    pub current_version: String,
    pub active_slot: Slot,
    pub battery_percent: u8,
    pub online: bool,
    pub task_running: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub component_versions: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub job_id: String,
    pub idempotency_key: String,
    pub device_id: String,
    pub release_id: String,
    pub version: String,
    pub manifest: Manifest,
    pub phase: JobPhase,
    #[serde(default)]
    pub origin: JobOrigin,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub active_slot: Slot,
    pub last_known_good_slot: Slot,
    pub last_known_good_version: String,
    pub progress_sequence: u64,
    pub boot_id_before: Option<String>,
    pub boot_id_after: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_release_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_release_path: Option<String>,
}

pub trait ServiceRestarter: Send + Sync {
    fn restart(&self, unit: &str) -> Result<()>;

    /// Returns `Ok(true)` if `unit` is active, `Ok(false)` if confirmed inactive, or `Err` if
    /// service status cannot be determined. Defaults to `Ok(true)` (fail-closed conservative
    /// assumption that the service may be active).
    fn is_active(&self, _unit: &str) -> Result<bool> {
        Ok(true)
    }
}

/// Checks whether a systemd service unit is currently active using `systemctl is-active --quiet`.
/// Returns `Ok(true)` for active (exit 0), `Ok(false)` for confirmed inactive/not-found (exit 3/4),
/// and `Err` for spawn or indeterminate systemd errors (fail-closed).
pub fn is_systemd_unit_active(unit: &str) -> Result<bool> {
    validate_unit_name(unit)?;
    let status = Command::new("systemctl")
        .args(["is-active", "--quiet", "--", unit])
        .status()
        .context("systemctl_is_active")?;
    if status.success() {
        return Ok(true);
    }
    match status.code() {
        Some(3) | Some(4) => Ok(false),
        other => anyhow::bail!("systemctl_is_active_indeterminate: exit={other:?}"),
    }
}

const SIGTERM_SIGNAL: i32 = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdRestarter {
    ota_unit: String,
    brainstem_unit: String,
}

impl Default for SystemdRestarter {
    fn default() -> Self {
        Self {
            ota_unit: DEFAULT_OTA_UNIT.to_owned(),
            brainstem_unit: DEFAULT_BRAINSTEM_UNIT.to_owned(),
        }
    }
}

impl SystemdRestarter {
    pub fn new(ota_unit: impl Into<String>) -> Self {
        Self::with_units(ota_unit, DEFAULT_BRAINSTEM_UNIT)
    }

    pub fn with_units(ota_unit: impl Into<String>, brainstem_unit: impl Into<String>) -> Self {
        let unit = ota_unit.into();
        let trimmed = unit.trim();
        let bs = brainstem_unit.into();
        let bs_trimmed = bs.trim();
        Self {
            ota_unit: if trimmed.is_empty() {
                DEFAULT_OTA_UNIT.to_owned()
            } else {
                trimmed.to_owned()
            },
            brainstem_unit: if bs_trimmed.is_empty() {
                DEFAULT_BRAINSTEM_UNIT.to_owned()
            } else {
                bs_trimmed.to_owned()
            },
        }
    }

    pub fn ota_unit(&self) -> &str {
        &self.ota_unit
    }

    pub fn brainstem_unit(&self) -> &str {
        &self.brainstem_unit
    }

    pub(crate) fn restart_args<'a>(&self, unit: &'a str) -> Vec<&'a str> {
        let trimmed = unit.trim();
        if trimmed == self.ota_unit || trimmed == self.brainstem_unit {
            vec!["restart", "--no-block", "--", unit]
        } else {
            vec!["restart", "--", unit]
        }
    }

    /// Evaluates the outcome of `systemctl restart`.
    ///
    /// Under systemd's default `KillMode=control-group`, restarting our own unit (`unit == self.ota_unit`)
    /// sends `SIGTERM` (signal 15) to the entire cgroup, which can terminate the short-lived `systemctl`
    /// child before it exits `0` while `doso-ota` is still shutting down gracefully. In that specific
    /// case systemd has already initiated the restart, so return `Ok(())` instead of falsely rolling
    /// back `current` and deleting `pending-self-upgrade.json`.
    fn classify_restart_outcome(
        &self,
        unit: &str,
        succeeded: bool,
        exit_code: Option<i32>,
        signal: Option<i32>,
    ) -> Result<()> {
        if succeeded {
            return Ok(());
        }
        if unit.trim() == self.ota_unit && exit_code.is_none() && signal == Some(SIGTERM_SIGNAL) {
            eprintln!(
                "ota_self_restart_sigterm_accepted: unit={unit} (systemctl terminated by SIGTERM during self-restart)"
            );
            return Ok(());
        }
        match (exit_code, signal) {
            (Some(code), _) => anyhow::bail!("service_restart_failed: {unit} (exit={code})"),
            (None, Some(sig)) => anyhow::bail!("service_restart_failed: {unit} (signal={sig})"),
            (None, None) => anyhow::bail!("service_restart_failed: {unit}"),
        }
    }

    fn evaluate_restart_status(&self, unit: &str, status: std::process::ExitStatus) -> Result<()> {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;

        self.classify_restart_outcome(unit, status.success(), status.code(), signal)
    }
}

impl ServiceRestarter for SystemdRestarter {
    fn restart(&self, unit: &str) -> Result<()> {
        if std::env::var("DOSO_OTA_SKIP_RESTART").as_deref() == Ok("1") {
            return Ok(());
        }
        // Clear any prior failed/start-limit state (e.g., after a broken release crash loop)
        // so rollback unconditionally revives the service.
        let _ = Command::new("systemctl")
            .args(["reset-failed", "--", unit])
            .status();
        let args = self.restart_args(unit);
        let status = Command::new("systemctl")
            .args(&args)
            .status()
            .context("systemctl_restart")?;
        self.evaluate_restart_status(unit, status)
    }

    fn is_active(&self, unit: &str) -> Result<bool> {
        is_systemd_unit_active(unit)
    }
}

#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    pub root: PathBuf,
    pub device_id: String,
    pub model: String,
    pub hardware_revision: String,
    pub bootloader_version: String,
    pub brainstem_version: String,
    pub current_version: String,
    pub battery_percent: u8,
    pub online: bool,
    pub task_running: bool,
    pub boot_id_path: PathBuf,
    pub verify_key_path: PathBuf,
    pub brainstem_unit: String,
    pub staging_dir: Option<PathBuf>,
    pub releases_dir: Option<PathBuf>,
    pub current_link: Option<PathBuf>,
    pub last_good_link: Option<PathBuf>,
    pub components_root: Option<PathBuf>,
    pub keep_history: usize,
    pub require_can_read_only: bool,
    pub min_vbus_v: f32,
    pub ota_unit: String,
    pub policy_admin_url: Option<String>,
    pub policy_admin_token: Option<String>,
    pub allow_insecure_http_loopback: bool,
}

pub type ServiceActiveCheckFn = Arc<dyn Fn(&str) -> Result<bool> + Send + Sync>;

pub struct Updater {
    config: UpdaterConfig,
    profile: Mutex<DeviceProfile>,
    board_profile: BoardProfile,
    system_slot: Arc<dyn SystemSlotBackend>,
    verify_key: VerifyingKey,
    restarter: Arc<dyn ServiceRestarter>,
    safety_check: Option<Arc<dyn SafetyPreCheck>>,
    health_check: Option<Arc<dyn HealthCheck>>,
    service_active_check: Option<ServiceActiveCheckFn>,
    rollback_health_timeout: Duration,
}

impl Updater {
    pub fn new(config: UpdaterConfig) -> Result<Self> {
        let restarter = Arc::new(SystemdRestarter::with_units(
            config.ota_unit.clone(),
            config.brainstem_unit.clone(),
        ));
        Self::with_restarter(config, restarter)
    }

    pub fn with_restarter(
        config: UpdaterConfig,
        restarter: Arc<dyn ServiceRestarter>,
    ) -> Result<Self> {
        validate_unit_name(&config.brainstem_unit)?;
        validate_unit_name(&config.ota_unit)?;
        let verify_key = load_public_key(&config.verify_key_path)?;
        let staging = config
            .staging_dir
            .clone()
            .unwrap_or_else(|| config.root.join("staging"));
        fs::create_dir_all(&staging)?;
        fs::create_dir_all(config.root.join("slots/a"))?;
        fs::create_dir_all(config.root.join("slots/b"))?;
        if let Some(releases_dir) = &config.releases_dir {
            fs::create_dir_all(releases_dir)?;
        }
        if let Some(components_root) = &config.components_root {
            fs::create_dir_all(components_root)?;
        }
        let persisted_version = read_trimmed(&config.root.join("current-version"))
            .unwrap_or_else(|| config.current_version.clone());
        let mut component_versions = load_component_versions(&config.root);
        component_versions
            .entry("brainstem".into())
            .or_insert_with(|| persisted_version.clone());
        let board_profile = BoardProfile::default_for_revision(&config.hardware_revision);
        let system_slot = system_slot_backend_for_kind(board_profile.system_slot_backend);
        let profile = DeviceProfile {
            device_id: config.device_id.clone(),
            model: config.model.clone(),
            hardware_revision: config.hardware_revision.clone(),
            bootloader_version: config.bootloader_version.clone(),
            brainstem_version: component_versions
                .get("brainstem")
                .cloned()
                .unwrap_or_else(|| config.brainstem_version.clone()),
            current_version: persisted_version,
            active_slot: read_slot(&config.root.join("current-slot")).unwrap_or(Slot::A),
            battery_percent: config.battery_percent,
            online: config.online,
            task_running: config.task_running,
            component_versions,
        };
        let updater = Self {
            config,
            profile: Mutex::new(profile),
            board_profile,
            system_slot,
            verify_key,
            restarter,
            safety_check: None,
            health_check: None,
            service_active_check: None,
            rollback_health_timeout: Duration::from_secs(10),
        };
        updater.cleanup_orphan_ota_lock();
        let _ = updater.reconcile_brainstem_version_if_idle(None);
        let _ = updater.reconcile_component_versions_if_idle();
        Ok(updater)
    }

    pub fn with_board_profile(mut self, board_profile: BoardProfile) -> Self {
        self.system_slot = system_slot_backend_for_kind(board_profile.system_slot_backend);
        self.board_profile = board_profile;
        self
    }

    pub fn set_board_profile(&mut self, board_profile: BoardProfile) {
        self.system_slot = system_slot_backend_for_kind(board_profile.system_slot_backend);
        self.board_profile = board_profile;
    }

    pub fn board_profile(&self) -> &BoardProfile {
        &self.board_profile
    }

    pub fn with_system_slot_backend(mut self, backend: Arc<dyn SystemSlotBackend>) -> Self {
        self.system_slot = backend;
        self
    }

    pub fn system_slot_backend(&self) -> Arc<dyn SystemSlotBackend> {
        self.system_slot.clone()
    }

    pub fn system_slot_status(&self) -> SystemSlotStatus {
        match self.system_slot.probe_status() {
            Ok(status) => status,
            Err(err) => SystemSlotStatus {
                backend: self.system_slot.backend_name().to_owned(),
                os_ab_supported: false,
                active_slot: None,
                inactive_slot: None,
                boot_good: None,
                active_image_version: None,
                detail: Some(format!("probe_error: {err}")),
            },
        }
    }

    pub fn inspect_output(&self) -> InspectOutput {
        InspectOutput {
            profile: self.profile(),
            board_profile: self.board_profile.clone(),
            system_slot: self.system_slot_status(),
        }
    }

    pub fn ota_lock_path(&self) -> PathBuf {
        self.config.root.join(OTA_IN_PROGRESS_FILENAME)
    }

    pub fn read_ota_in_progress_lock(&self) -> Result<Option<OtaInProgressLock>> {
        read_json(&self.ota_lock_path())
    }

    fn cleanup_orphan_ota_lock(&self) {
        let lock_path = self.ota_lock_path();
        if !lock_path.exists() {
            return;
        }
        let has_active_lock_job = self
            .job()
            .ok()
            .flatten()
            .is_some_and(|j| j.phase.holds_ota_lock());
        if !has_active_lock_job && !self.pending_self_upgrade_path().exists() {
            let _ = fs::remove_file(&lock_path);
        }
    }

    fn sync_ota_lock_for_job(&self, job: &Job) {
        let lock_path = self.ota_lock_path();
        if job.phase.holds_ota_lock() {
            let started_at_ms = read_json::<OtaInProgressLock>(&lock_path)
                .ok()
                .flatten()
                .filter(|existing| existing.job_id == job.job_id && existing.started_at_ms > 0)
                .map(|existing| existing.started_at_ms)
                .unwrap_or_else(now_ms);
            let lock = OtaInProgressLock {
                job_id: job.job_id.clone(),
                component: job_lock_component(job),
                phase: job.phase.as_str().to_owned(),
                started_at_ms,
            };
            let _ = write_ota_lock_file(&lock_path, &lock);
        } else {
            let _ = fs::remove_file(&lock_path);
        }
    }

    fn persist_job(&self, job: &Job) -> Result<()> {
        write_json(&self.config.root.join("job.json"), job)?;
        self.sync_ota_lock_for_job(job);
        Ok(())
    }

    pub fn with_safety_check(mut self, safety: Arc<dyn SafetyPreCheck>) -> Self {
        self.safety_check = Some(safety);
        self
    }

    pub fn set_safety_check(&mut self, safety: Option<Arc<dyn SafetyPreCheck>>) {
        self.safety_check = safety;
    }

    pub fn with_health_check(mut self, health: Arc<dyn HealthCheck>) -> Self {
        self.health_check = Some(health);
        self
    }

    pub fn set_health_check(&mut self, health: Option<Arc<dyn HealthCheck>>) {
        self.health_check = health;
    }

    pub fn health_checker(&self) -> Option<Arc<dyn HealthCheck>> {
        self.health_check.clone()
    }

    pub fn with_service_active_check(mut self, check: ServiceActiveCheckFn) -> Self {
        self.service_active_check = Some(check);
        self
    }

    pub fn set_service_active_check(&mut self, check: Option<ServiceActiveCheckFn>) {
        self.service_active_check = check;
    }

    pub fn set_rollback_health_timeout(&mut self, timeout: Duration) {
        self.rollback_health_timeout = timeout;
    }

    pub fn profile(&self) -> DeviceProfile {
        self.profile
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn config(&self) -> &UpdaterConfig {
        &self.config
    }

    pub fn safety_checker(&self) -> Option<Arc<dyn SafetyPreCheck>> {
        self.safety_check.clone()
    }

    pub fn restarter_handle(&self) -> Arc<dyn ServiceRestarter> {
        self.restarter.clone()
    }

    /// Returns the installed `ota` release version when known, falling back to compile-time
    /// package version when release links are absent.
    pub fn effective_agent_version(&self) -> String {
        self.component_version("ota")
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
    }

    fn is_service_active(&self, unit: &str) -> Result<bool> {
        if let Some(check) = &self.service_active_check {
            check(unit)
        } else {
            self.restarter.is_active(unit)
        }
    }

    fn query_live_health_report(&self) -> Option<HealthReport> {
        if let Some(safety) = &self.safety_check
            && let Ok(Some(report)) = safety.query_health_report()
        {
            return Some(report);
        }
        if let Some(health) = &self.health_check
            && let Ok(report) = health.check()
        {
            return Some(report);
        }
        None
    }

    fn snapshot_brainstem_boot_id(&self) -> Option<String> {
        if let Some(report) = self.query_live_health_report() {
            let trimmed = report.boot_id.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        read_boot_id(&self.config.boot_id_path)
    }

    async fn snapshot_brainstem_boot_id_async(&self) -> Option<String> {
        if let Some(safety) = self.safety_check.clone() {
            if let Ok(Ok(Some(report))) =
                tokio::task::spawn_blocking(move || safety.query_health_report()).await
            {
                let trimmed = report.boot_id.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        } else if let Some(health) = self.health_check.clone()
            && let Ok(Ok(report)) = tokio::task::spawn_blocking(move || health.check()).await
        {
            let trimmed = report.boot_id.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        read_boot_id(&self.config.boot_id_path)
    }

    fn has_inflight_brainstem_switch(&self) -> bool {
        self.job().ok().flatten().is_some_and(|j| {
            matches!(
                j.phase,
                JobPhase::Installing
                    | JobPhase::Rebooting
                    | JobPhase::HealthChecking
                    | JobPhase::RollbackPending
                    | JobPhase::RollingBack
            ) && (j.manifest.effective_component() == Some("brainstem")
                || j.manifest.artifact_type == ArtifactType::ReleaseBundle)
        })
    }

    /// Resolves the actual brainstem release version from the active `current` symlink target
    /// (`release.json` / `manifest.json` / semver directory name) or a live `:5054/health`
    /// version string, normalized cleanly without a leading `v`.
    pub fn resolve_actual_brainstem_version(&self, live_version: Option<&str>) -> Option<String> {
        let from_live = live_version
            .map(normalize_version)
            .filter(|v| !v.is_empty() && validate_semver(v).is_ok())
            .map(str::to_owned);
        if from_live.is_some() {
            return from_live;
        }
        if self.is_release_link_mode()
            && let Ok(layout) = self.component_layout("brainstem", None)
            && let Some(target) = resolve_link_target(&layout.current_link)
        {
            return read_release_version(&target);
        }
        None
    }

    /// Reconciles `current-version`, `components/brainstem/current-version`, and in-memory
    /// `DeviceProfile` (`current_version`, `brainstem_version`, `component_versions["brainstem"]`)
    /// with the actual running brainstem release version.
    pub fn reconcile_brainstem_version(
        &self,
        live_version: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(actual) = self.resolve_actual_brainstem_version(live_version) else {
            return Ok(None);
        };
        let root_ver_path = self.config.root.join("current-version");
        let comp_ver_path = self
            .config
            .root
            .join("components")
            .join("brainstem")
            .join("current-version");
        let root_stale = read_trimmed(&root_ver_path)
            .map(|v| normalize_version(&v) != actual)
            .unwrap_or(true);
        let comp_stale = read_trimmed(&comp_ver_path)
            .map(|v| normalize_version(&v) != actual)
            .unwrap_or(true);
        let profile_stale = {
            let p = self.profile();
            normalize_version(&p.current_version) != actual
                || normalize_version(&p.brainstem_version) != actual
                || p.component_versions
                    .get("brainstem")
                    .map(|v| normalize_version(v) != actual)
                    .unwrap_or(true)
        };
        if root_stale || comp_stale || profile_stale {
            self.record_component_commit("brainstem", &actual, None)?;
        }
        Ok(Some(actual))
    }

    /// Reconciles brainstem version only when no post-switch brainstem OTA is currently in flight
    /// (preventing unverified candidate releases from overwriting `current-version` during crash
    /// recovery).
    pub fn reconcile_brainstem_version_if_idle(
        &self,
        live_version: Option<&str>,
    ) -> Result<Option<String>> {
        if self.has_inflight_brainstem_switch() {
            return Ok(None);
        }
        self.reconcile_brainstem_version(live_version)
    }

    fn has_inflight_component_switch(&self, component: &str) -> bool {
        if component == "ota" && self.pending_self_upgrade_path().exists() {
            return true;
        }
        self.job().ok().flatten().is_some_and(|j| {
            matches!(
                j.phase,
                JobPhase::Installing
                    | JobPhase::Rebooting
                    | JobPhase::HealthChecking
                    | JobPhase::RollbackPending
                    | JobPhase::RollingBack
            ) && (j.manifest.effective_component() == Some(component)
                || j.manifest.artifact_type == ArtifactType::ReleaseBundle)
        })
    }

    /// Reconciles `components/<comp>/current-version` and `profile.component_versions` for
    /// non-brainstem components from their active `current` symlink targets when no upgrade or
    /// rollback is in flight for that component.
    pub fn reconcile_component_versions_if_idle(&self) -> Result<Vec<(String, String)>> {
        if !self.is_release_link_mode() {
            return Ok(Vec::new());
        }
        let mut candidates: Vec<String> = ["ota", "cloud-link", "voice", "lingtu"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let comp_root = self.effective_components_root();
        if let Ok(entries) = fs::read_dir(&comp_root) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && name != "brainstem"
                    && validate_component_name(name).is_ok()
                    && !candidates.iter().any(|c| c == name)
                {
                    candidates.push(name.to_owned());
                }
            }
        }
        let mut updated = Vec::new();
        for comp in candidates {
            if self.has_inflight_component_switch(&comp) {
                continue;
            }
            let Ok(layout) = self.component_layout(&comp, None) else {
                continue;
            };
            let Some(target) = resolve_link_target(&layout.current_link) else {
                continue;
            };
            let Some(actual) = read_release_version(&target) else {
                continue;
            };
            let ver_path = self
                .config
                .root
                .join("components")
                .join(&comp)
                .join("current-version");
            let disk_stale = read_trimmed(&ver_path)
                .map(|v| normalize_version(&v) != actual)
                .unwrap_or(true);
            let profile_stale = self
                .profile()
                .component_versions
                .get(&comp)
                .map(|v| normalize_version(v) != actual)
                .unwrap_or(true);
            if disk_stale || profile_stale {
                self.record_component_commit(&comp, &actual, None)?;
                updated.push((comp, actual));
            }
        }
        Ok(updated)
    }

    /// Fail-closed safety gate for disruptive operations (`restart_allowed_service` and
    /// `rollback_to_last_known_good`) targeting `doso-brainstem.service`.
    /// Blocks if safety query fails or reports `motor_output_enabled == true` or non-grounded
    /// `cms_state`, EXCEPT when `doso-brainstem.service` is confirmed already inactive.
    fn ensure_brainstem_safe_for_disruptive_op(&self, op: &str) -> Result<()> {
        if let Some(checker) = self.safety_checker() {
            match checker.query_safety() {
                Ok(safety) => {
                    ensure!(
                        !safety.motor_output_enabled,
                        "{op}_blocked_motor_output_enabled"
                    );
                    if let Some(state) = safety.cms_state.as_deref() {
                        let trimmed = state.trim();
                        ensure!(
                            trimmed.is_empty() || trimmed.eq_ignore_ascii_case("grounded"),
                            "{op}_blocked_cms_state_not_grounded: {trimmed}"
                        );
                    }
                    Ok(())
                }
                Err(query_err) => {
                    if matches!(
                        self.is_service_active(&self.config.brainstem_unit),
                        Ok(false)
                    ) {
                        return Ok(());
                    }
                    anyhow::bail!("{op}_blocked_safety_check_failed: {query_err}");
                }
            }
        } else {
            if matches!(
                self.is_service_active(&self.config.brainstem_unit),
                Ok(false)
            ) {
                return Ok(());
            }
            anyhow::bail!("{op}_blocked_safety_check_not_configured");
        }
    }

    /// Restarts an allowlisted robot systemd unit with a fail-closed safety lock
    /// before interrupting motion-capable services.
    pub fn restart_allowed_service(&self, unit: &str) -> Result<()> {
        let clean = unit.trim();
        ensure!(
            ALLOWED_REMOTE_UNITS.contains(&clean),
            "remote_unit_not_allowed"
        );
        if is_motion_guarded_unit(clean) {
            self.ensure_brainstem_safe_for_disruptive_op("restart")?;
        }
        self.restarter.restart(clean)
    }

    /// Verifies brainstem health after a manual rollback when a health checker is configured.
    /// Returns `Ok(Some(version))` if verified, `Ok(None)` if no live health checker is available,
    /// or `Err` if a configured checker fails to confirm healthy recovery within timeout.
    fn verify_manual_rollback_health(
        &self,
        expected_version: Option<&str>,
    ) -> Result<Option<String>> {
        let use_health = self.health_check.is_some();
        let safety_supports_health = if !use_health {
            if let Some(sc) = &self.safety_check {
                match sc.query_health_report() {
                    Ok(None) => false,
                    Ok(Some(rep)) => {
                        if self.report_basic_ok(&rep)
                            && expected_version.is_none_or(|ev| {
                                rep.version.is_empty()
                                    || normalize_version(&rep.version) == normalize_version(ev)
                            })
                        {
                            let ver = (!rep.version.trim().is_empty())
                                .then(|| normalize_version(&rep.version).to_owned());
                            return Ok(ver);
                        }
                        true
                    }
                    Err(_) => true,
                }
            } else {
                false
            }
        } else {
            false
        };

        if !use_health && !safety_supports_health {
            return Ok(None);
        }

        let deadline = Instant::now() + self.rollback_health_timeout;
        let poll_step = self
            .rollback_health_timeout
            .min(Duration::from_millis(250))
            .max(Duration::from_millis(10));
        loop {
            let check_res: Result<HealthReport> = if let Some(hc) = &self.health_check {
                hc.check()
            } else if let Some(sc) = &self.safety_check {
                sc.query_health_report()
                    .and_then(|opt| opt.context("health_report_unavailable"))
            } else {
                return Ok(None);
            };
            let last_err = match check_res {
                Ok(rep) => {
                    let version_ok = expected_version.is_none_or(|ev| {
                        rep.version.is_empty()
                            || normalize_version(&rep.version) == normalize_version(ev)
                    });
                    if self.report_basic_ok(&rep) && version_ok {
                        let ver = (!rep.version.trim().is_empty())
                            .then(|| normalize_version(&rep.version).to_owned());
                        return Ok(ver);
                    }
                    if !self.report_basic_ok(&rep) {
                        "rollback_health_not_ready".into()
                    } else {
                        format!(
                            "rollback_health_version_mismatch: got={}, expected={}",
                            rep.version,
                            expected_version.unwrap_or("")
                        )
                    }
                }
                Err(err) => err.to_string(),
            };
            if Instant::now() >= deadline {
                anyhow::bail!("rollback_health_verification_failed: {last_err}");
            }
            std::thread::sleep(poll_step);
        }
    }

    /// Atomically rolls back an installed component (`brainstem` / `ota` / `cloud-link` / `voice` / `lingtu`)
    /// to its `last-known-good` release link (or previous release directory) after confirming
    /// fail-closed safety, restarts the component service, verifies health when a checker is
    /// available, syncs `current-version` + `profile`, and clears any `RecoveryRequired` job.
    pub fn rollback_to_last_known_good(&self, component: &str) -> Result<String> {
        let comp = component.trim();
        ensure!(
            ALLOWED_ROLLBACK_COMPONENTS.contains(&comp),
            "rollback_component_not_allowed"
        );
        if matches!(comp, "brainstem" | "lingtu") {
            self.ensure_brainstem_safe_for_disruptive_op("rollback")?;
        }
        ensure!(
            self.is_release_link_mode(),
            "rollback_release_link_mode_required"
        );
        let layout = self.component_layout(comp, None)?;
        let current_raw = read_link_target(&layout.current_link);
        let current = resolve_link_target(&layout.current_link);
        let mut target = resolve_link_target(&layout.last_good_link)
            .filter(|p| p.exists() && current.as_ref() != Some(p))
            .or_else(|| {
                resolve_link_target(&layout.previous_good_link)
                    .filter(|p| p.exists() && current.as_ref() != Some(p))
            });
        if target.is_none() && layout.releases_dir.is_dir() {
            let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
            if let Ok(entries) = fs::read_dir(&layout.releases_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_dir() || current.as_ref() == Some(&path) {
                        continue;
                    }
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    candidates.push((mtime, path));
                }
            }
            candidates.sort_by(|a, b| b.0.cmp(&a.0));
            target = candidates.into_iter().next().map(|(_, p)| p);
        }
        let rollback_target =
            target.ok_or_else(|| anyhow::anyhow!("no_previous_release_available"))?;
        let target_version = read_release_version(&rollback_target);
        let _lock_guard = OtaLockGuard::acquire(
            self.ota_lock_path(),
            &OtaInProgressLock {
                job_id: format!("manual-rollback-{}", Uuid::new_v4()),
                component: comp.to_owned(),
                phase: JobPhase::RollingBack.as_str().to_owned(),
                started_at_ms: now_ms(),
            },
        )?;
        atomic_swap_link(&layout.current_link, &rollback_target)?;
        if let Err(err) = self.restarter.restart(&layout.systemd_unit) {
            if let Some(prev) = current_raw {
                let _ = atomic_swap_link(&layout.current_link, &prev);
            }
            return Err(err);
        }
        let verified_version = if comp == "brainstem" {
            self.verify_manual_rollback_health(target_version.as_deref())?
        } else {
            None
        };
        let restored_label = rollback_target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("previous")
            .to_string();
        let synced_version = verified_version
            .or(target_version)
            .unwrap_or_else(|| normalize_version(&restored_label).to_owned());
        if !synced_version.is_empty() {
            self.record_component_commit(comp, &synced_version, None)?;
        }
        if let Some(mut job) = self.job()?
            && job.phase == JobPhase::RecoveryRequired
        {
            self.cleanup_staging(&job.job_id);
            job.phase = JobPhase::RolledBack;
            job.error = Some(format!(
                "recovery_cleared_by_rollback: {comp} -> {synced_version}"
            ));
            job.progress_sequence += 1;
            self.persist_job(&job)?;
        }
        Ok(restored_label)
    }

    /// Explicitly clears a `JobPhase::RecoveryRequired` lock after verifying live brainstem
    /// health confirms `brainstem_ready && !motor_output_enabled`, reconciling `current-version`,
    /// transitioning the job to `JobPhase::Cancelled` with an audit note, and cleaning staging.
    pub fn clear_recovery(&self) -> Result<Job> {
        let mut job = self.required_job()?;
        ensure!(
            job.phase == JobPhase::RecoveryRequired,
            "ota_not_in_recovery_required"
        );
        let report = if let Some(hc) = &self.health_check {
            hc.check().context("clear_recovery_health_check_failed")?
        } else if let Some(sc) = &self.safety_check {
            sc.query_health_report()
                .context("clear_recovery_health_check_failed")?
                .context("clear_recovery_health_check_unavailable")?
        } else {
            anyhow::bail!("clear_recovery_health_check_not_configured");
        };
        ensure!(
            report.ok && report.brainstem_ready,
            "clear_recovery_brainstem_not_ready"
        );
        ensure!(
            !report.motor_output_enabled.unwrap_or(false),
            "clear_recovery_motor_output_enabled"
        );
        let live_ver = (!report.version.trim().is_empty()).then_some(report.version.as_str());
        let _ = self.reconcile_brainstem_version(live_ver)?;
        self.cleanup_staging(&job.job_id);
        let reconciled_ver = self.profile().current_version;
        let prior = job.error.take().unwrap_or_default();
        job.phase = JobPhase::Cancelled;
        job.error = Some(if prior.is_empty() {
            format!("recovery_cleared (version={reconciled_ver})")
        } else {
            format!("recovery_cleared (version={reconciled_ver}; prior={prior})")
        });
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(job)
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.config
            .staging_dir
            .clone()
            .unwrap_or_else(|| self.config.root.join("staging"))
    }

    pub fn is_release_link_mode(&self) -> bool {
        self.config.releases_dir.is_some() || self.config.components_root.is_some()
    }

    fn effective_components_root(&self) -> PathBuf {
        self.config
            .components_root
            .clone()
            .or_else(|| {
                self.config
                    .releases_dir
                    .as_ref()
                    .and_then(|r| r.parent().map(|p| p.join("components")))
            })
            .unwrap_or_else(|| self.config.root.join("components"))
    }

    fn current_link_path(&self) -> PathBuf {
        self.config
            .current_link
            .clone()
            .unwrap_or_else(|| PathBuf::from("/opt/doso/current"))
    }

    fn last_good_link_path(&self) -> PathBuf {
        self.config
            .last_good_link
            .clone()
            .unwrap_or_else(|| PathBuf::from("/opt/doso/last-known-good"))
    }

    pub fn component_layout(
        &self,
        component: &str,
        unit_override: Option<&str>,
    ) -> Result<ComponentLayout> {
        validate_component_name(component)?;
        let systemd_unit = match unit_override {
            Some(unit) => {
                validate_unit_name(unit)?;
                unit.to_owned()
            }
            None => match component {
                "brainstem" => self.config.brainstem_unit.clone(),
                "ota" => self.config.ota_unit.clone(),
                "lingtu" => "lt-stack.target".to_owned(),
                other => format!("doso-{other}.service"),
            },
        };
        let state_dir = self.config.root.join("components").join(component);
        if component == "brainstem"
            && self.config.components_root.is_none()
            && let Some(releases_dir) = &self.config.releases_dir
        {
            let last_good_link = self.last_good_link_path();
            let previous_good_link = last_good_link.with_file_name("previous-good");
            return Ok(ComponentLayout {
                component: component.to_owned(),
                releases_dir: releases_dir.clone(),
                current_link: self.current_link_path(),
                last_good_link,
                previous_good_link,
                state_dir,
                systemd_unit,
            });
        }
        let base = self.effective_components_root().join(component);
        Ok(ComponentLayout {
            component: component.to_owned(),
            releases_dir: base.join("releases"),
            current_link: base.join("current"),
            last_good_link: base.join("last-known-good"),
            previous_good_link: base.join("previous-good"),
            state_dir,
            systemd_unit,
        })
    }

    pub fn component_version(&self, component: &str) -> Option<String> {
        read_trimmed(
            &self
                .config
                .root
                .join("components")
                .join(component)
                .join("current-version"),
        )
        .or_else(|| self.profile().component_versions.get(component).cloned())
    }

    pub fn policy_client(&self) -> PolicyAdminClient {
        let url = self
            .config
            .policy_admin_url
            .clone()
            .unwrap_or_else(|| "http://127.0.0.1:5054".into());
        PolicyAdminClient::new(url, self.config.policy_admin_token.clone())
    }

    pub fn job(&self) -> Result<Option<Job>> {
        read_json(&self.config.root.join("job.json"))
    }

    pub fn pending_self_upgrade(&self) -> Result<Option<PendingSelfUpgrade>> {
        read_json(&self.pending_self_upgrade_path())
    }

    fn pending_self_upgrade_path(&self) -> PathBuf {
        self.config.root.join("pending-self-upgrade.json")
    }

    /// Evaluates the live real-robot safety window gate before mutating or restarting
    /// `brainstem` or activating a new RL policy.
    pub fn evaluate_safety_pre_check(&self, manifest: &Manifest) -> SafetyDecision {
        if !requires_safety_gate(manifest) {
            return SafetyDecision::Safe;
        }
        let profile = self.profile();
        if profile.task_running {
            return SafetyDecision::Unsafe("task_running".into());
        }
        if let Some(checker) = &self.safety_check {
            evaluate_safety_result(
                checker.query_safety(),
                &profile,
                manifest,
                self.config.min_vbus_v,
            )
        } else if profile.battery_percent < manifest.minimum_battery_percent {
            SafetyDecision::Unsafe(format!(
                "battery_too_low: {}% < {}%",
                profile.battery_percent, manifest.minimum_battery_percent
            ))
        } else {
            SafetyDecision::Safe
        }
    }

    /// Async-safe wrapper around `evaluate_safety_pre_check` that offloads blocking HTTP
    /// queries to `tokio::task::spawn_blocking` so single-threaded runtimes never stall.
    pub async fn evaluate_safety_pre_check_async(&self, manifest: &Manifest) -> SafetyDecision {
        if !requires_safety_gate(manifest) {
            return SafetyDecision::Safe;
        }
        let profile = self.profile();
        if profile.task_running {
            return SafetyDecision::Unsafe("task_running".into());
        }
        if let Some(checker) = self.safety_check.clone() {
            let query_res = tokio::task::spawn_blocking(move || checker.query_safety())
                .await
                .map_err(|e| anyhow::anyhow!("safety_check_join: {e}"))
                .and_then(|r| r);
            evaluate_safety_result(query_res, &profile, manifest, self.config.min_vbus_v)
        } else if profile.battery_percent < manifest.minimum_battery_percent {
            SafetyDecision::Unsafe(format!(
                "battery_too_low: {}% < {}%",
                profile.battery_percent, manifest.minimum_battery_percent
            ))
        } else {
            SafetyDecision::Safe
        }
    }

    pub fn cancel(&self) -> Result<Job> {
        let mut job = self.required_job()?;
        ensure!(job.phase.is_pre_switch(), "ota_cancel_phase_invalid");
        self.cleanup_staging(&job.job_id);
        job.phase = JobPhase::Cancelled;
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(job)
    }

    /// Cancels a pre-switch `JobOrigin::Cloud` job when cloud reports it is already terminal or
    /// missing (`404` / `409 job_already_terminal`). Never touches LAN jobs or post-switch phases.
    pub fn cancel_cloud_synced(&self, job_id: &str, reason: &str) -> Result<Option<Job>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id || job.origin != JobOrigin::Cloud || !job.phase.is_pre_switch() {
            return Ok(None);
        }
        self.cleanup_staging(&job.job_id);
        job.phase = JobPhase::Cancelled;
        job.error = Some(reason.to_owned());
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(Some(job))
    }

    /// Fails an interrupted pre-switch `JobOrigin::Lan` job cleanly on startup when its staged
    /// upload is incomplete (preventing any accidental HTTP download of a LAN job).
    pub fn fail_lan_incomplete_on_startup(
        &self,
        job_id: &str,
        reason: &str,
    ) -> Result<Option<Job>> {
        let Some(job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id || job.origin != JobOrigin::Lan || !job.phase.is_pre_switch() {
            return Ok(None);
        }
        Ok(Some(self.mark_job_failed(job, reason)))
    }

    /// Marks the active job matching `job_id` as `Failed` if it is still pre-switch, cleaning up
    /// staging artifacts.
    pub fn mark_job_failed_by_id(&self, job_id: &str, reason: &str) -> Result<Option<Job>> {
        let Some(job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id || job.phase.is_terminal() {
            return Ok(None);
        }
        Ok(Some(self.mark_job_failed(job, reason)))
    }

    /// Returns true if all required staged artifact files for `job` already exist on disk with
    /// their exact manifest byte sizes.
    pub fn has_complete_staged_artifacts(&self, job: &Job) -> bool {
        if job.manifest.artifact_type == ArtifactType::ReleaseBundle {
            if job.manifest.bundle_items.is_empty() {
                return false;
            }
            let bundle_dir = self.staging_job_dir(&job.job_id);
            job.manifest.bundle_items.iter().all(|item| {
                let path = bundle_dir.join(format!("{}.artifact", item.component));
                fs::metadata(&path)
                    .is_ok_and(|m| m.is_file() && m.len() == item.artifact_size_bytes)
            })
        } else {
            let path = self.staging_artifact_path(&job.job_id);
            fs::metadata(&path)
                .is_ok_and(|m| m.is_file() && m.len() == job.manifest.artifact_size_bytes)
        }
    }

    /// Verifies a refreshed `ManifestEnvelope` from cloud (`?refresh=1`) using Ed25519 signature
    /// verification and strict equality checks across all immutable release/artifact/bundle fields,
    /// then updates the persisted job's `artifact_url`, `issued_at_ms`, `expires_at_ms`, and bundle
    /// item URLs.
    pub fn apply_refreshed_manifest(
        &self,
        job_id: &str,
        envelope: &ManifestEnvelope,
    ) -> Result<Job> {
        let mut job = self.required_job()?;
        ensure!(job.job_id == job_id, "ota_job_id_mismatch");
        ensure!(job.phase.is_pre_switch(), "ota_refresh_phase_invalid");
        let refreshed = self.decode_manifest(envelope)?;
        let allow_http = self.config.allow_insecure_http_loopback
            || std::env::var("DOSO_OTA_ALLOW_HTTP").as_deref() == Ok("1");
        ensure!(refreshed.expires_at_ms > now_ms(), "manifest_expired");

        let existing = &job.manifest;
        ensure!(
            refreshed.manifest_version == existing.manifest_version,
            "refresh_manifest_version_mismatch"
        );
        ensure!(
            refreshed.release_id == existing.release_id,
            "refresh_release_id_mismatch"
        );
        ensure!(
            refreshed.version == existing.version,
            "refresh_version_mismatch"
        );
        ensure!(
            refreshed.channel == existing.channel,
            "refresh_channel_mismatch"
        );
        ensure!(
            refreshed.sequence == existing.sequence,
            "refresh_sequence_mismatch"
        );
        ensure!(refreshed.model == existing.model, "refresh_model_mismatch");
        ensure!(
            refreshed.hardware_revision == existing.hardware_revision,
            "refresh_hardware_revision_mismatch"
        );
        ensure!(
            refreshed.artifact_type == existing.artifact_type,
            "refresh_artifact_type_mismatch"
        );
        ensure!(
            refreshed.component == existing.component,
            "refresh_component_mismatch"
        );
        ensure!(
            refreshed.policy_slot == existing.policy_slot,
            "refresh_policy_slot_mismatch"
        );
        ensure!(
            refreshed.artifact_sha256 == existing.artifact_sha256,
            "refresh_artifact_sha256_mismatch"
        );
        ensure!(
            refreshed.artifact_size_bytes == existing.artifact_size_bytes,
            "refresh_artifact_size_mismatch"
        );
        if refreshed.artifact_type != ArtifactType::ReleaseBundle
            || !refreshed.artifact_url.is_empty()
        {
            validate_artifact_url(&refreshed.artifact_url, allow_http)?;
        }
        ensure!(
            refreshed.bundle_items.len() == existing.bundle_items.len(),
            "refresh_bundle_items_len_mismatch"
        );
        for (old_item, new_item) in existing
            .bundle_items
            .iter()
            .zip(refreshed.bundle_items.iter())
        {
            ensure!(
                new_item.component == old_item.component,
                "refresh_bundle_component_mismatch"
            );
            ensure!(
                new_item.version == old_item.version,
                "refresh_bundle_version_mismatch"
            );
            ensure!(
                new_item.artifact_type == old_item.artifact_type,
                "refresh_bundle_artifact_type_mismatch"
            );
            ensure!(
                new_item.policy_slot == old_item.policy_slot,
                "refresh_bundle_policy_slot_mismatch"
            );
            ensure!(
                new_item.artifact_size_bytes == old_item.artifact_size_bytes,
                "refresh_bundle_size_mismatch"
            );
            ensure!(
                new_item.artifact_sha256 == old_item.artifact_sha256,
                "refresh_bundle_sha256_mismatch"
            );
            validate_artifact_url(&new_item.artifact_url, allow_http)?;
        }

        job.manifest.artifact_url = refreshed.artifact_url;
        job.manifest.issued_at_ms = refreshed.issued_at_ms;
        job.manifest.expires_at_ms = refreshed.expires_at_ms;
        for (old_item, new_item) in job
            .manifest
            .bundle_items
            .iter_mut()
            .zip(refreshed.bundle_items.iter())
        {
            old_item.artifact_url = new_item.artifact_url.clone();
        }
        self.persist_job(&job)?;
        Ok(job)
    }

    pub fn decode_manifest(&self, envelope: &ManifestEnvelope) -> Result<Manifest> {
        envelope
            .decode(&self.verify_key)
            .context("decode ota manifest")
    }

    /// Schedules a job from an unauthenticated LAN caller strictly restricted to Ed25519-signed
    /// `stable` non-admin releases (`brainstem`, `policy_package`, `voice`, `release_bundle` without
    /// `fw-*`/`ota`), tagged with `JobOrigin::Lan`.
    pub fn schedule_lan_signed(
        &self,
        envelope: &ManifestEnvelope,
        idempotency_key: &str,
    ) -> Result<Job> {
        let manifest = self.decode_manifest(envelope)?;
        ensure!(
            crate::manifest::is_public_direct_ota_allowed(&manifest),
            "ota_lan_manifest_not_allowed"
        );
        self.schedule_with_id_and_origin(envelope, idempotency_key, None, JobOrigin::Lan)
    }

    /// Prepares a bounded streaming upload destination for a locally pushed artifact from the
    /// phone app over LAN/hotspot (offline-capable direct OTA).
    pub fn prepare_local_upload(
        &self,
        job_id: &str,
        component: Option<&str>,
    ) -> Result<LocalUploadTarget> {
        let mut job = self.required_job()?;
        ensure!(job.job_id == job_id, "ota_job_id_mismatch");
        ensure!(
            matches!(job.phase, JobPhase::Scheduled | JobPhase::Downloading),
            "ota_upload_phase_invalid"
        );
        let (part_path, dest_path, expected_size, expected_sha256) =
            if job.manifest.artifact_type == ArtifactType::ReleaseBundle {
                let comp = component
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("ota_bundle_component_required")?;
                validate_component_name(comp)?;
                let item = job
                    .manifest
                    .bundle_items
                    .iter()
                    .find(|i| i.component == comp)
                    .context("ota_bundle_component_not_found")?;
                let bundle_dir = self.staging_job_dir(&job.job_id);
                fs::create_dir_all(&bundle_dir)?;
                (
                    bundle_dir.join(format!("{comp}.upload.part")),
                    bundle_dir.join(format!("{comp}.artifact")),
                    item.artifact_size_bytes,
                    item.artifact_sha256.clone(),
                )
            } else {
                if let Some(comp) = component.map(str::trim).filter(|s| !s.is_empty()) {
                    ensure!(
                        job.manifest.effective_component() == Some(comp),
                        "ota_upload_component_mismatch"
                    );
                }
                let staging = self.staging_dir();
                fs::create_dir_all(&staging)?;
                (
                    staging.join(format!("{}.upload.part", job.job_id)),
                    self.staging_artifact_path(&job.job_id),
                    job.manifest.artifact_size_bytes,
                    job.manifest.artifact_sha256.clone(),
                )
            };
        if job.phase == JobPhase::Scheduled {
            job.phase = JobPhase::Downloading;
            job.progress_sequence += 1;
            self.persist_job(&job)?;
        }
        Ok(LocalUploadTarget {
            part_path,
            dest_path,
            expected_size,
            expected_sha256,
        })
    }

    /// Verifies exact size and SHA-256 of a streamed local upload, atomically commits it into
    /// staging, and transitions the job to `JobPhase::Verifying` once all required artifacts are
    /// staged.
    pub fn commit_local_upload(
        &self,
        job_id: &str,
        component: Option<&str>,
        part_path: &Path,
        received_bytes: u64,
        computed_sha256: &str,
    ) -> Result<Job> {
        let mut job = self.required_job()?;
        ensure!(job.job_id == job_id, "ota_job_id_mismatch");
        ensure!(
            matches!(job.phase, JobPhase::Scheduled | JobPhase::Downloading),
            "ota_upload_phase_invalid"
        );
        let (dest_path, expected_size, expected_sha256) =
            if job.manifest.artifact_type == ArtifactType::ReleaseBundle {
                let comp = component
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("ota_bundle_component_required")?;
                let item = job
                    .manifest
                    .bundle_items
                    .iter()
                    .find(|i| i.component == comp)
                    .context("ota_bundle_component_not_found")?;
                (
                    self.staging_job_dir(&job.job_id)
                        .join(format!("{comp}.artifact")),
                    item.artifact_size_bytes,
                    item.artifact_sha256.clone(),
                )
            } else {
                (
                    self.staging_artifact_path(&job.job_id),
                    job.manifest.artifact_size_bytes,
                    job.manifest.artifact_sha256.clone(),
                )
            };

        if received_bytes != expected_size {
            let _ = fs::remove_file(part_path);
            anyhow::bail!("artifact_size_mismatch");
        }
        if !computed_sha256.eq_ignore_ascii_case(&expected_sha256) {
            let _ = fs::remove_file(part_path);
            anyhow::bail!("artifact_hash_mismatch");
        }
        if let Err(err) = fs::rename(part_path, &dest_path) {
            if err.kind() == std::io::ErrorKind::PermissionDenied && dest_path.exists() {
                fs::remove_file(&dest_path)?;
                fs::rename(part_path, &dest_path)?;
            } else {
                let _ = fs::remove_file(part_path);
                return Err(err.into());
            }
        }
        let _ = fs::remove_file(dest_path.with_extension("journal"));

        if job.manifest.artifact_type == ArtifactType::ReleaseBundle {
            let bundle_dir = self.staging_job_dir(&job.job_id);
            let mut staged_bytes = 0u64;
            let mut all_ready = true;
            for item in &job.manifest.bundle_items {
                let p = bundle_dir.join(format!("{}.artifact", item.component));
                match fs::metadata(&p) {
                    Ok(meta) if meta.len() == item.artifact_size_bytes => {
                        staged_bytes = staged_bytes.saturating_add(item.artifact_size_bytes);
                    }
                    _ => {
                        all_ready = false;
                    }
                }
            }
            job.downloaded_bytes = staged_bytes;
            job.total_bytes = job
                .manifest
                .bundle_items
                .iter()
                .map(|i| i.artifact_size_bytes)
                .sum();
            job.phase = if all_ready {
                JobPhase::Verifying
            } else {
                JobPhase::Downloading
            };
        } else {
            job.downloaded_bytes = expected_size;
            job.total_bytes = expected_size;
            job.phase = JobPhase::Verifying;
        }
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(job)
    }

    pub fn schedule(&self, envelope: &ManifestEnvelope, idempotency_key: &str) -> Result<Job> {
        self.schedule_with_id_and_origin(envelope, idempotency_key, None, JobOrigin::Cloud)
    }

    pub fn schedule_with_id(
        &self,
        envelope: &ManifestEnvelope,
        idempotency_key: &str,
        job_id_override: Option<String>,
    ) -> Result<Job> {
        self.schedule_with_id_and_origin(
            envelope,
            idempotency_key,
            job_id_override,
            JobOrigin::Cloud,
        )
    }

    pub fn schedule_with_id_and_origin(
        &self,
        envelope: &ManifestEnvelope,
        idempotency_key: &str,
        job_id_override: Option<String>,
        origin: JobOrigin,
    ) -> Result<Job> {
        ensure!(
            !idempotency_key.trim().is_empty(),
            "ota_idempotency_key_required"
        );
        if let Some(job) = self.job().context("read existing ota job")? {
            if job.idempotency_key == idempotency_key {
                return Ok(job);
            }
            ensure!(
                job.phase != JobPhase::RecoveryRequired,
                "ota_recovery_required"
            );
            ensure!(job.phase.is_terminal(), "ota_job_already_active");
        }
        let manifest = envelope
            .decode(&self.verify_key)
            .context("decode ota manifest")?;

        let live_report = self.query_live_health_report();
        let live_version = live_report
            .as_ref()
            .map(|r| normalize_version(&r.version))
            .filter(|v| !v.is_empty() && validate_semver(v).is_ok())
            .map(str::to_owned);
        let _ = self.reconcile_brainstem_version(live_version.as_deref());
        let _ = self.reconcile_component_versions_if_idle();

        let last_sequence = self.last_sequence_for(&manifest)?;
        let allow_http = self.config.allow_insecure_http_loopback
            || std::env::var("DOSO_OTA_ALLOW_HTTP").as_deref() == Ok("1");
        let profile = self.profile();
        manifest
            .validate_for_schedule_with_board(
                now_ms(),
                &profile,
                Some(&self.board_profile),
                last_sequence,
                allow_http,
            )
            .context("validate ota manifest")?;
        let active = profile.active_slot;
        let (previous_release_path, last_known_good_version) = match manifest.artifact_type {
            ArtifactType::ComponentRelease => {
                let comp = manifest.component.as_deref().unwrap_or("brainstem");
                let layout = self.component_layout(comp, manifest.systemd_unit.as_deref())?;
                let prev_raw = read_link_target(&layout.current_link);
                let prev_resolved = resolve_link_target(&layout.current_link);
                let prev = prev_raw.map(|p| p.to_string_lossy().into_owned());
                let prev_ver = prev_resolved
                    .as_deref()
                    .and_then(read_release_version)
                    .or_else(|| {
                        (comp == "brainstem")
                            .then(|| live_version.clone())
                            .flatten()
                    })
                    .or_else(|| self.component_version(comp))
                    .unwrap_or_else(|| "0.0.0".into());
                (prev, prev_ver)
            }
            ArtifactType::BrainstemRelease => {
                let (prev, prev_resolved) = if self.is_release_link_mode() {
                    let layout =
                        self.component_layout("brainstem", manifest.systemd_unit.as_deref())?;
                    (
                        read_link_target(&layout.current_link)
                            .map(|p| p.to_string_lossy().into_owned()),
                        resolve_link_target(&layout.current_link),
                    )
                } else {
                    (None, None)
                };
                let prev_ver = prev_resolved
                    .as_deref()
                    .and_then(read_release_version)
                    .or_else(|| live_version.clone())
                    .unwrap_or_else(|| profile.current_version.clone());
                (prev, prev_ver)
            }
            ArtifactType::PolicyPackage | ArtifactType::ReleaseBundle => {
                let prev_ver = live_version
                    .clone()
                    .unwrap_or_else(|| profile.current_version.clone());
                (None, prev_ver)
            }
        };
        let total_bytes = if manifest.artifact_type == ArtifactType::ReleaseBundle
            && manifest.artifact_size_bytes == 0
        {
            manifest
                .bundle_items
                .iter()
                .map(|i| i.artifact_size_bytes)
                .sum()
        } else {
            manifest.artifact_size_bytes
        };
        let boot_id_before = live_report
            .as_ref()
            .map(|r| r.boot_id.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| read_boot_id(&self.config.boot_id_path));
        let job = Job {
            job_id: job_id_override.unwrap_or_else(|| Uuid::new_v4().to_string()),
            idempotency_key: idempotency_key.to_owned(),
            device_id: profile.device_id.clone(),
            release_id: manifest.release_id.clone(),
            version: manifest.version.clone(),
            manifest: manifest.clone(),
            phase: JobPhase::Scheduled,
            origin,
            downloaded_bytes: 0,
            total_bytes,
            active_slot: active,
            last_known_good_slot: active,
            last_known_good_version,
            progress_sequence: 1,
            boot_id_before,
            boot_id_after: None,
            error: None,
            previous_release_path,
            installed_release_path: None,
        };
        self.persist_job(&job).context("persist ota job")?;
        Ok(job)
    }

    /// Prepares a lock-free download plan for the active job matching `job_id`, transitioning
    /// `Scheduled` -> `Downloading` on disk if needed.
    pub fn prepare_download_plan(&self, job_id: &str) -> Result<Option<(Job, DownloadPlan)>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id || !matches!(job.phase, JobPhase::Scheduled | JobPhase::Downloading)
        {
            return Ok(None);
        }
        let manifest = job.manifest.clone();
        ensure!(manifest.expires_at_ms > now_ms(), "artifact_url_expired");
        if job.phase != JobPhase::Downloading {
            job.phase = JobPhase::Downloading;
            job.progress_sequence += 1;
            self.persist_job(&job)?;
        }

        let mut items = Vec::new();
        let mut total_bytes = 0u64;
        if manifest.artifact_type == ArtifactType::ReleaseBundle {
            let bundle_dir = self.staging_job_dir(&job.job_id);
            fs::create_dir_all(&bundle_dir)?;
            for item in &manifest.bundle_items {
                items.push(DownloadItemPlan {
                    url: item.artifact_url.clone(),
                    dest: bundle_dir.join(format!("{}.artifact", item.component)),
                    expected_size: item.artifact_size_bytes,
                    expected_sha256: item.artifact_sha256.clone(),
                });
                total_bytes = total_bytes.saturating_add(item.artifact_size_bytes);
            }
        } else {
            let staging = self.staging_dir();
            fs::create_dir_all(&staging)?;
            items.push(DownloadItemPlan {
                url: manifest.artifact_url.clone(),
                dest: self.staging_artifact_path(&job.job_id),
                expected_size: manifest.artifact_size_bytes,
                expected_sha256: manifest.artifact_sha256.clone(),
            });
            total_bytes = manifest.artifact_size_bytes;
        }

        let plan = DownloadPlan {
            job_id: job.job_id.clone(),
            items,
            total_bytes,
        };
        Ok(Some((job, plan)))
    }

    /// Persists monotonic download progress on disk while the active job is in `Downloading`.
    pub fn update_download_progress(
        &self,
        job_id: &str,
        downloaded_bytes: u64,
    ) -> Result<Option<Job>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id || job.phase != JobPhase::Downloading {
            return Ok(None);
        }
        let clamped = if job.total_bytes > 0 {
            downloaded_bytes.min(job.total_bytes)
        } else {
            downloaded_bytes
        };
        if clamped <= job.downloaded_bytes {
            return Ok(Some(job));
        }
        job.downloaded_bytes = clamped;
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(Some(job))
    }

    /// Commits a verified download, transitioning `job_id` to `JobPhase::Verifying`.
    pub fn commit_downloaded_job(
        &self,
        job_id: &str,
        total_downloaded: u64,
    ) -> Result<Option<Job>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id || !matches!(job.phase, JobPhase::Scheduled | JobPhase::Downloading)
        {
            return Ok(None);
        }
        job.downloaded_bytes = total_downloaded;
        job.total_bytes = total_downloaded;
        job.phase = JobPhase::Verifying;
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(Some(job))
    }

    /// Executes a single download pass for the active job (without internal retries).
    pub async fn download_once(&self) -> Result<Job> {
        let job = self.required_job()?;
        let (_, plan) = self
            .prepare_download_plan(&job.job_id)?
            .context("ota_download_phase_invalid")?;
        for item in &plan.items {
            if !fs::metadata(&item.dest).is_ok_and(|m| m.is_file() && m.len() == item.expected_size)
            {
                download::download_resumable(&item.url, &item.dest, item.expected_size).await?;
            }
            download::verify_hash(&item.dest, item.expected_size, Some(&item.expected_sha256))?;
        }
        self.commit_downloaded_job(&job.job_id, plan.total_bytes)?
            .context("ota_job_missing")
    }

    /// Downloads the active job's artifact(s) with bounded transient retry (up to 2 retries
    /// with short backoff). Does not retry expired (`403`/`410`) URLs so cloud callers can
    /// refresh signed URLs cleanly.
    pub async fn download(&self) -> Result<Job> {
        const MAX_RETRIES: usize = 2;
        let mut attempt = 0;
        loop {
            match self.download_once().await {
                Ok(job) => return Ok(job),
                Err(err) => {
                    if attempt < MAX_RETRIES
                        && !download::is_url_expiry_error(&err)
                        && download::is_retryable_download_error(&err)
                    {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(200 * attempt as u64)).await;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    /// Installs a verified Channel A `brainstem_release` or `component_release` artifact.
    /// Enforces real-robot `SafetyPreCheck` before mutating or restarting brainstem; if unsafe,
    /// transitions to `JobPhase::WaitingSafeWindow` without touching slots or killing motors.
    pub fn install(&self) -> Result<Job> {
        self.install_inner(false, None)
    }

    fn park_waiting_safe_window(&self, mut job: Job, reason: String) -> Result<Job> {
        if job.phase == JobPhase::WaitingSafeWindow && job.error.as_deref() == Some(reason.as_str())
        {
            return Ok(job);
        }
        job.phase = JobPhase::WaitingSafeWindow;
        job.error = Some(reason);
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(job)
    }

    /// Returns cloned inputs needed to evaluate live install safety without holding an outer mutex.
    pub fn safety_gate_inputs(&self, job_id: &str) -> Result<Option<SafetyGateInputs>> {
        let Some(job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(
                job.phase,
                JobPhase::Verifying | JobPhase::WaitingSafeWindow | JobPhase::Installing
            )
        {
            return Ok(None);
        }
        Ok(Some(SafetyGateInputs {
            manifest: job.manifest,
            profile: self.profile(),
            safety_check: self.safety_check.clone(),
            min_vbus_v: self.config.min_vbus_v,
        }))
    }

    /// Evaluates install safety gate asynchronously using cloned inputs (no lock held).
    pub async fn evaluate_safety_inputs_unlocked(inputs: SafetyGateInputs) -> SafetyDecision {
        if !requires_safety_gate(&inputs.manifest) {
            return SafetyDecision::Safe;
        }
        if inputs.profile.task_running {
            return SafetyDecision::Unsafe("task_running".into());
        }
        if let Some(checker) = inputs.safety_check {
            let query_res = tokio::task::spawn_blocking(move || checker.query_safety())
                .await
                .map_err(|e| anyhow::anyhow!("safety_check_join: {e}"))
                .and_then(|r| r);
            evaluate_safety_result(
                query_res,
                &inputs.profile,
                &inputs.manifest,
                inputs.min_vbus_v,
            )
        } else if inputs.profile.battery_percent < inputs.manifest.minimum_battery_percent {
            SafetyDecision::Unsafe(format!(
                "battery_too_low: {}% < {}%",
                inputs.profile.battery_percent, inputs.manifest.minimum_battery_percent
            ))
        } else {
            SafetyDecision::Safe
        }
    }

    /// Parks `job_id` in `JobPhase::WaitingSafeWindow` when unsafe.
    pub fn park_waiting_safe_window_by_id(
        &self,
        job_id: &str,
        reason: &str,
    ) -> Result<Option<Job>> {
        let Some(job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(
                job.phase,
                JobPhase::Verifying | JobPhase::WaitingSafeWindow | JobPhase::Installing
            )
        {
            return Ok(None);
        }
        Ok(Some(self.park_waiting_safe_window(job, reason.to_owned())?))
    }

    /// Returns cloned inputs needed to snapshot `brainstem` `boot_id` outside an outer mutex.
    pub fn snapshot_boot_id_inputs(&self) -> BootIdSnapshotInputs {
        BootIdSnapshotInputs {
            safety_check: self.safety_check.clone(),
            health_check: self.health_check.clone(),
            boot_id_path: self.config.boot_id_path.clone(),
        }
    }

    /// Captures live `brainstem` `boot_id` asynchronously without holding an outer mutex.
    pub async fn snapshot_brainstem_boot_id_unlocked(
        inputs: BootIdSnapshotInputs,
    ) -> Option<String> {
        if let Some(safety) = inputs.safety_check {
            if let Ok(Ok(Some(report))) =
                tokio::task::spawn_blocking(move || safety.query_health_report()).await
            {
                let trimmed = report.boot_id.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        } else if let Some(health) = inputs.health_check
            && let Ok(Ok(report)) = tokio::task::spawn_blocking(move || health.check()).await
        {
            let trimmed = report.boot_id.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        read_boot_id(&inputs.boot_id_path)
    }

    pub async fn install_async(&self) -> Result<Job> {
        let job = self.required_job()?;
        ensure!(
            matches!(job.phase, JobPhase::Verifying | JobPhase::WaitingSafeWindow),
            "ota_install_phase_invalid"
        );
        if let SafetyDecision::Unsafe(reason) =
            self.evaluate_safety_pre_check_async(&job.manifest).await
        {
            return self.park_waiting_safe_window(job, reason);
        }
        let pre_captured_boot_id = if job.manifest.effective_component() == Some("brainstem") {
            Some(self.snapshot_brainstem_boot_id_async().await)
        } else {
            None
        };
        self.install_inner(true, pre_captured_boot_id)
    }

    fn build_prepared_release_install(&self, job: &Job) -> Result<Option<PreparedReleaseInstall>> {
        let manifest = &job.manifest;
        let component = match manifest.artifact_type {
            ArtifactType::ComponentRelease => manifest
                .component
                .as_deref()
                .context("component_required")?
                .to_owned(),
            ArtifactType::BrainstemRelease if self.is_release_link_mode() => "brainstem".to_owned(),
            _ => return Ok(None),
        };
        validate_release_dir_segment(&manifest.version)?;
        let layout = self.component_layout(&component, manifest.systemd_unit.as_deref())?;
        let target_release = layout.releases_dir.join(&manifest.version);
        Ok(Some(PreparedReleaseInstall {
            job_id: job.job_id.clone(),
            artifact: self.staging_artifact_path(&job.job_id),
            expected_size: manifest.artifact_size_bytes,
            expected_sha256: manifest.artifact_sha256.clone(),
            component,
            version: manifest.version.clone(),
            release_id: manifest.release_id.clone(),
            artifact_type: manifest.artifact_type,
            layout,
            target_release,
        }))
    }

    /// Transitions a release-link job into `JobPhase::Installing` and returns extraction plan so
    /// hash verification & archive extraction can run outside `Updater` locking.
    /// Returns `Ok(None)` when the job is not active, not in `Verifying`/`WaitingSafeWindow`, or
    /// uses non-release-link modes (legacy A/B slot, `PolicyPackage`, `ReleaseBundle`).
    pub fn begin_release_install(
        &self,
        job_id: &str,
    ) -> Result<Option<(Job, PreparedReleaseInstall)>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(job.phase, JobPhase::Verifying | JobPhase::WaitingSafeWindow)
        {
            return Ok(None);
        }
        let prepared = match self.build_prepared_release_install(&job) {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(None),
            Err(err) => return Err(self.fail_job_pre_switch(job, err)),
        };
        job.error = None;
        job.phase = JobPhase::Installing;
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(Some((job, prepared)))
    }

    /// Verifies artifact SHA-256 and extracts a release-link tarball without touching `Updater`
    /// state (safe to run inside `spawn_blocking` with no mutex held).
    pub fn extract_prepared_release(prepared: &PreparedReleaseInstall) -> Result<()> {
        download::verify_hash(
            &prepared.artifact,
            prepared.expected_size,
            Some(&prepared.expected_sha256),
        )?;
        fs::create_dir_all(&prepared.layout.releases_dir)?;
        match prepared.artifact_type {
            ArtifactType::ComponentRelease => {
                archive::extract_component_tar_gz(
                    &prepared.artifact,
                    &prepared.target_release,
                    &prepared.component,
                )?;
            }
            ArtifactType::BrainstemRelease => {
                archive::extract_release_tar_gz(&prepared.artifact, &prepared.target_release)?;
            }
            _ => anyhow::bail!("unexpected_artifact_type_for_release_extract"),
        }
        if prepared.component == "ota"
            && let Err(err) = prepare_ota_release_dir(&prepared.target_release)
        {
            let _ = fs::remove_dir_all(&prepared.target_release);
            return Err(err);
        }
        if prepared.component == "brainstem" {
            ensure_brainstem_release_manifest(
                &prepared.target_release,
                &prepared.version,
                &prepared.release_id,
            )?;
        }
        Ok(())
    }

    /// Atomically flips `last-known-good` and `current` symlinks, records `pending-self-upgrade`
    /// when updating `ota`, and advances `job_id` to `JobPhase::Rebooting` before restarting.
    pub fn commit_extracted_release_switch(
        &self,
        prepared: &PreparedReleaseInstall,
        pre_captured_boot_id: Option<Option<String>>,
    ) -> Result<Option<(Job, String)>> {
        let Some(mut job) = self.job()? else {
            if read_link_target(&prepared.layout.current_link).as_ref()
                != Some(&prepared.target_release)
            {
                let _ = fs::remove_dir_all(&prepared.target_release);
            }
            return Ok(None);
        };
        if job.job_id != prepared.job_id || job.phase != JobPhase::Installing {
            if read_link_target(&prepared.layout.current_link).as_ref()
                != Some(&prepared.target_release)
            {
                let _ = fs::remove_dir_all(&prepared.target_release);
            }
            return Ok(None);
        }

        let prev_target = read_link_target(&prepared.layout.current_link);
        if let Some(prev) = &prev_target
            && prev != &prepared.target_release
        {
            atomic_swap_link(&prepared.layout.last_good_link, prev)?;
            job.previous_release_path = Some(prev.to_string_lossy().into_owned());
        }
        if prepared.component == "brainstem" {
            let live_boot_id = match pre_captured_boot_id {
                Some(captured) => captured,
                None => self.snapshot_brainstem_boot_id(),
            };
            if let Some(live_boot_id) = live_boot_id {
                job.boot_id_before = Some(live_boot_id);
            }
        }
        atomic_swap_link(&prepared.layout.current_link, &prepared.target_release)?;
        job.installed_release_path = Some(prepared.target_release.to_string_lossy().into_owned());
        job.phase = JobPhase::Rebooting;
        job.progress_sequence += 1;
        self.persist_job(&job)?;

        if prepared.component == "ota" {
            let pending = PendingSelfUpgrade {
                job_id: job.job_id.clone(),
                release_id: job.release_id.clone(),
                version: job.version.clone(),
                component: "ota".into(),
                previous_release_path: job.previous_release_path.clone(),
                installed_release_path: prepared.target_release.to_string_lossy().into_owned(),
                previous_version: self.component_version("ota"),
                created_at_ms: now_ms(),
            };
            write_json(&self.pending_self_upgrade_path(), &pending)?;
        }

        Ok(Some((job, prepared.layout.systemd_unit.clone())))
    }

    /// Reverts the `current` symlink (and removes `pending-self-upgrade.json` for `ota`) after
    /// `restarter.restart(&unit)` fails, marking the job `Failed`.
    pub fn rollback_failed_restart(
        &self,
        job_id: &str,
        layout: &ComponentLayout,
        component: &str,
        error_msg: &str,
    ) -> Result<Option<Job>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id {
            return Ok(None);
        }
        if let Some(prev) = &job.previous_release_path {
            let _ = atomic_swap_link(&layout.current_link, Path::new(prev));
        }
        if component == "ota" {
            let _ = fs::remove_file(self.pending_self_upgrade_path());
        }
        job.phase = JobPhase::Failed;
        job.error = Some(error_msg.to_owned());
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(Some(job))
    }

    fn install_inner(
        &self,
        safety_already_verified: bool,
        pre_captured_boot_id: Option<Option<String>>,
    ) -> Result<Job> {
        let mut job = self.required_job()?;
        ensure!(
            matches!(job.phase, JobPhase::Verifying | JobPhase::WaitingSafeWindow),
            "ota_install_phase_invalid"
        );
        ensure!(
            matches!(
                job.manifest.artifact_type,
                ArtifactType::BrainstemRelease | ArtifactType::ComponentRelease
            ),
            "ota_install_requires_async_path"
        );
        let manifest = job.manifest.clone();

        if !safety_already_verified
            && let SafetyDecision::Unsafe(reason) = self.evaluate_safety_pre_check(&manifest)
        {
            return self.park_waiting_safe_window(job, reason);
        }
        job.error = None;

        if matches!(
            manifest.artifact_type,
            ArtifactType::ComponentRelease | ArtifactType::BrainstemRelease
        ) && (manifest.artifact_type == ArtifactType::ComponentRelease
            || self.is_release_link_mode())
        {
            let artifact = self.staging_artifact_path(&job.job_id);
            if let Err(err) = download::verify_hash(
                &artifact,
                manifest.artifact_size_bytes,
                Some(&manifest.artifact_sha256),
            ) {
                return Err(self.fail_job_pre_switch(job, err));
            }
            let prepared = match self.build_prepared_release_install(&job) {
                Ok(Some(p)) => p,
                Ok(None) => anyhow::bail!("ota_release_link_mode_expected"),
                Err(err) => return Err(self.fail_job_pre_switch(job, err)),
            };
            if let Err(err) = fs::create_dir_all(&prepared.layout.releases_dir) {
                return Err(self.fail_job_pre_switch(job, err.into()));
            }
            job.phase = JobPhase::Installing;
            job.progress_sequence += 1;
            self.persist_job(&job)?;

            if let Err(err) = Self::extract_prepared_release(&prepared) {
                return Err(self.fail_job_pre_switch(job, err));
            }
            let (switched, unit) = self
                .commit_extracted_release_switch(&prepared, pre_captured_boot_id)?
                .context("ota_job_missing_during_switch")?;
            if let Err(error) = self.restarter.restart(&unit) {
                let _ = self.rollback_failed_restart(
                    &switched.job_id,
                    &prepared.layout,
                    &prepared.component,
                    &error.to_string(),
                );
                return Err(error);
            }
            return Ok(switched);
        }

        let artifact = self.staging_artifact_path(&job.job_id);
        if let Err(err) = download::verify_hash(
            &artifact,
            manifest.artifact_size_bytes,
            Some(&manifest.artifact_sha256),
        ) {
            return Err(self.fail_job_pre_switch(job, err));
        }

        // Legacy A/B slot bundle installation path.
        let target_slot = job.active_slot.other();
        let target = self
            .config
            .root
            .join(format!("slots/{}/brainstem.bundle", slot_name(target_slot)));
        download::copy_verified(
            &artifact,
            &target,
            manifest.artifact_size_bytes,
            &manifest.artifact_sha256,
        )?;
        write_json(&target.with_extension("json"), &manifest)?;
        let live_boot_id = match pre_captured_boot_id {
            Some(captured) => captured,
            None => self.snapshot_brainstem_boot_id(),
        };
        if let Some(live_boot_id) = live_boot_id {
            job.boot_id_before = Some(live_boot_id);
        }
        write_slot(&self.config.root.join("current-slot"), target_slot)?;
        job.active_slot = target_slot;
        job.phase = JobPhase::Rebooting;
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        if let Err(error) = self.restarter.restart(&self.config.brainstem_unit) {
            let _ = write_slot(
                &self.config.root.join("current-slot"),
                job.last_known_good_slot,
            );
            job.phase = JobPhase::Failed;
            job.error = Some(error.to_string());
            job.progress_sequence += 1;
            self.persist_job(&job)?;
            return Err(error);
        }
        Ok(job)
    }

    /// Reconciles an in-flight `doso-ota` self-upgrade on process startup.
    /// Commits `last-known-good` + GC if `self_check()` succeeds, or atomically rolls back
    /// `components/ota/current` to `last-known-good` and restarts `doso-ota` if it fails.
    pub fn reconcile_self_upgrade_with_check<F>(&self, self_check: F) -> Result<Option<Job>>
    where
        F: FnOnce() -> Result<()>,
    {
        let Some(pending) = self.pending_self_upgrade()? else {
            return Ok(None);
        };
        let layout = self.component_layout("ota", None)?;
        let mut job = self.job()?.filter(|j| j.job_id == pending.job_id);
        match self_check() {
            Ok(()) => {
                atomic_swap_link(
                    &layout.last_good_link,
                    Path::new(&pending.installed_release_path),
                )?;
                self.record_component_commit(
                    "ota",
                    &pending.version,
                    job.as_ref().map(|j| j.manifest.sequence),
                )?;
                let _ = gc_old_releases(
                    &layout.releases_dir,
                    &layout.current_link,
                    &layout.last_good_link,
                    self.config.keep_history,
                );
                let _ = fs::remove_file(self.pending_self_upgrade_path());
                self.cleanup_staging(&pending.job_id);
                if let Some(ref mut j) = job {
                    j.phase = JobPhase::Succeeded;
                    j.error = None;
                    j.progress_sequence += 1;
                    self.persist_job(j)?;
                } else {
                    let _ = fs::remove_file(self.ota_lock_path());
                }
                Ok(job)
            }
            Err(check_err) => {
                let rollback_target = pending
                    .previous_release_path
                    .as_deref()
                    .map(PathBuf::from)
                    .or_else(|| read_link_target(&layout.last_good_link));
                let mut rolled_back_ok = false;
                let mut err_msg = format!("self_upgrade_health_failed: {check_err}");
                if let Some(prev) = rollback_target {
                    match atomic_swap_link(&layout.current_link, &prev) {
                        Ok(()) => match self.restarter.restart(&layout.systemd_unit) {
                            Ok(()) => {
                                rolled_back_ok = true;
                            }
                            Err(restart_err) => {
                                err_msg = format!(
                                    "{err_msg}; self_upgrade_rollback_restart_failed: {restart_err}"
                                );
                            }
                        },
                        Err(link_err) => {
                            err_msg =
                                format!("{err_msg}; self_upgrade_rollback_link_failed: {link_err}");
                        }
                    }
                } else {
                    err_msg = format!("{err_msg}; last_known_good_release_missing");
                }
                let _ = fs::remove_file(self.pending_self_upgrade_path());
                self.cleanup_staging(&pending.job_id);
                if let Some(ref mut j) = job {
                    j.phase = if rolled_back_ok {
                        JobPhase::RolledBack
                    } else {
                        JobPhase::RecoveryRequired
                    };
                    j.error = Some(err_msg);
                    j.progress_sequence += 1;
                    self.persist_job(j)?;
                } else {
                    let _ = fs::remove_file(self.ota_lock_path());
                }
                Ok(job)
            }
        }
    }

    pub fn reconcile_self_upgrade(&self, self_healthy: bool) -> Result<Option<Job>> {
        self.reconcile_self_upgrade_with_check(|| {
            ensure!(self_healthy, "self_upgrade_unhealthy");
            Ok(())
        })
    }

    /// Installs a verified Channel B `policy_package` via zero-restart `:5054/v1/policies/push`.
    /// Never restarts `doso-brainstem.service`; enforces safety pre-check when `activate == true`,
    /// and automatically rolls back slot on post-mutation failure.
    pub async fn install_policy(&self) -> Result<Job> {
        let mut job = self.required_job()?;
        ensure!(
            matches!(
                job.phase,
                JobPhase::Verifying | JobPhase::WaitingSafeWindow | JobPhase::Installing
            ),
            "ota_policy_install_phase_invalid"
        );
        ensure!(
            job.manifest.artifact_type == ArtifactType::PolicyPackage,
            "ota_not_policy_package"
        );

        if let SafetyDecision::Unsafe(reason) =
            self.evaluate_safety_pre_check_async(&job.manifest).await
        {
            return self.park_waiting_safe_window(job, reason);
        }
        job.error = None;

        let artifact = self.staging_artifact_path(&job.job_id);
        if let Err(err) = download::verify_hash(
            &artifact,
            job.manifest.artifact_size_bytes,
            Some(&job.manifest.artifact_sha256),
        ) {
            return Ok(self.mark_job_failed(job, &err.to_string()));
        }
        let extract_dir = self.staging_dir().join(format!("{}.policy", job.job_id));
        if let Err(err) = archive::extract_policy_tar_gz(&artifact, &extract_dir) {
            let _ = fs::remove_dir_all(&extract_dir);
            return Ok(self.mark_job_failed(job, &err.to_string()));
        }

        job.phase = JobPhase::Installing;
        job.progress_sequence += 1;
        let _lock_guard = OtaLockGuard::acquire(
            self.ota_lock_path(),
            &OtaInProgressLock {
                job_id: job.job_id.clone(),
                component: job_lock_component(&job),
                phase: JobPhase::Installing.as_str().to_owned(),
                started_at_ms: now_ms(),
            },
        )?;
        self.persist_job(&job)?;

        let client = self.policy_client();
        let push_result = client.push_policy_dir(&extract_dir, &job.manifest).await;
        let _ = fs::remove_dir_all(&extract_dir);

        match push_result {
            Ok(_) => {
                self.record_policy_sequence(
                    job.manifest.policy_slot.as_deref(),
                    job.manifest.sequence,
                )?;
                if let Some(slot) = job.manifest.policy_slot.as_deref()
                    && let Ok(comp_key) = policy_bundle_component_key(slot)
                {
                    let _ = self.record_component_commit(&comp_key, &job.manifest.version, None);
                }
                job.phase = JobPhase::Succeeded;
                job.progress_sequence += 1;
                self.cleanup_staging(&job.job_id);
                self.persist_job(&job)?;
                Ok(job)
            }
            Err(push_err) => {
                let err_msg = push_err.to_string();
                if !push_err.is_pre_mutation_gate()
                    && let Some(slot) = job.manifest.policy_slot.clone()
                {
                    job.phase = JobPhase::RollbackPending;
                    job.error = Some(err_msg.clone());
                    job.progress_sequence += 1;
                    self.persist_job(&job)?;

                    job.phase = JobPhase::RollingBack;
                    job.progress_sequence += 1;
                    self.persist_job(&job)?;

                    match client.rollback_slot(&slot).await {
                        Ok(_) => {
                            job.phase = JobPhase::RolledBack;
                        }
                        Err(rb_err) => {
                            job.phase = JobPhase::RecoveryRequired;
                            job.error =
                                Some(format!("{err_msg}; policy_rollback_failed: {rb_err}"));
                        }
                    }
                    self.cleanup_staging(&job.job_id);
                    job.progress_sequence += 1;
                    self.persist_job(&job)?;
                    return Ok(job);
                }
                job.phase = JobPhase::Failed;
                job.error = Some(err_msg);
                job.progress_sequence += 1;
                self.cleanup_staging(&job.job_id);
                self.persist_job(&job)?;
                Ok(job)
            }
        }
    }

    /// Installs a `ReleaseBundle` sequentially in manifest order with per-item dependency checks,
    /// health verification, GC, and reverse-order rollback on failure.
    pub async fn install_bundle<C: HealthCheck + ?Sized + 'static>(
        &self,
        brainstem_checker: Option<Arc<C>>,
        poll_interval: Duration,
    ) -> Result<Job> {
        let mut job = self.required_job()?;
        ensure!(
            matches!(
                job.phase,
                JobPhase::Verifying | JobPhase::WaitingSafeWindow | JobPhase::Installing
            ),
            "ota_bundle_install_phase_invalid"
        );
        ensure!(
            job.manifest.artifact_type == ArtifactType::ReleaseBundle,
            "ota_not_release_bundle"
        );

        if let SafetyDecision::Unsafe(reason) =
            self.evaluate_safety_pre_check_async(&job.manifest).await
        {
            return self.park_waiting_safe_window(job, reason);
        }
        job.error = None;
        job.phase = JobPhase::Installing;
        job.progress_sequence += 1;
        let bundle_started_at_ms = now_ms();
        let lock_guard = OtaLockGuard::acquire(
            self.ota_lock_path(),
            &OtaInProgressLock {
                job_id: job.job_id.clone(),
                component: "bundle".into(),
                phase: JobPhase::Installing.as_str().to_owned(),
                started_at_ms: bundle_started_at_ms,
            },
        )?;
        self.persist_job(&job)?;

        let bundle_dir = self.staging_job_dir(&job.job_id);
        let timeout = Duration::from_millis(job.manifest.rollback_policy.health_timeout_ms);
        enum AppliedBundleItem {
            Component {
                layout: Box<ComponentLayout>,
                target_release: PathBuf,
                version: String,
                prev_target: Option<PathBuf>,
                prev_last_good: Option<PathBuf>,
            },
            Policy {
                component: String,
                slot: String,
                version: String,
            },
        }
        let mut applied: Vec<AppliedBundleItem> = Vec::new();
        let mut effective_versions = self.profile().component_versions;
        let mut failure_reason: Option<String> = None;

        for item in &job.manifest.bundle_items {
            if item.component == "ota" {
                failure_reason = Some("bundle_ota_self_upgrade_unsupported".into());
                break;
            }
            if let Err(err) = validate_requires(&item.requires, &effective_versions) {
                failure_reason = Some(err.to_string());
                break;
            }
            if let Err(err) = validate_release_dir_segment(&item.version) {
                failure_reason = Some(err.to_string());
                break;
            }
            let artifact = bundle_dir.join(format!("{}.artifact", item.component));
            if let Err(err) = download::verify_hash(
                &artifact,
                item.artifact_size_bytes,
                Some(&item.artifact_sha256),
            ) {
                failure_reason = Some(err.to_string());
                break;
            }

            if item.is_policy_package() {
                let Some(slot) = item
                    .policy_slot
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    failure_reason = Some("policy_slot_missing".into());
                    break;
                };
                if let Err(err) = validate_policy_slot(slot) {
                    failure_reason = Some(err.to_string());
                    break;
                }
                let extract_dir = bundle_dir.join(format!("{}.policy", item.component));
                let _ = fs::remove_dir_all(&extract_dir);
                if let Err(err) = archive::extract_policy_tar_gz(&artifact, &extract_dir) {
                    let _ = fs::remove_dir_all(&extract_dir);
                    failure_reason = Some(err.to_string());
                    break;
                }
                let client = self.policy_client();
                let push_result = client
                    .push_policy_dir_with_opts(
                        &extract_dir,
                        Some(slot.to_owned()),
                        item.effective_shadow_frames(),
                        item.effective_activate(),
                    )
                    .await;
                let _ = fs::remove_dir_all(&extract_dir);
                match push_result {
                    Ok(_) => {
                        applied.push(AppliedBundleItem::Policy {
                            component: item.component.clone(),
                            slot: slot.to_owned(),
                            version: item.version.clone(),
                        });
                        effective_versions.insert(item.component.clone(), item.version.clone());
                    }
                    Err(push_err) => {
                        if !push_err.is_pre_mutation_gate() {
                            applied.push(AppliedBundleItem::Policy {
                                component: item.component.clone(),
                                slot: slot.to_owned(),
                                version: item.version.clone(),
                            });
                        }
                        failure_reason = Some(format!(
                            "bundle_item_policy_failed({}): {push_err}",
                            item.component
                        ));
                        break;
                    }
                }
                continue;
            }

            let layout = match self.component_layout(&item.component, item.systemd_unit.as_deref())
            {
                Ok(l) => l,
                Err(err) => {
                    failure_reason = Some(err.to_string());
                    break;
                }
            };
            let target_release = layout.releases_dir.join(&item.version);
            if let Err(err) = fs::create_dir_all(&layout.releases_dir).and_then(|_| {
                archive::extract_component_tar_gz(&artifact, &target_release, &item.component)
                    .map_err(std::io::Error::other)
            }) {
                failure_reason = Some(err.to_string());
                break;
            }
            if item.component == "brainstem"
                && let Err(err) = ensure_brainstem_release_manifest(
                    &target_release,
                    &item.version,
                    &job.release_id,
                )
            {
                failure_reason = Some(err.to_string());
                break;
            }

            let prev_target = read_link_target(&layout.current_link);
            let prev_last_good = read_link_target(&layout.last_good_link);
            let item_boot_id_before = if item.component == "brainstem" {
                self.snapshot_brainstem_boot_id_async().await
            } else {
                None
            };
            if let Err(err) = atomic_swap_link(&layout.current_link, &target_release) {
                failure_reason = Some(err.to_string());
                break;
            }
            applied.push(AppliedBundleItem::Component {
                layout: Box::new(layout.clone()),
                target_release: target_release.clone(),
                version: item.version.clone(),
                prev_target,
                prev_last_good,
            });

            let _ = lock_guard.update(&OtaInProgressLock {
                job_id: job.job_id.clone(),
                component: item.component.clone(),
                phase: JobPhase::Installing.as_str().to_owned(),
                started_at_ms: bundle_started_at_ms,
            });
            if let Err(err) = self.restarter.restart(&layout.systemd_unit) {
                failure_reason = Some(err.to_string());
                break;
            }

            let _ = lock_guard.update(&OtaInProgressLock {
                job_id: job.job_id.clone(),
                component: item.component.clone(),
                phase: JobPhase::HealthChecking.as_str().to_owned(),
                started_at_ms: bundle_started_at_ms,
            });
            let health_ok = if item.component == "brainstem" {
                if let Some(ref checker) = brainstem_checker {
                    let boot_before = item_boot_id_before.clone();
                    poll_health_until(checker.clone(), timeout, poll_interval, |rep| {
                        let boot_ok = boot_before
                            .as_deref()
                            .is_none_or(|b| rep.boot_id.is_empty() || rep.boot_id != b);
                        boot_ok
                            && self.report_basic_ok(rep)
                            && (rep.version.is_empty()
                                || normalize_version(&rep.version)
                                    == normalize_version(&item.version))
                    })
                    .await
                } else {
                    Ok(())
                }
            } else if let Some(ref url) = item.health_url {
                let comp_checker = Arc::new(ComponentHttpHealthCheck::for_component(
                    url.clone(),
                    &item.component,
                    Some(&item.version),
                ));
                poll_health_until(comp_checker, timeout, poll_interval, |rep| {
                    rep.ok
                        && (rep.version.is_empty()
                            || normalize_version(&rep.version) == normalize_version(&item.version))
                })
                .await
            } else {
                Ok(())
            };

            if let Err(err) = health_ok {
                failure_reason = Some(format!(
                    "bundle_item_health_failed({}): {err}",
                    item.component
                ));
                break;
            }

            effective_versions.insert(item.component.clone(), item.version.clone());
        }

        if let Some(err) = failure_reason {
            if applied.is_empty() {
                self.cleanup_staging(&job.job_id);
                job.phase = JobPhase::Failed;
                job.error = Some(err);
                job.progress_sequence += 1;
                self.persist_job(&job)?;
                return Ok(job);
            }
            job.phase = JobPhase::RollingBack;
            job.error = Some(err);
            job.progress_sequence += 1;
            self.persist_job(&job)?;

            let mut rollback_failed = false;
            let mut restarted_brainstem = false;
            let policy_client = self.policy_client();
            for item in applied.into_iter().rev() {
                match item {
                    AppliedBundleItem::Component {
                        layout,
                        prev_target,
                        prev_last_good,
                        ..
                    } => {
                        let _ = lock_guard.update(&OtaInProgressLock {
                            job_id: job.job_id.clone(),
                            component: layout.component.clone(),
                            phase: JobPhase::RollingBack.as_str().to_owned(),
                            started_at_ms: bundle_started_at_ms,
                        });
                        if let Some(prev) = prev_target {
                            if atomic_swap_link(&layout.current_link, &prev).is_err() {
                                rollback_failed = true;
                            }
                            if self.restarter.restart(&layout.systemd_unit).is_err() {
                                rollback_failed = true;
                            } else if layout.component == "brainstem" {
                                restarted_brainstem = true;
                            }
                        } else if remove_link_if_exists(&layout.current_link).is_err() {
                            rollback_failed = true;
                        }
                        if let Some(prev_lg) = prev_last_good
                            && atomic_swap_link(&layout.last_good_link, &prev_lg).is_err()
                        {
                            rollback_failed = true;
                        }
                    }
                    AppliedBundleItem::Policy { slot, .. } => {
                        let max_attempts = if restarted_brainstem { 10 } else { 1 };
                        let mut rb_ok = false;
                        for attempt in 0..max_attempts {
                            if attempt > 0 {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            }
                            if policy_client.rollback_slot(&slot).await.is_ok() {
                                rb_ok = true;
                                break;
                            }
                        }
                        if !rb_ok {
                            rollback_failed = true;
                        }
                    }
                }
            }
            self.cleanup_staging(&job.job_id);
            job.phase = if rollback_failed {
                JobPhase::RecoveryRequired
            } else {
                JobPhase::RolledBack
            };
            job.progress_sequence += 1;
            self.persist_job(&job)?;
            return Ok(job);
        }

        // All bundle items passed health verification — commit last-known-good, versions, and GC.
        for item in &applied {
            match item {
                AppliedBundleItem::Component {
                    layout,
                    target_release,
                    version,
                    ..
                } => {
                    if let Some(prior_good) = resolve_link_target(&layout.last_good_link)
                        && prior_good.exists()
                        && &prior_good != target_release
                    {
                        let _ = atomic_swap_link(&layout.previous_good_link, &prior_good);
                    }
                    atomic_swap_link(&layout.last_good_link, target_release)?;
                    self.record_component_commit(&layout.component, version, None)?;
                    let _ = gc_old_releases(
                        &layout.releases_dir,
                        &layout.current_link,
                        &layout.last_good_link,
                        self.config.keep_history,
                    );
                }
                AppliedBundleItem::Policy {
                    component,
                    slot,
                    version,
                } => {
                    self.record_policy_sequence(Some(slot), job.manifest.sequence)?;
                    self.record_component_commit(component, version, None)?;
                }
            }
        }

        self.record_bundle_sequence(job.manifest.sequence)?;
        atomic_write(
            &self.config.root.join("bundle-version"),
            format!("{}\n", job.version).as_bytes(),
        )?;
        self.cleanup_staging(&job.job_id);
        job.phase = JobPhase::Succeeded;
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(job)
    }

    pub fn check_health<C: HealthCheck + ?Sized>(&self, checker: &C) -> Result<Job> {
        let mut job = self.required_job()?;
        ensure!(
            matches!(job.phase, JobPhase::Rebooting | JobPhase::HealthChecking),
            "ota_health_phase_invalid"
        );
        job.phase = JobPhase::HealthChecking;
        let report = checker.check();
        match report {
            Ok(health) => match self.finish_health(job.clone(), health, true) {
                Ok(succeeded) => Ok(succeeded),
                Err(error) => {
                    job.phase = JobPhase::RollbackPending;
                    job.error = Some(error.to_string());
                    job.progress_sequence += 1;
                    self.persist_job(&job)?;
                    Ok(job)
                }
            },
            Err(error) => {
                job.phase = JobPhase::RollbackPending;
                job.error = Some(error.to_string());
                job.progress_sequence += 1;
                self.persist_job(&job)?;
                Ok(job)
            }
        }
    }

    /// Transitions `job_id` into `JobPhase::HealthChecking` before lock-free polling starts.
    pub fn begin_health_check(&self, job_id: &str) -> Result<Option<Job>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(job.phase, JobPhase::Rebooting | JobPhase::HealthChecking)
        {
            return Ok(None);
        }
        job.phase = JobPhase::HealthChecking;
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(Some(job))
    }

    /// Evaluates a single polled health report for `job_id`, committing `Succeeded` + `last-known-good`
    /// only when healthy and leaving non-terminal phase intact otherwise.
    pub fn try_commit_health_report(
        &self,
        job_id: &str,
        report: HealthReport,
    ) -> Result<Option<std::result::Result<Job, String>>> {
        let Some(job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(job.phase, JobPhase::Rebooting | JobPhase::HealthChecking)
        {
            return Ok(None);
        }
        match self.finish_health(job, report, true) {
            Ok(succeeded) => Ok(Some(Ok(succeeded))),
            Err(error) => Ok(Some(Err(error.to_string()))),
        }
    }

    /// Transitions `job_id` into `JobPhase::RollbackPending` after post-upgrade health timeout.
    pub fn mark_rollback_pending(&self, job_id: &str, reason: &str) -> Result<Option<Job>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id || job.phase.is_terminal() {
            return Ok(None);
        }
        job.phase = JobPhase::RollbackPending;
        job.error = Some(reason.to_owned());
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(Some(job))
    }

    /// Polls `checker` until `rollback_policy.health_timeout_ms` expires, then either commits
    /// `Succeeded` or automatically performs rollback to `last-known-good`.
    pub async fn wait_and_verify_health<C: HealthCheck + ?Sized + 'static>(
        &self,
        checker: Arc<C>,
        poll_interval: Duration,
    ) -> Result<Job> {
        self.wait_and_verify_health_with_rollback(checker.clone(), checker, poll_interval)
            .await
    }

    /// Polls `checker` until `rollback_policy.health_timeout_ms` expires, then either commits
    /// `Succeeded` or automatically performs rollback verified with `rollback_checker`.
    pub async fn wait_and_verify_health_with_rollback<
        C: HealthCheck + ?Sized + 'static,
        R: HealthCheck + ?Sized + 'static,
    >(
        &self,
        checker: Arc<C>,
        rollback_checker: Arc<R>,
        poll_interval: Duration,
    ) -> Result<Job> {
        let current = self.required_job()?;
        let job = self
            .begin_health_check(&current.job_id)?
            .context("ota_health_phase_invalid")?;

        let timeout = Duration::from_millis(job.manifest.rollback_policy.health_timeout_ms);
        let deadline = Instant::now() + timeout;

        let last_error = loop {
            let checker_clone = checker.clone();
            let check_res = tokio::task::spawn_blocking(move || checker_clone.check())
                .await
                .map_err(|e| anyhow::anyhow!("health_check_join: {e}"))
                .and_then(|r| r);
            let err = match check_res {
                Ok(report) => match self.finish_health(job.clone(), report, true) {
                    Ok(succeeded) => return Ok(succeeded),
                    Err(error) => error.to_string(),
                },
                Err(error) => error.to_string(),
            };
            if Instant::now() >= deadline {
                break err;
            }
            tokio::time::sleep(poll_interval).await;
        };

        self.mark_rollback_pending(&job.job_id, &last_error)?
            .context("ota_job_missing")?;
        self.rollback_with_poll(rollback_checker, poll_interval)
            .await
    }

    /// Transitions `job_id` to `RollingBack` and restores `last-known-good` target.
    /// Returns `Ok(Some((job, Some(unit))))` when ready for service restart outside lock,
    /// or `Ok(Some((recovery_job, None)))` if target restoration failed.
    pub fn begin_rollback_restore(&self, job_id: &str) -> Result<Option<(Job, Option<String>)>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(job.phase, JobPhase::RollbackPending | JobPhase::RollingBack)
        {
            return Ok(None);
        }
        job.phase = JobPhase::RollingBack;
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        if let Err(error) = self.restore_previous_target(&job) {
            job.phase = JobPhase::RecoveryRequired;
            job.error = Some(error.to_string());
            job.progress_sequence += 1;
            self.persist_job(&job)?;
            return Ok(Some((job, None)));
        }
        let unit = self.target_unit_for_job(&job)?;
        Ok(Some((job, Some(unit))))
    }

    pub fn mark_recovery_required(&self, job_id: &str, reason: &str) -> Result<Option<Job>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id {
            return Ok(None);
        }
        job.phase = JobPhase::RecoveryRequired;
        job.error = Some(reason.to_owned());
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(Some(job))
    }

    pub fn is_rollback_health_ready(&self, job: &Job, health: &HealthReport) -> bool {
        self.rollback_health_ok(job, health)
    }

    pub fn finish_rollback_health(
        &self,
        job_id: &str,
        result: Result<HealthReport>,
    ) -> Result<Option<Job>> {
        let Some(job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(job.phase, JobPhase::RollbackPending | JobPhase::RollingBack)
        {
            return Ok(None);
        }
        Ok(Some(self.evaluate_rollback_health(job, result)?))
    }

    pub fn rollback<C: HealthCheck + ?Sized>(&self, checker: &C) -> Result<Job> {
        let current = self.required_job()?;
        let (job, unit_opt) = self
            .begin_rollback_restore(&current.job_id)?
            .context("ota_rollback_phase_invalid")?;
        let Some(unit) = unit_opt else {
            return Ok(job);
        };
        if let Err(error) = self.restarter.restart(&unit) {
            return Ok(self
                .mark_recovery_required(&job.job_id, &error.to_string())?
                .unwrap_or(job));
        }
        self.evaluate_rollback_health(job, checker.check())
    }

    pub async fn rollback_with_poll<C: HealthCheck + ?Sized + 'static>(
        &self,
        checker: Arc<C>,
        poll_interval: Duration,
    ) -> Result<Job> {
        let current = self.required_job()?;
        let (job, unit_opt) = self
            .begin_rollback_restore(&current.job_id)?
            .context("ota_rollback_phase_invalid")?;
        let Some(unit) = unit_opt else {
            return Ok(job);
        };
        if let Err(error) = self.restarter.restart(&unit) {
            return Ok(self
                .mark_recovery_required(&job.job_id, &error.to_string())?
                .unwrap_or(job));
        }
        let timeout = Duration::from_millis(job.manifest.rollback_policy.health_timeout_ms)
            .max(Duration::from_millis(1000));
        let deadline = Instant::now() + timeout;
        let last_check = loop {
            let checker_clone = checker.clone();
            let check_res = tokio::task::spawn_blocking(move || checker_clone.check())
                .await
                .map_err(|e| anyhow::anyhow!("health_check_join: {e}"))
                .and_then(|r| r);
            if let Ok(ref health) = check_res
                && self.rollback_health_ok(&job, health)
            {
                break check_res;
            }
            if Instant::now() >= deadline {
                break check_res;
            }
            tokio::time::sleep(poll_interval).await;
        };
        self.evaluate_rollback_health(job, last_check)
    }

    /// Reconciles an interrupted `JobPhase::Installing` job on startup/poll before resuming
    /// health checking or rollback.
    pub fn recover_interrupted_installing(&self, job_id: &str) -> Result<Option<Job>> {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id || job.phase != JobPhase::Installing {
            return Ok(None);
        }
        match job.manifest.artifact_type {
            ArtifactType::PolicyPackage => {
                let artifact = self.staging_artifact_path(&job.job_id);
                if artifact.is_file() {
                    Ok(Some(job))
                } else {
                    job.phase = JobPhase::Failed;
                    job.error = Some("interrupted_policy_install_missing_artifact".into());
                    job.progress_sequence += 1;
                    self.persist_job(&job)?;
                    Ok(Some(job))
                }
            }
            ArtifactType::ReleaseBundle => {
                job.phase = JobPhase::Failed;
                job.error = Some("interrupted_during_bundle_install".into());
                job.progress_sequence += 1;
                self.persist_job(&job)?;
                Ok(Some(job))
            }
            ArtifactType::BrainstemRelease | ArtifactType::ComponentRelease => {
                let comp = job.manifest.effective_component().unwrap_or("brainstem");
                let layout = self
                    .component_layout(comp, job.manifest.systemd_unit.as_deref())
                    .ok();
                let already_switched = layout
                    .as_ref()
                    .and_then(|l| read_link_target(&l.current_link))
                    .map(|p| p.to_string_lossy().into_owned())
                    == job.installed_release_path
                    && job.installed_release_path.is_some();
                if already_switched {
                    job.phase = JobPhase::HealthChecking;
                } else {
                    job.phase = JobPhase::RollbackPending;
                    job.error = Some("interrupted_during_install".into());
                }
                job.progress_sequence += 1;
                self.persist_job(&job)?;
                Ok(Some(job))
            }
        }
    }

    /// Commits a non-brainstem component release that declares no `health_url` after service
    /// restart completes.
    pub fn complete_component_without_health_url(&self, job_id: &str) -> Result<Option<Job>> {
        let Some(job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(job.phase, JobPhase::Rebooting | JobPhase::HealthChecking)
        {
            return Ok(None);
        }
        let synthetic = synthetic_component_health(job.version.clone(), job.release_id.clone());
        Ok(Some(self.finish_health(job, synthetic, true)?))
    }

    /// Commits rollback of a non-brainstem component without `health_url` after `restore` and
    /// `restart` complete.
    pub fn complete_rollback_without_health_url(&self, job_id: &str) -> Result<Option<Job>> {
        let Some(job) = self.job()? else {
            return Ok(None);
        };
        if job.job_id != job_id
            || !matches!(job.phase, JobPhase::RollbackPending | JobPhase::RollingBack)
        {
            return Ok(None);
        }
        let synthetic =
            synthetic_component_health(job.last_known_good_version.clone(), String::new());
        Ok(Some(self.evaluate_rollback_health(job, Ok(synthetic))?))
    }

    /// Runs an active or interrupted persisted job all the way to a terminal phase
    /// (or pauses cleanly in `WaitingSafeWindow` when the robot is not safe to mutate/restart).
    pub async fn execute_active_job<C, F>(
        &self,
        checker: Option<Arc<C>>,
        health_poll_interval: Duration,
        mut on_progress: F,
    ) -> Result<Option<Job>>
    where
        C: HealthCheck + ?Sized + 'static,
        F: FnMut(&Job),
    {
        let Some(mut job) = self.job()? else {
            return Ok(None);
        };
        if job.phase.is_terminal() {
            return Ok(Some(job));
        }

        if matches!(job.phase, JobPhase::Scheduled | JobPhase::Downloading) {
            job.phase = JobPhase::Downloading;
            on_progress(&job);
            match self.download().await {
                Ok(next) => {
                    job = next;
                    on_progress(&job);
                }
                Err(error) => {
                    job.phase = JobPhase::Failed;
                    job.error = Some(error.to_string());
                    job.progress_sequence += 1;
                    self.persist_job(&job)?;
                    on_progress(&job);
                    return Ok(Some(job));
                }
            }
        }

        if matches!(job.phase, JobPhase::Verifying | JobPhase::WaitingSafeWindow) {
            match job.manifest.artifact_type {
                ArtifactType::PolicyPackage => {
                    job = self.install_policy().await?;
                    on_progress(&job);
                    return Ok(Some(job));
                }
                ArtifactType::ReleaseBundle => {
                    job = self.install_bundle(checker, health_poll_interval).await?;
                    on_progress(&job);
                    return Ok(Some(job));
                }
                ArtifactType::BrainstemRelease | ArtifactType::ComponentRelease => {
                    match self.install_async().await {
                        Ok(next) => {
                            job = next;
                            on_progress(&job);
                            if job.phase == JobPhase::WaitingSafeWindow {
                                return Ok(Some(job));
                            }
                            // Self-upgrade hands off commit/rollback to the restarted `doso-ota` process.
                            if job.manifest.artifact_type == ArtifactType::ComponentRelease
                                && job.manifest.component.as_deref() == Some("ota")
                            {
                                return Ok(Some(job));
                            }
                        }
                        Err(error) => {
                            let mut latest = self.job()?.unwrap_or_else(|| {
                                job.phase = JobPhase::Failed;
                                job.error = Some(error.to_string());
                                job
                            });
                            if !latest.phase.is_terminal()
                                && !matches!(
                                    latest.phase,
                                    JobPhase::Rebooting | JobPhase::WaitingSafeWindow
                                )
                            {
                                latest = self.mark_job_failed(latest, &error.to_string());
                            }
                            on_progress(&latest);
                            return Ok(Some(latest));
                        }
                    }
                }
            }
        }

        if matches!(job.phase, JobPhase::Installing) {
            job = self
                .recover_interrupted_installing(&job.job_id)?
                .context("ota_job_missing")?;
            if job.phase == JobPhase::Installing
                && job.manifest.artifact_type == ArtifactType::PolicyPackage
            {
                job = self.install_policy().await?;
                on_progress(&job);
                return Ok(Some(job));
            }
            if job.phase.is_terminal() {
                on_progress(&job);
                return Ok(Some(job));
            }
        }

        if matches!(job.phase, JobPhase::Rebooting | JobPhase::HealthChecking) {
            if job.manifest.artifact_type == ArtifactType::ComponentRelease {
                let comp = job.manifest.component.as_deref().unwrap_or("");
                if comp != "brainstem" {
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
                        job.phase = JobPhase::HealthChecking;
                        on_progress(&job);
                        job = self
                            .wait_and_verify_health_with_rollback(
                                comp_checker,
                                rollback_checker,
                                health_poll_interval,
                            )
                            .await?;
                        on_progress(&job);
                        return Ok(Some(job));
                    } else {
                        // Non-brainstem component with no HTTP health URL: commit after systemd restart.
                        job = self
                            .complete_component_without_health_url(&job.job_id)?
                            .context("ota_job_missing")?;
                        on_progress(&job);
                        return Ok(Some(job));
                    }
                }
            }
            let Some(checker) = checker else {
                anyhow::bail!("health_check_not_configured");
            };
            job.phase = JobPhase::HealthChecking;
            on_progress(&job);
            job = self
                .wait_and_verify_health(checker, health_poll_interval)
                .await?;
            on_progress(&job);
            return Ok(Some(job));
        }

        if matches!(job.phase, JobPhase::RollbackPending | JobPhase::RollingBack) {
            if job.manifest.artifact_type == ArtifactType::ComponentRelease
                && job.manifest.component.as_deref() != Some("brainstem")
            {
                let comp = job.manifest.component.as_deref().unwrap_or("");
                if let Some(ref url) = job.manifest.health_url {
                    let rollback_ver = (job.last_known_good_version != "0.0.0")
                        .then_some(job.last_known_good_version.as_str());
                    let comp_checker = Arc::new(ComponentHttpHealthCheck::for_component(
                        url.clone(),
                        comp,
                        rollback_ver,
                    ));
                    on_progress(&job);
                    job = self
                        .rollback_with_poll(comp_checker, health_poll_interval)
                        .await?;
                    on_progress(&job);
                    return Ok(Some(job));
                }
                // Non-brainstem component with no HTTP health URL: restore link & restart without
                // invoking brainstem's health checker.
                on_progress(&job);
                let synthetic_ok = SyntheticRollbackHealth {
                    version: job.last_known_good_version.clone(),
                };
                job = self.rollback(&synthetic_ok)?;
                on_progress(&job);
                return Ok(Some(job));
            }
            let Some(checker) = checker else {
                anyhow::bail!("health_check_not_configured");
            };
            on_progress(&job);
            job = self
                .rollback_with_poll(checker, health_poll_interval)
                .await?;
            on_progress(&job);
            return Ok(Some(job));
        }

        Ok(Some(job))
    }

    fn staging_artifact_path(&self, job_id: &str) -> PathBuf {
        self.staging_dir().join(format!("{job_id}.artifact"))
    }

    fn staging_job_dir(&self, job_id: &str) -> PathBuf {
        self.staging_dir().join(job_id)
    }

    fn cleanup_staging(&self, job_id: &str) {
        let artifact = self.staging_artifact_path(job_id);
        let _ = fs::remove_file(&artifact);
        let _ = fs::remove_file(artifact.with_extension("part"));
        let _ = fs::remove_file(self.staging_dir().join(format!("{job_id}.upload.part")));
        let _ = fs::remove_file(artifact.with_extension("journal"));
        let _ = fs::remove_dir_all(self.staging_dir().join(format!("{job_id}.policy")));
        let _ = fs::remove_dir_all(self.staging_job_dir(job_id));
    }

    fn mark_job_failed(&self, mut job: Job, reason: &str) -> Job {
        self.cleanup_staging(&job.job_id);
        job.phase = JobPhase::Failed;
        job.error = Some(crate::download::sanitize_url_secrets(reason));
        job.progress_sequence += 1;
        let _ = self.persist_job(&job);
        job
    }

    fn fail_job_pre_switch(&self, job: Job, error: anyhow::Error) -> anyhow::Error {
        let _ = self.mark_job_failed(job, &error.to_string());
        error
    }

    fn policy_sequence_path(&self, slot: Option<&str>) -> Option<PathBuf> {
        let raw = slot.unwrap_or("default").trim();
        let valid = !raw.is_empty()
            && !raw.contains("..")
            && raw
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        valid.then(|| {
            self.config
                .root
                .join("policies")
                .join(raw)
                .join("last-sequence")
        })
    }

    fn record_policy_sequence(&self, slot: Option<&str>, sequence: u64) -> Result<()> {
        if let Some(path) = self.policy_sequence_path(slot) {
            atomic_write(&path, format!("{sequence}\n").as_bytes())?;
        }
        Ok(())
    }

    fn record_bundle_sequence(&self, sequence: u64) -> Result<()> {
        atomic_write(
            &self.config.root.join("bundle-last-sequence"),
            format!("{sequence}\n").as_bytes(),
        )
    }

    fn last_sequence_for(&self, manifest: &Manifest) -> Result<u64> {
        match manifest.artifact_type {
            ArtifactType::BrainstemRelease => {
                let path = self
                    .config
                    .root
                    .join("components")
                    .join("brainstem")
                    .join("last-sequence");
                if let Some(seq) = read_trimmed(&path).and_then(|v| v.parse::<u64>().ok()) {
                    return Ok(seq);
                }
                Ok(self
                    .job()?
                    .filter(|job| {
                        matches!(job.phase, JobPhase::Succeeded)
                            && job.manifest.effective_component() == Some("brainstem")
                    })
                    .map(|job| job.manifest.sequence)
                    .unwrap_or(0))
            }
            ArtifactType::ComponentRelease => {
                let Some(comp) = manifest
                    .component
                    .as_deref()
                    .filter(|c| validate_component_name(c).is_ok())
                else {
                    return Ok(0);
                };
                let path = self
                    .config
                    .root
                    .join("components")
                    .join(comp)
                    .join("last-sequence");
                if let Some(seq) = read_trimmed(&path).and_then(|v| v.parse::<u64>().ok()) {
                    return Ok(seq);
                }
                Ok(self
                    .job()?
                    .filter(|job| {
                        matches!(job.phase, JobPhase::Succeeded)
                            && job.manifest.effective_component() == Some(comp)
                    })
                    .map(|job| job.manifest.sequence)
                    .unwrap_or(0))
            }
            ArtifactType::PolicyPackage => {
                if let Some(path) = self.policy_sequence_path(manifest.policy_slot.as_deref())
                    && let Some(seq) = read_trimmed(&path).and_then(|v| v.parse::<u64>().ok())
                {
                    return Ok(seq);
                }
                Ok(self
                    .job()?
                    .filter(|job| {
                        matches!(job.phase, JobPhase::Succeeded)
                            && job.manifest.artifact_type == ArtifactType::PolicyPackage
                            && job.manifest.policy_slot == manifest.policy_slot
                    })
                    .map(|job| job.manifest.sequence)
                    .unwrap_or(0))
            }
            ArtifactType::ReleaseBundle => {
                let path = self.config.root.join("bundle-last-sequence");
                if let Some(seq) = read_trimmed(&path).and_then(|v| v.parse::<u64>().ok()) {
                    return Ok(seq);
                }
                Ok(self
                    .job()?
                    .filter(|job| {
                        matches!(job.phase, JobPhase::Succeeded)
                            && job.manifest.artifact_type == ArtifactType::ReleaseBundle
                    })
                    .map(|job| job.manifest.sequence)
                    .unwrap_or(0))
            }
        }
    }

    fn target_unit_for_job(&self, job: &Job) -> Result<String> {
        match job.manifest.artifact_type {
            ArtifactType::ComponentRelease => {
                let comp = job.manifest.component.as_deref().unwrap_or("brainstem");
                Ok(self
                    .component_layout(comp, job.manifest.systemd_unit.as_deref())?
                    .systemd_unit)
            }
            _ => Ok(job
                .manifest
                .systemd_unit
                .clone()
                .unwrap_or_else(|| self.config.brainstem_unit.clone())),
        }
    }

    fn restore_previous_target(&self, job: &Job) -> Result<()> {
        if job.manifest.artifact_type == ArtifactType::ComponentRelease {
            let comp = job.manifest.component.as_deref().unwrap_or("brainstem");
            let layout = self.component_layout(comp, job.manifest.systemd_unit.as_deref())?;
            let previous = job
                .previous_release_path
                .as_deref()
                .map(PathBuf::from)
                .or_else(|| read_link_target(&layout.last_good_link))
                .context("last_known_good_release_missing")?;
            atomic_swap_link(&layout.current_link, &previous)?;
            return Ok(());
        }
        if self.is_release_link_mode() {
            let layout =
                self.component_layout("brainstem", job.manifest.systemd_unit.as_deref())?;
            let previous = job
                .previous_release_path
                .as_deref()
                .map(PathBuf::from)
                .or_else(|| read_link_target(&layout.last_good_link))
                .context("last_known_good_release_missing")?;
            atomic_swap_link(&layout.current_link, &previous)?;
            Ok(())
        } else {
            write_slot(
                &self.config.root.join("current-slot"),
                job.last_known_good_slot,
            )
        }
    }

    fn report_basic_ok(&self, health: &HealthReport) -> bool {
        let can_ok = !self.config.require_can_read_only || health.can_read_only;
        health.ok
            && health.brainstem_ready
            && health.strategy_ready
            && can_ok
            && !health.motor_output_enabled.unwrap_or(false)
    }

    fn rollback_health_ok(&self, job: &Job, health: &HealthReport) -> bool {
        if !self.report_basic_ok(health) {
            return false;
        }
        let is_link_backed = job.manifest.artifact_type == ArtifactType::ComponentRelease
            || self.is_release_link_mode();
        if is_link_backed {
            if !health.version.is_empty() && job.last_known_good_version != "0.0.0" {
                normalize_version(&health.version)
                    == normalize_version(&job.last_known_good_version)
            } else {
                true
            }
        } else {
            normalize_version(&health.version) == normalize_version(&job.last_known_good_version)
                && !health.release_id.is_empty()
        }
    }

    fn evaluate_rollback_health(&self, mut job: Job, check: Result<HealthReport>) -> Result<Job> {
        match check {
            Ok(health) if self.rollback_health_ok(&job, &health) => {
                job.phase = JobPhase::RolledBack;
                job.active_slot = job.last_known_good_slot;
                if !health.boot_id.is_empty() {
                    job.boot_id_after = Some(health.boot_id);
                }
            }
            Ok(_) => {
                job.phase = JobPhase::RecoveryRequired;
                job.error = Some("rollback_health_mismatch".into());
            }
            Err(error) => {
                job.phase = JobPhase::RecoveryRequired;
                job.error = Some(format!("rollback_health_failed: {error}"));
            }
        }
        self.cleanup_staging(&job.job_id);
        job.progress_sequence += 1;
        self.persist_job(&job)?;
        Ok(job)
    }

    fn record_component_commit(
        &self,
        component: &str,
        version: &str,
        sequence: Option<u64>,
    ) -> Result<()> {
        let comp_state_dir = self.config.root.join("components").join(component);
        atomic_write(
            &comp_state_dir.join("current-version"),
            format!("{version}\n").as_bytes(),
        )?;
        if let Some(seq) = sequence {
            atomic_write(
                &comp_state_dir.join("last-sequence"),
                format!("{seq}\n").as_bytes(),
            )?;
        }
        if component == "brainstem" {
            atomic_write(
                &self.config.root.join("current-version"),
                format!("{version}\n").as_bytes(),
            )?;
        }
        let mut profile = self.profile.lock().unwrap_or_else(|p| p.into_inner());
        profile
            .component_versions
            .insert(component.to_owned(), version.to_owned());
        if component == "brainstem" {
            profile.current_version = version.to_owned();
            profile.brainstem_version = version.to_owned();
        }
        Ok(())
    }

    fn finish_health(&self, mut job: Job, report: HealthReport, healthy: bool) -> Result<Job> {
        ensure!(healthy && self.report_basic_ok(&report), "health_not_ready");
        let is_brainstem = job.manifest.effective_component() == Some("brainstem");
        if is_brainstem
            && let Some(before) = job.boot_id_before.as_deref()
            && !report.boot_id.is_empty()
        {
            ensure!(before != report.boot_id.as_str(), "boot_id_unchanged");
        }
        let is_link_backed = job.manifest.artifact_type == ArtifactType::ComponentRelease
            || self.is_release_link_mode();
        if !is_link_backed || !report.version.is_empty() {
            ensure!(
                normalize_version(&report.version) == normalize_version(&job.manifest.version),
                "health_version_mismatch"
            );
        }
        if !is_link_backed || !report.release_id.is_empty() {
            ensure!(
                report.release_id == job.manifest.release_id,
                "health_release_mismatch"
            );
        }
        job.phase = JobPhase::Succeeded;
        if !report.boot_id.is_empty() {
            job.boot_id_after = Some(report.boot_id);
        }
        job.progress_sequence += 1;

        if job.manifest.artifact_type == ArtifactType::ComponentRelease {
            let comp = job.manifest.component.as_deref().unwrap_or("brainstem");
            let layout = self.component_layout(comp, job.manifest.systemd_unit.as_deref())?;
            if let Some(installed) = &job.installed_release_path {
                let installed_path = Path::new(installed);
                if let Some(prior_good) = resolve_link_target(&layout.last_good_link)
                    && prior_good.exists()
                    && prior_good != installed_path
                {
                    let _ = atomic_swap_link(&layout.previous_good_link, &prior_good);
                }
                atomic_swap_link(&layout.last_good_link, installed_path)?;
            }
            self.record_component_commit(comp, &job.version, Some(job.manifest.sequence))?;
            let _ = gc_old_releases(
                &layout.releases_dir,
                &layout.current_link,
                &layout.last_good_link,
                self.config.keep_history,
            );
        } else if self.is_release_link_mode() {
            let layout =
                self.component_layout("brainstem", job.manifest.systemd_unit.as_deref())?;
            if let Some(installed) = &job.installed_release_path {
                let installed_path = Path::new(installed);
                if let Some(prior_good) = resolve_link_target(&layout.last_good_link)
                    && prior_good.exists()
                    && prior_good != installed_path
                {
                    let _ = atomic_swap_link(&layout.previous_good_link, &prior_good);
                }
                atomic_swap_link(&layout.last_good_link, installed_path)?;
            }
            self.record_component_commit("brainstem", &job.version, Some(job.manifest.sequence))?;
            let _ = gc_old_releases(
                &layout.releases_dir,
                &layout.current_link,
                &layout.last_good_link,
                self.config.keep_history,
            );
        } else {
            write_slot(
                &self.config.root.join("last-known-good-slot"),
                job.active_slot,
            )?;
            self.record_component_commit("brainstem", &job.version, Some(job.manifest.sequence))?;
            let mut profile = self.profile.lock().unwrap_or_else(|p| p.into_inner());
            profile.active_slot = job.active_slot;
        }

        self.cleanup_staging(&job.job_id);
        self.persist_job(&job)?;
        Ok(job)
    }

    fn required_job(&self) -> Result<Job> {
        self.job()?.context("ota_job_missing")
    }
}

fn synthetic_component_health(version: String, release_id: String) -> HealthReport {
    HealthReport {
        boot_id: String::new(),
        version,
        release_id,
        brainstem_ready: true,
        strategy_ready: true,
        can_read_only: true,
        ok: true,
        motor_output_enabled: Some(false),
        cms_state: None,
        online_mask: None,
        imu_fresh: None,
        vbus_min_v: None,
        battery_percent: None,
        low_voltage_lockout: None,
        battery_alert: None,
    }
}

struct SyntheticRollbackHealth {
    version: String,
}

impl HealthCheck for SyntheticRollbackHealth {
    fn check(&self) -> Result<HealthReport> {
        Ok(synthetic_component_health(
            self.version.clone(),
            String::new(),
        ))
    }
}

/// Single authoritative physical-motion & battery safety evaluator shared across
/// pre-switch safety gates, `/v1/ota/status` live summaries, and the LAN safe-window waiter.
pub fn evaluate_safety_status(
    status: &crate::health::SafetyStatus,
    profile_battery: u8,
    min_battery_percent: u8,
    min_vbus_v: f32,
) -> SafetyDecision {
    if status.motor_output_enabled {
        return SafetyDecision::Unsafe("motor_output_enabled".into());
    }
    if let Some(state) = status.cms_state.as_deref() {
        let trimmed = state.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("grounded") {
            return SafetyDecision::Unsafe(format!("cms_state_not_grounded: {trimmed}"));
        }
    }
    if status.low_voltage_lockout == Some(true) {
        return SafetyDecision::Unsafe("low_voltage_lockout".into());
    }
    if status
        .battery_alert
        .as_deref()
        .is_some_and(|a| a.trim().eq_ignore_ascii_case("critical"))
    {
        return SafetyDecision::Unsafe("battery_alert_critical".into());
    }
    if let Some(vbus) = status.vbus_min_v
        && vbus > 0.0
        && vbus < min_vbus_v
    {
        return SafetyDecision::Unsafe(format!("vbus_too_low: {vbus:.2}V < {min_vbus_v:.2}V"));
    }
    let battery = status.battery_percent.unwrap_or(profile_battery);
    if battery < min_battery_percent {
        return SafetyDecision::Unsafe(format!(
            "battery_too_low: {battery}% < {min_battery_percent}%"
        ));
    }
    SafetyDecision::Safe
}

pub fn summarize_live_safety(
    query_res: Option<Result<crate::health::SafetyStatus>>,
    profile: &DeviceProfile,
    min_vbus_v: f32,
) -> LiveSafetySummary {
    if profile.task_running {
        return LiveSafetySummary {
            ready: false,
            reason: Some("task_running".into()),
            motor_output_enabled: None,
            cms_state: None,
            vbus_min_v: None,
            battery_percent: Some(profile.battery_percent),
            low_voltage_lockout: None,
            battery_alert: None,
        };
    }
    match query_res {
        Some(Ok(status)) => {
            let reason =
                match evaluate_safety_status(&status, profile.battery_percent, 20, min_vbus_v) {
                    SafetyDecision::Safe => None,
                    SafetyDecision::Unsafe(r) => Some(r),
                };
            let battery = status.battery_percent.unwrap_or(profile.battery_percent);
            LiveSafetySummary {
                ready: reason.is_none(),
                reason,
                motor_output_enabled: Some(status.motor_output_enabled),
                cms_state: status.cms_state,
                vbus_min_v: status.vbus_min_v,
                battery_percent: Some(battery),
                low_voltage_lockout: status.low_voltage_lockout,
                battery_alert: status.battery_alert,
            }
        }
        Some(Err(error)) => LiveSafetySummary {
            ready: false,
            reason: Some(format!("safety_check_unreachable: {error}")),
            motor_output_enabled: None,
            cms_state: None,
            vbus_min_v: None,
            battery_percent: Some(profile.battery_percent),
            low_voltage_lockout: None,
            battery_alert: None,
        },
        None => {
            let reason = (profile.battery_percent < 20)
                .then(|| format!("battery_too_low: {}% < 20%", profile.battery_percent));
            LiveSafetySummary {
                ready: reason.is_none(),
                reason,
                motor_output_enabled: None,
                cms_state: None,
                vbus_min_v: None,
                battery_percent: Some(profile.battery_percent),
                low_voltage_lockout: None,
                battery_alert: None,
            }
        }
    }
}

fn evaluate_safety_result(
    query_res: Result<crate::health::SafetyStatus>,
    profile: &DeviceProfile,
    manifest: &Manifest,
    min_vbus_v: f32,
) -> SafetyDecision {
    match query_res {
        Ok(status) => evaluate_safety_status(
            &status,
            profile.battery_percent,
            manifest.minimum_battery_percent,
            min_vbus_v,
        ),
        Err(error) => SafetyDecision::Unsafe(format!("safety_check_unreachable: {error}")),
    }
}

fn requires_safety_gate(manifest: &Manifest) -> bool {
    match manifest.artifact_type {
        ArtifactType::BrainstemRelease => true,
        ArtifactType::ComponentRelease => {
            matches!(manifest.component.as_deref(), Some("brainstem" | "lingtu"))
                || manifest
                    .systemd_unit
                    .as_deref()
                    .is_some_and(is_motion_guarded_unit)
        }
        ArtifactType::PolicyPackage => manifest.effective_activate(),
        ArtifactType::ReleaseBundle => manifest.bundle_items.iter().any(|item| {
            matches!(item.component.as_str(), "brainstem" | "lingtu")
                || item
                    .systemd_unit
                    .as_deref()
                    .is_some_and(is_motion_guarded_unit)
                || (item.is_policy_package() && item.effective_activate())
        }),
    }
}

async fn poll_health_until<C, P>(
    checker: Arc<C>,
    timeout: Duration,
    poll_interval: Duration,
    predicate: P,
) -> Result<()>
where
    C: HealthCheck + ?Sized + 'static,
    P: Fn(&HealthReport) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let c = checker.clone();
        let res = tokio::task::spawn_blocking(move || c.check())
            .await
            .map_err(|e| anyhow::anyhow!("health_check_join: {e}"))
            .and_then(|r| r);
        match res {
            Ok(report) if predicate(&report) => return Ok(()),
            Ok(_) => {
                if Instant::now() >= deadline {
                    anyhow::bail!("health_predicate_failed");
                }
            }
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err);
                }
            }
        }
        tokio::time::sleep(poll_interval).await;
    }
}

/// Garbage-collects old release directories in `releases_dir`, always preserving the targets of
/// `current_link`, `last_good_link`, and any sibling `previous-good` link plus at most
/// `keep_history` newest remaining directories. Returns the list of removed directory paths.
pub fn gc_old_releases(
    releases_dir: &Path,
    current_link: &Path,
    last_good_link: &Path,
    keep_history: usize,
) -> Result<Vec<PathBuf>> {
    if !releases_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut protected = HashSet::new();
    let add_link_targets = |link: &Path, set: &mut HashSet<PathBuf>| {
        if let Ok(canon) = fs::canonicalize(link) {
            set.insert(canon);
        }
        if let Some(target) = read_link_target(link) {
            set.insert(target.clone());
            let resolved = if target.is_relative()
                && let Some(parent) = link.parent()
            {
                parent.join(&target)
            } else {
                target
            };
            set.insert(resolved.clone());
            if let Ok(canon) = fs::canonicalize(&resolved) {
                set.insert(canon);
            }
        }
    };
    add_link_targets(current_link, &mut protected);
    add_link_targets(last_good_link, &mut protected);

    // Always preserve sibling `previous-good` so rollback never loses its prior confirmed release,
    // while counting a distinct `previous-good` release toward the `keep_history` budget.
    let previous_good_link = last_good_link.with_file_name("previous-good");
    let mut prev_good_protected = HashSet::new();
    add_link_targets(&previous_good_link, &mut prev_good_protected);
    let mut prev_good_counted = 0usize;

    let mut candidates: Vec<(PathBuf, u128, String)> = Vec::new();
    for entry in fs::read_dir(releases_dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if protected.contains(&path) || protected.contains(&canon) {
            continue;
        }
        if prev_good_protected.contains(&path) || prev_good_protected.contains(&canon) {
            prev_good_counted += 1;
            continue;
        }
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        candidates.push((path, mtime_nanos, name));
    }

    // Sort newest first: modification time descending, breaking ties by SemVer descending then name.
    candidates.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| compare_versions(&b.2, &a.2).unwrap_or(Ordering::Equal))
            .then_with(|| b.2.cmp(&a.2))
    });

    let remaining_history = keep_history.saturating_sub(prev_good_counted);
    let mut removed = Vec::new();
    for (path, _, _) in candidates.into_iter().skip(remaining_history) {
        if fs::remove_dir_all(&path).is_ok() {
            removed.push(path);
        }
    }
    Ok(removed)
}

fn load_component_versions(root: &Path) -> BTreeMap<String, String> {
    let mut versions = BTreeMap::new();
    let dir = root.join("components");
    let Ok(entries) = fs::read_dir(&dir) else {
        return versions;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if validate_component_name(name).is_err() {
            continue;
        }
        if let Some(ver) = read_trimmed(&path.join("current-version")) {
            versions.insert(name.to_owned(), ver);
        }
    }
    versions
}

/// Atomically swaps `link` to point to `target`.
/// Uses real POSIX atomic symlink rename on Unix; falls back to an atomic pointer file on
/// unprivileged Windows hosts where symlink creation raises ERROR_PRIVILEGE_NOT_HELD.
pub fn atomic_swap_link(link: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        let parent = link.parent().unwrap_or_else(|| Path::new("."));
        let name = link
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("current");
        let temp = parent.join(format!(".{name}.{}.tmp", Uuid::new_v4()));
        std::os::unix::fs::symlink(target, &temp).with_context(|| {
            format!("create symlink {} -> {}", temp.display(), target.display())
        })?;
        fs::rename(&temp, link)
            .with_context(|| format!("swap symlink {} -> {}", link.display(), target.display()))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        let parent = link.parent().unwrap_or_else(|| Path::new("."));
        let name = link
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("current");
        let temp = parent.join(format!(".{name}.{}.tmp", Uuid::new_v4()));
        match std::os::windows::fs::symlink_dir(target, &temp) {
            Ok(()) => {
                if link.exists() || fs::symlink_metadata(link).is_ok() {
                    let meta = fs::symlink_metadata(link)?;
                    if meta.file_type().is_symlink() || meta.is_dir() {
                        let _ = fs::remove_dir(link);
                    } else {
                        let _ = fs::remove_file(link);
                    }
                }
                fs::rename(&temp, link)?;
                Ok(())
            }
            Err(_) => {
                let _ = fs::remove_dir(&temp);
                if let Ok(meta) = fs::symlink_metadata(link)
                    && meta.file_type().is_symlink()
                {
                    let _ = fs::remove_dir(link);
                }
                atomic_write(link, format!("{}\n", target.display()).as_bytes())
            }
        }
    }
}

/// Reads the target path of a release link (either an OS symlink or Windows pointer file).
pub fn read_link_target(link: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(link).ok()?;
    if meta.file_type().is_symlink() {
        return fs::read_link(link).ok();
    }
    if meta.is_file() {
        let raw = fs::read_to_string(link).ok()?;
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    None
}

/// Resolves a release link target, joining relative symlink targets against the link's parent.
pub fn resolve_link_target(link: &Path) -> Option<PathBuf> {
    let target = read_link_target(link)?;
    if target.is_relative()
        && let Some(parent) = link.parent()
    {
        return Some(parent.join(target));
    }
    Some(target)
}

/// Reads release identity (`version`, `release_id`) from a release directory, checking
/// `release.json`, then `manifest.json`, then falling back to a valid SemVer directory name.
/// Always normalizes leading `v` from `version`.
pub fn read_release_identity(release_dir: &Path) -> ReleaseIdentity {
    let mut version: Option<String> = None;
    let mut release_id: Option<String> = None;
    for filename in ["release.json", "manifest.json"] {
        let path = release_dir.join(filename);
        if let Ok(bytes) = fs::read(&path)
            && let Ok(serde_json::Value::Object(obj)) = serde_json::from_slice(&bytes)
        {
            if version.is_none()
                && let Some(raw_ver) = obj.get("version").and_then(|v| v.as_str())
            {
                let norm = normalize_version(raw_ver);
                if !norm.is_empty() && validate_semver(norm).is_ok() {
                    version = Some(norm.to_owned());
                }
            }
            if release_id.is_none()
                && let Some(raw_rel) = obj
                    .get("release_id")
                    .or_else(|| obj.get("releaseId"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                release_id = Some(raw_rel.to_owned());
            }
        }
        if version.is_some() && release_id.is_some() {
            break;
        }
    }
    if version.is_none()
        && let Some(dir_name) = release_dir.file_name().and_then(|n| n.to_str())
    {
        let norm = normalize_version(dir_name);
        if !norm.is_empty() && validate_semver(norm).is_ok() {
            version = Some(norm.to_owned());
        }
    }
    ReleaseIdentity {
        version,
        release_id,
    }
}

/// Reads and normalizes the release SemVer version from `release_dir`.
pub fn read_release_version(release_dir: &Path) -> Option<String> {
    read_release_identity(release_dir).version
}

fn validate_release_dir_segment(version: &str) -> Result<()> {
    ensure!(
        !version.is_empty()
            && !version.contains('/')
            && !version.contains('\\')
            && !version.contains("..")
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-_+".contains(c)),
        "invalid_release_version_dir"
    );
    Ok(())
}

fn load_public_key(path: &Path) -> Result<VerifyingKey> {
    Ok(VerifyingKey::from_public_key_pem(&fs::read_to_string(
        path,
    )?)?)
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn read_slot(path: &Path) -> Option<Slot> {
    fs::read_to_string(path).ok().and_then(|v| match v.trim() {
        "a" => Some(Slot::A),
        "b" => Some(Slot::B),
        _ => None,
    })
}

fn write_slot(path: &Path, slot: Slot) -> Result<()> {
    atomic_write(
        path,
        match slot {
            Slot::A => b"a\n",
            Slot::B => b"b\n",
        },
    )
}

fn slot_name(slot: Slot) -> &'static str {
    match slot {
        Slot::A => "a",
        Slot::B => "b",
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}

fn job_lock_component(job: &Job) -> String {
    match job.manifest.artifact_type {
        ArtifactType::BrainstemRelease => "brainstem".into(),
        ArtifactType::ComponentRelease => job
            .manifest
            .component
            .as_deref()
            .unwrap_or("component")
            .to_owned(),
        ArtifactType::PolicyPackage => job
            .manifest
            .policy_slot
            .as_deref()
            .map(|s| format!("policy-{s}"))
            .unwrap_or_else(|| "policy".into()),
        ArtifactType::ReleaseBundle => "bundle".into(),
    }
}

fn write_ota_lock_file(path: &Path, lock: &OtaInProgressLock) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(lock)?;
    atomic_write_with_mode(path, &bytes, Some(0o644))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(value)?)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_with_mode(path, bytes, None)
}

fn atomic_write_with_mode(path: &Path, bytes: &[u8], unix_mode: Option<u32>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create ota state directory {}", parent.display()))?;
    }
    let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    fs::write(&temp, bytes).with_context(|| format!("write temporary {}", temp.display()))?;
    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(mode))
            .with_context(|| format!("chmod temporary {}", temp.display()))?;
    }
    #[cfg(not(unix))]
    let _ = unix_mode;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&temp)
        .with_context(|| format!("open temporary {}", temp.display()))?;
    file.sync_all()
        .with_context(|| format!("sync temporary {}", temp.display()))?;
    drop(file);
    if let Err(error) = fs::rename(&temp, path) {
        if error.kind() != std::io::ErrorKind::PermissionDenied || !path.exists() {
            return Err(error)
                .with_context(|| format!("replace {} with {}", path.display(), temp.display()));
        }
        // Windows std::fs::rename cannot replace an existing file.
        fs::remove_file(path)
            .with_context(|| format!("remove old ota state {}", path.display()))?;
        fs::rename(&temp, path)
            .with_context(|| format!("replace {} with {}", path.display(), temp.display()))?;
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn read_boot_id(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn is_nonempty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn prepare_ota_release_dir(target_release: &Path) -> Result<()> {
    let root_bin = target_release.join("doso-ota");
    let sub_bin = target_release.join("bin/doso-ota");
    let has_root = is_nonempty_file(&root_bin);
    let has_sub = is_nonempty_file(&sub_bin);
    ensure!(has_root || has_sub, "ota_release_missing_binary");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for bin in [&root_bin, &sub_bin] {
            if is_nonempty_file(bin) {
                let mut perms = fs::metadata(bin)?.permissions();
                perms.set_mode(0o755);
                fs::set_permissions(bin, perms)?;
            }
        }
        if has_sub && fs::symlink_metadata(&root_bin).is_err() {
            std::os::unix::fs::symlink("bin/doso-ota", &root_bin)?;
        } else if has_root && fs::symlink_metadata(&sub_bin).is_err() {
            if let Some(parent) = sub_bin.parent() {
                fs::create_dir_all(parent)?;
            }
            std::os::unix::fs::symlink("../doso-ota", &sub_bin)?;
        }
    }
    #[cfg(not(unix))]
    {
        if has_sub && !root_bin.exists() {
            let _ = fs::copy(&sub_bin, &root_bin);
        } else if has_root && !sub_bin.exists() {
            if let Some(parent) = sub_bin.parent() {
                fs::create_dir_all(parent)?;
            }
            let _ = fs::copy(&root_bin, &sub_bin);
        }
    }
    Ok(())
}

fn ensure_brainstem_release_manifest(
    target_release: &Path,
    version: &str,
    release_id: &str,
) -> Result<()> {
    let manifest_path = target_release.join("manifest.json");
    if !manifest_path.exists() {
        let doc = serde_json::json!({
            "version": version,
            "release_id": release_id,
        });
        return write_json(&manifest_path, &doc);
    }
    if let Ok(bytes) = fs::read(&manifest_path)
        && let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_slice(&bytes)
    {
        let existing_ver = obj
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let version_matches = existing_ver
            .map(|v| normalize_version(v) == normalize_version(version))
            .unwrap_or(true);
        if version_matches {
            let mut changed = false;
            if existing_ver.is_none() {
                obj.insert("version".into(), serde_json::json!(version));
                changed = true;
            }
            let existing_rel = obj
                .get("release_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if existing_rel.is_none() {
                obj.insert("release_id".into(), serde_json::json!(release_id));
                changed = true;
            }
            if changed {
                return write_json(&manifest_path, &serde_json::Value::Object(obj));
            }
        }
    }
    Ok(())
}

fn remove_link_if_exists(link: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(link) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(link)?;
    } else if fs::remove_file(link).is_err() {
        fs::remove_dir(link)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RollbackPolicy;
    use crate::health::{HealthReport, SafetyStatus};
    use base64::Engine;
    use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};

    struct Good;
    impl HealthCheck for Good {
        fn check(&self) -> Result<HealthReport> {
            Ok(HealthReport {
                boot_id: "new".into(),
                version: "1.1.0".into(),
                release_id: "r1".into(),
                brainstem_ready: true,
                strategy_ready: true,
                can_read_only: true,
                ok: true,
                motor_output_enabled: Some(false),
                cms_state: Some("grounded".into()),
                online_mask: None,
                imu_fresh: None,
                vbus_min_v: Some(48.0),
                battery_percent: Some(85),
                low_voltage_lockout: Some(false),
                battery_alert: Some("normal".into()),
            })
        }
    }

    struct RecordingRestarter {
        units: Mutex<Vec<String>>,
    }

    impl RecordingRestarter {
        fn new() -> Self {
            Self {
                units: Mutex::new(Vec::new()),
            }
        }

        fn restarted_units(&self) -> Vec<String> {
            self.units.lock().unwrap().clone()
        }
    }

    impl ServiceRestarter for RecordingRestarter {
        fn restart(&self, unit: &str) -> Result<()> {
            self.units.lock().unwrap().push(unit.to_owned());
            Ok(())
        }
    }

    struct MockSafety {
        status: Mutex<SafetyStatus>,
    }

    impl MockSafety {
        fn new(status: SafetyStatus) -> Self {
            Self {
                status: Mutex::new(status),
            }
        }

        fn set(&self, status: SafetyStatus) {
            *self.status.lock().unwrap() = status;
        }
    }

    impl SafetyPreCheck for MockSafety {
        fn query_safety(&self) -> Result<SafetyStatus> {
            Ok(self.status.lock().unwrap().clone())
        }
    }

    fn base_manifest() -> Manifest {
        Manifest {
            manifest_version: 1,
            release_id: "r1".into(),
            channel: "qa".into(),
            sequence: 1,
            version: "1.1.0".into(),
            issued_at_ms: 1,
            expires_at_ms: i64::MAX,
            model: "m1".into(),
            hardware_revision: "h1".into(),
            minimum_bootloader_version: "1.0.0".into(),
            minimum_brainstem_version: "1.0.0".into(),
            minimum_battery_percent: 40,
            min_app_version: None,
            artifact_url: "https://example.test/a".into(),
            artifact_size_bytes: 3,
            artifact_sha256: Manifest::artifact_hash(b"abc"),
            key_id: "k".into(),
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

    fn sign(manifest: &Manifest, key: &SigningKey) -> ManifestEnvelope {
        let payload = serde_json::to_vec(manifest).unwrap();
        ManifestEnvelope {
            payload: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload),
            signature: base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(key.sign(&payload).to_bytes()),
        }
    }

    fn setup() -> (tempfile::TempDir, Updater, ManifestEnvelope) {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[9; 32]);
        let key_path = dir.path().join("key.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let config = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d1".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
            battery_percent: 80,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("brainstem.boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: None,
            keep_history: DEFAULT_KEEP_HISTORY,
            require_can_read_only: false,
            min_vbus_v: DEFAULT_MIN_VBUS_V,
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Updater::with_restarter(config, Arc::new(RecordingRestarter::new())).unwrap();
        let envelope = sign(&base_manifest(), &key);
        (dir, updater, envelope)
    }

    #[test]
    fn schedules_only_one_active_job_and_persists_slots() {
        let (_dir, updater, envelope) = setup();
        let job = updater.schedule(&envelope, "key-1").unwrap();
        assert!(matches!(job.phase, JobPhase::Scheduled));
        assert_eq!(job.active_slot, Slot::A);
        assert_eq!(
            updater.schedule(&envelope, "key-1").unwrap().job_id,
            job.job_id
        );
        assert!(updater.schedule(&envelope, "key-2").is_err());
    }

    #[test]
    fn healthy_install_commits_last_known_good() {
        let (_dir, updater, envelope) = setup();
        updater.schedule(&envelope, "key-1").unwrap();
        let artifact = updater.config.root.join(format!(
            "staging/{}.artifact",
            updater.job().unwrap().unwrap().job_id
        ));
        std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        std::fs::write(&artifact, b"abc").unwrap();
        let mut job = updater.job().unwrap().unwrap();
        job.phase = JobPhase::Verifying;
        job.downloaded_bytes = 3;
        std::fs::write(
            updater.config.root.join("job.json"),
            serde_json::to_vec(&job).unwrap(),
        )
        .unwrap();
        let job = updater.install().unwrap();
        assert!(matches!(job.phase, JobPhase::Rebooting));
        let job = updater.check_health(&Good).unwrap();
        assert!(matches!(job.phase, JobPhase::Succeeded));
        assert_eq!(updater.profile().current_version, "1.1.0");
        assert_eq!(
            std::fs::read_to_string(updater.config.root.join("last-known-good-slot"))
                .unwrap()
                .trim(),
            "b"
        );
    }

    #[test]
    fn safety_pre_check_blocks_while_walking_and_unblocks_when_grounded() {
        let (dir, mut updater, envelope) = setup();
        let mock_safety = Arc::new(MockSafety::new(SafetyStatus {
            motor_output_enabled: true,
            cms_state: Some("walking".into()),
            vbus_min_v: Some(48.0),
            battery_percent: Some(80),
            low_voltage_lockout: None,
            battery_alert: None,
        }));
        updater.set_safety_check(Some(mock_safety.clone()));

        updater.schedule(&envelope, "key-safe").unwrap();
        let job_id = updater.job().unwrap().unwrap().job_id;
        let artifact = dir.path().join(format!("state/staging/{job_id}.artifact"));
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(&artifact, b"abc").unwrap();
        let mut job = updater.job().unwrap().unwrap();
        job.phase = JobPhase::Verifying;
        write_json(&updater.config.root.join("job.json"), &job).unwrap();

        // While walking with motors enabled, install() pauses cleanly in WaitingSafeWindow!
        let paused = updater.install().unwrap();
        assert_eq!(paused.phase, JobPhase::WaitingSafeWindow);
        assert!(
            paused
                .error
                .as_deref()
                .unwrap_or("")
                .contains("motor_output_enabled")
        );

        // Even with motors disabled, low vbus (< 44.0V) still waits.
        mock_safety.set(SafetyStatus {
            motor_output_enabled: false,
            cms_state: Some("grounded".into()),
            vbus_min_v: Some(41.5),
            battery_percent: Some(80),
            low_voltage_lockout: None,
            battery_alert: None,
        });
        let paused_vbus = updater.install().unwrap();
        assert_eq!(paused_vbus.phase, JobPhase::WaitingSafeWindow);
        assert!(
            paused_vbus
                .error
                .as_deref()
                .unwrap_or("")
                .contains("vbus_too_low")
        );

        // Low-voltage lockout or critical battery alert also keeps job parked in WaitingSafeWindow.
        mock_safety.set(SafetyStatus {
            motor_output_enabled: false,
            cms_state: Some("grounded".into()),
            vbus_min_v: Some(48.5),
            battery_percent: Some(80),
            low_voltage_lockout: Some(true),
            battery_alert: Some("low".into()),
        });
        let paused_lockout = updater.install().unwrap();
        assert_eq!(paused_lockout.phase, JobPhase::WaitingSafeWindow);
        assert_eq!(paused_lockout.error.as_deref(), Some("low_voltage_lockout"));

        mock_safety.set(SafetyStatus {
            motor_output_enabled: false,
            cms_state: Some("grounded".into()),
            vbus_min_v: Some(48.5),
            battery_percent: Some(80),
            low_voltage_lockout: Some(false),
            battery_alert: Some("critical".into()),
        });
        let paused_crit = updater.install().unwrap();
        assert_eq!(paused_crit.phase, JobPhase::WaitingSafeWindow);
        assert_eq!(paused_crit.error.as_deref(), Some("battery_alert_critical"));

        // Once robot is grounded, motors disabled, and voltage nominal -> proceeds to Rebooting!
        mock_safety.set(SafetyStatus {
            motor_output_enabled: false,
            cms_state: Some("grounded".into()),
            vbus_min_v: Some(48.5),
            battery_percent: Some(80),
            low_voltage_lockout: Some(false),
            battery_alert: Some("normal".into()),
        });
        let resumed = updater.install().unwrap();
        assert_eq!(resumed.phase, JobPhase::Rebooting);
        assert!(resumed.error.is_none());
    }

    #[test]
    fn gc_keeps_current_last_good_and_keep_history_newest() {
        let dir = tempfile::tempdir().unwrap();
        let releases = dir.path().join("releases");
        let current = dir.path().join("current");
        let last_good = dir.path().join("last-known-good");
        for ver in ["1.0.0", "1.0.1", "1.0.2", "1.0.3", "1.0.4", "1.0.5"] {
            let p = releases.join(ver);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("marker"), ver).unwrap();
        }
        atomic_swap_link(&current, &releases.join("1.0.5")).unwrap();
        atomic_swap_link(&last_good, &releases.join("1.0.0")).unwrap();

        let removed = gc_old_releases(&releases, &current, &last_good, 2).unwrap();
        assert_eq!(removed.len(), 2);
        // Protected targets always preserved:
        assert!(releases.join("1.0.5").is_dir());
        assert!(releases.join("1.0.0").is_dir());
        // 2 newest remaining directories preserved:
        assert!(releases.join("1.0.4").is_dir());
        assert!(releases.join("1.0.3").is_dir());
        // Older directories deleted:
        assert!(!releases.join("1.0.1").exists());
        assert!(!releases.join("1.0.2").exists());
    }

    #[test]
    fn ota_self_upgrade_commits_when_healthy_and_rolls_back_when_unhealthy() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[17; 32]);
        let key_path = dir.path().join("key.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let components_root = dir.path().join("opt/doso/components");
        let ota_v1 = components_root.join("ota/releases/1.0.0");
        fs::create_dir_all(ota_v1.join("bin")).unwrap();
        fs::write(ota_v1.join("bin/doso-ota"), b"ota-v1").unwrap();
        atomic_swap_link(&components_root.join("ota/current"), &ota_v1).unwrap();
        atomic_swap_link(&components_root.join("ota/last-known-good"), &ota_v1).unwrap();

        // Build tarball for ota 1.1.0
        let src = dir.path().join("ota_src");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("bin/doso-ota"), b"ota-v2").unwrap();
        let archive_path = dir.path().join("ota-1.1.0.tar.gz");
        let st = Command::new("tar")
            .args(["-czf"])
            .arg(&archive_path)
            .args(["-C"])
            .arg(&src)
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());
        let bytes = fs::read(&archive_path).unwrap();

        let restarter = Arc::new(RecordingRestarter::new());
        let make_cfg = || UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d1".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
            battery_percent: 90,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path.clone(),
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

        let updater = Updater::with_restarter(make_cfg(), restarter.clone()).unwrap();
        let mut m = base_manifest();
        m.artifact_type = ArtifactType::ComponentRelease;
        m.component = Some("ota".into());
        m.version = "1.1.0".into();
        m.artifact_size_bytes = bytes.len() as u64;
        m.artifact_sha256 = Manifest::artifact_hash(&bytes);
        let env = sign(&m, &key);
        let job = updater.schedule(&env, "self-upg-1").unwrap();
        let staged = updater.staging_artifact_path(&job.job_id);
        fs::write(&staged, &bytes).unwrap();
        let mut job = updater.job().unwrap().unwrap();
        job.phase = JobPhase::Verifying;
        write_json(&updater.config.root.join("job.json"), &job).unwrap();

        let installed = updater.install().unwrap();
        assert_eq!(installed.phase, JobPhase::Rebooting);
        assert_eq!(restarter.restarted_units(), vec!["doso-ota.service"]);
        assert!(updater.pending_self_upgrade().unwrap().is_some());
        assert_eq!(
            read_link_target(&components_root.join("ota/current")).unwrap(),
            components_root.join("ota/releases/1.1.0")
        );

        // Simulate new process startup failing self-check -> rolls back to ota v1.0.0!
        let restarted_bad = Updater::with_restarter(make_cfg(), restarter.clone()).unwrap();
        let rolled = restarted_bad
            .reconcile_self_upgrade(false)
            .unwrap()
            .unwrap();
        assert_eq!(rolled.phase, JobPhase::RolledBack);
        assert!(restarted_bad.pending_self_upgrade().unwrap().is_none());
        assert_eq!(
            read_link_target(&components_root.join("ota/current")).unwrap(),
            ota_v1
        );
        assert_eq!(
            restarter.restarted_units(),
            vec!["doso-ota.service", "doso-ota.service"]
        );

        // Now try again with sequence 2 and healthy reconcile -> commits v1.1.0!
        m.sequence = 2;
        let env2 = sign(&m, &key);
        let job2 = restarted_bad.schedule(&env2, "self-upg-2").unwrap();
        fs::write(restarted_bad.staging_artifact_path(&job2.job_id), &bytes).unwrap();
        let mut job2 = restarted_bad.job().unwrap().unwrap();
        job2.phase = JobPhase::Verifying;
        write_json(&restarted_bad.config.root.join("job.json"), &job2).unwrap();
        restarted_bad.install().unwrap();

        let restarted_good = Updater::with_restarter(make_cfg(), restarter.clone()).unwrap();
        let committed = restarted_good
            .reconcile_self_upgrade(true)
            .unwrap()
            .unwrap();
        assert_eq!(committed.phase, JobPhase::Succeeded);
        assert!(restarted_good.pending_self_upgrade().unwrap().is_none());
        assert_eq!(
            restarted_good.component_version("ota").as_deref(),
            Some("1.1.0")
        );
        assert_eq!(
            read_link_target(&components_root.join("ota/last-known-good")).unwrap(),
            components_root.join("ota/releases/1.1.0")
        );
    }

    #[test]
    fn schedule_defers_task_running_and_low_battery_to_waiting_safe_window() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[18; 32]);
        let key_path = dir.path().join("key.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let make_cfg = |task_running: bool, battery_percent: u8| UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d-safe".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
            battery_percent,
            online: true,
            task_running,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path.clone(),
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: None,
            keep_history: DEFAULT_KEEP_HISTORY,
            require_can_read_only: false,
            min_vbus_v: DEFAULT_MIN_VBUS_V,
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };

        // Even when task_running=true and battery=15% (< min 40%), schedule() succeeds instead of
        // hard-failing (which would falsely trip B3 rollout circuit breaker), and install() parks
        // the job cleanly in WaitingSafeWindow!
        let updater =
            Updater::with_restarter(make_cfg(true, 15), Arc::new(RecordingRestarter::new()))
                .unwrap();
        let envelope = sign(&base_manifest(), &key);
        let job = updater.schedule(&envelope, "defer-key-1").unwrap();
        assert_eq!(job.phase, JobPhase::Scheduled);

        // Stage artifact and advance to Verifying, then attempt install -> WaitingSafeWindow.
        let staged = updater.staging_artifact_path(&job.job_id);
        fs::write(&staged, b"abc").unwrap();
        let mut job = updater.job().unwrap().unwrap();
        job.phase = JobPhase::Verifying;
        write_json(&updater.config.root.join("job.json"), &job).unwrap();

        let waiting = updater.install().unwrap();
        assert_eq!(waiting.phase, JobPhase::WaitingSafeWindow);
        assert_eq!(waiting.error.as_deref(), Some("task_running"));

        // Direct Manifest::validate remains backward-compatible and still enforces live checks.
        assert!(
            base_manifest()
                .validate(100, &updater.profile(), 0)
                .is_err()
        );

        // Clear task_running but keep battery low -> still WaitingSafeWindow (battery_too_low).
        let updater_low_batt =
            Updater::with_restarter(make_cfg(false, 15), Arc::new(RecordingRestarter::new()))
                .unwrap();
        let waiting_batt = updater_low_batt.install().unwrap();
        assert_eq!(waiting_batt.phase, JobPhase::WaitingSafeWindow);
        assert!(
            waiting_batt
                .error
                .as_deref()
                .unwrap_or("")
                .contains("battery_too_low")
        );

        // Once task clears and battery charges to 80% -> install proceeds!
        let updater_ready =
            Updater::with_restarter(make_cfg(false, 80), Arc::new(RecordingRestarter::new()))
                .unwrap();
        let installed = updater_ready.install().unwrap();
        assert_eq!(installed.phase, JobPhase::Rebooting);
    }

    #[tokio::test]
    async fn non_brainstem_rollback_without_health_url_skips_brainstem_checker() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[19; 32]);
        let key_path = dir.path().join("key.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let components_root = dir.path().join("opt/doso/components");
        let v1 = components_root.join("voice/releases/0.1.0");
        let v2 = components_root.join("voice/releases/0.2.0");
        fs::create_dir_all(&v1).unwrap();
        fs::create_dir_all(&v2).unwrap();
        atomic_swap_link(&components_root.join("voice/current"), &v2).unwrap();
        atomic_swap_link(&components_root.join("voice/last-known-good"), &v1).unwrap();

        let restarter = Arc::new(RecordingRestarter::new());
        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d-rb".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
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
            components_root: Some(components_root.clone()),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: 44.0,
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Updater::with_restarter(cfg, restarter.clone()).unwrap();
        let mut m = base_manifest();
        m.artifact_type = ArtifactType::ComponentRelease;
        m.component = Some("voice".into());
        m.version = "0.2.0".into();
        m.health_url = None;
        let persisted = Job {
            job_id: "job-voice-rb".into(),
            idempotency_key: "idem-voice-rb".into(),
            device_id: "d-rb".into(),
            release_id: "r1".into(),
            version: "0.2.0".into(),
            manifest: m,
            phase: JobPhase::RollbackPending,
            origin: JobOrigin::Cloud,
            downloaded_bytes: 3,
            total_bytes: 3,
            active_slot: Slot::A,
            last_known_good_slot: Slot::A,
            last_known_good_version: "0.1.0".into(),
            progress_sequence: 2,
            boot_id_before: None,
            boot_id_after: None,
            error: Some("interrupted_during_install".into()),
            previous_release_path: Some(v1.to_string_lossy().into_owned()),
            installed_release_path: Some(v2.to_string_lossy().into_owned()),
        };
        write_json(&updater.config.root.join("job.json"), &persisted).unwrap();

        // Execute recovery WITHOUT any brainstem health checker configured -> rolls back voice cleanly!
        let rolled = updater
            .execute_active_job::<crate::SystemHealthCheck, _>(
                None,
                Duration::from_millis(10),
                |_| {},
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rolled.phase, JobPhase::RolledBack);
        assert_eq!(
            read_link_target(&components_root.join("voice/current")).unwrap(),
            v1
        );
        assert_eq!(restarter.restarted_units(), vec!["doso-voice.service"]);
    }

    #[test]
    fn sequence_tracking_is_scoped_per_channel_and_survives_failed_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[20; 32]);
        let key_path = dir.path().join("key.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d-seq".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.3".into(),
            current_version: "0.0.3".into(),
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
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Updater::with_restarter(cfg, Arc::new(RecordingRestarter::new())).unwrap();

        // Simulate Dog3's exact state: job.json has succeeded PolicyPackage(flat) sequence=201.
        let mut pol_flat = base_manifest();
        pol_flat.minimum_brainstem_version = "0.0.1".into();
        pol_flat.artifact_type = ArtifactType::PolicyPackage;
        pol_flat.policy_slot = Some("flat".into());
        pol_flat.sequence = 201;
        let done_pol = Job {
            job_id: "job-pol-201".into(),
            idempotency_key: "idem-pol-201".into(),
            device_id: "d-seq".into(),
            release_id: "rel-pol-201".into(),
            version: "1.0.3".into(),
            manifest: pol_flat.clone(),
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
        write_json(&updater.config.root.join("job.json"), &done_pol).unwrap();
        updater.record_policy_sequence(Some("flat"), 201).unwrap();

        // 1) BrainstemRelease with sequence=1 MUST NOT be blocked by PolicyPackage sequence=201!
        let mut bs = base_manifest();
        bs.minimum_brainstem_version = "0.0.1".into();
        bs.artifact_type = ArtifactType::BrainstemRelease;
        bs.version = "0.0.4".into();
        bs.sequence = 1;
        updater.schedule(&sign(&bs, &key), "idem-bs-1").unwrap();

        // Overwrite job.json with a Failed flat policy job -> anti-replay MUST still reject seq <= 201 on flat!
        let mut failed_pol = done_pol;
        failed_pol.job_id = "job-pol-202".into();
        failed_pol.idempotency_key = "idem-pol-202".into();
        failed_pol.manifest.sequence = 202;
        failed_pol.phase = JobPhase::Failed;
        write_json(&updater.config.root.join("job.json"), &failed_pol).unwrap();

        let mut replay_flat = pol_flat;
        replay_flat.sequence = 150;
        assert!(
            updater
                .schedule(&sign(&replay_flat, &key), "idem-flat-replay")
                .is_err()
        );

        // PolicyPackage on a different slot ("stairs") with sequence=1 IS allowed!
        let mut pol_stairs = replay_flat;
        pol_stairs.policy_slot = Some("stairs".into());
        pol_stairs.sequence = 1;
        updater
            .schedule(&sign(&pol_stairs, &key), "idem-stairs-1")
            .unwrap();
    }

    #[tokio::test]
    async fn pre_switch_hash_failure_marks_job_failed_instead_of_wedging_verifying() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[21; 32]);
        let key_path = dir.path().join("key.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d-hash".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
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
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Updater::with_restarter(cfg, Arc::new(RecordingRestarter::new())).unwrap();

        let job = updater
            .schedule(&sign(&base_manifest(), &key), "idem-corrupt")
            .unwrap();
        let staged = updater.staging_artifact_path(&job.job_id);
        fs::write(&staged, b"corrupted").unwrap();
        let mut verifying = updater.job().unwrap().unwrap();
        verifying.phase = JobPhase::Verifying;
        write_json(&updater.config.root.join("job.json"), &verifying).unwrap();

        let mut phases = Vec::new();
        let outcome = updater
            .execute_active_job(Some(Arc::new(Good)), Duration::from_millis(10), |j| {
                phases.push(j.phase);
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.phase, JobPhase::Failed);
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("artifact_size_mismatch")
        );
        assert!(!staged.exists());
        assert_eq!(phases.last().copied(), Some(JobPhase::Failed));

        // Subsequent valid job can be scheduled cleanly because job.json is terminal!
        let mut m2 = base_manifest();
        m2.sequence = 2;
        assert!(updater.schedule(&sign(&m2, &key), "idem-next").is_ok());
    }

    #[test]
    fn prepare_ota_release_dir_and_brainstem_manifest_work_for_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let empty_ota = dir.path().join("ota-empty");
        fs::create_dir_all(&empty_ota).unwrap();
        assert!(prepare_ota_release_dir(&empty_ota).is_err());

        let flat_ota = dir.path().join("ota-flat");
        fs::create_dir_all(&flat_ota).unwrap();
        fs::write(flat_ota.join("doso-ota"), b"elf-bytes").unwrap();
        prepare_ota_release_dir(&flat_ota).unwrap();
        assert!(flat_ota.join("doso-ota").exists());
        assert!(flat_ota.join("bin/doso-ota").exists());

        let bs_dir = dir.path().join("bs-0.0.4");
        fs::create_dir_all(bs_dir.join("bin")).unwrap();
        ensure_brainstem_release_manifest(&bs_dir, "v0.0.4", "rel-0.0.4").unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(bs_dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(written["version"], "v0.0.4");
        assert_eq!(written["release_id"], "rel-0.0.4");

        // Existing manifest with matching version and missing release_id gets release_id filled.
        let bs_dir2 = dir.path().join("bs-0.0.5");
        fs::create_dir_all(&bs_dir2).unwrap();
        fs::write(
            bs_dir2.join("manifest.json"),
            r#"{"version":"v0.0.5","extra":"keep"}"#,
        )
        .unwrap();
        ensure_brainstem_release_manifest(&bs_dir2, "0.0.5", "rel-0.0.5").unwrap();
        let patched: serde_json::Value =
            serde_json::from_slice(&fs::read(bs_dir2.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(patched["release_id"], "rel-0.0.5");
        assert_eq!(patched["extra"], "keep");
    }

    #[test]
    fn gc_protects_relative_symlink_targets() {
        let dir = tempfile::tempdir().unwrap();
        let comp = dir.path().join("ota");
        let releases = comp.join("releases");
        for ver in ["0.0.1", "0.0.2", "0.0.3", "0.0.4"] {
            let p = releases.join(ver);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("doso-ota"), ver).unwrap();
        }
        let current = comp.join("current");
        let last_good = comp.join("last-known-good");
        // Use relative targets like `releases/0.0.1` to verify parent-relative canonicalization!
        atomic_swap_link(&current, Path::new("releases/0.0.4")).unwrap();
        atomic_swap_link(&last_good, Path::new("releases/0.0.1")).unwrap();

        let removed = gc_old_releases(&releases, &current, &last_good, 1).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(releases.join("0.0.4").is_dir());
        assert!(releases.join("0.0.1").is_dir());
        assert!(releases.join("0.0.3").is_dir());
        assert!(!releases.join("0.0.2").exists());
    }

    struct DynamicHealth {
        report: Mutex<Result<HealthReport, String>>,
    }

    impl DynamicHealth {
        fn ok(report: HealthReport) -> Self {
            Self {
                report: Mutex::new(Ok(report)),
            }
        }

        fn set(&self, next: Result<HealthReport, String>) {
            *self.report.lock().unwrap() = next;
        }
    }

    impl HealthCheck for DynamicHealth {
        fn check(&self) -> Result<HealthReport> {
            match &*self.report.lock().unwrap() {
                Ok(rep) => Ok(rep.clone()),
                Err(msg) => anyhow::bail!("{msg}"),
            }
        }
    }

    impl SafetyPreCheck for DynamicHealth {
        fn query_safety(&self) -> Result<SafetyStatus> {
            match &*self.report.lock().unwrap() {
                Ok(rep) => Ok(SafetyStatus::from(rep)),
                Err(msg) => anyhow::bail!("{msg}"),
            }
        }

        fn query_health_report(&self) -> Result<Option<HealthReport>> {
            match &*self.report.lock().unwrap() {
                Ok(rep) => Ok(Some(rep.clone())),
                Err(msg) => anyhow::bail!("{msg}"),
            }
        }
    }

    fn make_health_report(
        boot_id: &str,
        version: &str,
        brainstem_ready: bool,
        motors_on: bool,
        cms_state: &str,
    ) -> HealthReport {
        HealthReport {
            boot_id: boot_id.into(),
            version: version.into(),
            release_id: format!("rel-{version}"),
            brainstem_ready,
            strategy_ready: brainstem_ready,
            can_read_only: false,
            ok: brainstem_ready,
            motor_output_enabled: Some(motors_on),
            cms_state: Some(cms_state.into()),
            online_mask: Some(0xffff),
            imu_fresh: Some(true),
            vbus_min_v: Some(48.5),
            battery_percent: Some(90),
            low_voltage_lockout: Some(false),
            battery_alert: Some("normal".into()),
        }
    }

    fn setup_link_updater(
        dir: &Path,
        key: &SigningKey,
        stale_version: &str,
        actual_dir_name: &str,
        release_json_version: Option<&str>,
    ) -> (UpdaterConfig, PathBuf, PathBuf, PathBuf) {
        let key_path = dir.join("pub.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let releases_dir = dir.join("opt/doso/releases");
        let active_dir = releases_dir.join(actual_dir_name);
        fs::create_dir_all(active_dir.join("bin")).unwrap();
        fs::write(active_dir.join("bin/doso-brainstem"), b"elf").unwrap();
        if let Some(ver) = release_json_version {
            fs::write(
                active_dir.join("release.json"),
                serde_json::json!({ "version": ver, "release_id": format!("rel-{ver}") })
                    .to_string(),
            )
            .unwrap();
        }
        let current_link = dir.join("opt/doso/current");
        let last_good_link = dir.join("opt/doso/last-known-good");
        atomic_swap_link(&current_link, &active_dir).unwrap();
        atomic_swap_link(&last_good_link, &active_dir).unwrap();

        let state_root = dir.join("state");
        fs::create_dir_all(state_root.join("components/brainstem")).unwrap();
        fs::write(
            state_root.join("current-version"),
            format!("{stale_version}\n"),
        )
        .unwrap();
        fs::write(
            state_root.join("components/brainstem/current-version"),
            format!("{stale_version}\n"),
        )
        .unwrap();

        let cfg = UpdaterConfig {
            root: state_root,
            device_id: "d-p0".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: stale_version.into(),
            current_version: stale_version.into(),
            battery_percent: 90,
            online: true,
            task_running: false,
            boot_id_path: dir.join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: Some(releases_dir.clone()),
            current_link: Some(current_link.clone()),
            last_good_link: Some(last_good_link.clone()),
            components_root: None,
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: DEFAULT_MIN_VBUS_V,
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        (cfg, releases_dir, current_link, last_good_link)
    }

    #[test]
    fn startup_reconciles_stale_current_version_from_release_json_and_skips_inflight_switch() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[31; 32]);
        let (cfg, releases_dir, current_link, _lg) =
            setup_link_updater(dir.path(), &key, "0.0.1", "active-custom", Some("v0.0.5"));

        // Startup reconciles stale `0.0.1` from `release.json` (`v0.0.5` -> normalized `0.0.5`).
        let updater =
            Updater::with_restarter(cfg.clone(), Arc::new(RecordingRestarter::new())).unwrap();
        assert_eq!(updater.profile().current_version, "0.0.5");
        assert_eq!(updater.profile().brainstem_version, "0.0.5");
        assert_eq!(
            fs::read_to_string(cfg.root.join("current-version"))
                .unwrap()
                .trim(),
            "0.0.5"
        );
        assert_eq!(
            fs::read_to_string(cfg.root.join("components/brainstem/current-version"))
                .unwrap()
                .trim(),
            "0.0.5"
        );

        // When an unverified post-switch brainstem job (`Rebooting`) is persisted, startup MUST NOT
        // overwrite `current-version` with the candidate symlink target.
        let cand_dir = releases_dir.join("0.0.9");
        fs::create_dir_all(&cand_dir).unwrap();
        fs::write(cand_dir.join("release.json"), r#"{"version":"0.0.9"}"#).unwrap();
        atomic_swap_link(&current_link, &cand_dir).unwrap();
        let mut inflight = base_manifest();
        inflight.version = "0.0.9".into();
        let inflight_job = Job {
            job_id: "job-inflight".into(),
            idempotency_key: "idem-inflight".into(),
            device_id: "d-p0".into(),
            release_id: "r-inflight".into(),
            version: "0.0.9".into(),
            manifest: inflight,
            phase: JobPhase::Rebooting,
            origin: JobOrigin::Cloud,
            downloaded_bytes: 3,
            total_bytes: 3,
            active_slot: Slot::A,
            last_known_good_slot: Slot::A,
            last_known_good_version: "0.0.5".into(),
            progress_sequence: 3,
            boot_id_before: Some("b1".into()),
            boot_id_after: None,
            error: None,
            previous_release_path: Some(
                releases_dir
                    .join("active-custom")
                    .to_string_lossy()
                    .into_owned(),
            ),
            installed_release_path: Some(cand_dir.to_string_lossy().into_owned()),
        };
        write_json(&cfg.root.join("job.json"), &inflight_job).unwrap();

        let restarted =
            Updater::with_restarter(cfg.clone(), Arc::new(RecordingRestarter::new())).unwrap();
        assert_eq!(restarted.profile().current_version, "0.0.5");
    }

    #[test]
    fn schedule_uses_actual_release_version_for_lkg_and_install_snapshots_live_boot_id() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[32; 32]);
        let (cfg, releases_dir, current_link, _lg) =
            setup_link_updater(dir.path(), &key, "0.0.1", "1.0.0-rust", Some("v1.0.0-rust"));
        fs::write(&cfg.boot_id_path, "boot-stale-file\n").unwrap();

        let dyn_health = Arc::new(DynamicHealth::ok(make_health_report(
            "boot-at-schedule",
            "v1.0.0-rust",
            true,
            false,
            "grounded",
        )));
        let updater = Updater::with_restarter(cfg.clone(), Arc::new(RecordingRestarter::new()))
            .unwrap()
            .with_safety_check(dyn_health.clone());

        // Manually corrupt `current-version` after construction to verify `schedule_with_id`
        // still derives `last_known_good_version` from the actual symlink / live health!
        fs::write(cfg.root.join("current-version"), "0.0.1\n").unwrap();

        let mut m = base_manifest();
        m.version = "1.2.0-rust".into();
        let src_dir = dir.path().join("pkg-src");
        fs::create_dir_all(src_dir.join("bin")).unwrap();
        fs::write(src_dir.join("bin/doso-brainstem"), b"v1.2.0").unwrap();
        let sha = Manifest::artifact_hash(b"v1.2.0");
        fs::write(
            src_dir.join("SHA256SUMS"),
            format!("{sha}  bin/doso-brainstem\n"),
        )
        .unwrap();
        let tar_path = dir.path().join("bs-1.2.0.tar.gz");
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(&tar_path)
                .args(["-C"])
                .arg(&src_dir)
                .args(["bin/doso-brainstem", "SHA256SUMS"])
                .status()
                .unwrap()
                .success()
        );
        let tar_bytes = fs::read(&tar_path).unwrap();
        m.artifact_size_bytes = tar_bytes.len() as u64;
        m.artifact_sha256 = Manifest::artifact_hash(&tar_bytes);

        let scheduled = updater.schedule(&sign(&m, &key), "idem-p03-lkg").unwrap();
        assert_eq!(scheduled.last_known_good_version, "1.0.0-rust");
        assert_eq!(
            scheduled.boot_id_before.as_deref(),
            Some("boot-at-schedule")
        );

        // Stage artifact and simulate brainstem restarting before install -> live boot_id changes!
        fs::write(updater.staging_artifact_path(&scheduled.job_id), &tar_bytes).unwrap();
        let mut verifying = updater.job().unwrap().unwrap();
        verifying.phase = JobPhase::Verifying;
        write_json(&cfg.root.join("job.json"), &verifying).unwrap();

        dyn_health.set(Ok(make_health_report(
            "boot-live-right-before-restart",
            "v1.0.0-rust",
            true,
            false,
            "grounded",
        )));

        let rebooting = updater.install().unwrap();
        assert_eq!(rebooting.phase, JobPhase::Rebooting);
        assert_eq!(
            rebooting.boot_id_before.as_deref(),
            Some("boot-live-right-before-restart"),
            "install_inner must re-snapshot live boot_id right before restarter.restart()"
        );
        assert_eq!(
            read_link_target(&current_link).unwrap(),
            releases_dir.join("1.2.0-rust")
        );
    }

    #[test]
    fn fail_closed_safety_gate_on_restart_and_rollback_allows_only_grounded_or_inactive() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[33; 32]);
        let (cfg, releases_dir, _cur, last_good) =
            setup_link_updater(dir.path(), &key, "1.1.0", "1.1.0", Some("1.1.0"));
        let prev_dir = releases_dir.join("1.0.0");
        fs::create_dir_all(&prev_dir).unwrap();
        fs::write(prev_dir.join("release.json"), r#"{"version":"1.0.0"}"#).unwrap();
        atomic_swap_link(&last_good, &prev_dir).unwrap();

        let restarter = Arc::new(RecordingRestarter::new());
        let dyn_health = Arc::new(DynamicHealth::ok(make_health_report(
            "b1", "1.1.0", true, true, "walking",
        )));
        let is_active_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let active_clone = is_active_flag.clone();

        let mut updater = Updater::with_restarter(cfg, restarter.clone())
            .unwrap()
            .with_safety_check(dyn_health.clone())
            .with_service_active_check(Arc::new(move |_| {
                Ok(active_clone.load(std::sync::atomic::Ordering::SeqCst))
            }));
        updater.set_rollback_health_timeout(Duration::from_millis(80));

        // 1) Motors ON -> both restart and rollback BLOCKED!
        assert!(
            updater
                .restart_allowed_service("doso-brainstem.service")
                .unwrap_err()
                .to_string()
                .contains("motor_output_enabled")
        );
        assert!(
            updater
                .rollback_to_last_known_good("brainstem")
                .unwrap_err()
                .to_string()
                .contains("motor_output_enabled")
        );

        // 2) Motors OFF, cms_state="standing" (not grounded) -> BLOCKED!
        dyn_health.set(Ok(make_health_report(
            "b1", "1.1.0", true, false, "standing",
        )));
        assert!(
            updater
                .restart_allowed_service("doso-brainstem.service")
                .unwrap_err()
                .to_string()
                .contains("cms_state_not_grounded")
        );
        assert!(
            updater
                .rollback_to_last_known_good("brainstem")
                .unwrap_err()
                .to_string()
                .contains("cms_state_not_grounded")
        );

        // 3) Safety check unreachable + brainstem still ACTIVE -> FAIL CLOSED!
        dyn_health.set(Err("connection refused".into()));
        is_active_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            updater
                .restart_allowed_service("doso-brainstem.service")
                .unwrap_err()
                .to_string()
                .contains("safety_check_failed")
        );
        assert!(
            updater
                .rollback_to_last_known_good("brainstem")
                .unwrap_err()
                .to_string()
                .contains("safety_check_failed")
        );
        assert!(restarter.restarted_units().is_empty());

        // 4) Safety check unreachable + brainstem CONFIRMED INACTIVE -> ALLOWED!
        is_active_flag.store(false, std::sync::atomic::Ordering::SeqCst);
        updater
            .restart_allowed_service("doso-brainstem.service")
            .unwrap();
        assert_eq!(restarter.restarted_units(), vec!["doso-brainstem.service"]);

        // 5) Grounded + motors OFF -> ALLOWED!
        is_active_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        dyn_health.set(Ok(make_health_report(
            "b2", "1.1.0", true, false, "grounded",
        )));
        updater
            .restart_allowed_service("doso-brainstem.service")
            .unwrap();
        assert_eq!(restarter.restarted_units().len(), 2);

        // 6) LingTu motion units obey the same safety lock; gateway unit can restart anytime.
        dyn_health.set(Ok(make_health_report(
            "b2", "1.1.0", true, true, "standing",
        )));
        assert!(
            updater
                .restart_allowed_service("lt-stack.target")
                .unwrap_err()
                .to_string()
                .contains("motor_output_enabled")
        );
        updater.restart_allowed_service("lt-host.service").unwrap();
        dyn_health.set(Ok(make_health_report(
            "b2", "1.1.0", true, false, "grounded",
        )));
        updater.restart_allowed_service("lt-stack.target").unwrap();
        assert_eq!(
            restarter.restarted_units()[2..],
            ["lt-host.service", "lt-stack.target"]
        );
    }

    #[test]
    fn recovery_required_blocks_schedule_and_clear_recovery_and_rollback_unlock_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[34; 32]);
        let (cfg, releases_dir, current_link, last_good) =
            setup_link_updater(dir.path(), &key, "0.0.1", "1.1.0", Some("1.1.0"));
        let prev_dir = releases_dir.join("1.0.0");
        fs::create_dir_all(&prev_dir).unwrap();
        fs::write(prev_dir.join("release.json"), r#"{"version":"1.0.0"}"#).unwrap();
        atomic_swap_link(&last_good, &prev_dir).unwrap();

        let dyn_health = Arc::new(DynamicHealth::ok(make_health_report(
            "b-rec", "1.1.0", false, false, "grounded",
        )));
        let restarter = Arc::new(RecordingRestarter::new());
        let mut updater = Updater::with_restarter(cfg.clone(), restarter)
            .unwrap()
            .with_safety_check(dyn_health.clone());
        updater.set_rollback_health_timeout(Duration::from_millis(80));

        let rec_job = Job {
            job_id: "job-rec-1".into(),
            idempotency_key: "idem-rec-1".into(),
            device_id: "d-p0".into(),
            release_id: "rel-bad".into(),
            version: "1.2.0".into(),
            manifest: base_manifest(),
            phase: JobPhase::RecoveryRequired,
            origin: JobOrigin::Cloud,
            downloaded_bytes: 3,
            total_bytes: 3,
            active_slot: Slot::A,
            last_known_good_slot: Slot::A,
            last_known_good_version: "1.1.0".into(),
            progress_sequence: 5,
            boot_id_before: None,
            boot_id_after: None,
            error: Some("rollback_health_failed".into()),
            previous_release_path: Some(prev_dir.to_string_lossy().into_owned()),
            installed_release_path: None,
        };
        write_json(&cfg.root.join("job.json"), &rec_job).unwrap();
        let staged = updater.staging_artifact_path(&rec_job.job_id);
        fs::write(&staged, b"leftover").unwrap();

        // 1) schedule_with_id MUST reject new jobs with `ota_recovery_required` (never overwrite!).
        let mut next_m = base_manifest();
        next_m.version = "1.3.0".into();
        next_m.sequence = 2;
        assert!(
            updater
                .schedule(&sign(&next_m, &key), "idem-new-blocked")
                .unwrap_err()
                .to_string()
                .contains("ota_recovery_required")
        );

        // 2) clear_recovery fails while brainstem_ready == false.
        assert!(
            updater
                .clear_recovery()
                .unwrap_err()
                .to_string()
                .contains("brainstem_not_ready")
        );

        // 3) clear_recovery fails while motor_output_enabled == true.
        dyn_health.set(Ok(make_health_report(
            "b-rec", "1.1.0", true, true, "standing",
        )));
        assert!(
            updater
                .clear_recovery()
                .unwrap_err()
                .to_string()
                .contains("motor_output_enabled")
        );

        // 4) clear_recovery succeeds when brainstem_ready && !motor_output_enabled, reconciles
        //    stale current-version, cleans staging, transitions to Cancelled, and unblocks schedule!
        fs::write(cfg.root.join("current-version"), "0.0.1\n").unwrap();
        dyn_health.set(Ok(make_health_report(
            "b-rec", "v1.1.0", true, false, "grounded",
        )));
        let cleared = updater.clear_recovery().unwrap();
        assert_eq!(cleared.phase, JobPhase::Cancelled);
        assert!(
            cleared
                .error
                .as_deref()
                .unwrap_or("")
                .contains("recovery_cleared")
        );
        assert!(!staged.exists());
        assert_eq!(updater.profile().current_version, "1.1.0");
        assert_eq!(
            fs::read_to_string(cfg.root.join("current-version"))
                .unwrap()
                .trim(),
            "1.1.0"
        );
        // Subsequent schedule is now unblocked!
        let unblocked = updater
            .schedule(&sign(&next_m, &key), "idem-unblocked")
            .unwrap();
        assert_eq!(unblocked.phase, JobPhase::Scheduled);

        // 5) Re-enter RecoveryRequired and verify rollback_to_last_known_good verifies health,
        //    syncs current-version -> 1.0.0, and clears RecoveryRequired -> RolledBack!
        write_json(&cfg.root.join("job.json"), &rec_job).unwrap();
        // Health check mismatching version fails verification without clearing RecoveryRequired!
        assert!(
            updater
                .rollback_to_last_known_good("brainstem")
                .unwrap_err()
                .to_string()
                .contains("rollback_health_verification_failed")
        );
        assert_eq!(
            updater.job().unwrap().unwrap().phase,
            JobPhase::RecoveryRequired
        );

        // Restore current link to 1.1.0 and have health report 1.0.0 after rollback -> succeeds!
        atomic_swap_link(&current_link, &releases_dir.join("1.1.0")).unwrap();
        dyn_health.set(Ok(make_health_report(
            "b-rb-ok", "1.0.0", true, false, "grounded",
        )));
        let restored = updater.rollback_to_last_known_good("brainstem").unwrap();
        assert_eq!(restored, "1.0.0");
        assert_eq!(updater.profile().current_version, "1.0.0");
        assert_eq!(
            fs::read_to_string(cfg.root.join("current-version"))
                .unwrap()
                .trim(),
            "1.0.0"
        );
        assert_eq!(
            fs::read_to_string(cfg.root.join("components/brainstem/current-version"))
                .unwrap()
                .trim(),
            "1.0.0"
        );
        assert_eq!(updater.job().unwrap().unwrap().phase, JobPhase::RolledBack);
    }

    #[test]
    fn job_origin_defaults_to_cloud_verifying_cancels_and_refresh_rejects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[35; 32]);
        let attacker = SigningKey::from_bytes(&[99; 32]);
        let (cfg, _rel, _cur, _lg) =
            setup_link_updater(dir.path(), &key, "1.0.0", "1.0.0", Some("1.0.0"));
        let updater =
            Updater::with_restarter(cfg.clone(), Arc::new(RecordingRestarter::new())).unwrap();

        // Backward-compatible deserialization of legacy job.json without `origin` -> JobOrigin::Cloud.
        let mut m = base_manifest();
        m.version = "1.2.0".into();
        let scheduled = updater.schedule(&sign(&m, &key), "idem-refresh").unwrap();
        let mut raw_val = serde_json::to_value(&scheduled).unwrap();
        raw_val.as_object_mut().unwrap().remove("origin");
        let parsed: Job = serde_json::from_value(raw_val).unwrap();
        assert_eq!(parsed.origin, JobOrigin::Cloud);

        // Valid refreshed manifest with fresh URL + expires_at_ms succeeds!
        let mut refreshed = m.clone();
        refreshed.artifact_url = "https://oss.example.test/fresh-signed-url".into();
        refreshed.expires_at_ms = now_ms() + 120_000;
        let updated = updater
            .apply_refreshed_manifest(&scheduled.job_id, &sign(&refreshed, &key))
            .unwrap();
        assert_eq!(
            updated.manifest.artifact_url,
            "https://oss.example.test/fresh-signed-url"
        );

        // Forged signature rejected!
        assert!(
            updater
                .apply_refreshed_manifest(&scheduled.job_id, &sign(&refreshed, &attacker))
                .is_err()
        );

        // Tampered sha256 rejected!
        let mut bad_sha = refreshed.clone();
        bad_sha.artifact_sha256 = Manifest::artifact_hash(b"evil");
        assert!(
            updater
                .apply_refreshed_manifest(&scheduled.job_id, &sign(&bad_sha, &key))
                .unwrap_err()
                .to_string()
                .contains("refresh_artifact_sha256_mismatch")
        );

        // Tampered release_id rejected!
        let mut bad_rel = refreshed.clone();
        bad_rel.release_id = "other-release".into();
        assert!(
            updater
                .apply_refreshed_manifest(&scheduled.job_id, &sign(&bad_rel, &key))
                .unwrap_err()
                .to_string()
                .contains("refresh_release_id_mismatch")
        );

        // Persisted URL remained the last valid refreshed URL.
        assert_eq!(
            updater.job().unwrap().unwrap().manifest.artifact_url,
            "https://oss.example.test/fresh-signed-url"
        );

        // Cancel works in `Verifying` phase too!
        let mut verifying = updater.job().unwrap().unwrap();
        verifying.phase = JobPhase::Verifying;
        write_json(&cfg.root.join("job.json"), &verifying).unwrap();
        let cancelled = updater.cancel().unwrap();
        assert_eq!(cancelled.phase, JobPhase::Cancelled);
    }

    #[test]
    fn systemd_restarter_accepts_self_sigterm_and_rejects_other_failures() {
        let restarter = SystemdRestarter::default();
        assert_eq!(restarter.ota_unit(), DEFAULT_OTA_UNIT);

        // (a) Self-unit SIGTERM (signal 15) -> restart already initiated (`Ok(())`).
        restarter
            .classify_restart_outcome(DEFAULT_OTA_UNIT, false, None, Some(SIGTERM_SIGNAL))
            .expect("self-unit SIGTERM must be treated as restart initiated");

        // (b) Non-self unit SIGTERM (signal 15) MUST still fail.
        let brainstem_err = restarter
            .classify_restart_outcome("doso-brainstem.service", false, None, Some(SIGTERM_SIGNAL))
            .unwrap_err()
            .to_string();
        assert!(
            brainstem_err.contains("service_restart_failed: doso-brainstem.service"),
            "unexpected error: {brainstem_err}"
        );
        assert!(
            brainstem_err.contains("signal=15"),
            "unexpected error: {brainstem_err}"
        );

        // (c) Self-unit non-zero exit code (exit 1) MUST still fail.
        let exit1_err = restarter
            .classify_restart_outcome(DEFAULT_OTA_UNIT, false, Some(1), None)
            .unwrap_err()
            .to_string();
        assert!(
            exit1_err.contains("service_restart_failed: doso-ota.service"),
            "unexpected error: {exit1_err}"
        );
        assert!(
            exit1_err.contains("exit=1"),
            "unexpected error: {exit1_err}"
        );

        // (d) Self-unit SIGKILL (signal 9) MUST still fail.
        let sigkill_err = restarter
            .classify_restart_outcome(DEFAULT_OTA_UNIT, false, None, Some(9))
            .unwrap_err()
            .to_string();
        assert!(
            sigkill_err.contains("service_restart_failed: doso-ota.service"),
            "unexpected error: {sigkill_err}"
        );
        assert!(
            sigkill_err.contains("signal=9"),
            "unexpected error: {sigkill_err}"
        );

        // (e) Normal exit 0 succeeds for any unit.
        restarter
            .classify_restart_outcome(DEFAULT_OTA_UNIT, true, Some(0), None)
            .unwrap();
        restarter
            .classify_restart_outcome("doso-brainstem.service", true, Some(0), None)
            .unwrap();

        // (f) Custom DOSO_OTA_UNIT matches only that configured unit.
        let custom = SystemdRestarter::new("doso-ota-custom.service");
        assert_eq!(custom.ota_unit(), "doso-ota-custom.service");
        custom
            .classify_restart_outcome("doso-ota-custom.service", false, None, Some(SIGTERM_SIGNAL))
            .expect("custom self-unit SIGTERM must be accepted");
        assert!(
            custom
                .classify_restart_outcome(DEFAULT_OTA_UNIT, false, None, Some(SIGTERM_SIGNAL))
                .is_err()
        );
        assert_eq!(SystemdRestarter::new("   ").ota_unit(), DEFAULT_OTA_UNIT);
    }

    #[cfg(unix)]
    #[test]
    fn systemd_restarter_unix_exit_status_accepts_self_sigterm_only() {
        use std::os::unix::process::ExitStatusExt;

        let restarter = SystemdRestarter::default();
        restarter
            .evaluate_restart_status(DEFAULT_OTA_UNIT, std::process::ExitStatus::from_raw(15))
            .expect("Unix SIGTERM on self unit must succeed");
        assert!(
            restarter
                .evaluate_restart_status(
                    "doso-brainstem.service",
                    std::process::ExitStatus::from_raw(15)
                )
                .is_err()
        );
        assert!(
            restarter
                .evaluate_restart_status(DEFAULT_OTA_UNIT, std::process::ExitStatus::from_raw(9))
                .is_err()
        );
        assert!(
            restarter
                .evaluate_restart_status(
                    DEFAULT_OTA_UNIT,
                    std::process::ExitStatus::from_raw(1 << 8)
                )
                .is_err()
        );
        restarter
            .evaluate_restart_status(DEFAULT_OTA_UNIT, std::process::ExitStatus::from_raw(0))
            .unwrap();
    }

    #[test]
    fn self_upgrade_and_rollback_survive_self_sigterm_while_brainstem_sigterm_rolls_back() {
        struct SigtermRestarter {
            inner: SystemdRestarter,
            restarted: Mutex<Vec<String>>,
        }

        impl ServiceRestarter for SigtermRestarter {
            fn restart(&self, unit: &str) -> Result<()> {
                self.restarted.lock().unwrap().push(unit.to_owned());
                self.inner
                    .classify_restart_outcome(unit, false, None, Some(SIGTERM_SIGNAL))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[36; 32]);
        let key_path = dir.path().join("key.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let components_root = dir.path().join("opt/doso/components");
        let ota_v1 = components_root.join("ota/releases/1.0.0");
        fs::create_dir_all(ota_v1.join("bin")).unwrap();
        fs::write(ota_v1.join("bin/doso-ota"), b"ota-v1").unwrap();
        atomic_swap_link(&components_root.join("ota/current"), &ota_v1).unwrap();
        atomic_swap_link(&components_root.join("ota/last-known-good"), &ota_v1).unwrap();

        let bs_v1 = components_root.join("brainstem/releases/1.0.0");
        fs::create_dir_all(bs_v1.join("bin")).unwrap();
        fs::write(bs_v1.join("bin/doso-brainstem"), b"bs-v1").unwrap();
        atomic_swap_link(&components_root.join("brainstem/current"), &bs_v1).unwrap();
        atomic_swap_link(&components_root.join("brainstem/last-known-good"), &bs_v1).unwrap();

        let make_tar = |name: &str, rel_bin: &str, payload: &[u8]| -> Vec<u8> {
            let src = dir.path().join(format!("src-{name}"));
            let bin_path = src.join(rel_bin);
            fs::create_dir_all(bin_path.parent().unwrap()).unwrap();
            fs::write(&bin_path, payload).unwrap();
            let archive_path = dir.path().join(format!("{name}.tar.gz"));
            assert!(
                Command::new("tar")
                    .args(["-czf"])
                    .arg(&archive_path)
                    .args(["-C"])
                    .arg(&src)
                    .arg(".")
                    .status()
                    .unwrap()
                    .success()
            );
            fs::read(&archive_path).unwrap()
        };
        let ota_bytes = make_tar("ota-1.1.0", "bin/doso-ota", b"ota-v2");
        let bs_bytes = make_tar("bs-1.1.0", "bin/doso-brainstem", b"bs-v2");

        let custom_ota_unit = "doso-ota-custom.service";
        let make_cfg = || UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d-sigterm".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
            battery_percent: 90,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path.clone(),
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(components_root.clone()),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: DEFAULT_MIN_VBUS_V,
            ota_unit: custom_ota_unit.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };

        // Ensure Updater::new constructs cleanly with custom ota_unit.
        let _default_updater = Updater::new(make_cfg()).unwrap();

        let restarter = Arc::new(SigtermRestarter {
            inner: SystemdRestarter::new(custom_ota_unit),
            restarted: Mutex::new(Vec::new()),
        });
        let updater = Updater::with_restarter(make_cfg(), restarter.clone()).unwrap();

        // 1. Self-upgrade under cgroup SIGTERM keeps `current` on 1.1.0 and retains pending-self-upgrade.json!
        let mut ota_m = base_manifest();
        ota_m.artifact_type = ArtifactType::ComponentRelease;
        ota_m.component = Some("ota".into());
        ota_m.version = "1.1.0".into();
        ota_m.artifact_size_bytes = ota_bytes.len() as u64;
        ota_m.artifact_sha256 = Manifest::artifact_hash(&ota_bytes);
        let job = updater
            .schedule(&sign(&ota_m, &key), "sigterm-self-1")
            .unwrap();
        fs::write(updater.staging_artifact_path(&job.job_id), &ota_bytes).unwrap();
        let mut verifying = updater.job().unwrap().unwrap();
        verifying.phase = JobPhase::Verifying;
        write_json(&updater.config.root.join("job.json"), &verifying).unwrap();

        let installed = updater.install().unwrap();
        assert_eq!(installed.phase, JobPhase::Rebooting);
        assert!(updater.pending_self_upgrade().unwrap().is_some());
        assert_eq!(
            read_link_target(&components_root.join("ota/current")).unwrap(),
            components_root.join("ota/releases/1.1.0")
        );

        // 2. Startup rollback self-restart under cgroup SIGTERM lands cleanly in RolledBack (not RecoveryRequired).
        let rolled = updater.reconcile_self_upgrade(false).unwrap().unwrap();
        assert_eq!(rolled.phase, JobPhase::RolledBack);
        assert!(updater.pending_self_upgrade().unwrap().is_none());
        assert_eq!(
            read_link_target(&components_root.join("ota/current")).unwrap(),
            ota_v1
        );

        // 3. Non-self unit (`doso-brainstem.service`) SIGTERM STILL fails and rolls back `current`!
        let mut bs_m = base_manifest();
        bs_m.artifact_type = ArtifactType::ComponentRelease;
        bs_m.component = Some("brainstem".into());
        bs_m.version = "1.1.0".into();
        bs_m.sequence = 2;
        bs_m.artifact_size_bytes = bs_bytes.len() as u64;
        bs_m.artifact_sha256 = Manifest::artifact_hash(&bs_bytes);
        let bs_job = updater
            .schedule(&sign(&bs_m, &key), "sigterm-bs-1")
            .unwrap();
        fs::write(updater.staging_artifact_path(&bs_job.job_id), &bs_bytes).unwrap();
        let mut bs_verifying = updater.job().unwrap().unwrap();
        bs_verifying.phase = JobPhase::Verifying;
        write_json(&updater.config.root.join("job.json"), &bs_verifying).unwrap();

        let err = updater.install().unwrap_err().to_string();
        assert!(
            err.contains("service_restart_failed: doso-brainstem.service"),
            "unexpected error: {err}"
        );
        assert_eq!(
            read_link_target(&components_root.join("brainstem/current")).unwrap(),
            bs_v1
        );
        assert_eq!(updater.job().unwrap().unwrap().phase, JobPhase::Failed);
        assert_eq!(
            *restarter.restarted.lock().unwrap(),
            vec![
                custom_ota_unit.to_owned(),
                custom_ota_unit.to_owned(),
                "doso-brainstem.service".to_owned(),
            ]
        );
    }

    #[test]
    fn systemd_restarter_uses_no_block_only_for_ota_and_brainstem() {
        let def = SystemdRestarter::default();
        assert_eq!(
            def.restart_args("doso-ota.service"),
            vec!["restart", "--no-block", "--", "doso-ota.service"]
        );
        assert_eq!(
            def.restart_args("doso-brainstem.service"),
            vec!["restart", "--no-block", "--", "doso-brainstem.service"]
        );
        assert_eq!(
            def.restart_args("lt-stack.target"),
            vec!["restart", "--", "lt-stack.target"]
        );
        assert_eq!(
            def.restart_args("doso-voice.service"),
            vec!["restart", "--", "doso-voice.service"]
        );

        let custom = SystemdRestarter::with_units("ota-custom.service", "bs-custom.service");
        assert_eq!(
            custom.restart_args("ota-custom.service"),
            vec!["restart", "--no-block", "--", "ota-custom.service"]
        );
        assert_eq!(
            custom.restart_args("bs-custom.service"),
            vec!["restart", "--no-block", "--", "bs-custom.service"]
        );
        assert_eq!(
            custom.restart_args("doso-brainstem.service"),
            vec!["restart", "--", "doso-brainstem.service"]
        );
    }

    #[test]
    fn component_layout_defaults_lingtu_to_lt_stack_target_and_reconciles_idle_components() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[37; 32]);
        let key_path = dir.path().join("key.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();

        let components_root = dir.path().join("opt/doso/components");
        for (comp, ver) in [("ota", "0.1.4"), ("voice", "0.7.2"), ("lingtu", "0.0.1")] {
            let rel_dir = components_root.join(comp).join("releases").join(ver);
            fs::create_dir_all(&rel_dir).unwrap();
            fs::write(
                rel_dir.join("release.json"),
                serde_json::json!({ "version": ver }).to_string(),
            )
            .unwrap();
            atomic_swap_link(&components_root.join(comp).join("current"), &rel_dir).unwrap();
        }
        // Seed stale root `components/ota/current-version` like Dog 3 before reconciliation.
        atomic_write(
            &dir.path().join("state/components/ota/current-version"),
            b"0.1.2\n",
        )
        .unwrap();

        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d-rec-comp".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.8".into(),
            current_version: "0.0.8".into(),
            battery_percent: 90,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path.clone(),
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(components_root.clone()),
            keep_history: 2,
            require_can_read_only: false,
            min_vbus_v: DEFAULT_MIN_VBUS_V,
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };

        let updater =
            Updater::with_restarter(cfg.clone(), Arc::new(RecordingRestarter::new())).unwrap();
        assert_eq!(updater.component_version("ota").as_deref(), Some("0.1.4"));
        assert_eq!(updater.effective_agent_version(), "0.1.4");
        assert_eq!(updater.component_version("voice").as_deref(), Some("0.7.2"));
        assert_eq!(
            updater.component_version("lingtu").as_deref(),
            Some("0.0.1")
        );
        assert_eq!(
            updater
                .component_layout("lingtu", None)
                .unwrap()
                .systemd_unit,
            "lt-stack.target"
        );
        assert_eq!(
            updater
                .component_layout("lingtu", Some("lt-host.service"))
                .unwrap()
                .systemd_unit,
            "lt-host.service"
        );

        // When `pending-self-upgrade.json` exists, startup reconciliation MUST skip `ota`.
        let candidate_ota = components_root.join("ota/releases/0.1.5");
        fs::create_dir_all(&candidate_ota).unwrap();
        atomic_swap_link(&components_root.join("ota/current"), &candidate_ota).unwrap();
        write_json(
            &cfg.root.join("pending-self-upgrade.json"),
            &PendingSelfUpgrade {
                job_id: "j-pending".into(),
                release_id: "ota-0.1.5".into(),
                version: "0.1.5".into(),
                component: "ota".into(),
                previous_release_path: Some(
                    components_root
                        .join("ota/releases/0.1.4")
                        .to_string_lossy()
                        .into_owned(),
                ),
                installed_release_path: candidate_ota.to_string_lossy().into_owned(),
                previous_version: Some("0.1.4".into()),
                created_at_ms: 1,
            },
        )
        .unwrap();
        let booted_pending =
            Updater::with_restarter(cfg, Arc::new(RecordingRestarter::new())).unwrap();
        assert_eq!(
            booted_pending.component_version("ota").as_deref(),
            Some("0.1.4")
        );
    }

    #[test]
    fn rollback_to_last_known_good_supports_lingtu_and_voice_with_motion_lock() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[38; 32]);
        let (mut cfg, _releases_dir, _cur, _last_good) =
            setup_link_updater(dir.path(), &key, "1.0.0", "1.0.0", Some("1.0.0"));
        let components_root = dir.path().join("components");
        cfg.releases_dir = None;
        cfg.current_link = None;
        cfg.last_good_link = None;
        cfg.components_root = Some(components_root.clone());

        for (comp, prev_ver, cur_ver) in [("lingtu", "0.0.1", "0.0.2"), ("voice", "0.6.0", "0.7.0")]
        {
            let p1 = components_root.join(comp).join("releases").join(prev_ver);
            let p2 = components_root.join(comp).join("releases").join(cur_ver);
            fs::create_dir_all(&p1).unwrap();
            fs::create_dir_all(&p2).unwrap();
            atomic_swap_link(&components_root.join(comp).join("last-known-good"), &p1).unwrap();
            atomic_swap_link(&components_root.join(comp).join("current"), &p2).unwrap();
        }

        let restarter = Arc::new(RecordingRestarter::new());
        let dyn_health = Arc::new(DynamicHealth::ok(make_health_report(
            "b1", "1.0.0", true, true, "walking",
        )));
        let updater = Updater::with_restarter(cfg, restarter.clone())
            .unwrap()
            .with_safety_check(dyn_health.clone());

        // `lingtu` rollback is motion-guarded: blocked while motors are enabled.
        assert!(
            updater
                .rollback_to_last_known_good("lingtu")
                .unwrap_err()
                .to_string()
                .contains("motor_output_enabled")
        );

        // `voice` does not control actuators and can roll back cleanly even without grounded safety.
        let restored_voice = updater.rollback_to_last_known_good("voice").unwrap();
        assert_eq!(restored_voice, "0.6.0");
        assert_eq!(updater.component_version("voice").as_deref(), Some("0.6.0"));

        // Once grounded + motors off, `lingtu` rolls back and restarts `lt-stack.target`.
        dyn_health.set(Ok(make_health_report(
            "b1", "1.0.0", true, false, "grounded",
        )));
        let restored_lt = updater.rollback_to_last_known_good("lingtu").unwrap();
        assert_eq!(restored_lt, "0.0.1");
        assert_eq!(
            updater.component_version("lingtu").as_deref(),
            Some("0.0.1")
        );
        assert_eq!(
            read_link_target(&components_root.join("lingtu/current")).unwrap(),
            components_root.join("lingtu/releases/0.0.1")
        );
        assert_eq!(
            restarter.restarted_units(),
            vec!["doso-voice.service", "lt-stack.target"]
        );
    }

    #[test]
    fn requires_safety_gate_covers_lingtu_and_motion_guarded_units() {
        let mut lt = base_manifest();
        lt.artifact_type = ArtifactType::ComponentRelease;
        lt.component = Some("lingtu".into());
        assert!(requires_safety_gate(&lt));

        let mut nav_unit = base_manifest();
        nav_unit.artifact_type = ArtifactType::ComponentRelease;
        nav_unit.component = Some("custom".into());
        nav_unit.systemd_unit = Some("lt-nav.service".into());
        assert!(requires_safety_gate(&nav_unit));

        let mut voice = base_manifest();
        voice.artifact_type = ArtifactType::ComponentRelease;
        voice.component = Some("voice".into());
        voice.systemd_unit = Some("doso-voice.service".into());
        assert!(!requires_safety_gate(&voice));

        let mut pol_stage = base_manifest();
        pol_stage.artifact_type = ArtifactType::PolicyPackage;
        pol_stage.activate = Some(false);
        assert!(!requires_safety_gate(&pol_stage));

        let mut pol_act = base_manifest();
        pol_act.artifact_type = ArtifactType::PolicyPackage;
        pol_act.activate = Some(true);
        assert!(requires_safety_gate(&pol_act));
    }

    #[test]
    fn previous_good_symlink_preserved_across_upgrades_and_used_on_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[19; 32]);
        let components_root = dir.path().join("components");
        let bs_releases = components_root.join("brainstem/releases");
        let v1_dir = bs_releases.join("1.0.0");
        let v2_dir = bs_releases.join("1.1.0");
        fs::create_dir_all(v1_dir.join("bin")).unwrap();
        fs::create_dir_all(v2_dir.join("bin")).unwrap();
        fs::write(v1_dir.join("bin/doso-brainstem"), b"v1").unwrap();
        fs::write(v2_dir.join("bin/doso-brainstem"), b"v2").unwrap();
        let current_link = components_root.join("brainstem/current");
        let lkg_link = components_root.join("brainstem/last-known-good");
        let prev_link = components_root.join("brainstem/previous-good");
        atomic_swap_link(&current_link, &v1_dir).unwrap();
        atomic_swap_link(&lkg_link, &v1_dir).unwrap();

        let key_path = dir.path().join("pub.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let cfg = UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "d-prev".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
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
            components_root: Some(components_root.clone()),
            keep_history: 0, // aggressive GC must still keep previous-good!
            require_can_read_only: false,
            min_vbus_v: DEFAULT_MIN_VBUS_V,
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let restarter = Arc::new(RecordingRestarter::new());
        let dyn_health = Arc::new(DynamicHealth::ok(make_health_report(
            "b-v1", "1.0.0", true, false, "grounded",
        )));
        let updater = Updater::with_restarter(cfg, restarter.clone())
            .unwrap()
            .with_safety_check(dyn_health.clone())
            .with_health_check(dyn_health.clone());

        // Schedule upgrade from 1.0.0 -> 1.1.0, then simulate completed switch to v2 and finish_health.
        let manifest = base_manifest();
        let mut job = updater
            .schedule(&sign(&manifest, &key), "k-prev-good")
            .unwrap();
        atomic_swap_link(&current_link, &v2_dir).unwrap();
        dyn_health.set(Ok(make_health_report(
            "b-v2", "1.1.0", true, false, "grounded",
        )));
        job.phase = JobPhase::HealthChecking;
        job.boot_id_before = Some("b-v1".into());
        job.installed_release_path = Some(v2_dir.to_string_lossy().into_owned());
        job.previous_release_path = Some(v1_dir.to_string_lossy().into_owned());
        write_json(&updater.config.root.join("job.json"), &job).unwrap();

        let report = HealthReport {
            boot_id: "b-v2".into(),
            version: "1.1.0".into(),
            release_id: "r1".into(),
            brainstem_ready: true,
            strategy_ready: true,
            can_read_only: false,
            ok: true,
            motor_output_enabled: Some(false),
            cms_state: Some("grounded".into()),
            online_mask: Some(0xffff),
            imu_fresh: Some(true),
            vbus_min_v: Some(48.5),
            battery_percent: Some(90),
            low_voltage_lockout: Some(false),
            battery_alert: Some("normal".into()),
        };
        let done = updater.finish_health(job, report, true).unwrap();
        assert_eq!(done.phase, JobPhase::Succeeded);
        assert_eq!(read_link_target(&lkg_link).unwrap(), v2_dir);
        assert_eq!(read_link_target(&prev_link).unwrap(), v1_dir);
        assert!(
            v1_dir.exists(),
            "GC with keep_history=0 must preserve previous-good"
        );

        // Now `current == last-known-good == 1.1.0`. Manual rollback must seamlessly use `previous-good` (`1.0.0`)!
        dyn_health.set(Ok(make_health_report(
            "b-v1-rb", "1.0.0", true, false, "grounded",
        )));
        let restored = updater.rollback_to_last_known_good("brainstem").unwrap();
        assert_eq!(restored, "1.0.0");
        assert_eq!(read_link_target(&current_link).unwrap(), v1_dir);
        assert!(
            !updater.ota_lock_path().exists(),
            "manual rollback RAII guard must clean up ota-in-progress"
        );
    }

    #[test]
    fn ota_in_progress_lockfile_tracks_active_phases_and_cleans_up_on_terminal_and_raii_drop() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[91; 32]);
        let key_path = dir.path().join("pub.pem");
        fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let state_root = dir.path().join("state");
        fs::create_dir_all(&state_root).unwrap();
        // Pre-plant an orphan lockfile with no active job -> Updater startup must clean it up!
        let orphan_lock = state_root.join(OTA_IN_PROGRESS_FILENAME);
        write_ota_lock_file(
            &orphan_lock,
            &OtaInProgressLock {
                job_id: "orphan-1".into(),
                component: "brainstem".into(),
                phase: "installing".into(),
                started_at_ms: now_ms(),
            },
        )
        .unwrap();
        assert!(orphan_lock.exists());

        let cfg = UpdaterConfig {
            root: state_root.clone(),
            device_id: "d-lock".into(),
            model: "m1".into(),
            hardware_revision: "h1".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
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
            components_root: None,
            keep_history: DEFAULT_KEEP_HISTORY,
            require_can_read_only: false,
            min_vbus_v: DEFAULT_MIN_VBUS_V,
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let updater = Updater::with_restarter(cfg, Arc::new(RecordingRestarter::new())).unwrap();
        assert!(
            !orphan_lock.exists(),
            "orphan ota-in-progress lock must be cleaned on startup when no active job exists"
        );

        let manifest = base_manifest();
        let mut job = updater.schedule(&sign(&manifest, &key), "k-lock").unwrap();
        assert!(!updater.ota_lock_path().exists());

        // Transitioning through active phases writes & updates lockfile while preserving startedAtMs.
        job.phase = JobPhase::Installing;
        updater.persist_job(&job).unwrap();
        let lock1 = updater.read_ota_in_progress_lock().unwrap().unwrap();
        assert_eq!(lock1.job_id, job.job_id);
        assert_eq!(lock1.component, "brainstem");
        assert_eq!(lock1.phase, "installing");
        assert!(lock1.started_at_ms > 0);

        for phase in [
            JobPhase::Rebooting,
            JobPhase::HealthChecking,
            JobPhase::RollbackPending,
            JobPhase::RollingBack,
        ] {
            job.phase = phase;
            updater.persist_job(&job).unwrap();
            let lock = updater.read_ota_in_progress_lock().unwrap().unwrap();
            assert_eq!(lock.phase, phase.as_str());
            assert_eq!(lock.started_at_ms, lock1.started_at_ms);
        }

        // Every terminal phase cleans up ota-in-progress!
        for terminal in [
            JobPhase::Succeeded,
            JobPhase::RolledBack,
            JobPhase::Failed,
            JobPhase::Cancelled,
            JobPhase::RecoveryRequired,
        ] {
            job.phase = JobPhase::Installing;
            updater.persist_job(&job).unwrap();
            assert!(updater.ota_lock_path().exists());

            job.phase = terminal;
            updater.persist_job(&job).unwrap();
            assert!(
                !updater.ota_lock_path().exists(),
                "terminal phase {:?} must remove ota-in-progress",
                terminal
            );
        }

        // RAII guard removes lockfile on drop unless disarmed.
        {
            let _guard = OtaLockGuard::acquire(
                updater.ota_lock_path(),
                &OtaInProgressLock {
                    job_id: "guard-1".into(),
                    component: "voice".into(),
                    phase: "installing".into(),
                    started_at_ms: now_ms(),
                },
            )
            .unwrap();
            assert!(updater.ota_lock_path().exists());
        }
        assert!(
            !updater.ota_lock_path().exists(),
            "OtaLockGuard drop must remove lockfile"
        );
    }
}
